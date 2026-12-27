//! A graph this build makes keys a file's rows by `vkey`: the id and a form of the file's
//! content hash. Two versions of one path can then stand in one table, which is what a
//! store shared by worktrees needs; `id` stays what every caller names a row by.
//!
//! What must hold: a caller never sees a key; a row is found by its id through the view's
//! map of path to hash; a write's new keys are its own until it commits; and a graph an
//! older build wrote keeps working, keyed by `id`, until it is rebuilt.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use infigraph_core::graph::scope::Scope;
use infigraph_core::graph::view_map;
use infigraph_core::graph::{
    id_scheme, names, Concern, GraphBackend, GraphQuery, GraphStore, KuzuBackend, KEYED_NODE_TABLES,
};
use infigraph_core::model::{
    FileExtraction, Relation, RelationKind, Span, Statement, StatementKind, Symbol, SymbolKind,
};

const A: &str = "src/a.rs";
const B: &str = "src/b.rs";
/// Two contents of `src/a.rs`: 64 hex characters each, as the extractor writes them.
const HASH_1: &str = "1111111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_2: &str = "2222222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HASH_B: &str = "3333333333333333cccccccccccccccccccccccccccccccccccccccccccccccc";

fn symbol(file: &str, name: &str) -> Symbol {
    Symbol {
        scip_id: None,
        id: format!("{file}::{name}"),
        name: name.to_string(),
        kind: SymbolKind::Function,
        span: Span {
            file: file.to_string(),
            start_line: 1,
            start_col: 0,
            end_line: 3,
            end_col: 1,
        },
        signature_hash: "sig".to_string(),
        parent: None,
        language: "rust".to_string(),
        visibility: Some("public".to_string()),
        docstring: None,
        complexity: 1,
        parameters: None,
        return_type: None,
    }
}

fn file(path: &str, hash: &str, names: &[&str]) -> FileExtraction {
    FileExtraction {
        file: path.to_string(),
        language: "rust".to_string(),
        content_hash: hash.to_string(),
        symbols: names.iter().map(|name| symbol(path, name)).collect(),
        relations: vec![],
        statements: vec![],
    }
}

fn calls(source: &str, target: &str) -> Relation {
    Relation {
        source_id: source.to_string(),
        target_id: target.to_string(),
        kind: RelationKind::Calls,
        span: None,
        receiver: None,
    }
}

fn new_store() -> (tempfile::TempDir, GraphStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
    (dir, store)
}

fn write(store: &GraphStore, extraction: &FileExtraction) {
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    store
        .upsert_file_conn(&conn, extraction, &lock, store.sole_scope())
        .unwrap();
}

fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    conn.query(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
        .map(|row| row.iter().map(|v| v.to_string()).collect())
        .collect()
}

fn column(store: &GraphStore, cypher: &str) -> BTreeSet<String> {
    rows(store, cypher)
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .collect()
}

/// The key of the symbol with this id, read off the row itself.
fn key_of(store: &GraphStore, id: &str) -> Vec<String> {
    column(
        store,
        &format!("MATCH (s:Symbol) WHERE s.id = '{id}' RETURN s.vkey"),
    )
    .into_iter()
    .collect()
}

// ── the tables ──────────────────────────────────────────────────────────────

#[test]
fn a_new_graph_keys_its_file_rows_by_vkey() {
    let (_dir, store) = new_store();
    assert!(store.has_keys());
    assert!(store.sole_scope().keyed());
    for table in KEYED_NODE_TABLES {
        // `table_info` rows are (property id, name, type, default expression, primary key).
        let info = rows(&store, &format!("CALL table_info('{table}') RETURN *"));
        let keys: Vec<&str> = info
            .iter()
            .filter(|row| row.last().map(String::as_str) == Some("True"))
            .map(|row| row[1].as_str())
            .collect();
        assert_eq!(keys, ["vkey"], "primary key of {table}: {info:?}");
        assert!(
            info.iter().any(|row| row[1] == "id"),
            "{table} keeps its id column: {info:?}"
        );
    }
    let folder = rows(&store, "CALL table_info('Folder') RETURN *");
    assert!(
        folder.iter().all(|row| row[1] != "vkey"),
        "a folder has no version: {folder:?}"
    );
}

