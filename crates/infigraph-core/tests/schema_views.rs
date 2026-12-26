//! `views`, the column that says which worktree views hold a row or an edge.
//!
//! Every table of the code graph carries it except `GraphMeta`. A graph written before the
//! column existed gains it on the next writer's open, on every table it holds, including
//! edge tables a language plugin created, and every row it already had reads 1.

use std::path::{Path, PathBuf};

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{
    add_views_where_missing, names, CallsServiceEdge, Concern, CrossServiceEdgeCandidate,
    GraphStore, ResolvesToEdge, Scope, TaintFlowEdge, SCOPED_NODE_TABLES,
};
use infigraph_core::CodeIndex;

fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    LocalExec::new(&conn)
        .query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

/// `(name, kind)` of every table the graph holds, `kind` being `NODE` or `REL`.
fn tables(store: &GraphStore) -> Vec<(String, String)> {
    // `show_tables` rows are (id, name, type, database name, comment).
    rows(store, "CALL show_tables() RETURN *")
        .into_iter()
        .map(|r| (r[1].clone(), r[2].clone()))
        .collect()
}

fn has_views(store: &GraphStore, table: &str) -> bool {
    // `table_info` rows are (property id, name, type, default expression, ...).
    rows(store, &format!("CALL table_info('{table}') RETURN *"))
        .iter()
        .any(|r| r[1] == "views")
}

/// The tables that describe the store itself and so carry no `views`.
const STORE_OWN: [&str; 2] = ["GraphMeta", "View"];

fn assert_every_table_has_views(store: &GraphStore) {
    let all = tables(store);
    assert!(all.len() > 20, "the catalog read returned {all:?}");
    for (table, kind) in &all {
        if STORE_OWN.contains(&table.as_str()) {
            assert!(
                !has_views(store, table),
                "{table} is the store's own, not a view's"
            );
            continue;
        }
        assert!(has_views(store, table), "{kind} table {table} has no views");
    }
}

/// A graph as a build from before `views` left it: the tables this test puts rows in, with
/// the columns they had then, one edge table a language plugin created, and the stamp of
/// schema 1. The open under test creates the rest.
fn graph_from_before_views(dir: &Path) -> PathBuf {
    let path = dir.join(names::STEM);
    let db = kuzu::Database::new(&path, kuzu::SystemConfig::default()).unwrap();
    let conn = kuzu::Connection::new(&db).unwrap();
    for ddl in [
        "CREATE NODE TABLE Symbol(id STRING, name STRING, kind STRING, file STRING, \
         start_line INT32, end_line INT32, signature_hash STRING, language STRING, \
         visibility STRING, parent STRING, docstring STRING, complexity INT32, \
         parameters STRING, return_type STRING, category STRING, scip_id STRING, \
         PRIMARY KEY(id))",
        "CREATE NODE TABLE Module(id STRING, name STRING, file STRING, language STRING, \
         content_hash STRING, summary STRING, PRIMARY KEY(id))",
        "CREATE REL TABLE CALLS(FROM Symbol TO Symbol)",
        "CREATE REL TABLE CONTAINS(FROM Module TO Symbol)",
        "CREATE REL TABLE CALLS_SERVICE(FROM Symbol TO Symbol, method STRING, path STRING, \
         target_service STRING)",
        "CREATE REL TABLE DECORATES(FROM Symbol TO Symbol)",
        "CREATE NODE TABLE GraphMeta(id STRING, ast_generation INT64, scip_generation INT64, \
         schema_version INT64, PRIMARY KEY(id))",
        "CREATE (:GraphMeta {id: 'singleton', ast_generation: 3, scip_generation: 0, \
         schema_version: 1})",
        "CREATE (:Module {id: 'a.rs', name: 'a', file: 'a.rs'})",
        "CREATE (:Symbol {id: 'a.rs::f', name: 'f', file: 'a.rs'})",
        "CREATE (:Symbol {id: 'a.rs::g', name: 'g', file: 'a.rs'})",
        "MATCH (m:Module {id: 'a.rs'}), (s:Symbol) CREATE (m)-[:CONTAINS]->(s)",
        "MATCH (f:Symbol {id: 'a.rs::f'}), (g:Symbol {id: 'a.rs::g'}) \
         CREATE (f)-[:CALLS]->(g), (f)-[:DECORATES]->(g), \
                (f)-[:CALLS_SERVICE {method: 'GET', path: '/', target_service: 's'}]->(g)",
    ] {
        conn.query(ddl).unwrap_or_else(|e| panic!("{ddl}\n{e}"));
    }
    path
}

