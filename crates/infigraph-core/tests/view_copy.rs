//! Adding a view as a copy of another, and removing one.
//!
//! A new worktree starts as a copy of the checkout it was made from: every row that one
//! holds gains the new view's bit, and the rows it computed for itself (clusters,
//! dependencies, symbols outside the tree) are written again under the new view's key.
//! Removing a view takes its bit off everything, and deletes what no view holds any more.
//! Neither may change what another view reads.

mod common;

use std::collections::BTreeMap;

use common::two_views::{self, TwoViews};
use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{GraphStore, Scope, KEYED_NODE_TABLES};

fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    LocalExec::new(&conn)
        .query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

fn run(store: &GraphStore, cypher: &str) {
    rows(store, cypher);
}

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

fn open(views: &TwoViews) -> GraphStore {
    GraphStore::open(&views.graph_path()).unwrap()
}

fn copy(store: &GraphStore, from: Scope, to: Scope) -> anyhow::Result<u64> {
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    store.copy_view(&conn, &lock, from, to)
}

fn clear(store: &GraphStore, scope: Scope) -> u64 {
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    store.clear_view(&conn, &lock, scope).unwrap()
}

fn broken(store: &GraphStore, scope: Scope) -> Vec<String> {
    let conn = store.connection().unwrap();
    store.check_view_invariants(&conn, scope).unwrap()
}

/// The tables that carry `views`, with their columns but `views` and `vkey`: a row's key
/// is where it is kept, not what it says.
struct Catalog {
    nodes: Vec<(String, Vec<String>)>,
    /// `(name, properties, from, to)`.
    rels: Vec<(String, Vec<String>, String, String)>,
}

fn catalog(store: &GraphStore) -> Catalog {
    let mut nodes = Vec::new();
    let mut rels = Vec::new();
    for row in rows(store, "CALL show_tables() RETURN *") {
        let (name, kind) = (row[1].clone(), row[2].clone());
        let mut columns: Vec<String> = rows(store, &format!("CALL table_info('{name}') RETURN *"))
            .into_iter()
            .map(|r| r[1].clone())
            .collect();
        if !columns.iter().any(|c| c == "views") {
            continue;
        }
        columns.retain(|c| c != "views" && c != "vkey");
        if kind == "NODE" {
            nodes.push((name, columns));
        } else {
            for end in rows(store, &format!("CALL show_connection('{name}') RETURN *")) {
                rels.push((
                    name.clone(),
                    columns.clone(),
                    end[0].clone(),
                    end[1].clone(),
                ));
            }
        }
    }
    Catalog { nodes, rels }
}

