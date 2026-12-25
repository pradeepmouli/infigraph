# One Graph Per Repository Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The linked worktrees of one repository share one graph store, one document index, one set of vectors and one daemon, with each file version stored once and every answer confined to the worktree that asked.

**Architecture:** Each worktree is a *view* with a bit. Every row and edge of the code graph carries `views`, and every statement keeps a row only when its view's bit is set. Rows that belong to a file are keyed by the file's content, so the same file in five worktrees is one set of rows with five bits. The work lands in five parts, each shippable alone: the scope in every query (no behavior change), versioned keys, the shared store and daemon, shared sidecars, then the shared document index.

**Tech Stack:** Rust; the embedded graph engine (`kuzu` alias of `lbug` 0.23.1); Cypher as text through `GatedConnection::query` and `QueryExec::query_rows`.

**Spec:** `docs/superpowers/specs/2026-12-22-one-graph-per-repo-design.md`

## How to read this plan

Five parts, one per phase of the spec. **Part 1 is planned to the task.** Parts 2 to 5 are planned to the decision: the types, names, file layout, tests and gates are fixed here, and each gets its steps written out against the code as the part before it left it. Part 3 does not start until the cost bars in the spec are met on a real machine.

## Global Constraints

- Branch off `feat/hardening`; PRs target `feat/hardening`. One PR per part, Part 1 may be several.
- Embedded engine behind the daemon only. `graph/neo4j_backend.rs`, `graph/cozo_store.rs`, `multi/combined.rs` are not scoped and not changed, beyond what a trait signature forces. The docs graph (`infigraph-docs`) is left alone by Parts 1 to 4 and is the subject of Part 5.
- An answer for a view returns nothing from another view. A leak is a failed build, not a known limit.
- `id` keeps its meaning and its text in every part. What a tool prints does not change.
- At most 62 views per store (`views` is `INT64`; bits 0 to 61).
- A repository with no linked worktrees behaves as today in every part.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass on every commit.
- No test is skipped, ignored or quarantined to get a part green.

## What was tried in the engine before writing this

In a throwaway program against lbug 0.23.1 on Linux:

- `ALTER TABLE T ADD views INT64 DEFAULT 1` works on node and on rel tables; existing rows read 1.
- `(x.views & 1) <> 0`, `x.views | 2` and `SET x.views = x.views | 2` work on nodes and rels.
- A variable-length pattern takes a per-hop filter: `-[e:C|D* 1..3 (r, n | WHERE (r.views & 1) <> 0)]->` follows only edges that pass it.
- **`COPY T FROM file` with no column list fails once the table has a column the file lacks** ("expected 2 values per row, but got 1"), for node and rel tables alike. `COPY T (id) FROM file` works and fills the default. So every bulk load must name its columns or write `views`, and a binary built before Part 1 cannot bulk-load into a migrated graph.

Task 1 turns these into tests so that an engine upgrade that changes one of them fails loudly.

## Review Focus

- **A query added later without the scope.** Expected: the build fails. Pinned by the leak fixture (Task 6) and the source guard (Task 7).
- **A binary from before this change opening a migrated graph** (a daemon and an MCP worker of different builds during an upgrade). Its bulk loads would fail on the new column. Expected: it refuses the graph by schema version with the existing message, and never half-writes. Pinned in Task 2.
- **Edge tables created by language plugins before the migration** (`ensure_custom_edge_table`). They have no `views`, and `r.views` on them is a binder error, not an empty result. Expected: the migration adds the column to every rel table present, not only the built-in ones. Pinned in Task 2, beside `tests/edge_tables_on_an_old_graph.rs`.
- **Paths of several hops** (`transitive_impact`, type hierarchies). A filter on the end node alone lets a path pass through another view's edge. Expected: the filter is on every hop. Pinned in Task 6 by a fixture path that only connects through a foreign edge.
- **Counts and aggregates** (`stats`, coverage, rankings). They return one row whatever they counted, so a leak is silent. Expected: the fixture asserts the numbers, not only the absence of foreign ids. Pinned in Task 6.

---

# Part 1: the scope in every statement, one view

