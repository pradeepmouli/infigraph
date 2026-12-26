//! The docs executor and `clean_docs` (docs opt-in).

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use infigraph_core::docs_switch::{
    docs_enabled, docs_enabled_recorded, docs_store_path, lock_docs_op,
};
use infigraph_docs::ops::{
    ack_docs, clean_docs, index_docs, refresh_docs_if_enabled, stats_report,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

const POLL_MS_VAR: &str = "INFIGRAPH_WATCH_DOC_DAEMON_POLL_MS";

/// Holds `ENV_LOCK`, points `HOME` at an empty directory (so a developer's
/// `~/.infigraph/config.toml` cannot turn docs on), and clears the docs
/// variables. Restores all of it on drop, panics included.
struct Isolated {
    _lock: MutexGuard<'static, ()>,
    _home: tempfile::TempDir,
    orig_home: Option<std::ffi::OsString>,
}

impl Isolated {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        std::env::remove_var("INFIGRAPH_DOCS_ENABLED");
        Self {
            _lock: lock,
            _home: home,
            orig_home,
        }
    }
}

impl Isolated {
    /// The pinned `HOME`.
    fn home(&self) -> &std::path::Path {
        self._home.path()
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        std::env::remove_var(POLL_MS_VAR);
        match &self.orig_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }
}

fn an_ack(target: &str) -> infigraph_core::daemon_protocol::DocAck {
    infigraph_core::daemon_protocol::DocAck {
        target: target.to_string(),
        commit: "abc".to_string(),
        commit_time: 1_700_000_000,
        acked_at: 1_800_000_000,
    }
}

fn project_with_readme() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("README.md"),
        "# Hello\n\nThe zebra-crossing handbook.\n",
    )
    .unwrap();
    (tmp, root)
}

#[test]
fn index_docs_turns_docs_on_and_reports_real_counts() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();

    let stats = index_docs(&root, false).unwrap();

    assert_eq!(stats.files_indexed, 1, "{stats:?}");
    assert!(stats.files_scanned >= 1, "{stats:?}");
    assert!(stats.chunks_created >= 1, "{stats:?}");
    assert_eq!(stats.documents_in_store, 1, "{stats:?}");
    assert!(stats.chunks_in_store >= 1, "{stats:?}");
    assert_eq!(docs_enabled_recorded(&root), Some(true));
    assert!(docs_store_path(&root).exists());
}

#[test]
fn a_full_index_rebuilds_where_an_incremental_one_skips() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    index_docs(&root, false).unwrap();

    assert_eq!(index_docs(&root, false).unwrap().files_indexed, 0);
    assert_eq!(index_docs(&root, true).unwrap().files_indexed, 1);
}

#[test]
fn clean_docs_turns_docs_off_and_removes_the_store() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    index_docs(&root, false).unwrap();

    clean_docs(&root).unwrap();

    assert_eq!(docs_enabled_recorded(&root), Some(false));
    assert!(!docs_store_path(&root).exists());
    assert!(!root.join(".infigraph").join("docs_embeddings.bin").exists());
}

/// Review Focus 3: a docs operation already holding the lock (a watcher's
/// reindex, a `clean-docs`) runs to the end before `index_docs` touches the
/// store.
#[test]
fn index_docs_waits_for_a_docs_operation_already_running() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    let held = lock_docs_op(&root, Duration::from_secs(1)).unwrap();

    let r = root.clone();
    let indexing = std::thread::spawn(move || index_docs(&r, false));
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !indexing.is_finished(),
        "index_docs ran alongside another docs operation"
    );
    assert!(
        !docs_store_path(&root).exists(),
        "index_docs touched the store while it waited"
    );

    drop(held);
    assert_eq!(indexing.join().unwrap().unwrap().files_indexed, 1);
}

#[test]
fn request_index_docs_if_enabled_leaves_a_project_that_has_not_opted_in_alone() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    assert_eq!(
        infigraph_docs::ops::request_index_docs_if_enabled(&root).unwrap(),
        None
    );
    assert!(!root.join(".infigraph").exists());
}

#[test]
fn request_index_docs_without_the_daemon_runs_the_executor_here() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    let stats = infigraph_docs::ops::request_index_docs(&root, false).unwrap();
    assert_eq!(stats.files_indexed, 1);
    assert_eq!(docs_enabled_recorded(&root), Some(true));
}