/// Everything `scope` holds: each table's rows, sorted, without their keys and bits.
fn dump(store: &GraphStore, scope: Scope) -> BTreeMap<String, Vec<String>> {
    let bit = scope.bit();
    let catalog = catalog(store);
    let mut out = BTreeMap::new();
    for (table, columns) in &catalog.nodes {
        let cells: Vec<String> = columns.iter().map(|c| format!("n.`{c}`")).collect();
        let mut found: Vec<String> = rows(
            store,
            &format!(
                "MATCH (n:{table}) WHERE (n.views & {bit}) <> 0 RETURN {}",
                cells.join(", ")
            ),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(table.clone(), found);
    }
    for (rel, properties, from, to) in &catalog.rels {
        let mut cells = vec!["a.id".to_string(), "b.id".to_string()];
        cells.extend(properties.iter().map(|p| format!("r.`{p}`")));
        let mut found: Vec<String> = rows(
            store,
            &format!(
                "MATCH (a:{from})-[r:{rel}]->(b:{to}) WHERE (r.views & {bit}) <> 0 RETURN {}",
                cells.join(", ")
            ),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(format!("{from}-{rel}->{to}"), found);
    }
    out
}

/// Every row and edge with its bits: the whole graph, for "nothing changed at all".
fn everything(store: &GraphStore) -> BTreeMap<String, Vec<String>> {
    let catalog = catalog(store);
    let mut out = BTreeMap::new();
    for (table, _) in &catalog.nodes {
        let key = if KEYED_NODE_TABLES.contains(&table.as_str()) {
            "n.vkey"
        } else {
            "n.id"
        };
        let mut found: Vec<String> =
            rows(store, &format!("MATCH (n:{table}) RETURN {key}, n.views"))
                .into_iter()
                .map(|row| row.join(" | "))
                .collect();
        found.sort();
        out.insert(table.clone(), found);
    }
    for (rel, _, from, to) in &catalog.rels {
        let mut found: Vec<String> = rows(
            store,
            &format!("MATCH (a:{from})-[r:{rel}]->(b:{to}) RETURN a.id, b.id, r.views"),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(format!("{from}-{rel}->{to}"), found);
    }
    out
}

/// Rows and edges no view holds, by table.
fn held_by_no_view(store: &GraphStore) -> Vec<String> {
    let catalog = catalog(store);
    let mut out = Vec::new();
    for (table, _) in &catalog.nodes {
        let n = &rows(
            store,
            &format!("MATCH (n:{table}) WHERE n.views = 0 RETURN count(n)"),
        )[0][0];
        if n != "0" {
            out.push(format!("{table}: {n}"));
        }
    }
    for (rel, _, from, to) in &catalog.rels {
        let n = &rows(
            store,
            &format!("MATCH (a:{from})-[r:{rel}]->(b:{to}) WHERE r.views = 0 RETURN count(r)"),
        )[0][0];
        if n != "0" {
            out.push(format!("{from}-{rel}->{to}: {n}"));
        }
    }
    out
}

fn sizes(dump: &BTreeMap<String, Vec<String>>) -> usize {
    dump.values().map(Vec::len).sum()
}

#[test]
fn a_copied_view_holds_what_its_source_holds() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let source_before = dump(&store, views.a);
    for table in [
        "Symbol",
        "Module",
        "File",
        "Cluster",
        "Dependency",
        "Concern",
    ] {
        assert!(
            !source_before[table].is_empty(),
            "the fixture should have rows in {table}"
        );
    }

    let held = copy(&store, views.a, view(1)).unwrap();

    assert_eq!(dump(&store, views.a), source_before, "the source changed");
    assert_eq!(dump(&store, view(1)), source_before);
    let nodes: usize = catalog(&store)
        .nodes
        .iter()
        .map(|(table, _)| source_before[table].len())
        .sum();
    assert_eq!(
        held as usize, nodes,
        "the count is the nodes the view now holds"
    );
    assert!(dump(&store, view(2)).values().all(Vec::is_empty));
}

/// A row a view computed for itself is found by a key that names the view. The copy has
/// its own, so a lookup in the new view finds a row, and a later write to either view's
/// clusters leaves the other's.
#[test]
fn a_views_own_rows_are_copied_under_the_new_views_key() {
    let views = two_views::build_view_a();
    let store = open(&views);
    copy(&store, views.a, view(1)).unwrap();

    for table in [
        "Cluster",
        "Dependency",
        "Concern",
        "ConfigBinding",
        "ExternalRef",
    ] {
        let of_a = rows(
            &store,
            &format!("MATCH (n:{table}) WHERE n.views = 1 RETURN n.vkey ORDER BY n.vkey"),
        );
        let of_copy = rows(
            &store,
            &format!("MATCH (n:{table}) WHERE n.views = 2 RETURN n.vkey ORDER BY n.vkey"),
        );
        assert!(
            of_a.iter().all(|row| row[0].starts_with("v0:")),
            "{table}: {of_a:?}"
        );
        assert_eq!(
            of_copy
                .iter()
                .map(|row| row[0].replacen("v1:", "v0:", 1))
                .collect::<Vec<_>>(),
            of_a.iter().map(|row| row[0].clone()).collect::<Vec<_>>(),
            "{table}"
        );
        assert_eq!(
            rows(
                &store,
                &format!("MATCH (n:{table}) WHERE n.views = 3 RETURN count(n)")
            ),
            [["0"]],
            "{table}: a view's own row is never shared"
        );
    }
}

#[test]
fn a_copied_view_has_its_sources_generations() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let (ast, scip) = (
        store.current_ast_generation_in(views.a).unwrap(),
        store.current_scip_generation_in(views.a).unwrap(),
    );
    assert!(ast > 0, "the fixture was indexed");

    copy(&store, views.a, view(1)).unwrap();

    assert_eq!(store.current_ast_generation_in(view(1)).unwrap(), ast);
    assert_eq!(store.current_scip_generation_in(view(1)).unwrap(), scip);
    assert_eq!(store.current_ast_generation_in(views.a).unwrap(), ast);
}

#[test]
fn copying_into_a_view_that_holds_rows_is_refused() {
    let views = two_views::build_view_a();
    let store = open(&views);
    copy(&store, views.a, view(1)).unwrap();
    let before = everything(&store);

    let err = copy(&store, views.a, view(1)).expect_err("view 1 already holds rows");
    assert!(err.to_string().contains("view 1"), "{err}");
    let err = copy(&store, views.a, views.a).expect_err("a view is not a copy of itself");
    assert!(err.to_string().contains("itself"), "{err}");

    assert_eq!(everything(&store), before, "a refused copy wrote nothing");
}

#[test]
fn clearing_the_copy_leaves_the_graph_as_it_was() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let before = everything(&store);
    copy(&store, views.a, view(1)).unwrap();
    assert_ne!(everything(&store), before);

    clear(&store, view(1));

    assert_eq!(everything(&store), before);
}

