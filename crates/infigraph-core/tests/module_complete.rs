//! A write that was cut off leaves no file version the next index trusts.
//!
//! A bulk load commits each of its tables on its own, `Module` first, and `Module` is
//! where an index reads which content the graph holds of a file. So a load that dies part
//! way leaves rows that say "this content is indexed" beside missing symbols and edges.
//! `Module.complete` is set by a write's last statement, and a version without it is not
//! trusted: it is removed, whoever holds it, and written again.
//!
//! The writes are cut off for real: the test runs itself again as a child that indexes
//! with `TEST_CUT_WRITE_ENV` set, and the child aborts inside the write, or its write
//! returns an error there.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};

use common::view_dump::{differences, dump, held_by_no_view, rows, run};
use infigraph_core::graph::complete::TEST_CUT_WRITE_ENV;
use infigraph_core::graph::{names, GraphStore, Scope};
use infigraph_core::CodeIndex;

type Dump = BTreeMap<String, Vec<String>>;

const HELPER_ROOT_ENV: &str = "MODULE_COMPLETE_HELPER_ROOT";
const HELPER_VIEW_ENV: &str = "MODULE_COMPLETE_HELPER_VIEW";
const HELPER_FILE_ENV: &str = "MODULE_COMPLETE_HELPER_FILE";

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A small project: imports, calls across files, a class, and a file with branches and a
/// loop, so that every table a file version owns has rows.
fn write_project(root: &Path) {
    write(
        root,
        "app/base.py",
        "class Base:\n    def run(self, n):\n        return n\n",
    );
    write(
        root,
        "app/helpers.py",
        "def double(n):\n    return n * 2\n\n\ndef triple(n):\n    return double(n) + n\n",
    );
    write(
        root,
        "app/service.py",
        "from app.base import Base\nfrom app import helpers\n\n\nclass Service(Base):\n    def run(self, n):\n        return helpers.double(n)\n",
    );
    write(
        root,
        "app/flow.py",
        "from app import helpers\n\n\ndef pick(n):\n    if n > 1:\n        return helpers.triple(n)\n    for i in range(n):\n        n += i\n    return n\n",
    );
    write(root, "app/__init__.py", "");
}

/// [`write_project`] and `more` further files, each calling the one before it: enough
/// files that an index of all of them is a bulk load even when the graph holds rows.
fn write_large_project(root: &Path, more: usize) {
    write_project(root);
    for i in 0..more {
        let before = if i == 0 {
            "from app import helpers\n\n\ndef step0(n):\n    if n:\n        return helpers.double(n)\n    return 0\n".to_string()
        } else {
            format!(
                "from app.gen import m{p}\n\n\ndef step{i}(n):\n    if n > {i}:\n        return m{p}.step{p}(n)\n    return n\n",
                p = i - 1
            )
        };
        write(root, &format!("app/gen/m{i}.py"), &before);
    }
    write(root, "app/gen/__init__.py", "");
}

fn graph_of(root: &Path) -> PathBuf {
    root.join(".infigraph").join(names::STEM)
}

fn open_as(root: &Path, scope: Scope) -> CodeIndex {
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(root, registry).unwrap();
    index.init_kuzu_in_view(scope).unwrap();
    index
}

fn index_as(root: &Path, scope: Scope) {
    open_as(root, scope).index().unwrap();
}

/// Write one file of the checkout the way a single-file edit is written.
fn index_one_file(root: &Path, rel: &str) {
    open_as(root, Scope::SOLE)
        .index_file(Path::new(rel))
        .unwrap();
}

/// Not a test on its own: the child the tests run. It indexes the checkout its parent
/// names, or the one file of it its parent names, with the hook its parent set: it dies
/// inside the write, or the write fails and it ends as any process does.
#[test]
fn index_helper() {
    let Some(root) = std::env::var_os(HELPER_ROOT_ENV) else {
        return;
    };
    let number: u8 = std::env::var(HELPER_VIEW_ENV).unwrap().parse().unwrap();
    let index = open_as(Path::new(&root), view(number));
    let written = match std::env::var(HELPER_FILE_ENV) {
        Ok(rel) => index.index_file(Path::new(&rel)),
        Err(_) => index.index().map(|_| ()),
    };
    let error = written.expect_err("the hook cuts this write off");
    assert!(
        format!("{error:#}").contains(TEST_CUT_WRITE_ENV),
        "the write failed for another reason: {error:#}"
    );
}

