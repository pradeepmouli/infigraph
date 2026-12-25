//! The views a store holds, by the root each was registered for.
//!
//! A worktree asks the store for the view of its root and gets a number: the one it had,
//! or the lowest one free. The number is the bit its rows carry, so it must never be
//! handed to two roots at once, and a root must never hold two.

use std::path::Path;

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::scope::MAX_VIEWS;
use infigraph_core::graph::views::ViewRegistry;
use infigraph_core::graph::{names, GraphStore, Scope};

fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    LocalExec::new(&conn)
        .query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

struct Fixture {
    dir: tempfile::TempDir,
    store: GraphStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join("store").join(names::STEM)).unwrap();
        Fixture { dir, store }
    }

    /// A directory under the fixture, made, as a worktree root would be.
    fn root(&self, name: &str) -> std::path::PathBuf {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn register(&self, root: &Path) -> anyhow::Result<Scope> {
        let lock = self.store.write_lock().unwrap();
        let conn = self.store.connection().unwrap();
        self.store.register_view(&conn, &lock, root)
    }

    fn forget(&self, number: u8) {
        let lock = self.store.write_lock().unwrap();
        let conn = self.store.connection().unwrap();
        self.store.forget_view(&conn, &lock, number).unwrap();
    }

    fn registry(&self) -> ViewRegistry {
        let conn = self.store.connection().unwrap();
        ViewRegistry::load(&conn).unwrap()
    }

    fn numbers(&self) -> Vec<String> {
        rows(
            &self.store,
            "MATCH (v:View) RETURN v.number ORDER BY v.number",
        )
        .into_iter()
        .map(|row| row[0].clone())
        .collect()
    }
}

#[test]
fn the_first_root_takes_view_zero() {
    let f = Fixture::new();
    let a = f.root("a");

    assert_eq!(f.register(&a).unwrap().view_number(), 0);

    assert_eq!(f.numbers(), ["0"], "view 0 took the root, no row was added");
    let registry = f.registry();
    assert_eq!(registry.len(), 1);
    assert_eq!(registry.roots(), [(0, a.canonicalize().unwrap())]);
    assert_eq!(registry.scope_of(&a).unwrap().view_number(), 0);
}

#[test]
fn a_second_root_takes_the_lowest_free_number() {
    let f = Fixture::new();
    let (a, b, c) = (f.root("a"), f.root("b"), f.root("c"));

    assert_eq!(f.register(&a).unwrap().view_number(), 0);
    assert_eq!(f.register(&b).unwrap().view_number(), 1);
    assert_eq!(f.register(&c).unwrap().view_number(), 2);

    let registry = f.registry();
    assert_eq!(registry.len(), 3);
    assert_eq!(registry.scope_of(&b).unwrap().view_number(), 1);
    assert_eq!(
        rows(
            &f.store,
            "MATCH (v:View {number: 2}) RETURN v.ast_generation, v.scip_generation"
        ),
        [["0", "0"]],
        "a view starts with nothing counted"
    );
}

#[test]
fn a_root_no_view_was_registered_for_has_no_scope() {
    let f = Fixture::new();
    let (a, b) = (f.root("a"), f.root("b"));
    f.register(&a).unwrap();
    assert!(f.registry().scope_of(&b).is_none());
}

#[test]
fn the_same_root_twice_is_one_view() {
    let f = Fixture::new();
    let (a, b) = (f.root("a"), f.root("b"));
    f.register(&a).unwrap();
    assert_eq!(f.register(&b).unwrap().view_number(), 1);

    assert_eq!(f.register(&b).unwrap().view_number(), 1);
    // The same directory under another spelling.
    assert_eq!(
        f.register(&f.dir.path().join("a").join("..").join("b"))
            .unwrap()
            .view_number(),
        1
    );
    #[cfg(unix)]
    {
        let link = f.dir.path().join("link-to-b");
        std::os::unix::fs::symlink(&b, &link).unwrap();
        assert_eq!(f.register(&link).unwrap().view_number(), 1);
        assert_eq!(f.registry().scope_of(&link).unwrap().view_number(), 1);
    }
    assert_eq!(f.numbers(), ["0", "1"]);
}

#[test]
fn a_freed_number_is_reused() {
    let f = Fixture::new();
    let (a, b, c, d) = (f.root("a"), f.root("b"), f.root("c"), f.root("d"));
    f.register(&a).unwrap();
    f.register(&b).unwrap();
    f.register(&c).unwrap();

    f.forget(1);
    assert!(f.registry().scope_of(&b).is_none());
    assert_eq!(f.numbers(), ["0", "2"]);

    assert_eq!(f.register(&d).unwrap().view_number(), 1);
    assert_eq!(f.numbers(), ["0", "1", "2"]);
}

