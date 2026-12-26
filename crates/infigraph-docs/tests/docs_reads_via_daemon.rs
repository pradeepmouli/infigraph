//! `search` with `scope='all'` hits the code graph AND the document store in
//! one call, so routing only the graph would leave the flagship read tool
//! still opening `docs.kuzu` directly. `docs.kuzu` has its own lock file and
//! its own wipe-on-any-open-failure history (#143).

use std::path::Path;
use std::sync::Arc;

use infigraph_core::daemon::read_service::ReadService;
use infigraph_core::graph::query_exec::QueryExec;
use infigraph_core::graph::remote_exec::RemoteExec;
use infigraph_core::graph::GraphStore;
use infigraph_docs::store::DocStore;

#[test]
fn document_ranking_runs_on_the_daemon_and_returns_matches_without_vectors() {
    use infigraph_docs::chunk::{chunk_document, ChunkStrategy};
    use infigraph_docs::extract::{DocFormat, ExtractedDoc};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);
    let doc = ExtractedDoc {
        file: "a.md".into(),
        title: Some("Shared cache".into()),
        content_hash: "cache-v1".into(),
        format: DocFormat::Markdown,
        text: "# Shared cache\nSearch data is shared by daemon clients.".into(),
        page_count: None,
    };
    let chunks = chunk_document(
        &doc,
        "a.md",
        &doc.content_hash,
        ChunkStrategy::HeadingBounded,
    );
    {
        let store = DocStore::open(&root.join(".infigraph/docs.kuzu")).unwrap();
        store
            .upsert_all_parquet(&[&doc], &chunks.iter().collect::<Vec<_>>())
            .unwrap();
    }
    let docs = infigraph_docs::daemon_source::daemon_read_sources(root).unwrap();
    let service = ReadService::start_serving(
        root,
        graph_source(root),
        Some(docs),
        2,
        Arc::new(infigraph_core::daemon::liveness::Liveness::new()),
        None,
    )
    .unwrap();
    let results = infigraph_core::daemon::search::docs(
        root,
        infigraph_core::search::service::DocSearchRequest {
            query: "shared cache".into(),
            limit: 5,
            alpha: 0.0,
        },
    )
    .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].doc_file, "a.md");
    assert!(results[0].text.contains("daemon clients"));
    let encoded = serde_json::to_string(&results).unwrap();
    assert!(!encoded.contains("embeddings"));
    assert!(
        encoded.len() < 4096,
        "only matching chunks cross the socket"
    );
    service.shutdown();
}

#[test]
fn document_reads_are_served_by_the_daemon_read_service() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();

    let exec = RemoteExec::for_docs(root);
    let rows = exec.query_rows("MATCH (d:Document) RETURN d.id").unwrap();
    assert_eq!(
        rows,
        vec![vec!["a.md".to_string()]],
        "the docs store must answer over the read service"
    );

    svc.shutdown();
}

/// A write sent to the document side is refused by the database's own
/// parser, exactly as on the graph side -- the read service must not become
/// a write backdoor for either store.
#[test]
fn a_write_sent_to_the_document_side_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();

    let exec = RemoteExec::for_docs(root);
    let err = exec
        .query_rows("CREATE (:Document {id: 'x', title: 'x', file: 'x', format: 'md', content_hash: 'h', page_count: 0, chunk_count: 0})")
        .expect_err("a write must be refused");
    assert!(err.to_string().contains("not a read"), "unexpected: {err}");

    svc.shutdown();
}

/// With no daemon listening, a document read must fail rather than silently
/// opening `docs.kuzu` in this process.
#[test]
fn document_reads_fail_without_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let exec = RemoteExec::for_docs(root);
    assert!(
        exec.query_rows("MATCH (d:Document) RETURN d.id").is_err(),
        "no daemon must be an error, not a silent direct open"
    );
}

/// The source must not hold `docs.kuzu` open between reads.
///
/// `DocStore::open` takes the store file's one turn in the process and holds it for
/// the store's lifetime, so a source that kept one open for the daemon's
/// lifetime would block the doc watcher's next `DocIndex::init()` forever --
/// which is exactly what the first version of this did.
#[test]
fn the_source_does_not_hold_the_store_open_between_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();

    // Checked BEFORE any read: if the source holds the store's turn, a read blocks
    // inside the service and the client waits on the socket forever, so
    // probing the lock first is what turns this into a clean failure
    // instead of a hung test.
    //
    // With the service live, another `DocStore` must be openable -- as the
    // doc watcher does on every reindex.
    let path = root.join(".infigraph").join("docs.kuzu");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(DocStore::open(&path).is_ok());
    });
    let opened = rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("opening a second DocStore blocked -- the source is holding the store's turn");
    assert!(
        opened,
        "the doc watcher must still be able to open the store"
    );

    // And reads work with the service live.
    let exec = RemoteExec::for_docs(root);
    let rows = exec.query_rows("MATCH (d:Document) RETURN d.id").unwrap();
    assert_eq!(rows, vec![vec!["a.md".to_string()]]);

    svc.shutdown();
}

