# One Graph Per Repository, Part 2: Versioned Keys

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rows that belong to a file are keyed by the file's content, so two versions of one file can sit in one store. Still one view per store; nothing a tool prints changes.

**Architecture:** `Symbol`, `Module`, `File` and `Statement` get a primary key `vkey` (`{id}@{h}`, `h` a short form of the file's content hash) and keep `id` as an ordinary column. A statement that finds a row by id names the key through a marker, `KEY_OF(view, 'id')`, which the store resolves from an in-memory map of the view's paths to hashes just before the statement reaches the engine. A client behind the daemon builds the same text and needs no map.

**Tech Stack:** Rust; the embedded graph engine (`kuzu` alias of `lbug` 0.23.1); Cypher as text through `GatedConnection::query` and `QueryExec::query_rows`.

**Spec:** `docs/superpowers/specs/2026-12-22-one-graph-per-repo-design.md` and the parent plan `docs/superpowers/plans/2026-12-22-one-graph-per-repo.md` (both in the design PR). The parent plan fixes this part's decisions; this file writes its steps against the code as Part 1 left it.

## Global Constraints

- An answer for a view returns nothing from another view. A leak is a failed build.
- `id` keeps its meaning and its text. What a tool prints does not change.
- Embedded engine only. `graph/neo4j_backend.rs`, `graph/cozo_store.rs`, `multi/combined.rs`, the docs graph and structured-data tables are not keyed and not changed, beyond what a signature forces.
- A repository with no linked worktrees behaves as today.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass on every commit.
- No test is skipped, ignored or quarantined to get the part green.

## Decisions made while writing the steps

Each differs from, or fills a gap in, the parent plan.

1. **The key column is `vkey`, not `key`.** `ConfigBinding` already has a column `key` (the config key).
2. **Where an id becomes a key.** `GraphQuery` builds statement text in the calling process, which behind the daemon has no store. So the text carries `KEY_OF(n, 'id')`, and `GatedConnection` replaces each marker with the key literal before running the statement. This is the spec's "the daemon turns (view, id) into a key from the view's path-to-hash map, in memory, with no query". A marker that reaches the engine unresolved is an unknown function, so it fails loudly.
3. **`Scope` knows whether its graph is keyed.** Statements built by `GraphQuery` also run on graphs without the key: Neo4j, Cozo, and an embedded graph from before this part that was opened read-only. There `Scope` renders `id`, as it renders `true` for a graph without `views`.
4. **Rows no file version owns** (`Cluster`, `Dependency`, `Concern`, `ConfigBinding`, `ExternalRef`, and a `Symbol` whose file the view does not hold, such as `(external)`) are keyed `v{n}:{id}`. A marker whose path the map lacks resolves to that form, so one rule covers both kinds and an unknown id matches nothing.
5. **`Folder` keeps `id` as its key** (derived from the path, shared across versions), as do structured-data tables.
6. **Schema version 3, id scheme 6.** A build from before this part refuses the graph by schema version; this build rebuilds a graph of an older scheme on its first write, through the existing path.

## File structure

- Create `crates/infigraph-core/src/graph/view_map.rs`: `ViewMap`, the key text, the marker (render, find, resolve).
- Modify `graph/scope.rs`: keyed rendering (`id_is`, `id_prop`, `key_col`, `key_lit`, `view_number`).
- Modify `graph/schema.rs`: `vkey`, the `View` table, `Module.complete`, version 3.
- Modify `graph/gated.rs`, `graph/store.rs`: the maps a store holds, resolution before a statement runs, generations on `View`.
- Modify the writers (`graph/store_write.rs`, `store_bulk.rs`, `store_parquet.rs`, `store_util.rs`, `kuzu_backend.rs`, `scip_carry.rs`, `scip/mod.rs`, and the whole-graph passes) and every reader that finds a keyed row by id.
- Tests: `tests/engine_key_assumptions.rs`, unit tests in `view_map.rs`, `tests/versioned_keys.rs`, a new rule in `tests/scope_guard.rs`, keys in `tests/common/two_views.rs`.

## Review Focus

- **A lookup by id added later.** It would read the whole table. Expected: the source guard fails on `{id:` or `.id =` against a keyed label. Task 9.
- **A map that is behind the rows.** A write that changes a file's hash and not the map makes every lookup of that file miss. Expected: the map changes in the same critical section as the rows, and a read-only handle loads it from the rows it can see. Task 5.
- **Marker text inside a string literal** (a caller searching for the text `KEY_OF(`). Expected: only markers outside string literals are resolved. Task 2.
- **Edges into a rewritten file.** A file's symbols get new keys when its content changes; edges from other files must follow. Expected: `IncomingEdges` restores by id through the new map. Task 6.
- **An older build and a keyed graph.** Expected: refused by schema version, never half-written. Task 4.

---

### Task 1: Pin the engine behavior the keys lean on

**Files:** Test: `crates/infigraph-core/tests/engine_key_assumptions.rs`

- [x] `two_versions_of_one_id_live_in_one_table`, `a_lookup_by_key_uses_the_index_and_a_lookup_by_id_scans`, `an_edge_write_and_a_rel_load_find_their_ends_by_key`, `a_tables_primary_key_cannot_be_changed_in_place`.

### Task 2: `ViewMap`, the key text and the marker

**Files:** Create `graph/view_map.rs`; register in `graph/mod.rs`.

**Interfaces (produces):**
- `pub const SHORT_HASH_LEN: usize = 16;`
- `pub fn path_of(id: &str) -> &str` (the text before the first `::`, or all of it)
- `pub fn versioned_key(id: &str, h: &str) -> String` (`{id}@{h}`)
- `pub fn view_key(view: u8, id: &str) -> String` (`v{view}:{id}`)
- `pub struct ViewMap` with `new()`, `set(&mut self, path: &str, content_hash: &str)`, `remove(&mut self, path: &str)`, `hash_of(&self, path) -> Option<&str>` (the `h` in use: 16 characters, or all 64 after a clash), `key_of(&self, view: u8, id: &str) -> String`, `len()`
- `pub fn marker(view: u8, id: &str) -> String` (`KEY_OF(n, 'escaped id')`)
- `pub fn has_marker(text: &str) -> bool`
- `pub fn resolve(text: &str, lookup: impl Fn(u8, &str) -> String) -> Result<String>` (replaces every marker outside a string literal with a quoted key literal)

- [ ] Unit tests first: `a_file_rows_key_is_its_id_and_sixteen_characters_of_the_hash`; `an_id_whose_path_the_map_lacks_gets_the_view_key`; `two_contents_sharing_sixteen_characters_get_distinct_keys` (set a path twice with hashes that share 16 characters: the second keeps all 64); `a_marker_round_trips_an_id_with_quotes_and_backslashes`; `a_marker_inside_a_string_literal_is_left_alone`; `a_malformed_marker_is_an_error`.
- [ ] Implement, run, commit.

### Task 3: `Scope` renders ids as keys

**Files:** Modify `graph/scope.rs`.

**Interfaces (produces):** `Scope::keyed(self) -> bool`; `Scope::view_number(self) -> u8`; `Scope::id_is(self, var: &str, id: &str) -> String`; `Scope::id_prop(self, id: &str) -> String` (for `{...}` patterns: `vkey: KEY_OF(..)` or `id: '..'`); `Scope::key_col(self) -> &'static str`; `Scope::key_lit(self, id: &str) -> String` (a marker or a quoted id, for lists and pair literals); constants `SOLE` (keyed), `SOLE_UNKEYED` (has `views`, no key), `UNSCOPED` (neither).

- [ ] Unit tests: each renderer for the three scopes. Implement, commit.

### Task 4: Schema 3

**Files:** Modify `graph/schema.rs`, `graph/store.rs` (version checks, `sole_scope`), `graph/id_scheme.rs` (6).

- [ ] Tests in `tests/versioned_keys.rs`: `a_new_graph_keys_its_file_rows_by_vkey` (table info of the four tables); `the_view_table_holds_the_generations`; `an_older_build_is_refused_by_schema_version` (stamp 4, open, read the message); `a_graph_of_the_older_scheme_is_rebuilt_on_its_first_write`.
- [ ] `vkey STRING` first column and `PRIMARY KEY(vkey)` on `Symbol`, `Module`, `File`, `Statement`, `Cluster`, `Dependency`, `Concern`, `ConfigBinding`, `ExternalRef`; `Module.complete BOOLEAN DEFAULT false`; `View(number INT64, root STRING, ast_generation INT64, scip_generation INT64, PRIMARY KEY(number))`; `GraphMeta` keeps `schema_version` and `id_scheme`.
- [ ] `SCHEMA_VERSION` 3, `ID_SCHEME` 6; a schema 1 or 2 graph opened for writing is rebuilt (never altered in place: Task 1's fourth test), opened read-only it reads unkeyed.

### Task 5: The store holds the maps and resolves markers

**Files:** Modify `graph/store.rs`, `graph/gated.rs`.

- [ ] Tests: `a_statement_with_a_marker_finds_the_row`; `an_id_the_view_does_not_hold_returns_nothing_and_runs_no_query` (the typed lookup, through a counting executor); `a_read_only_handle_loads_the_map_from_the_rows_it_sees`.
- [ ] `GraphStore` holds `RwLock<HashMap<u8, ViewMap>>`, loaded on first use with one scan of the view's `Module` rows; `GatedConnection::statement` resolves markers first; writers call `store.view_map_set` / `view_map_remove` inside the write.

### Task 6: Writers write keys

**Files:** `graph/store_write.rs`, `store_bulk.rs`, `store_parquet.rs`, `store_util.rs`, `kuzu_backend.rs`, `scip_carry.rs`, `scip/mod.rs`, clusters, concerns, config bindings, taint, dependencies, external refs.

- [ ] Node rows carry `vkey`: a file's rows `{id}@{h}` from the extraction's content hash, the rest `v{n}:{id}`.
- [ ] Every edge write names its ends by key (`pair_literals` renders `key_lit`, the join is on `key_col`).
- [ ] `Module.complete` set true in the last statement of the write.
- [ ] Existing write tests pass unchanged; add `replacing_a_file_gives_its_rows_new_keys_and_keeps_edges_into_it` and `a_clustering_run_rewrites_only_its_views_clusters`.

### Task 7: Readers find rows by key

- [ ] Every `{id: ...}`, `.id = ...` and `.id IN [...]` on a keyed label goes through `Scope` (`id_is`, `id_prop`, `key_lit` with `UNWIND`). Returning `x.id` is unchanged.
- [ ] `graph_queries`, `read_service`, the MCP dispatch suites and the leak tests pass.

### Task 8: Generations live on `View`

- [ ] `GraphQuery::generation(field)` reads the row of its scope; every bump and stamp writes the view's row. An unkeyed graph reads `GraphMeta` as before.

### Task 9: The guard and the fixture

- [ ] `scope_guard`: a statement that names a keyed label and matches on `id` needs an `ALLOWED` entry. Mutation-check it.
- [ ] `tests/common/two_views.rs` copies rows with their keys prefixed as their ids are. The whole of Part 1's leak suite passes.

### Task 10: Equivalence, upgrade, cost, review, PR

- [ ] `golden_export` output for one project is byte-identical between Part 1's build and this one (it prints ids, never keys).
- [ ] Upgrade: a graph at scheme 5 is rebuilt, and every id it answered before it answers after.
- [ ] Cost: symbol by id, a one-file edit and a full index, before and after, on the synthetic project of Part 1's notes.
- [ ] Whole-branch review, fixes, draft PR.

## Rulings made while building

- **A view's map is read from committed rows only.** Inside a transaction the load runs on a connection of its own; the transaction's own changes are kept per connection until `COMMIT`. Why: a map read on the writing connection would publish keys of rows no reader can see yet. Cost if wrong: one extra connection on the first resolve of a store's life.
- **Part 2 always writes the short form of the hash.** Two contents of one path can only meet in one table once views share rows, which is Part 3; there the writer finds the row with the short key, compares `content_hash`, and takes all 64 characters on a difference. The map already reads either form back from the key. Cost if wrong: none in Part 2 (the old version's rows are deleted before the new ones are written).
- **A file version with no content hash is keyed by its view.** It has nothing to be keyed by, and view keys never collide across views. Only synthetic extractions have none.
- **The hash is read off the front of the key** (`vkey` less `{id}@`), never searched for from the back: a path may hold an `@`.
- **`View`, per-view generations and `Module.complete` move to Part 3.** All three are additive DDL that needs no rebuild, and nothing reads them until views share a store. Part 2 is the key change alone, which is the part that forces the rebuild. Cost if wrong: none; Part 3 adds them in place.
- **Lists of file keys keep `IN [...]`.** The engine scans for a list on a primary key (Task 1), as it does today on `id`; the `File` table is small. Lookups of one row and every `UNWIND` join use the index.
- **`escape` everywhere a key or id is rendered through `Scope`.** A few sites used the plainer `escape_str`, which does not fold a newline or tab the way stored ids are folded; they now match what is stored.
- **A path that holds `::` is keyed by its view.** The path of an id is the text before its first `::`, so a file whose own path holds one is never found in the view's map, and all of its rows, the `File` and `Module` rows included, take view keys. They are still found and still replaced as a unit. Cost if wrong: in Part 3 such a file is stored once per view and not shared. No file in the fork or in the test fixtures has such a path.
- **`prepare` resolves markers as `statement` does.** The daemon's read guard prepares a client's text before it runs it, so a marker must not reach the engine through that door either.
- **A change to the map loads the map first.** A write on a store whose map was not loaded yet used to drop its changes, and the bulk paths then keyed a new file's rows by the view. Caught by `every_way_of_writing_a_file_gives_it_the_same_keys`.
- **A graph is keyed or not by the shape of its `Symbol` table, not by its stamp.** `schema::tables_have_keys` asks the catalog. A stamp can be missing or stale; the table cannot disagree with itself. An empty graph keyed by `id` is stamped 5, so it is rebuilt like any other.
- **A combined graph stays keyed by `id`.** `GraphStore::open_keyed_by_id` makes it. Its rows are copies under ids that carry the repository's name, and no worktree shares it.
- **The guard learns a second rule.** `tests/scope_guard.rs` fails for a statement that finds a row of a keyed table by `id`. Five statements are listed as right as they stand: four lines of export text for another database, and one docs lookup that matches an id or any id ending with it, which scans whatever the first half does.
- **The docs crate looks ids up in one `UNWIND` join on the key**, in place of a list on `id`, which would scan.
- **Marker text is resolved in two passes over the statement** (which views, then the keys). Measured alone: 2.4 microseconds for one lookup in an optimized build, 0.5 ms for a list of 500 keys; about 16 times that in a test build, which is where the extra index time in the test-build numbers comes from. Left as is; one pass that copies slices would roughly halve it.

## After the whole-branch review

One reader who had not seen the work read the whole branch. Fixed, each with a test that failed first:

- **A removal cut off half way left a `File` row nothing could find again.** A file's rows are now found by the file's path in every removal and rewrite, never by a key, and the `Module` row, which the view's map is read from, goes last. The single-file rewrite also removes the old version's `Statement` rows, which used to be overwritten because they had the same key. Tests: `a_file_row_a_cut_off_removal_left_is_removed_by_the_next_one`, `..._does_not_double_when_the_file_returns`, `rewriting_a_file_leaves_none_of_the_old_version_s_statements`, `replacing_files_in_bulk_leaves_one_row_of_each_per_path`.
- **A session behind the daemon kept its first answer about keys for good.** One that read the graph before the daemon rebuilt it would have found every row by `id`, reading the whole table each time, until it was restarted. It now asks again every ten seconds. Tests in `daemon_kuzu_backend.rs`.
- **A map load that raced a commit could fail where another load had already succeeded.** `publish_key_map` now counts a view that has its map as loaded. Test in `store.rs`.
- **A graph that could not be asked its shape was taken for a new one.** `tables_have_keys` now tells "no `Symbol` table" from "could not ask", and the open fails on the second. Tests in `schema.rs`.

Left as they are, with what each costs:

- **A reader does not resolve a key and run its statement in one snapshot.** A lookup of a symbol in a file that is being rewritten can resolve the old key just before the write commits and find nothing, once; the next lookup finds it. Before keys, a reader saw the old rows or the new ones. Closing it takes a lock shared by resolve-and-run and exclusive for commit-and-publish, which belongs with Part 3's work on who reads what while a view changes.
- **Nothing tells a process that another process committed.** The design relies on one writing process per graph file (the daemon, or a tool that holds the write lock) and on a read-only handle being a snapshot from its open.
- **The guard reads literal labels.** A statement whose label is a format placeholder is not checked.
- **The marker reader does not know comments.** A `//` comment with an apostrophe in a statement that also holds a marker leaves later markers unresolved; the engine then fails by name.
- **The client asks the stamp, the store asks the table.** They agree except while a graph is being rebuilt.
- **An empty graph keyed by `id` is indexed, then rebuilt.** As tested; a new graph is never in this state.
- **No test for a failed `COMMIT` or a failed `COPY` dropping a write's map changes**, and none here for the rebuild on first write: the comparison run covers the rebuild end to end (a graph Part 1's tool wrote, rebuilt by this build, exports the same 14 files as a fresh one).
- **Not built: a check for more than one row per id in a view.** With `id` no longer the key, the engine does not refuse a second row; a `doctor` check would catch one.
