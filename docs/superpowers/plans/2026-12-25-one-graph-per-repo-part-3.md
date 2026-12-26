# One Graph Per Repository, Part 3: One Store Per Repository

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The linked worktrees of one repository are views of one graph store, served by one daemon, behind `[graph] shared_worktrees` (off by default).

**Architecture:** Part 3 of `2026-12-22-one-graph-per-repo.md`, written against the code as Part 2 left it. It lands in four steps, each a PR of its own and each shippable alone: (A) the store knows its views; (B) writes share file versions between views; (C) one daemon serves several roots; (D) the setting, the store's place on disk, and the commands that add, remove and rebuild views. Until D's setting is on, every store has one view and behaves as today.

**Tech Stack:** Rust; the embedded graph engine (`kuzu` alias of `lbug` 0.23.1); Cypher as text through `GatedConnection`.

**Spec:** `docs/superpowers/specs/2026-12-22-one-graph-per-repo-design.md` (sections Views, Writes, Resolution and SCIP, Operations on the whole store, Backends, The daemon, Failure).

## The gate was met

The spec's bars were checked on macOS (14 cores) with a real repository's counts (4,777 files, 695,254 symbols, 333,293 call edges, 9 indexed checkouts), on a quiet machine, with the program in `crates/infigraph-core/examples/shared_graph_cost.rs`:

| Bar | Result |
| --- | --- |
| symbol by id, callers, callees: 2x or under 1 ms | at most 0.23 ms p50 |
| symbols by name, symbols in a file: 1.5x | 1.15x, 1.14x |
| one file edited: 1.5x | 1.24x |
| most called, whole graph: 2x | 0.53x |
| a new view added: under 60 s | 4.1 s |
| shared store: under 2x one checkout | 1.29x as loaded, 1.47x after 500 edits |
| waiting edit visible: within 5,000 ms | 1,189 ms at worst |

What that run does not show, and Step D's growth thresholds must not assume: how much of the growth after edits is rows that views really hold apart (expected, and bounded by how far the worktrees differ) and how much is space the engine does not give back. See "Growth" under Step D.

## What the code gives, as Part 2 left it

- `Scope` (`graph/scope.rs`) carries a view number and a bit; `Scope::of_view(n)` exists. Every production handle is built with `store.sole_scope()` (view 0) or learns it through `sole_scope_behind`.
- `GraphStore.key_maps` holds a `ViewMap` per view number, loaded from that view's `Module` rows. One `key_epoch` for all views.
- `GraphMeta` is one row per graph: `ast_generation`, `scip_generation`, `schema_version`, `id_scheme`. `SCHEMA_VERSION` is 3. The generation is bumped at five sites and read through `read_generation_field` and `Q::generation`.
- `bump_ast_generation_conn` finds the project root as the graph file's grandparent. `ConfigScope::of_infigraph_dir` gives project scope only for a directory named `.infigraph`. Both break for a store that is not at `<root>/.infigraph/`.
- The daemon has no struct: its state is the local variables of `run_write_coordinator(root, ..)` (`daemon/mod.rs`), one of each (queue, watcher, drain in flight). No frame of the protocol carries a root. The endpoint name is a hash of the root. `queue.drain()` takes everything queued, with no cap.
- A drain is not one transaction: removals autocommit; an upsert of more than 100 files is a delete transaction, bulk loads outside a transaction, then a restore transaction.
- A daemon full reindex builds a new file from one root's files and swaps it in.
- Tests: `tests/common/two_views.rs` builds a three-view graph with no daemon; `tests/common/daemon.rs` runs a real coordinator in a thread; `tests/scope_guard.rs` and `tests/scope_leak.rs` cover every statement.

## Global Constraints

- Branch off `feat/versioned-keys` until it merges, then `feat/hardening`. One PR per step.
- With one view in a store, every answer, every file written and every message is what it is before this part. Each step's tests include that.
- An answer for a view returns nothing from another view. `tests/scope_leak.rs` grows with every new read.
- `id` keeps its meaning. What a tool prints does not change.
- At most 62 views per store.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass on every commit. No test is skipped, ignored or quarantined.
- Tests run with `INFIGRAPH_BACKEND=kuzu` and `--no-default-features` where the model download is not reachable.

## Review Focus

1. **A view reads another view's generation.** A cache keyed by generation would serve one worktree's stale answer after another worktree's write, or be thrown away on every write anywhere. Each view has its own counter and each cache keys by view and generation.
2. **A half-written file version is trusted by a second view.** Covered by `complete` and its crash tests (see "The step after B as built"). What it does not cover is said there: the calls a write's caller resolves after the write.
3. **Removing a view deletes a row another view holds.** The removal clears a bit and deletes only rows left with none; the test removes each view of the fixture in turn and compares the others' answers before and after.
4. **An older binary opens a store with a `View` table and several views.** It must refuse by schema version, as it does for versioned keys.
5. **A request with no root reaches a daemon that serves several.** It is served as the store's first view and never as "any view".

---

# Step A: the store knows its views

No behavior change. One view per store in production. Schema version 4.

### Task A1: the `View` table and per-view generations

**Files:**
- Modify: `crates/infigraph-core/src/graph/schema.rs` (DDL, `SCHEMA_VERSION = 4`, migration)
- Modify: `crates/infigraph-core/src/graph/store.rs` (`bump_ast_generation`, `stamp_scip_generation`, `read_generation_field`)
- Modify: `crates/infigraph-core/src/graph/queries.rs` (`Q::generation`)
- Test: `crates/infigraph-core/tests/view_table.rs`

**Interfaces:**
- Produces: node table `View(number INT64, root STRING, ast_generation INT64, scip_generation INT64, PRIMARY KEY(number))`. `GraphStore::bump_ast_generation_conn(&self, conn, witness, scope: Scope) -> Result<i64>`; `GraphStore::stamp_scip_generation_conn(.., scope, enriched)`; `GraphStore::current_ast_generation_in(&self, scope: Scope) -> Result<i64>`; `current_scip_generation_in`. `Q::generation(field)` reads the `View` row of the handle's scope.
- `GraphMeta.ast_generation` and `scip_generation` stay as columns (an engine column cannot be dropped cheaply) and are no longer read or written once the graph is at schema 4.

- [ ] Test `a_fresh_graph_has_view_zero_at_generation_zero`: open a new store; `MATCH (v:View) RETURN v.number, v.root, v.ast_generation` gives one row `(0, '', 0)`.
- [ ] Test `a_graph_from_schema_3_keeps_its_generations_in_view_zero`: build a store, set `GraphMeta.ast_generation = 7, scip_generation = 5, schema_version = 3`, drop the `View` table, reopen as a writer; `View` row 0 reads `(7, 5)` and `schema_version` is 4.
- [ ] Test `a_bump_in_one_view_leaves_the_other_views_generation`: with the three-view fixture, bump view 1; view 0 and view 2 read what they read before.
- [ ] Test `a_scip_stamp_is_capped_by_its_own_views_generation`.
- [ ] Run them: FAIL (no `View` table).
- [ ] Implement. The migration runs in `init_schema` where the `views` column migration runs, under the same lock. Every caller of the bump and stamp passes the scope it already holds (five bump sites: `kuzu_backend.rs` twice, `store_write.rs`, `resolve/calls.rs` twice; one stamp site in `scip/mod.rs`).
- [ ] Run: PASS. Run `cargo test -p infigraph-core --test schema_views --test versioned_keys --test scope_guard --test scope_leak`. Commit.

### Task A2: an older build refuses a schema-4 graph, and a schema-4 reader of a schema-3 graph still works

**Files:** `graph/schema.rs`, `graph/store.rs` (the read-only open), test in `tests/view_table.rs`.

- [ ] Test `a_reader_of_a_schema_3_graph_reads_generations_from_graphmeta`: a read-only open cannot migrate; it reads the old columns until a writer has opened the graph.
- [ ] Test `the_schema_stamp_a_writer_leaves_is_4`.
- [ ] Implement `generation_source(conn) -> GenerationSource { View, GraphMeta }` decided once per store from the stamped schema version, as `has_keys` is. Commit.