/// Serialises the env mutations below, following the pattern in
/// infigraph-core's `settings.rs` tests.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Under `INFIGRAPH_BACKEND=daemon`, `DocIndex` must pick the routed
/// backend and its reads must be answered by the daemon -- not by opening
/// `docs.kuzu` in this process.
#[test]
fn doc_index_routes_reads_through_the_daemon_when_the_daemon_store_is_selected() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();
    // A daemon serves reads while holding `watch.lock`, and that lock is what
    // `DocIndex::init`'s auto-start (#159) checks. Without it this service does
    // not count as running: init spawned a real daemon, whose bind took over
    // the endpoint, so `svc.shutdown()` woke that daemon instead of its own
    // accept loop and hung forever -- leaking the daemon on every run.
    let _daemon_lock = infigraph_core::lockfile::acquire(
        &root.join(".infigraph").join("watch.lock"),
        "read-service test",
        std::time::Duration::from_secs(5),
    )
    .unwrap();

    std::env::set_var("INFIGRAPH_BACKEND", "daemon");
    let mut idx = infigraph_docs::DocIndex::open(root).unwrap();
    let init = idx.init();
    let hashes = init.and_then(|()| {
        idx.store()
            .expect("a backend must be selected")
            .get_doc_hashes()
    });
    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);

    let hashes = hashes.expect("a routed read must succeed against a live daemon");
    assert!(
        hashes.contains_key("a.md"),
        "the routed read must return the seeded document: {hashes:?}"
    );

    svc.shutdown();
}

/// Reads are daemon-mandatory for documents, so `DocIndex::init` must
/// *ensure* a daemon rather than leave the first read to discover there is
/// none. With nothing running beforehand, init starts one and the read
/// succeeds.
#[test]
fn doc_index_starts_a_daemon_when_none_is_running() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_one_document(root);

    let lock = root.join(".infigraph").join("watch.lock");
    assert!(
        !infigraph_core::daemon::lifecycle::daemon_is_alive(&lock),
        "no daemon may be running before this test starts"
    );

    // Starting a real daemon registers the project globally, so point the
    // registry at a scratch home for the duration -- otherwise every run of
    // this test leaves a `.tmpXXXX` entry in ~/.infigraph/registry.json that
    // `doctor` later reports as a removed worktree. Same reason
    // infigraph-mcp's tests call `isolate_registry`.
    let registry_home = tempfile::tempdir().unwrap();
    let prior_home = std::env::var("INFIGRAPH_REGISTRY_HOME").ok();
    std::env::set_var("INFIGRAPH_REGISTRY_HOME", registry_home.path());
    std::env::set_var("INFIGRAPH_BACKEND", "daemon");
    let mut idx = infigraph_docs::DocIndex::open(root).unwrap();
    let got = idx
        .init()
        .and_then(|()| idx.store().expect("a backend").get_doc_hashes());
    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    match prior_home {
        Some(v) => std::env::set_var("INFIGRAPH_REGISTRY_HOME", v),
        None => std::env::remove_var("INFIGRAPH_REGISTRY_HOME"),
    }

    // Stop it before the tempdir goes away, so no daemon is left watching a
    // directory nobody owns (#133).
    stop_daemon(root);

    let hashes = got.expect("init must start a daemon and the read must then succeed");
    assert!(
        hashes.contains_key("a.md"),
        "the routed read must return the seeded document: {hashes:?}"
    );
}

/// Documents have no daemon write protocol (unlike the code graph's
/// file-drop WriteRequest), so a client-side write is refused explicitly
/// rather than opening `docs.kuzu` beside the daemon's handle. Neo4j, being
/// a real client/server DB, routes writes; the daemon cannot yet.
#[test]
fn a_routed_document_write_is_refused_with_an_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = infigraph_docs::daemon_store::DaemonDocStore::new(root);
    let err = infigraph_docs::backend::DocBackend::ensure_document_node(&backend, "a.md")
        .expect_err("a write must be refused");
    assert!(
        err.to_string().contains("not routed through the daemon"),
        "the refusal must say why: {err}"
    );
}

