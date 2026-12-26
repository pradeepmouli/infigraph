//! Where a root's graph lives (`infigraph_core::place`), and what two
//! worktrees that share one place see of each other.
//!
//! These run with `INFIGRAPH_BACKEND=kuzu`, as every suite here does: a
//! process that routes through a daemon keeps each root's own graph until a
//! daemon serves several roots.

use std::path::{Path, PathBuf};
use std::process::Command;

use infigraph_core::graph::names;
use infigraph_core::place::{StorePlace, SHARED_DIR};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.email=a@b", "-c", "user.name=n"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn share(root: &Path, on: bool) {
    let ig = root.join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    std::fs::write(
        ig.join("config.toml"),
        format!("[graph]\nshared_worktrees = {on}\n"),
    )
    .unwrap();
}

/// A checkout and a linked worktree beside it, each with the same two files.
struct Repo {
    _tmp: tempfile::TempDir,
    main: PathBuf,
    linked: PathBuf,
}

/// Every test here is about a process that opens graphs itself, and none may
/// read the user layer of whoever runs it: the setting has a user layer too.
fn this_process_opens_graphs_itself() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| tempfile::tempdir().unwrap());
    std::env::set_var("HOME", home.path());
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    std::env::remove_var("INFIGRAPH_GRAPH_SHARED_WORKTREES");
}

fn repo() -> Repo {
    this_process_opens_graphs_itself();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let main = base.join("main");
    std::fs::create_dir_all(main.join("app")).unwrap();
    std::fs::write(
        main.join("app/helpers.py"),
        "def double(x):\n    return x * 2\n",
    )
    .unwrap();
    std::fs::write(
        main.join("app/main.py"),
        "from app.helpers import double\n\ndef run():\n    return double(2)\n",
    )
    .unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "i"]);
    let linked = base.join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    Repo {
        _tmp: tmp,
        main,
        linked,
    }
}

#[test]
fn with_sharing_off_every_root_keeps_its_own_place() {
    let repo = repo();
    for root in [&repo.main, &repo.linked] {
        let place = StorePlace::of(root);
        assert_eq!(place.dir(), root.join(".infigraph"));
        assert_eq!(place.graph(), root.join(".infigraph").join(names::STEM));
        assert!(!place.is_shared());
    }
    share(&repo.main, false);
    assert!(!StorePlace::of(&repo.linked).is_shared());
}

#[test]
fn with_sharing_on_the_worktrees_of_one_repository_name_one_place() {
    let repo = repo();
    share(&repo.main, true);
    let shared = repo.main.join(".git").join(SHARED_DIR);
    for root in [&repo.main, &repo.linked] {
        let place = StorePlace::of(root);
        assert_eq!(place.dir(), shared, "{}", root.display());
        assert_eq!(place.graph(), shared.join(names::STEM));
        assert!(place.is_shared());
    }
    // Under another spelling of the root too.
    let spelled = repo.linked.join("app").join("..");
    assert_eq!(StorePlace::of(&spelled).dir(), shared);
}

#[test]
fn the_main_worktree_answers_for_the_repository() {
    let repo = repo();
    // Only the main worktree's config counts: one repository has one answer.
    share(&repo.linked, true);
    assert!(!StorePlace::of(&repo.linked).is_shared());
    assert!(!StorePlace::of(&repo.main).is_shared());
    share(&repo.main, true);
    share(&repo.linked, false);
    assert!(StorePlace::of(&repo.linked).is_shared());
}

#[test]
fn a_root_that_is_not_a_worktrees_root_shares_nothing() {
    let repo = repo();
    share(&repo.main, true);
    // A directory inside a worktree is its own project with its own graph.
    let inside = repo.main.join("app");
    share(&inside, true);
    assert_eq!(StorePlace::of(&inside).dir(), inside.join(".infigraph"));
    // So is a directory outside git.
    let plain = tempfile::tempdir().unwrap();
    let plain = plain.path().canonicalize().unwrap();
    share(&plain, true);
    let place = StorePlace::of(&plain);
    assert_eq!(place.dir(), plain.join(".infigraph"));
    assert!(!place.is_shared());
    // And a submodule-like `.git` file that names no `worktrees/` entry.
    let odd = tempfile::tempdir().unwrap();
    let odd = odd.path().canonicalize().unwrap();
    std::fs::write(odd.join(".git"), "gitdir: ../somewhere/modules/x\n").unwrap();
    share(&odd, true);
    assert!(!StorePlace::of(&odd).is_shared());
}

