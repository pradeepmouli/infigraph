//! `[graph] shared_worktrees` with the default backend: every command goes
//! through a daemon, and the worktrees of one repository are served by one
//! daemon process on the one graph they share.

#![cfg(unix)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use infigraph_core::daemon::lifecycle::daemon_is_alive;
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

fn watch_lock(root: &Path) -> PathBuf {
    root.join(".infigraph").join("watch.lock")
}

/// The process that holds `root`'s `watch.lock`, if a live one does.
fn daemon_pid(root: &Path) -> Option<u32> {
    let lock = watch_lock(root);
    daemon_is_alive(&lock)
        .then(|| infigraph_core::lockfile::read_holder(&lock))
        .flatten()
        .map(|holder| holder.pid)
}

/// Running, and not a process that has exited and waits to be collected.
fn alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return false;
    }
    // `pid (name) state ...`: the state follows the last `)`.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_none_or(|rest| !rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

impl Repo {
    /// One command through the default backend, which starts a daemon when
    /// the worktree has none.
    fn try_run(&self, root: &Path, args: &[&str]) -> (bool, String) {
        let out = support::infigraph()
            .current_dir(root)
            .env("HOME", &self.home)
            .env_remove(infigraph_core::BACKEND_ENV)
            .env_remove("INFIGRAPH_NO_WATCH")
            .env_remove("CI")
            .env_remove("INFIGRAPH_DOCS_ENABLED")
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

    /// A command that is expected to end by itself: `None`, and the command
    /// killed, when it has not after `limit`.
    fn run_within(&self, root: &Path, args: &[&str], limit: Duration) -> Option<bool> {
        let mut child = support::infigraph()
            .current_dir(root)
            .env("HOME", &self.home)
            .env_remove(infigraph_core::BACKEND_ENV)
            .env_remove("INFIGRAPH_NO_WATCH")
            .env_remove("CI")
            .env_remove("INFIGRAPH_DOCS_ENABLED")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status.success());
            }
            if started.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn run(&self, root: &Path, args: &[&str]) -> String {
        let (ok, text) = self.try_run(root, args);
        assert!(ok, "infigraph {args:?} failed:\n{text}");
        text
    }

    fn place(&self) -> PathBuf {
        self.main.join(".git").join("infigraph")
    }

    fn files(&self, root: &Path) -> String {
        self.run(
            root,
            &[
                "query",
                "MATCH (f:File) WHERE (f.views & $view_bit) <> 0 RETURN f.id ORDER BY f.id",
            ],
        )
    }
}

/// The daemons a test started end with it, whatever it asserted.
impl Drop for Repo {
    fn drop(&mut self) {
        let host = infigraph_core::daemon::host::lock_path(&self.place());
        let held = |lock: &Path| {
            infigraph_core::lockfile::is_held(lock)
                .then(|| infigraph_core::lockfile::read_holder(lock))
                .flatten()
                .map(|holder| holder.pid)
        };
        let mut pids: Vec<u32> = [watch_lock(&self.main), watch_lock(&self.linked), host]
            .iter()
            .filter_map(|lock| held(lock))
            .collect();
        pids.sort();
        pids.dedup();
        for pid in pids {
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            if !support::eventually(Duration::from_secs(20), || !alive(pid)) {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
    }
}

#[test]
fn two_worktrees_are_served_by_one_process_on_one_graph() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);

    assert!(repo.place().join(STEM).exists(), "no graph at the place");
    for root in [&repo.main, &repo.linked] {
        assert!(
            !root.join(".infigraph").join(STEM).exists(),
            "{} has a graph of its own",
            root.display()
        );
    }
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(
        daemon_pid(&repo.linked),
        Some(host),
        "the linked worktree is served by another process"
    );

    // The host's log is the repository's, and says which worktrees it took on.
    let log = std::fs::read_to_string(repo.place().join("daemon.log")).unwrap_or_default();
    for root in [&repo.main, &repo.linked] {
        assert!(
            log.contains(&format!("root={}", root.display())),
            "the host's log never names {}:\n{log}",
            root.display()
        );
    }