/// Run the helper so that its write is cut off at `point`: an index of `root` as view
/// `number`, or a write of the one file `only`. The helper dies there, or, where `point`
/// ends in ` error`, its write fails there and the helper ends in the ordinary way.
fn cut_off(root: &Path, number: u8, only: Option<&str>, point: &str) {
    let trigger = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(trigger.path(), point).unwrap();
    let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
    helper
        .args(["--exact", "index_helper", "--nocapture", "--test-threads=1"])
        .env(HELPER_ROOT_ENV, root)
        .env(HELPER_VIEW_ENV, number.to_string())
        .env(TEST_CUT_WRITE_ENV, trigger.path())
        .env_remove(HELPER_FILE_ENV)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(rel) = only {
        helper.env(HELPER_FILE_ENV, rel);
    }
    let status = helper.status().unwrap();
    if point.ends_with(" error") {
        assert!(
            status.success(),
            "the helper's write must fail at `{point}` and nothing else, got {status:?}"
        );
    } else {
        assert_eq!(
            status.signal(),
            Some(libc::SIGABRT),
            "the helper must die inside the write at `{point}`, got {status:?}"
        );
    }
}

/// Index `root` as view `number` in a process that dies when its bulk load reaches
/// `point`.
fn index_cut_off(root: &Path, number: u8, point: &str) {
    cut_off(root, number, None, point);
}

/// The files of the store at `root` whose content its one view does not trust.
fn untrusted(root: &Path) -> Vec<String> {
    let store = GraphStore::open(&graph_of(root)).unwrap();
    let mut files: Vec<String> = store
        .get_file_hashes(Scope::SOLE)
        .unwrap()
        .into_iter()
        .filter(|(_, hash)| hash.is_empty())
        .map(|(file, _)| file)
        .collect();
    files.sort();
    files
}

fn number(store: &GraphStore, cypher: &str) -> i64 {
    rows(store, cypher)[0][0].parse().unwrap()
}

/// The graph holds a row for every file, and trusts the content of none.
fn assert_nothing_is_trusted(root: &Path, files: usize, when: &str) {
    let store = GraphStore::open(&graph_of(root)).unwrap();
    let hashes = store.get_file_hashes(Scope::SOLE).unwrap();
    assert_eq!(hashes.len(), files, "{when}: {hashes:?}");
    let trusted: Vec<_> = hashes.iter().filter(|(_, hash)| !hash.is_empty()).collect();
    assert!(
        trusted.is_empty(),
        "{when}: a half-written version is trusted: {trusted:?}"
    );
}

/// What the one view of the store at `root` holds, after checking that the store is
/// sound: no version is left half written, no row at no view.
fn sound_dump(root: &Path, when: &str) -> Dump {
    let store = GraphStore::open(&graph_of(root)).unwrap();
    assert_eq!(
        number(
            &store,
            "MATCH (m:Module) WHERE m.complete = false RETURN count(m)"
        ),
        0,
        "{when}: a version is still marked as not whole"
    );
    assert_eq!(held_by_no_view(&store), Vec::<String>::new(), "{when}");
    dump(&store, Scope::SOLE)
}

/// One change to a checkout.
type Step<'a> = &'a dyn Fn(&Path);

/// A checkout whose first index died at `point`, then changed by `then` and indexed.
fn cut_off_then(point: &str, then: Step<'_>) -> Dump {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    index_cut_off(dir.path(), 0, point);
    assert_nothing_is_trusted(dir.path(), 5, point);
    then(dir.path());
    index_as(dir.path(), Scope::SOLE);
    sound_dump(dir.path(), point)
}

/// The same checkout whose first index ran to its end, and whose versions were then
/// marked as not whole: every row of them is there, and none may be trusted. Then changed
/// by `then` and indexed. It goes through the writes [`cut_off_then`] goes through, with
/// whole versions where that one has halves, so the two must end the same.
fn whole_but_untrusted_then(then: Step<'_>) -> Dump {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    index_as(dir.path(), Scope::SOLE);
    {
        let store = GraphStore::open(&graph_of(dir.path())).unwrap();
        run(&store, "MATCH (m:Module) SET m.complete = false");
    }
    assert_nothing_is_trusted(dir.path(), 5, "marked by hand");
    then(dir.path());
    index_as(dir.path(), Scope::SOLE);
    sound_dump(dir.path(), "marked by hand")
}

