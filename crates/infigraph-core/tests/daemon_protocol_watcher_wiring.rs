use infigraph_core::daemon::writes::{submit, WriteOpts};
use infigraph_core::daemon_protocol::{WriteRequest, WriteResult};
use infigraph_core::graph::GraphBackend as _;
use infigraph_languages::bundled_registry;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn watch_loop_serves_write_requests_when_serve_requests_is_true() {
    let project_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        project_dir.path().join("main.py"),
        "def hello():\n    pass\n",
    )
    .unwrap();

    let (stop_tx, stop_rx) = mpsc::channel();
    let root = project_dir.path().to_path_buf();
    let daemon_token = tokio_util::sync::CancellationToken::new();
    let token_for_thread = daemon_token.clone();
    let handle = std::thread::spawn(move || {
        infigraph_core::daemon::run_write_coordinator(
            &root,
            || Ok(bundled_registry().unwrap()),
            50, // debounce_ms
            stop_rx,
            |_evt| {},
            0,
            None::<fn(&infigraph_core::IndexResult)>,
            true, // serve_requests
            None,
            &token_for_thread,
            None,
            None,
        )
    });

    // In-process, the coordinator holds no `watch.lock`, which is what
    // makes a real client wait for a starting daemon's endpoint -- so wait
    // for it here.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while infigraph_core::daemon::read_endpoint::ReadEndpoint::for_root(project_dir.path())
        .connect()
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the endpoint never bound"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let request = WriteRequest::Index { paths: None };
    // 30s, not 5s: this asserts the WIRING serves requests, not first-reply
    // latency. Debug-build registry construction alone approached the old
    // 5s budget on loaded machines (#58) -- a genuine wiring hang still
    // fails, just without the false negatives.
    let result = submit(
        project_dir.path(),
        &request,
        WriteOpts {
            timeout: Duration::from_secs(30),
            cancel: None,
            on_slot_wait: None,
        },
    )
    .unwrap();

    // The reply is the wiring. Its count is not asserted: the watcher queues a
    // whole-project pass when it starts, and when that pass runs before the
    // request it has indexed the file already and the request finds none left.
    #[allow(unreachable_patterns)]
    match result {
        WriteResult::Ok { indexed_files, .. } => assert!(indexed_files <= 1, "{indexed_files}"),
        WriteResult::Err { message } => panic!("expected Ok, got Err: {message}"),
        other => panic!("unexpected WriteResult for Index: {other:?}"),
    }

    stop_tx.send(()).unwrap();
    handle.join().unwrap().unwrap();

    let graph = infigraph_core::graph::KuzuBackend::open_read_only(
        &project_dir
            .path()
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
    )
    .unwrap();
    let hello = graph
        .raw_query("MATCH (s:Symbol) WHERE s.id = 'main.py::hello' RETURN s.id")
        .unwrap();
    assert_eq!(hello.len(), 1, "the file is in the graph, once: {hello:?}");
}

#[test]
fn watch_loop_does_not_serve_requests_when_serve_requests_is_false() {
    let project_dir = tempfile::tempdir().unwrap();
    let (stop_tx, stop_rx) = mpsc::channel();
    let root = project_dir.path().to_path_buf();
    let daemon_token = tokio_util::sync::CancellationToken::new();
    let token_for_thread = daemon_token.clone();
    let handle = std::thread::spawn(move || {
        infigraph_core::daemon::run_write_coordinator(
            &root,
            || Ok(bundled_registry().unwrap()),
            50,
            stop_rx,
            |_evt| {},
            0,
            None::<fn(&infigraph_core::IndexResult)>,
            false, // serve_requests
            None,
            &token_for_thread,
            None,
            None,
        )
    });

    let request = WriteRequest::Index { paths: None };
    let result = submit(
        project_dir.path(),
        &request,
        WriteOpts {
            timeout: Duration::from_millis(500),
            cancel: None,
            on_slot_wait: None,
        },
    );
    // Nothing binds the endpoint: an in-process watcher is not a daemon.
    assert!(result.is_err(), "serve_requests=false must never serve");

    stop_tx.send(()).unwrap();
    handle.join().unwrap().unwrap();
}