#[test]
fn the_config_of_a_store_is_its_checkouts_or_its_main_worktrees() {
    use infigraph_core::place::config_root_of_store;
    let private = Path::new("/r/.infigraph");
    assert_eq!(config_root_of_store(private), Some(Path::new("/r")));
    let shared = Path::new("/r/.git/infigraph");
    assert_eq!(config_root_of_store(shared), Some(Path::new("/r")));
    assert_eq!(
        config_root_of_store(Path::new("/r/bare.git/infigraph")),
        None
    );
    assert_eq!(config_root_of_store(Path::new("/tmp/x")), None);
}

// ── Two worktrees on one graph ──────────────────────────────────────────

use std::collections::BTreeSet;

use infigraph_core::graph::views::ViewRegistry;
use infigraph_core::graph::GraphStore;
use infigraph_core::CodeIndex;

fn open(root: &Path) -> CodeIndex {
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(root, registry).unwrap();
    index.init().unwrap();
    index
}

fn index(root: &Path) {
    open(root).index().unwrap();
}

fn files_of(root: &Path) -> BTreeSet<String> {
    let index = open(root);
    let hashes = index.backend().unwrap().get_file_hashes().unwrap();
    hashes.into_keys().collect()
}

fn hash_of(root: &Path, file: &str) -> String {
    let index = open(root);
    let hashes = index.backend().unwrap().get_file_hashes().unwrap();
    hashes[file].clone()
}