fn assert_same(want: &Dump, got: &Dump, when: &str) {
    let diff = differences(want, got);
    assert!(
        diff.is_empty(),
        "{when}: the store differs from one whose load was never cut off:\n  {}",
        diff.join("\n  ")
    );
    assert!(
        [
            "Symbol",
            "Statement",
            "Symbol-CALLS->Symbol",
            "Symbol-HAS_STATEMENT->Statement"
        ]
        .iter()
        .all(|table| !want[*table].is_empty()),
        "the fixture must have rows in the tables a cut-off load leaves short"
    );
}

fn nothing(_: &Path) {}

#[test]
fn a_crash_between_the_loads_and_the_last_transaction_leaves_no_trusted_half_version() {
    let want = whole_but_untrusted_then(&nothing);
    let got = cut_off_then("loads", &nothing);
    assert_same(&want, &got, "cut off after the last load");
}

#[test]
fn a_load_cut_off_after_its_first_table_is_written_again_whole() {
    let want = whole_but_untrusted_then(&nothing);
    let got = cut_off_then("modules", &nothing);
    assert_same(&want, &got, "cut off after the first load");
}

#[test]
fn a_load_cut_off_before_its_edges_is_written_again_whole() {
    let want = whole_but_untrusted_then(&nothing);
    let got = cut_off_then("nodes", &nothing);
    assert_same(&want, &got, "cut off before the edges");
}

#[test]
fn a_file_edited_after_the_cut_off_load_leaves_no_row_of_its_half_version() {
    let edit = |root: &Path| {
        write(
            root,
            "app/flow.py",
            "def pick(n):\n    while n > 3:\n        n -= 1\n    return n\n",
        )
    };
    let want = whole_but_untrusted_then(&edit);
    let got = cut_off_then("nodes", &edit);
    assert_same(&want, &got, "edited after the cut-off load");
}

#[test]
fn a_file_removed_after_the_cut_off_load_leaves_no_row_of_its_half_version() {
    let remove = |root: &Path| std::fs::remove_file(root.join("app/flow.py")).unwrap();
    let want = whole_but_untrusted_then(&remove);
    let got = cut_off_then("nodes", &remove);
    assert!(
        !got["Module"].iter().any(|row| row.contains("flow.py")),
        "{:?}",
        got["Module"]
    );
    let diff = differences(&want, &got);
    assert!(diff.is_empty(), "{}", diff.join("\n  "));
}

/// With more files than a batch may hold and still be written file by file, the index
/// after the cut-off one is a bulk load too, behind a delete of what is there. It must
/// leave exactly what one bulk load that ran to its end leaves.
#[test]
fn a_large_load_cut_off_between_its_tables_is_loaded_again_whole() {
    const MORE: usize = 120;
    let clean = {
        let dir = tempfile::tempdir().unwrap();
        write_large_project(dir.path(), MORE);
        index_as(dir.path(), Scope::SOLE);
        sound_dump(dir.path(), "never cut off")
    };
    for point in ["modules", "nodes", "loads"] {
        let dir = tempfile::tempdir().unwrap();
        write_large_project(dir.path(), MORE);
        index_cut_off(dir.path(), 0, point);
        assert_nothing_is_trusted(dir.path(), MORE + 6, point);
        index_as(dir.path(), Scope::SOLE);
        let got = sound_dump(dir.path(), point);
        assert_same(&clean, &got, point);
    }
}

/// Two checkouts of the same files with one `.infigraph` between them.
struct Shared {
    _dir: tempfile::TempDir,
    main: PathBuf,
    branch: PathBuf,
}

impl Shared {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let branch = dir.path().join("branch");
        write_project(&main);
        write_project(&branch);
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