Ships alone. After it, every row has `views = 1`, every statement carries its scope, and nothing behaves differently.

### Task 1: Pin the engine behavior the design leans on

**Files:**
- Create: `crates/infigraph-core/tests/engine_scope_assumptions.rs`

- [ ] Write five tests on a bare temporary database (the style of `tests/lbug_pin.rs`), one per bullet of "What was tried in the engine": `alter_adds_a_defaulted_column_to_node_and_rel_tables`, `bitwise_and_or_work_in_where_and_set`, `a_variable_length_pattern_filters_every_hop`, `copy_without_a_column_list_fails_on_a_table_with_an_extra_column`, `copy_with_a_column_list_fills_the_default`.
- [ ] Run: `cargo test -p infigraph-core --test engine_scope_assumptions`. Expected: 5 passed.
- [ ] Commit.

### Task 2: `views` on every table

**Files:**
- Modify: `crates/infigraph-core/src/graph/schema.rs` (`CREATE_SCHEMA`, `MIGRATIONS`, `SCHEMA_VERSION` 1 to 2, `ensure_custom_edge_table`)
- Modify: `crates/infigraph-core/src/graph/store.rs` (the open path that runs migrations)
- Test: `crates/infigraph-core/tests/edge_tables_on_an_old_graph.rs`, `crates/infigraph-core/tests/schema_views.rs` (new)

**Interfaces:**
- Produces: `schema::SCOPED_NODE_TABLES: &[&str]` = Symbol, Module, File, Folder, Statement, Concern, ConfigBinding, Cluster, Dependency, ExternalRef. `schema::add_views_to_present_rel_tables(conn: &GatedConnection<'_>) -> anyhow::Result<usize>` (the number of tables altered).

- [ ] Tests first, in `schema_views.rs`: `a_new_graph_has_views_on_every_node_and_rel_table`; `an_old_graph_gains_views_and_every_existing_row_reads_one`; `a_plugin_edge_table_made_before_the_migration_gains_views`; `opening_twice_alters_nothing_the_second_time`.
- [ ] Add `views INT64 DEFAULT 1` to every table in `CREATE_SCHEMA` except `GraphMeta`, and to the table `ensure_custom_edge_table` creates.
- [ ] Add one `ALTER TABLE <T> ADD views INT64 DEFAULT 1` per built-in table to `MIGRATIONS`. For rel tables not named there, `add_views_to_present_rel_tables` lists the rel tables that exist (`present_edge_tables` shows how) and alters those lacking the column; call it from the open path after `MIGRATIONS`.
- [ ] Bump `SCHEMA_VERSION` to 2. Find how an older binary treats a newer `schema_version` (start at the read in `graph/store.rs`). If it opens and writes, that is the Review Focus hazard: add the refusal there with a test `a_binary_that_knows_schema_one_refuses_schema_two`, using the storage-version refusal beside it as the model for the message. If it already refuses, add only the test.
- [ ] Run the two test files and `cargo test -p infigraph-core --lib graph::`. Commit.

### Task 3: `Scope`

**Files:**
- Create: `crates/infigraph-core/src/graph/scope.rs`
- Modify: `crates/infigraph-core/src/graph/mod.rs` (export)

**Interfaces:**
- Produces:

```rust
/// The view a statement runs for. There is no default: a caller that has no
/// scope cannot build a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scope { bit: i64 }

impl Scope {
    /// The only view of a store that has one. Used wherever a second view
    /// cannot exist yet; Part 3 removes every use outside tests.
    pub const SOLE: Scope;
    pub fn of_view(number: u8) -> anyhow::Result<Scope>;   // 0..=61, else Err
    pub fn bit(self) -> i64;
    /// `(s.views & 4) <> 0` for one node or edge variable.
    pub fn holds(self, var: &str) -> String;
    /// `holds` for each variable, joined with ` AND `.
    pub fn holds_all(self, vars: &[&str]) -> String;
    /// The per-hop filter of a variable-length pattern:
    /// `(r, n | WHERE (r.views & 4) <> 0)`.
    pub fn each_hop(self) -> String;
}
```