#[test]
fn a_new_graph_has_views_on_every_node_and_rel_table() {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
    assert_every_table_has_views(&store);
}

#[test]
fn an_old_graph_gains_views_and_every_existing_row_reads_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_from_before_views(dir.path());
    let store = GraphStore::open(&path).unwrap();

    assert_every_table_has_views(&store);
    assert_eq!(
        rows(
            &store,
            "MATCH (s:Symbol) RETURN s.id, s.views ORDER BY s.id"
        ),
        [["a.rs::f", "1"], ["a.rs::g", "1"]]
    );
    assert_eq!(rows(&store, "MATCH (m:Module) RETURN m.views"), [["1"]]);
    assert_eq!(
        rows(
            &store,
            "MATCH (:Module)-[r:CONTAINS]->(:Symbol) RETURN DISTINCT r.views"
        ),
        [["1"]]
    );
    assert_eq!(
        rows(
            &store,
            "MATCH (:Symbol)-[r:CALLS]->(:Symbol) RETURN r.views"
        ),
        [["1"]]
    );
    assert_eq!(
        rows(
            &store,
            "MATCH (:Symbol)-[r:CALLS_SERVICE]->(:Symbol) RETURN r.method, r.views"
        ),
        [["GET", "1"]],
        "a rel table with columns of its own keeps them"
    );
    assert_eq!(
        rows(
            &store,
            "MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version"
        ),
        [[infigraph_core::graph::SCHEMA_VERSION.to_string()]],
        "the store's own row is stamped with the version this build writes"
    );
    assert_eq!(
        store.current_ast_generation().unwrap(),
        3,
        "the graph goes on counting from the 3 generations it had"
    );
}

/// `ensure_custom_edge_table` creates a rel table the first time a language plugin writes an
/// edge kind of its own. No migration names such a table, and `r.views` on a table without
/// the column is a binder error, not an empty result.
#[test]
fn a_plugin_edge_table_made_before_the_migration_gains_views() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_from_before_views(dir.path());
    let store = GraphStore::open(&path).unwrap();

    assert!(has_views(&store, "DECORATES"));
    assert_eq!(
        rows(
            &store,
            "MATCH (a:Symbol)-[r:DECORATES]->(b:Symbol) WHERE (r.views & 1) <> 0 \
             RETURN a.id, b.id"
        ),
        [["a.rs::f", "a.rs::g"]]
    );
}

#[test]
fn opening_twice_alters_nothing_the_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_from_before_views(dir.path());
    drop(GraphStore::open(&path).unwrap());

    let store = GraphStore::open(&path).unwrap();
    assert_every_table_has_views(&store);
    let conn = store.connection().unwrap();
    assert_eq!(
        add_views_where_missing(&conn).unwrap(),
        0,
        "every table already has the column, so there is nothing left to alter"
    );
    drop(conn);
    assert_eq!(
        rows(
            &store,
            "MATCH (:Symbol)-[r:DECORATES]->(:Symbol) RETURN r.views"
        ),
        [["1"]]
    );
}

/// A project that reaches every writer of an ordinary index: classes that inherit, calls
/// and imports across files, a test, branches, a manifest that is itself an indexed file, and a TypeScript file with a
/// SCIP index of its own.
fn write_project(root: &Path) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "app/base.py",
        "class Base:\n    def run(self, n):\n        if n > 1:\n            return n\n        return 0\n",
    );
    write(
        "app/service.py",
        "from app.base import Base\nfrom app import helpers\n\n\nclass Service(Base):\n    def run(self, n):\n        for i in range(n):\n            helpers.double(i)\n        return helpers.double(n)\n\n\ndef entry():\n    return Service().run(3)\n",
    );
    write(
        "app/helpers.py",
        "def double(n):\n    return n * 2\n\n\ndef unused():\n    return double(1)\n",
    );
    write(
        "tests/test_service.py",
        "from app.service import entry\n\n\ndef test_entry():\n    assert entry() == 6\n",
    );
    write(
        "package.json",
        "{\n  \"name\": \"p\",\n  \"dependencies\": {\"left-pad\": \"1.0.0\"},\n  \"devDependencies\": {\"vitest\": \"2.0.0\"}\n}\n",
    );
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scip_ts_namespace");
    std::fs::copy(fixture.join("a.ts"), root.join("a.ts")).unwrap();
}

