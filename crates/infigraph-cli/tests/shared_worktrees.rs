//! `[graph] shared_worktrees`: `infigraph index` in two worktrees of one
//! repository, with the graph opened in the process that asks
//! (`INFIGRAPH_BACKEND=kuzu`), which is where sharing takes effect until a
//! daemon serves several roots.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use infigraph_core::graph::names::STEM;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.email=a@b", "-c", "user.name=n"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

struct Repo {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    main: PathBuf,
    linked: PathBuf,
}

fn repo(shared: bool) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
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
    std::fs::write(main.join(".gitignore"), ".infigraph/\n").unwrap();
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
    if shared {
        std::fs::create_dir_all(main.join(".infigraph")).unwrap();
        std::fs::write(
            main.join(".infigraph/config.toml"),
            "[graph]\nshared_worktrees = true\n",
        )
        .unwrap();
    }
    Repo {
        _tmp: tmp,
        home,
        main,
        linked,
    }
}

impl Repo {
    fn run(&self, root: &Path, args: &[&str]) -> String {
        let out = support::infigraph()
            .current_dir(root)
            .env("HOME", &self.home)
            .env(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND)
            .env("INFIGRAPH_NO_WATCH", "1")
            .env_remove("CI")
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "infigraph {args:?} failed:\n{text}");
        text
    }

    /// As [`Repo::run`], with `env` added, and without requiring success.
    fn try_run(&self, root: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
        let out = support::infigraph()
            .current_dir(root)
            .env("HOME", &self.home)
            .env(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND)
            .env("INFIGRAPH_NO_WATCH", "1")
            .env_remove("CI")
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn place(&self) -> PathBuf {
        self.main.join(".git").join("infigraph")
    }

    fn files(&self, root: &Path) -> String {
        // A graph of several views answers only a query that says which
        // view it is for.
        self.run(
            root,
            &[
                "query",
                "MATCH (f:File) WHERE (f.views & $view_bit) <> 0 RETURN f.id ORDER BY f.id",
            ],
        )
    }
}

#[test]
fn two_worktrees_index_into_one_graph_and_each_answers_for_itself() {
    let repo = repo(true);
    std::fs::write(
        repo.linked.join("app/extra.py"),
        "def extra():\n    return 1\n",
    )
    .unwrap();

    repo.run(&repo.main, &["index", "--no-embed"]);
    let first = repo.run(&repo.linked, &["index", "--no-embed"]);
    assert!(first.contains("Indexed 3 files"), "{first}");

    let graph = repo.main.join(".git").join("infigraph").join(STEM);
    assert!(graph.exists(), "the one graph file");
    assert!(!repo.main.join(".infigraph").join(STEM).exists());
    assert!(!repo.linked.join(".infigraph").join(STEM).exists());

    let main_files = repo.files(&repo.main);
    assert!(main_files.contains("app/main.py"), "{main_files}");
    assert!(!main_files.contains("app/extra.py"), "{main_files}");
    let linked_files = repo.files(&repo.linked);
    assert!(linked_files.contains("app/extra.py"), "{linked_files}");

    // A second index of an unchanged worktree has nothing to do, and does not
    // take the checkout's `.infigraph/` for a store that lost its graph.
    let again = repo.run(&repo.linked, &["index", "--no-embed"]);
    assert!(again.contains("up-to-date"), "{again}");
    assert!(!again.contains("Cleaned .infigraph/"), "{again}");
}

#[test]
fn a_full_index_in_one_worktree_leaves_the_others_answers() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let before = repo.files(&repo.main);

    let full = repo.run(&repo.linked, &["index", "--full", "--no-embed"]);
    assert!(
        full.contains("Emptied this worktree's view"),
        "a full index empties the view, not the graph file:\n{full}"
    );
    assert!(full.contains("Indexed 2 files"), "{full}");

    assert_eq!(repo.files(&repo.main), before);
    let linked_files = repo.files(&repo.linked);
    assert!(linked_files.contains("app/helpers.py"), "{linked_files}");
    assert!(repo.main.join(".git").join("infigraph").join(STEM).exists());
}

#[test]
fn with_the_setting_off_each_worktree_keeps_its_own_graph() {
    let repo = repo(false);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    assert!(repo.main.join(".infigraph").join(STEM).exists());
    assert!(repo.linked.join(".infigraph").join(STEM).exists());
    assert!(!repo.main.join(".git").join("infigraph").exists());
}