    /// The main checkout is view 0, the branch view 1.
    fn register(&self) {
        let store = self.store();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        for (root, number) in [(&self.main, 0), (&self.branch, 1)] {
            assert_eq!(
                store
                    .register_view(&conn, &lock, root)
                    .unwrap()
                    .view_number(),
                number
            );
        }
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
        assert_eq!(
            number(
                &store,
                "MATCH (m:Module) WHERE m.complete = false RETURN count(m)"
            ),
            0,
            "{when}"
        );
    }

    fn assert_holds(&self, n: u8, want: &Dump, when: &str) {
        let got = dump(&self.store(), view(n));
        let diff = differences(want, &got);
        assert!(
            diff.is_empty(),
            "{when}: view {n} differs from a store of its own:\n  {}",
            diff.join("\n  ")
        );
    }
}

fn generation(store: &GraphStore, n: u8) -> i64 {
    number(
        store,
        &format!("MATCH (v:View {{number: {n}}}) RETURN v.ast_generation"),
    )
}

#[test]
fn a_version_left_incomplete_is_written_again_by_the_next_view() {
    halves_meet_a_second_view(false);
}

/// The second view is made as a copy of the first, so both hold the halves.
#[test]
fn a_version_two_views_hold_incomplete_is_written_again_by_the_first_to_index() {
    halves_meet_a_second_view(true);
}

fn halves_meet_a_second_view(copied: bool) {
    let alone = {
        let dir = tempfile::tempdir().unwrap();
        write_project(dir.path());
        index_as(dir.path(), Scope::SOLE);
        sound_dump(dir.path(), "a store of its own")
    };
    // What the second view must end with. A view that starts from nothing is written as
    // a first index is. A view that starts as a copy of the halves is written as a store
    // of its own that holds untrusted versions is, which is file by file (and a write
    // file by file ties no import to the file it names, so the two differ by that).
    let second = if copied {
        whole_but_untrusted_then(&nothing)
    } else {
        alone.clone()
    };

    // The first checkout's index dies with every node row loaded and no edge.
    let shared = Shared::new();
    index_cut_off(&shared.main, 0, "nodes");
    shared.register();
    if copied {
        let store = shared.store();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store.copy_view(&conn, &lock, view(0), view(1)).unwrap();
        drop(conn);
        assert_eq!(
            number(
                &store,
                "MATCH (m:Module) WHERE (m.views & 2) <> 0 RETURN count(m)"
            ),
            5,
            "the copy holds the first view's versions"
        );
    }
    let before = generation(&shared.store(), 0);

    // The second checkout holds the same files. It must not take the halves: it writes
    // every version again, and ends with what a store of its own would hold.
    index_as(&shared.branch, view(1));
    shared.assert_sound("the second view indexed over the first one's halves");
    shared.assert_holds(
        1,
        &second,
        "the second view indexed over the first one's halves",
    );
    let store = shared.store();
    assert_eq!(
        number(
            &store,
            "MATCH (m:Module) WHERE (m.views & 1) <> 0 RETURN count(m)"
        ),
        0,
        "the first view still holds versions it never finished writing"
    );
    assert!(
        generation(&store, 0) > before,
        "the first view lost rows and was not told"
    );
    let symbols = number(&store, "MATCH (s:Symbol) RETURN count(s)");
    drop(store);

    // The first checkout's next index finds the versions whole and takes them.
    index_as(&shared.main, view(0));
    shared.assert_sound("the first view indexed again");
    shared.assert_holds(0, &alone, "the first view indexed again");
    shared.assert_holds(1, &second, "the first view indexed again");
    assert_eq!(
        number(&shared.store(), "MATCH (s:Symbol) RETURN count(s)"),
        symbols,
        "the first view wrote rows for versions that were there, whole"
    );
}

#[test]
fn a_graph_from_before_the_flag_counts_the_versions_it_holds_as_whole() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    index_as(dir.path(), Scope::SOLE);
    let graph = graph_of(dir.path());
    let written = GraphStore::open(&graph)
        .unwrap()
        .get_file_hashes(Scope::SOLE)
        .unwrap();
    assert!(written.values().all(|hash| !hash.is_empty()), "{written:?}");

    // The graph as the build before the flag left it.
    {
        let store = GraphStore::open(&graph).unwrap();
        run(&store, "ALTER TABLE Module DROP complete");
        run(&store, "MATCH (g:GraphMeta) SET g.schema_version = 4");
    }

    // A reader gets to it before any writer of this build has: it reads what is there.
    {
        let reader = GraphStore::open_read_only(&graph).unwrap();
        assert_eq!(reader.get_file_hashes(Scope::SOLE).unwrap(), written);
    }

    // A writer's open adds the flag, and every version the graph held counts as whole.
    let store = GraphStore::open(&graph).unwrap();
    assert_eq!(store.get_file_hashes(Scope::SOLE).unwrap(), written);
    assert_eq!(
        number(
            &store,
            "MATCH (m:Module) WHERE m.complete = false RETURN count(m)"
        ),
        0
    );
}