/// Documents are opt-in: the row source registers without a store, answers
/// every read with the not-indexed message, and creates nothing.
#[test]
fn a_project_without_a_store_is_answered_not_indexed_and_nothing_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();

    let err = RemoteExec::for_docs(root)
        .query_rows("MATCH (d:Document) RETURN d.id")
        .expect_err("no store, no rows");
    assert!(
        err.to_string()
            .contains(infigraph_core::docs_switch::DOCS_NOT_INDEXED),
        "{err}"
    );
    assert!(
        !infigraph_core::docs_switch::docs_store_path(root).exists(),
        "a read must never create the store"
    );

    svc.shutdown();
}

/// Review Focus 4: the first `index-docs` creates the store while the daemon
/// runs, and the daemon serves it without a restart.
#[test]
fn a_store_created_after_the_source_is_served() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let docs = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let svc = ReadService::start_with_sources(root, graph_source(root), Some(docs), 2).unwrap();
    seed_one_document(root);

    let rows = RemoteExec::for_docs(root)
        .query_rows("MATCH (d:Document) RETURN d.id")
        .unwrap();
    assert_eq!(rows, vec![vec!["a.md".to_string()]]);

    svc.shutdown();
}

/// Review Focus 4: a daemon that outlived its worktree once brought a
/// removed `.infigraph/` back. A read of a project with none creates none.
#[test]
fn a_read_of_a_project_with_no_infigraph_dir_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let source = infigraph_docs::daemon_source::daemon_row_source(root).unwrap();
    let err = source("MATCH (d:Document) RETURN d.id").expect_err("nothing to read");
    assert!(
        err.is::<infigraph_core::docs_switch::DocsNotIndexed>(),
        "{err}"
    );
    assert!(!root.join(".infigraph").exists());
}

/// The explicit direct-read hatch obeys the same rule.
#[test]
fn a_direct_read_of_a_project_without_a_store_creates_nothing() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("INFIGRAPH_DIRECT_READS", "1");
    let got = infigraph_docs::backend::DocBackend::get_doc_hashes(
        &infigraph_docs::daemon_store::DaemonDocStore::new(dir.path()),
    );
    std::env::remove_var("INFIGRAPH_DIRECT_READS");
    let err = got.expect_err("no store, no rows");
    assert!(
        err.is::<infigraph_core::docs_switch::DocsNotIndexed>(),
        "{err}"
    );
    assert!(!dir.path().join(".infigraph").exists());
}

// ── helpers ──────────────────────────────────────────────────────────

/// Seed one document through the docs store's own open path, then drop it:
/// `DocStore` holds the store file's turn in the process, so it must be released before
/// `daemon_row_source` opens its own.
fn seed_one_document(root: &Path) {
    let path = root.join(".infigraph").join("docs.kuzu");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = DocStore::open(&path).unwrap();
    let conn = store.connection().unwrap();
    conn.query(
        "CREATE (:Document {id: 'a.md', title: 'A', file: 'a.md', format: 'md', \
         content_hash: 'h', page_count: 0, chunk_count: 1})",
    )
    .unwrap();
}

/// Stop a daemon started by a test, so it does not outlive the tempdir it
/// watches. The `watch.stop` sentinel is the coordinator's cooperative exit.
fn stop_daemon(root: &Path) {
    let infigraph_dir = root.join(".infigraph");
    let lock = infigraph_dir.join("watch.lock");
    if !infigraph_core::daemon::lifecycle::daemon_is_alive(&lock) {
        return;
    }
    let _ = std::fs::write(infigraph_dir.join("watch.stop"), "");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if !infigraph_core::daemon::lifecycle::daemon_is_alive(&lock) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if let Some(holder) = infigraph_core::lockfile::read_holder(&lock) {
        if holder.pid != std::process::id() {
            let _ = infigraph_core::ps::kill_infigraph_process(holder.pid, false);
        }
    }
}

/// The graph half of the service. These tests are about the docs half, but
/// the service requires a graph source.
fn graph_source(root: &Path) -> infigraph_core::daemon::read_service::StoreSource {
    let graph = root
        .join(".infigraph")
        .join(infigraph_core::graph::names::STEM);
    let store = Arc::new(GraphStore::open(&graph).unwrap());
    Arc::new(move || Some(store.clone()))
}