/// The store makes view 0 for a graph that has no view at all. One that still has views
/// has given 0 up on purpose: a row grown back would be a view of no root, holding a
/// number the next worktree should get.
#[test]
fn forgetting_view_zero_lasts_through_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store").join(names::STEM);
    let (a, b, c) = (
        dir.path().join("a"),
        dir.path().join("b"),
        dir.path().join("c"),
    );
    for root in [&a, &b, &c] {
        std::fs::create_dir_all(root).unwrap();
    }
    {
        let store = GraphStore::open(&path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store.register_view(&conn, &lock, &a).unwrap();
        store.register_view(&conn, &lock, &b).unwrap();
        store.forget_view(&conn, &lock, 0).unwrap();
    }
    let store = GraphStore::open(&path).unwrap();
    assert_eq!(
        rows(&store, "MATCH (v:View) RETURN v.number ORDER BY v.number"),
        [["1"]]
    );
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    assert_eq!(
        store.register_view(&conn, &lock, &c).unwrap().view_number(),
        0
    );
}

#[test]
fn the_sixty_third_view_is_refused_by_name() {
    let f = Fixture::new();
    for n in 0..MAX_VIEWS {
        let root = f.root(&format!("wt-{n}"));
        assert_eq!(f.register(&root).unwrap().view_number(), n);
    }
    let one_too_many = f.root("one-too-many");
    let err = f
        .register(&one_too_many)
        .expect_err("a store holds at most 62 views");
    let text = err.to_string();
    assert!(text.contains("62 views"), "{text}");
    assert!(text.contains("one-too-many"), "{text}");
    assert_eq!(
        f.registry().len(),
        usize::from(MAX_VIEWS),
        "nothing was added"
    );
}

#[test]
fn a_root_with_a_quote_and_a_backslash_in_its_name_is_found_again() {
    let f = Fixture::new();
    let plain = f.root("plain");
    let odd = f.root("it's a \\ root");
    f.register(&plain).unwrap();

    assert_eq!(f.register(&odd).unwrap().view_number(), 1);
    assert_eq!(f.register(&odd).unwrap().view_number(), 1);
    assert_eq!(f.registry().roots()[1], (1, odd.canonicalize().unwrap()));
}

/// A read-only open of a graph no writer of this schema has opened: it has no `View`
/// table, and it holds the one view every graph held before.
#[test]
fn a_graph_from_before_the_table_loads_as_one_view_of_no_root() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(names::STEM);
    {
        let store = GraphStore::open(&path).unwrap();
        let conn = store.connection().unwrap();
        for statement in [
            "MATCH (v:View) DELETE v",
            "DROP TABLE View",
            "MATCH (g:GraphMeta {id: 'singleton'}) SET g.schema_version = 3",
        ] {
            conn.query(statement)
                .unwrap_or_else(|e| panic!("{statement}\n{e}"));
        }
    }
    let store = GraphStore::open_read_only(&path).unwrap();
    let conn = store.connection().unwrap();
    let registry = ViewRegistry::load(&conn).unwrap();
    assert_eq!(registry.len(), 1);
    assert_eq!(registry.roots(), [(0, std::path::PathBuf::new())]);
}

/// A view's scope keys rows the way the graph does (`Scope::keyed`), as the store's own
/// sole scope does.
#[test]
fn a_registered_views_scope_is_keyed_as_the_store_is() {
    let f = Fixture::new();
    let (a, b) = (f.root("a"), f.root("b"));
    f.register(&a).unwrap();
    let scope = f.register(&b).unwrap();
    assert_eq!(scope.keyed(), f.store.sole_scope().keyed());
    assert_eq!(scope, Scope::of_view(1).unwrap());
}

/// A store with `views` roots registered, closed. Returns its directory and graph path.
fn store_of(views: usize) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store").join(names::STEM);
    let store = GraphStore::open(&path).unwrap();
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    for n in 0..views {
        let root = dir.path().join(format!("wt-{n}"));
        std::fs::create_dir_all(&root).unwrap();
        store.register_view(&conn, &lock, &root).unwrap();
    }
    (dir, path)
}

/// A handle that names no view reads and writes as view 0. On a store several worktrees
/// share that is some other worktree's view, so a checkout that opens the store by itself
/// is turned away with what to do instead, before it reads a row.
#[test]
fn a_checkout_cannot_open_a_store_of_two_views_by_itself() {
    use infigraph_core::graph::KuzuBackend;
    let (_dir, path) = store_of(2);

    let refusals = [
        KuzuBackend::open(&path).map(|_| ()).unwrap_err(),
        KuzuBackend::open_read_only(&path).map(|_| ()).unwrap_err(),
        KuzuBackend::open_read_only_or_degrade(&path)
            .map(|_| ())
            .unwrap_err(),
    ];
    for err in refusals {
        let text = format!("{err:#}");
        assert!(text.contains("2 worktree views"), "{text}");
        assert!(text.contains("daemon"), "{text}");
    }
}

#[test]
fn a_store_of_one_view_opens_as_it_always_did() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};
    let (_dir, path) = store_of(1);
    assert_eq!(KuzuBackend::open(&path).unwrap().views_in_store(), 1);
    assert_eq!(
        KuzuBackend::open_read_only(&path).unwrap().views_in_store(),
        1
    );
    let (backend, _) = KuzuBackend::open_read_only_or_degrade(&path).unwrap();
    assert_eq!(backend.scope(), Scope::SOLE);
}