#[test]
fn a_full_index_refused_by_a_size_guard_leaves_the_view_as_it_was() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let before = repo.files(&repo.linked);
    assert!(before.contains("app/main.py"), "{before}");

    // Emptying a view frees nothing in the file other views hold too: a full
    // index past the guard would empty the view and then be refused every
    // write that fills it again.
    let (ok, said) = repo.try_run(
        &repo.linked,
        &["index", "--full", "--no-embed"],
        &[("INFIGRAPH_GRAPH_MAX_BYTES", "4096")],
    );
    assert!(!ok, "refused:\n{said}");
    assert!(!said.contains("Emptied this worktree's view"), "{said}");
    assert_eq!(repo.files(&repo.linked), before, "the view is as it was");
}

#[test]
fn a_full_index_leaves_the_checkouts_own_graph_and_takes_its_sidecars() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    // What a process routed through this root's daemon keeps here is not this
    // command's to remove; the sidecars built from the view are.
    let own = repo.linked.join(".infigraph");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join(STEM), b"another process's graph").unwrap();
    std::fs::write(own.join("embeddings.bin"), b"old vectors").unwrap();
    let health = repo.place().join(infigraph_core::graph::names::HEALTH);
    let baseline = std::fs::read_to_string(&health).ok();

    repo.run(&repo.linked, &["index", "--full", "--no-embed"]);

    assert_eq!(
        std::fs::read(own.join(STEM)).unwrap(),
        b"another process's graph"
    );
    assert!(
        !own.join("embeddings.bin").exists(),
        "vectors of the old view"
    );
    assert_eq!(
        std::fs::read_to_string(&health).ok(),
        baseline,
        "one view rebuilt is not the whole graph rebuilt compactly: the size baseline stays"
    );
}

#[test]
fn an_index_waits_for_another_worktrees_index_instead_of_skipping() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    let lock = infigraph_core::lockfile::acquire(
        &repo.place().join("index.lock"),
        "another worktree's index",
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        drop(lock);
    });

    let said = repo.run(&repo.linked, &["index", "--no-embed"]);
    release.join().unwrap();

    assert!(!said.contains("skipped"), "{said}");
    assert!(said.contains("Indexed 2 files"), "{said}");
}

#[test]
fn a_groups_full_index_rebuilds_a_shared_members_view() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    repo.run(&repo.main, &["group", "create", "g"]);
    repo.run(
        &repo.main,
        &["group", "add", "g", repo.linked.to_str().unwrap()],
    );
    let main_before = repo.files(&repo.main);

    let said = repo.run(&repo.main, &["group", "index", "g", "--full"]);

    assert!(said.contains("Emptied this worktree's view"), "{said}");
    assert!(said.contains("2/2 files"), "the view was rebuilt:\n{said}");
    let linked_files = repo.files(&repo.linked);
    assert!(linked_files.contains("app/main.py"), "{linked_files}");
    assert_eq!(repo.files(&repo.main), main_before);
}

#[test]
fn an_index_with_vectors_works_in_a_worktree_that_has_no_folder_of_its_own_yet() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    // The graph is in the repository's directory, but vectors are the
    // checkout's: its `.infigraph` has to be there for them.
    assert!(!repo.linked.join(".infigraph").exists());

    let said = repo.run(&repo.linked, &["index"]);

    assert!(said.contains("Indexed 2 files"), "{said}");
    assert!(
        repo.linked
            .join(".infigraph")
            .join("embeddings.bin")
            .exists(),
        "{said}"
    );
}

#[test]
fn doctor_does_not_count_another_worktrees_edges_as_duplicates() {
    let repo = repo(true);
    // A test of `double` in both worktrees: the edge from a symbol to its
    // test is written once for each view that holds the pair.
    for root in [&repo.main, &repo.linked] {
        std::fs::write(
            root.join("app/test_helpers.py"),
            "from app.helpers import double\n\ndef test_double():\n    assert double(2) == 4\n",
        )
        .unwrap();
    }
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);

    // It exits non-zero on any warning; only this one is asked about.
    let (_, said) = repo.try_run(&repo.linked, &["doctor"], &[]);

    assert!(said.contains("keyless edges"), "the check ran:\n{said}");
    assert!(!said.contains("duplicate edge rows"), "{said}");
}
