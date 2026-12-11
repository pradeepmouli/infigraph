# Code Parsing — How It Works

This document describes how Infigraph parses source code, extracts symbols and relationships, builds a graph, and enables search. The core logic lives in `crates/infigraph-core/` with language definitions in `crates/infigraph-languages/`.

---

## Table of Contents

1. [Architecture Overview](#architecture-overview)
2. [Entry Points](#entry-points)
3. [Language Detection and Registry](#language-detection-and-registry)
4. [File Discovery](#file-discovery)
5. [Tree-Sitter Parsing](#tree-sitter-parsing)
6. [Grammar Plugin System (ANTLR)](#grammar-plugin-system-antlr)
7. [Symbol Model](#symbol-model)
8. [Edge Extraction](#edge-extraction)
9. [Graph Storage (Kùzu)](#graph-storage-kùzu)
10. [Incremental Indexing](#incremental-indexing)
11. [Embeddings](#embeddings)
12. [Search](#search)
13. [Watch Mode](#watch-mode)
14. [Route and Contract Extraction](#route-and-contract-extraction)
15. [Multi-Repo Groups](#multi-repo-groups)

---

## Architecture Overview

```
File Discovery ──► Language Detection ──► Tree-Sitter Parse ──► AST
                                                                 │
                                                    ┌────────────┴────────────┐
                                               entities.scm              relations.scm
                                               (symbols)                 (edges)
                                                    │                         │
                                                    ▼                         ▼
                                              SymbolKind::*             CALLS, IMPORTS,
                                              Function, Class,         INHERITS, READS,
                                              Method, Struct...        WRITES, TESTED_BY
                                                    │                         │
                                                    └─────────┬───────────────┘
                                                              ▼
                                                    Kùzu Graph Database
                                                    (.infigraph/graph.kuzu)
                                                              │
                                              ┌───────────────┼───────────────┐
                                         Embeddings        BM25 Index     HNSW Index
                                     (potion-base-8M)   (.bm25_cache)   (.usearch)
                                              │               │               │
                                              └───────────────┴───────────────┘
                                                              │
                                                     Hybrid Search
                                              (BM25 + vector + regex grep)
```

The pipeline runs in this order:

1. Walk the directory tree, detect language per file
2. Hash each file (SHA-256), skip unchanged files (incremental)
3. Parse source via tree-sitter (or ANTLR grammar plugin for unsupported languages)
4. Run `entities.scm` query to extract symbols (functions, classes, methods, etc.)
5. Run `relations.scm` query to extract edges (calls, imports, inherits, etc.)
6. Extract statements, routes, and additional analysis edges
7. Bulk-load symbols and edges into Kùzu via Parquet COPY
8. Generate embeddings for new/changed symbols
9. Prune stale symbols from deleted files

---

## Entry Points

### Infigraph struct

`CodeIndex` is the top-level driver (analogous to `DocIndex` for documents). Key methods:

| Method | What it does |
|--------|-------------|
| `open(root, lang_registry)` | Opens or creates `.infigraph/` dir, sets up graph DB path |
| `init()` | Initializes Kùzu schema, opens the graph store |
| `index()` | Main incremental indexing routine |
| `reindex()` | Full wipe and rebuild |

### MCP Tools

| Tool | Purpose |
|------|---------|
| `index_project` | Index a project (prefers CLI subprocess, falls back to in-process) |
| `search` | Unified hybrid search (BM25 + vector + grep) |
| `get_doc_context` | Source + callers + callees for a symbol |
| `find_all_references` | All usages of a symbol across the codebase |
| `trace_callers` / `trace_callees` | Call chain traversal |
| `transitive_impact` | Blast radius analysis |
| `watch_project` | Start background file watcher |

### CLI

The `infigraph` binary (`crates/infigraph-cli/`) exposes `index`, `reindex`, `search`, `watch`, and analysis subcommands.

---

## Language Detection and Registry

### LanguageRegistry

`LanguageRegistry` (`crates/infigraph-core/src/lang/registry.rs:9-16`) maps file extensions to language packs.

### LanguagePack

Each language is defined as a `LanguagePack` (`crates/infigraph-core/src/lang/mod.rs:42-47`):

```rust
struct LanguagePack {
    name: &'static str,
    extensions: &'static [&'static str],
    backend: ParserBackend,
    custom_edges: Option<...>,
}
```

### ParserBackend

`ParserBackend` enum (`crates/infigraph-core/src/lang/mod.rs:32-39`):

```rust
enum ParserBackend {
    TreeSitter {
        grammar: Language,          // tree-sitter grammar
        entity_query: Query,       // entities.scm compiled
        relation_query: Query,     // relations.scm compiled
    },
    Custom(Box<dyn CustomExtractor>),
}
```

### Bundled languages

`bundled_registry()` (`crates/infigraph-languages/src/lib.rs:182-425`) registers all 62 supported languages. Each language has:

- A `tree-sitter-<lang>` crate providing the grammar
- `entities.scm` — tree-sitter query for symbol extraction
- `relations.scm` — tree-sitter query for relationship extraction
- `lang.toml` — language metadata

All query files live under `crates/infigraph-languages/languages/<lang>/`.

### Supported languages (62)

Rust, Python, JavaScript, TypeScript, Java, Go, C, C++, C#, Ruby, PHP, Swift, Kotlin, Scala, Dart, Elixir, Haskell, Lua, R, Julia, Perl, Bash, PowerShell, Zig, Nim, OCaml, Erlang, Clojure, F#, Groovy, MATLAB, Fortran, COBOL, Ada, Pascal, Verilog, SystemVerilog, VHDL, Assembly, Makefile, CMake, Dockerfile, HCL/Terraform, Nix, YAML, TOML, JSON, XML, HTML, CSS, SCSS, SQL, GraphQL, Protobuf, Thrift, Svelte, Vue, JSX, TSX, Markdown, LaTeX, Typst.


#### JavaScript and TypeScript extensions

Three packs share one declaration, `lang::{TYPESCRIPT, TSX, JAVASCRIPT}`
(`crates/infigraph-core/src/lang/extensions.rs`): `typescript` claims `.ts`,
`.mts` and `.cts`; `tsx` claims `.tsx`; `javascript` claims `.js`, `.jsx`,
`.mjs` and `.cjs`. `.mts`, `.cts` and `.cjs` are the module-system variants
of the same grammars, so they are indexed, watched and listed by
`infigraph languages` like their siblings.

Every consumer keyed by extension reads that declaration instead of keeping a
copy: the packs themselves, route language detection, the test-file name
heuristics (`*.test.mts`, `*.spec.cjs`, ...), the security, bridge and
reflection rules (a rule whose list names one extension of a pack applies to
the whole pack, via `lang::extension_selected`), and the `infigraph agent`
language census (labelled by pack: `.jsx` counts as JavaScript). A new
member of a pack is added in that one file. The exception is the Claude Code
hook `infigraph-enforce.sh`, whose source-file glob is a shell literal;
`crates/infigraph-cli/tests/hook_extensions.rs` fails when it lacks one.
---

## File Discovery

File discovery walks the project directory via a shared component
(`infigraph_core::ignore_rules`, `crates/infigraph-core/src/ignore_rules.rs`),
applying:

### Ignored directories

A fixed safety list is always excluded regardless of any ignore file:
`.infigraph`, `.git`, `node_modules`, `__pycache__`, `.venv`, `venv`,
`target`, `build`, `dist`, `.tox`, `vendor`, `.idea`, `.mypy_cache`,
`coverage`, `.pytest_cache`.

Beyond that, real `.gitignore` rules are honored (via the `ignore` crate),
plus a custom `.infigraphignore` file recognized with the same syntax and
directory-level semantics as `.gitignore` — so a project-specific
convention (e.g. an agent worktree scratch directory) is excluded as long
as it's listed in either file, without needing a code change.

### File selection

A file is indexed if:
1. Its extension matches a registered `LanguagePack` in the registry
2. It's not a binary file
3. It's under configurable size limits

Directories are excluded by `.gitignore`, `.infigraphignore`, and a fixed
safety list (`node_modules`, `target`, `vendor`, `dist`, `build`, …) that
applies regardless of what either file says.

#### Indexing a directory those rules exclude

`[index] include` in `.infigraph/config.toml` names directories to index
anyway — a vendored reference library worth having in the graph:

```toml
[index]
include = ["node_modules/@acme/reference-lib", "vendor/upstream-sdk"]
```

Entries are directory paths matched literally — not globs, so list each
one. A pnpm-style symlinked directory works as an entry.

**What an include overrides, and what it does not.** `.gitignore` says
"not under source control"; that is what an include is for. Your
`.infigraphignore` says "not worth indexing"; an include does not override
that. The project's `.infigraphignore` keeps applying inside an included
directory, matched against the path *relative to* it — so `node_modules/`
no longer matches (the include works) while `src/parser.c` still does:

```
# .infigraphignore
node_modules/        # the include overrides this
src/parser.c         # this still applies inside the included directory
```

`.git/` and a nested `node_modules/` are always excluded, and a
`.gitignore` *inside* the included directory still applies. The file
watcher honors the same rules, so edits there reindex like any other file.

**An include must still resolve inside the project root.** File identity
in the graph is the path relative to that root (`scan_changed_files`
drops anything `strip_prefix(root)` rejects), so a directory living
elsewhere has no key and cannot be indexed by this mechanism at all. To
index a dependency's source — a crate in the cargo registry, say — index
it as its own project and join the two with a group
(`group_create` / `group_add` / `group_link`); that is what the multi-repo
machinery is for. See `docs/REMOTE-MULTI-REPO.md`.

What the layers differ on is *trust*, not reach. A project's own
`.infigraph/config.toml` may not write an absolute entry or one climbing
out with `..`, so a repository you clone cannot point your indexer
anywhere; `~/.infigraph/config.toml` and the environment may, since those
are yours. Either way the entry has to land inside the project being
walked, or it is dropped.

The two layers **union** rather than override, unlike a scalar setting:
"always index this" and "index this vendored library" are both true at
once. The env var `INFIGRAPH_INDEX_INCLUDE` is comma-separated and
replaces both. An entry naming no directory warns once per process rather
than silently indexing nothing.

#### Excluding a path from one index only

`.gitignore`, `.infigraphignore` and the safety list apply to every
indexer. `[ignore]` adds patterns for one domain — the code graph or the
document index — on top of them:

```toml
[ignore]
code = ["docs/", "*.generated.ts"]   # not in the code graph; still a document
docs = ["CHANGELOG.md", "/vendor/"]  # not in the document index; code is unaffected
```

An entry is one `.gitignore` line, read against the project root: `/docs/`
anchors at the root, `docs/` matches at any depth, `*.md` matches any
Markdown file. `!` re-includes only within the same list; it cannot
re-admit what `.gitignore`, the safety list or `.infigraphignore`
excluded — that is what `[index] include` is for. An entry with a `..`
component can never match inside the project and warns once instead.

The patterns also hold inside an `[index] include` directory, matched
against the path below it, as `.infigraphignore` does. The code watcher
and the document watcher use the same rules as their walk, and rebuild
them on a timer, so an edit reaches a running watcher within five
minutes. A file a new pattern excludes leaves the index on its next full
scan.

`[ignore] vector` is different in kind: a matching file is parsed, stored
in the graph and found by name and text like any other, but its symbols get
no vector, so meaning-based search does not rank them. It is for generated
code, which can be most of a repository's symbols and most of the memory its
vectors take:

```toml
[ignore]
vector = ["packages/*/src/types.ts", "**/generated/"]
```

Vectors a file already had are dropped by the next index run after it is
listed. Clone detection's body vectors (`clone-bodies.bin`) are not affected.

Project and user layers **union**, like `include`. The environment
(`INFIGRAPH_IGNORE_CODE`, `INFIGRAPH_IGNORE_DOCS`, `INFIGRAPH_IGNORE_VECTOR`, comma-separated, so a
pattern containing a comma can be written in TOML only) **adds** to both
files' lists and never replaces them: an ignore only removes files, so a
stray variable must not be able to re-admit what the project excluded.
The only way to relax an ignore is to edit the config file. (This is the
opposite of `INFIGRAPH_INDEX_INCLUDE`, which replaces the `include` list:
there a replaced list re-admits fewer files.) There is no trust difference
between layers, because a pattern can only remove files, never reach
outside the project.

Link-following in the document index asks the same rules. A document a
link points at is indexed only if the walk of that directory would have
listed it: a link into a `.gitignore`d path, an `[ignore] docs` pattern, or
a safety-listed directory (`vendor/`, `coverage/`, … as well as `target/`)
does not pull the file in. This is a change: a gitignored document that was
reachable only by a link used to be indexed, and is not any more. Hidden
directories (`.github/`, `.idea/`) stay excluded below the repository root,
as they are for the walk.

Every scan of the project's source tree asks these same rules: the code
indexer, text search, the security scan, the manifest scan (`*.csproj`),
the cross-service scans, bridge detection, config discovery,
`semantic_diff` (both refs, judged by the project's configuration) and the
language census of `infigraph agent`. Each used to carry its own skip list
and none read `.gitignore`. What that changed:

- A `.gitignore`d, `.infigraphignore`d or `[ignore] code` path no longer
  contributes manifest rows, cross-service edges, bridges, config bindings,
  diff entries or language counts.
- A directory the old private lists skipped by name but the shared rules do
  not -- `bin/`, `obj/`, `out/`, `generated/`, `third_party/`, `CMakeFiles/`
  -- is now walked unless the project's `.gitignore` or `.infigraphignore`
  names it (C# repositories that do not ignore `bin/` and `obj/` will see
  them in manifest scans and language counts). They are not on the safety
  list, because `bin/` is also where Rust keeps `src/bin/`.
- Hidden files are not read by the cross-service scans any more (they used
  to skip hidden directories but would read a hidden file). Config
  discovery still looks at `.env` and `.env.<profile>`, but through the same
  ignore rules: a `.env` or `.env.local` the project `.gitignore`s -- nearly
  every project does -- is no longer bound, while a committed `.env.example`
  or `.env.production` still is.

A directory you name yourself is not discovered, so the rules do not apply:
`ingest_directory*`, the cozo and neo4j structured ingest and reflection's
fixed config-file reads take the path the caller named.

#### Stopping one language

Two different things, two different switches:

- **Not indexing it** — an `[ignore] code` glob. There is no per-language
  index toggle; the glob is the one way, and it stops the language
  everywhere at once: the walker never reads the files, the code watcher
  never marks them, and SCIP has nothing of that language left to enrich.

  ```toml
  [ignore]
  code = ["**/*.py"]      # Python is not indexed, watched or enriched
  ```

  Files already in the graph leave it on the next full scan.
- **Not enriching it** — `[scip] disable = ["python"]` (or
  `INFIGRAPH_SCIP_DISABLE=python,tsx`, which adds to the files). The files
  are still indexed and watched; only the compiler-grade SCIP pass skips
  that language. An indexer that serves several languages (scip-typescript:
  typescript, javascript, tsx, jsx) is skipped only when all of them are
  disabled. The project list and `~/.infigraph/config.toml` (machine-wide)
  combine. A language Infigraph indexes that no SCIP indexer serves
  (`yaml`, `toml`) may be listed too: it is never enriched either way, and
  `infigraph doctor` says so. A name that is no language at all (a typo) is
  refused by `infigraph index` and failed by `infigraph doctor`.

  ```toml
  [scip]
  disable = ["c", "cpp", "yaml"]   # scip-clang never starts here
  ```

### Parallel processing

Files are processed in parallel using `rayon`'s `par_iter` for extraction and hashing.

---

## Tree-Sitter Parsing

### extract_file (`crates/infigraph-core/src/extract/mod.rs:18-72`)

The core parsing function for a single file:

1. Set the tree-sitter `Language` on a thread-local parser (`TS_PARSER`)
2. Parse source code into an AST tree
3. Run `extract_entities` — executes `entities.scm` query against the AST
4. Run `extract_relations` — executes `relations.scm` query against the AST
5. Run `extract_statements_for_symbols` — extracts statement-level detail
6. Generate route → handler CALLS edges via `generate_route_handler_edges`
7. Compute SHA-256 `content_hash` of the file

### entities.scm — Symbol extraction

Each language's `entities.scm` is a tree-sitter query that captures symbol definitions. Example pattern:

```scheme
;; Capture function definitions
(function_definition
  name: (identifier) @name) @definition.function

;; Capture class definitions
(class_definition
  name: (identifier) @name) @definition.class
```

Capture names like `@definition.function`, `@definition.class`, `@definition.method` map to `SymbolKind` variants. The extraction layer reads start/end positions, visibility modifiers, parameters, return types, and docstrings from the AST context.

### relations.scm — Edge extraction

Each language's `relations.scm` captures relationships:

```scheme
;; Capture function calls
(call_expression
  function: (identifier) @reference.call)

;; Capture imports
(import_statement
  module_name: (dotted_name) @reference.import)

;; Capture inheritance
(class_definition
  superclasses: (argument_list
    (identifier) @reference.inherits))
```

Capture names like `@reference.call`, `@reference.import`, `@reference.inherits` map to edge types (CALLS, IMPORTS, INHERITS).

---

## Grammar Plugin System (ANTLR)

For languages without tree-sitter grammars, Infigraph supports ANTLR-based grammar plugins.

### Plugin structure

Each plugin provides:
- `plugin.toml` — metadata (language name, extensions, grammar files)
- `.g4` files — ANTLR grammar definitions (externally owned, never modified)

### Execution model

```
Rust host ──stdin/stdout JSON──► JVM subprocess (GrammarDriver.java)
                                      │
                                 ANTLR Parser
                                      │
                                 Symbol/Edge JSON
```

- **Rust host:** `crates/infigraph-grammar-plugin/src/driver.rs:150-173` — `parse()` method sends source code to the JVM process and reads back extracted symbols/edges as JSON
- **JVM driver:** `driver/src/main/java/com/infigraph/driver/GrammarDriver.java` — loads ANTLR grammars, parses source, walks the parse tree, and emits structured JSON
- **Plugin registration:** `register_grammar_plugins()` (`crates/infigraph-grammar-plugin/src/lib.rs:64-144`) scans for `plugin.toml` files and registers each as a `Custom` backend in the language registry

### Difference from tree-sitter path

| Aspect | Tree-Sitter | Grammar Plugin |
|--------|------------|----------------|
| Grammar source | Rust crate (`tree-sitter-<lang>`) | `.g4` files + JVM |
| Query language | `.scm` (S-expression) | Java visitor pattern |
| Performance | In-process, fast | Subprocess, slower |
| Setup | Zero (bundled) | Requires JVM |

---

## Symbol Model

### SymbolKind

`SymbolKind` enum (`crates/infigraph-core/src/model/mod.rs:6-21`):

```rust
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Interface,
    Trait,
    Enum,
    Module,
    Variable,
    Constant,
    Test,
    Section,
    Route,
    Field,
}
```

### Symbol node fields (Kùzu)

The `Symbol` node table stores:

| Field | Type | Description |
|-------|------|-------------|
| `id` | STRING (PK) | Unique symbol identifier (typically `file::name` or qualified path) |
| `name` | STRING | Symbol name |
| `kind` | STRING | One of the SymbolKind variants |
| `file` | STRING | Source file path (relative to project root) |
| `start_line` | INT64 | First line of the symbol definition |
| `end_line` | INT64 | Last line of the symbol definition |
| `signature_hash` | STRING | Hash of the symbol's signature (for change detection) |
| `language` | STRING | Programming language |
| `visibility` | STRING | `public`, `private`, `protected`, etc. |
| `parent` | STRING | Parent symbol ID (for nested definitions) |
| `docstring` | STRING | Documentation string / comment |
| `complexity` | INT64 | Cyclomatic complexity |
| `parameters` | STRING | Parameter list (serialized) |
| `return_type` | STRING | Return type annotation |
| `category` | STRING | Semantic category |

---

## Edge Extraction

### Relationship types

All edge types are defined in `CREATE_SCHEMA` (`crates/infigraph-core/src/graph/schema.rs:16-106`):

| Edge | From → To | Properties | How extracted |
|------|-----------|-----------|--------------|
| `CALLS` | Symbol → Symbol | — | `relations.scm` `@reference.call` captures |
| `IMPORTS` | Module → Module | — | `relations.scm` `@reference.import` captures |
| `CONTAINS` | Module → Symbol | — | File-level containment |
| `INHERITS` | Symbol → Symbol | — | `relations.scm` `@reference.inherits` captures |
| `TESTED_BY` | Symbol → Symbol | — | Test function → tested function mapping |
| `READS` | Symbol → Symbol | — | Variable read access |
| `WRITES` | Symbol → Symbol | — | Variable write access |
| `DEFINES` | File → Symbol | — | File-level symbol ownership |
| `CALLS_SERVICE` | Symbol → Symbol | `method`, `path`, `target_service` | Cross-service call detection |
| `SIMILAR_TO` | Symbol → Symbol | `score` | Embedding similarity (clone detection) |
| `BRIDGE_TO` | Symbol → Symbol | `bridge_kind`, `detail` | Bridge/adapter pattern detection |
| `HAS_STATEMENT` | Symbol → Statement | — | Statement-level detail extraction |
| `HAS_CONCERN` | Symbol → Concern | — | Cross-cutting concern detection |
| `HAS_CONFIG` | Symbol → ConfigBinding | — | Configuration binding detection |
| `RESOLVES_TO` | Symbol → Symbol | `mechanism`, `config_source` | Dynamic resolution (DI, reflection) |
| `TAINT_FLOW` | Symbol → Symbol | `source_kind`, `sink_kind`, `path` | Taint analysis flow |
| `DEPENDS_ON` | Module → Dependency | `is_dev` | Package dependency |
| `MEMBER_OF` | Symbol → Cluster | — | Code cluster membership |
| `CONTAINS_FILE` | Folder → File | — | Directory structure |
| `CONTAINS_FOLDER` | Folder → Folder | — | Directory nesting |

### Other node tables

| Node | Fields | Purpose |
|------|--------|---------|
| `Module` | `id, name, file, content_hash, language` | File-level module (one per source file) |
| `File` | `id, path, language, size` | Physical file |
| `Folder` | `id, path` | Directory |
| `Dependency` | `id, name, version, ecosystem` | External package dependency |
| `Cluster` | `id, label` | Code cluster (from clustering analysis) |
| `Statement` | `id, kind, text, line` | Statement-level nodes |
| `Concern` | `id, name, kind` | Cross-cutting concerns |
| `ConfigBinding` | `id, key, value, source` | Configuration bindings |

### Edge resolution

Edges from `relations.scm` use **name-based resolution**: the query captures a called/imported/inherited name, and the extraction layer resolves it to a symbol ID by searching the current file's symbols and imported modules. Cross-file resolution uses the Module → IMPORTS → Module edges to follow import chains.

---

## Statement-Level Extraction

Beyond symbols and edges, Infigraph extracts **control-flow statements** from every function, method, and test. This powers complexity analysis, test context generation, and fine-grained understanding of function internals.

### How it works

`extract_statements_for_symbols` (`crates/infigraph-core/src/extract/mod.rs:74-99`):

1. Filters symbols to `Function`, `Method`, and `Test` kinds
2. Walks the AST via `collect_fn_nodes` (`extract/mod.rs:101-123`) — matches AST nodes to symbols by line range
3. For each matched function node, calls `extract_statements` (`crates/infigraph-core/src/analysis/mod.rs:16-34`) to extract control-flow nodes

### Statement types

Extracted statement kinds include:

| Kind | Example |
|------|---------|
| `If` | `if condition { ... }` |
| `ElseIf` | `else if condition { ... }` |
| `Else` | `else { ... }` |
| `For` | `for item in collection { ... }` |
| `While` | `while condition { ... }` |
| `DoWhile` | `do { ... } while (condition)` |
| `Loop` | `loop { ... }` (Rust) |
| `Match` | `match value { ... }` / `switch` |
| `Case` | Individual match/switch arms |
| `Try` | `try { ... }` |
| `Catch` | `catch (e) { ... }` / `except` |
| `Ternary` | `condition ? a : b` |
| `Guard` | Early return / guard clause |

### Storage

Statements are stored as `Statement` nodes in Kùzu, linked to their parent symbol via `HAS_STATEMENT` edges. Each Statement has: `id`, `kind`, `text`, `line`.

### Usage

- **Complexity analysis:** statement count and nesting depth contribute to cyclomatic complexity
- **Test context generation:** `generate_test_context` uses statements to understand what a function does internally
- **Code understanding:** `get_doc_context` includes statement breakdown for richer context

---

## Test Detection and TESTED_BY Edges

Infigraph automatically detects test functions and links them to the code they test via `TESTED_BY` edges.

### Test detection

During entity extraction, functions matching test patterns are assigned `SymbolKind::Test`:

| Language | Pattern |
|----------|---------|
| Rust | `#[test]`, `#[rstest]`, functions in `mod tests` |
| Python | `def test_*`, functions in `test_*.py` |
| JavaScript/TypeScript | `it()`, `test()`, `describe()` blocks |
| Java | `@Test` annotation |
| Go | `func Test*(t *testing.T)` |
| And more per language... |

### TESTED_BY edge derivation

`store.derive_tested_by_edges()` (called post-indexing):

1. Finds all symbols with `kind = 'Test'`
2. Traces each test's `CALLS` edges to find which non-test functions it invokes
3. Creates `TESTED_BY` edges from the tested function → the test function
4. Idempotent — safe to call multiple times (deletes and recreates)

### Test coverage analysis

The `get_test_coverage` MCP tool uses TESTED_BY edges to report:
- **Untested symbols** — functions/methods with no TESTED_BY edges, ranked by caller count (more callers = higher priority to test)
- **Test-to-code ratio** — percentage of functions covered by at least one test
- **Source code** of untested functions for immediate context

---

## Graph Storage (Kùzu)

### Database location

`.infigraph/graph.kuzu` — a Kùzu embedded graph database directory.

### Schema initialization

`CREATE_SCHEMA` (`crates/infigraph-core/src/graph/schema.rs:16-106`) — all tables created with `IF NOT EXISTS` for idempotency.

### Bulk loading

Like the document store, code indexing uses Parquet COPY for bulk loads:

1. Export symbols/edges as Arrow RecordBatches
2. Write to temporary Parquet files
3. `COPY <table> FROM '<parquet_path>'` into Kùzu

Old data for changed files is deleted via `DETACH DELETE` before re-inserting.

### Query layer

`crates/infigraph-core/src/graph/queries.rs` — provides typed query methods:
- `get_callers(symbol_id)`, `get_callees(symbol_id)` — direct call relationships
- `trace_callers(symbol_id, depth)`, `trace_callees(symbol_id, depth)` — transitive traversal
- `find_references(symbol_id)` — all usages across the graph
- `get_symbols_in_file(file)` — all symbols defined in a file
- `transitive_impact(symbol_id)` — downstream blast radius

### File hash storage

Content hashes are stored on `Module` nodes via the `content_hash` column. Retrieved by `get_file_hashes()` (`graph/cozo_store.rs:1405-1412`, `graph/store.rs:163-175`) for incremental indexing.

---

## Incremental Indexing

### How it works

1. Walk the directory tree, collect all source files
2. Hash each file with SHA-256
3. Load previously stored hashes via `get_file_hashes()`
4. **Skip** files whose hash hasn't changed
5. Re-parse and re-extract only changed/new files
6. Delete old symbols/edges for changed files via `DETACH DELETE`
7. Insert new symbols/edges via Parquet COPY
8. Delete symbols for files that no longer exist on disk (stale pruning)

### Change detection tool

`detect_changes` MCP tool / CLI command uses the diff module (`crates/infigraph-core/src/diff/compute.rs`) to compare the current file state against the indexed graph, reporting which files have changed, been added, or been removed.

---

## Embeddings

### Model

**potion-base-8M** (Model2Vec) — 256-dimensional, bundled locally at `models/potion-base-8M/`. No network calls or API keys required.

### EmbedProvider trait (`crates/infigraph-core/src/embed/mod.rs:55-65`)

```rust
pub trait EmbedProvider: Send + Sync {
    fn dimension(&self) -> usize;
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
    fn embed(&self, text: &str) -> Result<Vec<f32>> { /* default: batch of 1 */ }
}
```

### Implementations

| Implementation | Dimensions | Usage |
|---------------|-----------|-------|
| `Model2VecEmbedder` | 256 | Primary (used when model files are available) |
| `TrigramEmbedder` | configurable | Fallback (character trigram hashing, no model files needed) |

### Singleton instances

Two separate embedder singletons:
- `CODE_EMBEDDER` / `code_embedder()` — for code symbols
- `DOC_EMBEDDER` / `doc_embedder()` — for document chunks

Both initialized via `init_embedder` / `best_embedder` (`embed/mod.rs:311-340`).

### Storage

**Local mode:**
- Embeddings: `.infigraph/embeddings.bin` (code), `.infigraph/docs_embeddings.bin` (docs)
- HNSW index: `.infigraph/hnsw_index.usearch` + `.meta`

**Remote mode** (`--features remote`, `INFIGRAPH_BACKEND=neo4j`):
- Embeddings: Postgres + pgvector (`embeddings` table, `kind` column separates `symbol` vs `doc_chunk`)
- HNSW index: not used — brute-force scoring via materialized vectors from `all_embeddings(kind)`

### Input-hash skip (v3)

`embeddings.bin` v3 stores an FNV-1a hash of each symbol's input text (kind + name + file + language + docstring + parameters + return type) alongside its vector. `update_embeddings` (`embed/mod.rs:698-810`) only re-embeds a symbol when its current input hash no longer matches the stored one, so an edit that doesn't touch a symbol's name/docstring/signature costs nothing. When a pass embeds nothing and prunes nothing, both the write to `embeddings.bin` and the HNSW rebuild are skipped entirely. Files written by the prior v2 format load with hash `0` (always a mismatch on first touch) and are upgraded to v3 the next time embeddings for that project are saved.

### HNSW threshold

HNSW index is built only when the symbol/chunk count exceeds a threshold (100K+ for code, 200K+ for docs) or when an HNSW index already exists. Below the threshold, brute-force linear scan is used (fast enough for smaller codebases). Remote mode always uses brute-force.

---

## Search

### Unified search tool

The `search` MCP tool runs **three strategies in one call**:

1. **BM25** — keyword/term frequency matching
2. **Vector** — semantic similarity via embeddings
3. **Regex grep** — exact text pattern matching

Results are merged, deduplicated, and ranked.

### BM25Index (`crates/infigraph-core/src/search/mod.rs:29-35`)

```rust
struct BM25Index {
    docs: Vec<(String, String)>,                    // symbol_id → text
    inverted: HashMap<String, Vec<(usize, f32)>>,   // term → (doc_index, tf)
    avg_doc_len: f32,
}
```

Standard Okapi BM25 scoring with K1 and B parameters. Score computation in `compute_raw_scores()` (`search/mod.rs:200-274`).

### Persistent cache

BM25 index is persisted as `.infigraph/bm25_cache.bin` to avoid rebuilding across CLI/MCP sessions.

### Hybrid scoring

Combined score: `score = (1 - alpha) * bm25_normalized + alpha * vector_normalized`

Default `alpha = 0.3` for code search (0.5 for doc search). Scores are normalized by their respective maximum values before combining.

---

## Watch Mode

### watch_project (`crates/infigraph-core/src/watch/mod.rs:59-78`)

Uses the `notify` crate's `RecommendedWatcher` in recursive mode.

### Behavior

- Monitors the project directory for file changes
- Debounces changes (configurable `debounce_ms`)
- On change: triggers incremental reindex for affected files
- Emits `WatchEvent` via callback for MCP-side tracking
- Auto-started after `index_project`, `scip_import`, or `group_index`

### Watcher management (MCP)

- Tracked in `WatcherEntry` / `get_watchers` / `init_watchers` (`crates/infigraph-mcp/src/tools/watch.rs`)
- `get_watch_status` surfaces pending files needing full reindex (e.g., cross-file call-edge changes)
- `stop_watch` signals the watcher to stop via channel

### Limitations

Single-file changes can be incrementally re-parsed, but changes affecting cross-file edges (e.g., renaming a function called from other files) may require a broader reindex. The watch status tool reports when this is the case.

---

## Route and Contract Extraction

### Route detection (heuristic)

`detect_routes()` (`crates/infigraph-core/src/routes/mod.rs:51-75`):

1. Query all `Function`/`Method` symbols from the graph
2. For each, call `detect_route_from_symbol` — heuristic matching on name, decorator, and docstring patterns
3. Per-language detectors in `routes/{python,go,java,js_ts,rust,ruby,php,csharp,elixir,generic}.rs`
4. Framework sniffers (`detect_python_framework`, `detect_java_framework`, `detect_rust_framework` in `routes/helpers.rs:93-195`) identify which web framework is in use

Detected patterns include:
- Python: Flask `@app.route`, Django `urlpatterns`, FastAPI decorators
- Java: Spring `@RequestMapping`, JAX-RS `@Path`
- Go: `http.HandleFunc`, Gin/Echo/Chi router calls
- Rust: Actix `#[get]`/`#[post]`, Axum router
- JavaScript/TypeScript: Express `.get()`/`.post()`, Next.js file-based routes
- And more per language

### Contract extraction (structured)

The newer, more rigorous mechanism for multi-repo use:

`sync_group_contracts → extract_contracts` (`crates/infigraph-core/src/multi/mod.rs`):

- Extracts one structured route fact per real endpoint at index time
- Consumed uniformly by the cross-service linker
- Distinct from the heuristic `detect_routes` — produces `Contract` structs with `kind`, `service`, `method`, `path`, `symbol_id`, `file`

### Cross-service call detection

`crates/infigraph-core/src/multi/cross_service.rs`:

- `scan_source_for_urls` — finds URL patterns in source code
- `extract_api_paths` — extracts API path patterns
- `link_cross_service_calls` (line 491-700) — matches caller URLs against contracts from other repos, creates `CALLS_SERVICE` edges

---

## Multi-Repo Groups

### Concept

Groups allow indexing and querying across multiple repositories as a unified graph.

### Workflow

```
group_create("my-group")
  → group_add("my-group", "repo-a", path)
  → group_add("my-group", "repo-b", path)
  → group_build("my-group")
      Step 1: Index all repos
      Step 2: Sync contracts
      Step 3: Link cross-service calls (CALLS_SERVICE edges)
      Step 4: Build combined graph
      Step 5: Index docs + cross-repo doc linking
```

### Combined graph

`build_combined_graph()` (`crates/infigraph-core/src/multi/combined.rs:22-245`):

1. Creates a fresh combined Kùzu DB at a group-specific path
2. For each repo: exports Symbol, Module, File nodes and all edge tables to Parquet
3. Prefixes every ID with `[{repo_name}]::` to avoid collisions across repos
4. `COPY FROM` all Parquet files into the combined store
5. Runs `resolve_cross_repo()` to create cross-repo edges using contracts

### Registry

`Registry` stores repo entries (name, path, symbol count) and group definitions (repos, contracts). Persisted to disk and loaded by all group operations.

### Git worktree lifecycle

`infigraph clone <src> <dst>` copies an existing project's `.infigraph/` index into a new location (excludes locks, logs and the source's restore pools -- snapshots, `graph.previous.*`, `graph.corrupt.*` -- which are its history and meaningless to a clone; doesn't index) — the primitive the worktree commands below build on.

`infigraph worktree init <path>` bootstraps a newly created git worktree: clones the main worktree's `.infigraph/` (if present), then incrementally reindexes so unchanged files are skipped via content-hash comparison. `infigraph worktree teardown <path>` cleans up a removed worktree — stops its daemon and evicts its registry entry, but never deletes `.infigraph/` from disk. It asks the daemon to stop over its control socket, which lives outside the worktree (`ReadEndpoint::for_root`), so it works after `git worktree remove` has deleted the directory; the endpoint and registry lookups canonicalise the path leniently (`project::canonicalize_lenient`: the deepest existing ancestor, plus the missing components), so a deleted path still names what its canonical form did while it existed, e.g. on macOS's `/var` → `/private/var`. The `watch.stop` sentinel remains the fallback for a daemon that cannot take the request, when the directory still exists. A daemon whose root is deleted also exits on its own within a coordinator tick (#136). `infigraph worktree reconcile [--global]` diffs the registry against live `git worktree list` output (`find_worktree_drift` in `crates/infigraph-core/src/worktree.rs`): it actually evicts teardown candidates but only reports bootstrap candidates, never auto-indexing them. `infigraph doctor` surfaces the same drift as warnings under the `worktrees` category.

`infigraph worktree clean [PATH...] [--global] [--apply] [--unfinished] [--deps] [--docs] [--restore-points]` (#210, `crates/infigraph-core/src/worktree_clean.rs`) reclaims what *finished* worktrees keep carrying. It is a dry run unless `--apply`, and lists every worktree of the repos in scope with the reason it is skipped. A worktree is eligible only if git says it is finished -- `git status --porcelain` empty (untracked, non-ignored files count), its branch contained in a ref that is neither the branch itself nor its upstream (or, detached, its commit reachable from some ref; a squash-merged branch is *not* contained), not `git worktree lock`ed, not the main worktree, not the directory the process runs in -- and nothing holds it: no `PROJECT_LOCKS` file held, no live process the durable state ties to the path, and, for `target/`, no cargo build holding `target/<profile>/.cargo-lock`. `--apply` re-plans each worktree immediately before deleting from it (a session can start between the table and the delete), then runs the same `cmd_worktree_teardown` that `reconcile` uses. What is removed from `.infigraph/` is an allow-list (`ops::classify_entry`): the graph and its WAL/health files, `embeddings.bin` and its sidecars, the BM25 and HNSW caches, locks, logs, scratch directories, the `last-run.*` records of the runs that built the graph. `config.toml`, `sessions/`, `structured-schemas/`, `learned/` and anything unlisted stay; the document index (`docs.kuzu*`, `docs_*`) stays unless `--docs` (it can hold Confluence pages that need credentials to bring back); snapshots and quarantined or retired graphs stay unless `--restore-points`. `target/` and, with `--deps`, `node_modules/` go only if they are real directories (never symlinks) that git ignores. The surviving `.infigraph/` is what tells `doctor` and `reconcile` the worktree was cleaned on purpose; `doctor` expects registration only of a directory that holds an index (a graph or a document store), and `infigraph worktree init <path>` rebuilds a cleaned worktree. `PATH...` selects trees: each path, or any path inside a tree, names its owner (longest prefix); a path in no worktree is an error and nothing is applied, and no dead registry entry is evicted when paths are given. `--unfinished` lifts the two refusals about work (uncommitted changes, a branch not merged anywhere) and no other: a held, main, current, `git worktree lock`ed, missing or unreadable tree is still skipped. From such a tree only what the planner already lists may go (derived `.infigraph/` entries, an ignored real `target/`, `node_modules/` with `--deps`, the document index with `--docs`); restore points are never taken from it even with `--restore-points`, and no tracked or untracked file, `config.toml` or `sessions/` is touched. Its line ends with `run `infigraph worktree init <path>` to index it again`, and the dry run states the scope in a sentence before the list. Each cleaned worktree is one line in `~/.infigraph/logs/audit.log`, and the header prints the free space with `doctor`'s own verdict (`doctor::disk_status`). Orphan object files in a shared cargo target directory are out of the product's scope: `scripts/prune-build-cache.sh`.

In Claude Code, `infigraph install` registers `~/.claude/hooks/infigraph-worktree.sh` for both `PreToolUse` and `PostToolUse` on Bash. For a `git worktree add|remove|prune` command, the `PreToolUse` run snapshots `git worktree list --porcelain` to `$TMPDIR/infigraph-worktree-hook/<tool_use_id>.list`; the `PostToolUse` run diffs it against the list after the command, deletes the snapshot, and runs, detached and in order: `infigraph worktree teardown` for each removed worktree, `infigraph worktree init` for each added one (only when the main worktree has a `.infigraph/`, so it never starts indexing a repo Infigraph does not already index), then `infigraph worktree reconcile`. Output goes to `<main worktree>/.infigraph/worktree-hook.log`. Without a snapshot it falls back to `reconcile` alone; a call that fails never reaches `PostToolUse`, and its snapshot is swept after an hour. Other agents have no such hook and run `worktree init`/`teardown` by hand.

### Group search

`group_search` (`combined.rs`) runs hybrid BM25+vector search across the combined graph. `group_query` executes arbitrary Cypher against it.
