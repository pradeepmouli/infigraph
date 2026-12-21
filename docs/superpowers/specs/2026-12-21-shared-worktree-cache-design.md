# Sharing index data across linked worktrees

**Date:** 2026-12-21
**Status:** Draft for review. Nothing here is built.
**Scope:** Local (Kuzu/DaemonKuzu) mode only, like the worktree lifecycle
design (`2026-08-09-worktree-lifecycle-hooks-design.md`).

## Problem

A linked worktree is a project of its own: its own `.infigraph/`, daemon,
watcher and registry entry. `infigraph worktree init` seeds it by copying the
main checkout's `.infigraph/` (`clone_infigraph_dir`) and running an
incremental index, which skips every file whose content hash is unchanged.
After that nothing is shared. Running several worktrees of one repo therefore
costs, per worktree, a full set of vector files, a full graph, a daemon, and
on every edit a rewrite of files that are almost identical to the main
checkout's.

The question this note answers: what should worktrees of one repo share, and
what should they not.

Separately, a usage sample of Claude Code sessions on indexed projects (9,084
tool calls, 2026-11-15 to 2026-12-21) shows a correctness gap that sharing
does not touch: 469 of 1,266 infigraph calls gave no `path`, and of the 797
that did, 683 pointed at a linked worktree. A call with no `path` is answered
by the project the MCP server was launched in (`scope_to_project`,
`startup_project`). Whether the 469 hit the checkout the session was editing
was not measured; nothing in the answer says which checkout it came from.

## What the daemon logs say

Phase lines from the daemons' own logs on one machine, 2026-12-11, as quoted
in session transcripts. Small sample, one machine, mostly one large project;
treat the shares as indicative.

**Incremental drains** (3 drains, 299 files extracted, 27.7 s total):

| Phase | Time | Share |
|---|---|---|
| extract (parse) | 0.8 s | 3% |
| removals + upsert | 18.2 s | 66% |
| resolve | 8.8 s | 32% |

**Embedding updates** (22 updates, 186.5 s total):

| Phase | Time | Share |
|---|---|---|
| embed | 0.3 s | 0.2% |
| load vectors | 16.0 s | 9% |
| write + HNSW | 146.5 s | 79% |
| everything else | 23.7 s | 13% |

- With about 640,000 vectors on disk, an update that changed one file took
  1.6 to 6.8 s. With about 43,000, updates of 2 to 12 files took 0.3 to
  0.4 s. The cost follows the size of the store, not the size of the change.
- One update at 640,000 vectors spent 128 s in write + HNSW (probably a full
  rebuild of the HNSW index; the line does not say).
- Where the process's memory high-water mark moved during an update, it
  moved in write + HNSW (5.1 GB summed over 7 updates) and load vectors
  (1.8 GB over 9), not in embed (0.3 GB over 7).

**Sizes** (reported by a session after a setting cut the vectors of two
worktrees by about 60%): about 258,000 vectors each; `embeddings.bin` 288 MB
and the HNSW index 336 MB each (710 MB and 830 MB before). Daemons for four
checkouts of that project held 0.8 to 3.5 GB at the time; one had peaked
above 10 GB before the cut.

**From the code** (read at a99cb56, not measured):

- `update_embeddings_inner` loads every vector into a map, and when anything
  changed writes the whole `embeddings.bin` again and patches or rebuilds the
  HNSW index.
- The embedder is model2vec (a static table). That is why embed is near zero.
- A semantic search loads every vector onto the heap
  (`load_embeddings_cached`, which also clones the set for each caller), in
  each process that serves one.
- Each daemon's write connection may use a 2 GB buffer pool
  (`WRITE_BUFFER_POOL_BYTES`).
- Full reindexes and SCIP indexers are already capped machine-wide
  (`slots.rs`, 2 each).

## What follows

1. **A shared parse cache is not worth building.** Parsing is 3% of a drain.
   The rest is writing and resolving one graph, which is per checkout by
   nature.
2. **A shared embedding cache is not worth building either.** Computing a
   vector is close to free. What costs is storing vectors: every update
   rewrites all of them, every search process holds its own heap copy, and
   every worktree keeps a full private set.
3. **So the thing to share is vector storage**, and the way to share it is to
   stop rewriting it. If the bulk of the vectors sits in a file that is never
   modified, worktrees can use the same file, and an update only writes what
   changed.
4. **Daemon memory is mostly not a sharing problem.** The buffer pool and the
   work of an update are per graph. Part 2 removes the vector part of it; the
   rest needs its own measurements (below).

An earlier sketch of this idea proposed sharing parse results and embeddings
keyed by file content. Points 1 and 2 are why this note does not.

## Decisions

User, 2026-12-21:

1. Asked for a design note for a shared worktree cache.

Mine, for review:

2. Share vector storage only. No shared parse cache, no shared embedding
   cache, no shared graph.
3. Share by linking files that are never modified, not by a store that
   several daemons write. No cross-daemon lock, no garbage collector; the
   filesystem's link count is the reference count.
4. Part 1 (answers name their checkout) ships first and on its own. It is
   small and it is about correct answers, not cost.
5. Nothing in Part 2 or 3 is built until the measurements below are taken on
   a machine that runs several worktrees.

## Design

### Part 1: an answer names its checkout

`scope_to_project` is the one place an omitted `path` becomes "this server's
own project". When that happens and the project's repo has linked worktrees
(`worktree::linked_worktrees`, which costs a stat when there are none), the
answer starts with one line:

```
[checkout: <directory name> on <branch>, <n> other worktrees; pass `path` for another]
```

- Only when `path` was omitted and the repo has linked worktrees. A call that
  names its checkout, or a repo with one checkout, gets nothing.
- Directory name and branch only, never an absolute path.
- Attached the way the stale banner is, so it obeys the same size rules.

This does not change which checkout answers. Changing the default (for
example to the worktree named by the session's working directory) needs a
signal the MCP server does not have today, and is left out.

### Part 2: vector files become a base and a delta

Today (`.infigraph/`): `embeddings.bin` (id, input hash, vector per symbol),
`hnsw_index.usearch` with its id sidecar, and marker files. All are rewritten
or patched in place.

Proposed (`.infigraph/vectors/`):

| File | Written | Holds |
|---|---|---|
| `base-<n>.vec` | once, then read-only | ids, input hashes, and one contiguous `f32` matrix |
| `base-<n>.usearch`, `base-<n>.ids` | once, then read-only | HNSW over exactly the base's rows |
| `delta.vec` | whole, on each update that changes vectors | vectors added or replaced since the base, and ids removed from it |
| `MANIFEST` | by rename | current base number, embedder, graph generation |

- **Read.** The base is mapped, not loaded: the matrix is sliced from the
  map, the HNSW is opened with `view` as today. No process holds a heap copy.
  An id that the delta replaces or removes is skipped in base results.
- **Search.** Query the base HNSW (or scan the base matrix under
  `HNSW_THRESHOLD`), scan the delta, merge by cosine. The delta is bounded by
  the compaction rule, so its scan is a fraction of today's brute-force path.
- **Update.** Decide what to embed as today (input hash per id, now read from
  base and delta), embed, write a new `delta.vec`. Cost follows the delta.
  The base and the HNSW are not touched.
- **Compact.** When the delta exceeds one tenth of the base (the limit
  `HNSW_PATCH_LIMIT_DIVISOR` already uses to choose rebuild over patch),
  write `base-<n+1>` from base and delta, build its HNSW, swap `MANIFEST`,
  remove the old base's name. This is the only step that costs the whole
  store, and it happens when today's code would rebuild anyway.
- **Markers.** Generation, embedder and unembedded count move into
  `MANIFEST`; their meaning does not change.
- **Migration.** A store with `embeddings.bin` and no `vectors/` is converted
  on the next update that would have written it: its contents are written
  out as `base-0`. Reversible by deleting `vectors/` (vectors are derived data).

This part pays for itself in a single checkout. Worktrees are not needed for
it.

### Part 3: a clone links what never changes

`clone_infigraph_dir` gains a second list beside `EXCLUDED_RELATIVE_PATHS`:
files that are safe to link. Initially `vectors/base-*` only. For those it
calls `std::fs::hard_link`, and copies when the link fails (another volume, a
filesystem without links). Everything else is copied as today.

- A new worktree then shares the main checkout's base on disk and, because a
  link is the same inode, in the page cache: every process in every worktree
  maps the same pages.
- When either side compacts it writes a new file and drops its own name for
  the old one. The other side's name keeps the old file alive. Nothing has to
  be told.
- What a worktree owns is its delta: the vectors of symbols that differ from
  the base it was created from.
- `delta.vec` records the base number it applies to. A clone reads
  `MANIFEST`, links the base it names, then copies the delta; if a compaction
  on the source lands in between, the numbers disagree and the clone retries.

**The rule that makes this safe:** only a file that is never opened for
writing after it is created may be linked. `snapshot.rs` already records why
(a hard link to a file that is modified in place is not a copy; that note is
about the graph file). Enforcement:

- the link list is by name pattern, in one place;
- base files are created under a temporary name, renamed, then made
  read-only, so a stray writer fails instead of corrupting every worktree;
- a test opens a store, clones it, runs updates and a compaction on both
  sides, and asserts the other side's results never change.

### What stays per worktree

**The graph.** Not shared, not linked.

- Edges are resolved against the whole tree. One changed file can change
  edges in files that did not change, so a per-file overlay on a shared graph
  is not enough; every query would need to merge two graphs.
- One read-write `Database` per graph file is a hard rule here (#149). A
  shared graph is one writer for every worktree.
- A crash or corruption in a shared graph takes every checkout down. Today it
  takes one.
- The copy may already be cheap on disk where it matters: as far as I know
  Rust's `std::fs::copy` asks macOS for a copy-on-write clone on APFS, so a
  cloned graph file shares blocks with its source until pages are rewritten.
  That is unverified here and is one of the measurements below. It shares
  disk only, never memory.

**The daemon.** One per checkout, as now. One daemon serving several graphs
would share little (the embedder table, thread pools) and would put every
checkout behind one process's crashes.

## Measure first

On a machine with several worktrees of one repo, before building Part 2 or 3:

1. **Disk per checkout.** `ls -l .infigraph/embeddings.bin
   .infigraph/hnsw_index.usearch` and the size of the graph file, in the main
   checkout and each worktree. The vector files are rewritten whole, so their
   sizes are real. Gate for Part 3: vector files times worktrees is a size
   worth saving.
2. **Whether the graph copy is a clone.** `df -k .` before and after
   `infigraph worktree init` on a fresh worktree. If free space drops by much
   less than the graph file's size, the copy is copy-on-write and graph disk
   needs no work.
3. **Divergence.** For each worktree, how many symbols differ from the main
   checkout (symbols in files changed since the merge base is close enough).
   Part 3 only helps while this stays under the compaction limit; a worktree
   that differs by more than a tenth ends up with a private base.
4. **Update cost by store size.** The `[embeddings] updated` and `drain
   phases` lines from each daemon's log over a normal day. Gate for Part 2:
   write + HNSW and load vectors are still most of an embedding update after
   the vector cut.
5. **Daemon memory at rest and in an update.** `infigraph ps` (RSS) with
   every worktree's daemon idle, then during an edit. If the resting number
   is the problem, the lever is the buffer pool size for worktree daemons and
   the idle exit, not this design.
6. **How many worktrees are live at once, and for how long.** Sharing decays:
   a worktree keeps the base it was created with, and the main checkout moves
   on. Long-lived worktrees share less.

## Not in this design

- A shared graph or a base-plus-overlay graph. Revisit only if measurement 1
  and 2 show graph disk is the dominant cost and is not already cloned.
- One daemon for all worktrees of a repo.
- Reusing SCIP output across worktrees. Among the same quoted log lines, 21
  SCIP imports took 752 s, more than the drains and embedding updates
  together, and each worktree runs its own. Whether a worktree should enrich
  at all is a separate decision.
- `docs_embeddings.bin` and `clone-bodies.bin`. Both are whole-file sidecars
  with the same shape; the same layout would fit, later.
- Remote backends.

## Known limits

- **Sharing decays.** Worktrees created at different times link different
  bases. `worktree reconcile` could later re-link a worktree to the main
  checkout's current base when that shrinks its delta; not in the first
  version.
- **Links need one volume.** A worktree on another volume gets a copy and
  shares nothing. That is today's behaviour.
- **Windows.** NTFS has hard links, but a mapped file cannot be removed, and
  a read-only file cannot be removed without clearing the attribute on every
  link. Compaction must tolerate failing to remove the old base and retry
  later; the read-only guard may need to be Unix-only.
- **A base is shared fate for vectors.** A corrupt base affects every
  checkout that links it. Vectors are derived and cheap to recompute, and the
  existing checksum catches it; recovery is a rebuild of that checkout's
  vectors, which writes a private base.
- **Search results can differ slightly** from a single HNSW over all vectors,
  because the delta is scanned exactly and base results are filtered after
  the HNSW query. Oversampling (`HNSW_OVERSAMPLE`) is the existing margin
  for dropped rows; whether it is enough at the compaction limit is for a
  test that pins recall against a brute-force scan.

## Open questions

1. Part 1: should the line appear on every answer with no `path`, or once per
   MCP process and again when the branch changes?
2. Part 2: is one tenth the right compaction limit when the delta is scanned
   on every search, or should it be a row count?
3. Part 3: link on `infigraph clone` in general, or only when source and
   destination are worktrees of one repo?

## Tests

- Part 1: a call with no `path` in a repo with a linked worktree carries the
  line; a call with `path`, and a repo with one checkout, do not.
- Part 2: update, search and compaction give the same ids and scores as a
  brute-force scan of the same vectors; an update that changes one file
  writes only `delta.vec`; migration from `embeddings.bin` keeps every
  vector; a crash between writing a base and swapping `MANIFEST` leaves the
  old base in use.
- Part 3: the clone links base files on one volume and copies across
  volumes; nothing outside the link list is ever linked; updates and
  compaction on either side leave the other side's search results unchanged.