- [ ] Tests in the module: `of_view` accepts 0 and 61 and refuses 62; `holds("s")` for view 2 is exactly `(s.views & 4) <> 0`; `holds_all(&["a","r"])` joins with ` AND `; `each_hop` is exactly the string above; `SOLE.bit() == 1`.
- [ ] Implement. Run `cargo test -p infigraph-core --lib graph::scope`. Commit.

### Task 4: Writes stamp `views`

**Files:**
- Modify: `crates/infigraph-core/src/graph/store_parquet.rs`, `store_bulk.rs`, `store_write.rs`, `store_util.rs`, `kuzu_backend.rs`, `crates/infigraph-core/src/scip/mod.rs`, and every other non-test `CREATE (` or `COPY ` on the code graph (find them with `rg -n "CREATE \(|COPY " crates/infigraph-core/src`, leaving out the three unscoped files named in Global Constraints)

**Interfaces:**
- Consumes: `Scope` (Task 3).
- Produces: every function that inserts a row or an edge takes `scope: Scope` and writes `views = scope.bit()`.

- [ ] Test first, in `crates/infigraph-core/tests/schema_views.rs`: `every_row_and_edge_written_by_an_index_carries_the_scope_bit`: index the fixture project, then for each table in `SCOPED_NODE_TABLES` and each rel table present assert no row has `views <> 1`. Then the same after an incremental update of one file, after a SCIP import where the fixture has one, and after a bulk load of more than 100 files (the `COPY` path).
- [ ] Bulk loads: every Parquet and CSV writer adds a `views` column, and every `COPY` names its columns. No load relies on the default.
- [ ] Single inserts and `UNWIND` inserts: add `views: {bit}`.
- [ ] Edge restore after an update (`IncomingEdges`, `upsert_files_bulk`): the restored edge keeps the `views` it was captured with. Capture it.
- [ ] Run the test, then `cargo test -p infigraph-core --test index_op --test extract_pipeline --test daemon_kuzu_e2e`. Commit.

### Task 5: Reads carry the scope

This is the bulk: about 330 statements in `infigraph-core` and a handful in `infigraph-cli` and `infigraph-mcp`. Split it into commits by module, in this order, each leaving the build green: `graph/queries.rs`; `graph/kuzu_backend.rs` and `graph/daemon_kuzu_backend.rs`; `graph/store.rs`, `store_util.rs`, `store_write.rs`; `resolve/`; `scip/`; then the analysis modules one at a time (`review`, `export`, `patterns`, `viz`, `multi/cross_service.rs`, and the rest `rg -c "MATCH \(" crates/infigraph-core/src` lists); then `infigraph-cli` and `infigraph-mcp`.

**Files:**
- Modify: as listed above.
- Modify: `crates/infigraph-core/src/graph/backend.rs` (`GraphBackend`), `graph/queries.rs` (`GraphQuery`)

**Interfaces:**
- Consumes: `Scope` (Task 3).
- Produces:
  - `GraphQuery::new(conn: &GatedConnection, scope: Scope)` and `GraphQuery::new_with(exec: E, scope: Scope)`. The scope is a field; every method uses it.
  - `GraphBackend::scope(&self) -> Scope`, a required method. A backend value is a handle for one view. `KuzuBackend` and `DaemonKuzuBackend` hold a `Scope` given at construction; the Neo4j and Cozo backends return `Scope::SOLE` and do not use it.
  - Any free function that builds Cypher from a bare `&GatedConnection` gains a `scope: Scope` parameter.

**The rule for where the predicate goes** (state it once in the `scope.rs` module doc and follow it everywhere):

1. A node found by scanning a label or by a property gets `scope.holds(var)`.
2. An edge that can join two files (every `Symbol`-to-`Symbol` table, `IMPORTS`, `DEPENDS_ON`, `MEMBER_OF`, `EXTERNAL_CALL`, plugin edge tables) gets `scope.holds(var)` on the edge. Name the edge variable where it had none.
3. An edge inside one file's rows (`DEFINES`, `CONTAINS`, `HAS_STATEMENT`, `HAS_CONCERN`, `HAS_CONFIG`, `CONTAINS_FILE`, `CONTAINS_FOLDER`) needs none when one end is already scoped.
4. A variable-length pattern gets `scope.each_hop()`.
5. `OPTIONAL MATCH` and each branch of a `UNION` are scoped on their own.

