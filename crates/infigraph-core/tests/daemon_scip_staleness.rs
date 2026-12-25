//! The daemon's write coordinator re-runs SCIP enrichment on its own when
//! the graph's AST generation has drifted past its SCIP generation by more
//! than `INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD` (R3.3.4 follow-up). This
//! drives `run_write_coordinator` in-process with a fake `on_full_reindex`
//! callback that only records what it was asked to enrich.

use sha2::Digest;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use infigraph_core::graph::{GraphBackend, GraphStore, KuzuBackend};
use infigraph_core::model::FileExtraction;

/// A project whose graph has one Rust module, `scip_generation = 1`, and
/// `ast_generation` three bumps further along -- 3 generations behind.
fn stale_project() -> tempfile::TempDir {
    let project_dir = tempfile::tempdir().unwrap();
    let infigraph_dir = project_dir.path().join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);

    // The file is on disk and the graph holds its real hash: the daemon's
    // start-up true-up hash-diffs the tree, and a file it found missing
    // would be dropped from the graph, leaving no language to enrich.
    let source = b"pub fn f() {}\n";
    std::fs::create_dir_all(project_dir.path().join("src")).unwrap();
    std::fs::write(project_dir.path().join("src/lib.rs"), source).unwrap();
    let content_hash = format!("{:x}", sha2::Sha256::digest(source));

    {
        let backend = KuzuBackend::open(&graph_path).unwrap();
        backend
            .upsert_files_bulk(
                &[FileExtraction {
                    file: "src/lib.rs".to_string(),
                    language: "rust".to_string(),
                    content_hash: content_hash.clone(),
                    symbols: vec![],
                    relations: vec![],
                    statements: vec![],
                }],
                true,
            )
            .unwrap();
    }
    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, infigraph_core::graph::Scope::SOLE, None)
            .unwrap();
        for _ in 0..3 {
            store
                .bump_ast_generation_conn(&conn, &lock, infigraph_core::graph::Scope::SOLE)
                .unwrap();
        }
    }
    project_dir
}

type Calls = Arc<Mutex<Vec<infigraph_core::daemon::ScipEnrichJob>>>;

/// Runs the write coordinator on `root` in its own thread, with a fake
/// `on_full_reindex` that only records what it was asked to enrich.
fn start_coordinator(
    root: &std::path::Path,
    calls: &Calls,
) -> (
    mpsc::Sender<()>,
    std::thread::JoinHandle<anyhow::Result<()>>,
) {
    start_coordinator_bumping(root, calls, 0)
}

/// [`start_coordinator`], except that the first enrichment request submits
/// `bumps` new files through the coordinator's own write path. Each new file
/// is one AST generation, so the test can move the generation while the
/// coordinator runs, with no second handle on the graph.
fn start_coordinator_bumping(
    root: &std::path::Path,
    calls: &Calls,
    bumps: usize,
) -> (
    mpsc::Sender<()>,
    std::thread::JoinHandle<anyhow::Result<()>>,
) {
    let calls_for_cb = Arc::clone(calls);
    let on_full_reindex: Arc<infigraph_core::daemon::FullReindexCallback> =
        Arc::new(move |root, job, token, submit| {
            let call = {
                let mut recorded = calls_for_cb.lock().unwrap();
                recorded.push(job);
                recorded.len()
            };
            if call == 1 {
                for i in 0..bumps {
                    let path = root.join(format!("src/bump_{i}.rs"));
                    std::fs::write(&path, format!("pub fn bump_{i}() {{}}\n")).unwrap();
                    submit
                        .submit(
                            infigraph_core::daemon_protocol::WriteRequest::Index {
                                paths: Some(vec![path]),
                            },
                            &token,
                        )
                        .expect("the coordinator serves a bump write");
                }
            }
        });

    let (stop_tx, stop_rx) = mpsc::channel();
    let daemon_token = tokio_util::sync::CancellationToken::new();
    let root = root.to_path_buf();

    let handle = std::thread::spawn(move || {
        infigraph_core::daemon::run_write_coordinator(
            &root,
            || Ok(infigraph_languages::bundled_registry().unwrap()),
            50,
            stop_rx,
            |_evt| {},
            0,
            None::<fn(&infigraph_core::IndexResult)>,
            true,
            Some(on_full_reindex),
            &daemon_token,
            None,
            None,
        )
    });
    (stop_tx, handle)
}

