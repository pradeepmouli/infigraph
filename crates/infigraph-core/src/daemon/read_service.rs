//! The daemon's read service.
//!
//! Structurally parallel to the write coordinator and sharing nothing with
//! it but the process and the `GraphStore` handle. The write pipeline is a
//! coalescing pipeline -- queue, dedupe, serialize, lock -- because writes
//! want fan-in. Reads want fan-out, so this takes no lock, joins no queue,
//! and never runs on the watch loop.
//!
//! It takes `Arc<GraphStore>`, never a bare `kuzu::Database`. Opening
//! through the store is what carries `validate_db_file`'s truncation
//! preflight, `refuse_newer_schema`, the bounded write buffer pool and the
//! `write_phase` breadcrumbs -- and, more importantly, a second `Database`
//! handle on one graph file cannot see the writer's uncommitted WAL even
//! inside a single process. That is #149 reproduced inside the daemon, and
//! it would pass every test that has no concurrent writer.

use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use super::coordinator_port::{
    CoordinatorPort, WriteReply, CONTROL_REPLY_TIMEOUT, NO_CONTROL, SHUTTING_DOWN,
};
use super::liveness::{now_secs, Liveness};
use super::read_endpoint::ReadEndpoint;
use super::read_endpoint::ReadStream;
use super::read_protocol::{
    read_client_frame, write_frame, write_reply, Attach, ClientFrame, ControlFrame, ControlRequest,
    NoRequest, OpReply, ReadFrame, Store, WriteFrame,
};
use crate::daemon_protocol::{WriteRequest, WriteResult};

/// Resolves the store to serve a request from, at request time.
///
/// Deliberately not a captured `Arc<GraphStore>`: the daemon opens its
/// `CodeIndex` lazily and drops it again on `poison_watch_db` (after a full
/// reindex swaps the graph file, say), so a service holding the store it saw
/// at startup would go on serving a replaced `Database`. Resolving per
/// request is what keeps the "exactly one `Database`" invariant true over
/// the daemon's whole lifetime, not just at its first instant.
pub type StoreSource = Arc<dyn Fn() -> Option<Arc<crate::graph::GraphStore>> + Send + Sync>;

/// Executes one read query against a store this crate cannot name.
///
/// `infigraph-docs` depends on `infigraph-core`, not the reverse, so the
/// daemon cannot hold a `DocStore` directly. It holds this instead: a
/// closure supplied by whoever owns that store, which runs the query and
/// returns the same stringly rows the graph path does. The closure is
/// responsible for its own read-only guard -- it has the connection, and
/// `read_guard::ensure_read_only` is public.
pub type RowSource = Arc<dyn Fn(&str) -> Result<Vec<Vec<String>>> + Send + Sync>;

pub type DocSearchSource = Arc<
    dyn Fn(
            &crate::search::service::DocSearchRequest,
        ) -> Result<Vec<crate::search::service::DocSearchResult>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct DocReadSources {
    pub rows: RowSource,
    pub search: Option<DocSearchSource>,
}

impl From<RowSource> for DocReadSources {
    fn from(rows: RowSource) -> Self {
        Self { rows, search: None }
    }
}

/// Marker in the error frame sent when the daemon is up and listening but
/// has not opened its graph yet.
///
/// A distinct, retryable condition rather than a generic failure: the
/// endpoint binds before the daemon builds its language registry (seconds in
/// a debug build), so a client can connect successfully and still arrive
/// before there is anything to read. `RemoteExec` waits this out within the
/// same bounded, daemon-alive-gated grace it uses for connect failures.
pub const NOT_READY: &str = "the daemon has no graph open yet";

pub struct ReadService {
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
    endpoint: ReadEndpoint,
    /// The socket file bound at start and its identity then, for
    /// [`socket_intact`](Self::socket_intact). `None` where the transport
    /// has no file.
    socket: Option<(std::path::PathBuf, Option<super::PathIdentity>)>,
    /// Leases parked on this service, ended when it stops (#38, #124).
    leases: Arc<LeaseBook>,
}