/// Every `views` value in the graph with how many rows carry it, as `table=views:count`.
/// A graph written by one view prints one value per table.
fn views_by_table(store: &GraphStore) -> Vec<String> {
    let mut out = Vec::new();
    for (table, kind) in tables(store) {
        if STORE_OWN.contains(&table.as_str()) {
            continue;
        }
        let cypher = if kind == "REL" {
            format!("MATCH ()-[r:{table}]->() RETURN r.views, count(*) ORDER BY r.views")
        } else {
            format!("MATCH (n:{table}) RETURN n.views, count(*) ORDER BY n.views")
        };
        for row in rows(store, &cypher) {
            out.push(format!("{table}={}:{}", row[0], row[1]));
        }
    }
    out
}

fn assert_only_view(index: &CodeIndex, scope: Scope, when: &str) -> Vec<String> {
    let store = index.graph_store().expect("the embedded store");
    let seen = views_by_table(&store);
    let wrong: Vec<&String> = seen
        .iter()
        .filter(|entry| !entry.contains(&format!("={}:", scope.bit())))
        .collect();
    assert!(
        wrong.is_empty(),
        "{when}: rows or edges written without the view's bit ({}): {wrong:?}\nall: {seen:?}",
        scope.bit()
    );
    seen
}

/// The write side of the worktree scope. `views` defaults to 1, the bit of the sole view,
/// so a writer that forgets the column is invisible while a store has one view. Indexing
/// as view 3 makes it visible: every row and edge must carry 8, and one that reads 1 was
/// written by a statement that did not stamp it.
#[test]
fn every_row_and_edge_written_by_an_index_carries_the_scope_bit() {
    let view = Scope::of_view(3).unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(project.path(), registry).unwrap();
    index.init_kuzu_in_view(view).unwrap();

    index.index().unwrap();
    let seen = assert_only_view(&index, view, "after a full index");
    for table in SCOPED_NODE_TABLES {
        if ["Symbol", "Module", "File", "Folder", "Statement"].contains(table) {
            assert!(
                seen.iter().any(|e| e.starts_with(&format!("{table}="))),
                "the project should put rows in {table}: {seen:?}"
            );
        }
    }
    for table in [
        "CALLS",
        "CONTAINS",
        "DEFINES",
        "CONTAINS_FILE",
        "HAS_STATEMENT",
    ] {
        assert!(
            seen.iter().any(|e| e.starts_with(&format!("{table}="))),
            "the project should put edges in {table}: {seen:?}"
        );
    }

    // One file changes: the per-file path, with the edges into its symbols restored.
    std::fs::write(
        project.path().join("app/helpers.py"),
        "def double(n):\n    return n + n\n\n\ndef triple(n):\n    return double(n) + n\n",
    )
    .unwrap();
    index.index().unwrap();
    assert_only_view(&index, view, "after an incremental update of one file");

    // More than 100 files at once: the bulk load.
    for i in 0..120 {
        std::fs::write(
            project.path().join(format!("app/gen_{i}.py")),
            format!("from app import helpers\n\n\ndef f_{i}():\n    return helpers.double({i})\n"),
        )
        .unwrap();
    }
    index.index().unwrap();
    let seen = assert_only_view(&index, view, "after a bulk load of 120 files");
    assert!(seen.iter().any(|e| e.starts_with("IMPORTS=")), "{seen:?}");

    // A file goes away.
    std::fs::remove_file(project.path().join("app/gen_7.py")).unwrap();
    index.index().unwrap();
    assert_only_view(&index, view, "after a file was removed");

    // The passes that write over the whole graph, and the SCIP import.
    let backend = index.backend().unwrap();
    let a = "app/helpers.py::double".to_string();
    let b = "app/service.py::entry".to_string();
    assert!(backend.find_symbol_by_id(&a).unwrap().is_some(), "{a}");
    assert!(backend.find_symbol_by_id(&b).unwrap().is_some(), "{b}");
    backend
        .store_clusters(&[a.clone(), b.clone()], &[0, 1], 0.5)
        .unwrap();
    backend
        .replace_concerns(&[Concern {
            symbol_id: a.clone(),
            kind: "logging".into(),
            detail: "d".into(),
        }])
        .unwrap();
    backend
        .store_config_bindings(&[infigraph_core::config::ConfigBindingWire {
            symbol_id: a.clone(),
            kind: "env".into(),
            key: "K".into(),
            value: "v".into(),
            profile: "".into(),
            source_file: "app/helpers.py".into(),
        }])
        .unwrap();
    backend
        .replace_taint_flows(&[TaintFlowEdge {
            symbol_id: a.clone(),
            source_kind: "http".into(),
            sink_kind: "sql".into(),
            path: "p".into(),
        }])
        .unwrap();
    backend
        .replace_resolves_to(&[ResolvesToEdge {
            caller_symbol: b.clone(),
            target: a.clone(),
            mechanism: "reflection".into(),
            config_source: "".into(),
        }])
        .unwrap();
    backend
        .write_calls_service_edges(&[CallsServiceEdge {
            symbol_id: b.clone(),
            target_id: a.clone(),
            method: "GET".into(),
            path: "/x".into(),
        }])
        .unwrap();
    let created = backend
        .write_cross_service_edges(&[CrossServiceEdgeCandidate {
            target_id: "external::svc::GET /y".into(),
            target_name: "GET /y".into(),
            docstring: "".into(),
            caller_symbol_id: b.clone(),
            method: "GET".into(),
            path: "/y".into(),
            target_service: "svc".into(),
            protocol: "http".into(),
        }])
        .unwrap();
    assert_eq!(created, 1);
    let manifests = infigraph_core::manifest::index_manifests(project.path(), backend).unwrap();
    assert!(!manifests.is_empty(), "package.json should be read");
    backend.upsert_similar_edge(&a, &b, 0.9).unwrap();
    backend.derive_tested_by_edges(None).unwrap();
    backend
        .import_scip_index(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/scip_ts_namespace/scip.bin"),
            Some(project.path()),
        )
        .unwrap();
    let seen = assert_only_view(
        &index,
        view,
        "after the whole-graph passes and a SCIP import",
    );
    for table in [
        "Cluster",
        "MEMBER_OF",
        "Concern",
        "HAS_CONCERN",
        "ConfigBinding",
        "HAS_CONFIG",
        "TAINT_FLOW",
        "RESOLVES_TO",
        "CALLS_SERVICE",
        "SIMILAR_TO",
        "Dependency",
        "DEPENDS_ON",
    ] {
        assert!(
            seen.iter().any(|e| e.starts_with(&format!("{table}="))),
            "{table} should hold what was just written: {seen:?}"
        );
    }

    // The same graph read as the sole view, which holds none of it.
    drop(index);
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut sole = CodeIndex::open(project.path(), registry).unwrap();
    sole.init_kuzu_in_view(Scope::SOLE).unwrap();
    let stats = sole.backend().unwrap().stats().unwrap();
    assert_eq!(
        (stats.symbols, stats.modules, stats.files, stats.calls),
        (0, 0, 0, 0),
        "the sole view holds nothing in a graph written as view 3"
    );
}

