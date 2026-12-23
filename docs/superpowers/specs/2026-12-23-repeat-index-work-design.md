# An index update that changes nothing should cost nothing

**Status: draft, for review.** The decisions below were made while building and nobody has ruled on them yet.

## Problem

A daemon log of Dec 23 (546,619 symbols, after a merge and a regeneration):

```
10:04:03Z drain phases: whole-project no, scanned 0 file(s), extracted 0 file(s): ... upsert 41.1s (peak 3680 MB), resolve 19.2s (peak 5079 MB), total 60.3s
10:04:26Z drain phases: whole-project no, scanned 0 file(s), extracted 0 file(s): ... upsert 0.0s, resolve 17.6s (peak 5887 MB), total 17.6s
```

It reads as a minute and 5 GB spent on nothing. The process still held 5 GB a minute later.

## Cause

The drains were not empty. The line counts what the daemon read itself. Files a client parsed and sent are in neither number (draft PR 225 adds them to the line). `run_drain` writes nothing unless it holds an extraction, so an upsert phase of 41 s beside "scanned 0, extracted 0" can only be such a batch: `infigraph index` parses in its own process and sends the result. The second drain is the same command asking for the same files' calls to be resolved, which the first had just done.

Reproduced on a synthetic graph of 547,200 symbols with 600 of 3,600 files edited, the same two lines come out, and a third thing shows. The daemon's own pass had already written those 600 files:

| | upsert | resolve | total |
|---|---:|---:|---:|
| the daemon's own pass | 27.7 s | 11.2 s | 42.2 s |
| the client's batch, same content | 28.1 s | 11.6 s | 39.8 s |
| the client's `ResolveCalls`, same files | | 9.3 s | 9.3 s |

The client compares hashes while the daemon's pass is still running, finds the files changed, and sends them. Whether the daemon had also written them in the Dec 23 log is not known: the lines before it were not seen.

A watch event has the same flaw. A file that was saved, or rewritten by a generator, with the text it had was read, deleted from the graph and written again.

Memory had its own two causes. Each resolution built several tables of every symbol in the graph, most of them copies. And nothing gave freed memory back: an allocator keeps it, so a daemon idles at the size of its largest drain.

## Design

- **A drain writes a file only if it changed.** A path queued by a watch event, or sent by a client because it had changed, is compared with the hash the graph holds when the drain runs. Equal means neither written nor resolved.
- **An ask that insists still wins.** `index_files` names unchanged dependents of a changed file on purpose, and recovery after a crash re-reads files whose calls may never have been resolved. Those are written whatever they hold. `IndexWorkQueue` keeps the distinction per path (`if_changed`), and an insisting ask beats one that does not, in either order.
- **One reply for the write and the resolution.** `UpsertFilesBulk` gets two fields, `only_changed` and `resolve_too`. With the second the daemon answers `Upserted`, which carries the call statistics, and the client does not send `ResolveCalls`.
- **Removed files go first.** `index` used to write, prune, then resolve. The daemon resolves as it writes, so a call could resolve to a symbol the prune then took. It now prunes, writes, resolves.
- **Tables borrow, and hold what is asked for.** `resolve_pairs` borrows its class and method index from the symbol table, and looks up file and name only for the source ids extraction left unqualified. A drain drops what resolution does not read, as the full rebuild does (#150). The files a client sends are streamed as JSON, not held as one string.
- **Freed memory goes back once the daemon is quiet.** Five seconds after the last work or request, `heap::release_freed` calls `malloc_trim` (glibc) or `malloc_zone_pressure_relief` (macOS), once per burst. It is not called after every drain: a trim of 900 MB took 0.7 s here.

### Different builds side by side

An older daemon ignores the two fields and answers `Ok`; the client then sends `ResolveCalls` as before. An older client sends neither field and gets `Ok`. The first pairing was run against a daemon of the previous build: right edges, the old amount of work.

## Measurements

Linux, 4 cores (2 for the daemon), release build without the ONNX model, `--no-embed`, synthetic TypeScript, 547,200 symbols and 748,800 calls. Before is `bc10c2ac`.

| | before | after |
|---|---:|---:|
| `infigraph index` after 600 edits, daemon running (two runs each) | 128 s, 128 s | 59 s, 62 s |
| ... time the daemon spent writing and resolving | 91 s, 91 s | 37 s, 41 s |
| ... daemon's peak | 2,608 MB, 2,575 MB | 2,145 MB, 2,233 MB |
| ... daemon 20 s after the command ended | 2,608 MB, 2,575 MB | 897 MB, 928 MB |
| 100 files rewritten with the text they had (one run each) | 66 s, 93 s of CPU, graph file 95 MB larger | 1.1 s of CPU, nothing written |
| one edited file: daemon's drain (two runs each) | 8.1 s, 7.7 s | 5.8 s, 5.5 s |
| ... daemon at rest afterwards | 1,182 MB, 1,218 MB | 727 MB, 712 MB |

After the 600-file run both graphs hold the same symbols, modules, `CALLS`, `INHERITS` and `DEFINES` edges (compared as sorted lists). `EXTERNAL_CALL` differed: before, each repeated resolution appended its edges again (33,600 rows for 28,800 edges). The repeats are gone with the repetition; the append itself is not changed here.

Not measured: macOS, a real project, an embeddings update, SCIP.

## Not covered

- **The 2 GB peak.** It now comes from what `infigraph index` runs after the write (concerns, taint, dynamic URLs): each reads every function of the graph through the daemon.
- **One edited file still costs 6 s** on this graph, 4.5 s of it resolution, because resolving starts from a table of every symbol.
- lbug's buffer pool, capped at 2 GB per daemon (`INFIGRAPH_WRITE_BUFFER_POOL_MB`), is in use and is not given back. It held about 0.5 GB here.
- **A write or a resolution that fails part way.** Both are logged and recorded in `last-run`, and a client whose files were written but not resolved asks again as before. A later batch or save with the same content is skipped, so it no longer repairs such a file by accident. The next daemon's start repairs a failed write (the file is still marked dirty), and `infigraph index --full` repairs both.

## Tests

Unit tests in `daemon/drain.rs` (a batch the graph has caught up with, a mixed one, one the client insists on, a touched file, a directory replaced in the same drain), `daemon/queue.rs` (which ask wins), `daemon_protocol.rs` (an older client's request), `resolve/calls.rs` and `heap.rs`. `tests/daemon_kuzu_e2e.rs` runs a real daemon: one edit seen by both the watcher and an index moves the graph's generation by exactly 2, one write and one resolution. With a daemon of the previous build it moved by 5.