### Task A3: `ViewRegistry`

**Files:**
- Create: `crates/infigraph-core/src/graph/views.rs`
- Test: `crates/infigraph-core/tests/view_registry.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct ViewRegistry { /* number -> canonical root, read from the View table */ }
  impl ViewRegistry {
      pub fn load(conn: &GatedConnection<'_>) -> Result<Self>;
      pub fn scope_of(&self, root: &Path) -> Option<Scope>;
      pub fn roots(&self) -> Vec<(u8, PathBuf)>;
      pub fn len(&self) -> usize;
  }
  impl GraphStore {
      /// The view of `root`, registering it under the lowest free number when it has none.
      pub fn register_view(&self, conn, witness, root: &Path) -> Result<Scope>;
      pub fn forget_view(&self, conn, witness, number: u8) -> Result<()>; // the row only
  }
  ```
- View 0's root is `''` until something registers a root for it; `register_view` on a store whose only view has root `''` gives that view the root and returns it.

- [ ] Tests: `the_first_root_takes_view_zero`; `a_second_root_takes_the_lowest_free_number`; `the_same_root_twice_is_one_view` (also through a symlinked path: roots are canonicalized); `a_freed_number_is_reused`; `the_sixty_third_view_is_refused_by_name` (error text names the limit and the root).
- [ ] FAIL, implement, PASS, commit.

### Task A4: add a view from another, remove a view

**Files:** `graph/views.rs`; `graph/schema.rs` (`KEYED_NODE_TABLES`, the list of view-keyed tables); test `tests/view_registry.rs`.

**Interfaces:**
- Produces:
  ```rust
  impl GraphStore {
      /// Sets `to`'s bit on every node and edge that holds `from`'s bit, nodes first.
      /// Rows a view computes for itself (keyed `v{n}:`) are not copied.
      pub fn copy_view(&self, conn, witness, from: Scope, to: Scope) -> Result<u64>;
      /// Clears the bit on edges, then nodes; deletes what is left with `views = 0`;
      /// deletes the view's own rows (`v{n}:` keys); drops its key map.
      pub fn clear_view(&self, conn, witness, view: Scope) -> Result<u64>;
  }
  ```
- `copy_view` gives the new view the source's `ast_generation` and `scip_generation`, and publishes the source's `ViewMap` as the new view's.

