//! `views`, the column that says which worktree views hold a row or an edge.
//!
//! Every table of the code graph carries it except `GraphMeta`. A graph written before the
//! column existed gains it on the next writer's open, on every table it holds, including
//! edge tables a language plugin created, and every row it already had reads 1.

use std::path::{Path, PathBuf};

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{add_views_to_present_rel_tables, names, GraphStore};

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

fn assert_every_table_has_views(store: &GraphStore) {
    let all = tables(store);
    assert!(all.len() > 20, "the catalog read returned {all:?}");
    for (table, kind) in &all {
        if table == "GraphMeta" {
            assert!(
                !has_views(store, table),
                "GraphMeta is the store's own row, not a view's"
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
            "MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.ast_generation, g.schema_version"
        ),
        [["3", "2"]],
        "the store's own row keeps its counters and is stamped with the new version"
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
        add_views_to_present_rel_tables(&conn).unwrap(),
        0,
        "every rel table already has the column, so there is nothing left to alter"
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