    // Each answers for itself, and the daemon keeps each up to date.
    std::fs::write(
        repo.linked.join("app/only_linked.py"),
        "def here():\n    return 1\n",
    )
    .unwrap();
    assert!(
        support::eventually(Duration::from_secs(60), || repo
            .files(&repo.linked)
            .contains("only_linked.py")),
        "the edit in the linked worktree was never indexed: {}",
        repo.files(&repo.linked)
    );
    let in_main = repo.files(&repo.main);
    assert!(in_main.contains("helpers.py"), "{in_main}");
    assert!(!in_main.contains("only_linked.py"), "{in_main}");
}

#[test]
fn with_the_setting_off_each_worktree_keeps_its_own_daemon_and_graph() {
    let repo = repo(false);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let (main, linked) = (
        daemon_pid(&repo.main).expect("the main worktree has a daemon"),
        daemon_pid(&repo.linked).expect("the linked worktree has a daemon"),
    );
    assert_ne!(main, linked);
    for root in [&repo.main, &repo.linked] {
        assert!(root.join(".infigraph").join(STEM).exists());
    }
    assert!(!repo.place().exists(), "a shared place was made");
}

#[test]
fn a_daemon_started_by_hand_in_a_second_worktree_joins_the_host_and_exits() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");

    // Named from somewhere else, and not in full: the host is asked for the
    // worktree by a path that means the same from where the host stands.
    let handed = repo.run_within(
        &repo.main,
        &["--root", "../linked", "daemon", "--debounce", "50"],
        Duration::from_secs(60),
    );
    assert_eq!(
        handed,
        Some(true),
        "the second daemon did not hand its worktree over and exit 0"
    );
    assert!(
        support::eventually(Duration::from_secs(30), || daemon_pid(&repo.linked)
            == Some(host)),
        "the host never took the second worktree: {:?} against {host}",
        daemon_pid(&repo.linked)
    );
    assert!(
        support::eventually(Duration::from_secs(60), || repo
            .files(&repo.linked)
            .contains("helpers.py")),
        "the second worktree was never indexed"
    );
}

#[test]
fn a_read_in_a_worktree_never_indexed_says_to_index_it() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);

    let (ok, said) = repo.try_run(&repo.linked, &["stats"]);
    assert!(!ok, "a worktree that was never indexed answered:\n{said}");
    assert!(said.contains("infigraph index"), "{said}");
    assert!(
        !said.contains("worktree init"),
        "the remedy for a graph of its own, which it has none of: {said}"
    );
    assert!(
        daemon_pid(&repo.linked).is_none(),
        "a read started serving a worktree that is not in the graph"
    );
}

#[test]
fn an_index_brings_back_a_shared_graph_whose_file_is_gone() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    unsafe { libc::kill(host as i32, libc::SIGTERM) };
    assert!(support::eventually(Duration::from_secs(30), || !alive(
        host
    )));

    // The graph file goes, as when recovery sets a damaged one aside; the
    // place and the locks in it stay.
    for entry in std::fs::read_dir(repo.place()).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with(STEM) {
            let path = entry.path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
    }
    assert!(!repo.place().join(STEM).exists());

    repo.run(&repo.linked, &["index", "--no-embed"]);
    assert!(repo.place().join(STEM).exists(), "no graph was built again");
    assert!(repo.files(&repo.linked).contains("helpers.py"));
}