/// The tests below set process-wide environment variables.
static ENV: Mutex<()> = Mutex::new(());

#[test]
fn coordinator_triggers_scip_enrichment_once_when_staleness_exceeds_threshold() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = stale_project();

    // Precondition: the fixture really is what the coordinator will see.
    {
        let graph_path = project_dir
            .path()
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM);
        let backend = KuzuBackend::open_read_only(&graph_path).unwrap();
        assert_eq!(
            backend.distinct_languages().unwrap(),
            vec!["rust".to_string()]
        );
        let ast = backend.current_ast_generation().unwrap();
        let scip = backend.current_scip_generation().unwrap();
        assert_eq!(scip, 1);
        assert!(ast - scip >= 2, "ast={ast} scip={scip}");
    }

    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(project_dir.path(), &calls);

    // The coordinator builds the full language registry before its loop
    // starts (seconds in a debug build), and the check then waits out one
    // interval -- so poll to a deadline rather than sleep a fixed time.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while calls.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no enrichment request within 20s of starting the coordinator"
        );
        assert!(!handle.is_finished(), "coordinator exited early");
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(
            recorded.len(),
            1,
            "expected exactly one enrichment request, got {recorded:?}"
        );
        assert_eq!(recorded[0].languages, vec!["rust".to_string()]);
        // The job carries the generation enrichment started from, so the
        // import can stamp that rather than whatever the graph is at by the
        // time the indexers finish (see `stamp_scip_generation_conn`).
        assert_eq!(recorded[0].ast_generation, 4, "1 upsert + 3 bumps");
    }

    // The fake callback never bumps scip_generation, so the gap is still
    // over threshold -- but the graph hasn't moved since the attempt, so
    // further checks must not keep re-running the (expensive) indexers.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "enrichment was retried without any new graph write"
    );

    stop_tx.send(()).unwrap();
    handle
        .join()
        .unwrap()
        .expect("coordinator loop returned an error instead of a clean shutdown");

    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
}

/// A project with no drift at all (SCIP and AST generations equal) whose SCIP
/// import ledger is behind the current revision: the one case only the revision
/// replay can answer. The ledger is a copy of a live one from before revisions.
fn replayable_project() -> tempfile::TempDir {
    let project_dir = tempfile::tempdir().unwrap();
    let infigraph_dir = project_dir.path().join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);

    let source = b"pub fn f() {}\n";
    std::fs::create_dir_all(project_dir.path().join("src")).unwrap();
    std::fs::write(project_dir.path().join("src/lib.rs"), source).unwrap();
    let content_hash = format!("{:x}", sha2::Sha256::digest(source));

    {
        let backend = KuzuBackend::open(&graph_path).unwrap();
        backend
            .upsert_files_bulk(
                &[FileExtraction {
                    file: "src/lib.rs".to_string(),
                    language: "rust".to_string(),
                    content_hash: content_hash.clone(),
                    symbols: vec![],
                    relations: vec![],
                    statements: vec![],
                }],
                true,
            )
            .unwrap();
    }
    {
        // Stamped at the current AST generation, with no bump after: no drift.
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, infigraph_core::graph::Scope::SOLE, None)
            .unwrap();
    }
    std::fs::write(
        infigraph_dir.join("scip-imports.json"),
        r#"{
          "rust-analyzer": {"hash": 5536960326523201910, "scip_generation": 1},
          "scip-go": {"hash": 181646230573971328, "scip_generation": 1},
          "scip-python": {"hash": 16813754624391336735, "scip_generation": 1},
          "scip-typescript": {"hash": 4920164732017185868, "scip_generation": 1}
        }"#,
    )
    .unwrap();
    project_dir
}