/// A graph as the build before `views` left it: every table of today's schema, none with
/// the column, stamped schema 1. (`graph_from_before_views` is a few tables only, enough
/// for the migration and too few for the read paths.)
fn schema_one_graph(dir: &Path) -> PathBuf {
    let path = dir.join(names::STEM);
    let store = GraphStore::open(&path).unwrap();
    let all = tables(&store);
    drop(store);

    let db = kuzu::Database::new(&path, kuzu::SystemConfig::default()).unwrap();
    let conn = kuzu::Connection::new(&db).unwrap();
    for (table, _) in all
        .iter()
        .filter(|(table, _)| !STORE_OWN.contains(&table.as_str()))
    {
        let drop_column = format!("ALTER TABLE {table} DROP views");
        conn.query(&drop_column)
            .unwrap_or_else(|e| panic!("{drop_column}\n{e}"));
    }
    for statement in [
        // That build had no `View` table either.
        "MATCH (v:View) DELETE v",
        "DROP TABLE View",
        "MATCH (g:GraphMeta {id: 'singleton'}) SET g.schema_version = 1",
        "CREATE (:Module {vkey: 'v0:a.rs', id: 'a.rs', name: 'a', file: 'a.rs'})",
        "CREATE (:Symbol {vkey: 'v0:a.rs::f', id: 'a.rs::f', name: 'f', kind: 'Function', file: 'a.rs'})",
        "CREATE (:Symbol {vkey: 'v0:a.rs::g', id: 'a.rs::g', name: 'g', kind: 'Function', file: 'a.rs'})",
        "MATCH (m:Module {id: 'a.rs'}), (s:Symbol) CREATE (m)-[:CONTAINS]->(s)",
        "MATCH (f:Symbol {id: 'a.rs::f'}), (g:Symbol {id: 'a.rs::g'}) CREATE (f)-[:CALLS]->(g)",
    ] {
        conn.query(statement)
            .unwrap_or_else(|e| panic!("{statement}\n{e}"));
    }
    path
}

