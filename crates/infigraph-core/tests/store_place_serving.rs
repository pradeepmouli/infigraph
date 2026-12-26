//! A process that does not open graphs itself shares nothing
//! (`infigraph_core::place`): one that routes through a daemon, and one that
//! serves a root to others. Its own binary, and one test, because both
//! answers are the process's: the backend is read from its environment, and
//! "this process serves one root" is said once and never taken back.

use std::path::Path;
use std::process::Command;

use infigraph_core::place::StorePlace;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.email=a@b", "-c", "user.name=n"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn a_process_that_routes_or_serves_keeps_each_roots_own_graph() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("main");
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    std::fs::write(root.join("a.py"), "x = 1\n").unwrap();
    std::fs::write(
        root.join(".infigraph/config.toml"),
        "[graph]\nshared_worktrees = true\n",
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    let own = StorePlace::private(&root);

    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    let shared = StorePlace::of(&root);
    assert!(shared.is_shared(), "it opens graphs itself: {shared:?}");

    std::env::set_var(infigraph_core::BACKEND_ENV, "daemon");
    assert_eq!(StorePlace::of(&root), own, "routed through a daemon");

    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    assert_eq!(StorePlace::of(&root), shared);

    infigraph_core::place::this_process_serves_one_root();
    assert_eq!(StorePlace::of(&root), own, "a process that serves one root");
}