/// No drift, but the ledger is behind: the coordinator replays the behind
/// language that the project has, exactly once. The fake callback never updates
/// the ledger, so further checks must not rerun it at the same AST generation.
#[test]
fn coordinator_replays_a_behind_ledger_once_without_any_drift() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = replayable_project();

    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(project_dir.path(), &calls);

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while calls.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no replay request within 20s of starting the coordinator"
        );
        assert!(!handle.is_finished(), "coordinator exited early");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(2500));
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(
            recorded.len(),
            1,
            "a replay runs once per AST generation, got {recorded:?}"
        );
        assert_eq!(recorded[0].languages, vec!["rust".to_string()]);
        assert_eq!(
            recorded[0].ast_generation, 1,
            "no drift: the generation it stamps"
        );
    }

    stop_tx.send(()).unwrap();
    handle
        .join()
        .unwrap()
        .expect("coordinator loop returned an error instead of a clean shutdown");

    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
}

/// The replay waits out the threshold. The first attempt makes one write
/// through the coordinator, which moves the AST generation by a few steps (a
/// single file write is several generations here), so the threshold is set
/// above that movement: the generation moves, but less than the threshold, and
/// no second attempt may start. A threshold at or below the write's own movement
/// would let the drift rule fire legitimately, which is not what this pins.
#[test]
fn a_replay_does_not_repeat_before_the_threshold_of_generations() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = replayable_project();
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "10");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator_bumping(project_dir.path(), &calls, 1);

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while calls.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no replay request within 20s of starting the coordinator"
        );
        assert!(!handle.is_finished(), "coordinator exited early");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Several checks at a generation one below the threshold.
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "a replay may not repeat before the threshold's worth of generations"
    );
    let first_ast = calls.lock().unwrap()[0].ast_generation;

    stop_tx.send(()).unwrap();
    handle
        .join()
        .unwrap()
        .expect("coordinator loop returned an error instead of a clean shutdown");

    // The bump really happened: the generation is one past the attempt.
    let graph_path = project_dir
        .path()
        .join(".infigraph")
        .join(infigraph_core::graph::names::STEM);
    let backend = KuzuBackend::open_read_only(&graph_path).unwrap();
    let moved = backend.current_ast_generation().unwrap() - first_ast;
    assert!(
        moved > 0 && moved < 10,
        "the write must move the generation, but by less than the threshold: moved {moved}"
    );

    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
}

/// The threshold's worth of generations moves the replay due again. The first
/// attempt bumps the generation by the full threshold. A second request then
/// appears, and no third follows at that generation. This second request can
/// also be the drift rule firing at the same gap, which is why the lower bound
/// is pinned by the test above and by the pure-function test.
#[test]
fn a_replay_is_due_again_once_the_threshold_of_generations_has_passed() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = replayable_project();
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator_bumping(project_dir.path(), &calls, 2);

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while calls.lock().unwrap().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "no second request within 30s of the threshold being reached"
        );
        assert!(!handle.is_finished(), "coordinator exited early");
        std::thread::sleep(Duration::from_millis(100));
    }
    // The invariant, not an exact count: every attempt is stamped at the AST
    // generation it started from, and consecutive attempts are at least the
    // threshold apart. The drift rule shares that spacing, so it may add an
    // attempt where the generation has moved the threshold on; it may not add
    // one sooner, and nothing may start while the generation stands still.
    std::thread::sleep(Duration::from_millis(2500));
    let gens: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.ast_generation)
        .collect();
    assert!(gens.len() >= 2, "{gens:?}");
    for pair in gens.windows(2) {
        assert!(
            pair[1] - pair[0] >= 2,
            "two attempts less than the threshold apart: {gens:?}"
        );
    }
    let settled = calls.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        calls.lock().unwrap().len(),
        settled,
        "a request started with the generation standing still"
    );

    stop_tx.send(()).unwrap();
    handle
        .join()
        .unwrap()
        .expect("coordinator loop returned an error instead of a clean shutdown");

    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
}