Two invariants make rules 2 and 3 enough, and Part 3's writer has to keep them: an edge that has a view's bit has both ends with that bit; the rows of one file version always have the same bits.

- [ ] For each module in the order above: add the scope to its statements by the rule; thread `Scope` to the call sites (`Scope::SOLE` at the top of each chain in this part); run that module's tests; commit.
- [ ] `raw_query` and the MCP Cypher tool: add `scope::prepare_caller_cypher(cypher: &str, scope: Scope, views_in_store: usize) -> anyhow::Result<String>`. It replaces the token `$view_bit` with the bit. With one view it accepts any query. With more than one it refuses a query that lacks the token, with a message that shows a one-line example. Tests: accepts without the token at one view; replaces the token; refuses at two views; the message names `$view_bit`.
- [ ] After the last module: `cargo test --workspace --no-default-features` and compare the failures with `feat/hardening` at the commit this branched from. Expected: no test fails here that passes there.

### Task 6: The leak fixture

**Files:**
- Create: `crates/infigraph-core/tests/common/two_views.rs`
- Create: `crates/infigraph-core/tests/scope_leak.rs`
- Create: `crates/infigraph-mcp/tests/scope_leak.rs`

**Interfaces:**
- Produces: `two_views::build() -> TwoViews { dir, store, a: Scope, b: Scope }`. View A is the indexed fixture project with bit 1. View B is written by hand with bit 2: its own files, symbols, calls, statements, a cluster and a dependency, every id prefixed `zz_foreign/` so that any foreign row is recognizable in any output. It also holds one edge with bit 2 from an A symbol to an A symbol, and one chain A-symbol to B-symbol to A-symbol whose edges have bit 2, so that a path or a count that ignores the edge's bit is caught even when both ends are A's.

- [ ] `scope_leak.rs`: one test per `GraphBackend` read method and per public `GraphQuery` method, generated from a table of (name, call) so that the table is the inventory. Each asserts: nothing in the result contains `zz_foreign/`; for the methods that count, the number equals the number from a store that holds only view A; for callers, callees, impact and hierarchy, the results equal view A alone (this catches the bit-2 edge between A symbols).
- [ ] A test that the table is complete: it lists the methods of `GraphBackend` by reading `graph/backend.rs` and fails if one is missing from the table, with the method's name.
- [ ] `infigraph-mcp/tests/scope_leak.rs`: the same store, every tool through `dispatch_tool`, with a table of (tool name, arguments). Each asserts no `zz_foreign/` in the output. A completeness test compares the table with the tool names in `dispatch_tool`'s `match`.
- [ ] Run both. Expected at this point: all pass. Then break one query on purpose (remove one predicate in `callers_of`), see the fixture fail by name, and restore it. Commit.

### Task 7: The source guard

**Files:**
- Create: `crates/infigraph-core/tests/scope_guard.rs`

- [ ] In the style of `tests/gate_guard.rs`: walk the non-test Rust sources of `infigraph-core`, `infigraph-cli` and `infigraph-mcp`, leaving out the three unscoped files. For each statement text that contains `MATCH` and a scoped label (`:Symbol`, `:Module`, `:File`, and the rest of `SCOPED_NODE_TABLES`), require either `views` in the same statement or an entry in an `ALLOWED` list of (file, snippet, reason). The test prints every offender with its file and line.
- [ ] The `ALLOWED` list starts with the statements that are right without a predicate (schema checks, the migration, whole-store maintenance such as compaction and census). The test asserts the list's length, so adding to it is a visible change in review.
- [ ] Run. Fix what it finds. Commit.

### Task 8: Cost, and close the part

