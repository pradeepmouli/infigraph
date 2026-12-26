//! Two write coordinators in one process, each serving one worktree of a
//! repository whose worktrees share one graph (`[graph] shared_worktrees`).
//!
//! This is the inside of the daemon that serves several worktrees: the
//! process that starts and stops coordinators comes after. Here the test is
//! the host.

#![cfg(unix)]
#![allow(dead_code)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::daemon::{start, start_with_docs, stop};
use infigraph_core::daemon::control::send_control;
use infigraph_core::daemon::read_protocol::{WatchAction, WatchRole};
use infigraph_core::daemon::writes::{submit, WriteOpts};
use infigraph_core::daemon_protocol::{WriteRequest, WriteResult};
use infigraph_core::graph::query_exec::QueryExec;
use infigraph_core::graph::remote_exec::RemoteExec;
use infigraph_core::graph::scope::view_scope_behind;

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
    main: PathBuf,
    linked: PathBuf,
}

/// A checkout and a linked worktree beside it, sharing switched on, in a
/// process that hosts both.
fn repo() -> Repo {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| tempfile::tempdir().unwrap());
    std::env::set_var("HOME", home.path());
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");
    infigraph_core::place::this_process_hosts_roots();

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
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
    std::fs::create_dir_all(main.join(".infigraph")).unwrap();
    // No cap on heavy jobs: the tests of this file run side by side under one
    // home, and a coordinator told to wait its turn for a drain would never
    // reach the lock the tests are about.
    for root in [&main, &linked] {
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        std::fs::write(
            root.join(".infigraph/config.toml"),
            "[graph]\nshared_worktrees = true\n\n[index]\nmax_background_jobs = 0\n",
        )
        .unwrap();
    }
    Repo {
        _tmp: tmp,
        main,
        linked,
    }
}

/// The files `root`'s daemon answers with, read as a client of that daemon
/// reads: through the root's own endpoint, in the view the graph names for
/// the root.
fn files_through_daemon(root: &Path) -> Option<Vec<String>> {
    let exec = RemoteExec::observer(root);
    let scope = view_scope_behind(&exec, root).ok()??;
    let in_view = scope.holds("f");
    let rows = exec
        .query_rows(&format!(
            "MATCH (f:File) WHERE {in_view} RETURN f.id ORDER BY f.id"
        ))
        .ok()?;
    Some(
        rows.into_iter()
            .filter_map(|row| row.into_iter().next())
            .map(|id| id.trim_matches('"').to_string())
            .collect(),
    )
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("never happened: {what}");
}

/// Wait until neither daemon has work in flight and nothing was written
/// between two looks, so that what a test reads next is not half of a drain.
fn quiet(roots: &[&Path]) {
    let look = |roots: &[&Path]| {
        let busy = roots.iter().any(|root| {
            infigraph_core::daemon::control::query_status(root)
                .map(|status| status.work_in_flight)
                .unwrap_or(true)
        });
        (!busy).then(|| generations(roots[0]))
    };
    let mut last = None;
    eventually("the daemons come to rest", || {
        let now = look(roots);
        let rested = now.is_some() && now == last;
        last = now;
        rested
    });
}

fn has(files: &Option<Vec<String>>, name: &str) -> bool {
    files
        .as_ref()
        .is_some_and(|files| files.iter().any(|f| f.ends_with(name)))
}

#[test]
fn two_coordinators_on_one_graph_each_answer_for_their_own_worktree() {
    let repo = repo();
    let main = start(&repo.main);
    let linked = start(&repo.linked);

    std::fs::write(
        repo.linked.join("app/only_linked.py"),
        "def here():\n    return 1\n",
    )
    .unwrap();
    std::fs::write(
        repo.main.join("app/only_main.py"),
        "def there():\n    return 2\n",
    )
    .unwrap();

    eventually("each daemon indexes its own new file", || {
        has(&files_through_daemon(&repo.linked), "only_linked.py")
            && has(&files_through_daemon(&repo.main), "only_main.py")
    });
    let in_main = files_through_daemon(&repo.main);
    let in_linked = files_through_daemon(&repo.linked);
    assert!(!has(&in_main, "only_linked.py"), "{in_main:?}");
    assert!(!has(&in_linked, "only_main.py"), "{in_linked:?}");
    assert!(has(&in_main, "helpers.py") && has(&in_linked, "helpers.py"));

    let graph = repo.main.join(".git").join("infigraph");
    assert!(graph.join(infigraph_core::graph::names::STEM).exists());
    assert!(!repo
        .linked
        .join(".infigraph")
        .join(infigraph_core::graph::names::STEM)
        .exists());

    // One worktree's coordinator stops; the other goes on writing.
    stop(main);
    std::fs::write(
        repo.linked.join("app/after.py"),
        "def later():\n    return 3\n",
    )
    .unwrap();
    eventually(
        "the remaining daemon indexes after the other stopped",
        || has(&files_through_daemon(&repo.linked), "after.py"),
    );
    stop(linked);
}