#[test]
fn a_new_graph_is_stamped_with_the_scheme_that_has_keys() {
    let (_dir, store) = new_store();
    let conn = store.connection().unwrap();
    let exec = infigraph_core::graph::query_exec::LocalExec::new(&conn);
    assert_eq!(id_scheme::stored(&exec), Some(id_scheme::ID_SCHEME));
    const { assert!(id_scheme::ID_SCHEME >= id_scheme::KEYS_SINCE_SCHEME) };
}

// ── what a key is ───────────────────────────────────────────────────────────

#[test]
fn a_file_rows_key_is_its_id_and_sixteen_characters_of_the_hash() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    assert_eq!(
        key_of(&store, "src/a.rs::f"),
        ["src/a.rs::f@1111111111111111"]
    );
    assert_eq!(
        column(&store, "MATCH (m:Module) RETURN m.vkey"),
        BTreeSet::from(["src/a.rs@1111111111111111".to_string()])
    );
    assert_eq!(
        column(&store, "MATCH (f:File) RETURN f.vkey"),
        BTreeSet::from(["src/a.rs@1111111111111111".to_string()])
    );
    // The id is what it always was.
    assert_eq!(
        column(&store, "MATCH (s:Symbol) RETURN s.id"),
        BTreeSet::from(["src/a.rs::f".to_string()])
    );
}

#[test]
fn every_way_of_writing_a_file_gives_it_the_same_keys() {
    let extractions = [file(A, HASH_1, &["f", "g"]), file(B, HASH_B, &["h"])];
    let keys = |store: &GraphStore| {
        (
            column(store, "MATCH (s:Symbol) RETURN s.vkey"),
            column(store, "MATCH (m:Module) RETURN m.vkey"),
            column(store, "MATCH (f:File) RETURN f.vkey"),
            column(
                store,
                "MATCH (m:Module)-[:CONTAINS]->(s:Symbol) RETURN m.id + ' ' + s.id",
            ),
            column(
                store,
                "MATCH (f:File)-[:DEFINES]->(s:Symbol) RETURN f.id + ' ' + s.id",
            ),
        )
    };

    let (_one, per_file) = new_store();
    for extraction in &extractions {
        write(&per_file, extraction);
    }
    let (_two, bulk) = new_store();
    {
        let lock = bulk.write_lock().unwrap();
        let conn = bulk.connection().unwrap();
        bulk.upsert_all_bulk(&conn, &extractions, &lock, bulk.sole_scope())
            .unwrap();
    }
    let (_three, loaded) = new_store();
    loaded
        .upsert_all_parquet(&extractions, loaded.sole_scope())
        .unwrap();

    let expected = keys(&per_file);
    assert_eq!(expected.0.len(), 3);
    assert_eq!(expected.3.len(), 3, "module to symbol edges");
    assert_eq!(expected.4.len(), 3, "file to symbol edges");
    assert_eq!(
        keys(&bulk),
        expected,
        "the statement-by-statement bulk write"
    );
    assert_eq!(keys(&loaded), expected, "the bulk load from files");
}

#[test]
fn a_path_that_holds_an_at_sign_keeps_its_rows_findable() {
    let path = "packages/@scope/pkg/index.rs";
    let (_dir, store) = new_store();
    write(&store, &file(path, HASH_1, &["f"]));
    drop(store);
    // A handle that has to read the map back from the rows.
    let store = GraphStore::open(&_dir.path().join(names::STEM)).unwrap();
    let conn = store.connection().unwrap();
    let found = GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id(&format!("{path}::f"))
        .unwrap();
    assert!(found.is_some(), "the symbol of a path with an @ in it");
}