/// A, a copy of A that shares its rows (view 3), and two views with rows of their own
/// (the twin and the far view). Each is cleared in turn.
#[test]
fn clearing_a_view_leaves_no_row_without_a_view_and_no_change_elsewhere() {
    for cleared in 0..4u8 {
        let views = two_views::build_view_a();
        views.add_copies();
        let store = open(&views);
        copy(&store, views.a, view(3)).unwrap();
        let all = [views.a, views.twin, views.far, view(3)];
        let before: Vec<_> = all.iter().map(|scope| dump(&store, *scope)).collect();
        for (scope, held) in all.iter().zip(&before) {
            assert!(sizes(held) > 0, "view {} is empty", scope.view_number());
        }

        let gone = clear(&store, all[usize::from(cleared)]);
        assert!(gone > 0, "clearing view {cleared} touched nothing");

        for (index, scope) in all.iter().enumerate() {
            let now = dump(&store, *scope);
            if index == usize::from(cleared) {
                assert_eq!(sizes(&now), 0, "view {cleared} still holds rows: {now:?}");
            } else {
                assert_eq!(
                    now,
                    before[index],
                    "clearing view {cleared} changed view {}",
                    scope.view_number()
                );
            }
        }
        assert_eq!(
            held_by_no_view(&store),
            Vec::<String>::new(),
            "after clearing view {cleared}"
        );
    }
}

#[test]
fn a_cleared_view_counts_a_new_generation() {
    let views = two_views::build_view_a();
    let store = open(&views);
    copy(&store, views.a, view(1)).unwrap();
    let before = store.current_ast_generation_in(view(1)).unwrap();
    let of_a = store.current_ast_generation_in(views.a).unwrap();

    clear(&store, view(1));

    assert_eq!(
        store.current_ast_generation_in(view(1)).unwrap(),
        before + 1
    );
    assert_eq!(store.current_ast_generation_in(views.a).unwrap(), of_a);
}

#[test]
fn the_two_invariants_hold_after_copy_and_clear() {
    let views = two_views::build_view_a();
    let store = open(&views);
    assert_eq!(broken(&store, views.a), Vec::<String>::new());

    copy(&store, views.a, view(1)).unwrap();
    copy(&store, view(1), view(2)).unwrap();
    for scope in [views.a, view(1), view(2)] {
        assert_eq!(broken(&store, scope), Vec::<String>::new());
    }

    clear(&store, view(1));
    for scope in [views.a, view(1), view(2)] {
        assert_eq!(broken(&store, scope), Vec::<String>::new());
    }
}

#[test]
fn an_edge_whose_end_is_not_in_the_view_is_reported() {
    let views = two_views::build_view_a();
    let store = open(&views);
    // Two bits on the edges, one on the rows they join: view 1 holds edges and no row.
    run(
        &store,
        "MATCH (:Symbol)-[r:CALLS]->(:Symbol) SET r.views = 3",
    );

    assert_eq!(broken(&store, views.a), Vec::<String>::new());
    let found = broken(&store, view(1));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("CALLS"), "{found:?}");
    assert!(found[0].contains("view 1"), "{found:?}");
}

#[test]
fn two_versions_of_one_path_in_a_view_are_reported() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let module = rows(
        &store,
        "MATCH (m:Module) WHERE (m.views & 1) <> 0 RETURN m.id ORDER BY m.id LIMIT 1",
    )[0][0]
        .clone();
    run(
        &store,
        &format!(
            "CREATE (:Module {{vkey: '{module}@another', id: '{module}', name: 'm', \
             file: '{module}', views: 1}})"
        ),
    );

    let found = broken(&store, views.a);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("Module"), "{found:?}");
    assert!(found[0].contains(&module), "{found:?}");
}

