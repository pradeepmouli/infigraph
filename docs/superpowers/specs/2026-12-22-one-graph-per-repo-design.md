# One graph per repository

Status: design for review. Nothing here is built except the measurement
program (`crates/infigraph-core/examples/shared_graph_cost.rs`).

Follows `2026-12-21-shared-worktree-cache-design.md`, where the graph was left
as a choice between two options. The second was chosen: one graph per
repository, with each file version stored once.

## Intent

A repository with linked worktrees is indexed once per worktree today: one
`.infigraph/` directory, one graph file, one set of vector files and one
daemon each. The worktrees of one repository hold nearly the same files, so
nearly everything is stored, held in memory and kept up to date several
times.

On the one machine measured (one repository, ten worktrees, six of them
indexed): 3.6 GB of live graph files, 1.4 GB of vector files, 1.2 GB of
search indexes, and five daemons holding 6.9 GB between them. Most worktrees
differed from the main checkout in 4 to 29 files; one differed in 908.

After this design, the worktrees of a repository share one store and one
daemon. A file that is the same in five worktrees is stored and embedded
once. A new worktree costs what its differing files cost. That holds for
the code graph, for the vectors and for the document index.

## Goals

- One store and one daemon per repository, serving every linked worktree.
- A file version (a path and its content hash) is stored once, whichever
  worktrees hold it.
- The vectors and the document index (its store, its vectors and its search
  cache) are shared the same way. Nothing that is derived from the files
  stays one copy per worktree.
- An answer for a worktree is the answer that worktree's own index gives
  today: same symbols, same edges, nothing from another worktree. "Today"
  means an index made the way `worktree init` makes one: cloned from the
  main checkout, then updated for the files that differ. (A fresh full index
  can resolve a call in an unchanged file differently; that difference
  exists today and this design keeps it.)
- A call that names a symbol the way callers do now (`path::name`) keeps
  working, and answers keep printing ids in that form.
- A repository with no linked worktrees behaves as it does today.

## Non-goals

- Sharing across repositories or across clones of one repository. The unit
  is one git common directory.
- Answering across worktrees ("who calls this in any worktree"). The model
  allows it later; nothing here exposes it.
- Changing what the index extracts, how calls are resolved, or what SCIP
  adds.

## Anti-goals

- A result that mixes worktrees. One leaked row from another checkout is
  worse than the disk this saves, because the caller cannot tell.
- A scoping rule that each query has to remember by hand with nothing
  checking it. The remote backend's per-query `repo_filter` works that way
  and its comments record past leaks.
- A store whose loss stops every worktree for longer than one worktree's
  rebuild takes today.

## Constraints from the code as it is

- Every node table has one string primary key, `id`. A symbol's id is
  `path::Class::name` or `path::name` (with `#N` for repeats); a file's and a
  module's id is the path. Two worktrees that hold different content at one
  path therefore produce different facts under the same ids.
- Edges have no key and no file column. An update captures the edges coming
  into a file from outside, deletes the file's rows, inserts the new ones and
  restores the captured edges (`upsert_files_bulk`).
- Calls are resolved only for changed files, but against the whole symbol
  table: a candidate anywhere can change which target wins. An edge is a fact
  about a worktree, not only about its two endpoints.
- Queries are written as finished Cypher strings, several hundred of them
  across the core, docs and CLI crates, and `raw_query` and the MCP Cypher
  tool pass caller-written Cypher through. There is no one place a scope
  could be added.