/// Each view's count of its own writes, by the root it is registered for.
fn generations(root: &Path) -> std::collections::BTreeMap<String, i64> {
    RemoteExec::observer(root)
        .query_rows("MATCH (v:View) RETURN v.root, v.ast_generation")
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row[0].trim_matches('"').to_string(),
                row[1].trim_matches('"').parse().unwrap(),
            )
        })
        .collect()
}

fn identity(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

/// A full reindex asked of one worktree's daemon builds nothing aside and
/// swaps nothing: the file is the other worktree's too.
#[test]
fn a_full_reindex_through_one_daemon_leaves_the_other_worktree_as_it_was() {
    let repo = repo();
    let main = start(&repo.main);
    let linked = start(&repo.linked);
    std::fs::write(
        repo.linked.join("app/only_linked.py"),
        "def here():\n    return 1\n",
    )
    .unwrap();
    eventually("both worktrees are indexed", || {
        let (in_main, in_linked) = (
            files_through_daemon(&repo.main),
            files_through_daemon(&repo.linked),
        );
        has(&in_linked, "only_linked.py")
            && has(&in_linked, "main.py")
            && has(&in_main, "helpers.py")
            && has(&in_main, "main.py")
    });
    quiet(&[&repo.main, &repo.linked]);
    // What was built from the view beside the checkout is the daemon's to
    // keep in line, not the rebuild's to remove.
    let scratch = repo.main.join(".infigraph/scip-tmp/kept");
    std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
    std::fs::write(&scratch, "").unwrap();
    let graph = repo
        .main
        .join(".git")
        .join("infigraph")
        .join(infigraph_core::graph::names::STEM);
    let before = identity(&graph);
    let linked_before = files_through_daemon(&repo.linked);
    let (main_key, linked_key) = (
        repo.main.to_str().unwrap().to_string(),
        repo.linked.to_str().unwrap().to_string(),
    );
    let written_before = generations(&repo.main);

    let reply = submit(
        &repo.main,
        &WriteRequest::FullReindex,
        WriteOpts {
            timeout: Duration::from_secs(120),
            cancel: None,
            on_slot_wait: None,
        },
    )
    .expect("the daemon answers");
    assert!(
        matches!(reply, WriteResult::FullReindexOk { .. }),
        "{reply:?}"
    );

    assert_eq!(identity(&graph), before, "the shared file was replaced");
    let written = generations(&repo.main);
    assert!(
        written[&main_key] > written_before[&main_key],
        "the worktree's rows were not written again: {written_before:?} then {written:?}"
    );
    assert_eq!(
        written[&linked_key], written_before[&linked_key],
        "the other worktree's view was written"
    );
    assert!(
        !repo
            .main
            .join(".infigraph")
            .join(infigraph_core::graph::names::REBUILDING)
            .exists(),
        "a graph was built aside"
    );
    assert!(scratch.exists(), "the checkout's own files were removed");
    assert!(
        !repo
            .main
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM)
            .exists(),
        "a graph of the checkout's own was built"
    );
    assert_eq!(files_through_daemon(&repo.linked), linked_before);
    let in_main = files_through_daemon(&repo.main);
    assert!(has(&in_main, "helpers.py"), "{in_main:?}");
    assert!(!has(&in_main, "only_linked.py"), "{in_main:?}");

    // And both go on writing.
    std::fs::write(repo.main.join("app/after.py"), "def a():\n    return 3\n").unwrap();
    std::fs::write(
        repo.linked.join("app/after2.py"),
        "def b():\n    return 4\n",
    )
    .unwrap();
    eventually("both daemons index after the full reindex", || {
        has(&files_through_daemon(&repo.main), "after.py")
            && has(&files_through_daemon(&repo.linked), "after2.py")
    });
    stop(main);
    stop(linked);
}