#[test]
fn a_file_with_no_content_hash_is_keyed_by_its_view() {
    let (_dir, store) = new_store();
    write(&store, &file(A, "", &["f"]));
    assert_eq!(key_of(&store, "src/a.rs::f"), ["v0:src/a.rs::f"]);
    let conn = store.connection().unwrap();
    assert!(GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id("src/a.rs::f")
        .unwrap()
        .is_some());
    // Given a hash, the file's rows are keyed by it again.
    write(&store, &file(A, HASH_1, &["f"]));
    assert_eq!(
        key_of(&store, "src/a.rs::f"),
        ["src/a.rs::f@1111111111111111"]
    );
}

#[test]
fn a_row_a_view_computes_is_keyed_by_the_view() {
    let (dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    drop(store);
    let backend = KuzuBackend::open(&dir.path().join(names::STEM)).unwrap();
    backend
        .replace_concerns(&[Concern {
            symbol_id: "src/a.rs::f".to_string(),
            kind: "logging".to_string(),
            detail: "writes a log line".to_string(),
        }])
        .unwrap();
    let concerns = backend
        .raw_query("MATCH (s:Symbol)-[:HAS_CONCERN]->(c:Concern) RETURN s.id, c.id, c.vkey")
        .unwrap();
    assert_eq!(
        concerns,
        [[
            "src/a.rs::f".to_string(),
            "src/a.rs::f::logging".to_string(),
            "v0:src/a.rs::f::logging".to_string()
        ]]
    );
}

// ── finding a row by its id ─────────────────────────────────────────────────

#[test]
fn a_statement_names_a_row_by_a_marker_and_the_store_finds_it() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let marker = view_map::marker(0, "src/a.rs::f");
    assert_eq!(
        column(
            &store,
            &format!("MATCH (s:Symbol) WHERE s.vkey = {marker} RETURN s.id")
        ),
        BTreeSet::from(["src/a.rs::f".to_string()])
    );
    // A marker inside a string is text.
    assert_eq!(
        column(&store, &format!("RETURN \"see {marker}\"")),
        BTreeSet::from([format!("see {marker}")])
    );
}

#[test]
fn a_lookup_through_the_scope_uses_the_index() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let scope = store.sole_scope();
    let by_scope = format!(
        "EXPLAIN MATCH (s:Symbol) WHERE {} RETURN s.name",
        scope.id_is_for("Symbol", "s", "src/a.rs::f")
    );
    let plan = |cypher: &str| {
        rows(&store, cypher)
            .into_iter()
            .map(|row| row.join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let keyed = plan(&by_scope);
    assert!(
        keyed.contains("PRIMARY_KEY_SCAN_NODE_TABLE"),
        "a lookup by key:\n{keyed}"
    );
    let by_id = plan("EXPLAIN MATCH (s:Symbol) WHERE s.id = 'src/a.rs::f' RETURN s.name");
    assert!(
        !by_id.contains("PRIMARY_KEY_SCAN_NODE_TABLE"),
        "a match on id is a scan now, which is why nothing in the crate writes one:\n{by_id}"
    );
}

#[test]
fn an_id_the_view_does_not_hold_finds_nothing() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let conn = store.connection().unwrap();
    let query = GraphQuery::new(&conn, store.sole_scope());
    assert!(query.find_symbol_by_id("src/a.rs::f").unwrap().is_some());
    assert!(query.find_symbol_by_id("src/a.rs::nope").unwrap().is_none());
    assert!(query.find_symbol_by_id("src/gone.rs::f").unwrap().is_none());
    assert!(query.find_symbol_by_id("it's \\ odd").unwrap().is_none());
}

// ── replacing a version ─────────────────────────────────────────────────────

#[test]
fn replacing_a_file_gives_its_rows_new_keys_and_keeps_the_edges_into_it() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let mut b = file(B, HASH_B, &["h"]);
    b.relations = vec![calls("src/b.rs::h", "src/a.rs::f")];
    write(&store, &b);
    let callers = |store: &GraphStore| {
        let conn = store.connection().unwrap();
        GraphQuery::new(&conn, store.sole_scope())
            .callers_of("src/a.rs::f")
            .unwrap()
    };
    assert_eq!(callers(&store), ["src/b.rs::h"]);

    write(&store, &file(A, HASH_2, &["f"]));
    assert_eq!(
        key_of(&store, "src/a.rs::f"),
        ["src/a.rs::f@2222222222222222"],
        "one row for the id, keyed by the new version"
    );
    assert_eq!(
        callers(&store),
        ["src/b.rs::h"],
        "the call from the other file"
    );
    assert_eq!(
        column(&store, "MATCH (m:Module {id: 'src/a.rs'}) RETURN m.vkey"),
        BTreeSet::from(["src/a.rs@2222222222222222".to_string()])
    );
}