- [ ] Test `a_copied_view_answers_every_named_query_as_its_source` (runs the queries of `scope_leak.rs` for both scopes and compares rows).
- [ ] Test `clearing_a_view_leaves_no_row_without_a_view_and_no_change_elsewhere` (for each of the fixture's three views in turn: snapshot the other two views' answers, clear, compare, and assert `MATCH (n) WHERE n.views = 0` and the same for every edge table return nothing).
- [ ] Test `a_cleared_views_own_rows_are_gone` (clusters, dependencies, concerns, config bindings, external refs keyed `v{n}:`).
- [ ] Test `the_two_invariants_hold_after_copy_and_clear` (an edge with a view's bit has both ends with it; a view holds at most one version of a path), with a public `GraphStore::check_view_invariants(conn, scope) -> Result<Vec<String>>` that Step B asserts after every drain in debug builds.
- [ ] FAIL, implement, PASS, commit.

### Task A5: direct mode and the caller's Cypher at more than one view

**Files:** `graph/kuzu_backend.rs` (`open`, `open_read_only`), `graph/backend.rs` (`views_in_store`), `graph/observe.rs`; tests in `tests/view_registry.rs` and `tests/graph_queries.rs`.

- [ ] Test `direct_mode_refuses_a_store_with_two_views`: `KuzuBackend::open` on the fixture store returns an error naming the daemon backend; with one view it opens as today.
- [ ] Test `views_in_store_counts_the_view_table` and `caller_cypher_without_the_view_bit_is_refused_at_two_views` (the refusal exists since Part 1; it has had nothing to count).
- [ ] The fixture-only constructor `KuzuBackend::from_store(..).in_view(scope)` stays, for tests.
- [ ] FAIL, implement, PASS, commit.

### Task A6: close the step

- [ ] `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets --no-default-features -- -D warnings`.
- [ ] Core unit tests and every core, CLI, MCP and docs suite, compared with the list of failures the base has here.
- [ ] `golden_export` on the fork's own crates folder before and after: identical files except the one unordered `LIMIT 1` noted in Part 2.
- [ ] Cost: a full index and a one-file edit timed before and after, optimized builds, quiet machine. The generation read moves to another table and must not show.
- [ ] Whole-branch review by a fresh reviewer; fixes each with a failing test first.

### Step A as built

Where the code departs from the tasks above, and why.

- **Generation source (A2).** No per-store flag. A read asks the `View` row; if that statement fails, it asks `GraphMeta` and takes the answer only from a graph stamped below schema 4. A graph of schema 4 whose `View` read failed has no generation to give. One statement in the usual case; costs a second, failing statement per read on a graph no writer of this build has opened.
- **A view's own rows are copied (A4).** The tasks said rows keyed `v{n}:` are not copied. They are: a new worktree would otherwise have no clusters, dependencies, concerns, config bindings or out-of-tree symbols until its analyses ran again, where a copied `.infigraph` has them today. Each is written again under the new view's key, with the edges that touch it. Costs a copy whose time grows with those tables.
- **Counters on a copy.** A view with no past takes its source's counters. One that had already counted that far moves on by one, so a number it has used never comes back.
- **`KuzuBackend::open` takes the store's one view, whatever its number (A5)**, and refuses a store of several with a typed error (`SeveralViews`). `open_in_view` is the way in for a caller that looked its view up. The refusal, and the older one for a graph a newer build wrote, are recognised by `CodeIndex::init` as rules, not faults: before, a process without the open probe answered either with the recovery path and set the graph aside.
- **`forget_view` refuses a view that still holds rows**; `copy_view` refuses a source that has no row and a target that holds any.
- **Only `SCOPED_NODE_TABLES` are copied and cleared**, with every edge table that carries `views`. A structured table with a column of that name is the user's.

Left for later steps, on purpose:

- **Who adopts view 0.** The first root to register takes a root-less view 0, rows and all. Step D's migration of a checkout's graph to the shared place registers that checkout first.
- **Other default-scope opens**: the daemon's direct-read hatch, the structured carry, the group's combined graph and the read service still open a store as view 0. Step C gives each its root's view.
- **Older clients behind a newer daemon** read `GraphMeta`'s counters, which stop moving at the migration: wrong staleness wording and an extra SCIP import, no wrong rows. The build check between client and daemon is the guard.
- **`views_in_store` answers 1 when the registry cannot be read**, so caller Cypher without the view bit would pass on a shared store at that moment.
- **A rebuilt graph starts its counters at 0**, as it did on `GraphMeta`.
- **A read-only open of a graph from before the schema stamp** answers generation 0 until a writer opens it.

---

# Step B: writes share file versions

Planned to the decision; its tasks are written against the code as Step A leaves it.

- **`Module.complete BOOLEAN DEFAULT false`**, set true in the last transaction of the batch that wrote the version. `ViewMap` loads only complete versions. A version without it is written again by whoever reaches it.
- **Reaching an existing version.** In `upsert_file_conn` and the bulk path, before inserting a file's rows: if a complete `Module` with the same key exists, set this view's bit on that version's nodes and on the edges among them, and insert nothing. The file is still parsed, because its outgoing edges are resolved in this view.
- **Leaving a version.** Removal and replacement clear this view's bit on the version's edges, then nodes, and delete what is left with `views = 0`, in one transaction. Today's `DETACH DELETE` by path becomes this for every store, with one view or many.
- **Edges.** An outgoing or captured incoming edge that already exists between the same two rows gets this view's bit added; otherwise it is created with this view's bit alone.
- **Resolution** loads the symbol table with the bit test (it does since Part 1) and writes edges with the view's bit. Nothing else changes.
- **SCIP.** Enrichment of an existing row is written to the shared row. The import then bumps the generation of every view named in the union of `views` over the rows it touched. SCIP-only symbols and SCIP's edges carry the importing view's bit.
- **Invariants** (`check_view_invariants`) asserted after every drain in debug builds and in the tests below.

**Tests:** `two_views_that_differ_in_one_file_answer_as_private_indexes_do`; `a_second_view_reaching_a_version_inserts_no_symbol_rows`; `an_edit_in_one_view_changes_no_answer_in_another`; `a_version_left_incomplete_is_written_again_by_the_next_view`; `a_crash_between_the_loads_and_the_last_transaction_leaves_no_trusted_half_version`; `a_scip_import_moves_the_generation_of_every_view_holding_an_enriched_row`; `removing_a_file_another_view_holds_keeps_its_rows`; equivalence of every named query between one view of a shared store and a store of its own.

### Step B as built

Where the code departs from the lines above, and why.

- **A store of one view writes exactly as before.** The lines above said the new leave "becomes this for every store". It does not: every change in this step is behind one question, `GraphStore::several_views` (is more than one view registered). With one view, the writers delete and insert as they did, statement for statement. The answer is kept on the handle and dropped whenever a view's row may have been made or undone (a view registered or forgotten, a generation written, a rollback, a failed commit). A read of it that fails is the write's failure, never "one view": the one-view delete would take other views' rows with it.
- **Leaving a version** (`view_share::leave_files`). Rows only this view holds are deleted with their edges, as before. Rows another view holds keep their place: the view's bit comes off them and off each edge at them, and an edge no view is left on is deleted. The edge tables are read first and then named one by one, each way, because on lbug 0.23.1 one statement that updates edges of every table at once takes the engine down, and it deletes no edge matched without a direction.
- **Reaching a version** (`view_share::reach_versions`). The view's bit goes on the version's `Module`, `File`, `Symbol` and `Statement` rows and on `CONTAINS`, `DEFINES` and `HAS_STATEMENT`, for a whole batch at once and by key, so the cost follows the batch. One read per 500 files finds the symbols a version has that its extraction does not name (the ones only SCIP knows): they come with the version.
- **A batch on a store of several views goes the per-file way, in one transaction**: the rows of every file first, then the edges of every file, so an edge to a file later in the batch finds its target as it does in a bulk load. There is no bulk load on such a store, because a `COPY` can neither take a row that is there nor leave one in place. A large batch is therefore slower there than on a store of one view (a checkout of 187 files indexed from nothing, every file in common with another view: 24.7 s against 9.4 s for a bulk load, debug build), and it is one transaction whatever its size; neither is measured on a large repository yet. A statement the one-view writers pass over when it fails (the edges that tie a version's rows together, its statements) fails the write here: the engine ends a transaction at the first statement that fails, and what ran after it would commit one statement at a time. The import edges a bulk load ties among the files of its batch are written here too, in the cases where a store of its own would have bulk-loaded.
- **Edges another view wrote** are taken in `absent_edges`, so every writer that asks it shares: only for the pairs the view holds no edge for, only where the edge is the one edge of its table between the two rows (two views that each wrote their own would otherwise be read twice), and never for `TESTED_BY`, which each view derives for itself with a plain `CREATE`.
- **The passes over the whole graph.** Where a pass deleted a view's edges (taint flows, resolved targets, derived test edges, the SCIP heritage correction, the clear before re-resolution), it now lets go of them (`view_share::drop_edges`). Where a writer used `MERGE` with the view's bit (`SIMILAR_TO`, `CALLS_SERVICE`), the view first parts from an edge it holds together with another view (`view_share::part_from_shared_edges`). The edges these passes write are per view: once a pass has run in a copied view, the two views hold an edge each. The rows a view computes for itself (clusters, concerns, config bindings, dependencies, external references) were already per view.
- **Folders.** A folder is one row for every view with a file under it, and a view that meets it puts its bit on it. No view ever leaves a folder, as no folder is deleted on a store of one view.
- **SCIP.** The lines above said the symbols only SCIP knows carry the importing view's bit. They are keyed by their file's version, so they are the version's rows like any other: a second view importing the same index takes them (`view_share::take_rows`), and a view that reaches the version takes them without importing. Another view's generation moves when a row it holds really changes (docstring, moniker, parent or visibility), as soon as it does and not at the import's end. What a rewrite carries of the SCIP data (`ScipCarry`) goes only on rows that are the view's alone; a version it reached stands as it is. So a view can hold more SCIP data than a store of its own would after the same steps, never data of another version.
- **Not in this step: `Module.complete`.** It follows as a draft PR of its own on top of this one (schema 5), with its two tests. What this step does instead: every write on a store of several views is one transaction (a batch, a single file, a removal), so such a store gains no half-written version from its own writes. What is left open until then: a version half written by a bulk load on a store of one view that was cut off, which a second view later copies or reaches.
- **The invariants are asserted in the tests**, after every step, not after every drain in debug builds.

Left for later steps, on purpose:

- **A version other views hold is never extracted again.** A version is its path and the hash of its content. A view that indexes the same content again, by force or after an extractor fix, leaves the version and takes it back as the other views hold it. A store of one view has the same staleness until `index --full`; Step D's `index --full` for one view of a shared store has to say what it does about it (an extraction version in the key, or a forced write that replaces the rows for every holder).
- **Everything that replaces the graph file** (the daemon's full reindex and swap, compaction, the id-scheme rebuild, recovery) still knows one view: Step D.
- **The size of one batch's transaction** on a shared store is not capped.
- **A generation moved for another view** (after a SCIP import changed its rows) tells the embeddings of the store's root, not of that view's root: the root is still inferred from the store's path until Step D.
- **Counts an import reports** leave out the edges it took from another view.
- **A symbol only SCIP knows whose id carries an ordinal** (`name#2`) is taken by key; two imports that number such symbols differently would name different definitions by one key.

What "as a private index does" turned out to mean. A view is compared with a store of its own taken through the same indexes in the same order, not with a fresh index of the same files, because on the base branch the two already differ:

- An edit of a module drops the `IMPORTS` edges at it, and nothing writes them back. The per-file writer never writes an import edge at all (it matches a module by the bare name the import spells); only a bulk load does.
- When a function is removed, a caller in a file that did not change keeps no edge to it and gains no external reference, until that file is indexed again.

Both hold on a store of one view today and are not changed here.

**Tests as built.** `tests/shared_writes.rs`: `a_second_view_indexed_from_nothing_answers_as_a_private_index_does`, `a_copied_view_that_indexes_its_differences_answers_as_a_private_index_does`, `a_second_view_reaching_a_version_inserts_no_rows_for_it`, `an_edit_in_one_view_changes_no_answer_in_another`, `removing_a_file_another_view_holds_keeps_its_rows`, `the_passes_over_the_whole_graph_leave_another_views_edges_alone`, `views_of_the_same_files_hold_one_set_of_rows_and_edges`, `resolving_a_file_again_in_one_view_keeps_the_other_views_calls`. `tests/shared_scip.rs`: `a_scip_import_moves_the_generation_of_every_view_holding_an_enriched_row`, `a_view_that_imports_what_another_already_imported_answers_as_a_store_of_its_own`, `a_view_that_returns_to_a_version_another_view_enriched_holds_it_as_it_stands`, `an_edit_carries_the_same_scip_data_as_in_a_store_of_one_view`, `a_view_registered_after_the_first_write_is_shared_with_from_then_on`, `a_graph_whose_views_cannot_be_read_takes_no_write`. `tests/shared_cost.rs` is a measurement, run by hand. Each compares every table a view can see, row for row, and checks the two invariants and that no row is left at no view.

---

### The step after B as built: `Module.complete`

Schema 5. Its own draft PR on top of Step B's. What was found while building it, and where it departs from the lines of Step B above:

- **Where halves come from.** A bulk load commits each table on its own, `Module` first, and each commit is folded into the graph file. A process that dies between two tables leaves a graph that opens, with `Module` rows that name each file's content and symbols, statements or edges missing. The next index reads the content from those rows and leaves every such file alone. This is so on a store of one view today, before any sharing. A writer that dies outside a bulk load leaves its log behind, and a graph with a dead writer's log is refused and rebuilt, so on the file-by-file paths a half comes from a statement that is refused part way through a write that is not one transaction (one file, on a store of one view).
- **The mark is the last statement of the write's last transaction.** The order of a batch is now: the rows (one transaction, or the loads), the folders, then one transaction that puts back the carried edges and SCIP data of a bulk load, moves the view's generation and sets `complete`. A write of one file ends the same way. The plan said "the last transaction of the batch"; as the code stood, the folders and the generation came after it.
- **A half is listed, with no content.** `get_file_hashes` gives an untrusted version the empty string. The file still counts as held, so it is removed when it leaves the disk and the batch writer still deletes before it loads; no content on disk equals it, so it is extracted again. A reader of a graph no writer of this build has opened finds no column and trusts what is there, for a graph stamped below 5 or not at all, and for no other failure.
- **A half is removed whole before anything is written at it** (`complete::discard_incomplete`), for every view that holds it: its rows are found by path and by the version's place in their keys, because the ordinary delete reaches a file's statements through an edge a cut-off load never wrote. The other holders get a new generation. The plan had "written again by whoever reaches it"; reaching never meets a half, because the discard runs first in the same transaction.
- **The key map still loads every version a view holds**, halves included. The plan said only whole ones. Nothing reads a half through the map: its rows are removed by path and key before a write, and the map entry is replaced by the write.
- **Files outside a batch.** The edges into the rewritten symbols from files the batch does not write are read into memory, die with the delete, and are written back at the end. Where the delete and the end are separate commits (a bulk load over existing rows; one file on a store of one view), the files that own those edges are marked not whole with the delete and whole again by the mark. Cut off in between, they are written again too. The plan did not have this; the review of this step found it.
- **The upgrade.** A writer's first open of a graph stamped below 5 adds the column and sets every `Module` row whole, before it stamps. A stamp that cannot be read fails the open.
- **The test hook** (`INFIGRAPH_TEST_CUT_WRITE`) is in every build, as the hook for a death inside an open is: three env lookups per bulk load and one per file written.

Left open, on purpose:

- **Call resolution is outside the write.** The caller resolves the calls of the written files after the write returns (`CodeIndex::index`, the daemon's drain, the rebuild). A process that dies between the two leaves whole versions whose calls into other files were never resolved, and no later index looks at them again. To close it the flag has to be set by the caller after resolution, which changes the backend's interface and the daemon's write protocol. Step C changes the drain, and is the place to decide it.
- **A holder other than the writer** loses, with a half it held, the edges from its own whole files into the half's symbols; nothing puts those back until those files are written again. And its path is not marked dirty, so only an index of the whole checkout brings the file back to it.
- **Key maps are dropped inside the transaction** when another holder lost rows. With one process per view that is enough; a daemon that serves several views (Step C) must drop them at the commit.
- **A graph keyed by `id`** (from before versioned keys, not yet rebuilt) goes through the same code with the path alone naming a version's rows; no test builds one.
- **The one-file writer on a store of one view** still passes over some failed statements, as before this step, and then marks the version whole.
- **Not measured:** the index after a cut-off first index of thousands of files (it reads `Symbol` once per 500 half files and `Statement` once, then deletes by key).

**Tests as built.** `tests/module_complete.rs`, each cutting a real write in a child process: `a_crash_between_the_loads_and_the_last_transaction_leaves_no_trusted_half_version`, `a_load_cut_off_after_its_first_table_is_written_again_whole`, `a_load_cut_off_before_its_edges_is_written_again_whole`, `a_load_that_fails_before_its_edges_is_written_again_whole`, `a_large_load_cut_off_between_its_tables_is_loaded_again_whole`, `a_file_edited_after_the_cut_off_load_leaves_no_row_of_its_half_version`, `a_file_removed_after_the_cut_off_load_leaves_no_row_of_its_half_version`, `files_that_call_into_a_cut_off_batch_are_written_again_too`, `a_single_file_write_that_fails_part_way_is_written_again_whole`, `a_single_file_write_that_ends_leaves_every_file_trusted`, `a_version_left_incomplete_is_written_again_by_the_next_view`, `a_version_two_views_hold_incomplete_is_written_again_by_the_first_to_index`, `removing_a_half_takes_nothing_from_another_views_version_of_the_same_file`, `a_graph_from_before_the_flag_counts_the_versions_it_holds_as_whole`.

---

# Steps C and D, replanned against the code (2026-12-26)

The two sections below this one are kept as first written. A map of the daemon and of the paths under `.infigraph` (2026-12-26) changes their order and one of their designs. What follows is the order that is built; each step is its own draft PR on top of the one before.

**What the map found**

- Two roots cannot be on one graph file before the place exists. `CodeIndex::open_shared` derives the graph's path from the root, and every lock, sentinel and snapshot beside the graph is found the same way. So "the place" (first written as Step D's second bullet) comes before the daemon.
- No frame of the daemon's protocol carries a root: the root is the socket's name (`ReadEndpoint::for_root`). More than thirty call sites find a root's daemon by `<root>/.infigraph/watch.lock`. `run_write_coordinator` is 1,674 lines with about forty locals that belong to its one root.
- A process already shares one `Database` between every handle on one graph file (`graph/shared.rs`).
- A full reindex, compaction, an id-scheme rebuild, recovery and a snapshot restore all replace the graph file, and with it every view's rows.
- The drain has no batch cap: it takes the whole queue.
- Several process-wide values assume one root: `SELF_DAEMON`, the one-entry caches of search, vectors, HNSW and the vector delta, the last-run registry, the docs `DB_LOCK` and `REINDEXING`.
- `view_map::views_named` sees key markers only. A read with no key marker carries its view as a number in `(x.views & N) <> 0`.

**Step C0: the setting and the place, without a daemon.** `[graph] shared_worktrees` (off), read from the main worktree's config. `StorePlace::of(root)` answers where the graph and everything beside it live: `<root>/.infigraph` when sharing is off or the root is not in a git repository, `<git common dir>/infigraph` when it is on. Every path that belongs to the graph goes through it; every path that belongs to the checkout (config, dirty set, vectors, BM25, the docs store, `watch.lock`, logs) stays under `<root>/.infigraph`. A handle on a shared place opens in its root's view and registers the root on first use. Code that inferred the root from the graph's path is given the root. While sharing is on, a root is served in the process that asks (no daemon), until C1. A whole-file replacement on a shared store drops the other views' rows; each of them indexes from nothing on its next index. Step D makes that restore instead.

**Step C0 as built (2026-12-26).** Branch `feat/shared-place`.

- `place.rs`: `StorePlace::of`, `graph_of`, `store_dir`, `code_store_present`, `config_root_of_store`, `this_process_serves_one_root`. A place is shared only for a process that opens graphs itself: the backend is `kuzu` and the process has not said it serves one root. The default backend routes through a daemon, so with the default nothing is shared yet; that is Step C1.
- A root that shares nothing keeps `<root>/.infigraph` spelled as the caller gave it. A linked worktree shares only when git's own entry for it points back at it.
- `CodeIndex` opens a shared place in its root's view: a writer registers the view on first use, a reader of a root with no view gets `NoView` and makes nothing. `NoView` and a refused registration (`ViewRefused`) are refusals, not faults of the file: nothing retries, recovers or sets the graph aside over them.
- `index.lock` is the place's. `infigraph index` in one worktree waits up to ten minutes for another worktree's index or enrichment, then fails; for a root that shares nothing it skips as before.
- A full reindex is two calls everywhere (`index --full`, `rebuild`, `group index --full`, `group build`): `ops::wipe_before_full_reindex(root)` before the open, which does nothing for a shared place, and `CodeIndex::start_over_in_shared_graph()` after it, which checks the size guard, empties the view and removes the checkout's vectors, search cache and SCIP ledger. A graph file in the checkout's own `.infigraph` is left alone: it is the one a routed process uses. The size baseline is not restamped after it.
- A coordinator refuses a root whose place is shared; the daemon says `this_process_serves_one_root` first and so never sees one. No watcher is auto-started for such a root, the MCP watch tool says so up front, and `watcher-missing` is not reported for it.
- `ObservedGraph::with_scoped_exec` hands an observer its root's view; the docs link checks use it. Doctor's count of duplicate edges is taken over the observed view (`edge_census::table_count_query_in`): counted across views, every pair two worktrees store read as a duplicate.
- A writer on a shared place creates the checkout's own `.infigraph`, which opening the graph no longer does: vectors and the search cache are written there.

Rulings, each with what it costs if wrong:

- **Both graphs for one root.** A routed process and a `kuzu` process of one root with sharing on use different graphs until C1. Cost: a user who mixes the two sees two answers. Said in the docs of the setting.
- **Ingested rows.** `clear_view` takes this view's bit from structured edges; node rows are not scoped. The carry file is not written for a shared full reindex. Cost: edges from `infigraph ingest` are gone from that worktree after `index --full` until ingested again. Left for Step D.
- **Whatever replaces the graph file** (corruption quarantine in `init`, a reader's quarantine of a dead writer's log it cannot recover, the crash-loop budget) still acts on the whole shared file. Other worktrees then index from nothing and readers get `NoView`. One of them is worse than that: a reader that sets the file aside answers "being rebuilt automatically", and nothing rebuilds a shared graph. Step D.
- **Old symbol ids on a shared graph** cannot happen with graphs this build creates. If they do, `index` refuses and says to remove the shared directory.
- **`--separate-git-dir`:** the main worktree stays private and its linked worktrees share under the user layer's setting only, since the common directory names no main worktree. Cost: such a repository cannot be switched on from its own config.
- **A linked worktree reads the main worktree's config** to learn the setting, so a broken config there is warned about in every worktree.
- **`clear_view` order.** It strips edges, then nodes, in separate statements. A checkpoint between them on a large view could leave files that read as indexed without their edges. Not seen; the fix is to strip `File` first. Step D, with the test hook Step B2 added.
- **What two worktrees cost (measured, the fork's own `crates/`, 638 files, the second worktree differing in 12).** One shared graph is 49 MB where two graphs are 73 MB. It is not the 37 MB of one graph because edges derived per view are stored per view: both views hold 12,441 of about 12,900 symbols and 14,018 `CALLS` rows as one row each, but every `TESTED_BY` row (7,619) and 2,252 `CALLS` rows are stored once for each view. Making a derived edge between rows both views hold take the second view's bit belongs to the shared writer (Step B). The second worktree's first index takes 50 s where a first index of its own graph takes 14 s, because a shared store has no bulk load and every file is taken one at a time; `worktree init` copying a view (Step D) is the answer to that.
- **Cost of `StorePlace::of`:** a stat or read of `.git` and the config per call, two per search. Not cached.

**Step C1: one process serves several roots.** One coordinator per root, as today, several of them in one process: each root keeps its own endpoint, its own `watch.lock` and its own leases under its own `.infigraph`, and each coordinator holds a handle in its root's view on the one `Database`. The process holds the place's `daemon.lock`. So the protocol gains no `root` field and the call sites that look for a root's daemon stay as they are. What is new: a control request on a running process, "serve this root too"; the client asks its endpoint which view it is served in; the read service answers in its handle's view and refuses text that names another (by key marker and by the number in a `views &` test); `index.lock` is the place's, taken in turn between roots; a drain writes at most 100 files before it gives the turn up; one coordinator does what belongs to the store (fold, growth, compaction, sweeps); letting go of the store's handle is agreed between the coordinators; the one-entry caches are keyed by root; `SELF_DAEMON` is a set. A root's coordinator ends when its last lease goes or its root is gone; the process ends with its last coordinator.

**Step C1, planned against a second map of the daemon (2026-12-26).** The map read `cmd_daemon`, `daemon/lifecycle.rs`, the leases, the read endpoint and the process-wide statics, and listed what goes wrong with two coordinators in one process as the code stands. C1 is four draft PRs, in this order. Each leaves a root that shares nothing exactly as it is.

*C1.1, the coordinator on a shared store.* Core only, proved by tests that run two coordinators in one test process on one shared graph.

- The graph's own paths inside `daemon/mod.rs` go through `StorePlace` (the graph path, the recovery sentinel, the growth and compaction baselines, the lock payloads, `graph.rebuilding`, the swap).
- A coordinator accepts a shared place when its process hosts a repository (`place::this_process_hosts_roots`, said by the host; until C1.2 only tests say it). It opens its index in its root's view.
- Retiring the handle is store-wide. A coordinator that poisons its handle bumps the store's retire count; every coordinator of that store drops its handle at its next tick and before its next write, and reopens. `wait_for_retired_store` then ends, where today it would wait 30 s for an owner that never lets go.
- `index.lock` between coordinators of one process: on a shared place the loop asks once and comes back at its next tick, where today it waits 30 s on its own thread. A drain takes at most 100 files, so one root's backlog does not hold the others' edits past a turn.
- A full reindex of a shared store empties and refills the root's view in place (`CodeIndex::start_over_in_shared_graph`), with no file built aside and swapped in. The rebuilds the daemon queues by itself (compaction, the id scheme, the recovery sentinel) are not queued for a shared store; the condition is reported as a degraded notice. Step D makes them restore every view.
- The read service answers in its root's view: `Search` takes the scope of the coordinator's handle, and a client learns its view from its own endpoint, where today it asks the graph for its one view.
- A status reply carries its own root's notices.

*C1.2, the host process.* `cmd_daemon` splits into what a process does once (backend pin, process group, panic hook, abort breadcrumb, signal handler, watchdog) and `serve_root`, run on a thread per root (watch lock, self-daemon mark, SCIP scratch, instructions, docs watcher, coordinator, its own stop channel and a child of the process's token). The host holds `<place>/daemon.lock` and listens on an endpoint named for the place; `Serve { root }` on it starts `serve_root` for another worktree of the repository. `start_or_find_daemon` for a shared place: the root's `watch.lock` held means served; else a live host is asked; else a process is spawned, which becomes the host or, losing the race for `daemon.lock`, asks the winner and exits. A signal stops every root; the watchdog waits on and cleans up every root. The host's log is `<place>/daemon.log`. From this PR a process that routes through a daemon resolves the shared place too, the daemon no longer says it serves one root, a linked worktree whose graph is in the shared place counts as indexed, and nothing bootstraps a private graph beside it.

*C1.3, stopping and healing one root of a host.* Everything that ends in a signal to the pid in `watch.lock` (`daemon-stop --wait`, `daemon-restart`, the worktree hook, the stale-build prune, the faulted-daemon restart, `kill`, `gc`'s orphans, `ps`, doctor's advice) stops that root's coordinator through its own endpoint, and names the host where it means the host.

*C1.4, what is still one per process.* The docs `DB_LOCK` and `REINDEXING`, the search `BUILD`, the cache sweeps driven by one root's idleness, the last-run registry, the warn-once flags.

**Step C1.1 as built (2026-12-26).** Branch `feat/shared-daemon`, on `feat/shared-place`. Nothing a user runs changes yet: a coordinator still refuses a shared place unless its process said `place::this_process_hosts_roots()`, and only tests say it. The tests are `tests/shared_coordinators.rs` (two real coordinators, each with its read endpoint, in one test process on a repository with a linked worktree) and unit tests beside the code.

What the coordinator does on a graph its repository's worktrees share:

- **Paths.** The graph, its lock, the recovery marker and the size and compaction baselines are found at the place (`store_dir`, `graph_path`). Faults, the dirty set, the stop sentinel, the logs and the vectors stay under the checkout's `.infigraph`.
- **`index.lock`.** Asked for with no wait, at all four sites (`index_lock_wait`). The holder is as a rule another coordinator of the same process, and a loop parked on the lock answers no control request and sees no stop. Work stays queued for the next tick. After a drain the lock is left free for one tick (`yields_turn`), since the others ask once a tick and a coordinator that took it again in the pass that released it would keep them out.
- **Full reindex.** `rebuild_view_in_place`: the worktree's view is emptied and filled again in the same file (`CodeIndex::empty_view_in_shared_graph`, then `index`). Nothing is built aside and nothing is swapped. Whether a rebuild is in place is decided once, when it starts, and carried to where it lands (`in_place`).
- **Rebuilds the daemon queues by itself.** None on a shared graph: compaction and the legacy sweep are skipped, outdated ids keep their degraded notice, and the recovery marker is looked at without the side effects of asking whether a rebuild is wanted. For the marker each coordinator scans its own worktree once (`mark_whole_project`) and the marker stays.
- **Letting go of the handle.** One `Database` per file per process means every coordinator holds the same store. A coordinator that drops its handle for cause marks the store (`GraphStore::retire`); the others drop theirs at their next tick or before their next read or write (`open_watch_db`), `graph/shared.rs` hands a retired store to nobody, and an open that meets one is refused at once (`shared::HeldRetired`, classed with the refused opens: no retry, no fault, no backoff). An idle drop for memory, and the reopen Windows does on every call, mark nothing (`HeldPrism::release`).
- **Idle fold.** Taken only with `index.lock`, asked for with no wait.
- **Reads.** `Search` in the read service uses the root's view and that view's change count. A status reply lists the root's own notices.
- **A client's view.** `scope::view_scope_behind(exec, root)` reads the `View` table through the daemon. `graph/observe.rs` and `DaemonKuzuBackend` use it in place of `sole_scope_behind`. Only a graph that says it has no such table is taken to hold one view; a list that could not be read is "could not ask". On "could not ask" with no earlier answer, a root whose repository may share (`place::sharing_may_apply`) gets an error where it used to read view 0 by id (`scope_when_unasked`).

Rulings, each with what it costs if wrong:

- Ruling: no cap on the files of one drain. The plan said 100. The queue's waiters and its whole-project flag are not divisible by path, so a cap is its own change. Cost: one worktree's large drain (a branch switch) keeps the other worktrees' writes waiting for its length; their reads and control requests are answered meanwhile.
- Ruling: a full reindex in place shows the worktree a partly filled view while it runs, and vector search of that worktree returns less until the daemon has brought the vectors in line afterward. A graph of one checkout is read whole until the swap. Cost: wrong-looking answers in one worktree for the length of its own full reindex. A rebuild that keeps the old rows readable is step D's.
- Ruling: a full reindex in place that fails queues a scan of the whole worktree, and a daemon killed half way is brought up to date by the scan every coordinator makes when it starts. Neither is tested here: nothing in the tests makes a refill fail half way. Cost: a partial view until the next scan if that reasoning has a hole.
- Ruling: rows from `infigraph ingest` are not carried across a full reindex in place (they are in no source file, and the carry reads the graph's one view). Same as step C0's ruling for the command line. Cost: ingested rows of that worktree are gone after its full reindex until ingested again. Step D.
- Ruling: the recovery marker on a shared graph is never cleared by a coordinator. Cost: every start of a host scans every served worktree once until step D's rebuild clears it.
- Ruling: a coordinator whose store was retired while another coordinator's long task holds it (a full reindex in place) stays without a handle until that task ends; its reads are answered "not ready" meanwhile. Cost: one worktree unreadable for the length of another's full reindex, after a failure that is itself rare.
- Ruling: `view_scope_behind` costs a routed client one more query every ten seconds, and an observer (`doctor`, `ps`) one more per call, with the setting on or off. Cost: measured below.
- Ruling: a store with one view that is not view 0 is now read by a routed client in that view, where it was read in view 0. Direct readers already did. This changes an answer with the setting off only for a graph in that shape, which nothing but step A's copy-a-view call makes.

Not tested, and said so in the PR: a retire across two running coordinators (the protocol is tested on two handles by hand), the lock given up for a tick, the fold taking its turn, a busy view registration (`views::view_unsettled`), SCIP import on a shared graph, and anything on Windows.

Left for the later parts, found by the review of this one: an endpoint still answers text that names any view (C1.2); the process-wide caches are keyed by path and answer rightly but their idle sweeps follow one root (C1.4); each coordinator logs growth of the one file against its own work; a SCIP import or full reindex takes and gives back a machine-wide slot every tick while another worktree holds the lock.

Why not one coordinator holding a map of roots, as first written: it rewrites the whole of `run_write_coordinator` and every client's way of finding a daemon, to arrive at the same process. One coordinator per root changes what is shared and leaves the rest.

**Step D:** `worktree init` copies a view; `worktree clean` clears one; `index --full` in place; whatever replaces the graph file restores every view; growth per store; `doctor`, `ps`, `gc`, `verify`.

---

# Step C: one daemon serves several roots

Planned to the decision.

- **A struct for what a root owns.** The per-root locals of `run_write_coordinator` (queue, code watcher, drain in flight, SCIP state, pending embeddings, growth sample, last-run records, docs wiring) move into `struct RootState`, and the coordinator holds `BTreeMap<u8, RootState>` keyed by view number. This refactor lands first, alone, with one root, and changes nothing.
- **Protocol.** `ReadRequest`, `WriteFrame`, `SearchFrame`, `DocSearchFrame`, `ControlFrame` and `StatusFrame` gain `root: Option<PathBuf>` (`#[serde(default)]`). Absent means the store's first view. Sidecar paths stay absolute, as they are.
- **Reads.** A routed read arrives as finished text that already carries the client's bit and key markers. The server resolves markers from the view the text names, checks that view against the request's root (`view_map::views_named`), and refuses text that names another view.
- **The client's scope.** `sole_scope_behind` becomes `scope_behind(exec, root)`: the client asks the daemon for its view, and the daemon registers the root if it is a worktree of the store's repository (`worktree::git_common_dir`) and refuses it otherwise.
- **Endpoint and lifecycle.** `ReadEndpoint::for_store(store_dir)`; `for_root` resolves the root's store first. `start_or_find_daemon`, `watch.lock`, `watch.stop`, the idle-exit record and `daemon.log` move to the store directory for a shared store. The lease book counts per root; the daemon stays up while any root has a lease and drops a root's watcher when its last lease goes.
- **One writer, several views.** The queue holds `(view, path)`. A drain takes at most 100 files of one view, then the oldest pending drain of another view runs before the next chunk. `index.lock` is the store's.
- **A root that vanished** is cleared from the store (Step A's `clear_view`) at start and when its watcher reports it gone; the daemon exits only when no root is left.
- **Per-root results.** `StatusReport` gains `roots: Vec<RootStatus>`; `degraded` and `judged` are filtered by root; `is_self_daemon` answers for every root the process serves; the search cache key already carries the root.
- **Process-wide singletons that assumed one root:** `SELF_DAEMON`, the docs `DB_LOCK` and `REINDEXING`, the search build mutex, the once-only warnings. Each is listed in the step's first task with what it becomes.

**Tests:** `a_request_with_no_root_is_served_as_the_first_view`; `two_roots_of_one_repository_reach_one_daemon`; `a_root_of_another_repository_is_refused`; `a_read_that_names_another_view_is_refused`; `a_small_edit_is_not_held_behind_a_large_drain` (the 5-second bar, with real parsing); `a_root_that_vanished_is_removed_at_start`; `the_daemon_stays_up_while_any_root_has_a_lease`; the leak fixture through a real daemon with two roots.

---

# Step D: the setting, the place, and the commands

Planned to the decision.

- **Setting.** `[graph] shared_worktrees: Toggle = Toggle(false)` in the existing `[graph]` group; env `INFIGRAPH_GRAPH_SHARED_WORKTREES`. Read from the main worktree's config, so one repository has one answer. Turning it off leaves the store in place and rebuilds per-worktree graphs on next use.
- **Where the store lives.** `<git common dir>/infigraph/`, with the graph under the same file names as today. `names::live_of(root)` and the roughly eighty sites that join `.infigraph` for the graph go through one function, `store_dir(root) -> PathBuf`, which is `<root>/.infigraph` when sharing is off. `ConfigScope::of_infigraph_dir` and `bump_ast_generation_conn` stop inferring the root from the path and are given it.
- **`worktree init`** registers the root and copies the view of the nearest ancestor `HEAD` among the registered roots (falling back to view 0), then indexes what differs. It copies only the per-view files that are still per view (vectors, clone bodies, BM25, the docs store) until Parts 4 and 5.
- **`worktree clean` and teardown** clear the view.
- **`index --full` in one worktree** clears and re-adds that view in place. No file swap.
- **Whatever replaces the graph file** (id-scheme rebuild, compaction, snapshot restore, fall back to a previous graph, recovery) rebuilds the asking view first and then re-adds each other registered root as a view. Snapshots are the store's.
- **Growth, measured 2026-12-25** (2,000 files of 50 symbols, 6 views, edits spread over every view and file): one checkout 19.5 MB; the shared store 31.1 MB as loaded, 39.6 MB after 500 edits, 59.0 MB after 2,000, 99.9 MB after 5,000. Live symbol rows went 151,000, 173,350, 235,150, 338,100; bytes per live symbol row 206, 228, 251, 295. Growth does not level off: most of it is rows the views now really hold apart, and the rest (up 43% per row) is space the engine keeps or extra edges into re-versioned files, which that run does not tell apart. So a size bar "against one checkout" depends on how many files there are per edit, and the threshold has to be on bytes per live row, which the existing compaction check already measures per table.
- **Growth.** The growth gate and the compaction check take their baseline per store. Their thresholds are set from a measurement that separates two things the first cost run mixed: rows the views really hold apart, which is bounded by how far the worktrees differ and is not a leak, and bytes per live row, which is what the engine fails to give back. The cost program prints both before these thresholds are chosen.
- **`doctor`, `ps`, `gc`, `verify`** name the store and list its views.

**Tests:** `sharing_off_is_todays_layout_byte_for_byte` (paths and file names); `two_worktrees_with_sharing_on_have_one_graph_file`; `worktree_init_adds_a_view_and_indexes_only_what_differs`; `worktree_clean_clears_the_view`; `a_full_index_in_one_worktree_leaves_the_others_answers`; `a_rebuild_of_the_store_restores_every_view`; `turning_sharing_off_rebuilds_a_private_graph`; `a_sixty_third_worktree_is_refused_and_falls_back`.

---

**Step C1.2 as built (2026-12-26).** Branch `feat/shared-host`, on `feat/shared-daemon`. With the setting on and the default backend, the worktrees of a repository are now served by one daemon process on the one graph. With the setting off nothing changes.

- *What a daemon is, it decides when it starts.* `infigraph daemon` looks at its root's place before it opens anything. A private place: it says `this_process_serves_one_root`, as before. A shared place: it says `this_process_hosts_roots` and tries for `<place>/daemon.lock` (`daemon/host.rs`). The winner is the repository's host: it listens on an endpoint named for the place's directory, serves its own root, and takes on another worktree for each `Serve { serve_root }` it is sent. A loser sends that request for its own root and exits 0 once the host holds the root's `watch.lock`.
- *The client does nothing new.* The plan had `start_or_find_daemon` ask a live host itself. As built it starts `infigraph daemon` in its root as it always did, and that process settles the rest. One way to start a daemon, at the price of one short-lived process the first time a worktree is used in a host's life.
- *The daemon command* (`info_commands.rs`) is split into what a process does once and what it does per root: `start_root` (the root's `watch.lock`, the self-daemon mark, the banner, SCIP scratch, instructions, an entry in `Served`), `run_root` (documents watcher, callbacks, `run_write_coordinator`) and `Served`, the list of roots with each one's stop channel and a child of the process's token. A host takes its own root first, then installs the signal handler (the order a one-root daemon always had), then listens; it runs its own root on the main thread and each other on a thread of its own with the same 32 MB stack, and exits when it serves none. A signal stops every root; the watchdog waits on every root's index work and, on a hard exit, cleans up every root that was served when the signal came, and the host's own endpoint and lock.
- *A host belongs to the repository.* Its working directory is the place and its log continues in `<place>/daemon.log` (unix; not when the log is a terminal). Each worktree's own `daemon.log` gets one line saying where the log is.
- *A process that routes through a daemon* now resolves the shared place (`place::opens_graphs_itself`), so `index` and the reads of the default backend find the one graph and make no private one. `bootstrap_graph_for_routing` makes the worktree's own `.infigraph`, which is what marks a worktree as in use: `place::code_store_present` asks for it on a shared place, and `start_or_find_daemon` starts a daemon for a worktree that has one where the place's directory exists (the directory, not the graph file, so that an index can rebuild a graph that was set aside). A read in a worktree that was never indexed is refused with the remedy `infigraph index`.
- The three checks step C0 wrote for "a shared graph has no watcher" (`should_auto_watch`, `degraded::watcher_missing`, the MCP `watch` tool) now hold only for a process that opens the graph itself.

Rulings made while building it, each with its cost:

- A stop with `--wait`, a restart, a stale-build prune, the replacement of a faulted daemon before a rebuild, `kill` and the worktree hook still end in a signal to the pid, which is the host: all its worktrees stop, gracefully, and the next command in any of them starts a host again. Measured by hand: `daemon-stop --wait` in one worktree takes 16 s and stops the others. C1.3.
- Turning the setting on or off takes effect when the daemons restart. A one-root daemon is pinned to its root's own place, and a host is pinned to the place it started with (`place::this_process_hosts`): the review found a host following the setting when it was turned off under it, its coordinators moving to a private `index.lock` with the shared graph still open. Clients read the setting on every command, so between the change and the restart a client and its daemon can disagree about the place; the daemon's answer is the one that reaches the graph. A private graph left behind by turning the setting on is not carried into the shared one (step D).
- `doctor` still names `infigraph worktree init` for a worktree that is not in the shared graph, and reads each worktree's own `daemon.log` (step D).
- A worktree asked for while it is stopping can be answered "served" and then go; its client then waits out its own 10 s and reports no daemon (C1.3).
- A host spells every root in full (it is asked for roots by path and leaves the directory it was started in); a one-root daemon keeps the path it was given.
- A host takes a worktree's `watch.lock` past liveness probes (40 tries, 25 ms apart): the client that asked is polling that very lock. The one-root daemon keeps its single try.
- The per-process state C1.4 lists (documents' one open store at a time, the unkeyed reindexing flag, caches swept by one root's idleness) is as C1.1 left it. Two worktrees with documents on were tried by hand and indexed; nothing more is claimed.

Not tested: a host refusing a root of another repository, the retry when a host is exiting, a hard exit of a host, a stale-build host, Windows (where the log stays in the first worktree and the listener is woken by a connection of its own) and macOS. Known and left: a request to the host has no read deadline, so a peer that connects and says nothing keeps one thread for the host's life; and nothing notices the host's socket being removed from under it the way the read service does for a root's (#187), after which the host can take on no new worktree until it restarts.

**Step C1.3 as built (2026-12-26).** Branch `feat/shared-stop`, on `feat/shared-host`. Stopping and restarting where one process hosts a repository's worktrees. With the setting off and no host running nothing changes: every new path starts from `host::host_at(root)`, which reads two files and is `None` where no process holds `daemon.lock` in the repository's shared place.

- *The host of a repository* is the holder of `daemon.lock` in the place its worktrees share (`host::host_at`). It is found by the repository's layout and not by the setting: a host keeps the place it started with, so a command that reads the setting as off must still not take the host for a worktree's own daemon and signal it.
- *A hosted worktree* is one the host serves (`host::host_of`): its `watch.lock` names the host, or, where the lock does not say (its file can be removed from under a live host, and a missing file reads as free), the host says so when asked (`Serves { served_root }`). A host that takes on no more worktrees answers that it is exiting, not "no".
- *A stop that waits* (`daemon-stop --wait`, and every caller of `stop_daemon_and_wait`) asks a hosted worktree's coordinator to stop and waits until the worktree's `watch.lock` is free and the host no longer lists it. No process is waited out and none is signalled. If the worktree's own endpoint does not take the stop, or does not get it there in 10 s, the host is asked on its own endpoint to let the worktree go (`Release { release_root }`: the root's stop channel and its own token, which is what a signal does for all of them; it answers whether the worktree was served), and the wait runs once more. If that fails too the command says which process to kill and that it serves every worktree. When the worktree was the host's last, the wait is for the process, as for a daemon of one worktree, and the command says the daemon exited.
- *Nothing writes in a worktree that reads as let go.* The host drops a worktree's lock and takes it off its list last, after its coordinator has returned and its documents watcher has stopped. A daemon of one worktree gives a documents write, and a documents reindex, 20 s after a stop and then leaves it to end with the process. A host goes on, so both are waited for instead: a coordinator on a shared graph does not return under its documents write, and the host joins a reindex its watcher gave up on before it lets the worktree go. The price is a stop that can take as long as that write; it says so when it gives up.
- *A restart* (`daemon-restart`) is of the process, because a fresh process is what clears a wedged daemon or picks up a new build. Where the repository has a host and the asking worktree is served by it, or would be (its place is shared), the host is signalled and waited for, and a daemon is started for the asking worktree, which becomes the new host. The other worktrees are served again on their next command, and the command says so. A daemon of the asking worktree alone, which a change of the setting can leave beside a host, is stopped too. The command refuses to start anything while the old host still holds `daemon.lock`.
- *A worktree on its way out is waited for.* Once a root's coordinator has returned, or its token was cancelled (the host was asked to let it go, or a signal came), it counts as leaving. A request to serve it waits for it to leave the list and then starts it afresh, where C1.2 could answer "served" for a root that was about to go. The wait is outside the lock that serializes starts, so it holds up nobody who asks for another worktree.
- *Left as they were, on purpose:* the stale-build prune and the replacement of a faulted daemon before a rebuild still signal the process. A stale build is the whole host, and the faults a fresh process clears (a full disk pinned through an unlinked graph, a graph that cannot be reopened) are faults of the one graph every coordinator of the host holds. `kill <pid>` is explicit. `worktree teardown` already used the plain stop, which stops one worktree.

Rulings: a restart in one worktree stops every worktree of the repository for a moment, which is the price of a fresh process; a plain or waiting stop never does. A coordinator that never returns cannot be stopped without ending the host, and the command says so instead of doing it. A stop waits for a documents write under way rather than leave it writing; a signal to the host still ends the process after its grace. `ps` and `doctor` wording for hosted worktrees stays for step D.

Not tested: a coordinator whose own endpoint is out of reach while its lock is held (the request to the host is tested by asking it directly, and through a worktree whose lock file was removed), a wedged coordinator, a real documents reindex that outlasts a stop (the wait is tested with a stand-in), a restart during another worktree's long write, Windows and macOS.

**Step C1.4 as built (2026-12-26).** Branch `feat/shared-statics`, on `feat/shared-stop`. What a daemon keeps once per process and that assumed one project. A reader mapped every process-wide static of the four crates against a host that runs a coordinator, a documents watcher and read workers for several worktrees; this part fixes the ones that hurt and names the rest.

Fixed:

- *One open documents store per file, not per process.* `DocStore::open` took one lock for the whole process and held it for the store's life, which is the length of a reindex. In a host each worktree has a documents store of its own, so one worktree's reindex held up every document read of every other, a worktree's start (the documents open comes before its endpoint binds), and, through the read workers that were blocked, its code reads and its stop. The turn is now by store file (`OPEN_STORES`): what the lock was for, one `Database` per file in a process, still holds, however the path is spelled.
- *One documents index at a time in a process, as before, and now on purpose.* The old lock also bounded a process to one documents `Database`, each with a buffer pool and engine threads sized for one run at a time, and documents writes take no slot of the heavy-job gate. So index runs of different projects take turns (`INDEX_TURN`), taken before the project's own docs lock: a project that waits its turn does not turn its own readers away meanwhile. Reads are not bound by it, and several stores can be open for reading at once, each for the length of a query.
- *The last-client rule is about the process.* Every coordinator ran the cache sweep each second, and one whose own worktree had no client and no read emptied the search and vector caches for everyone. The caches are emptied on that rule only when no coordinator of the process has a client or a read (`liveness::other_coordinators_unused`). The idle timeout, which goes by each entry's own last use, is as it was.
- *A documents reindex is work in flight for its own worktree.* The counter is by project (`reindex_in_progress(root)`), so one worktree's reindex no longer puts off another's idle exit or shows in its status.
- *What a daemon of one worktree gives up by exiting, a host gives up when it lets a worktree go.* Its live notices and judgements (`degraded::live::root_left`), so a worktree served again starts with none, as it would in a fresh process; and a fault record this process wrote there (`fault::forget_own`), which read as live for as long as the host ran and went on refusing the worktree's writes with no coordinator left to clear it. The next coordinator finds the fault again if it still holds.
- *A write drops its own file's cached vectors.* Every vector write emptied the one-slot vector and index caches whoever's they were, so an agent editing in one worktree made every search in another reload its vectors: the fault the last-client rule had, by another route. The writers in the core and the documents indexer now name the file (`invalidate_embeddings_cache_for`, `invalidate_hnsw_cache_for`); the group commands still empty the slot.
- *A coordinator that has returned is no longer asked*, whoever still holds its record, and dead records are pruned when one is added, so a process that starts watchers and never sweeps does not collect them.
- *An unreadable vector delta is warned about once for each file*, with the file named, where it was once for the process.

Left as they are, each by a ruling:

- *The search, vector, index and delta caches hold one entry each*, and the search build is one at a time for the process. Worktrees searched in turn evict each other and wait for each other's build. The answers are right (each entry is checked against its own key). One entry is a bound on memory: a slot for each worktree multiplies the largest things the daemon holds, and two builds at once double its peak. This wants a budget across worktrees, not a map, and is left for the step after the daemon step.
- *The last-run registry is not keyed by project*: runs of two worktrees at once mark each other as overlapping, and a note from a thread with no run of its own goes to every run. Diagnostics only.
- *The write-phase slot is one*, so a crash note can name a phase of another worktree. Diagnostics only.
- *The settings and ignore-rule warnings are once per message*: the same bad value in two worktrees is warned about once, in the one log they share.
- *A combined-group refresh asked for while one runs is dropped*; several worktrees in one group make that likelier than before. The next documents change in the group refreshes it.
- *A failed first load of the documents embedder* makes every worktree use the fallback until the host exits, as it does for one project until its daemon exits.
- *The host keeps the environment and the debounce of whoever started it*, each coordinator's memory watchdog measures the whole process, and a worktree served again by the same host does not reclaim the SCIP scratch files that carry the host's own pid until the periodic sweep of that scratch.

Also left: commands queued for a worktree's watcher stay queued across a let-go and a re-serve, in order, and the lock probes keep one open descriptor for each path probed for the life of the process.

Not tested: the documents store lock end to end through a host (the turn is tested on the store, the rule on the sweep's decision), the call of the sweep with that decision, the call that drops a let-go worktree's notices (the drop itself is), which file each writer names when it drops cached vectors, two worktrees indexing documents under load, Windows and macOS.

## What this plan does not decide

1. Whether `View` holds the worktree's `HEAD`. Step D needs the nearest ancestor; it can ask git for each registered root when a view is added, and nothing is stored until that proves slow.
2. Whether the daemon of a shared store is started from any worktree or only from the main one. Proposed: from any; the process's working directory is the store directory.
3. The numbers for the growth thresholds (Step D, "Growth").