/// This service's parked leases and the daemon-wide `Liveness` they count
/// into. Per service, so dropping a service ends exactly its own leases --
/// each client then sees EOF and follows the daemon to its successor.
struct LeaseBook {
    liveness: Arc<Liveness>,
    book: Mutex<Book>,
    #[cfg(unix)]
    next: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct Book {
    /// Set by `end_all`: a lease that reaches `park_lease` afterwards -- an
    /// `Attach` still queued in the pool while the service stops -- is
    /// dropped unacked, so its client retries against the successor rather
    /// than holding a lease nothing will ever end.
    closing: bool,
    #[cfg(unix)]
    handles: std::collections::HashMap<u64, super::read_endpoint::LeaseShutdown>,
}

impl LeaseBook {
    fn new(liveness: Arc<Liveness>) -> Self {
        Self {
            liveness,
            book: Mutex::new(Book::default()),
            #[cfg(unix)]
            next: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuse further leases and end every one still parked. Under the lock,
    /// so no lease thread can drop its stream (and free the fd) between
    /// lookup and shutdown, and no `park_lease` can slip in after it.
    fn end_all(&self) {
        let mut book = self.lock();
        book.closing = true;
        #[cfg(unix)]
        for handle in book.handles.values() {
            handle.shutdown();
        }
    }
}

/// How long the accept loop waits for a client before re-checking its stop
/// flag, and so the most a shutdown waits on an idle service.
const ACCEPT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

impl ReadService {
    /// Bind the endpoint for `root` and serve reads from one fixed store.
    ///
    /// For callers that genuinely own the store for the service's whole
    /// lifetime -- tests, mostly. The daemon uses [`start_with_source`].
    ///
    /// [`start_with_source`]: ReadService::start_with_source
    pub fn start(
        root: &Path,
        store: Arc<crate::graph::GraphStore>,
        workers: usize,
    ) -> Result<Self> {
        Self::start_with_source(root, Arc::new(move || Some(store.clone())), workers)
    }

    /// Bind the endpoint for `root` and resolve the store per request.
    ///
    /// Binding happens before this returns, so a client that connects
    /// immediately afterwards cannot race the listener into existence.
    pub fn start_with_source(root: &Path, source: StoreSource, workers: usize) -> Result<Self> {
        Self::start_with_sources(root, source, None, workers)
    }

    /// As [`start_with_source`], plus a document-store source.
    ///
    /// `search` with `scope='all'` touches both stores in one call, so
    /// routing only the graph would leave that read still opening
    /// `docs.kuzu` directly -- which has its own lock file and its own
    /// wipe-on-any-open-failure history (#143).
    ///
    /// [`start_with_source`]: ReadService::start_with_source
    pub fn start_with_sources(
        root: &Path,
        source: StoreSource,
        docs: Option<RowSource>,
        workers: usize,
    ) -> Result<Self> {
        Self::start_serving(
            root,
            source,
            docs.map(Into::into),
            workers,
            Arc::new(Liveness::new()),
            None,
        )
    }

    /// As [`start_with_sources`], counting leases and activity into
    /// `liveness` -- the daemon's, which outlives any one service (#187) --
    /// and answering `Status`/`Control` through `control` (#155), which the
    /// coordinator owns for the same reason. `None` refuses both.
    ///
    /// [`start_with_sources`]: ReadService::start_with_sources
    pub fn start_serving(
        root: &Path,
        source: StoreSource,
        docs: Option<DocReadSources>,
        workers: usize,
        liveness: Arc<Liveness>,
        control: Option<Arc<CoordinatorPort>>,
    ) -> Result<Self> {
        let leases = Arc::new(LeaseBook::new(liveness));
        let accept_leases = leases.clone();
        let endpoint = ReadEndpoint::for_root(root);
        let listener = endpoint.bind()?;
        let socket = endpoint
            .socket_path()
            .map(|path| (path.clone(), super::path_identity(&path)));
        let stop = Arc::new(AtomicBool::new(false));

        let pool = Pool::new(workers);
        let accept_stop = stop.clone();
        let root = root.to_path_buf();
        // Asked once: every request of this service is for this one root.
        let shared = crate::place::StorePlace::of(&root).is_shared();
        let accept = std::thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                let Ok(Some(stream)) = listener.accept_timeout(ACCEPT_POLL) else {
                    continue;
                };
                let source = source.clone();
                let docs = docs.clone();
                let leases = accept_leases.clone();
                let control = control.clone();
                let root = root.clone();
                pool.execute(move || {
                    let served = serve_one(
                        &root,
                        shared,
                        &source,
                        docs.as_ref(),
                        &leases,
                        control.as_ref(),
                        stream,
                    );
                    if let Some(failure) = note_connection(served) {
                        eprintln!("[read] connection failed: {failure}");
                    }
                });
            }
            // Dropping the pool closes the job channel and joins the
            // workers, so an in-flight read finishes before the daemon
            // tears the store down under it.
            drop(pool);
        });