/// A half-written version of a file in one view, and a whole version of the same file,
/// with other content, in another: removing the half takes nothing of the whole one.
#[test]
fn removing_a_half_takes_nothing_from_another_views_version_of_the_same_file() {
    let shared = Shared::new();
    write(
        &shared.branch,
        "app/flow.py",
        "def pick(n):\n    while n > 3:\n        n -= 1\n    return n\n",
    );
    shared.register();
    index_as(&shared.main, view(0));
    index_as(&shared.branch, view(1));
    shared.assert_sound("both views indexed");
    let main_alone = dump(&shared.store(), view(0));
    let branch_before = dump(&shared.store(), view(1));
    assert!(
        branch_before["Statement"].len() != main_alone["Statement"].len(),
        "the two versions of flow.py must differ in what they hold"
    );

    // The first view's version of flow.py is whole; say it is not.
    {
        let store = shared.store();
        run(
            &store,
            "MATCH (m:Module) WHERE m.file = 'app/flow.py' AND (m.views & 1) <> 0 \
             SET m.complete = false",
        );
        assert_eq!(
            number(
                &store,
                "MATCH (m:Module) WHERE m.complete = false RETURN count(m)"
            ),
            1
        );
    }
    index_as(&shared.main, view(0));
    shared.assert_sound("the first view wrote its version of flow.py again");
    shared.assert_holds(1, &branch_before, "the first view wrote its flow.py again");
    shared.assert_holds(0, &main_alone, "the first view wrote its flow.py again");
}

/// Files outside a batch call into the files of the batch. A bulk write deletes the
/// batch's rows, and those calls with them, in one commit and writes the calls back in
/// its last one. Cut off in between, the callers are left without their calls, though
/// nothing about their own content changed: they must be written again too.
#[test]
fn files_that_call_into_a_cut_off_batch_are_written_again_too() {
    const MORE: usize = 120;
    let caller = "from app.gen import m5\nfrom app.gen import m6\n\n\ndef go(n):\n    return m5.step5(n) + m6.step6(n)\n";
    let edit = |root: &Path| {
        for i in 0..MORE {
            let path = root.join(format!("app/gen/m{i}.py"));
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&format!("\n\ndef extra{i}():\n    return {i}\n"));
            std::fs::write(path, text).unwrap();
        }
    };
    let calls_of_the_caller = |dump: &Dump| -> Vec<String> {
        dump["Symbol-CALLS->Symbol"]
            .iter()
            .filter(|row| row.starts_with("app/caller.py::go"))
            .cloned()
            .collect()
    };

    // Never cut off: index, edit every generated file, index.
    let want = {
        let dir = tempfile::tempdir().unwrap();
        write_large_project(dir.path(), MORE);
        write(dir.path(), "app/caller.py", caller);
        index_as(dir.path(), Scope::SOLE);
        edit(dir.path());
        index_as(dir.path(), Scope::SOLE);
        sound_dump(dir.path(), "never cut off")
    };
    assert_eq!(calls_of_the_caller(&want).len(), 2, "{want:?}");

    let dir = tempfile::tempdir().unwrap();
    write_large_project(dir.path(), MORE);
    write(dir.path(), "app/caller.py", caller);
    index_as(dir.path(), Scope::SOLE);
    edit(dir.path());
    index_cut_off(dir.path(), 0, "nodes");
    let untrusted = untrusted(dir.path());
    assert_eq!(untrusted.len(), MORE + 1, "{untrusted:?}");
    assert!(
        untrusted.contains(&"app/caller.py".to_string()),
        "the file whose calls the cut-off write took away is still trusted: {untrusted:?}"
    );
    index_as(dir.path(), Scope::SOLE);
    let got = sound_dump(
        dir.path(),
        "cut off between the delete and the last transaction",
    );
    assert_eq!(calls_of_the_caller(&got), calls_of_the_caller(&want));
    // The caller was written again, and a bulk write ties a file's imports to the files
    // it names, which an index that leaves the caller alone does not put back once the
    // imported files are rewritten. So the recovered store has the caller's two import
    // edges and the other has not; everything else is the same.
    let imports = "Module-IMPORTS->Module";
    let (mut want, mut got) = (want, got);
    let of_caller = |rows: &mut Vec<String>| rows.retain(|row| !row.starts_with("app/caller.py"));
    of_caller(want.get_mut(imports).unwrap());
    of_caller(got.get_mut(imports).unwrap());
    let diff = differences(&want, &got);
    assert!(diff.is_empty(), "{}", diff.join("\n  "));
}