/// Review Focus 3: `clean-docs` while the daemon's document sink is attached
/// and has a change pending. The switch goes off before the delete, and the
/// executor re-reads it under the docs lock, so nothing brings the store back.
#[test]
fn clean_docs_is_not_undone_by_an_attached_sink() {
    use infigraph_core::daemon_protocol::{WriteRequest, WriteResult};
    use infigraph_core::watch::sink::{PathChange, WatchBatch, WatchSink};
    use std::sync::Arc;

    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    index_docs(&root, false).unwrap();

    // The sink as the daemon builds it, its coordinator replaced by the
    // executor the coordinator would run.
    let run_root = root.clone();
    let submit = move |request: WriteRequest| {
        let files = match request {
            WriteRequest::IndexDocPaths {
                upserts,
                removals,
                whole,
            } => infigraph_docs::ops::index_doc_paths(&run_root, &upserts, &removals, whole)?,
            _ => 0,
        };
        anyhow::Ok(WriteResult::Ok {
            total_files: 0,
            indexed_files: files,
        })
    };
    let mut sink = infigraph_docs::watch::document_sink(&root, Arc::new(submit), 50);

    std::fs::write(root.join("second.md"), "# Second\n\nmore\n").unwrap();
    sink.accept(WatchBatch {
        changes: vec![("second.md".into(), PathChange::Created)],
        rescan: false,
    });
    // And a whole-tree pass, which is what a sink asks for on attaching.
    sink.accept(WatchBatch::rescan());
    clean_docs(&root).unwrap();
    std::thread::sleep(Duration::from_millis(2000));

    assert!(
        !docs_store_path(&root).exists(),
        "the sink recreated the store clean-docs removed"
    );
    assert_eq!(docs_enabled_recorded(&root), Some(false));
}

#[test]
fn open_existing_refuses_a_project_that_has_not_opted_in_and_creates_nothing() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    let err = infigraph_docs::DocIndex::open_existing(&root)
        .err()
        .expect("nothing to open");
    assert!(
        err.is::<infigraph_core::docs_switch::DocsNotIndexed>(),
        "{err}"
    );
    assert!(!root.join(".infigraph").exists());
}

#[test]
fn open_existing_refuses_an_opted_in_project_whose_store_is_missing() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
    assert!(infigraph_docs::DocIndex::open_existing(&root).is_err());
    assert!(
        !docs_store_path(&root).exists(),
        "a reader created the store"
    );
}

#[test]
fn open_existing_reads_an_opted_in_store() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    index_docs(&root, false).unwrap();
    let idx = infigraph_docs::DocIndex::open_existing(&root).unwrap();
    let hashes = idx.store().unwrap().get_doc_hashes().unwrap();
    assert!(hashes.contains_key("README.md"), "{hashes:?}");
}

/// `index-docs` racing `clean-docs`: the switch is recorded once the lock is
/// held, not before. Otherwise a `clean-docs` that got the lock first would
/// leave the store deleted and the switch on, and this run would then create
/// a store nobody asked to keep.
#[test]
fn index_docs_records_the_switch_only_once_it_holds_the_lock() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    let held = lock_docs_op(&root, Duration::from_secs(1)).unwrap();

    let r = root.clone();
    let indexing = std::thread::spawn(move || index_docs(&r, false));
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !docs_enabled(&root),
        "index_docs switched documents on before it held the lock"
    );

    drop(held);
    indexing.join().unwrap().unwrap();
    assert!(docs_enabled(&root));
}

/// A reader never repairs: `open_existing` holds only the shared docs lock,
/// so a corrupt store is reported, not wiped and rebuilt under it. The
/// writers (`index-docs`, the watcher) still repair, under the exclusive lock.
#[test]
fn a_reader_does_not_wipe_a_corrupt_index() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
    let store = docs_store_path(&root);
    std::fs::write(&store, b"not-a-valid-kuzu-database").unwrap();

    let err = match infigraph_docs::DocIndex::open_existing(&root) {
        Ok(_) => panic!("a corrupt index opened for reading"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("reindex-docs"), "{err}");
    assert_eq!(
        std::fs::read(&store).unwrap(),
        b"not-a-valid-kuzu-database",
        "the reader rewrote the store"
    );
}

/// The shared step of a group build for one repo: refresh the documents of a
/// repo that opted in, and leave any other alone (nothing created, nothing
/// switched on).
#[test]
fn a_group_refresh_skips_a_repo_that_has_not_opted_in() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    assert_eq!(refresh_docs_if_enabled(&root).unwrap(), 0);
    assert!(!root.join(".infigraph").exists());
    assert!(!docs_enabled(&root));
}