/// A read does not migrate. A graph from before `views`, opened read-only by this build,
/// has no column for a scoped statement to bind, and it has one view: its handle reads
/// all of it. Once a writer has opened it, readers scope as everywhere else.
#[test]
fn an_old_graph_opened_read_only_answers_before_any_writer_migrates_it() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};

    let dir = tempfile::tempdir().unwrap();
    let path = schema_one_graph(dir.path());

    let before = KuzuBackend::open_read_only(&path).unwrap();
    assert_eq!(before.scope(), Scope::UNSCOPED);
    assert!(
        !has_views(&before.store(), "Symbol"),
        "the read-only open must not have migrated the graph"
    );
    assert_eq!(before.callers_of("a.rs::g").unwrap(), ["a.rs::f"]);
    assert_eq!(before.get_symbols_for_search().unwrap().len(), 2);
    assert_eq!(
        before
            .caller_query(
                "MATCH (s:Symbol) WHERE (s.views & $view_bit) <> 0 RETURN s.id ORDER BY s.id"
            )
            .unwrap(),
        [["a.rs::f"], ["a.rs::g"]],
        "a caller's view test reads as true where the column does not exist"
    );
    drop(before);

    drop(GraphStore::open(&path).unwrap());

    let after = KuzuBackend::open_read_only(&path).unwrap();
    assert_eq!(after.scope(), Scope::SOLE);
    assert_eq!(after.callers_of("a.rs::g").unwrap(), ["a.rs::f"]);
}

/// The same holds for a handle that is not told which store it reads: one that reads
/// through an executor (the daemon's read service, or the direct-read hatch) asks the
/// graph for its schema first. A daemon of the build before `views` serves such a graph
/// to a client of this build for as long as it keeps running.
#[test]
fn a_handle_that_reads_through_an_executor_asks_the_graph_whether_it_has_views() {
    use infigraph_core::graph::scope::sole_scope_behind;
    use infigraph_core::graph::{DaemonKuzuBackend, GraphBackend};

    let dir = tempfile::tempdir().unwrap();
    let infigraph_dir = dir.path().join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let path = schema_one_graph(&infigraph_dir);

    {
        let store = GraphStore::open_read_only(&path).unwrap();
        let conn = store.connection().unwrap();
        assert_eq!(
            sole_scope_behind(&LocalExec::new(&conn)),
            Some(Scope::UNSCOPED)
        );
    }

    // The hatch that reads the file when the daemon is broken: the case in which an
    // unmigrated graph is most likely.
    std::env::set_var("INFIGRAPH_DIRECT_READS", "1");
    let hatch = DaemonKuzuBackend::open(dir.path()).unwrap();
    assert_eq!(hatch.callers_of("a.rs::g").unwrap(), ["a.rs::f"]);
    assert_eq!(hatch.scope(), Scope::UNSCOPED);
    drop(hatch);

    drop(GraphStore::open(&path).unwrap());
    let store = GraphStore::open_read_only(&path).unwrap();
    let conn = store.connection().unwrap();
    assert_eq!(sole_scope_behind(&LocalExec::new(&conn)), Some(Scope::SOLE));
    let hatch = DaemonKuzuBackend::open(dir.path()).unwrap();
    assert_eq!(hatch.scope(), Scope::SOLE);
    assert_eq!(hatch.callers_of("a.rs::g").unwrap(), ["a.rs::f"]);
}

/// A graph is stamped with this schema only when every table of the code graph has the
/// column. The node tables get it from one `ALTER` each, whose failure the migration
/// list ignores as it ignores "already there": the pass before the stamp looks at the
/// catalog and adds what is missing, or fails the open naming the table.
#[test]
fn a_node_table_left_without_views_gets_it_before_the_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    let store = GraphStore::open(&path).unwrap();
    {
        let conn = store.connection().unwrap();
        // What a failed `ALTER TABLE Symbol ADD views` leaves behind.
        conn.query("ALTER TABLE Symbol DROP views").unwrap();
    }
    assert!(!has_views(&store, "Symbol"));

    let conn = store.connection().unwrap();
    assert_eq!(add_views_where_missing(&conn).unwrap(), 1);
    drop(conn);
    assert_every_table_has_views(&store);
}
