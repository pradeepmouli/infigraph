//! The `View` table: the store's own record of the views it holds.
//!
//! A view has a number, the root it was registered for, and its own generation counters.
//! A graph from before the table keeps the counters it had, as view 0's. A write in one
//! view moves that view's counter and no other's, so a cache keyed by a view's generation
//! is neither served stale after another worktree's write nor thrown away by it.

use std::path::{Path, PathBuf};

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{names, GraphQuery, GraphStore, Scope, SCHEMA_VERSION};

fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    LocalExec::new(&conn)
        .query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

fn new_store() -> (tempfile::TempDir, GraphStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
    (dir, store)
}

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

/// A graph as the build before the `View` table left it: its counters on `GraphMeta`, the
/// stamp of schema 3, and no `View` table.
fn graph_from_schema_3(dir: &Path, ast: i64, scip: i64) -> PathBuf {
    let path = dir.join(names::STEM);
    {
        let store = GraphStore::open(&path).unwrap();
        let conn = store.connection().unwrap();
        for statement in [
            "MATCH (v:View) DELETE v".to_string(),
            "DROP TABLE View".to_string(),
            format!(
                "MERGE (g:GraphMeta {{id: 'singleton'}}) \
                 SET g.ast_generation = {ast}, g.scip_generation = {scip}, g.schema_version = 3"
            ),
        ] {
            conn.query(&statement)
                .unwrap_or_else(|e| panic!("{statement}\n{e}"));
        }
    }
    path
}

#[test]
fn a_fresh_graph_has_view_zero_at_generation_zero() {
    let (_dir, store) = new_store();
    assert_eq!(
        rows(
            &store,
            "MATCH (v:View) RETURN v.number, v.root, v.ast_generation, v.scip_generation"
        ),
        [["0", "", "0", "0"]]
    );
    assert_eq!(store.current_ast_generation().unwrap(), 0);
    assert_eq!(store.current_scip_generation().unwrap(), 0);
}

#[test]
fn the_schema_stamp_a_writer_leaves_is_this_builds() {
    let (_dir, store) = new_store();
    assert_eq!(
        rows(&store, "MATCH (g:GraphMeta) RETURN g.schema_version"),
        [[SCHEMA_VERSION.to_string()]]
    );
}

#[test]
fn a_graph_from_schema_3_keeps_its_generations_in_view_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_from_schema_3(dir.path(), 7, 5);

    let store = GraphStore::open(&path).unwrap();

    assert_eq!(
        rows(
            &store,
            "MATCH (v:View) RETURN v.number, v.ast_generation, v.scip_generation"
        ),
        [["0", "7", "5"]]
    );
    assert_eq!(
        rows(&store, "MATCH (g:GraphMeta) RETURN g.schema_version"),
        [[SCHEMA_VERSION.to_string()]]
    );
    assert_eq!(store.current_ast_generation().unwrap(), 7);
    assert_eq!(store.current_scip_generation().unwrap(), 5);
}

#[test]
fn a_reader_of_a_schema_3_graph_reads_generations_from_graphmeta() {
    let dir = tempfile::tempdir().unwrap();
    let path = graph_from_schema_3(dir.path(), 7, 5);

    // A reader cannot migrate: until a writer of this build opens the graph, the counters
    // are where the build before left them.
    let store = GraphStore::open_read_only(&path).unwrap();

    assert_eq!(store.current_ast_generation().unwrap(), 7);
    assert_eq!(store.current_scip_generation().unwrap(), 5);
    let conn = store.connection().unwrap();
    assert_eq!(
        GraphQuery::new(&conn, Scope::SOLE).generation("ast_generation"),
        7
    );
}

#[test]
fn a_bump_moves_the_counter_of_its_own_view() {
    let (_dir, store) = new_store();
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();

    assert_eq!(
        store
            .bump_ast_generation_conn(&conn, &lock, view(0))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .bump_ast_generation_conn(&conn, &lock, view(0))
            .unwrap(),
        2
    );
    assert_eq!(store.current_ast_generation_in(view(0)).unwrap(), 2);
    assert_eq!(store.current_ast_generation().unwrap(), 2);
}