#[test]
fn two_daemons_started_at_once_settle_on_one_host() {
    let repo = repo(true);
    // Indexed and stopped: a graph at the place, both worktrees in use, and
    // no daemon.
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let first = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    unsafe { libc::kill(first as i32, libc::SIGTERM) };
    assert!(support::eventually(Duration::from_secs(30), || !alive(
        first
    )));

    let start = |root: &Path| {
        support::infigraph()
            .current_dir(root)
            .env("HOME", &repo.home)
            .env_remove(infigraph_core::BACKEND_ENV)
            .env_remove("INFIGRAPH_NO_WATCH")
            .env_remove("CI")
            .env_remove("INFIGRAPH_DOCS_ENABLED")
            .args(["daemon", "--debounce", "50"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut started = [start(&repo.main), start(&repo.linked)];

    let settled = support::eventually(Duration::from_secs(60), || {
        let (main, linked) = (daemon_pid(&repo.main), daemon_pid(&repo.linked));
        main.is_some() && main == linked
    });
    let host = daemon_pid(&repo.main);
    // Exactly one of the two became the host; the other handed over and left.
    let mut exits = Vec::new();
    for child in &mut started {
        let is_host = Some(child.id()) == host;
        if !is_host {
            let gone = support::eventually(Duration::from_secs(30), || {
                child.try_wait().unwrap().is_some()
            });
            exits.push(gone.then(|| child.try_wait().unwrap().unwrap().success()));
        }
    }
    for child in &mut started {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        settled,
        "the two worktrees never came to be served by one process: {:?} and {:?}",
        daemon_pid(&repo.main),
        daemon_pid(&repo.linked)
    );
    assert_eq!(
        exits,
        vec![Some(true)],
        "one host, and one that handed over and exited 0"
    );
}

#[test]
fn a_signal_to_the_host_stops_every_worktree() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    unsafe { libc::kill(host as i32, libc::SIGTERM) };
    assert!(
        support::eventually(Duration::from_secs(30), || !alive(host)),
        "the host outlived its signal"
    );
    for root in [&repo.main, &repo.linked] {
        assert!(!daemon_is_alive(&watch_lock(root)));
        assert!(
            infigraph_core::lockfile::read_holder(&watch_lock(root)).is_none(),
            "{}'s watch.lock still names the host",
            root.display()
        );
    }
    // Every worktree was asked to stop, so nothing had to be cut short.
    let log = std::fs::read_to_string(repo.place().join("daemon.log"))
        .expect("the host kept a log beside the graph");
    assert!(!log.contains("hard exit"), "the host was cut short:\n{log}");
}

#[test]
fn a_stop_that_waits_stops_one_worktree_and_leaves_the_others_served() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    let asked = std::time::Instant::now();
    let said = repo.run(&repo.linked, &["daemon-stop", "--wait"]);
    let took = asked.elapsed();
    // Back once the worktree is let go: it has no process of its own to
    // wait out, and no signal to send the one that serves the others.
    assert!(
        took < Duration::from_secs(8),
        "the stop took {took:?}:\n{said}"
    );
    assert!(
        daemon_pid(&repo.linked).is_none(),
        "the stopped worktree is still served"
    );
    assert!(alive(host), "the stop ended the host:\n{said}");
    assert_eq!(daemon_pid(&repo.main), Some(host));
    assert!(repo.files(&repo.main).contains("helpers.py"));
    assert!(
        said.contains(&host.to_string()),
        "the stop never said which process still serves the others:\n{said}"
    );

    // And the worktree is served again, by the same host, when next used.
    assert!(repo.files(&repo.linked).contains("helpers.py"));
    assert_eq!(daemon_pid(&repo.linked), Some(host));
}

#[test]
fn a_host_asked_to_let_one_worktree_go_keeps_the_others() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    // The second way to stop a worktree, for when its own endpoint is out of
    // reach: the host is asked on its own.
    let was_served = infigraph_core::daemon::host::ask_to_release(&repo.place(), &repo.linked)
        .expect("the host takes the request");
    assert!(was_served, "the host said it did not serve the worktree");
    assert!(
        support::eventually(Duration::from_secs(30), || daemon_pid(&repo.linked)
            .is_none()),
        "the worktree the host was asked to let go is still served"
    );
    assert!(alive(host), "letting one worktree go ended the host");
    assert_eq!(daemon_pid(&repo.main), Some(host));
    assert!(repo.files(&repo.main).contains("helpers.py"));
    // Asked again, the host says what is so: it does not serve it.
    assert!(
        support::eventually(Duration::from_secs(10), || {
            infigraph_core::daemon::host::serves(&repo.place(), &repo.linked) == Ok(false)
        }),
        "the host still lists the worktree it let go"
    );
    assert_eq!(
        infigraph_core::daemon::host::ask_to_release(&repo.place(), &repo.linked),
        Ok(false)
    );
}