/// While another worktree's work holds the graph's index lock, a
/// coordinator's loop keeps answering: it asks for the lock and comes back,
/// it does not sit on it.
#[test]
fn a_coordinator_answers_while_another_worktree_holds_the_index_lock() {
    let repo = repo();
    let main = start(&repo.main);
    eventually("the worktree is indexed", || {
        has(&files_through_daemon(&repo.main), "helpers.py")
    });
    quiet(&[&repo.main]);

    let held = infigraph_core::ops::begin_index_op(
        &repo.linked,
        "another worktree",
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(matches!(
        held,
        infigraph_core::ops::IndexOpOutcome::Acquired(_)
    ));
    std::fs::write(repo.main.join("app/queued.py"), "def q():\n    return 5\n").unwrap();
    // Long enough for the change to be seen and its drain to be tried.
    std::thread::sleep(Duration::from_secs(2));
    for _ in 0..3 {
        let asked = std::time::Instant::now();
        send_control(&repo.main, WatchRole::Code, WatchAction::Start).expect("control answers");
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "the loop was parked on the index lock for {:?}",
            asked.elapsed()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(!has(&files_through_daemon(&repo.main), "queued.py"));
    drop(held);
    eventually("the queued change is indexed once the lock is free", || {
        has(&files_through_daemon(&repo.main), "queued.py")
    });
    stop(main);
}

/// A search asked of a worktree's daemon finds that worktree's symbols, not
/// those of whichever worktree came first.
#[test]
fn a_search_through_a_daemon_reads_its_own_worktrees_symbols() {
    let repo = repo();
    let main = start(&repo.main);
    let linked = start(&repo.linked);
    std::fs::write(
        repo.linked.join("app/only_linked.py"),
        "def zebra_crossing_marker():\n    return 1\n",
    )
    .unwrap();
    eventually("the linked worktree's file is indexed", || {
        has(&files_through_daemon(&repo.linked), "only_linked.py")
    });
    let found = |root: &Path| {
        let request = infigraph_core::search::service::SearchRequest::from_args(
            infigraph_core::search::service::SearchMode::Symbols,
            &serde_json::json!({"query": "zebra_crossing_marker"}),
        )
        .unwrap();
        infigraph_core::daemon::search::symbols(root, request)
            .map(|reply| reply.text)
            .unwrap_or_else(|e| format!("error: {e:#}"))
    };
    let in_linked = found(&repo.linked);
    assert!(in_linked.contains("zebra_crossing_marker"), "{in_linked}");
    let in_main = found(&repo.main);
    assert!(!in_main.contains("zebra_crossing_marker"), "{in_main}");
    stop(main);
    stop(linked);
}

/// A status asked of one worktree's daemon lists that worktree's troubles,
/// not those the same process reports for the other worktree.
#[test]
fn a_status_reply_carries_only_its_own_worktrees_notices() {
    let repo = repo();
    let main = start(&repo.main);
    let linked = start(&repo.linked);
    infigraph_core::degraded::live::set(
        &repo.linked,
        infigraph_core::degraded::DegradedMode::HnswMissing,
    );
    let keys = |root: &Path| -> Vec<String> {
        infigraph_core::daemon::control::query_status(root)
            .expect("status answers")
            .degraded
            .into_iter()
            .map(|notice| notice.key)
            .collect()
    };
    let of_linked = keys(&repo.linked);
    assert!(
        of_linked.iter().any(|k| k == "hnsw-missing"),
        "{of_linked:?}"
    );
    let of_main = keys(&repo.main);
    assert!(!of_main.iter().any(|k| k == "hnsw-missing"), "{of_main:?}");
    stop(main);
    stop(linked);
}

/// A reader that could not ask which view is its worktree's does not fall
/// back to the first view of a graph that may hold several worktrees.
#[test]
fn a_reader_that_cannot_ask_for_its_view_is_refused_where_worktrees_share() {
    let repo = repo();
    let err = infigraph_core::graph::scope::scope_when_unasked(&repo.linked)
        .expect_err("view 0 is another worktree's");
    assert!(err.to_string().contains("could not be asked"), "{err:#}");
    // No daemon serves this worktree, so there is nothing to ask.
    let unasked =
        infigraph_core::graph::observe::ObservedGraph::Daemon(RemoteExec::observer(&repo.linked))
            .with_query(|_| ())
            .expect_err("the read went ahead in some view");
    assert!(
        format!("{unasked:#}").contains("could not be asked"),
        "{unasked:#}"
    );
}

/// A graph of one checkout that a dead writer left behind is rebuilt by its
/// daemon. The file worktrees share is not: each coordinator scans its own
/// worktree instead, and the marker stays for a rebuild that keeps them all.
#[test]
fn a_recovery_marker_on_a_shared_graph_replaces_no_file() {
    let repo = repo();
    let main = start(&repo.main);
    let linked = start(&repo.linked);
    eventually("both worktrees are indexed", || {
        has(&files_through_daemon(&repo.main), "main.py")
            && has(&files_through_daemon(&repo.linked), "main.py")
    });
    quiet(&[&repo.main, &repo.linked]);
    let place = repo.main.join(".git").join("infigraph");
    let graph = place.join(infigraph_core::graph::names::STEM);
    let before = identity(&graph);

    infigraph_core::recovery::mark_recovery_needed(&place, 1, Path::new("/nowhere")).unwrap();
    // Several ticks of both coordinators.
    std::thread::sleep(Duration::from_secs(2));
    quiet(&[&repo.main, &repo.linked]);

    assert_eq!(identity(&graph), before, "the shared file was replaced");
    assert!(
        infigraph_core::recovery::pending_recovery(&place),
        "the marker was cleared by a coordinator that rebuilt nothing"
    );
    for root in [&repo.main, &repo.linked] {
        assert!(
            !root
                .join(".infigraph")
                .join(infigraph_core::graph::names::REBUILDING)
                .exists(),
            "a rebuild was started"
        );
        assert!(has(&files_through_daemon(root), "main.py"));
    }
    stop(main);
    stop(linked);
}

/// A documents index that takes `delay`, whatever it is asked.
struct SlowDocs {
    delay: Duration,
}

impl infigraph_core::daemon::DocsHandle for SlowDocs {
    fn control(&self, _action: WatchAction) -> Result<(), String> {
        Ok(())
    }
    fn is_running(&self) -> bool {
        false
    }
    fn is_busy(&self) -> bool {
        false
    }
    fn index_docs(
        &self,
        _full: bool,
    ) -> Result<infigraph_core::daemon_protocol::DocIndexStats, String> {
        std::thread::sleep(self.delay);
        Ok(infigraph_core::daemon_protocol::DocIndexStats {
            files_indexed: 7,
            ..Default::default()
        })
    }
    fn index_doc_paths(
        &self,
        upserts: &[String],
        _removals: &[String],
        _whole: bool,
    ) -> Result<usize, String> {
        Ok(upserts.len())
    }
    fn ack_docs(
        &self,
        acks: &[infigraph_core::daemon_protocol::DocAck],
        drop: &[String],
    ) -> Result<(usize, usize), String> {
        Ok((acks.len(), drop.len()))
    }
}

/// A daemon of one worktree gives a documents write 20 s after a stop and
/// then leaves it to end with the process. The process of a coordinator on a
/// shared graph goes on, serving the other worktrees, so the write would go
/// on too, in a worktree that reads as let go: such a coordinator returns
/// only once the write has.
#[test]
fn a_stopped_coordinator_on_a_shared_graph_waits_for_its_documents_write() {
    let repo = repo();
    // Well past the 20 s a stop gives a documents write, counted from the
    // stop: the write has run for a second by then.
    let delay = Duration::from_secs(28);
    let main = start_with_docs(&repo.main, Some(std::sync::Arc::new(SlowDocs { delay })));

    let asked = std::time::Instant::now();
    let client = {
        let root = repo.main.clone();
        std::thread::spawn(move || {
            submit(
                &root,
                &WriteRequest::IndexDocs { full: true },
                WriteOpts {
                    timeout: Duration::from_secs(120),
                    cancel: None,
                    on_slot_wait: None,
                },
            )
        })
    };
    // Let the write start before the stop.
    std::thread::sleep(Duration::from_secs(1));
    stop(main);
    let stopped_after = asked.elapsed();

    let reply = client.join().unwrap();
    assert!(
        matches!(&reply, Ok(WriteResult::DocsIndexed(stats)) if stats.files_indexed == 7),
        "the write was given up on: {reply:?}"
    );
    assert!(
        stopped_after >= delay,
        "the coordinator returned after {stopped_after:?}, under a write of {delay:?}"
    );
}

/// The search and vector caches are the process's. A coordinator may empty
/// them on the last-client rule only when no coordinator of the process has
/// a client, so each one's clients have to be known to the process.
#[test]
fn a_coordinators_client_is_known_to_the_process() {
    use infigraph_core::daemon::liveness::{other_coordinators_unused, Liveness};
    let repo = repo();
    let main = start(&repo.main);

    infigraph_core::daemon::lease::hold(&repo.main);
    let another = Liveness::new();
    eventually("the coordinator's client is counted", || {
        !other_coordinators_unused(&another)
    });

    stop(main);
}