#[test]
fn removing_a_file_leaves_none_of_its_rows_and_it_can_come_back() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    store.remove_file(A, store.sole_scope()).unwrap();
    assert!(column(&store, "MATCH (s:Symbol) RETURN s.id").is_empty());
    assert!(column(&store, "MATCH (m:Module) RETURN m.id").is_empty());
    assert!(column(&store, "MATCH (f:File) RETURN f.id").is_empty());
    let conn = store.connection().unwrap();
    assert!(GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id("src/a.rs::f")
        .unwrap()
        .is_none());
    drop(conn);
    write(&store, &file(A, HASH_1, &["f"]));
    assert_eq!(
        key_of(&store, "src/a.rs::f"),
        ["src/a.rs::f@1111111111111111"]
    );
}

/// The graph as a removal leaves it when it is cut off after the `Module` row went and
/// before the `File` row did: the view's map, which is read from `Module` rows, no longer
/// knows the path, and the `File` row still stands under the old version's key.
fn a_removal_cut_off_before_the_file_row() -> (tempfile::TempDir, GraphStore) {
    let (dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    rows(
        &store,
        "MATCH (s:Symbol) WHERE s.file = 'src/a.rs' DETACH DELETE s",
    );
    rows(
        &store,
        "MATCH (m:Module) WHERE m.file = 'src/a.rs' DETACH DELETE m",
    );
    drop(store);
    // A new handle reads the map from the rows as they now are.
    let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
    assert_eq!(
        rows(&store, "MATCH (f:File) RETURN f.id"),
        [["src/a.rs"]],
        "the row the removal did not reach"
    );
    (dir, store)
}

#[test]
fn a_file_row_a_cut_off_removal_left_is_removed_by_the_next_one() {
    let (_dir, store) = a_removal_cut_off_before_the_file_row();
    store.remove_file(A, store.sole_scope()).unwrap();
    assert!(column(&store, "MATCH (f:File) RETURN f.id").is_empty());
}

#[test]
fn a_file_row_a_cut_off_removal_left_does_not_double_when_the_file_returns() {
    let (_dir, store) = a_removal_cut_off_before_the_file_row();
    write(&store, &file(A, HASH_2, &["f"]));
    assert_eq!(
        rows(&store, "MATCH (f:File) RETURN f.vkey"),
        [["src/a.rs@2222222222222222"]],
        "written file by file"
    );

    let (dir, store) = a_removal_cut_off_before_the_file_row();
    drop(store);
    let backend = KuzuBackend::open(&dir.path().join(names::STEM)).unwrap();
    backend
        .upsert_files_bulk(&[file(A, HASH_2, &["f"])], false)
        .unwrap();
    assert_eq!(
        backend.raw_query("MATCH (f:File) RETURN f.vkey").unwrap(),
        [["src/a.rs@2222222222222222"]],
        "written in bulk"
    );
}

#[test]
fn replacing_files_in_bulk_leaves_one_row_of_each_per_path() {
    let dir = tempfile::tempdir().unwrap();
    let backend = KuzuBackend::open(&dir.path().join(names::STEM)).unwrap();
    backend
        .upsert_files_bulk(
            &[file(A, HASH_1, &["f", "g"]), file(B, HASH_B, &["h"])],
            true,
        )
        .unwrap();
    backend
        .upsert_files_bulk(&[file(A, HASH_2, &["f"])], false)
        .unwrap();
    let all = |cypher: &str| {
        let mut rows = backend.raw_query(cypher).unwrap();
        rows.sort();
        rows.concat()
    };
    assert_eq!(
        all("MATCH (f:File) RETURN f.vkey"),
        ["src/a.rs@2222222222222222", "src/b.rs@3333333333333333"]
    );
    assert_eq!(
        all("MATCH (m:Module) RETURN m.vkey"),
        ["src/a.rs@2222222222222222", "src/b.rs@3333333333333333"]
    );
    assert_eq!(
        all("MATCH (s:Symbol) RETURN s.vkey"),
        [
            "src/a.rs::f@2222222222222222",
            "src/b.rs::h@3333333333333333"
        ]
    );
}

fn with_a_statement(mut extraction: FileExtraction, id: &str) -> FileExtraction {
    extraction.statements = vec![Statement {
        id: id.to_string(),
        kind: StatementKind::If,
        condition: "x > 0".to_string(),
        start_line: 2,
        end_line: 2,
        depth: 1,
        parent_symbol: extraction.symbols[0].id.clone(),
    }];
    extraction
}

#[test]
fn rewriting_a_file_leaves_none_of_the_old_version_s_statements() {
    let (_dir, store) = new_store();
    write(
        &store,
        &with_a_statement(file(A, HASH_1, &["f"]), "src/a.rs::f::if@2"),
    );
    assert_eq!(
        rows(&store, "MATCH (st:Statement) RETURN st.vkey"),
        [["src/a.rs::f::if@2@1111111111111111"]]
    );
    write(
        &store,
        &with_a_statement(file(A, HASH_2, &["f"]), "src/a.rs::f::if@2"),
    );
    assert_eq!(
        rows(&store, "MATCH (st:Statement) RETURN st.vkey"),
        [["src/a.rs::f::if@2@2222222222222222"]],
        "the old version's statement went with its symbol"
    );
    store.remove_file(A, store.sole_scope()).unwrap();
    assert!(rows(&store, "MATCH (st:Statement) RETURN st.id").is_empty());
}

// ── a write's keys are its own until it commits ─────────────────────────────

#[test]
fn a_reader_finds_the_committed_version_while_a_write_is_open() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let scope = store.sole_scope();
    let find = |conn: &infigraph_core::graph::gated::GatedConnection<'_>| {
        conn.query(&format!(
            "MATCH (s:Symbol) WHERE {} RETURN s.vkey",
            scope.id_is_for("Symbol", "s", "src/a.rs::f")
        ))
        .unwrap()
        .filter_map(|row| row.first().map(|v| v.to_string()))
        .collect::<Vec<_>>()
    };

    let lock = store.write_lock().unwrap();
    let writer = store.connection().unwrap();
    let reader = store.connection().unwrap();
    writer.query("BEGIN TRANSACTION").unwrap();
    store
        .upsert_file_conn(&writer, &file(A, HASH_2, &["f"]), &lock, scope)
        .unwrap();
    assert_eq!(
        find(&writer),
        ["src/a.rs::f@2222222222222222"],
        "the writer names the rows it has just written"
    );
    assert_eq!(
        find(&reader),
        ["src/a.rs::f@1111111111111111"],
        "a reader still finds the rows it can see"
    );
    writer.query("COMMIT").unwrap();
    assert_eq!(find(&reader), ["src/a.rs::f@2222222222222222"]);
}

