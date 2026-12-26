//! A file's `IMPORTS` edges point at the modules it imports. They are written
//! with the importing file. When an imported file is edited, its `Module` row
//! is deleted and written again, and the edges that pointed at it went with
//! the old row: the importing file had not changed, so nothing wrote them
//! back until the next full index. An edit of a file must leave every edge
//! that other files hold on it.

use std::path::Path;

use infigraph_core::CodeIndex;
use infigraph_languages::bundled_registry;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// `app/main.py` and `app/report.py` import `app/helpers.py`; `app/main.py`
/// also imports `app/report.py`.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "app/__init__.py", "");
    write(root, "app/helpers.py", "def double(n):\n    return n * 2\n");
    write(
        root,
        "app/report.py",
        "from app.helpers import double\n\n\ndef total(n):\n    return double(n) + 1\n",
    );
    write(
        root,
        "app/main.py",
        "from app.helpers import double\nfrom app.report import total\n\n\ndef run(n):\n    return double(n) + total(n)\n",
    );
    dir
}

fn open(root: &Path) -> CodeIndex {
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    let mut index = CodeIndex::open(root, bundled_registry().unwrap()).unwrap();
    index.init().unwrap();
    index
}

/// Every `IMPORTS` edge, sorted. A list and not a set: the table has no key, so
/// an edge written twice is two rows, and a set would hide the second.
fn imports(root: &Path) -> Vec<String> {
    let index = open(root);
    let rows = index
        .backend()
        .unwrap()
        .raw_query("MATCH (a:Module)-[r:IMPORTS]->(b:Module) RETURN a.id, b.id")
        .unwrap();
    let mut edges: Vec<String> = rows
        .into_iter()
        .map(|row| format!("{} -> {}", row[0], row[1]))
        .collect();
    edges.sort();
    edges
}

fn has(edges: &[String], edge: &str) -> bool {
    edges.iter().any(|e| e == edge)
}

fn imports_after_a_full_index(root: &Path) -> Vec<String> {
    open(root).index().unwrap();
    let all = imports(root);
    assert!(
        has(&all, "app/main.py -> app/helpers.py")
            && has(&all, "app/report.py -> app/helpers.py")
            && has(&all, "app/main.py -> app/report.py"),
        "the fixture's imports are in the graph after a full index: {all:?}"
    );
    all
}

const EDITED_HELPERS: &str =
    "def double(n):\n    return n + n\n\n\ndef half(n):\n    return n / 2\n";

#[test]
fn an_edited_file_keeps_the_imports_that_point_at_it() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    write(dir.path(), "app/helpers.py", EDITED_HELPERS);
    open(dir.path()).index().unwrap();

    assert_eq!(imports(dir.path()), before);
}

#[test]
fn a_file_written_alone_keeps_the_imports_that_point_at_it() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    write(dir.path(), "app/helpers.py", EDITED_HELPERS);
    open(dir.path())
        .index_file(Path::new("app/helpers.py"))
        .unwrap();

    assert_eq!(imports(dir.path()), before);
}

#[test]
fn two_files_edited_together_keep_the_imports_between_and_into_them() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    write(dir.path(), "app/helpers.py", EDITED_HELPERS);
    write(
        dir.path(),
        "app/report.py",
        "from app.helpers import double\n\n\ndef total(n):\n    return double(n) + 2\n",
    );
    open(dir.path()).index().unwrap();

    assert_eq!(imports(dir.path()), before);
}

#[test]
fn a_removed_file_takes_the_imports_that_pointed_at_it() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    std::fs::remove_file(dir.path().join("app/report.py")).unwrap();
    open(dir.path()).index().unwrap();

    let expected: Vec<String> = before
        .into_iter()
        .filter(|edge| !edge.contains("app/report.py"))
        .collect();
    assert_eq!(imports(dir.path()), expected);
}

#[test]
fn an_edit_that_drops_an_import_drops_its_edge_and_keeps_the_rest() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    // `main.py` no longer imports `report`.
    write(
        dir.path(),
        "app/main.py",
        "from app.helpers import double\n\n\ndef run(n):\n    return double(n)\n",
    );
    open(dir.path()).index().unwrap();

    let expected: Vec<String> = before
        .into_iter()
        .filter(|edge| edge != "app/main.py -> app/report.py")
        .collect();
    assert_eq!(imports(dir.path()), expected);
}

