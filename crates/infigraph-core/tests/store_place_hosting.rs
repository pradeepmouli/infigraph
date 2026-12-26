//! A daemon that hosts a repository's worktrees keeps the place it started
//! with (`infigraph_core::place::this_process_hosts`). Its own binary, and
//! one test, because the answer is the process's and is never taken back.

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

fn share(main: &Path, on: bool) {
    std::fs::create_dir_all(main.join(".infigraph")).unwrap();
    std::fs::write(
        main.join(".infigraph/config.toml"),
        format!("[graph]\nshared_worktrees = {on}\n"),
    )
    .unwrap();
}

#[test]
fn a_host_keeps_its_place_when_the_setting_is_turned_off() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();
    std::fs::write(main.join("a.py"), "x = 1\n").unwrap();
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
    // Another repository, which this process does not host.
    let other = base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);

    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    share(&main, true);
    let shared = StorePlace::of(&main);
    assert!(shared.is_shared(), "{shared:?}");
    assert_eq!(StorePlace::of(&linked), shared);

    infigraph_core::place::this_process_hosts(shared.dir());
    assert!(infigraph_core::place::process_hosts_roots());

    share(&main, false);
    assert_eq!(StorePlace::of(&main), shared, "its own root");
    assert_eq!(
        StorePlace::of(&linked),
        shared,
        "another worktree it serves"
    );
    assert_eq!(
        StorePlace::of(&other),
        StorePlace::private(&other),
        "a repository it does not host follows its own setting"
    );
}