        Ok(Self {
            stop,
            accept: Some(accept),
            endpoint,
            socket,
            leases,
        })
    }

    /// Whether a client can still reach this service: its socket file is
    /// still the one it bound. `false` once the file is removed or replaced
    /// -- macOS reaps `/tmp` after about three days, and anything else may
    /// delete it -- after which every connect fails while this process looks
    /// perfectly healthy (#187). Always `true` for a transport with no file.
    pub fn socket_intact(&self) -> bool {
        match &self.socket {
            Some((path, identity)) => !super::path_is_gone(path, *identity),
            None => true,
        }
    }

    /// Stop accepting and join the accept thread.
    ///
    /// Also runs on drop, so every early return from the daemon's
    /// coordinator tears the service down without a bespoke exit path.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        // Idempotent: once the handle is taken there is nothing to join, so
        // an explicit `shutdown()` followed by the drop is a no-op.
        let Some(h) = self.accept.take() else { return };
        self.stop.store(true, Ordering::Relaxed);
        self.leases.end_all();
        // The accept loop sees the flag within `ACCEPT_POLL` on its own; the
        // self-connect only makes that immediate, and is the whole mechanism
        // on Windows, where accept blocks. It fails harmlessly once the
        // socket file is gone, which is the case the poll exists for (#187).
        let _ = self.endpoint.connect();
        let _ = h.join();
    }
}