- One daemon serves one root: the socket name comes from the root, a read
  request carries no root, and one read-write `Database` per graph file per
  process is a hard rule (#149).
- `ast_generation` is one counter per graph; caches and the SCIP and
  embedding stamps key off it.
- Sidecars (`embeddings.bin`, `clone-bodies.bin`, `bm25_cache.bin`) are keyed
  by symbol id.
- An older id scheme already means a whole rebuild (`ID_SCHEME`), so a
  change of ids has a migration path.
- Resolution works from a parsed file. The graph keeps resolved edges only;
  the calls a file makes before resolution are not stored anywhere.
- Several passes wipe a table and rewrite it for the whole graph: clusters,
  concerns, config bindings, taint flows, `RESOLVES_TO`, dependencies, and
  the derivation of `TESTED_BY`.
- A batch of more than 100 files is not one transaction: the bulk load
  (`COPY`) cannot run inside one, so it is a delete, the loads, then a
  restore.
- A full reindex, a compaction, a snapshot restore and the fall back to a
  previous graph all replace the graph file whole.
- `GraphBackend` has four implementations. The Neo4j one has its own queries
  and the Cozo one its own schema.
- A bulk load with no column list fails on a table that has a column the
  file lacks (tried on lbug 0.23.1). Once `views` exists, every load has to
  name its columns, and a binary built before the change cannot bulk-load
  into the graph.

## Approaches

**1. A bit per worktree on every row (chosen for the design).** Each worktree
of a repository is a *view* with a number. Every row that belongs to a file
version, and every edge, carries `views`, an integer with one bit per view
that holds it. A query for a view keeps a row when `views & bit <> 0`. An
edit in one view takes that view's bit off the old version's rows and adds
rows for the new version; the old rows stay for the views that still hold
them.

- Reads pay one integer test per row. Measured below: within 0.3 ms on
  lookups and hops, about a third more on scans.
- Edges are exact per view. Each view resolves its own calls, as today, and
  the result is recorded as that view's bit on the edge.
- 62 views per repository with a 64-bit integer.
- Every query has to carry the test. That is the cost, and "Keeping queries
  inside their view" below is how it is checked.

**2. A membership table and a join.** `(View)-[:HOLDS]->(FileVer)-[:DEFINES]->(Symbol)`,
and every query joins through it. No bit to maintain on rows, and adding a
view writes one row per file. Measured below: the same answers, but two to
three times slower on hops and seven times slower on a whole-graph
aggregate. It also cannot say that an edge holds in one view and not in
another when both views hold both endpoints, which resolution can produce.
Not chosen.

**3. A base graph and an overlay per worktree.** The main checkout's graph is
the base; each worktree stores only the files that differ and a list of base
files it shadows. Writes touch only the overlay. But one checkout becomes
special (its edits move the base under every overlay), an edge from an
unchanged file into a changed one has to be stored again per overlay, and
every query becomes "base rows not shadowed, plus overlay rows", which is
the same per-query burden as approach 1 with a list test in place of an
integer test. Not chosen.

**Set aside earlier: graphs shared by commit.** What GitNexus documents. It
saves nothing for a worktree with edits, which was every indexed worktree
measured.

## Design

### Views

- A **store** belongs to a repository: one git common directory
  (`worktree::git_common_dir` already finds it). It lives beside the main
  worktree's `.infigraph/`; where exactly is left to the plan.
- A **view** is one worktree root registered with the store. It has a number
  from 0 to 61, a bit (`1 << number`), its own generation counter, and a map
  from path to the content hash it holds. The map is the view's truth; the
  graph's `views` bits are derived from it.
- Views live in a `View` node table (number, root, generation) so the store
  describes itself. The path-to-hash map is rebuilt from `Module` rows that
  carry the view's bit.

### Identity

- A **file version** is a path and a content hash. `Module.content_hash`
  already holds the hash.
- Every table whose rows belong to a file (`Symbol`, `Module`, `File`,
  `Statement`, `Concern`, `ConfigBinding`) gets a new primary key, `key`:
  today's id plus a short form of the content hash. `id` stays as an ordinary
  column holding today's id.
- Because `id` keeps its meaning, a query that returns `s.id` prints what it
  prints today.
- A query that looks a row up by id would lose the primary-key index, since
  `id` is no longer the key. Such lookups go through `key`: the daemon turns
  `(view, id)` into a key from the view's path-to-hash map, in memory, with
  no query. Measured below as "symbol by id".
- `Folder` rows are derived from paths; they keep their ids and get `views`.
- `GraphMeta` keeps the schema and id-scheme stamps. `ast_generation` and
  `scip_generation` move to the `View` row.

### Rows computed over the whole graph

Some rows are not facts about one file's content. They come from a pass
over a whole checkout, so two views can disagree about them even where they
hold the same files:

- `Cluster` (ids are `cluster_N`, an index into one run's output),
- `Dependency` (the id is the ecosystem and name; the version is on the row),
- `Concern` (its detail comes from an edge out of another file),
- `ConfigBinding`, `TAINT_FLOW`, `RESOLVES_TO`, `TESTED_BY`,
- stand-in symbols for things outside the tree (`file = '(external)'`).

These are **per view and not shared**: the key carries the view's number,
`views` is that view's bit alone, and a pass that today wipes the table and
rewrites it wipes and rewrites that view's rows. They are small next to
symbols and calls (inferred, not measured), so storing them once per view
gives up little. `TESTED_BY` is an edge between shared rows and so carries
the bit like any other edge.

### Writes

One file edited in view `v`:

1. Capture the edges that come into the file's current version in `v` from
   other files (the tables captured today).
2. Take `v`'s bit off the old version's rows and off their edges. Rows left
   with `views = 0` are deleted in the same transaction.
3. Parse the file. If the new content hash already has complete rows
   (another view holds that version), add `v`'s bit to them. Otherwise
   insert them with `v`'s bit.
4. Insert the file's outgoing edges as resolved in `v`, and the captured
   incoming edges pointed at the new version, each with `v`'s bit. Where the
   same edge between the same two rows already exists, add the bit to it.
5. Bump `v`'s generation.

Step 3 is where sharing happens: the second worktree to reach a file
version stores no new rows for it. It still parses the file, because step 4
needs the file's unresolved calls and the graph does not keep them. Parsing
was 3% of an update in the daemon logs quoted in the earlier note, so
storing call sites per file version to skip it is not worth a table.

**A version counts only when complete.** A large batch is not one
transaction, so a crash can leave a file version half written. Today that
damages one worktree's index, and the next update of the file repairs it.
Here every view that later reaches the same hash would trust the half. So a
file version's `Module` row carries `complete`, set in the batch's last
transaction; step 3 treats a version without it as absent and writes it
again.

A view is **added** by setting its bit on every row of a view it starts from
(the main checkout, or the worktree it was branched in), then indexing the
files that differ. A view is **removed** by clearing its bit everywhere and
deleting rows left with none; `infigraph worktree clean` already decides
when a worktree is finished.

### Resolution and SCIP

- Resolution runs per view, for that view's changed files, against that
  view's symbols (the symbol table load gains the bit test). Nothing about
  the strategies changes.
- A SCIP import runs in one worktree. What it adds to an existing row
  (docstring, `scip_id`, parent, visibility) describes the file's content,
  so it is written to the shared row and every view that holds the version
  sees it. Because that changes those views' answers, the import bumps the
  generation of every view that holds a row it touched, not only its own.
- Symbols that only SCIP finds, and SCIP's edges, get the importing view's
  bit alone. Another view gets them by running its own import, which then
  adds its bit to the same rows.

### Keeping queries inside their view

The anti-goal is a leak. Three layers:

1. **A scope is a required argument.** Every function that builds or runs a
   query takes a `Scope` (the view's bit). `QueryExec` refuses a statement
   with no scope. There is no default.
2. **The test is written in one place.** A helper renders the predicate for
   a node or edge variable, so the several hundred strings carry
   `{scope(s)}` and not a hand-written `(s.views & $bit) <> 0`.
3. **A leak fixture.** A test store holds two views with deliberately
   disjoint symbols. Every named query and every MCP tool is run for view A
   and must return nothing from view B. A query added later without the
   predicate fails this test. This is the layer that the remote backend's
   filter lacked.

Caller-written Cypher (`raw_query`, the MCP Cypher tool) cannot be edited by
hand. Proposed: it runs unscoped only when the store has a single view; with
more than one, the tool requires the documented `$view_bit` parameter to
appear in the query and refuses the query otherwise, saying why. Open
question below.

### Operations on the whole store

- **`index --full` in one worktree** re-adds that view: its bit is cleared
  everywhere, rows left with none are deleted, and the worktree is indexed
  as a view again. In place, with no file swap. The other views are not
  touched.
- **Whatever replaces the graph file** acts on every view: an id-scheme
  rebuild, a compaction, a snapshot restore, the fall back to a previous
  graph. There is one set of snapshots per repository in place of one per
  worktree.
- **The growth gate and the compaction check** compare the file with a
  baseline taken for one checkout. Their baselines become the store's, and
  their thresholds have to be set again once the size of a store after many
  edits is known (not measured yet; see the cost test).

### Backends

Sharing is for the embedded engine behind the daemon. The Neo4j and Cozo
backends are not changed and do not share. Opening the graph without a
daemon (`INFIGRAPH_BACKEND=kuzu`, the direct-read path) has no in-memory map
from an id to a key; there, a store with more than one view is refused with
a message that names the daemon backend.

### The daemon

- One daemon per store. Its socket name comes from the store, not the root.
- Read and write requests carry the worktree root; the daemon maps it to a
  view. A root that is a worktree of this repository and has no view yet
  gets one.
- The daemon watches every registered root. All writes go through its one
  writer, so drains from different worktrees run one after another.
- It stays up while any view has a lease.
- A long write in one worktree (a first index, a 900-file drain, a SCIP
  import) would hold up a one-file edit in another. The writer therefore
  works in chunks of at most 100 files and lets another view's pending drain
  go between chunks.
- The rest of what a daemon owns per root today (the document index and its
  watcher, the search service, the sidecars) stays per view inside the one
  process until Phases 4 and 5 share it. At the end a worktree keeps only
  what is its own: its settings, its lease and its log of pending changes.

### Sidecars

Vectors, clone bodies and the BM25 cache are keyed by symbol id today. In
the shared store they are keyed by `key`, held once per repository, and
filtered to the view after the search. This is the last phase, because it
is the part with the most to save in memory and the most ways to return
another view's hit. The base-and-delta vector file (#221) is unchanged by
it: there is one base per repository in place of one per worktree.

### The document index

Today each checkout has its own `docs.kuzu`, `docs_embeddings.bin`, search
index and BM25 cache, a docs watcher in its daemon, and its own Confluence
sync. None of it is shared, and `worktree init` copies all of it. The
document index is shared with the same model as the code graph, in one
`docs.kuzu` beside the code store, owned by the repository's one daemon and
using the same view numbers.

What the code as it is gives and what it does not:

- No docs table has a `views` column and no docs read filters by a view.
  The embedded store's statements are few: about 80 lines in five files,
  with the typed reads in one file.
- A document's id is its path. A chunk's id is its position
  (`{file}::chunk_{n}`), and so is a code link's (`{file}#{n}`). Two
  versions of one file collide on every id.
- `Chunk.content_hash` holds the document's hash, so it cannot tell two
  chunks apart.
- Several writes act on the whole store: the prune of documents this
  checkout no longer has, the rebuild of `DEPENDS_ON`, `clean-docs`,
  `reindex-docs`, and the repair of a corrupt store.
- A chunk's vector is made from its file path, its heading and its text.
- `DocAck` is one row per symbol, and the newest commit wins.
- Confluence pages are the same for every worktree and are synced once per
  checkout today.

The design:

- **Views.** Every docs node and rel table gets `views`. Every docs
  statement takes the scope and filters by it, under the same three
  safeguards as the code graph (required argument, one predicate helper, a
  leak fixture with two views).
- **Documents.** A document row is keyed by its path and its content hash,
  as a `Module` is. A document that is the same in five worktrees is one row
  with five bits. The check for "unchanged" becomes a path-to-hash map per
  view.
- **Chunks are keyed by their own text.** A chunk's key is its id and the
  hash of its own text, and its id comes from its heading path, not its
  position. Both come from the change that stops the document index
  growing (heading ids, `content_hash` as the chunk's own hash, and a write
  that touches only rows that changed). That change lands first. With it, an
  edit to one entry of a 2,000-chunk glossary writes one chunk row in one
  view and leaves the other 1,999 rows shared.
- **Where a chunk sits is per view.** `idx`, the offsets and the page say
  where a chunk is in one version of its file, and two worktrees can
  disagree after one of them inserts an entry above. Those columns leave the
  shared row for a small row per view and chunk (integers only, keyed like
  the per-view rows of the code graph). A read joins the two by key. Code
  links keep their text shared and their line numbers per view the same way.
- **Membership is the bit, not an edge.** Nothing reads `HAS_CHUNK` except
  the export to a group store, so a view's chunks of a document are the
  rows with that `doc_file` and that view's bit.
- **Documents from outside.** Confluence pages and their source rows are
  stored once and carry the bit of every view that has docs switched on.
  There is one sync cursor per repository. Links from a page to a local
  document are per view, because the local document can differ.
- **Links into the code graph** stay strings (`CodeLink.target`,
  `DocAck.target`) and are resolved at read time against the code graph of
  the same view. The checks that do this get the caller's view in place of
  the single view they assume today.
- **Acknowledgements are per view** (open question 8).
- **Rows computed over the whole store** (`PipelineCore`, its plugin
  tables, `DEPENDS_ON`) are per view, keyed with the view number, as
  clusters are in the code graph.
- **Operations on the whole store** become operations on one view: clear
  the view's bits, delete what is left with `views = 0`. Only the repair of
  a corrupt store acts on the store itself.
- **Ids are relative to the worktree root** for every file inside it, so
  the same file in two worktrees has one id. A manifest stub's id is the
  path the manifest scan hands over, which has to be checked for this. A
  followed document outside the root keeps its absolute path, which already
  names one file.
- **Vectors and search.** One `docs_embeddings.bin`, one search index and
  one BM25 cache per repository, keyed by chunk key. A chunk is embedded
  once however many views hold it. A search filters to the view and asks
  the index for more hits than wanted, as the code vectors do in Phase 4.
- **Worktrees.** `worktree init` adds a view to the docs store in place of
  copying it: set the new bit where the source view's is set, then index the
  documents that differ.

Not known yet, and decided by measurement before this is built:

- Whether the engine reclaims the space of an integer column updated in
  place. The growth fix measures this first. If it does not, the per-view
  placement rows grow with every edit and the fallback is positions stored
  relative to the chunk's heading.
- What the join to the placement rows costs a search, and what sharing
  saves on a real repository. On the one measured, a fresh document index
  is about 58 MB per checkout, so the store itself is the smaller saving;
  the larger ones are embedding a new worktree's documents (none needed
  when they are shared), one docs watcher in place of one per worktree, and
  one Confluence sync.

### Failure

- A corrupt or unreadable store stops every worktree of the repository until
  it is rebuilt. Today it stops one. The existing quarantine and rebuild path
  applies to the store as a whole.
- To keep the rebuild no slower than today's, a rebuild indexes the view
  that asked first and adds the others as views afterwards (a bit pass plus
  their differing files).
- The setting that turns sharing on is per repository and can be turned off;
  turning it off rebuilds per-worktree graphs.

## The cost test

`cargo run --release -p infigraph-core --no-default-features --example shared_graph_cost`

It builds synthetic graphs straight in the graph engine (no indexing, no
daemon) in three shapes: today's, the bit column, and the membership join.
It prints size on disk, read times for six questions, the time to write one
edited file, and the time to add a view. It checks nothing by itself; the
rows returned are printed so that the three shapes can be seen to agree.

First run: Linux, 4 cores, lbug 0.23.1, a dev build of the program (the
engine itself is the prebuilt library). 4,000 files of 50 symbols (200,000
symbols and 800,000 calls per checkout), six views, 30 files edited in four
of them and 900 in the last.

| | one checkout (today) | shared, bit column | shared, join |
|---|---|---|---|
| Size on disk, six checkouts | 212 MB (6 x 35.4) | 50.4 MB | not measured apart |
| Symbol by id, p50 | 0.03 ms | 0.06 ms | 0.10 ms |
| Symbols by name, p50 | 13.9 ms | 17.2 ms | 17.1 ms |
| Symbols in a file, p50 | 12.1 ms | 17.3 ms | 16.2 ms |
| Callers, one hop, p50 | 0.04 ms | 0.08 ms | 0.20 ms |
| Callees, two hops, p50 | 0.69 ms | 0.93 ms | 2.02 ms |
| Most called, whole graph, p50 | 138 ms | 217 ms (258 ms in the 900-file view) | 967 ms |
| One file edited, p50 | 58 ms | 67 ms | not measured |
| A view added | a full index | 7.7 s | not measured |

What this says:

- The shared graph held six checkouts in 1.4 times the space of one, with
  one view differing in 22% of its files.
- Scoped lookups and hops stay well under a millisecond. Scans by name or by
  file cost about a third more; the whole-graph aggregate about 60% more.
- A one-file edit costs about 16% more.
- Adding a view is a bit pass over every row it holds: seconds, not an
  index.

What it does not say:

- The graph is synthetic and has two tables. The real schema has 14 node
  tables and 31 edge tables with many more columns, and real graph files on
  the measured machine are about 600 MB per checkout, not 35.
- It does not run the product's own queries, only six shapes like them.
- It runs one writer. It says nothing about six worktrees' drains queueing
  behind each other.
- It measures a freshly loaded store. It does not show how large the file
  is after hundreds of edits have cleared and set bits.
- It was not run on macOS.

**Bars to pass on the real machine before Phase 3 is built** (proposed):
with `--files`, `--symbols-per-file` and `--calls-per-symbol` set from a real
checkout's counts, the bit column is within 2 times today or under 1 ms on
lookups and hops, within 1.5 times on scans and on a one-file edit, within 2
times on the whole-graph aggregate, a view is added in under a minute, and
the shared store is under twice one checkout's size. The Linux run passes
all of these.

Two more bars need measurements the program does not take yet, and it
should grow them before Phase 3: a one-file edit in one view becomes visible
within 5 seconds while another view drains 900 files, and the store is under
twice one checkout's size after 500 single-file edits spread over the
views.

## Phases

Each phase can ship alone. The plan is
`docs/superpowers/plans/2026-12-22-one-graph-per-repo.md`: the first phase to
the task, the later ones to the decision.

1. **Scope everywhere, one view.** `Scope` becomes a required argument, the
   predicate helper and the leak fixture exist, `views` is on every row and
   always 1. No change in behavior or layout. This is the mechanical bulk
   (every query string) and it is where a leak would be introduced, so it
   lands first and alone.
2. **Versioned keys.** `key` becomes the primary key, `id` an ordinary
   column, generations move to the view. An id-scheme bump, so one rebuild.
   Still one view per store.
3. **One store per repository.** The daemon serves several roots, views are
   added and removed, writes follow "Writes" above. Behind a setting, off by
   default. The cost test's bars gate this phase. This is where the graph's
   disk and the graph's share of daemon memory are saved (one buffer pool
   in place of one per worktree).
4. **Shared sidecars.** Vectors, clone bodies and BM25 keyed by `key`, one
   set per repository. This is where the vector files' disk and memory are
   saved.
5. **Shared document index.** One docs store per repository with `views` on
   every table, chunks keyed by their own text, placement per view, and one
   set of docs vectors and search files. It needs Phase 3's daemon and view
   registry, and the growth fix for the document index before it. Its scope
   step (the bit in every docs statement, one view) can ship earlier, as
   Phase 1 did for the code graph.

## Left to the builder

- Where the store lives and how a worktree finds it.
- The short form of the content hash in `key`, and what happens on a
  collision.
- How the path-to-hash map is persisted between daemon runs, if rebuilding
  it from `Module` rows is too slow.
- Whether rows left with `views = 0` are deleted at once or swept.
- The order in which a rebuild re-adds views.

## Open questions

1. **Caller-written Cypher.** Require `$view_bit` in the query when the
   store has more than one view (proposed), rewrite the query, or run it
   unscoped with a warning line?
2. **One code path or two.** Proposed: one. A repository with no linked
   worktrees is a store with one view and pays the measured read cost. Two
   paths would keep single-worktree repositories exactly as fast as today
   and double what has to be tested.
3. **SCIP edges in views that did not run the import.** Proposed: only the
   importing view sees them; each worktree imports for itself, as today.
4. **Blast radius.** One store means one corruption stops every worktree
   until the first view is rebuilt. Proposed: accepted, with the rebuild
   order in "Failure".
5. **What "the same answer as today" is measured against.** Proposed: an
   index made by `worktree init` (clone, then update), not a fresh full
   index.
6. **Backends.** Proposed: the embedded engine behind the daemon only.
7. **The wait behind another worktree's writes.** Proposed bar: 5 seconds.
8. **Acknowledgements of stale documents: per worktree or per repository.**
   An acknowledgement names a symbol and a commit. Proposed: per worktree,
   so one made on a branch does not silence the notice in a worktree that
   does not have that commit. The alternative is one per repository that
   applies wherever its commit is an ancestor of the worktree's `HEAD`.
9. **Chunk placement.** Proposed: a row per view and chunk holding the
   integers. The alternatives are positions relative to the heading on the
   shared row, or keying a chunk by its position too, which stores a copy
   of every chunk below an insertion for each worktree that made one.

## Calls made in this note

Not the user's decisions; each is the author's and can be reversed:
the bit column over the join and the overlay; `key` as a new primary key
with `id` kept as a column; parsing again in a view that reaches an existing
file version; whole-graph rows per view; the `complete` mark; `index --full`
as re-adding one view; four phases with the query scope first; for the
document index, chunks keyed by their own text, placement per view,
membership by the bit in place of `HAS_CHUNK`, acknowledgements per view.

The user's decisions: one graph per repository (2026-12-21); the document
index and the vectors are shared too (2026-12-25).

## Tests

- The leak fixture (two disjoint views; every named query and MCP tool).
- Equivalence: index a project as one worktree today, and as one view of a
  shared store; every named query returns the same rows.
- Two views that differ in one file: each view's callers, callees and
  symbols match what a private index of that worktree returns.
- An edit in one view does not change any answer in another.
- A second view reaching an existing file version adds a bit and inserts no
  symbol rows.
- A file version left incomplete by a crash is written again by the next
  view that reaches it.
- A clustering run in one view leaves another view's clusters as they were.
- A SCIP import in one view moves the generation of every view that holds a
  row it enriched.
- Removing a view leaves no row with `views = 0` and no change in the other
  views' answers.
- The 62-view limit refuses a 63rd view with a message, and that worktree
  falls back to a private graph.
- The document index: the leak fixture over every docs query, tool and
  search; a document that is the same in two views is one row and is
  embedded once; an edit to one entry in one view writes one chunk row and
  changes no answer in the other view; an entry inserted in one view leaves
  the other view's offsets as they were; stored rows stay within a small
  bound of live rows after edits spread over the views; a Confluence page
  is stored once for all views.

## Revisions

- 2026-12-22, first draft, then revised the same day after a second reader
  planned from it and came back with nine questions: where a view's edges
  come from when the file version already exists; which index is the
  reference; whole-graph passes; full reindex and file-replacing operations;
  SCIP enrichment and generations; half-written versions; the wait behind
  another view's writes; the daemon's other per-root state; which backends.
  Each is now answered in the text or listed under Open questions.
- 2026-12-22: plan written; one engine finding from it added to the
  constraints (bulk loads and added columns).
- 2026-12-25: the document index is in scope. The first drafts left it per
  worktree, which was a boundary drawn around the code graph's crate and
  not a finding. The user decided that the document index and the vectors
  are shared. Added "The document index", Phase 5, open questions 8 and 9.
  Also corrected which phase the cost bars gate (Phase 3).