#[test]
fn a_stop_that_waits_in_the_hosts_first_worktree_leaves_the_other_served() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    // The worktree the host was started for is one of its worktrees like
    // any other.
    let said = repo.run(&repo.main, &["daemon-stop", "--wait"]);
    assert!(daemon_pid(&repo.main).is_none(), "still served:\n{said}");
    assert!(alive(host), "the stop ended the host:\n{said}");
    assert!(
        said.contains("goes on serving"),
        "the stop never said the daemon goes on:\n{said}"
    );
    assert_eq!(daemon_pid(&repo.linked), Some(host));
    assert!(repo.files(&repo.linked).contains("helpers.py"));
}

#[test]
fn a_stop_that_waits_in_the_last_worktree_ends_the_daemon_and_says_so() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");

    let said = repo.run(&repo.main, &["daemon-stop", "--wait"]);
    // Back once the process has gone, as for a daemon of one worktree: there
    // is no other worktree for it to go on serving.
    assert!(!alive(host), "the host outlived the stop:\n{said}");
    assert!(
        said.contains("Daemon stopped and exited."),
        "the stop said the daemon goes on, and it has not:\n{said}"
    );
}

#[test]
fn a_worktree_whose_lock_file_was_removed_is_still_stopped() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    // A `git clean`, or a hand `rm`: the host still serves the worktree, and
    // its lock reads as free.
    std::fs::remove_file(watch_lock(&repo.linked)).unwrap();
    assert!(daemon_pid(&repo.linked).is_none());

    let said = repo.run(&repo.linked, &["daemon-stop", "--wait"]);
    assert!(
        !said.contains("No daemon running"),
        "the stop took a served worktree for one with no daemon:\n{said}"
    );
    assert_eq!(
        infigraph_core::daemon::host::serves(&repo.place(), &repo.linked),
        Ok(false),
        "the host still serves the worktree after a stop that waited:\n{said}"
    );
    assert!(alive(host), "the stop ended the host:\n{said}");
    assert_eq!(daemon_pid(&repo.main), Some(host));

    // Served again, with a lock again, when next used.
    assert!(repo.files(&repo.linked).contains("helpers.py"));
    assert_eq!(daemon_pid(&repo.linked), Some(host));
}

#[test]
fn a_host_is_found_after_the_setting_is_turned_off() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    // The host keeps the place it started with. A command that reads the
    // setting as off must not take the host for this worktree's own daemon,
    // and signal it.
    std::fs::write(
        repo.main.join(".infigraph/config.toml"),
        "[graph]\nshared_worktrees = false\n",
    )
    .unwrap();

    let said = repo.run(&repo.linked, &["daemon-stop", "--wait"]);
    assert!(daemon_pid(&repo.linked).is_none(), "still served:\n{said}");
    assert!(alive(host), "the stop ended the host:\n{said}");
    assert_eq!(daemon_pid(&repo.main), Some(host));
}

#[test]
fn a_daemon_of_one_worktree_is_stopped_as_before_once_the_setting_is_on() {
    let repo = repo(false);
    repo.run(&repo.main, &["index", "--no-embed"]);
    let own = daemon_pid(&repo.main).expect("the main worktree has a daemon");

    // Turned on under a daemon that serves one worktree: there is no host,
    // and the daemon is stopped the way it always was.
    std::fs::write(
        repo.main.join(".infigraph/config.toml"),
        "[graph]\nshared_worktrees = true\n",
    )
    .unwrap();

    let said = repo.run(&repo.main, &["daemon-stop", "--wait"]);
    assert!(!alive(own), "the daemon outlived the stop:\n{said}");
    assert!(said.contains("Daemon stopped and exited."), "{said}");
}

#[test]
fn a_restart_from_a_worktree_the_host_does_not_serve_replaces_it() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    repo.run(&repo.linked, &["daemon-stop", "--wait"]);
    assert!(daemon_pid(&repo.linked).is_none());
    assert!(alive(host));

    // Its next daemon would be handed to the old host: a restart that left
    // the host alone would have restarted nothing.
    let said = repo.run(&repo.linked, &["daemon-restart"]);
    assert!(!alive(host), "the old host is still running:\n{said}");
    assert!(
        said.contains("It hosted every worktree of this repository"),
        "the restart never said it stopped the others' daemon:\n{said}"
    );
    let next = support::eventually(Duration::from_secs(30), || {
        daemon_pid(&repo.linked).is_some_and(|pid| pid != host)
    });
    assert!(next, "no new daemon serves the restarted worktree:\n{said}");
}