impl Drop for ReadService {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Connections that closed before sending anything, in this process: a
/// probe, a lease check, a client that gave up. Counted and not logged.
static EMPTY_CONNECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many connections closed before their first frame.
pub fn empty_connections() -> u64 {
    EMPTY_CONNECTIONS.load(Ordering::Relaxed)
}

/// What to log about a finished connection, if anything: a real failure, never
/// a connection that simply said nothing.
fn note_connection(served: Result<()>) -> Option<String> {
    match served {
        Ok(()) => None,
        Err(e) if e.is::<NoRequest>() => {
            EMPTY_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(e) => Some(format!("{e:#}")),
    }
}

fn serve_one(
    root: &Path,
    shared: bool,
    source: &StoreSource,
    docs: Option<&DocReadSources>,
    leases: &Arc<LeaseBook>,
    control: Option<&Arc<CoordinatorPort>>,
    mut stream: ReadStream,
) -> Result<()> {
    let frame = read_client_frame(&mut stream)?;
    // One place applies the liveness rule for every op (#155): handlers
    // never touch it themselves.
    if frame.keeps_alive() == Some(true) {
        leases.liveness.touch();
    }
    let _active_read = (frame.keeps_alive() == Some(true)).then(|| leases.liveness.begin_read());
    let req = match frame {
        ClientFrame::Search(request) => {
            let result = (|| {
                let store = source().ok_or_else(|| anyhow::anyhow!(NOT_READY))?;
                // The root's own view of a graph worktrees share: its
                // symbols, and its count of its own writes.
                let scope = if shared {
                    store.reader_scope(root)?
                } else {
                    store.sole_scope()
                };
                let key = crate::search::service::CacheKey::local(
                    root,
                    Arc::as_ptr(&store) as usize,
                    store.current_ast_generation_in(scope)?,
                );
                crate::search::service::execute(key, &request.search, || {
                    let conn = store.connection()?;
                    let rows =
                        crate::graph::GraphQuery::new(&conn, scope).get_symbols_for_search()?;
                    let data = crate::search::service::data_from_rows(
                        root,
                        rows,
                        store.current_ast_generation_in(scope).ok(),
                    )?;
                    Ok((data, true))
                })
            })();
            let reply = match result {
                Ok(value) => OpReply::Ok(value),
                Err(e) => OpReply::Err(format!("{e:#}")),
            };
            write_reply(&mut stream, &reply)?;
            return Ok(());
        }
        ClientFrame::DocSearch(request) => {
            let result = docs
                .and_then(|d| d.search.as_ref())
                .ok_or_else(|| anyhow::anyhow!("this daemon has no document search service"))
                .and_then(|search| search(&request.doc_search));
            let reply = match result {
                Ok(value) => OpReply::Ok(value),
                Err(e) => OpReply::Err(format!("{e:#}")),
            };
            write_reply(&mut stream, &reply)?;
            return Ok(());
        }
        ClientFrame::Read(req) => req,
        ClientFrame::Attach(Attach { attach_pid }) => {
            park_lease(leases.clone(), attach_pid, stream);
            return Ok(());
        }
        ClientFrame::Status(_) => {
            let reply = match control {
                Some(port) => {
                    let mut report = port.state.report(&leases.liveness, now_secs());
                    if shared {
                        // The process serves other worktrees too, and what
                        // it reports for them is not this root's to show.
                        report.degraded = crate::degraded::live::for_root(root);
                        report.judged = crate::degraded::live::judged_for(root);
                    }
                    OpReply::Ok(report)
                }
                None => OpReply::Err(NO_CONTROL.to_string()),
            };
            write_reply(&mut stream, &reply)?;
            return Ok(());
        }
        ClientFrame::Control(ControlFrame { control: request }) => {
            spawn_on_port(
                control.cloned(),
                "infigraph-control",
                stream,
                move |port, s| serve_control(port, request, s),
            );
            return Ok(());
        }
        ClientFrame::Write(WriteFrame { write: request }) => {
            spawn_on_port(
                control.cloned(),
                "infigraph-write",
                stream,
                move |port, s| serve_socket_write(port, request, s),
            );
            return Ok(());
        }
    };

    // The document store is a separate `Database` with its own lock file and
    // its own wipe-on-open-failure history (#143), reached through a closure
    // because this crate cannot name `DocStore`.
    if req.store == Store::Docs {
        let Some(docs) = docs else {
            write_frame(
                &mut stream,
                &ReadFrame::Error(
                    "this daemon has no document store registered; it serves the code graph only"
                        .to_string(),
                ),
            )?;
            return Ok(());
        };
        match (docs.rows)(&req.query) {
            Ok(rows) => {
                for chunk in rows.chunks(req.chunk_size.max(1)) {
                    write_frame(&mut stream, &ReadFrame::Rows(chunk.to_vec()))?;
                }
                write_frame(&mut stream, &ReadFrame::End)?;
            }
            Err(e) => write_frame(&mut stream, &ReadFrame::Error(e.to_string()))?,
        }
        return Ok(());
    }

    // Resolved now, not at startup, and held for this one request -- so a
    // concurrent `poison_watch_db` cannot close the `Database` underneath a
    // read already in flight.
    let Some(store) = source() else {
        write_frame(
            &mut stream,
            // Advice, not a promise. "retry once indexing has started" named
            // a precondition that could never arrive whenever the daemon was
            // not going to index again -- with the #100 breaker engaged, for
            // instance, every drain is refused and there is no "once" to wait
            // for. `RemoteExec` matches on `NOT_READY` alone, so this text is
            // free to say something true instead.
            &ReadFrame::Error(format!(
                "{NOT_READY}; the endpoint binds before the graph opens, so this usually \
                 clears within seconds. If it persists, check `infigraph ps` and the \
                 daemon log for why the graph did not open"
            )),
        )?;
        return Ok(());
    };
    let store = store.as_ref();

    // Same call the write path uses -- one Database, one buffer pool, one
    // WAL.
    let conn = store.connection()?;
    if let Err(e) = super::read_guard::ensure_read_only(&conn, &req.query) {
        write_frame(&mut stream, &ReadFrame::Error(e.to_string()))?;
        return Ok(());
    }
    drop(conn);

    // Execute through the EXISTING backend body, not a hand-rolled
    // connection + stringify: `raw_query_on` already returns
    // `Vec<Vec<String>>` -- the exact wire shape -- and already handles bare
    // BEGIN/COMMIT/ROLLBACK, which a hand-rolled path here would drop.
    let slow = crate::phase_clock::SlowOp::start(|| {
        format!(
            "read query `{}`",
            req.query
                .chars()
                .take(80)
                .collect::<String>()
                .replace('\n', " ")
        )
    });
    let rows = crate::graph::raw_query_on(store, &req.query);
    drop(slow);
    match rows {
        Ok(rows) => {
            for chunk in rows.chunks(req.chunk_size.max(1)) {
                write_frame(&mut stream, &ReadFrame::Rows(chunk.to_vec()))?;
            }
            // Always sent, including for zero rows: this frame is what makes
            // an empty result distinguishable from a truncated stream.
            write_frame(&mut stream, &ReadFrame::End)?;
        }
        Err(e) => write_frame(&mut stream, &ReadFrame::Error(e.to_string()))?,
    }
    Ok(())
}

/// Holds one lease until its client goes away, on its own thread so a held
/// lease never occupies a pool worker (a handful of idle sessions would
/// otherwise starve every read). Detached: it ends on EOF, on `end_all`, or
/// with the process.
fn park_lease(leases: Arc<LeaseBook>, pid: u32, mut stream: ReadStream) {
    // Held across the spawn and the registration: the lease thread's
    // deregistration waits for it, a failed spawn -- which drops the stream
    // inside `spawn` -- never has a handle registered, and `end_all` can
    // neither miss this lease nor shut down an fd number since reused.
    #[cfg(unix)]
    let mut book = leases.lock();
    #[cfg(not(unix))]
    let book = leases.lock();
    if book.closing {
        return; // dropped unacked: the client retries against a successor
    }
    #[cfg(unix)]
    let id = leases.next.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    let handle = stream.lease_shutdown();
    // Counted before the thread exists, so its `lease_closed` can never run
    // first and underflow the count, on any platform.
    leases.liveness.lease_opened();
    let owner = leases.clone();
    let attached_at = std::time::Instant::now();
    let spawned = std::thread::Builder::new()
        .name("infigraph-lease".into())
        .spawn(move || {
            // Acknowledge first: a client that sees EOF with no ack is
            // talking to a daemon without leases (or one that could not park
            // this one) and stops, instead of reconnecting in a loop.
            let _ = write_frame(&mut stream, &ReadFrame::End);
            // Name the holder, so a daemon that never idles out can be traced
            // to the process keeping it: the log says who attached, `ps` who
            // holds it now.
            let name = crate::ps::process_name(pid).unwrap_or_default();
            owner.liveness.owner_attached(pid, name.clone());
            eprintln!("{}", lease_attach_line(pid, &name, owner.liveness.leases()));
            // A lease client never writes after Attach: any frame, EOF or
            // error ends the lease.
            let _ = super::read_protocol::read_len_prefixed(&mut stream);
            owner.liveness.owner_detached(pid);
            #[cfg(unix)]
            owner.lock().handles.remove(&id);
            drop(stream); // only once its shutdown handle is gone
            owner.liveness.lease_closed();
            if let Some(line) =
                lease_release_line(pid, attached_at.elapsed(), owner.liveness.leases())
            {
                eprintln!("{line}");
            }
        });
    if spawned.is_err() {
        leases.liveness.lease_closed();
        eprintln!("[lease] could not park a lease for pid {pid}; dropping it");
        return;
    }
    #[cfg(unix)]
    if let Some(handle) = handle {
        book.handles.insert(id, handle);
    }
    drop(book);
}

/// The one `daemon.log` line a lease gets, at release, or none for a lease
/// under a second: short CLI runs (hook-driven ones especially) would
/// otherwise add an attach/release pair each (#203 M4).
fn lease_attach_line(pid: u32, name: &str, held: usize) -> String {
    if name.is_empty() {
        format!("[lease] attached pid {pid} ({held} held)")
    } else {
        format!("[lease] attached pid {pid} ({name}) ({held} held)")
    }
}

fn lease_release_line(pid: u32, held: std::time::Duration, remaining: usize) -> Option<String> {
    (held >= std::time::Duration::from_secs(1)).then(|| {
        format!(
            "[lease] pid {pid} held {}s ({remaining} held)",
            held.as_secs()
        )
    })
}

/// Runs `serve` on its own thread, never a pool worker: control can wait
/// `CONTROL_REPLY_TIMEOUT` and a write minutes, and a few of those on the
/// pool would stop every read. Never joined by the service -- the
/// coordinator counts it through the port instead (see `InFlightGuard`).
fn spawn_on_port(
    port: Option<Arc<CoordinatorPort>>,
    name: &'static str,
    mut stream: ReadStream,
    serve: impl FnOnce(&CoordinatorPort, &mut ReadStream) + Send + 'static,
) {
    let Some(port) = port else {
        let _ = write_reply::<_, ()>(&mut stream, &OpReply::Err(NO_CONTROL.to_string()));
        return;
    };
    let guard = port.enter();
    // The stream is handed over only once the thread exists, so a failed
    // spawn can still answer the client instead of hanging up on it -- a
    // hang-up would read as an incompatible build.
    let (hand_over, take) = mpsc::channel::<ReadStream>();
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _guard = guard;
            if let Ok(mut stream) = take.recv() {
                serve(&port, &mut stream);
            }
        });
    match spawned {
        Ok(_) => {
            let _ = hand_over.send(stream);
        }
        Err(e) => {
            eprintln!("[{name}] could not start a thread: {e}");
            let _ = write_reply::<_, ()>(
                &mut stream,
                &OpReply::Err(format!("the daemon could not start a thread: {e}")),
            );
        }
    }
}