#[test]
fn a_write_that_first_reads_the_map_inside_its_transaction_reads_committed_rows() {
    let (dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    drop(store);
    // A new handle: no map is loaded until the transaction below asks for one.
    let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
    let scope = store.sole_scope();
    let find = |conn: &infigraph_core::graph::gated::GatedConnection<'_>| {
        conn.query(&format!(
            "MATCH (s:Symbol) WHERE {} RETURN s.vkey",
            scope.id_is_for("Symbol", "s", "src/a.rs::f")
        ))
        .unwrap()
        .filter_map(|row| row.first().map(|v| v.to_string()))
        .collect::<Vec<_>>()
    };
    let lock = store.write_lock().unwrap();
    let writer = store.connection().unwrap();
    let reader = store.connection().unwrap();
    writer.query("BEGIN TRANSACTION").unwrap();
    store
        .upsert_file_conn(&writer, &file(A, HASH_2, &["f"]), &lock, scope)
        .unwrap();
    assert_eq!(find(&writer), ["src/a.rs::f@2222222222222222"]);
    assert_eq!(
        find(&reader),
        ["src/a.rs::f@1111111111111111"],
        "the map the transaction loaded holds committed rows only"
    );
    writer.query("ROLLBACK").unwrap();
    assert_eq!(find(&reader), ["src/a.rs::f@1111111111111111"]);
    assert_eq!(find(&writer), ["src/a.rs::f@1111111111111111"]);
}