/// The same drifted graph, and the trigger would fire at once -- but the
/// daemon has just started, and a restart, the true-up and an editing burst
/// settle first. The positive test above sees its request within 20s with the
/// grace at 0, so a quiet 6s here is a real wait, not a coordinator that never
/// got going.
#[test]
fn the_staleness_trigger_waits_out_the_start_grace() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = stale_project();
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "3600");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(project_dir.path(), &calls);
    std::thread::sleep(Duration::from_secs(6));
    assert!(
        calls.lock().unwrap().is_empty(),
        "enrichment started inside the start grace: {:?}",
        calls.lock().unwrap()
    );
    stop_tx.send(()).unwrap();
    handle.join().unwrap().unwrap();

    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
}

/// `[scip] enabled = false`: the same drifted graph, the same coordinator,
/// and no enrichment request at all. The positive test above sees its
/// request within 20s, so waiting out 10s here is a real absence, not a
/// coordinator that never got going.
#[test]
fn coordinator_does_not_trigger_scip_enrichment_when_scip_is_off() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = stale_project();
    infigraph_core::settings_file::set_project_setting(
        project_dir.path(),
        "scip",
        "enabled",
        toml_edit::value(false),
    )
    .unwrap();

    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(project_dir.path(), &calls);

    let until = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < until {
        assert!(!handle.is_finished(), "coordinator exited early");
        std::thread::sleep(Duration::from_millis(100));
    }
    let recorded = calls.lock().unwrap().len();

    stop_tx.send(()).unwrap();
    handle
        .join()
        .unwrap()
        .expect("coordinator loop returned an error instead of a clean shutdown");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");

    assert_eq!(
        recorded, 0,
        "enrichment was requested with [scip] enabled = false"
    );
}

/// `[scip] disable = ["rust"]`: the only language the graph holds is off, so
/// the staleness trigger starts a task that finds nothing to run and never
/// reaches the callback that runs the indexers. (The test above is the
/// control: the same project, nothing disabled, is enriched.)
#[test]
fn a_disabled_language_is_not_enriched_by_the_staleness_trigger() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = stale_project();
    let mut names = toml_edit::Array::new();
    names.push("rust");
    infigraph_core::settings_file::set_project_setting(
        project_dir.path(),
        "scip",
        "disable",
        toml_edit::value(names),
    )
    .unwrap();
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");

    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(project_dir.path(), &calls);
    // Long enough for the registry build and several checks.
    std::thread::sleep(Duration::from_secs(8));
    let seen = calls.lock().unwrap().len();
    stop_tx.send(()).unwrap();
    handle.join().unwrap().expect("clean shutdown");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");

    assert_eq!(seen, 0, "a disabled language was handed to the indexers");
}

/// One Rust and one TypeScript file, on disk and in the graph with their real
/// hashes, a ledger that vouches for the indexers of `recorded`, and an AST
/// generation three past the last enrichment -- due by every count of
/// generations.
fn two_language_project(recorded: &[&str]) -> tempfile::TempDir {
    let project_dir = tempfile::tempdir().unwrap();
    let infigraph_dir = project_dir.path().join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);
    let files = [
        ("src/lib.rs", "rust", "pub fn f() {}\n"),
        ("web/app.ts", "typescript", "export function g() {}\n"),
    ];
    let extractions: Vec<FileExtraction> = files
        .iter()
        .map(|(file, language, source)| {
            let path = project_dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, source).unwrap();
            FileExtraction {
                file: file.to_string(),
                language: language.to_string(),
                content_hash: format!("{:x}", sha2::Sha256::digest(source)),
                symbols: vec![],
                relations: vec![],
                statements: vec![],
            }
        })
        .collect();
    let digests = {
        let backend = KuzuBackend::open(&graph_path).unwrap();
        backend.upsert_files_bulk(&extractions, true).unwrap();
        infigraph_core::scip::freshness::input_digests(&backend.scip_inputs().unwrap())
    };
    for label in recorded {
        infigraph_core::scip::record_scip_import_with_digest(
            &infigraph_dir,
            label,
            42,
            1,
            digests.get(*label).map(String::as_str),
        );
    }
    let store = GraphStore::open(&graph_path).unwrap();
    let lock = store.write_lock().unwrap();
    let conn = store.connection().unwrap();
    store
        .stamp_scip_generation_conn(&conn, &lock, infigraph_core::graph::Scope::SOLE, None)
        .unwrap();
    for _ in 0..3 {
        store
            .bump_ast_generation_conn(&conn, &lock, infigraph_core::graph::Scope::SOLE)
            .unwrap();
    }
    drop(conn);
    drop(lock);
    project_dir
}