fn serve_control(port: &CoordinatorPort, request: ControlRequest, stream: &mut ReadStream) {
    let reply = match port.submit_control(request) {
        Err(msg) => OpReply::Err(msg),
        Ok(rx) => match rx.recv_timeout(CONTROL_REPLY_TIMEOUT) {
            Ok(Ok(())) => OpReply::Ok(()),
            Ok(Err(msg)) => OpReply::Err(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => OpReply::Err(format!(
                "the coordinator did not answer within {}s",
                CONTROL_REPLY_TIMEOUT.as_secs()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => OpReply::Err(SHUTTING_DOWN.to_string()),
        },
    };
    let _ = write_reply(stream, &reply);
}

/// One socket write (#204): admit it, ack, wait for the coordinator's
/// answer while watching for the client to leave, then answer.
fn serve_socket_write(port: &CoordinatorPort, request: WriteRequest, stream: &mut ReadStream) {
    let (reply, rx) = WriteReply::channel_watching(stream.left_probe());
    let client = reply.client();
    if let Err(msg) = port.admit_write(request, reply, || stream.peer_closed()) {
        let _ = write_reply::<_, ()>(stream, &OpReply::Err(msg));
        return;
    }
    if write_reply(stream, &OpReply::Ok(())).is_err() {
        client.set_gone();
        return;
    }
    loop {
        match rx.recv_timeout(GONE_POLL) {
            Ok(result) => {
                let _ = write_reply(stream, &OpReply::Ok(result));
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stream.peer_closed() {
                    client.set_gone();
                    return;
                }
            }
            // `Drop` answers every unsent reply, so this is unreachable in
            // practice; answer rather than hang up if it ever is not.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ =
                    write_reply::<_, WriteResult>(stream, &OpReply::Err(SHUTTING_DOWN.to_string()));
                return;
            }
        }
    }
}

/// How often a waiting write checks that its client is still there (#204 D2).
/// This ends the connection thread's wait; the coordinator does not rely on
/// it, and asks the connection itself when it picks a write up.
pub const GONE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

type Job = Box<dyn FnOnce() + Send + 'static>;

/// A fixed-size worker pool.
///
/// Fixed, not unbounded: a burst of clients must wait for a free worker
/// rather than spawn unbounded threads inside the daemon. Hand-rolled
/// rather than a new dependency -- the crate spawns threads directly
/// elsewhere and this is a channel plus N workers.
struct Pool {
    tx: Option<mpsc::Sender<Job>>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Pool {
    fn new(workers: usize) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        let workers = (0..workers.max(1))
            .map(|_| {
                let rx = rx.clone();
                std::thread::spawn(move || loop {
                    // The guard is scoped to this statement so the next
                    // worker can take the lock while this one runs its job.
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                })
            })
            .collect();
        Self {
            tx: Some(tx),
            workers,
        }
    }

    fn execute(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Box::new(job));
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Closing the channel is how workers learn to exit.
        self.tx.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod lease_log_tests {
    use super::{lease_attach_line, lease_release_line};
    use std::time::Duration;

    /// #203 M4: one line per lease, at release, and none for a lease under
    /// a second -- hook-driven CLI runs otherwise fill daemon.log.
    #[test]
    fn the_attach_line_names_the_process_when_it_is_known() {
        assert_eq!(
            lease_attach_line(26947, "infigraph-mcp", 3),
            "[lease] attached pid 26947 (infigraph-mcp) (3 held)"
        );
        assert_eq!(
            lease_attach_line(26947, "", 1),
            "[lease] attached pid 26947 (1 held)"
        );
    }

    #[test]
    fn a_short_lease_is_not_logged_and_a_long_one_is_one_line() {
        assert_eq!(lease_release_line(7, Duration::from_millis(300), 0), None);
        assert_eq!(
            lease_release_line(7, Duration::from_secs(42), 3).as_deref(),
            Some("[lease] pid 7 held 42s (3 held)")
        );
    }
}

#[cfg(test)]
mod empty_connection_tests {
    use super::*;

    /// A client that connects and closes without a word (a liveness probe, a
    /// lease check) is counted and never logged; a real failure still is.
    #[test]
    fn a_connection_that_sent_nothing_is_counted_and_not_logged() {
        let before = empty_connections();

        let silent = note_connection(Err(anyhow::Error::new(NoRequest)));
        let real = note_connection(Err(anyhow::anyhow!("malformed request frame: eof")));
        let fine = note_connection(Ok(()));

        assert_eq!(silent, None, "an empty connection is not a failure");
        assert_eq!(empty_connections(), before + 1);
        assert_eq!(real.as_deref(), Some("malformed request frame: eof"));
        assert_eq!(fine, None);
        assert_eq!(
            empty_connections(),
            before + 1,
            "only the empty one counted"
        );
    }

    #[test]
    fn the_frame_reader_names_an_empty_stream_as_no_request() {
        let err = read_client_frame(&mut std::io::empty()).unwrap_err();
        assert!(err.is::<NoRequest>(), "{err:#}");
        assert_eq!(format!("{err:#}"), "no request");
    }
}