- [ ] Run the measurements in `graph/store_bench.rs` and `tests/index_perf.rs` on this branch and on the commit it branched from. Record both in the PR. Expected from the cost program's first run: scans about a third slower, lookups and hops within a fraction of a millisecond.
- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`.
- [ ] Open the PR for Part 1 as a draft against `feat/hardening`.

---

# Part 2: versioned keys

Ships alone. Still one view per store. An id-scheme bump, so every graph is rebuilt once on upgrade.

**Decisions**

- **Keys.** `Symbol`, `Module`, `File` and `Statement` get a new primary key `key STRING`; `id` stays as an ordinary column with today's text. `key` is `{id}@{h}` where `h` is the first 16 hex characters of the file's SHA-256 (`Module.content_hash` keeps all 64). If a path ever has two contents with the same 16 characters, the second one's rows use all 64; the writer detects this by comparing the full hash on the existing `Module` row.
- **Rows computed over a whole checkout** (`Cluster`, `Dependency`, `Concern`, `ConfigBinding`, `ExternalRef`, and symbols with `file = '(external)'`): `key` is `v{view number}:{id}`. Their writers wipe and rewrite the rows of their own view only.
- **`View` table.** `View(number INT64, root STRING, ast_generation INT64, scip_generation INT64, PRIMARY KEY(number))`. `GraphMeta` keeps `schema_version` and `id_scheme` only. `GraphQuery::generation(field)` reads the row of its scope. Every place that bumps a generation bumps the view's.
- **`ViewMap`.** `graph/view_map.rs`: `pub struct ViewMap { hash_of: HashMap<String, String> }` (path to `h`), with `pub fn load(exec: &impl QueryExec, scope: Scope) -> Result<ViewMap>` (from the view's `Module` rows), `pub fn key_of(&self, id: &str) -> Option<String>` (the path is the text before the first `::`, or the whole id for a file or module), `pub fn set(&mut self, path: &str, h: &str)` and `pub fn remove(&mut self, path: &str)`. The store holds one per view; writes update it in the same critical section as the rows.
- **Lookups by id.** Every statement that finds a row by `id = '...'` on a keyed table goes through `key_of` and matches on `key`. An id the map does not know returns nothing, without a query. The source guard gains a rule: `{id:` or `.id =` on a keyed label needs an `ALLOWED` entry.
- **Sidecars** stay keyed by `id` in this part (one view per store, so ids are still unique).
- **`ID_SCHEME`** 5 to 6. The existing "older scheme means a whole rebuild" path does the migration.
- **`complete`.** `Module` gains `complete BOOLEAN DEFAULT false`, set true in the last transaction of the batch that wrote the version. Nothing reads it until Part 3; writing it now keeps the bulk path's shape stable.

**Tests**

- The whole of Part 1's leak fixture, rebuilt with keys.
- Equivalence: `infigraph-cli/src/bin/golden_export.rs` output for the fixture projects is byte-identical before and after this part (it prints ids, never keys).
- `an_id_the_view_does_not_hold_returns_nothing_and_runs_no_query` (count statements through a counting `QueryExec`).
- `two_contents_sharing_sixteen_characters_get_distinct_keys` (force it with a stubbed hash).
- `a_clustering_run_rewrites_only_its_views_clusters`.
- Upgrade: a graph at scheme 5 is rebuilt, and every id it answered before it answers after.

---

# Part 3: one store per repository

Does not start until the spec's bars are met on a real machine. Behind a setting, off by default.

**Decisions**

- **Setting.** `[graph] shared_worktrees` (default `false`; env `INFIGRAPH_GRAPH_SHARED_WORKTREES`), read per repository. Turning it off rebuilds per-worktree graphs on next use.
- **Where the store lives.** `<git common dir>/infigraph/` (`worktree::git_common_dir`). It is outside every working tree, it exists exactly once per repository, and every worktree can find it without a pointer file. Each worktree's own `.infigraph/` keeps what stays per view until Parts 4 and 5 share it (vectors, clone bodies, BM25 cache, the docs store and its files), and keeps `dirty.log` and the settings for good.
- **Protocol.** `ReadRequest` and every write request gain `root: PathBuf` (`#[serde(default)]`; an absent root means the daemon's first view, so an older client of a single-worktree repository keeps working). The socket name comes from the store path. Bump the protocol version the stale-build self check compares.
- **View registry.** `daemon/views.rs`: `pub struct ViewRegistry`, with `pub fn scope_for(&mut self, root: &Path) -> Result<Scope>` (an unknown root that is a worktree of this repository gets the lowest free number; the 63rd is refused with a message, and that client falls back to a private graph), `pub fn remove(&mut self, root: &Path) -> Result<()>`, `pub fn roots(&self) -> Vec<PathBuf>`. Backed by the `View` table.
- **Adding a view.** Start from the view whose `HEAD` is the nearest ancestor of the new worktree's (fall back to view 0): one statement per table sets the new bit where the source's is set (`views = views | bit`), nodes first, then rels. Then the ordinary scan finds the files that differ and drains them. Measured in the cost program at 7.7 s for 200,000 symbols and 800,000 calls.
- **Removing a view.** Clear the bit on rels, then nodes; delete what is left with `views = 0`; delete the `View` row. Called by `infigraph worktree clean`, and at daemon start for a registered root that no longer exists.
- **Writes.** As the spec's "Writes", steps 1 to 5. A version whose `Module.complete` is false is treated as absent and written again. The two invariants of Part 1, Task 5 are asserted in debug builds after every drain.
- **SCIP.** An import's enrichment of an existing row (docstring, `scip_id`, parent, visibility) is written to the shared row, and the import then bumps the generation of every view whose bit is on a row it touched (one query for the union of those rows' `views`). Symbols only SCIP finds, and SCIP's edges, are written with the importing view's bit; a later import in another view adds its bit to the same rows.
- **One writer, several views.** The drain works in chunks of at most 100 files and, between chunks, runs the oldest pending drain of another view if there is one.
- **`index --full` in one worktree** removes and re-adds that view in place. Whatever replaces the graph file (id-scheme rebuild, compaction, snapshot restore, fall back to a previous graph) acts on the store, rebuilding the asking view first and re-adding the others as views.
- **Direct mode** (`INFIGRAPH_BACKEND=kuzu`, the direct-read path) refuses a store with more than one view, naming the daemon backend.
- **Growth gate and compaction check.** Baselines become the store's. Thresholds are set from the churn measurement below, not guessed.

