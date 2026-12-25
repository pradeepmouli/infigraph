//! Two worktrees writing one store.
//!
//! The same project is checked out twice, and the second checkout differs in a few files.
//! Each is indexed into the one store as its own view. The test of every write is the
//! same: each view must hold exactly what a store of its own holds after the same steps,
//! and nothing the other view did may show in it.
//!
//! "The same steps" matters. An index of what changed does not always leave what an index
//! from nothing would (an edit drops the import edges at the edited module, for one, and
//! nothing writes them back), so a view is compared with a store of its own that was
//! taken through the same indexes in the same order, not with a fresh one.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::view_dump::{differences, dump, everything, held_by_no_view, rows};
use infigraph_core::graph::{names, GraphStore, Scope};
use infigraph_core::CodeIndex;

type Dump = BTreeMap<String, Vec<String>>;

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The project as the first checkout has it.
fn write_main(root: &Path) {
    write(
        root,
        "app/base.py",
        "class Base:\n    def run(self, n):\n        return n\n\n    def stop(self):\n        return None\n",
    );
    write(
        root,
        "app/helpers.py",
        "def double(n):\n    return n * 2\n\n\ndef triple(n):\n    return double(n) + n\n",
    );
    write(
        root,
        "app/service.py",
        "from app.base import Base\nfrom app import helpers\n\n\nclass Service(Base):\n    def run(self, n):\n        return helpers.double(n)\n\n\ndef entry():\n    return Service().run(helpers.triple(2))\n",
    );
    write(
        root,
        "app/util.py",
        "from app import helpers\n\n\ndef twice(n):\n    return helpers.double(n)\n",
    );
    write(root, "app/__init__.py", "");
}

/// The second checkout: `helpers.py` edited (one function changed, one added, one gone),
/// `util.py` removed, `extra.py` added. `base.py`, `service.py` and `__init__.py` are the
/// same files, so the views share those versions.
fn write_branch(root: &Path) {
    write_main(root);
    write(
        root,
        "app/helpers.py",
        "def double(n):\n    return n + n\n\n\ndef quadruple(n):\n    return double(double(n))\n",
    );
    std::fs::remove_file(root.join("app/util.py")).unwrap();
    write(
        root,
        "app/extra.py",
        "from app import helpers\nfrom app.service import entry\n\n\ndef more():\n    return helpers.quadruple(entry())\n",
    );
}

fn index_as(root: &Path, scope: Scope) {
    index_then(root, scope, false);
}

/// Index the checkout as `scope`, then, if asked, run the passes that write over the
/// whole graph (clusters, concerns, taint flows, test edges and the rest).
fn index_then(root: &Path, scope: Scope, passes: bool) {
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(root, registry).unwrap();
    index.init_kuzu_in_view(scope).unwrap();
    index.index().unwrap();
    if passes {
        common::two_views::enrich(&index, root);
    }
}

fn graph_of(root: &Path) -> PathBuf {
    root.join(".infigraph").join(names::STEM)
}

/// One change to a checkout, followed by an index of it.
type Step<'a> = &'a dyn Fn(&Path);