#[test]
fn a_restart_in_one_worktree_replaces_the_host() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    let asked = std::time::Instant::now();
    let said = repo.run(&repo.linked, &["daemon-restart"]);
    let took = asked.elapsed();
    assert!(!alive(host), "the old host is still running:\n{said}");
    assert!(
        took < Duration::from_secs(10),
        "the restart took {took:?}:\n{said}"
    );
    assert!(
        said.contains("It hosted every worktree of this repository"),
        "the restart never said it stopped the others' daemon:\n{said}"
    );
    let next = support::eventually(Duration::from_secs(30), || {
        daemon_pid(&repo.linked).is_some_and(|pid| pid != host)
    });
    assert!(next, "no new daemon serves the restarted worktree:\n{said}");
    let next = daemon_pid(&repo.linked).unwrap();

    // The other worktree is served by the new host from its next command.
    assert!(repo.files(&repo.main).contains("helpers.py"));
    assert_eq!(daemon_pid(&repo.main), Some(next));
    let log = std::fs::read_to_string(repo.place().join("daemon.log"))
        .expect("the host kept a log beside the graph");
    assert!(!log.contains("hard exit"), "a host was cut short:\n{log}");
}

#[test]
fn the_host_goes_when_its_last_worktree_stops_and_the_next_command_starts_another() {
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");

    repo.run(&repo.main, &["daemon-stop"]);
    assert!(
        support::eventually(Duration::from_secs(30), || daemon_pid(&repo.main).is_none()),
        "the main worktree is still served"
    );
    assert!(alive(host), "stopping one worktree ended the host");
    assert_eq!(daemon_pid(&repo.linked), Some(host));
    assert!(repo.files(&repo.linked).contains("helpers.py"));

    repo.run(&repo.linked, &["daemon-stop"]);
    assert!(
        support::eventually(Duration::from_secs(30), || !alive(host)),
        "the host outlived its last worktree"
    );

    assert!(repo.files(&repo.main).contains("helpers.py"));
    let next = daemon_pid(&repo.main).expect("a command started a daemon again");
    assert_ne!(next, host);
}

/// A daemon of one worktree takes its fault record with it when it exits: a
/// record is live while its writer runs. A host lives on after it lets a
/// worktree go, so it removes the record it wrote there; left, it would
/// refuse that worktree's writes with no coordinator to clear it.
#[test]
fn a_host_that_lets_a_worktree_go_takes_its_fault_record_with_it() {
    use infigraph_core::daemon::fault;
    let repo = repo(true);
    repo.run(&repo.main, &["index", "--no-embed"]);
    repo.run(&repo.linked, &["index", "--no-embed"]);
    let host = daemon_pid(&repo.main).expect("the main worktree has a daemon");
    assert_eq!(daemon_pid(&repo.linked), Some(host));

    // What the host's coordinator for the linked worktree would have
    // written: a record that carries the host's own identity.
    let written_by_the_host = fault::DaemonFault {
        holder: infigraph_core::lockfile::read_holder(&infigraph_core::daemon::host::lock_path(
            &repo.place(),
        ))
        .expect("the host's lock names it"),
        class: fault::FaultClass::GrowthRefused,
        error: "a write was refused".to_string(),
        since: 1,
    };
    let dir = repo.linked.join(".infigraph");
    std::fs::write(
        fault::fault_path(&dir),
        serde_json::to_string(&written_by_the_host).unwrap(),
    )
    .unwrap();
    assert!(fault::live_fault(&dir).is_some(), "the record is not live");

    let said = repo.run(&repo.linked, &["daemon-stop", "--wait"]);
    assert!(alive(host), "the stop ended the host:\n{said}");
    assert!(
        fault::live_fault(&dir).is_none(),
        "the fault of a worktree the host let go still reads as live"
    );
    // Removed because the worktree was let go, not by a write that went
    // through meanwhile: the host says which.
    let log = std::fs::read_to_string(repo.place().join("daemon.log"))
        .expect("the host kept a log beside the graph");
    assert!(
        log.contains("forgot the GrowthRefused fault"),
        "the record went some other way:\n{log}"
    );
}