#[test]
fn a_group_refresh_indexes_a_repo_that_opted_in() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    index_docs(&root, false).unwrap();
    std::fs::write(
        root.join("second.md"),
        "# Second

A new page.
",
    )
    .unwrap();

    refresh_docs_if_enabled(&root).unwrap();

    let idx = infigraph_docs::DocIndex::open_existing(&root).unwrap();
    assert_eq!(idx.store().unwrap().stats().unwrap().document_count, 2);
}

/// An operation that would record the switch refuses the global-store root
/// before it takes any lock: taking `docs-op.lock` creates its directory,
/// and the home directory's `.infigraph/` is the store every project shares.
#[test]
fn the_executors_refuse_the_global_store_before_touching_it() {
    let _env = Isolated::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let store = root.join(".infigraph");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("registry.json"), b"{}").unwrap();
    std::fs::write(root.join("README.md"), "# Home\n").unwrap();

    assert!(index_docs(&root, false).is_err());
    assert!(clean_docs(&root).is_err());
    for name in ["docs-op.lock", "config.toml", "config.lock", "docs.kuzu"] {
        assert!(!store.join(name).exists(), "{name} was created");
    }
}

/// A pipeline plugin that fails costs a warning, and the warning has to reach
/// whoever ran `index-docs`: it is part of the stats the daemon replies with
/// and of the report both entry points print.
#[test]
fn a_failing_pipeline_plugin_is_reported_in_the_stats_and_the_report() {
    let env = Isolated::new();
    let dir = env.home().join(".infigraph/pipelines/broken");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        "[plugin]\nname = \"broken\"\nplugin_id = \"broken\"\n\
         command = [\"/nonexistent/infigraph-test-plugin\"]\ndetect_patterns = [\"zebra\"]\n",
    )
    .unwrap();
    let (_tmp, root) = project_with_readme();

    let stats = index_docs(&root, false).unwrap();

    assert_eq!(stats.files_indexed, 1, "{stats:?}");
    assert_eq!(stats.pipeline_warnings.len(), 1, "{stats:?}");
    assert!(stats.pipeline_warnings[0].contains("broken"), "{stats:?}");
    let report = stats_report("Document indexing", &stats, Duration::from_secs(1));
    assert!(report.contains(&stats.pipeline_warnings[0]), "{report}");
}

#[test]
fn a_clean_run_reports_no_warnings() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    let stats = index_docs(&root, false).unwrap();
    assert!(stats.pipeline_warnings.is_empty(), "{stats:?}");
    let report = stats_report("Document indexing", &stats, Duration::from_secs(1));
    assert!(!report.contains("arning"), "{report}");
}

/// #75: an empty document index has no `docs_embeddings.bin`, and that is
/// healthy. Only chunks with no embeddings beside them are a degraded mode.
#[test]
fn an_empty_document_index_is_not_reported_as_missing_embeddings() {
    let _env = Isolated::new();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let missing = |root: &std::path::Path| {
        infigraph_core::degraded::live::for_root(root)
            .iter()
            .any(|n| n.key == "doc-embeddings-missing")
    };

    let stats = index_docs(&root, false).unwrap();
    assert_eq!(stats.chunks_in_store, 0);
    assert!(!root.join(".infigraph/docs_embeddings.bin").exists());
    assert!(!missing(&root), "an empty index was reported as degraded");

    std::fs::write(root.join("README.md"), "# Hello\n\nThe zebra handbook.\n").unwrap();
    let stats = index_docs(&root, false).unwrap();
    assert!(stats.chunks_in_store > 0);
    assert!(
        !missing(&root),
        "indexed documents with embeddings are healthy"
    );
}

#[test]
fn ack_docs_writes_into_the_store_and_refuses_a_project_without_one() {
    let _iso = Isolated::new();
    let (_tmp, root) = project_with_readme();

    let err = ack_docs(&root, &[an_ack("src/a.py::f")], &[]).unwrap_err();
    assert!(
        err.is::<infigraph_core::docs_switch::DocsNotIndexed>(),
        "{err:#}"
    );
    assert!(
        !docs_store_path(&root).exists(),
        "an ack created the store it needed"
    );

    index_docs(&root, false).unwrap();
    let done = ack_docs(&root, &[an_ack("src/a.py::f"), an_ack("src/a.py::g")], &[]).unwrap();
    assert_eq!(done, (2, 0));
    let dropped = ack_docs(&root, &[], &["src/a.py::g".to_string()]).unwrap();
    assert_eq!(dropped, (0, 1));

    let index = infigraph_docs::DocIndex::open_existing(&root).unwrap();
    let held = index
        .store()
        .unwrap()
        .doc_acks(&["src/a.py::f".to_string(), "src/a.py::g".to_string()])
        .unwrap();
    assert_eq!(held.keys().collect::<Vec<_>>(), ["src/a.py::f"]);
}

