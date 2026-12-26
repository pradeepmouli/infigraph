//! A burst of saves costs one embeddings update, not one per reindex, and a
//! deleted file loses its vectors without waiting for some other edit.
//!
//! A real daemon watching a real project, with `[embed] settle_secs` lowered
//! through its environment variable. Its log is a file here, because the
//! `[embeddings] updated` lines are what is counted.

mod support;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use support::{assert_ok, eventually, infigraph, run, Daemon};

fn start(root: &Path, home: &Path, settle_secs: u64) -> Daemon {
    let index = run(root, home, infigraph_core::LOCAL_BACKEND, &["index"]);
    assert_ok(&index, "bootstrap index");
    let log = std::fs::File::create(home.join("daemon.log")).unwrap();
    let daemon = Daemon(
        infigraph()
            .args(["daemon", "--debounce", "50"])
            .current_dir(root)
            .env("HOME", home)
            .env(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND)
            .env("INFIGRAPH_EMBED_SETTLE_SECS", settle_secs.to_string())
            .env_remove("INFIGRAPH_DOCS_ENABLED")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    assert!(
        infigraph_core::daemon::lifecycle::wait_for_daemon_ready(
            &root.join(".infigraph").join("watch.lock"),
            Duration::from_secs(30)
        ),
        "the daemon never took watch.lock"
    );
    daemon
}

fn log(home: &Path) -> String {
    std::fs::read_to_string(home.join("daemon.log")).unwrap_or_default()
}

/// The updates that wrote `embeddings.bin`: the ones that leave a line.
fn updates(home: &Path) -> usize {
    log(home).matches("[embeddings] updated").count()
}

fn has_vector(root: &Path, id: &str) -> bool {
    infigraph_core::embed::load_embedding_hashes(&root.join(".infigraph").join("embeddings.bin"))
        .unwrap_or_default()
        .iter()
        .any(|(stored, _)| stored == id)
}

/// Saves new functions into `file` until the daemon's file watch, which is
/// registered a moment after `watch.lock` is taken, has seen one.
///
/// Each save gets several times the settle period: from the write to the
/// vector is the watcher's 1s window, the 2s settle and the update itself,
/// 3.7 to 4.0s on an idle Linux machine, and a save that has not made it by
/// then is replaced by the next one and never does.
fn wait_until_watched(root: &Path, home: &Path) {
    let mut n = 0;
    assert!(
        eventually(Duration::from_secs(120), || {
            n += 1;
            std::fs::write(root.join("warm.py"), format!("def warm_{n}():\n    pass\n")).unwrap();
            eventually(Duration::from_secs(20), || {
                has_vector(root, &format!("warm.py::warm_{n}"))
            })
        }),
        "the daemon never embedded a save; its log:\n{}",
        log(home)
    );
}

/// Returns once the daemon has logged `at_least` updates and then logged no
/// other for three seconds, longer than the settle period these tests give it.
/// A vector is on disk before its update's log line is printed, so a count
/// taken the moment `has_vector` turns true can miss the update that made it
/// (and a later count then takes it for its own, or finds none).
fn wait_until_updates_are_quiet(home: &Path, at_least: usize) {
    let (mut last, mut quiet) = (updates(home), 0);
    for _ in 0..150 {
        std::thread::sleep(Duration::from_millis(200));
        let now = updates(home);
        if now == last {
            quiet += 1;
        } else {
            (last, quiet) = (now, 0);
        }
        if now >= at_least && quiet >= 15 {
            return;
        }
    }
    panic!(
        "the daemon's embeddings updates never went quiet:\n{}",
        log(home)
    );
}

#[test]
fn a_burst_of_saves_is_one_embeddings_update_and_a_deletion_is_not_forgotten() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (root, home) = (project.path(), home.path());
    std::fs::write(root.join("busy.py"), "def start():\n    pass\n").unwrap();
    std::fs::write(root.join("gone.py"), "def gone():\n    pass\n").unwrap();
    let _daemon = start(root, home, 2);
    wait_until_watched(root, home);
    wait_until_updates_are_quiet(home, 1);

    // Twenty saves, each a new symbol, each far enough from the last to be
    // reindexed by itself and close enough not to settle.
    let before = updates(home);
    let mut source = String::from("def start():\n    pass\n");
    for n in 0..20 {
        source.push_str(&format!("\ndef save_{n}():\n    pass\n"));
        std::fs::write(root.join("busy.py"), &source).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    assert!(
        eventually(Duration::from_secs(20), || has_vector(
            root,
            "busy.py::save_19"
        )),
        "the last save was never embedded; the daemon's log:\n{}",
        log(home)
    );
    assert!((0..20).all(|n| has_vector(root, &format!("busy.py::save_{n}"))));
    wait_until_updates_are_quiet(home, before + 1);
    assert_eq!(
        updates(home) - before,
        1,
        "the burst is one update; the daemon's log:\n{}",
        log(home)
    );

    // Nothing is reindexed by a deletion, so nothing else asks for an update.
    assert!(has_vector(root, "gone.py::gone"));
    std::fs::remove_file(root.join("gone.py")).unwrap();
    assert!(
        eventually(Duration::from_secs(20), || !has_vector(
            root,
            "gone.py::gone"
        )),
        "the deleted file kept its vector; the daemon's log:\n{}",
        log(home)
    );
}
