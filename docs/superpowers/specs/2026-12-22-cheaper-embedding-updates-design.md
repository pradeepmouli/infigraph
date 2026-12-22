# Cheaper embedding updates

Follows the vector delta writes (#221). That change stopped a small update from rewriting `embeddings.bin` and the HNSW index; this one is about what an update still costs whatever changed, and how often it runs. No file format changes.

## Problem

The daemon ran `embed::update_embeddings` after every index drain. On a large project that other sessions edit and build all the time, drains arrive every few seconds, and each one paid for a read of every symbol, a read of the vector file and a rebuild of `clone-bodies.bin` in memory. On a store of about 275,000 vectors a one-file edit still took 3.2 to 3.6 s after #221.

## Changes

1. **The text of the changed files only (`embed::scan`).** An update needs every live id, to prune the vectors of symbols that are gone, and the text of the symbols it may embed. It read both for every symbol. It now reads `s.id, s.file` for all, and the eight text columns for the changed files and for any symbol with no vector.
2. **Bursts settle into one update (`daemon::embed_settle`).** Files that drains wrote or removed collect until no drain has followed for `[embed] settle_secs` (30, like `SCIP_EMBED_SETTLE`), or until the oldest has waited `[embed] settle_max_secs` (120), so a project that is never quiet still gets its vectors. `settle_secs = 0` is the old behaviour.
3. **`clone-bodies.bin` is not decoded to be written back (`clone_detect::bodies::Stored`).** An update keeps nearly every entry, so entries stay in the file's bytes and are copied; nothing is written when nothing differs.

## Decisions

- **The prune stays global.** Scoping it to the changed files would lose deletions: a drain that removed a directory names none of the files under it, and a removal does not move the graph's generation, so a gap in the change list cannot be detected.
- **A drain that only removed files now asks for an update.** It ran none before, so a deleted file's vectors stayed until some other file was edited.
- **A client's `UpdateEmbeddings` takes the waiting files with it.** Its update records the graph's current generation as the one the vectors reflect, which would be false for a file still waiting. They are forgotten only once the request was served.
- **What clears the waiting files:** a full reindex, the reconcile after SCIP imports, and any client update. A daemon that stops runs what is waiting first.
- **What is stale while an update waits:** the vector of an edited symbol is the previous text's, for up to `settle_max_secs`. Its name and text are current, since search reads those from the graph, and a new symbol with no vector is embedded at query time.
- **Past 64 files the whole graph's text is read,** as before: the filter compares every symbol's file with every name in the list.
- **The coordinator asks a write's connection whether its client left, at pickup.** It used to go by a flag that the connection thread refreshes every 250ms. Without an update between a drain and the next write, a rebuild whose client had just been killed could start inside that gap.
- **An update that wrote only the delta now leaves its log line,** or the updates of a burst could not be counted.

## Measurements

Linux, 4 cores, release build without default features (so the trigram embedder), synthetic projects of 6,500 files and 273,000 vectors. Not measured on macOS or on a real project.

A real daemon, one file saved 20 times, 1.5 s apart:

| | updates | seconds per update |
|---|---:|---|
| before | 8 | 2.1 to 2.9 |
| after | 1 | 2.2 |

The count is the saving. Before, the updates only came to 8 because each one held up the next drain. A single update is little cheaper on this project, whose symbols have almost no text and a third of which are functions.

The two steps alone, median of 7, two projects: A is TypeScript with 91,000 functions and no captured docstrings, B is Python with 273,000 functions with docstrings of 12 to 90 words.

| step | A before | A after | B before | B after |
|---|---:|---:|---:|---:|
| symbol scan | 0.40 to 0.55 s | 0.41 s | 0.58 s | 0.45 s |
| clone bodies, none changed | 0.9 s | 0.6 s | 2.7 s | 1.7 s |
| clone bodies, one file's changed | 1.3 to 1.4 s | 0.9 to 1.0 s | 2.5 to 2.7 s | 1.7 to 1.8 s |

What is left of an update is reading the vector file (0.3 s here, 0.8 s reported on the maintainer's machine), the ids, and one pass over `clone-bodies.bin` with its checksum. Taking the ids from memory instead would need the daemon to hold them between updates.