#[test]
fn a_bump_in_one_view_leaves_the_other_views_generation() {
    let (_dir, store) = new_store();
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    for _ in 0..3 {
        store
            .bump_ast_generation_conn(&conn, &lock, view(0))
            .unwrap();
    }

    assert_eq!(
        store
            .bump_ast_generation_conn(&conn, &lock, view(1))
            .unwrap(),
        1,
        "a view that has never been written starts its own count"
    );
    store
        .bump_ast_generation_conn(&conn, &lock, view(1))
        .unwrap();

    assert_eq!(store.current_ast_generation_in(view(0)).unwrap(), 3);
    assert_eq!(store.current_ast_generation_in(view(1)).unwrap(), 2);
    assert_eq!(
        store.current_ast_generation_in(view(2)).unwrap(),
        0,
        "a view with no row reads as never written"
    );

    // The handle of a view reads its own counter.
    assert_eq!(
        GraphQuery::new(&conn, view(1)).generation("ast_generation"),
        2
    );
    assert_eq!(
        GraphQuery::new(&conn, view(0)).generation("ast_generation"),
        3
    );
}

#[test]
fn a_scip_stamp_is_capped_by_its_own_views_generation() {
    let (_dir, store) = new_store();
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    for _ in 0..9 {
        store
            .bump_ast_generation_conn(&conn, &lock, view(0))
            .unwrap();
    }
    for _ in 0..2 {
        store
            .bump_ast_generation_conn(&conn, &lock, view(1))
            .unwrap();
    }

    // View 1 enriched "at generation 9", a number only view 0 has reached.
    assert_eq!(
        store
            .stamp_scip_generation_conn(&conn, &lock, view(1), Some(9))
            .unwrap(),
        2
    );
    assert_eq!(store.current_scip_generation_in(view(1)).unwrap(), 2);
    assert_eq!(
        store.current_scip_generation_in(view(0)).unwrap(),
        0,
        "an import in one view does not say another view was enriched"
    );
}

/// `GraphMeta` still has the counters a graph stopped at when its views got rows. A read
/// that cannot reach the `View` table of such a graph has no generation to give: the old
/// counters would name a generation the graph left long ago, and a cache keyed by it
/// would look current.
#[test]
fn a_graph_of_this_schema_never_answers_from_graphmeta() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    drop(GraphStore::open(&path).unwrap());
    {
        let db = kuzu::Database::new(&path, kuzu::SystemConfig::default()).unwrap();
        let conn = kuzu::Connection::new(&db).unwrap();
        for statement in [
            "MATCH (g:GraphMeta {id: 'singleton'}) SET g.ast_generation = 9",
            "MATCH (v:View) DELETE v",
            "DROP TABLE View",
        ] {
            conn.query(statement)
                .unwrap_or_else(|e| panic!("{statement}\n{e}"));
        }
    }
    let store = GraphStore::open_read_only(&path).unwrap();
    let conn = store.connection().unwrap();
    assert_eq!(
        GraphQuery::new(&conn, Scope::SOLE).generation("ast_generation"),
        0
    );
}

/// The first view's row and the schema stamp are two statements. A process that dies
/// between them leaves a graph with the row and the old stamp, which a build of that
/// schema opens and goes on counting on `GraphMeta`. When this build opens it next, the
/// row takes what `GraphMeta` has reached: a counter that went back would make what was
/// derived at the later generations look current.
#[test]
fn a_migration_that_stopped_before_the_stamp_is_finished_from_graphmeta() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    {
        let store = GraphStore::open(&path).unwrap();
        let conn = store.connection().unwrap();
        for statement in [
            // View 0 as the interrupted open left it, at the 5 the graph had then...
            "MATCH (v:View {number: 0}) SET v.ast_generation = 5, v.scip_generation = 5",
            // ...and `GraphMeta` as the older build left it since, stamp included.
            "MATCH (g:GraphMeta {id: 'singleton'}) \
             SET g.ast_generation = 9, g.scip_generation = 7, g.schema_version = 3",
        ] {
            conn.query(statement)
                .unwrap_or_else(|e| panic!("{statement}\n{e}"));
        }
    }
    let store = GraphStore::open(&path).unwrap();
    assert_eq!(store.current_ast_generation().unwrap(), 9);
    assert_eq!(store.current_scip_generation().unwrap(), 7);
}

/// A graph from before the schema stamp existed, or whose first open died before it: a
/// read-only open has one view to offer, as it always had.
#[test]
fn a_graph_with_no_stamp_opens_read_only_as_one_view() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    {
        let store = GraphStore::open(&path).unwrap();
        let conn = store.connection().unwrap();
        for statement in [
            "MATCH (v:View) DELETE v",
            "DROP TABLE View",
            "MATCH (g:GraphMeta) DELETE g",
        ] {
            conn.query(statement)
                .unwrap_or_else(|e| panic!("{statement}\n{e}"));
        }
    }
    let backend = KuzuBackend::open_read_only(&path).unwrap();
    assert_eq!(backend.views_in_store(), 1);
    assert_eq!(backend.scope().view_number(), 0);
}