fn names_in(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// What may sit beside a graph: the graph's own family and the lock on
/// whole-index operations.
fn belongs_to_the_graph(name: &str) -> bool {
    name.starts_with(names::STEM) || name == "index.lock" || name == "open-deaths.log"
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[test]
fn two_worktrees_that_share_have_one_graph_file_and_each_sees_its_own_files() {
    let repo = repo();
    share(&repo.main, true);
    std::fs::write(
        repo.linked.join("app/extra.py"),
        "def extra():\n    return 1\n",
    )
    .unwrap();

    index(&repo.main);
    index(&repo.linked);

    let shared = repo.main.join(".git").join(SHARED_DIR);
    assert!(shared.join(names::STEM).exists(), "the one graph file");
    for root in [&repo.main, &repo.linked] {
        let own = names_in(&root.join(".infigraph"));
        let strays: Vec<_> = own.iter().filter(|n| belongs_to_the_graph(n)).collect();
        assert!(
            strays.is_empty(),
            "{} holds files of the graph: {strays:?}",
            root.join(".infigraph").display()
        );
    }
    let beside: Vec<_> = names_in(&shared)
        .into_iter()
        .filter(|n| !belongs_to_the_graph(n))
        .collect();
    assert!(
        beside.is_empty(),
        "the shared place holds files of a checkout: {beside:?}"
    );

    assert_eq!(
        files_of(&repo.main),
        set(&["app/helpers.py", "app/main.py"])
    );
    assert_eq!(
        files_of(&repo.linked),
        set(&["app/extra.py", "app/helpers.py", "app/main.py"])
    );

    let store = GraphStore::open_read_only(&shared.join(names::STEM)).unwrap();
    let conn = store.connection().unwrap();
    let roots: BTreeSet<PathBuf> = ViewRegistry::load(&conn)
        .unwrap()
        .roots()
        .into_iter()
        .map(|(_, root)| root)
        .collect();
    assert_eq!(
        roots,
        [repo.main.clone(), repo.linked.clone()]
            .into_iter()
            .collect()
    );
}

#[test]
fn an_edit_in_one_worktree_leaves_the_others_answers() {
    let repo = repo();
    share(&repo.main, true);
    index(&repo.main);
    index(&repo.linked);
    let before = hash_of(&repo.main, "app/helpers.py");
    assert_eq!(hash_of(&repo.linked, "app/helpers.py"), before);

    std::fs::write(
        repo.linked.join("app/helpers.py"),
        "def double(x):\n    return x + x\n\ndef half(x):\n    return x / 2\n",
    )
    .unwrap();
    std::fs::remove_file(repo.linked.join("app/main.py")).unwrap();
    index(&repo.linked);

    assert_ne!(hash_of(&repo.linked, "app/helpers.py"), before);
    assert_eq!(files_of(&repo.linked), set(&["app/helpers.py"]));
    assert_eq!(hash_of(&repo.main, "app/helpers.py"), before);
    assert_eq!(
        files_of(&repo.main),
        set(&["app/helpers.py", "app/main.py"])
    );
    let stats_main = open(&repo.main).stats().unwrap();
    let stats_linked = open(&repo.linked).stats().unwrap();
    assert_eq!(stats_main.files, 2, "{stats_main:?}");
    assert_eq!(stats_linked.files, 1, "{stats_linked:?}");
}

#[test]
fn a_worktree_that_never_indexed_has_no_view_and_a_reader_does_not_make_one() {
    let repo = repo();
    share(&repo.main, true);
    index(&repo.main);

    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut reader = CodeIndex::open(&repo.linked, registry).unwrap();
    let error = reader
        .init_read_only()
        .expect_err("the linked worktree has no view to read");
    let text = format!("{error:#}");
    assert!(
        text.contains("holds no view of it") && text.contains("infigraph index"),
        "the error says what is missing and how to get it: {text}"
    );
    assert!(
        infigraph_core::graph::store::open_failure_is_not_corruption(&error),
        "nothing is wrong with the file, so nothing recovers or sets it aside"
    );

    let graph = repo.main.join(".git").join(SHARED_DIR).join(names::STEM);
    let store = GraphStore::open_read_only(&graph).unwrap();
    let conn = store.connection().unwrap();
    assert_eq!(ViewRegistry::load(&conn).unwrap().len(), 1);
}

#[test]
fn with_sharing_off_the_graph_is_where_it_always_was() {
    let repo = repo();
    index(&repo.main);
    index(&repo.linked);
    assert!(repo.main.join(".infigraph").join(names::STEM).exists());
    assert!(repo.linked.join(".infigraph").join(names::STEM).exists());
    assert!(!repo.main.join(".git").join(SHARED_DIR).exists());
}

#[test]
fn a_watcher_inside_this_process_refuses_a_graph_worktrees_share() {
    let repo = repo();
    share(&repo.main, true);
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    let (_stop, stop_rx) = std::sync::mpsc::channel();
    let refused = infigraph_core::watch::watch_project(
        &repo.linked,
        infigraph_languages::bundled_registry,
        50,
        stop_rx,
        |_| {},
    )
    .expect_err("a second writer of a shared graph is refused");
    let said = format!("{refused:#}");
    assert!(said.contains("shared_worktrees"), "{said}");
    assert!(said.contains("infigraph index"), "{said}");
    assert!(
        !repo.linked.join(".infigraph").exists(),
        "refused before it made anything in the checkout"
    );
}

#[test]
fn a_worktree_never_used_has_no_store_where_worktrees_share() {
    let repo = repo();
    share(&repo.main, true);
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    let place = StorePlace::of(&repo.linked);
    assert!(place.is_shared());
    std::fs::create_dir_all(place.dir()).unwrap();
    std::fs::write(place.graph(), b"").unwrap();

    // The graph is the repository's. A worktree is in use once it has an
    // `.infigraph` of its own, which the main one has for its config.
    assert!(infigraph_core::place::code_store_present(&repo.main));
    assert!(
        !infigraph_core::place::code_store_present(&repo.linked),
        "a worktree no command has indexed counts as having the repository's graph"
    );
    std::fs::create_dir_all(repo.linked.join(".infigraph")).unwrap();
    assert!(infigraph_core::place::code_store_present(&repo.linked));
}

#[test]
fn a_directory_git_does_not_list_as_a_worktree_shares_nothing() {
    let repo = repo();
    share(&repo.main, true);
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    assert!(StorePlace::of(&repo.linked).is_shared());

    // The same `.git` file in another directory: the worktree entry it names
    // points back at `linked`, not here.
    let imposter = repo.main.parent().unwrap().join("imposter");
    std::fs::create_dir_all(&imposter).unwrap();
    std::fs::copy(repo.linked.join(".git"), imposter.join(".git")).unwrap();

    assert_eq!(StorePlace::of(&imposter), StorePlace::private(&imposter));
}

#[cfg(unix)]
#[test]
fn a_root_that_shares_nothing_keeps_its_path_as_it_was_given() {
    let repo = repo();
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    let link = repo.main.parent().unwrap().join("by-link");
    std::os::unix::fs::symlink(&repo.main, &link).unwrap();

    assert_eq!(StorePlace::of(&link).dir(), link.join(".infigraph"));
}

#[test]
fn an_observer_reads_the_view_of_the_root_it_observes() {
    use infigraph_core::graph::observe::ObservedGraph;
    let repo = repo();
    share(&repo.main, true);
    std::fs::write(
        repo.linked.join("app/extra.py"),
        "def extra():\n    return 1\n",
    )
    .unwrap();
    index(&repo.main);
    index(&repo.linked);

    let count = |root: &Path| {
        let observed = ObservedGraph::open(root, &infigraph_core::place::graph_of(root)).unwrap();
        observed
            .with_scoped_exec(|exec, scope| {
                let in_view = scope.holds("f");
                exec.query_rows(&format!("MATCH (f:File) WHERE {in_view} RETURN f.id"))
                    .unwrap()
                    .len()
            })
            .unwrap()
    };
    assert_eq!(count(&repo.main), 2);
    assert_eq!(count(&repo.linked), 3);
}
