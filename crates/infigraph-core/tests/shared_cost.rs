//! What a write costs on a store two views hold, beside the same write on a store of one.
//!
//! Ignored: it indexes this crate's own sources several times and prints a table. Run it
//! by hand, alone on a quiet machine, with
//! `cargo test -p infigraph-core --no-default-features --test shared_cost -- --ignored --nocapture`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use infigraph_core::graph::{names, GraphStore, Scope};
use infigraph_core::CodeIndex;

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A checkout: this crate's `src`, under `root/src`.
fn checkout(root: &Path) {
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &root.join("src"),
    );
}

fn index_as(root: &Path, scope: Scope) -> Duration {
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(root, registry).unwrap();
    index.init_kuzu_in_view(scope).unwrap();
    let started = Instant::now();
    index.index().unwrap();
    started.elapsed()
}

/// Adds one function to a file, with a name no earlier edit used.
fn edit(root: &Path, file: &str, n: u32) {
    let path = root.join(file);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(&format!(
        "\npub fn cost_probe_{n}() -> u32 {{\n    {n}\n}}\n"
    ));
    std::fs::write(path, text).unwrap();
}

fn graph_of(root: &Path) -> PathBuf {
    root.join(".infigraph").join(names::STEM)
}

fn size_of(root: &Path) -> u64 {
    std::fs::metadata(graph_of(root))
        .map(|m| m.len())
        .unwrap_or(0)
}

const SMALL: &str = "src/graph/scope.rs";
const LARGE: &str = "src/graph/store_util.rs";

#[test]
#[ignore = "a measurement, run by hand"]
fn the_cost_of_writes_on_a_store_two_views_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut table: Vec<(String, Duration)> = Vec::new();
    let mut note = |what: &str, took: Duration| {
        println!("COST {what}: {:.2} s", took.as_secs_f64());
        table.push((what.to_string(), took));
    };

    // A store of one view.
    let alone = dir.path().join("alone");
    checkout(&alone);
    note(
        "one view: index from nothing",
        index_as(&alone, Scope::SOLE),
    );
    note(
        "one view: index with nothing changed",
        index_as(&alone, Scope::SOLE),
    );
    edit(&alone, SMALL, 1);
    note(
        "one view: edit of a small file",
        index_as(&alone, Scope::SOLE),
    );
    edit(&alone, SMALL, 2);
    note("one view: second edit of it", index_as(&alone, Scope::SOLE));
    edit(&alone, LARGE, 1);
    note(
        "one view: edit of a large file",
        index_as(&alone, Scope::SOLE),
    );
    println!("COST one view: graph file {} bytes", size_of(&alone));

    // One store, two checkouts.
    let main = dir.path().join("main");
    let branch = dir.path().join("branch");
    let twin = dir.path().join("twin");
    for root in [&main, &branch, &twin] {
        checkout(root);
    }
    std::fs::create_dir_all(main.join(".infigraph")).unwrap();
    for root in [&branch, &twin] {
        std::os::unix::fs::symlink(main.join(".infigraph"), root.join(".infigraph")).unwrap();
    }
    index_as(&main, view(0));
    let one = size_of(&main);
    {
        let store = GraphStore::open(&graph_of(&main)).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        for root in [&main, &branch, &twin] {
            store.register_view(&conn, &lock, root).unwrap();
        }
        let started = Instant::now();
        store.copy_view(&conn, &lock, view(0), view(1)).unwrap();
        note("two views: copy a view", started.elapsed());
    }
    println!(
        "COST two views: graph file {} bytes after the copy, {} before",
        size_of(&main),
        one
    );
    note(
        "two views: index with nothing changed",
        index_as(&branch, view(1)),
    );
    edit(&branch, SMALL, 1);
    note(
        "two views: first edit of a small file both hold",
        index_as(&branch, view(1)),
    );
    edit(&branch, SMALL, 2);
    note("two views: second edit of it", index_as(&branch, view(1)));
    edit(&branch, LARGE, 1);
    note(
        "two views: first edit of a large file both hold",
        index_as(&branch, view(1)),
    );
    edit(&main, SMALL, 1);
    note(
        "two views: the other view makes the first small edit too",
        index_as(&main, view(0)),
    );
    // A third checkout that starts with nothing and has every file in common.
    note(
        "three views: index from nothing, every file in common",
        index_as(&twin, view(2)),
    );
    println!("COST three views: graph file {} bytes", size_of(&main));

    let store = GraphStore::open(&graph_of(&main)).unwrap();
    let conn = store.connection().unwrap();
    for n in 0..3 {
        assert_eq!(
            store.check_view_invariants(&conn, view(n)).unwrap(),
            Vec::<String>::new(),
            "view {n}"
        );
    }
    println!("COST table:");
    for (what, took) in &table {
        println!("COST   {:>8.2} s  {what}", took.as_secs_f64());
    }
}