#[test]
fn a_write_that_is_rolled_back_changes_no_key() {
    let (_dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    let scope = store.sole_scope();
    {
        let lock = store.write_lock().unwrap();
        let writer = store.connection().unwrap();
        writer.query("BEGIN TRANSACTION").unwrap();
        store
            .upsert_file_conn(&writer, &file(A, HASH_2, &["f"]), &lock, scope)
            .unwrap();
        writer.query("ROLLBACK").unwrap();
    }
    assert_eq!(
        key_of(&store, "src/a.rs::f"),
        ["src/a.rs::f@1111111111111111"]
    );
    let conn = store.connection().unwrap();
    assert!(
        GraphQuery::new(&conn, scope)
            .find_symbol_by_id("src/a.rs::f")
            .unwrap()
            .is_some(),
        "the id still resolves to the version that is there"
    );
}

#[test]
fn a_read_only_handle_finds_rows_by_the_keys_it_reads() {
    let (dir, store) = new_store();
    write(&store, &file(A, HASH_1, &["f"]));
    drop(store);
    let store = GraphStore::open_read_only(&dir.path().join(names::STEM)).unwrap();
    assert!(store.has_keys());
    let conn = store.connection().unwrap();
    assert!(GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id("src/a.rs::f")
        .unwrap()
        .is_some());
}

// ── graphs keyed by id ──────────────────────────────────────────────────────

/// A graph as the build before keys left it: schema 2, every table keyed by `id`, one
/// file in it.
fn graph_keyed_by_id(dir: &Path) -> PathBuf {
    let path = dir.join(names::STEM);
    let db = kuzu::Database::new(&path, kuzu::SystemConfig::default()).unwrap();
    let conn = kuzu::Connection::new(&db).unwrap();
    for statement in [
        "CREATE NODE TABLE Symbol(id STRING, name STRING, kind STRING, file STRING, \
         start_line INT32, end_line INT32, signature_hash STRING, language STRING, \
         visibility STRING, parent STRING, docstring STRING, complexity INT32, \
         parameters STRING, return_type STRING, category STRING, scip_id STRING, \
         views INT64 DEFAULT 1, PRIMARY KEY(id))",
        "CREATE NODE TABLE Module(id STRING, name STRING, file STRING, language STRING, \
         content_hash STRING, summary STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
        "CREATE NODE TABLE File(id STRING, name STRING, path STRING, language STRING, \
         symbol_count INT32, views INT64 DEFAULT 1, PRIMARY KEY(id))",
        "CREATE REL TABLE CALLS(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
        "CREATE REL TABLE CONTAINS(FROM Module TO Symbol, views INT64 DEFAULT 1)",
        "CREATE REL TABLE DEFINES(FROM File TO Symbol, views INT64 DEFAULT 1)",
        "CREATE NODE TABLE GraphMeta(id STRING, ast_generation INT64, scip_generation INT64, \
         schema_version INT64, id_scheme INT64, PRIMARY KEY(id))",
        "CREATE (:GraphMeta {id: 'singleton', ast_generation: 3, scip_generation: 0, \
         schema_version: 2, id_scheme: 5})",
        "CREATE (:Module {id: 'src/a.rs', name: 'a.rs', file: 'src/a.rs', language: 'rust', \
         content_hash: 'old'})",
        "CREATE (:File {id: 'src/a.rs', name: 'a.rs', path: 'src/a.rs', language: 'rust', \
         symbol_count: 1})",
        "CREATE (:Symbol {id: 'src/a.rs::f', name: 'f', kind: 'Function', file: 'src/a.rs', \
         start_line: 1, end_line: 3, signature_hash: 's', language: 'rust', \
         visibility: 'public', parent: '', docstring: '', complexity: 1, parameters: '', \
         return_type: '', category: 'impl', scip_id: ''})",
        "MATCH (m:Module {id: 'src/a.rs'}), (s:Symbol) CREATE (m)-[:CONTAINS]->(s)",
        "MATCH (f:File {id: 'src/a.rs'}), (s:Symbol) CREATE (f)-[:DEFINES]->(s)",
    ] {
        conn.query(statement)
            .unwrap_or_else(|e| panic!("{statement}\n{e}"));
    }
    path
}

#[test]
fn a_graph_keyed_by_id_is_read_and_written_by_id_until_it_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_keyed_by_id(dir.path());

    let store = GraphStore::open(&path).unwrap();
    assert!(!store.has_keys(), "its tables are keyed by id");
    assert!(!store.sole_scope().keyed());
    let symbol = rows(&store, "CALL table_info('Symbol') RETURN *");
    assert!(
        symbol.iter().all(|row| row[1] != "vkey"),
        "a primary key cannot be changed where it stands: {symbol:?}"
    );
    // A table the graph lacked is made to match the rest.
    let statement = rows(&store, "CALL table_info('Statement') RETURN *");
    assert!(
        statement.iter().all(|row| row[1] != "vkey"),
        "{statement:?}"
    );

    // It reads.
    let conn = store.connection().unwrap();
    assert!(GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id("src/a.rs::f")
        .unwrap()
        .is_some());
    drop(conn);
    // It writes: the same file again, and another that calls into it.
    write(&store, &file(A, HASH_1, &["f", "g"]));
    let mut b = file(B, HASH_B, &["h"]);
    b.relations = vec![calls("src/b.rs::h", "src/a.rs::f")];
    write(&store, &b);
    let conn = store.connection().unwrap();
    let query = GraphQuery::new(&conn, store.sole_scope());
    assert_eq!(query.callers_of("src/a.rs::f").unwrap(), ["src/b.rs::h"]);
    assert!(query.find_symbol_by_id("src/a.rs::g").unwrap().is_some());

    // And it is due a rebuild, which is what gives it keys.
    assert_eq!(id_scheme::outdated_in(&store), Some(true));
}