/// The imports a full index of the tree at `root` finds, in a graph of its own.
fn imports_of_a_fresh_index(root: &Path) -> Vec<String> {
    let fresh = tempfile::tempdir().unwrap();
    copy_sources(root, fresh.path());
    imports_after_a_full_index_of(fresh.path())
}

fn imports_after_a_full_index_of(root: &Path) -> Vec<String> {
    open(root).index().unwrap();
    imports(root)
}

fn copy_sources(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == ".infigraph" {
            continue;
        }
        let dest = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_sources(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn a_file_added_by_an_edit_gets_its_imports() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    write(
        dir.path(),
        "app/extra.py",
        "from app.helpers import double\n\n\ndef extra(n):\n    return double(n)\n",
    );
    open(dir.path()).index().unwrap();

    let mut expected = before;
    expected.push("app/extra.py -> app/helpers.py".to_string());
    expected.sort();
    assert_eq!(imports(dir.path()), expected);
    assert_eq!(imports(dir.path()), imports_of_a_fresh_index(dir.path()));
}

#[test]
fn an_import_that_two_files_could_answer_gets_no_edge_on_an_edit_either() {
    let dir = project();
    write(dir.path(), "lib/helpers.py", "def other():\n    return 0\n");
    // A bare name says nothing about which `helpers` is meant.
    write(
        dir.path(),
        "app/bare.py",
        "import helpers\n\n\ndef bare():\n    return 1\n",
    );
    let before = imports_after_a_full_index_of(dir.path());
    assert!(
        !before.iter().any(|edge| edge.starts_with("app/bare.py")),
        "{before:?}"
    );

    write(
        dir.path(),
        "app/bare.py",
        "import helpers\n\n\ndef bare():\n    return 2\n",
    );
    write(dir.path(), "app/helpers.py", EDITED_HELPERS);
    open(dir.path()).index().unwrap();

    assert_eq!(imports(dir.path()), before);
    assert_eq!(imports(dir.path()), imports_of_a_fresh_index(dir.path()));
}

/// One of the hundred and ten files of the large tests. Each imports `helpers`, and
/// `part1` imports `part0` too, so the batch holds an import between two of its files.
fn part(i: usize, op: &str) -> String {
    let other = if i == 1 {
        "from app.part0 import part0\n"
    } else {
        ""
    };
    format!(
        "from app.helpers import double\n{other}\n\ndef part{i}(n):\n    return double(n) {op} {i}\n"
    )
}

/// More than a hundred files in one write take the bulk loader, which resolves
/// an import against its own batch: over a graph that held rows already, the
/// imports of files outside the batch, and into them, are not in that batch.
#[test]
fn a_large_edit_keeps_the_imports_into_and_out_of_its_batch() {
    let dir = project();
    let root = dir.path();
    for i in 0..110 {
        write(root, &format!("app/part{i}.py"), &part(i, "+"));
    }
    write(
        root,
        "app/user.py",
        "from app.part0 import part0\nfrom app.part7 import part7\n\n\ndef use(n):\n    return part0(n) + part7(n)\n",
    );
    let before = imports_after_a_full_index_of(root);
    assert!(has(&before, "app/part5.py -> app/helpers.py"), "{before:?}");
    assert!(has(&before, "app/user.py -> app/part7.py"), "{before:?}");
    assert!(has(&before, "app/part1.py -> app/part0.py"), "{before:?}");

    for i in 0..110 {
        write(root, &format!("app/part{i}.py"), &part(i, "-"));
    }
    let result = open(root).index().unwrap();
    assert_eq!(
        result.indexed_files, 110,
        "only the edited files were written"
    );

    assert_eq!(imports(root), before);
    assert_eq!(imports(root), imports_of_a_fresh_index(root));
}

#[test]
fn a_run_of_edits_ends_with_the_imports_of_a_fresh_index() {
    let dir = project();
    let root = dir.path();
    imports_after_a_full_index(root);

    write(root, "app/helpers.py", EDITED_HELPERS);
    open(root).index().unwrap();
    write(
        root,
        "app/report.py",
        "from app.helpers import double, half\n\n\ndef total(n):\n    return double(n) + half(n)\n",
    );
    open(root).index_file(Path::new("app/report.py")).unwrap();
    write(
        root,
        "app/extra.py",
        "from app.report import total\n\n\ndef extra(n):\n    return total(n)\n",
    );
    write(
        root,
        "app/main.py",
        "from app.extra import extra\n\n\ndef run(n):\n    return extra(n)\n",
    );
    open(root).index().unwrap();
    std::fs::remove_file(root.join("app/extra.py")).unwrap();
    write(
        root,
        "app/main.py",
        "from app.report import total\n\n\ndef run(n):\n    return total(n)\n",
    );
    open(root).index().unwrap();

    assert_eq!(imports(root), imports_of_a_fresh_index(root));
}

/// The bulk loader resolves an import against the files of its batch. Over a graph
/// that holds other files, a name two files answer to is not settled by the one of
/// them that happens to be in the batch.
#[test]
fn a_large_edit_resolves_an_import_against_every_file_and_not_only_its_batch() {
    let dir = project();
    let root = dir.path();
    write(root, "lib/helpers.py", "def other():\n    return 0\n");
    // Names `lib.helpers`, which only `lib/helpers.py` answers to.
    write(
        root,
        "app/far.py",
        "from lib.helpers import other\n\n\ndef far():\n    return other()\n",
    );
    // A bare name both `helpers.py` answer to: no edge.
    write(
        root,
        "app/bare.py",
        "import helpers\n\n\ndef bare():\n    return 1\n",
    );
    for i in 0..110 {
        write(root, &format!("app/part{i}.py"), &part(i, "+"));
    }
    let before = imports_after_a_full_index_of(root);
    assert!(has(&before, "app/far.py -> lib/helpers.py"), "{before:?}");
    assert!(!has(&before, "app/far.py -> app/helpers.py"), "{before:?}");
    assert!(
        !before.iter().any(|edge| edge.starts_with("app/bare.py")),
        "{before:?}"
    );

    // Everything but `lib/helpers.py` changes, so the batch holds one `helpers.py`.
    write(root, "app/helpers.py", EDITED_HELPERS);
    write(
        root,
        "app/far.py",
        "from lib.helpers import other\n\n\ndef far():\n    return other() + 1\n",
    );
    write(
        root,
        "app/bare.py",
        "import helpers\n\n\ndef bare():\n    return 2\n",
    );
    for i in 0..110 {
        write(root, &format!("app/part{i}.py"), &part(i, "-"));
    }
    let result = open(root).index().unwrap();
    assert_eq!(result.indexed_files, 113);

    assert_eq!(imports(root), before);
    assert_eq!(imports(root), imports_of_a_fresh_index(root));
}

#[test]
fn a_file_with_imports_written_alone_keeps_its_own_imports() {
    let dir = project();
    let before = imports_after_a_full_index(dir.path());

    write(
        dir.path(),
        "app/report.py",
        "from app.helpers import double\n\n\ndef total(n):\n    return double(n) + 3\n",
    );
    open(dir.path())
        .index_file(Path::new("app/report.py"))
        .unwrap();

    assert_eq!(imports(dir.path()), before);
}

/// Three files that import each other in a ring, edited together: whatever order
/// the write takes them in, one of them imports a file written after it.
#[test]
fn files_edited_together_get_their_imports_whatever_order_they_are_written_in() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ring = |n: u32| {
        for (name, next) in [("alpha", "beta"), ("beta", "gamma"), ("gamma", "alpha")] {
            write(
                root,
                &format!("ring/{name}.py"),
                &format!(
                    "def {name}(n):\n    from ring.{next} import {next}\n    return {next}(n) + {n}\n"
                ),
            );
        }
    };
    ring(1);
    let before = imports_after_a_full_index_of(root);
    assert_eq!(
        before,
        [
            "ring/alpha.py -> ring/beta.py",
            "ring/beta.py -> ring/gamma.py",
            "ring/gamma.py -> ring/alpha.py"
        ]
    );

    ring(2);
    open(root).index().unwrap();

    assert_eq!(imports(root), before);
}