**Gate: extend the cost program first**

`crates/infigraph-core/examples/shared_graph_cost.rs` gains two measurements, and the spec's bars are checked with a real checkout's counts on macOS:

- `--churn N`: N single-file edits spread over the views, then size on disk after a checkpoint. Bar: under twice one checkout.
- `--contend`: a one-file edit in one view while another drains 900 files in chunks of 100. Bar: visible within 5 seconds.

**Tests**

The spec's list, plus: `a_scip_import_moves_the_generation_of_every_view_holding_an_enriched_row`; `a_request_with_no_root_is_served_as_the_first_view`; `a_sixty_third_worktree_is_refused_and_falls_back`; `a_root_that_vanished_is_removed_at_start`; `a_crash_between_the_loads_and_the_last_transaction_leaves_no_trusted_half_version` (kill after the `COPY`s, reopen, a second view reaches the hash and writes it again); `a_small_edit_is_not_held_behind_a_large_drain`.

---

# Part 4: shared sidecars

**Decisions**

- Vectors and clone bodies are keyed by `key` and held once per store, in the store directory. The base-and-delta layout of the vector file is unchanged.
- A search for a view filters hits through that view's key set: a `HashSet<u64>` of key hashes, rebuilt when the view's generation moves. The index is asked for more hits than wanted, by the share of the store the view does not hold, bounded as `HNSW_OVERSAMPLE` is today.
- The BM25 cache stays per view. It is built from one view's symbols and is small next to the vectors.
- A view's update embeds only keys the store does not already have.

**Tests**

- The leak fixture, extended to semantic and hybrid search: no hit from view B for view A, for the exact scan and for the index.
- `a_second_view_reaching_an_embedded_version_embeds_nothing`.
- `removing_a_view_drops_only_vectors_no_other_view_holds`.

# Part 5: the shared document index

Needs Part 3 (the daemon serves several roots; `ViewRegistry`) and, before any of it, the change that stops the document index growing: chunk and link ids from the heading path, `Chunk.content_hash` as the chunk's own hash, and a store write that touches only rows that changed. Part 5 builds on those ids and that write; it does not redo them.