#[test]
fn an_empty_graph_keyed_by_id_is_not_stamped_as_one_that_has_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_keyed_by_id(dir.path());
    {
        let db = kuzu::Database::new(&path, kuzu::SystemConfig::default()).unwrap();
        let conn = kuzu::Connection::new(&db).unwrap();
        for statement in [
            "MATCH (s:Symbol) DETACH DELETE s",
            "MATCH (m:Module) DETACH DELETE m",
            "MATCH (f:File) DETACH DELETE f",
        ] {
            conn.query(statement).unwrap();
        }
    }
    let store = GraphStore::open(&path).unwrap();
    assert!(!store.has_keys());
    let conn = store.connection().unwrap();
    let exec = infigraph_core::graph::query_exec::LocalExec::new(&conn);
    let stamped = id_scheme::stored(&exec).unwrap();
    assert!(
        stamped < id_scheme::KEYS_SINCE_SCHEME,
        "stamped {stamped}: a client would name keys on a graph that has none"
    );
    drop(conn);
    // Once it holds symbols it is rebuilt like any graph of an older scheme.
    write(&store, &file(A, HASH_1, &["f"]));
    assert_eq!(id_scheme::outdated_in(&store), Some(true));
}

#[test]
fn a_client_behind_the_daemon_learns_from_the_graph_whether_it_has_keys() {
    use infigraph_core::graph::query_exec::LocalExec;
    use infigraph_core::graph::scope::sole_scope_behind;

    let old = tempfile::tempdir().unwrap();
    let store = GraphStore::open(&graph_keyed_by_id(old.path())).unwrap();
    let conn = store.connection().unwrap();
    assert_eq!(
        sole_scope_behind(&LocalExec::new(&conn)),
        Some(Scope::SOLE_BY_ID),
        "a graph an older build wrote is read by id"
    );

    let (_dir, store) = new_store();
    let conn = store.connection().unwrap();
    assert_eq!(sole_scope_behind(&LocalExec::new(&conn)), Some(Scope::SOLE));
}