/// What a checkout holds when it has a store to itself and is indexed after each step.
fn alone(steps: &[Step<'_>]) -> Dump {
    alone_then(steps, false)
}

/// [`alone`], with the passes over the whole graph run after each index if asked.
fn alone_then(steps: &[Step<'_>], passes: bool) -> Dump {
    let dir = tempfile::tempdir().unwrap();
    for step in steps {
        step(dir.path());
        index_then(dir.path(), Scope::SOLE, passes);
    }
    let store = GraphStore::open_read_only(&graph_of(dir.path())).unwrap();
    numbered_clusters_aside(dump(&store, Scope::SOLE))
}

/// Which cluster gets which number is not the same from one run to the next, so the
/// number is taken out of every row that names a cluster: what is compared is how many
/// clusters there are and what is in each.
fn numbered_clusters_aside(mut dump: Dump) -> Dump {
    for (table, rows) in dump.iter_mut() {
        if !table.contains("Cluster") {
            continue;
        }
        for row in rows.iter_mut() {
            for name in ["cluster_", "Cluster "] {
                while let Some(at) = row.find(name) {
                    let digits = row[at + name.len()..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .count();
                    row.replace_range(at..at + name.len() + digits, "a cluster");
                }
            }
        }
        rows.sort();
    }
    dump
}

/// Two checkouts with one `.infigraph` between them: the second one's is a link to the
/// first one's, which is what a shared store looks like from a worktree.
struct Shared {
    _dir: tempfile::TempDir,
    main: PathBuf,
    branch: PathBuf,
}

impl Shared {
    fn new() -> Self {
        Self::with_branch(write_branch)
    }

    /// The second checkout starts out the same as the first, file for file.
    fn twins() -> Self {
        Self::with_branch(write_main)
    }

    fn with_branch(write_the_branch: fn(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let branch = dir.path().join("branch");
        write_main(&main);
        write_the_branch(&branch);
        std::fs::create_dir_all(main.join(".infigraph")).unwrap();
        std::os::unix::fs::symlink(main.join(".infigraph"), branch.join(".infigraph")).unwrap();
        Shared {
            _dir: dir,
            main,
            branch,
        }
    }

    fn store(&self) -> GraphStore {
        GraphStore::open(&graph_of(&self.main)).unwrap()
    }

    /// Registers both roots: the main checkout is view 0, the branch view 1.
    fn register(&self) {
        let store = self.store();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        assert_eq!(
            store
                .register_view(&conn, &lock, &self.main)
                .unwrap()
                .view_number(),
            0
        );
        assert_eq!(
            store
                .register_view(&conn, &lock, &self.branch)
                .unwrap()
                .view_number(),
            1
        );
    }

    fn copy_main_to_branch(&self) {
        let store = self.store();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store.copy_view(&conn, &lock, view(0), view(1)).unwrap();
    }

    fn assert_sound(&self, when: &str) {
        let store = self.store();
        let conn = store.connection().unwrap();
        for n in [0, 1] {
            assert_eq!(
                store.check_view_invariants(&conn, view(n)).unwrap(),
                Vec::<String>::new(),
                "view {n}, {when}"
            );
        }
        drop(conn);
        assert_eq!(held_by_no_view(&store), Vec::<String>::new(), "{when}");
    }
}

/// View `n` holds what a store of its own holds after `steps`.
fn assert_as_alone(shared: &Shared, n: u8, steps: &[Step<'_>], when: &str) {
    assert_holds(shared, n, &alone(steps), when);
}

fn assert_holds(shared: &Shared, n: u8, want: &Dump, when: &str) {
    let got = numbered_clusters_aside(dump(&shared.store(), view(n)));
    let diff = differences(want, &got);
    assert!(
        diff.is_empty(),
        "{when}: view {n} differs from a store of its own:\n  {}",
        diff.join("\n  ")
    );
    shared.assert_sound(when);
}

/// The second worktree starts with nothing and indexes its whole checkout: every file it
/// has in common with the first is already in the store.
#[test]
fn a_second_view_indexed_from_nothing_answers_as_a_private_index_does() {
    let shared = Shared::new();
    index_as(&shared.main, view(0));
    shared.register();

    index_as(&shared.branch, view(1));

    let when = "after the branch indexed from nothing";
    assert_as_alone(&shared, 0, &[&write_main], when);
    assert_as_alone(&shared, 1, &[&write_branch], when);
}

/// The second worktree starts as a copy of the first, as `worktree init` leaves it, and
/// indexes what differs: one file edited, one removed, one added.
#[test]
fn a_copied_view_that_indexes_its_differences_answers_as_a_private_index_does() {
    let shared = Shared::new();
    index_as(&shared.main, view(0));
    shared.register();
    shared.copy_main_to_branch();

    index_as(&shared.branch, view(1));

    let when = "after the branch indexed its differences";
    assert_as_alone(&shared, 0, &[&write_main], when);
    assert_as_alone(&shared, 1, &[&write_main, &write_branch], when);
}

#[test]
fn a_second_view_reaching_a_version_inserts_no_rows_for_it() {
    let shared = Shared::new();
    index_as(&shared.main, view(0));
    shared.register();
    let store = shared.store();
    let before = rows(
        &store,
        "MATCH (s:Symbol) WHERE s.file = 'app/base.py' RETURN s.vkey ORDER BY s.vkey",
    );
    assert!(!before.is_empty());
    drop(store);

    index_as(&shared.branch, view(1));

    let store = shared.store();
    assert_eq!(
        rows(
            &store,
            "MATCH (s:Symbol) WHERE s.file = 'app/base.py' RETURN s.vkey ORDER BY s.vkey"
        ),
        before,
        "the same file in both checkouts is one set of rows"
    );
    assert_eq!(
        rows(
            &store,
            "MATCH (s:Symbol) WHERE s.file = 'app/base.py' RETURN DISTINCT s.views"
        ),
        [["3"]]
    );
    // The edited file is two versions, one per view.
    assert_eq!(
        rows(
            &store,
            "MATCH (m:Module) WHERE m.file = 'app/helpers.py' RETURN m.views ORDER BY m.views"
        ),
        [["1"], ["2"]]
    );
}

const BASE_EDITED: &str =
    "class Base:\n    def run(self, n):\n        return n + 1\n\n    def pause(self):\n        return 0\n";

/// An edit in one worktree after both are indexed, then an edit back: the other worktree
/// answers the same throughout, and the two meet again on one version.
#[test]
fn an_edit_in_one_view_changes_no_answer_in_another() {
    let shared = Shared::new();
    index_as(&shared.main, view(0));
    shared.register();
    shared.copy_main_to_branch();
    index_as(&shared.branch, view(1));
    let original = std::fs::read_to_string(shared.branch.join("app/base.py")).unwrap();
    let edit = |root: &Path| write(root, "app/base.py", BASE_EDITED);
    let edit_back = |root: &Path| write(root, "app/base.py", &original);

    // The branch edits a file both views hold.
    edit(&shared.branch);
    index_as(&shared.branch, view(1));
    let when = "after the branch edited a file both held";
    assert_as_alone(&shared, 0, &[&write_main], when);
    assert_as_alone(&shared, 1, &[&write_main, &write_branch, &edit], when);
    assert_eq!(
        rows(
            &shared.store(),
            "MATCH (m:Module) WHERE m.file = 'app/base.py' RETURN m.views ORDER BY m.views"
        ),
        [["1"], ["2"]],
        "two versions, one each"
    );

    // And puts it back: it reaches the version the main checkout still holds.
    edit_back(&shared.branch);
    index_as(&shared.branch, view(1));
    let when = "after the branch put the file back";
    assert_as_alone(&shared, 0, &[&write_main], when);
    assert_as_alone(
        &shared,
        1,
        &[&write_main, &write_branch, &edit, &edit_back],
        when,
    );
    assert_eq!(
        rows(
            &shared.store(),
            "MATCH (m:Module) WHERE m.file = 'app/base.py' RETURN m.views"
        ),
        [["3"]],
        "one version again, held by both"
    );
}

#[test]
fn removing_a_file_another_view_holds_keeps_its_rows() {
    let shared = Shared::new();
    index_as(&shared.main, view(0));
    shared.register();
    shared.copy_main_to_branch();
    let main_before = dump(&shared.store(), view(0));

    // The branch has no `util.py`; indexing it removes the file from view 1 alone.
    index_as(&shared.branch, view(1));

    assert_eq!(
        differences(&main_before, &dump(&shared.store(), view(0))),
        Vec::<String>::new()
    );
    assert_eq!(
        rows(
            &shared.store(),
            "MATCH (m:Module) WHERE m.file = 'app/util.py' RETURN m.views"
        ),
        [["1"]]
    );
    shared.assert_sound("after the branch dropped a file");
}

/// The passes that replace a whole table's worth of a view's edges (taint flows, resolved
/// targets, test edges, similarity, service calls) run in one worktree while it still has
/// every file in common with the other, so every edge they replace is one both views
/// hold. Then the worktree diverges and runs them again.
#[test]
fn the_passes_over_the_whole_graph_leave_another_views_edges_alone() {
    let shared = Shared::twins();
    index_then(&shared.main, view(0), true);
    shared.register();
    shared.copy_main_to_branch();
    let main_alone = alone_then(&[&write_main], true);
    assert_holds(&shared, 0, &main_alone, "before the branch ran anything");
    assert_holds(&shared, 1, &main_alone, "before the branch ran anything");

    // Nothing differs yet: the index writes nothing, and the passes replace edges that
    // are the main checkout's too.
    index_then(&shared.branch, view(1), true);
    let when = "after the branch ran its passes on the same files";
    assert_holds(&shared, 0, &main_alone, when);
    assert_holds(&shared, 1, &alone_then(&[&write_main, &|_| ()], true), when);

    write_branch(&shared.branch);
    index_then(&shared.branch, view(1), true);
    let when = "after the branch diverged and ran its passes again";
    assert_holds(&shared, 0, &main_alone, when);
    assert_holds(
        &shared,
        1,
        &alone_then(&[&write_main, &|_| (), &write_branch], true),
        when,
    );
}

/// Tables whose rows each view writes for itself, so two views of the same files hold a
/// row or an edge each: the rows a view computes, the edges at them, and the test edges
/// each view derives.
fn kept_per_view(table: &str) -> bool {
    [
        "ExternalRef",
        "Cluster",
        "Concern",
        "ConfigBinding",
        "Dependency",
        "TESTED_BY",
    ]
    .iter()
    .any(|own| table.contains(own))
}

/// Three checkouts of the same files in one store: every row a file version owns is
/// there once, with all three views on it, and so is every edge between such rows. The
/// store holds what one checkout's store holds, not three times that.
#[test]
fn views_of_the_same_files_hold_one_set_of_rows_and_edges() {
    let alone_dir = tempfile::tempdir().unwrap();
    write_main(alone_dir.path());
    index_as(alone_dir.path(), Scope::SOLE);
    let alone = everything(&GraphStore::open_read_only(&graph_of(alone_dir.path())).unwrap());

    let shared = Shared::twins();
    let third = shared.main.parent().unwrap().join("third");
    write_main(&third);
    std::os::unix::fs::symlink(shared.main.join(".infigraph"), third.join(".infigraph")).unwrap();
    index_as(&shared.main, view(0));
    shared.register();
    {
        let store = shared.store();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        assert_eq!(
            store
                .register_view(&conn, &lock, &third)
                .unwrap()
                .view_number(),
            2
        );
    }
    index_as(&shared.branch, view(1));
    index_as(&third, view(2));

    let all = everything(&shared.store());
    let mut compared = 0;
    for (table, rows) in &all {
        if kept_per_view(table) {
            continue;
        }
        let one = alone.get(table).map_or(0, Vec::len);
        assert_eq!(
            rows.len(),
            one,
            "{table}: the store of three views holds {} and a store of one holds {one}",
            rows.len()
        );
        let apart: Vec<&String> = rows.iter().filter(|row| !row.ends_with(" | 7")).collect();
        assert!(
            apart.is_empty(),
            "{table}: not held by all three views: {apart:?}"
        );
        compared += rows.len();
    }
    assert!(
        compared > 20,
        "the comparison should cover the graph: {compared} rows"
    );
    for n in 0..3 {
        assert_as_alone(&shared, n, &[&write_main], "three views of the same files");
    }
}

/// One view resolves the calls of a file again, with nothing changed. The edges it
/// clears first are the other view's too.
#[test]
fn resolving_a_file_again_in_one_view_keeps_the_other_views_calls() {
    use infigraph_core::graph::{GraphBackend, KuzuBackend};

    let file = "app/service.py";
    let resolve_again = |root: &Path, scope: Scope| {
        let source = std::fs::read(root.join(file)).unwrap();
        let registry = infigraph_languages::bundled_registry().unwrap();
        let pack = registry.for_extension(".py").unwrap();
        let extraction = infigraph_core::extract::extract_file(file, &source, pack).unwrap();
        let backend = KuzuBackend::open_in_view(&graph_of(root), scope).unwrap();
        backend
            .re_resolve_for_files(&[file.to_string()], &[extraction], None)
            .unwrap();
    };
    let alone_dir = tempfile::tempdir().unwrap();
    write_main(alone_dir.path());
    index_as(alone_dir.path(), Scope::SOLE);
    let before = numbered_clusters_aside(dump(
        &GraphStore::open_read_only(&graph_of(alone_dir.path())).unwrap(),
        Scope::SOLE,
    ));
    resolve_again(alone_dir.path(), Scope::SOLE);
    let after = numbered_clusters_aside(dump(
        &GraphStore::open_read_only(&graph_of(alone_dir.path())).unwrap(),
        Scope::SOLE,
    ));

    let shared = Shared::twins();
    index_as(&shared.main, view(0));
    shared.register();
    index_as(&shared.branch, view(1));
    assert!(
        !rows(
            &shared.store(),
            "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE a.file = 'app/service.py' AND r.views = 3 RETURN a.id"
        )
        .is_empty(),
        "the file's calls should be edges both views hold"
    );

    // The branch's root is a link to the main checkout's store.
    resolve_again(&shared.main, view(1));

    assert_holds(&shared, 0, &before, "the view that resolved nothing");
    assert_holds(&shared, 1, &after, "the view that resolved the file again");
}