/// The write of one file is not one transaction on a store of one view. A statement
/// that is refused after the version's rows leaves the file, and the files that call
/// into it, untrusted. (A death there leaves the writer's log behind, and a graph with
/// a dead writer's log is refused and rebuilt, so it is the error that leaves a half.)
#[test]
fn a_single_file_write_that_fails_part_way_is_written_again_whole() {
    let edit = |root: &Path| {
        write(
            root,
            "app/helpers.py",
            "def double(n):\n    return n + n\n\n\ndef triple(n):\n    return double(n) + n\n",
        )
    };
    let short = ["app/flow.py", "app/helpers.py", "app/service.py"];

    // Never cut off, with the same three files written again by the index.
    let want = {
        let dir = tempfile::tempdir().unwrap();
        write_project(dir.path());
        index_as(dir.path(), Scope::SOLE);
        edit(dir.path());
        {
            let store = GraphStore::open(&graph_of(dir.path())).unwrap();
            run(
                &store,
                "MATCH (m:Module) WHERE m.file IN ['app/flow.py', 'app/helpers.py', \
                 'app/service.py'] SET m.complete = false",
            );
        }
        index_as(dir.path(), Scope::SOLE);
        sound_dump(dir.path(), "never cut off")
    };

    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    index_as(dir.path(), Scope::SOLE);
    edit(dir.path());
    cut_off(dir.path(), 0, Some("app/helpers.py"), "rows error");
    assert_eq!(
        untrusted(dir.path()),
        short,
        "the file being written, and the two files that call into it"
    );
    index_as(dir.path(), Scope::SOLE);
    let got = sound_dump(dir.path(), "one file's write failed after its rows");
    assert_same(&want, &got, "one file's write failed after its rows");
}

#[test]
fn a_single_file_write_that_ends_leaves_every_file_trusted() {
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    index_as(dir.path(), Scope::SOLE);
    write(
        dir.path(),
        "app/helpers.py",
        "def double(n):\n    return n + n\n\n\ndef triple(n):\n    return double(n) + n\n",
    );
    let before = {
        let store = GraphStore::open(&graph_of(dir.path())).unwrap();
        number(&store, "MATCH (v:View {number: 0}) RETURN v.ast_generation")
    };
    index_one_file(dir.path(), "app/helpers.py");
    assert_eq!(untrusted(dir.path()), Vec::<String>::new());
    let got = sound_dump(dir.path(), "one file written");
    assert!(
        got["Symbol-CALLS->Symbol"]
            .iter()
            .any(|row| row.starts_with("app/service.py") && row.contains("app/helpers.py::double")),
        "the calls into the rewritten file are back: {:?}",
        got["Symbol-CALLS->Symbol"]
    );
    let store = GraphStore::open(&graph_of(dir.path())).unwrap();
    assert_eq!(
        number(&store, "MATCH (v:View {number: 0}) RETURN v.ast_generation"),
        before + 1
    );
}

/// A bulk load that returns an error between its tables leaves what a death there
/// leaves, in a process that goes on.
#[test]
fn a_load_that_fails_before_its_edges_is_written_again_whole() {
    let want = whole_but_untrusted_then(&nothing);
    let got = cut_off_then("nodes error", &nothing);
    assert_same(&want, &got, "failed before the edges");
}