#[test]
fn a_marker_that_reaches_the_engine_fails_by_its_name() {
    // Nothing but `GatedConnection` may hand a statement to the engine. Should a marker
    // get past it, the statement must fail and say why, never match nothing in silence.
    let dir = tempfile::tempdir().unwrap();
    let db = kuzu::Database::new(dir.path().join("g"), kuzu::SystemConfig::default()).unwrap();
    let conn = kuzu::Connection::new(&db).unwrap();
    conn.query("CREATE NODE TABLE T(vkey STRING, PRIMARY KEY(vkey))")
        .unwrap();
    let err = conn
        .query(&format!(
            "MATCH (t:T) WHERE t.vkey = {} RETURN t.vkey",
            view_map::marker(0, "a")
        ))
        .expect_err("the engine knows no such function");
    assert!(err.to_string().contains("KEY_OF"), "{err}");
}

#[test]
fn a_combined_graph_is_keyed_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    let store = GraphStore::open_keyed_by_id(&path).unwrap();
    assert!(!store.has_keys());
    assert!(!store.sole_scope().keyed());
    drop(store);
    // Opened again in the ordinary way, it is what it was made as.
    let store = GraphStore::open(&path).unwrap();
    assert!(!store.has_keys());
    write(&store, &file("[repo]::src/a.rs", HASH_1, &["f"]));
    let conn = store.connection().unwrap();
    assert!(GraphQuery::new(&conn, store.sole_scope())
        .find_symbol_by_id("[repo]::src/a.rs::f")
        .unwrap()
        .is_some());
}

#[test]
fn a_view_other_than_the_first_keys_what_it_computes_by_its_own_number() {
    let scope = Scope::of_view(3).unwrap();
    assert!(scope.keyed());
    assert_eq!(scope.key_lit_for("Cluster", "cluster_0"), "'v3:cluster_0'");
    assert_eq!(
        scope.key_lit_for("Symbol", "src/a.rs::f"),
        view_map::marker(3, "src/a.rs::f")
    );
    assert_eq!(scope.key_lit_for("Folder", "src"), "'src'");
}

// ── through the daemon ──────────────────────────────────────────────────────

/// A client behind the daemon holds no map. It asks the graph whether it has keys, names
/// a row by marker, and the daemon resolves the marker: both where it checks that the
/// statement is a read (it prepares it) and where it runs it.
#[test]
fn a_client_behind_the_daemon_finds_a_row_by_its_id() {
    use infigraph_core::graph::remote_exec::RemoteExec;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let graph = root.join(".infigraph").join(names::STEM);
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    let store = std::sync::Arc::new(GraphStore::open(&graph).unwrap());
    write(&store, &file(A, HASH_1, &["f"]));
    let mut b = file(B, HASH_B, &["h"]);
    b.relations = vec![calls("src/b.rs::h", "src/a.rs::f")];
    write(&store, &b);
    let service =
        infigraph_core::daemon::read_service::ReadService::start(root, store.clone(), 2).unwrap();

    let exec = RemoteExec::new(root);
    let scope = infigraph_core::graph::scope::sole_scope_behind(&exec)
        .expect("the graph answers what it is");
    assert!(scope.keyed(), "a client learns that the graph has keys");
    let query = GraphQuery::new_with(exec, scope);
    let found = query
        .find_symbol_by_id("src/a.rs::f")
        .expect("the daemon runs a statement that names a row by marker");
    assert!(found.is_some());
    assert_eq!(query.callers_of("src/a.rs::f").unwrap(), ["src/b.rs::h"]);
    assert!(query.find_symbol_by_id("src/a.rs::nope").unwrap().is_none());

    // A write is still refused, marker or not.
    let refused = query.raw_query(&format!(
        "MATCH (s:Symbol) WHERE s.vkey = {} DETACH DELETE s",
        view_map::marker(0, "src/a.rs::f")
    ));
    assert!(
        format!("{:#}", refused.expect_err("the read service runs no write"))
            .contains("not a read")
    );
    service.shutdown();
}