#[test]
fn a_handle_that_names_its_view_opens_a_store_of_several_and_counts_them() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};
    let (_dir, path) = store_of(3);
    let backend = KuzuBackend::open_in_view(&path, Scope::of_view(2).unwrap()).unwrap();
    assert_eq!(backend.scope().view_number(), 2);
    assert_eq!(backend.views_in_store(), 3);
}

/// The refusal has been in `prepare_caller_cypher` since the scope was added; until the
/// store counted its views it had nothing to count.
#[test]
fn caller_cypher_without_the_view_bit_is_refused_at_two_views() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};
    let (_dir, path) = store_of(2);
    let backend = KuzuBackend::open_in_view(&path, Scope::of_view(1).unwrap()).unwrap();

    let err = backend
        .caller_query("MATCH (s:Symbol) RETURN count(s)")
        .expect_err("a query that names no view cannot run on a shared store");
    let text = err.to_string();
    assert!(text.contains("2 worktree views"), "{text}");
    assert!(text.contains("$view_bit"), "{text}");

    assert_eq!(
        backend
            .caller_query("MATCH (s:Symbol) WHERE (s.views & $view_bit) <> 0 RETURN count(s)")
            .unwrap(),
        [["0"]]
    );
}

/// A store whose one view is not number 0 (its first worktree was removed). A handle that
/// opens "the store's view" gets that view, not bit 1, under which it would read nothing
/// and write rows no worktree owns.
#[test]
fn a_store_whose_one_view_is_not_zero_opens_as_that_view() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};
    let (_dir, path) = store_of(2);
    {
        let store = GraphStore::open(&path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store.forget_view(&conn, &lock, 0).unwrap();
    }
    assert_eq!(KuzuBackend::open(&path).unwrap().scope().view_number(), 1);
    assert_eq!(
        KuzuBackend::open_read_only(&path)
            .unwrap()
            .scope()
            .view_number(),
        1
    );
    let (backend, _) = KuzuBackend::open_read_only_or_degrade(&path).unwrap();
    assert_eq!(backend.scope().view_number(), 1);
}

/// Forgetting a view frees its number for the next worktree. Rows that still carry its
/// bit would become that worktree's.
#[test]
fn a_view_that_still_holds_rows_is_not_forgotten() {
    let f = Fixture::new();
    let (a, b) = (f.root("a"), f.root("b"));
    f.register(&a).unwrap();
    f.register(&b).unwrap();
    rows(
        &f.store,
        "CREATE (:Folder {id: 'src', name: 'src', path: 'src', views: 2})",
    );

    let lock = f.store.write_lock().unwrap();
    let conn = f.store.connection().unwrap();
    let err = f
        .store
        .forget_view(&conn, &lock, 1)
        .expect_err("view 1 holds a row");
    let text = err.to_string();
    assert!(text.contains("view 1"), "{text}");
    assert!(text.contains("Folder"), "{text}");
    drop((conn, lock));
    assert_eq!(f.numbers(), ["0", "1"]);
}

/// A root is found again by comparing it with what the table holds. One that cannot be
/// written to the table as it is would never match, and every call would hand it another
/// number.
#[cfg(unix)]
#[test]
fn a_root_the_table_cannot_hold_as_it_is_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new();
    f.register(&f.root("a")).unwrap();

    let with_tab = f.root("with\ttab");
    let not_utf8 = f
        .dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"not-\xff-utf8"));
    std::fs::create_dir_all(&not_utf8).unwrap();
    for root in [&with_tab, &not_utf8] {
        let err = f.register(root).expect_err("the root does not round-trip");
        assert!(err.to_string().contains("cannot be registered"), "{err}");
    }
    assert_eq!(f.numbers(), ["0"]);
}

/// A user's structured data can have a column called `views`. Only the tables the scope
/// knows are a view's: anything else with that name is the user's number.
#[test]
fn the_catalog_takes_only_the_scopes_own_node_tables() {
    let f = Fixture::new();
    let (a, b) = (f.root("a"), f.root("b"));
    let from = f.register(&a).unwrap();
    let to = f.register(&b).unwrap();
    rows(
        &f.store,
        "CREATE NODE TABLE PageStat(id STRING, views INT64, PRIMARY KEY(id))",
    );
    rows(&f.store, "CREATE (:PageStat {id: 'home', views: 1})");
    rows(&f.store, "CREATE (:PageStat {id: 'about', views: 2})");

    let lock = f.store.write_lock().unwrap();
    let conn = f.store.connection().unwrap();
    f.store.copy_view(&conn, &lock, from, to).unwrap();
    f.store.clear_view(&conn, &lock, to).unwrap();
    drop((conn, lock));

    assert_eq!(
        rows(
            &f.store,
            "MATCH (p:PageStat) RETURN p.id, p.views ORDER BY p.id"
        ),
        [["about", "2"], ["home", "1"]]
    );
}