#[test]
fn index_doc_paths_writes_only_what_it_names_and_only_while_docs_are_on() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/a.md"), "# A\n\nalpha\n").unwrap();
    std::fs::write(root.join("docs/b.md"), "# B\n\nbeta\n").unwrap();
    let say = |items: &[&str]| -> Vec<String> { items.iter().map(|s| s.to_string()).collect() };

    // Docs are off: nothing is written and no store appears.
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    assert_eq!(
        infigraph_docs::ops::index_doc_paths(&root, &say(&["docs/a.md"]), &[], false).unwrap(),
        0
    );
    assert!(!docs_store_path(&root).exists());

    // On: the paths named are indexed, the others are not.
    index_docs(&root, false).unwrap();
    std::fs::write(root.join("docs/a.md"), "# A\n\nalpha, revised\n").unwrap();
    std::fs::write(root.join("docs/b.md"), "# B\n\nbeta, revised\n").unwrap();
    assert_eq!(
        infigraph_docs::ops::index_doc_paths(&root, &say(&["docs/a.md"]), &[], false).unwrap(),
        1
    );
    let idx = infigraph_docs::DocIndex::open_existing(&root).unwrap();
    let hashes = idx.store().unwrap().get_doc_hashes().unwrap();
    let hash_of = |rel: &str| -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(std::fs::read(root.join(rel)).unwrap())
        )
    };
    assert_eq!(
        hashes["docs/a.md"],
        hash_of("docs/a.md"),
        "the named one is current"
    );
    assert_ne!(
        hashes["docs/b.md"],
        hash_of("docs/b.md"),
        "the other one was not touched"
    );
    drop(idx);

    // A removal that names a directory takes everything under it.
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    assert_eq!(
        infigraph_docs::ops::index_doc_paths(&root, &[], &say(&["docs"]), false).unwrap(),
        2,
        "both documents that were still stored under docs/"
    );
    let idx = infigraph_docs::DocIndex::open_existing(&root).unwrap();
    let ids: Vec<String> = idx
        .store()
        .unwrap()
        .get_doc_hashes()
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(ids, ["README.md"]);
}

#[test]
fn a_whole_tree_pass_from_the_watcher_never_opts_a_project_in() {
    let _env = Isolated::new();
    let (_tmp, root) = project_with_readme();
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();

    assert_eq!(
        infigraph_docs::ops::index_doc_paths(&root, &[], &[], true).unwrap(),
        0
    );

    assert_eq!(docs_enabled_recorded(&root), None);
    assert!(!docs_store_path(&root).exists());
}

/// One process can serve several projects. A documents index holds its
/// store open with a buffer pool and engine threads sized for one run at a
/// time, so the runs of different projects take turns; and a project that
/// waits for its turn does not hold its own docs lock meanwhile, which
/// would turn its readers away for another project's work.
#[test]
fn two_projects_index_their_documents_one_after_the_other() {
    use std::time::{Duration, Instant};
    let _env = Isolated::new();
    let (_tmp_a, first_root) = project_with_readme();
    let (_tmp_b, second_root) = project_with_readme();
    for root in [&first_root, &second_root] {
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    }
    // Every run takes this much longer, as a large document set does.
    std::env::set_var("INFIGRAPH_TEST_DOC_REINDEX_PAD_MS", "1500");
    let started = Instant::now();
    let run = |root: std::path::PathBuf| {
        std::thread::spawn(move || {
            index_docs(&root, false).unwrap();
            started.elapsed()
        })
    };

    let first = run(first_root.clone());
    std::thread::sleep(Duration::from_millis(400));
    let second = run(second_root.clone());
    std::thread::sleep(Duration::from_millis(400));
    let second_lock_was_free = infigraph_core::docs_switch::try_lock_docs_op(&second_root)
        .unwrap()
        .is_some();

    let (first_done, second_done) = (first.join().unwrap(), second.join().unwrap());
    std::env::remove_var("INFIGRAPH_TEST_DOC_REINDEX_PAD_MS");
    assert!(
        second_lock_was_free,
        "the second project held its docs lock while it waited for the first's run"
    );
    assert!(
        second_done >= first_done + Duration::from_millis(1400),
        "the two runs overlapped: the first ended at {first_done:?}, the second at {second_done:?}"
    );
}