/// The jobs a coordinator starts on `root` in `for_secs`, with a check every
/// second and a threshold of 2. `during` runs once the coordinator is up.
fn jobs_started(
    root: &std::path::Path,
    for_secs: u64,
    during: impl FnOnce(&std::path::Path),
) -> Vec<infigraph_core::daemon::ScipEnrichJob> {
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2");
    std::env::set_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1");
    std::env::set_var("INFIGRAPH_SCIP_START_GRACE_SECS", "0");
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_tx, handle) = start_coordinator(root, &calls);
    during(root);
    std::thread::sleep(Duration::from_secs(for_secs));
    stop_tx.send(()).unwrap();
    handle.join().unwrap().expect("clean shutdown");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD");
    std::env::remove_var("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS");
    std::env::remove_var("INFIGRAPH_SCIP_START_GRACE_SECS");
    let jobs = calls.lock().unwrap().clone();
    jobs
}

const BOTH: [&str; 2] = ["rust-analyzer", "scip-tsrs"];

fn languages(jobs: &[infigraph_core::daemon::ScipEnrichJob]) -> Vec<Vec<String>> {
    jobs.iter().map(|j| j.languages.clone()).collect()
}

/// However many generations behind, a graph whose files are what each indexer
/// last saw starts nothing -- also while those files are written again with the
/// bytes they had. (The tests below are the control: the same project with one
/// file changed starts one indexer.)
#[test]
fn no_indexer_runs_when_no_indexers_files_changed() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = two_language_project(&BOTH);
    let jobs = jobs_started(project_dir.path(), 8, |root| {
        for _ in 0..4 {
            for file in ["src/lib.rs", "web/app.ts"] {
                let same = std::fs::read(root.join(file)).unwrap();
                std::fs::write(root.join(file), same).unwrap();
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    assert!(jobs.is_empty(), "{jobs:?}");
}

#[test]
fn a_changed_rust_file_runs_the_rust_indexer_alone() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = two_language_project(&BOTH);
    std::fs::write(
        project_dir.path().join("src/lib.rs"),
        "pub fn f() {}\npub fn new() {}\n",
    )
    .unwrap();
    let jobs = jobs_started(project_dir.path(), 10, |_| {});
    assert_eq!(languages(&jobs), [["rust"]], "{jobs:?}");
}

#[test]
fn a_changed_typescript_file_runs_the_typescript_indexer_alone() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = two_language_project(&BOTH);
    std::fs::write(
        project_dir.path().join("web/app.ts"),
        "export function g() {}\nexport function h() {}\n",
    )
    .unwrap();
    let jobs = jobs_started(project_dir.path(), 10, |_| {});
    assert_eq!(languages(&jobs), [["typescript"]], "{jobs:?}");
}

/// An indexer that never ran, or failed, left no record: it is retried at the
/// threshold, and the one that has a record stays out of it.
#[test]
fn an_indexer_with_no_record_is_still_retried_alone() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let project_dir = two_language_project(&["scip-tsrs"]);
    let jobs = jobs_started(project_dir.path(), 10, |_| {});
    assert_eq!(languages(&jobs), [["rust"]], "{jobs:?}");
    assert!(
        jobs[0].input_digests.contains_key("rust-analyzer"),
        "the job carries what the indexer is about to read: {jobs:?}"
    );
}