/// A view's own row at the head of an edge, and at both ends: a symbol outside the tree
/// that calls into the project, and one that calls another.
#[test]
fn edges_that_start_at_a_views_own_row_are_copied_too() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let inside = rows(
        &store,
        "MATCH (s:Symbol) WHERE (s.views & 1) <> 0 AND s.vkey <> concat('v0:', s.id) \
         RETURN s.vkey ORDER BY s.vkey LIMIT 1",
    )[0][0]
        .clone();
    for statement in [
        "CREATE (:Symbol {vkey: 'v0:ext::caller', id: 'ext::caller', name: 'caller', \
         kind: 'Function', file: '', views: 1})"
            .to_string(),
        "CREATE (:Symbol {vkey: 'v0:ext::callee', id: 'ext::callee', name: 'callee', \
         kind: 'Function', file: '', views: 1})"
            .to_string(),
        format!(
            "MATCH (a:Symbol {{vkey: 'v0:ext::caller'}}), (b:Symbol {{vkey: '{inside}'}}) \
             CREATE (a)-[:CALLS {{views: 1}}]->(b)"
        ),
        "MATCH (a:Symbol {vkey: 'v0:ext::caller'}), (b:Symbol {vkey: 'v0:ext::callee'}) \
         CREATE (a)-[:CALLS {views: 1}]->(b)"
            .to_string(),
    ] {
        run(&store, &statement);
    }
    let source = dump(&store, views.a);
    let calls = &source["Symbol-CALLS->Symbol"];
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("ext::caller"))
            .count(),
        2
    );

    copy(&store, views.a, view(1)).unwrap();

    assert_eq!(dump(&store, view(1)), source);
    assert_eq!(dump(&store, views.a), source);
    assert_eq!(broken(&store, view(1)), Vec::<String>::new());
    assert_eq!(
        rows(
            &store,
            "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE a.id = 'ext::caller' \
             RETURN a.vkey, r.views ORDER BY a.vkey, b.id"
        )
        .len(),
        4,
        "each view has its own two edges from its own row"
    );
}

/// A view that was used, cleared and filled again from another: `index --full` in a
/// worktree. Its counters never go back to a number it has already used, or what was
/// derived at that number before would look current.
#[test]
fn a_copy_into_a_view_with_a_past_never_lowers_its_generation() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let of_a = store.current_ast_generation_in(views.a).unwrap();
    {
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        for _ in 0..of_a + 20 {
            store
                .bump_ast_generation_conn(&conn, &lock, view(1))
                .unwrap();
        }
    }
    let past = store.current_ast_generation_in(view(1)).unwrap();
    assert!(past > of_a);

    copy(&store, views.a, view(1)).unwrap();

    let now = store.current_ast_generation_in(view(1)).unwrap();
    assert!(now > past, "view 1 went from {past} to {now}");
    let scip = store.current_scip_generation_in(view(1)).unwrap();
    assert!(scip <= now, "enriched at {scip}, which is after {now}");
}

#[test]
fn a_copy_from_a_view_the_store_does_not_know_is_refused() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let before = everything(&store);
    let err = copy(&store, view(7), view(1)).expect_err("view 7 is not registered");
    assert!(err.to_string().contains("view 7"), "{err}");
    assert_eq!(everything(&store), before);
}

/// A clear that stopped after it took the bit off a table's rows and before it deleted
/// them. The rows are held by no view, and nothing a view writes ever finds them again:
/// the next clear has to.
#[test]
fn clearing_again_finishes_a_clear_that_stopped_half_way() {
    let views = two_views::build_view_a();
    let store = open(&views);
    let before = everything(&store);
    copy(&store, views.a, view(1)).unwrap();
    // As the interrupted clear left them: view 1's own rows and edges with no bit.
    for statement in [
        "MATCH (n:Cluster) WHERE n.views = 2 SET n.views = 0",
        "MATCH (:Symbol)-[r:MEMBER_OF]->(c:Cluster) WHERE r.views = 2 SET r.views = 0",
        "MATCH (n:Dependency) WHERE n.views = 2 SET n.views = 0",
    ] {
        run(&store, statement);
    }
    assert!(!held_by_no_view(&store).is_empty());

    clear(&store, view(1));

    assert_eq!(held_by_no_view(&store), Vec::<String>::new());
    assert_eq!(everything(&store), before);
}

#[test]
fn a_cleared_view_is_not_enriched() {
    let views = two_views::build_view_a();
    let store = open(&views);
    copy(&store, views.a, view(1)).unwrap();
    {
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, view(1), None)
            .unwrap();
    }
    assert!(store.current_scip_generation_in(view(1)).unwrap() > 0);

    clear(&store, view(1));

    assert_eq!(store.current_scip_generation_in(view(1)).unwrap(), 0);
}