**Decisions**

- **5a, scope, one view.** `views INT64 DEFAULT 1` on `Document`, `Chunk`, `Source`, `CodeLink`, `CodeLinkScan`, `DocAck`, `PipelineCore`, every `Pipeline_{plugin}` table and every rel table. `DocBackend` gains `scope(&self) -> Scope`; every statement in `store.rs`, `query.rs`, `code_link_store.rs`, `ack_store.rs` and `combined.rs` renders the predicate through the same helper as the code graph. The source guard of Part 1 gains the docs crate. No change in behavior. Can ship before Part 3.
- **5b, keys.** `Document` keyed `{id}@{hash}` by its content hash. `Chunk` and `CodeLink` keyed `{id}@{hash of own text}`. New node tables `ChunkPlace(vkey, idx, start_offset, end_offset, page, views)` and `CodeLinkPlace(vkey, line_start, line_end, views)`, keyed `v{n}:{id}`, hold the integers; the columns leave `Chunk` and `CodeLink`. `CodeLinkScan` is keyed as its document is. `PipelineCore`, its plugin tables and `DocAck` are keyed `v{n}:{id}`. `HAS_CHUNK` is no longer written; the group export reads membership from `doc_file` and the bit. A docs schema version is added, and an older build refuses a newer store as the code graph does. One rebuild of the docs store.
- **5c, one store.** `<git common dir>/infigraph/docs.kuzu`, opened by the repository's daemon, with the view numbers of the code store's registry. The docs watcher subscribes per root and its writes go through the one docs writer, in chunks, yielding between views as the code drain does. Prune, `clean-docs`, `reindex-docs` and the `DEPENDS_ON` rebuild act on one view. Adding a view sets the new bit where the source view's is set and indexes the documents that differ; `worktree init` stops copying the docs store and its files. Confluence: one cursor per repository; a page's rows carry the bit of every view with docs switched on; cross-reference links are written per view. Every id of a file inside the worktree is relative to its root (check the manifest stubs' ids, which are the manifest scan's paths as given). Behind the same setting as Part 3.
- **5d, vectors and search.** One `docs_embeddings.bin`, one search index and one BM25 cache in the store directory, keyed by chunk key. A view's update embeds only keys the store does not hold. Search filters to the view's key set and oversamples as Part 4 does. Freshness is judged per store, not by one checkout's file times.
- **Gate.** Before 5b: the growth test of the document index fix shows whether an integer column updated in place leaves dead space. If it does, `ChunkPlace` and `CodeLinkPlace` are replaced by positions relative to the heading on the shared rows, and this part is re-planned before it is built.

**Tests**

- The leak fixture for docs: two views with disjoint documents; every `DocBackend` read, every docs MCP tool, lexical, semantic and hybrid search.
- `a_document_shared_by_two_views_is_one_row_and_is_embedded_once`.
- `an_edit_to_one_entry_writes_one_chunk_row_and_changes_nothing_in_the_other_view`.
- `an_entry_inserted_in_one_view_leaves_the_other_views_offsets_alone`.
- `stored_rows_stay_near_live_rows_after_edits_spread_over_views` (the growth test, with views).
- `a_confluence_page_is_stored_once_for_every_view`.
- `an_acknowledgement_in_one_view_does_not_apply_in_another`.
- `removing_a_view_leaves_no_docs_row_with_no_view`.

---

## What this plan does not decide

Left open in the spec and still open here; each has the default this plan builds if nobody says otherwise:

1. Caller-written Cypher at more than one view: refused without `$view_bit` (Part 1, Task 5).
2. One code path for every repository, including those with no linked worktrees.
3. SCIP edges are seen only by the view that ran the import.
4. One corrupt store stops every worktree until the asking view is rebuilt.
5. "Same answer as today" means an index made by `worktree init`.
6. Sharing needs the daemon backend.
7. The wait behind another view's writes: 5 seconds.
8. Acknowledgements of stale documents are per worktree.
9. Where a chunk sits is a row per view and chunk, unless the growth test says integer updates leave dead space.
