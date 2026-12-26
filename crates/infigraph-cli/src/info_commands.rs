use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use infigraph_core::daemon_protocol::{WatchAction, WatchRole};
use infigraph_core::graph::symbol_text;
use infigraph_core::CodeIndex;
use infigraph_languages::bundled_registry;
use serde_json::json;

pub(crate) fn cmd_stats(root: &Path) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;
    let stats = prism.stats()?;
    println!("{}", stats);
    Ok(())
}

pub(crate) fn cmd_languages(project_root: Option<&Path>) -> Result<()> {
    let registry = crate::full_registry(project_root)?;
    println!("Available languages:");
    for pack in registry.languages() {
        let backend = match &pack.backend {
            infigraph_core::lang::ParserBackend::TreeSitter { .. } => "tree-sitter",
            infigraph_core::lang::ParserBackend::Custom(_) => "grammar-plugin",
        };
        println!(
            "  {} ({}) [{}]",
            pack.name,
            pack.extensions.join(", "),
            backend
        );
    }
    Ok(())
}

pub(crate) fn cmd_symbols(root: &Path, file: &str) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;

    let backend = prism.backend().context("graph not initialized")?;
    let symbols = backend.symbols_in_file(file)?;
    if symbols.is_empty() {
        println!(
            "No symbols found for '{}'. Run 'infigraph index' first.",
            file
        );
        return Ok(());
    }

    print!("{}", symbol_text::symbols_in_file(&symbols));
    Ok(())
}

pub(crate) fn cmd_skeleton(root: &Path, file: &str) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;

    let backend = prism.backend().context("graph not initialized")?;
    let result = backend.skeleton(file)?;
    print!("{}", result);
    Ok(())
}

pub(crate) fn cmd_ingest(
    root: &Path,
    schema_id: Option<&str>,
    data_file: Option<&str>,
    source_dir: Option<&str>,
) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init()?;

    let schemas = infigraph_core::structured::discover_schemas(root)?;

    if schemas.is_empty() {
        println!("No structured schemas found.");
        println!("Create .toml schema files in .infigraph/structured-schemas/ or ~/.infigraph/structured-schemas/");
        return Ok(());
    }

    let sid = match schema_id {
        Some(id) => id,
        None => {
            println!("Available schemas:\n");
            for (path, schema) in &schemas {
                println!(
                    "  {} — {} (table: {}, {} columns, {} edges)\n    Source: {}\n",
                    schema.schema.schema_id,
                    schema.schema.name,
                    schema.schema.node_table,
                    schema.schema.columns.len(),
                    schema.schema.edges.len(),
                    path.display(),
                );
            }
            return Ok(());
        }
    };

    let (_, schema) = schemas
        .iter()
        .find(|(_, s)| s.schema.schema_id == sid)
        .context(format!("schema '{}' not found", sid))?;

    let backend = prism.backend().context("graph not initialized")?;

    if let Some(dir) = source_dir {
        let result =
            backend.ingest_structured_directory(&schema.schema, std::path::Path::new(dir))?;
        println!(
            "Ingested directory '{}' using schema '{}': {} nodes, {} edges",
            dir, sid, result.nodes_created, result.edges_created
        );
    } else {
        let file =
            data_file.context("--data-file or --source required when --schema is specified")?;
        let result = backend.ingest_structured_file(&schema.schema, std::path::Path::new(file))?;
        println!(
            "Ingested '{}' using schema '{}': {} nodes, {} edges",
            file, sid, result.nodes_created, result.edges_created
        );
    }
    Ok(())
}

pub(crate) fn cmd_index_manifests(root: &Path) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init()?;
    let backend = prism.backend().context("graph not initialized")?;
    let results = infigraph_core::manifest::index_manifests(root, backend)?;
    if results.is_empty() {
        println!("No manifests found.");
        return Ok(());
    }
    let total: usize = results.iter().map(|r| r.deps.len()).sum();
    println!(
        "Indexed {} manifests, {} dependencies:\n",
        results.len(),
        total
    );
    for r in &results {
        println!(
            "  {} [{}]: {} deps",
            r.manifest_file,
            r.ecosystem,
            r.deps.len()
        );
    }

    // Create LINKS_TO edges from manifests to indexed docs via doc_urls
    if let Ok(doc_idx) = infigraph_docs::DocIndex::open_existing(root) {
        if let Some(doc_store) = doc_idx.store() {
            let all_doc_ids: std::collections::HashSet<String> = doc_store
                .get_doc_hashes()
                .unwrap_or_default()
                .keys()
                .cloned()
                .collect();
            for r in &results {
                if !r.doc_urls.is_empty() {
                    infigraph_docs::links::link_manifest_doc_urls(
                        doc_store,
                        &r.manifest_file,
                        &r.doc_urls,
                        &all_doc_ids,
                    );
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn cmd_dependencies(root: &Path, ecosystem: Option<&str>) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init()?;
    let backend = prism.backend().context("graph not initialized")?;
    let mut deps = infigraph_core::manifest::query_deps(backend)?;
    if let Some(eco) = ecosystem {
        deps.retain(|d| d.ecosystem == eco);
    }
    if deps.is_empty() {
        println!("No dependencies found. Run 'infigraph index-manifests' first.");
        return Ok(());
    }
    println!("Dependencies ({}):\n", deps.len());
    let mut cur_eco = String::new();
    for d in &deps {
        if d.ecosystem != cur_eco {
            println!("  [{}]", d.ecosystem);
            cur_eco = d.ecosystem.clone();
        }
        let dev_tag = if d.is_dev { " (dev)" } else { "" };
        println!("    {}@{}{}", d.name, d.version, dev_tag);
    }
    Ok(())
}

pub(crate) fn cmd_api_surface(root: &Path, file_filter: Option<&str>) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;
    let backend = prism.backend().context("graph not initialized")?;
    let mut syms = backend.get_api_surface()?;
    if let Some(f) = file_filter {
        syms.retain(|s| s.file.contains(f));
    }

    print!("{}", symbol_text::api_surface(&syms));
    Ok(())
}

pub(crate) fn cmd_file_deps(root: &Path, file: &str) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;
    let backend = prism.backend().context("graph not initialized")?;
    let deps = backend.get_file_deps(file)?;
    println!("File dependencies for '{}':\n", file);
    println!("  Imports ({}):", deps.imports.len());
    for f in &deps.imports {
        println!("    → {}", f);
    }
    if deps.imports.is_empty() {
        println!("    (none)");
    }
    println!("\n  Imported by ({}):", deps.imported_by.len());
    for f in &deps.imported_by {
        println!("    ← {}", f);
    }
    if deps.imported_by.is_empty() {
        println!("    (none)");
    }
    Ok(())
}

pub(crate) fn cmd_type_hierarchy(root: &Path, symbol: &str, depth: u32) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;
    let backend = prism.backend().context("graph not initialized")?;
    let hier = backend.get_type_hierarchy(symbol, depth)?;
    print!("{}", symbol_text::type_hierarchy(&hier));
    Ok(())
}

pub(crate) fn cmd_test_coverage(root: &Path, file_filter: Option<&str>) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;
    let backend = prism.backend().context("graph not initialized")?;
    let mut cov = backend.get_test_coverage()?;
    if let Some(f) = file_filter {
        cov.covered.retain(|s| s.file.contains(f));
        cov.uncovered.retain(|s| s.file.contains(f));
        let total = cov.covered.len() + cov.uncovered.len();
        cov.coverage_pct = (cov.covered.len() * 100).checked_div(total).unwrap_or(0);
        cov.covered_count = cov.covered.len();
        cov.uncovered_count = cov.uncovered.len();
    }

    print!("{}", symbol_text::test_coverage(&cov));
    Ok(())
}

/// R5.4 (#79) daemon shutdown watchdog: the ordinary (nothing in flight)
/// grace period before considering a hard exit.
const SHUTDOWN_WATCHDOG_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// Backstop ceiling for how long the watchdog will keep deferring while
/// `index.lock` is genuinely still held by this process -- long enough for
/// a real full reindex ("can take minutes"), short enough to still catch a
/// truly stuck write eventually.
const SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING: std::time::Duration =
    std::time::Duration::from_secs(600);

/// Whether the daemon shutdown watchdog should keep deferring its hard
/// exit rather than kill the process now. Split out from the `ctrlc`
/// handler so this budget-vs-in-flight-work decision is directly testable
/// with synthetic durations, without spawning a real daemon and waiting
/// out real timers.
///
/// True for the first `grace` (the original, unconditional R5.4 budget --
/// covers the ordinary case where nothing is in flight and the loop is
/// either already exiting or genuinely wedged for some other reason).
/// After that, true only while `index_op_in_progress` is still reported,
/// up to `in_progress_ceiling` -- confirmed real write work in progress is
/// not evidence of a wedge, and killing through it is exactly what leaves
/// an unreplayed WAL behind (github.com/pradeepmouli/infigraph#92).
fn watchdog_should_defer(
    elapsed_since_signal: std::time::Duration,
    grace: std::time::Duration,
    in_progress_ceiling: std::time::Duration,
    index_op_in_progress: bool,
) -> bool {
    if elapsed_since_signal < grace {
        return true;
    }
    index_op_in_progress && elapsed_since_signal < in_progress_ceiling
}

/// Log a panic in this process before it unwinds, instead of leaving no
/// trace at all -- `infigraph daemon` had neither a panic hook nor a
/// signal handler until R3.1.4's hardening pass; the signal handler
/// (`ctrlc::set_handler`, below in `cmd_daemon`) already existed, this was
/// the missing half. The line goes to stderr only, not to a file of its
/// own: this process's stderr is already redirected to `daemon.log` by
/// `build_daemon_command`, so a second explicit file write would just
/// double every line. It is written through `proclog::stderr_line`, which
/// ignores a failed write, because a hook that panics aborts the process.
fn install_daemon_panic_hook() {
    infigraph_core::proclog::install_panic_hook(|desc, bt| {
        infigraph_core::proclog::stderr_line(&format!("[daemon] PANIC: {desc}\n{bt}"));
    });
}

pub(crate) fn cmd_daemon(root: &Path, debounce: u64) -> Result<()> {
    // Belt-and-braces: spawn_daemon (watch/daemon.rs) already strips
    // INFIGRAPH_BACKEND when it spawns this process normally. This
    // covers the case where someone runs `infigraph daemon` directly
    // from a shell that happens to have INFIGRAPH_BACKEND=daemon set --
    // without this, the daemon's own CodeIndex::open (reached via
    // watch_project -> open_transient) would select DaemonKuzu on
    // itself and deadlock waiting on a request nothing serves.
    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    // What this process is, said before anything is opened: every place it
    // asks for afterwards follows from it. Where the worktrees of the
    // repository keep one graph (`[graph] shared_worktrees`), one process
    // writes it for all of them, so this one is the repository's host or
    // hands its root to the host there is. Anywhere else a daemon serves the
    // one root it was started for, from that root's own `.infigraph`.
    let hosted = {
        let place = infigraph_core::place::StorePlace::of(root);
        place.is_shared().then(|| place.dir().to_path_buf())
    };
    // A host is asked for roots by path and leaves the directory it was
    // started in, so its own root is spelled in full from here on. A daemon
    // of one root keeps the path it was given, as it always did.
    let canonical;
    let root = match &hosted {
        Some(_) => {
            canonical = infigraph_core::project::canonicalize_lenient(root);
            canonical.as_path()
        }
        None => root,
    };
    match &hosted {
        Some(store_dir) => infigraph_core::place::this_process_hosts(store_dir),
        None => infigraph_core::place::this_process_serves_one_root(),
    }

    // Lead our own process group, so the hard-exit path below can kill
    // every descendant as a unit with no chance of reaching anything else.
    // A daemon spawned by `spawn_daemon` already leads one (setsid); this
    // covers `infigraph daemon` run by hand from a shell, where the group
    // would otherwise be that shell job's.
    infigraph_core::daemon::lifecycle::lead_own_process_group();

    // The daemon otherwise has no panic hook at all: a panic anywhere in
    // this process (this thread or any spawned one) unwinds silently past
    // `build_daemon_command`'s redirected stderr with no line marking it
    // happened, leaving exactly the same blank trail an uncatchable
    // SIGKILL does. `eprintln!` here lands in daemon.log for free (see the
    // `[daemon-start]` banner below for why) -- no separate log target
    // needed.
    install_daemon_panic_hook();
    // The panic hook cannot see an uncaught C++ exception inside lbug --
    // that aborts the process. This handler prints the in-flight
    // `write_phase` from SIGABRT so the abort at least names its phase
    // (#132), then lets the abort proceed.
    infigraph_core::write_phase::install_abort_breadcrumb();

    // Test-only: deterministically exercise the hook above without relying
    // on a real, hard-to-trigger internal panic. Mirrors
    // `FORCE_COMPRESS_PANIC`/`FORCE_DEDUP_PANIC` in infigraph-mcp.
    if std::env::var_os("INFIGRAPH_TEST_DAEMON_PANIC").is_some() {
        panic!("INFIGRAPH_TEST_DAEMON_PANIC forced panic");
    }

    if infigraph_core::daemon::lifecycle::is_remote_backend() {
        println!(
            "File watching is not supported in remote mode (Neo4j backend). \
             Reindexing is triggered via webhooks instead."
        );
        return Ok(());
    }
    // Before the lock, the doc watcher and the read service. The write
    // coordinator checks the root too, but only once all of those have
    // started, which in `$HOME` gave the doc watcher time to attach to the
    // whole home directory (#207).
    infigraph_core::daemon::ensure_watchable_root(root)?;

    let host_lock = match &hosted {
        Some(store_dir) => match host_or_hand_over(store_dir, root)? {
            Some(lock) => Some(lock),
            // The host serves this root now; nothing is left for this
            // process to do.
            None => return Ok(()),
        },
        None => None,
    };
    let served = std::sync::Arc::new(Served::new(hosted.clone()));
    if let Some(store_dir) = &hosted {
        // The log and the working directory of a host are the repository's,
        // not those of the worktree it happened to be started in: that
        // worktree can be removed while others are served.
        infigraph_core::daemon::host::log_beside(store_dir);
        let _ = std::env::set_current_dir(store_dir);
    }
    // Its own root first, and before a host listens: the root it was started
    // for is in the list before any other can be asked for, or leave it.
    let own = start_root(root, &served, debounce)?;
    install_shutdown_handler(std::sync::Arc::clone(&served));
    let listener = match &hosted {
        Some(store_dir) => {
            let host = std::sync::Arc::clone(&served);
            let dir = store_dir.clone();
            Some(
                infigraph_core::daemon::host::Listener::start(store_dir, move |request| {
                    host.answer(&dir, request, debounce)
                })
                .with_context(|| {
                    format!(
                        "could not listen for the other worktrees of {}",
                        store_dir.display()
                    )
                })?,
            )
        }
        None => None,
    };

    let own = run_root(own, debounce);
    if let (Some(_), Err(e)) = (&hosted, &own) {
        // Said when it happens: a host may serve other worktrees for hours
        // before it returns this.
        eprintln!("[daemon] {} is no longer served: {e:#}", root.display());
    }
    // A host lives for as long as it serves any worktree.
    served.wait_until_none_is_served();
    drop(listener);
    drop(host_lock);
    own
}

/// Become the host of the graph in `store_dir`, or have the host there is
/// serve `root`: `None` once it does.
fn host_or_hand_over(
    store_dir: &Path,
    root: &Path,
) -> Result<Option<infigraph_core::lockfile::LockFile>> {
    use infigraph_core::daemon::control::ControlError;
    use infigraph_core::daemon::host;
    /// How long a host that is starting or exiting is given to settle.
    const SETTLE: std::time::Duration = std::time::Duration::from_secs(30);

    std::fs::create_dir_all(store_dir)
        .with_context(|| format!("could not create {}", store_dir.display()))?;
    let lock_path = host::lock_path(store_dir);
    let started = std::time::Instant::now();
    loop {
        if let Some(lock) = infigraph_core::lockfile::try_acquire(&lock_path, "daemon-host")? {
            return Ok(Some(lock));
        }
        match host::ask_to_serve(store_dir, root) {
            Ok(()) => {
                eprintln!(
                    "[daemon-start] pid={} handed {} to the daemon that hosts this repository{}; \
                     its log is {}",
                    std::process::id(),
                    root.display(),
                    infigraph_core::lockfile::read_holder(&lock_path)
                        .map(|h| format!(" (PID {})", h.pid))
                        .unwrap_or_default(),
                    store_dir.join("daemon.log").display(),
                );
                return Ok(None);
            }
            // No listener yet, or none any more, or one that closed on the
            // request as its process ended: the host is starting or exiting,
            // and its lock says which shortly.
            Err(ControlError::NoDaemon | ControlError::Incompatible | ControlError::Lost) => {}
            Err(ControlError::Refused(why)) if why == host::EXITING => {}
            Err(e) => anyhow::bail!(
                "the daemon that hosts this repository would not serve {}: {e}",
                root.display()
            ),
        }
        if started.elapsed() >= SETTLE {
            anyhow::bail!(
                "{} is held, but its holder never answered a request to serve {}",
                lock_path.display(),
                root.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The roots this process serves: one, or every worktree a host has been
/// asked for. What a signal stops, and what tells a host it may exit.
struct Served {
    /// The directory of the graph this process hosts, when it is a host.
    host: Option<std::path::PathBuf>,
    /// The process-lifetime token; each root's own is its child.
    token: tokio_util::sync::CancellationToken,
    state: std::sync::Mutex<ServedState>,
    changed: std::sync::Condvar,
    /// Held while a root asked for is looked up and started, so two requests
    /// for one root do not both try for its `watch.lock`.
    starting: std::sync::Mutex<()>,
}

#[derive(Default)]
struct ServedState {
    roots: std::collections::HashMap<std::path::PathBuf, ServedRoot>,
    /// Set once, when the last root has gone or a signal came: no root is
    /// taken on after it.
    closed: bool,
}

struct ServedRoot {
    stop: std::sync::mpsc::Sender<()>,
    /// The root's own token, a child of the process's.
    token: tokio_util::sync::CancellationToken,
    lock_path: std::path::PathBuf,
    /// Its coordinator has returned: still in the list, and on its way out
    /// of it. A root told to stop reads the same by its cancelled token.
    leaving: bool,
}

/// What [`Served::wait_while_leaving`] found.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    /// Served, and not on its way out.
    Served,
    /// Not in the list.
    Gone,
    /// Still on its way out when the wait ran out.
    StillLeaving,
}

impl Served {
    fn new(host: Option<std::path::PathBuf>) -> Self {
        Self {
            host,
            token: tokio_util::sync::CancellationToken::new(),
            state: std::sync::Mutex::default(),
            changed: std::sync::Condvar::new(),
            starting: std::sync::Mutex::new(()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ServedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(
        &self,
        root: &Path,
        stop: std::sync::mpsc::Sender<()>,
        token: tokio_util::sync::CancellationToken,
        lock_path: std::path::PathBuf,
    ) -> Result<()> {
        let mut state = self.state();
        if state.closed {
            anyhow::bail!(infigraph_core::daemon::host::EXITING);
        }
        state.roots.insert(
            root.to_path_buf(),
            ServedRoot {
                stop,
                token,
                lock_path,
                leaving: false,
            },
        );
        Ok(())
    }

    /// Whether `root` is in the list, on its way out of it or not.
    fn serves(&self, root: &Path) -> bool {
        self.state().roots.contains_key(root)
    }

    /// Whether the list takes on no more roots: its last one has gone, or a
    /// signal came.
    fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// `root`'s coordinator has returned: what is left is its teardown.
    fn mark_leaving(&self, root: &Path) {
        if let Some(served) = self.state().roots.get_mut(root) {
            served.leaving = true;
        }
    }

    /// Tell one root to stop, as a signal tells them all: its coordinator's
    /// stop channel and its own token. `false` when it is not served.
    fn release(&self, root: &Path) -> bool {
        let state = self.state();
        let Some(served) = state.roots.get(root) else {
            return false;
        };
        // The cancelled token is what says it is on its way out
        // (`wait_while_leaving`), as it does for a root a signal stops.
        let _ = served.stop.send(());
        served.token.cancel();
        true
    }

    /// Where `root` stands, once it is not on its way out or `limit` is up.
    /// A root that is leaving still holds its `watch.lock`, so whoever wants
    /// it served waits for it to go and then starts it afresh.
    fn wait_while_leaving(&self, root: &Path, limit: std::time::Duration) -> Standing {
        let until = std::time::Instant::now() + limit;
        let mut state = self.state();
        loop {
            match state.roots.get(root) {
                None => return Standing::Gone,
                // A cancelled token is a root that was told to stop and has
                // yet to say it is leaving.
                Some(served) if !served.leaving && !served.token.is_cancelled() => {
                    return Standing::Served
                }
                Some(_) => {}
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Standing::StillLeaving;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// `root` is served no longer; the last one to go closes the list.
    fn remove(&self, root: &Path) {
        let mut state = self.state();
        if state.roots.remove(root).is_some() && state.roots.is_empty() {
            state.closed = true;
        }
        self.changed.notify_all();
    }

    /// Ask every root to stop, and take on no more. Returns the roots that
    /// were asked, each with its `watch.lock`.
    fn stop_all(&self) -> Vec<(std::path::PathBuf, std::path::PathBuf)> {
        let mut state = self.state();
        state.closed = true;
        let mut asked = Vec::with_capacity(state.roots.len());
        for (root, served) in &state.roots {
            let _ = served.stop.send(());
            asked.push((root.clone(), served.lock_path.clone()));
        }
        asked.sort();
        self.token.cancel();
        asked
    }

    fn wait_until_none_is_served(&self) {
        let mut state = self.state();
        while !state.roots.is_empty() {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.closed = true;
    }

    /// What a host answers on its own endpoint.
    fn answer(
        self: &std::sync::Arc<Self>,
        store_dir: &Path,
        request: &infigraph_core::daemon::host::Request,
        debounce: u64,
    ) -> std::result::Result<infigraph_core::daemon::host::Answer, String> {
        use infigraph_core::daemon::host::{Answer, Request, EXITING};
        let spelled = infigraph_core::project::canonicalize_lenient;
        match request {
            Request::Serve(more) => self
                .serve_more(store_dir, &more.serve_root, debounce)
                .map(|()| Answer::Done),
            Request::Release(one) => {
                let root = spelled(&one.release_root);
                let was_served = self.release(&root);
                if was_served {
                    eprintln!("[daemon] asked to let {} go; stopping it", root.display());
                }
                Ok(Answer::Is(was_served))
            }
            // A host that takes on no more roots says so, and not "no":
            // whoever asks is deciding whether this process goes on.
            Request::Serves(_) if self.is_closed() => Err(EXITING.to_string()),
            Request::Serves(asked) => Ok(Answer::Is(self.serves(&spelled(&asked.served_root)))),
        }
    }

    /// A host's answer to [`infigraph_core::daemon::host::ask_to_serve`]:
    /// start serving `root` on a thread of its own, and return once its
    /// `watch.lock` is held.
    fn serve_more(
        self: &std::sync::Arc<Self>,
        store_dir: &Path,
        root: &Path,
        debounce: u64,
    ) -> std::result::Result<(), String> {
        /// A root's start is a lock, a banner and two small sweeps.
        const START: std::time::Duration = std::time::Duration::from_secs(20);

        let root = infigraph_core::project::canonicalize_lenient(root);
        let place = infigraph_core::place::StorePlace::of(&root);
        if !place.is_shared() || place.dir() != store_dir {
            return Err(format!(
                "{} does not keep its graph in {}",
                root.display(),
                store_dir.display()
            ));
        }
        // Waited for outside `starting`: a root that takes its time to leave
        // holds up nobody who asks for another.
        let still_leaving = || {
            Err(format!(
                "{} is still being stopped; try again once it has",
                root.display()
            ))
        };
        match self.wait_while_leaving(&root, START) {
            Standing::Served => return Ok(()),
            Standing::Gone => {}
            Standing::StillLeaving => return still_leaving(),
        }
        let _one_at_a_time = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        // Again under it: another request for this root may have started it.
        match self.wait_while_leaving(&root, std::time::Duration::ZERO) {
            Standing::Served => return Ok(()),
            Standing::Gone => {}
            Standing::StillLeaving => return still_leaving(),
        }
        infigraph_core::daemon::ensure_watchable_root(&root).map_err(|e| format!("{e:#}"))?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let served = std::sync::Arc::clone(self);
        let named = root.clone();
        std::thread::Builder::new()
            .name("daemon-root".into())
            // The stack every command runs on (`main`): the first root's
            // coordinator has it, and so have the others.
            .stack_size(32 * 1024 * 1024)
            .spawn(move || match start_root(&root, &served, debounce) {
                Ok(started) => {
                    let _ = ready_tx.send(Ok(()));
                    if let Err(e) = run_root(started, debounce) {
                        eprintln!("[daemon] {} is no longer served: {e:#}", root.display());
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                }
            })
            .map_err(|e| format!("could not start a thread for {}: {e}", named.display()))?;
        ready_rx
            .recv_timeout(START)
            .unwrap_or_else(|_| Err(format!("{} did not start in time", named.display())))
    }
}

/// One root this process has taken on: its `watch.lock`, its place in
/// [`Served`], and what stops its coordinator. Dropping it gives all three
/// back.
struct StartedRoot {
    root: std::path::PathBuf,
    served: std::sync::Arc<Served>,
    stop_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// The token every cancellable task of this root hangs
    /// off: the code-watch producer (spawned inside run_write_coordinator),
    /// full-reindex builds, and SCIP enrichment. Cancelling it tears all of
    /// them down; the coordinator's own loop exits on `stop_rx` instead, which
    /// the handler below sends alongside the cancel.
    token: tokio_util::sync::CancellationToken,
    lock: Option<infigraph_core::lockfile::LockFile>,
}

impl Drop for StartedRoot {
    fn drop(&mut self) {
        self.token.cancel();
        // The lock before the list: leaving the list is what lets a host
        // exit, and an exit that overtook the lock's own drop would leave its
        // payload naming a dead process (#188).
        drop(self.lock.take());
        // The mark before the list: leaving the list lets a waiting request
        // start this root afresh, and its new mark must not be taken off by
        // this one's end.
        infigraph_core::daemon::lease::unmark_self_daemon(&self.root);
        if self.served.host.is_some() {
            // What a daemon of one worktree gives up by exiting, a host
            // gives up here: it lives on, and may serve this root again.
            infigraph_core::degraded::live::root_left(&self.root);
            infigraph_core::daemon::fault::forget_own(&self.root.join(".infigraph"));
        }
        self.served.remove(&self.root);
    }
}

/// Take `root` on: hold its `watch.lock` and enter it in `served`.
fn start_root(root: &Path, served: &std::sync::Arc<Served>, debounce: u64) -> Result<StartedRoot> {
    // Hold exclusive lock for lifetime — signals liveness to ensure_watcher_running.
    let lock_path = root.join(".infigraph").join("watch.lock");
    let lock = match &served.host {
        Some(_) => acquire_watch_lock_past_probes(&lock_path)?,
        None => acquire_watch_lock(&lock_path)?,
    };
    // #38: a daemon never leases itself -- one that did would never idle
    // out. Nothing in this process reaches a lifecycle entry point today
    // (the backend is pinned local above); this makes that structural.
    infigraph_core::daemon::lease::mark_self_daemon(root);

    // R3.1.4g/#115: a crash's cause is only diagnosable if a human (or
    // future tooling) can tell which generation's output in the shared,
    // appended-to daemon.log is whose. `eprintln!` here lands in daemon.log
    // itself (build_daemon_command redirects this process's stderr there;
    // stdout, where the `println!` calls below go, is discarded when
    // spawned via that path) -- a banner naming this instance's pid,
    // start time, and build gives every generation a clear, greppable
    // boundary.
    eprintln!(
        "[daemon-start] pid={} started_at={} build_hash={}{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        infigraph_core::build_hash(),
        // A host's log is every worktree's: say whose start this is.
        match &served.host {
            Some(_) => format!(" root={}", root.display()),
            None => String::new(),
        },
    );

    // #180 ask 2: a SIGKILL, or an lbug SIGABRT (#132), runs no code at all, so
    // the dying daemon cannot reap its own SCIP indexer or drop the half-written
    // output. A fresh daemon is the first thing in a position to. Placed after
    // `acquire_watch_lock` above, so only the daemon that actually won this
    // project reclaims, and before the coordinator starts below, so an adoptable
    // `.scip` is still on disk for the enrichment that follows.
    let (reaped, dropped) = crate::index::reclaim_dead_scip_runs(root);
    if reaped > 0 || dropped > 0 {
        eprintln!(
            "[daemon-start] reclaimed SCIP scratch left by dead runs: reaped {reaped} process \
             group(s), dropped {dropped} truncated file(s)"
        );
    }

    // Indexing is otherwise the only thing that rewrites the project's managed
    // instruction blocks, so a changed block never reached a project until
    // someone reindexed it. Every indexed project runs a daemon, so refreshing
    // here delivers it on the next start; a block already current is left
    // alone, and a root that is not a project store gets nothing. Never
    // fatal: the graph is the daemon's job.
    crate::agent::refresh_project_instructions(root);

    println!(
        "Watching {} (debounce {}ms) — Ctrl-C to stop",
        root.display(),
        debounce
    );

    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    // Built before it is entered, so a refusal below still gives the lock
    // and the mark back.
    let started = StartedRoot {
        root: root.to_path_buf(),
        served: std::sync::Arc::clone(served),
        stop_rx: Some(stop_rx),
        token: served.token.child_token(),
        lock: Some(lock),
    };
    served.add(root, stop_tx, started.token.clone(), lock_path)?;
    Ok(started)
}

/// Stop every served root on a signal, and bound how long that may take.
fn install_shutdown_handler(served: std::sync::Arc<Served>) {
    ctrlc::set_handler(move || {
        // The roots as they stand now: one that finishes cleanly leaves the
        // list, and the hard exit below still has to speak for it.
        let at_signal = served.stop_all();
        // R5.4 (#79): bound the graceful path. The watch loop's shutdown
        // waits out in-flight drains; if one is wedged (stuck on a lock or
        // a hung query), that wait never ends and the daemon becomes an
        // unkillable-by-SIGTERM orphan -- exactly what graceful shutdown
        // exists to prevent.
        //
        // The original version of this watchdog used a flat 5s timer, which
        // conflated "wedged" with "still doing a legitimately long write" --
        // a full reindex can take minutes (see run_write_coordinator's
        // own shutdown comment), and killing straight through one corrupts
        // the graph exactly like any other unclean shutdown (an unreplayed
        // WAL left behind for the next opener to trip over -- see
        // github.com/pradeepmouli/infigraph#92; this is exactly how that
        // hazard occurs, not just a theoretical risk). `index.lock` held by
        // this same process is the same signal the watch loop's own
        // shutdown path already waits on, so use it here too: give the
        // ordinary (nothing in flight) case its original 5s budget, but
        // defer the hard exit for as long as real write work is confirmed
        // still in progress, up to a much longer ceiling that remains as a
        // backstop against a genuinely stuck write.
        let host = served.host.clone();
        std::thread::spawn(move || {
            const POLL: std::time::Duration = std::time::Duration::from_millis(500);

            let start = std::time::Instant::now();
            while watchdog_should_defer(
                start.elapsed(),
                SHUTDOWN_WATCHDOG_GRACE,
                SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
                at_signal
                    .iter()
                    .any(|(root, _)| infigraph_core::ops::index_op_held_by_self(root)),
            ) {
                std::thread::sleep(POLL);
            }

            eprintln!("[daemon] graceful shutdown exceeded its budget -- hard exit");
            // #146: a hard exit mid-write leaves an unreplayed WAL, which the
            // dead-holder guard refuses. Record that this was *our own*
            // deliberate exit, and what was in flight, so the next opener can
            // say what happened instead of implying the graph is corrupt.
            let mut stores: Vec<std::path::PathBuf> = at_signal
                .iter()
                .map(|(root, _)| infigraph_core::place::store_dir(root))
                .collect();
            stores.dedup();
            for store in &stores {
                infigraph_core::recovery::record_unclean_exit(
                    store,
                    "daemon graceful shutdown exceeded its budget",
                );
            }
            // Release the read endpoint by hand: exiting here skips every
            // `Drop`, including the listener's, and the socket it leaves
            // behind is what locks the *next* daemon out of this project
            // with `Address already in use`. `bind`'s `try_overwrite` is
            // the other half of this pair; this half spares every reader in
            // between a refused connection.
            for (root, _) in &at_signal {
                infigraph_core::daemon::read_endpoint::ReadEndpoint::for_root(root).unlink();
            }
            // Likewise the lock's payload: `LockFile`'s `Drop` clears it, and
            // this exit skips that too, leaving `watch.lock` naming a dead pid
            // that reads as a live daemon to whoever is diagnosing one (#188).
            for (_, lock) in &at_signal {
                infigraph_core::lockfile::clear_payload(lock);
            }
            // A host's own name and lock, for the same two reasons.
            if let Some(store_dir) = &host {
                infigraph_core::daemon::host::Listener::unlink(store_dir);
                infigraph_core::lockfile::clear_payload(&infigraph_core::daemon::host::lock_path(
                    store_dir,
                ));
            }
            // Reap descendants the same way, and for the same reason (#163).
            // SCIP indexers run under `tokio::process` with
            // `kill_on_drop(true)`, which fires from `Drop` -- and
            // `std::process::exit` runs no destructors, so it never does. A
            // rust-analyzer run outlived its daemon by 51 minutes this way,
            // finished, and wrote 65 MB of `.scip` nobody would read. Kills
            // the group rather than known children: rust-analyzer spawns
            // `cargo metadata`, so reaping only direct children strands
            // grandchildren. This kills us too, hence last.
            // #180 ask 1: say what this exit abandons. The only other
            // "abandoned" line (below) covers the `ScipImport` cancellation
            // arm, so a hard exit dropped a SCIP generation with no trace at
            // all -- the 51-minute orphan in #163 was invisible in the log.
            // Names the files rather than counting them: each carries its
            // indexer and run id, which is what makes the leftovers in
            // `.infigraph/scip-tmp` interpretable afterwards.
            let abandoned: Vec<std::path::PathBuf> = at_signal
                .iter()
                .flat_map(|(root, _)| crate::index::own_pending_scip_scratch(root))
                .collect();
            if !abandoned.is_empty() {
                let names: Vec<String> = abandoned
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                    .collect();
                eprintln!(
                    "[daemon] abandoning {} in-flight SCIP scratch file(s) on hard exit: {} \
                     -- the next daemon adopts a completed one and drops a `.partial` as \
                     truncated",
                    names.len(),
                    names.join(", ")
                );
            }
            if !infigraph_core::daemon::lifecycle::kill_own_process_group() {
                eprintln!(
                    "[daemon] not a process-group leader, so any SCIP indexer still running \
                     will outlive this exit -- see `infigraph ps`"
                );
            }
            std::process::exit(1);
        });
    })
    .ok();
}

/// Serve `started`'s root until it is stopped: its document watcher, its
/// read service and its write coordinator.
fn run_root(mut started: StartedRoot, debounce: u64) -> Result<()> {
    let root = started.root.clone();
    let root = root.as_path();
    let stop_rx = started.stop_rx.take().expect("a root is run once");
    // Existing document indexes stay on (docs opt-in, decision 2): record
    // `[docs] enabled = true` for a project that has a `docs.kuzu` and no
    // recorded choice, before the doc thread first reads the switch. Never
    // fatal: the graph is the daemon's job.
    match infigraph_core::docs_switch::migrate_existing_index(root) {
        Ok(true) => eprintln!(
            "[daemon-start] documents: kept the existing index on ([docs] enabled = true)"
        ),
        Ok(false) => {}
        Err(e) => eprintln!("[daemon-start] documents: could not record [docs] enabled: {e:#}"),
    }
    let doc_watch = std::sync::Arc::new(std::sync::Mutex::new(DocWatchThread::new(
        root.to_path_buf(),
        debounce,
    )));
    // Honor the persisted enable/disable policy on every daemon start
    // (fresh daemon, crash-restart, `daemon-restart`) -- mirrors the
    // equivalent gate on `code_watch.start()` in `run_write_coordinator`.
    // Without it, `watch-docs disable` stops a *live* daemon's doc-watching
    // but a restart silently resumes it.
    if infigraph_core::watch::config::watch_enabled_at(root, "watch_docs") {
        doc_watch.lock().unwrap().start();
    }

    // Lets `Control { role: Docs, .. }` reach this thread from the
    // coordinator, which lives in infigraph-core and knows nothing about
    // doc-watching (#155).
    let docs_control: std::sync::Arc<dyn infigraph_core::daemon::DocsHandle> =
        std::sync::Arc::new(DocWatchHandle(
            std::sync::Arc::clone(&doc_watch),
            infigraph_core::project::canonicalize_lenient(root),
        ));

    let on_full_reindex: std::sync::Arc<infigraph_core::daemon::FullReindexCallback> =
        std::sync::Arc::new(
            move |root: std::path::PathBuf,
                  job: infigraph_core::daemon::ScipEnrichJob,
                  token: tokio_util::sync::CancellationToken,
                  submit: infigraph_core::daemon::coordinator_port::WriteSubmitter| {
                let languages: std::collections::HashSet<String> =
                    job.languages.into_iter().collect();
                // Part A (running the external indexer binaries) is
                // deliberately unlocked -- it can take several minutes on a
                // real multi-language repo and touches nothing in the graph.
                // Only the import step below needs `index.lock`. `token` is
                // this callback's own child of `daemon_token`, checked
                // between each indexer launch so a daemon shutdown stops
                // starting further indexers without discarding results from
                // ones that already finished.
                let results = crate::index::run_scip_indexers(&root, &languages, &token);
                if results.is_empty() {
                    return;
                }
                // Submit each generated `.scip` file as a real
                // `WriteRequest::ScipImport`, through the coordinator's own
                // port (#204), and so through the exact same
                // background-task-and-reap machinery
                // (`try_start_scip_import`/`finish_scip_import`) a
                // client-submitted import goes through -- no separate
                // direct-write code path for "the daemon triggered this
                // itself" vs "an external caller asked for it". Blocking
                // here on the reply is safe: this whole closure already runs
                // on its own background `Task::spawn_blocking("scip-enrich",
                // ...)`, not the coordinator's own tick thread, so it doesn't
                // stall drains, other requests, or fsevents.
                let infigraph_dir = root.join(".infigraph");
                // What this run did, written once the loop is done (#209):
                // an indexer's refusal used to reach only this daemon's log.
                let mut record = crate::index::ScipRun::new();
                for result in &results {
                    record.indexer_result(result);
                }
                for crate::index::IndexerResult {
                    label,
                    path: scip_path,
                    verdict,
                } in results
                {
                    match verdict {
                        crate::index::IndexerVerdict::Ok if scip_path.exists() => {}
                        // Nothing to import: the indexer ran clean and found no
                        // documents. Settled in the ledger, not imported.
                        crate::index::IndexerVerdict::EmptyIndex { hash, .. } => {
                            crate::index::settle_indexer_output(
                                &infigraph_dir,
                                label,
                                hash,
                                job.ast_generation,
                                job.input_digests.get(label).map(String::as_str),
                            );
                            continue;
                        }
                        _ => {
                            let _ = std::fs::remove_file(&scip_path);
                            continue;
                        }
                    }
                    // #138: once the coordinator loop is exiting nothing will
                    // ever serve this import, and the loop's exit joins this
                    // very callback -- so don't submit into the void, and
                    // don't leave the `.scip` for the next daemon to inherit.
                    if token.is_cancelled() {
                        let _ = std::fs::remove_file(&scip_path);
                        eprintln!("[daemon] SCIP {label} import skipped: daemon shutting down");
                        continue;
                    }
                    // #184: an unchanged `.scip` costs a parse and a full
                    // document walk to discover it changes nothing. `None`
                    // means the file couldn't be read, which must import
                    // rather than skip; the generation half of the check
                    // means a rebuilt graph never skips, since its enrichment
                    // is genuinely gone; and the digest half means a file
                    // written again since, which lost its enrichment, is not
                    // skipped because the output happens to be the same.
                    let scip_hash = infigraph_core::scip::scip_output_hash(&scip_path);
                    if infigraph_core::scip::scip_import_should_skip(
                        &infigraph_dir,
                        label,
                        scip_hash,
                        job.scip_generation,
                        job.input_digests.get(label).map(String::as_str),
                    ) {
                        let _ = std::fs::remove_file(&scip_path);
                        eprintln!(
                            "[daemon] SCIP {label} import skipped: output unchanged since the \
                             import that enriched generation {}",
                            job.scip_generation
                        );
                        record.unchanged();
                        continue;
                    }
                    // Stamp the generation this run started from, not the
                    // one the graph reaches by the time the import lands --
                    // drains that arrived while the indexers ran are not in
                    // this `.scip` file.
                    let request = infigraph_core::daemon_protocol::WriteRequest::ScipImport {
                        scip_path: scip_path.clone(),
                        enriched_ast_generation: Some(job.ast_generation),
                    };
                    // The token bounds the wait, not a timeout: a large repo's import
                    // (COPY/UNWIND against tens of thousands of symbols) can take
                    // minutes, and a daemon shutdown ends the wait within one poll.
                    match submit.submit(request, &token) {
                        Ok(infigraph_core::daemon_protocol::WriteResult::ScipImportOk(stats)) => {
                            record.imported(&stats);
                            // The coordinator's own `finish_scip_import` already
                            // logged the structured completion line.
                            //
                            // Record only on success, and record the
                            // generation this import *stamped* (the one it
                            // was asked to enrich), not the one the graph
                            // was at beforehand -- that stamped value is
                            // what a later run will read back as the
                            // graph's current `scip_generation`.
                            if let Some(hash) = scip_hash {
                                crate::index::settle_indexer_output(
                                    &infigraph_dir,
                                    label,
                                    hash,
                                    job.ast_generation,
                                    stats.input_digest.as_deref(),
                                );
                            }
                        }
                        Ok(infigraph_core::daemon_protocol::WriteResult::Err { message }) => {
                            eprintln!("[daemon] SCIP {label} import failed: {message}");
                            record.import_failed(label, &message);
                            // Keep a good output a transient failure left behind
                            // (a later run can adopt it); drop an unusable one.
                            crate::index::discard_output_after_failed_import(label, &scip_path);
                        }
                        Ok(_) => {
                            // ScipImport only ever replies ScipImportOk or Err.
                        }
                        Err(e)
                            if e
                                .downcast_ref::<
                                    infigraph_core::daemon_protocol::WriteRequestCancelled,
                                >()
                                .is_some() =>
                        {
                            let _ = std::fs::remove_file(&scip_path);
                            eprintln!(
                                "[daemon] SCIP {label} import abandoned: daemon shut down before \
                                 the coordinator served it"
                            );
                        }
                        Err(e) => {
                            eprintln!("[daemon] SCIP {label} import request failed: {e}");
                            record.import_failed(label, &format!("the request failed: {e:#}"));
                        }
                    }
                }
                record.finish(&infigraph_dir);
            },
        );

    // The document half of the read service. Opened here because
    // `infigraph-core` cannot name `DocStore`. It registers whether or not
    // the project has documents (they are opt-in; a missing store answers
    // "not indexed"). Only a store that exists but will not open fails it,
    // and then the daemon still serves the code graph.
    let docs_reads = match infigraph_docs::daemon_source::daemon_read_sources(root) {
        Ok(source) => Some(source),
        Err(e) => {
            // Reported to clients through the status socket (#75); `set`
            // also writes it to this daemon's log, once.
            infigraph_core::degraded::live::set(
                root,
                infigraph_core::degraded::DegradedMode::DocReadsUnavailable {
                    reason: format!("{e:#}"),
                },
            );
            None
        }
    };

    let coordinator = infigraph_core::daemon::run_write_coordinator(
        root,
        bundled_registry,
        debounce,
        stop_rx,
        |evt| {
            println!("[watch] {evt}");
        },
        0,
        None::<fn(&infigraph_core::IndexResult)>,
        true,
        Some(on_full_reindex),
        &started.token,
        Some(docs_control),
        docs_reads,
    );

    // Unconditional, so the paths that leave the loop without going through
    // the token (stop_rx, the watch.stop sentinel, a vanished root) still
    // tear down everything hanging off it.
    started.token.cancel();
    // From here the root only tears down: whoever asks for it now waits for
    // that and starts it afresh.
    started.served.mark_leaving(&started.root);
    let stragglers = {
        let mut doc_watch = doc_watch.lock().unwrap();
        doc_watch.stop();
        std::mem::take(&mut doc_watch.stragglers)
    };
    if started.served.host.is_some() && !stragglers.is_empty() {
        // A daemon of one root leaves a reindex that will not stop to end
        // with the process. A host goes on, so the reindex would go on
        // writing in a worktree that reads as let go: the root stays held,
        // and on its way out, until the reindex ends.
        eprintln!(
            "[daemon] {} is held until its document reindex ends: this process goes on \
             serving other worktrees",
            started.root.display()
        );
        DocWatchThread::wait_out_stragglers(stragglers);
    }
    coordinator?;

    println!("Watch stopped.");
    Ok(())
}

/// The daemon's doc-watch thread and the shutdown flag it polls, bundled so
/// a `Control { role: Docs, .. }` request can stop and restart it. Each start
/// gets a *fresh* flag: `watch_docs_daemon_loop` only ever reads it, and a
/// reused one would still be latched from the last stop.
struct DocWatchThread {
    root: std::path::PathBuf,
    debounce: u64,
    /// The coordinator's door, once it has one (`DocsHandle::bind_submitter`):
    /// the document sink submits its index runs through it.
    submitter: DocSubmitterSlot,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Threads a stop gave up waiting for: each is inside a reindex it
    /// cannot be called out of, and ends when that does.
    stragglers: Vec<std::thread::JoinHandle<()>>,
}

type DocSubmitterSlot = std::sync::Arc<
    std::sync::Mutex<
        Option<(
            infigraph_core::daemon::coordinator_port::WriteSubmitter,
            tokio_util::sync::CancellationToken,
        )>,
    >,
>;

/// The coordinator as the document sink's submit target: a write goes to it
/// as a client's would, and the sink's worker thread waits for the answer.
struct CoordinatorSubmit(
    infigraph_core::daemon::coordinator_port::WriteSubmitter,
    tokio_util::sync::CancellationToken,
);

impl infigraph_docs::path_queue::DocSubmit for CoordinatorSubmit {
    fn submit(
        &self,
        request: infigraph_core::daemon_protocol::WriteRequest,
    ) -> anyhow::Result<infigraph_core::daemon_protocol::WriteResult> {
        self.0.submit(request, &self.1)
    }
}

/// `cmd_daemon`'s doc-watch thread as the coordinator's `DocsHandle`.
struct DocWatchHandle(
    std::sync::Arc<std::sync::Mutex<DocWatchThread>>,
    /// The root in its canonical spelling, for `is_busy`, which the
    /// coordinator asks on every tick.
    std::path::PathBuf,
);

impl infigraph_core::daemon::DocsHandle for DocWatchHandle {
    fn control(
        &self,
        action: infigraph_core::daemon_protocol::WatchAction,
    ) -> std::result::Result<(), String> {
        let doc_watch = &self.0;
        action.drive(
            || doc_watch.lock().unwrap().stop(),
            || doc_watch.lock().unwrap().start(),
        );
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.0.lock().unwrap().is_running()
    }

    fn is_busy(&self) -> bool {
        infigraph_docs::watch::reindex_in_progress_at(&self.1)
    }
    fn bind_submitter(
        &self,
        submitter: infigraph_core::daemon::coordinator_port::WriteSubmitter,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        let slot = self.0.lock().unwrap().submitter.clone();
        *slot.lock().unwrap() = Some((submitter, cancel));
    }
    fn index_docs(
        &self,
        full: bool,
    ) -> std::result::Result<infigraph_core::daemon_protocol::DocIndexStats, String> {
        let root = self.0.lock().unwrap().root.clone();
        infigraph_docs::ops::index_docs(&root, full).map_err(|e| format!("{e:#}"))
    }
    fn index_doc_paths(
        &self,
        upserts: &[String],
        removals: &[String],
        whole: bool,
    ) -> std::result::Result<usize, String> {
        let root = self.0.lock().unwrap().root.clone();
        infigraph_docs::ops::index_doc_paths(&root, upserts, removals, whole)
            .map_err(|e| format!("{e:#}"))
    }
    fn ack_docs(
        &self,
        acks: &[infigraph_core::daemon_protocol::DocAck],
        drop: &[String],
    ) -> std::result::Result<(usize, usize), String> {
        let root = self.0.lock().unwrap().root.clone();
        infigraph_docs::ops::ack_docs(&root, acks, drop).map_err(|e| format!("{e:#}"))
    }
}

impl DocWatchThread {
    fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn new(root: std::path::PathBuf, debounce: u64) -> Self {
        DocWatchThread {
            root,
            debounce,
            submitter: DocSubmitterSlot::default(),
            shutdown: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            handle: None,
            stragglers: Vec::new(),
        }
    }

    /// Wait for every thread a stop gave up on. For a process that goes on
    /// after this root has stopped: left alone, they would go on writing the
    /// root's document index under whoever believes the root is let go.
    fn wait_out_stragglers(stragglers: Vec<std::thread::JoinHandle<()>>) {
        for reindex in stragglers {
            let _ = reindex.join();
        }
    }

    fn start(&mut self) {
        // Running already: nothing to do -- there is no paused-but-alive
        // state any more (#155 removed the stop file that created one).
        if self.is_running() {
            return;
        }
        // A self-terminated loop (panic) is respawned, mirroring
        // `CodeWatch::start()`'s `is_finished()` guard (c9dae4b).
        self.handle.take();
        self.shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let root = self.root.clone();
        let debounce = self.debounce;
        let shutdown = std::sync::Arc::clone(&self.shutdown);
        let submitter = self.submitter.clone();
        self.handle = Some(std::thread::spawn(move || {
            // The document sink, once the coordinator has a port to submit to.
            let sink_root = root.clone();
            let make_sink = move || -> Option<Box<dyn infigraph_core::watch::sink::WatchSink>> {
                let (submitter, cancel) = submitter.lock().unwrap().clone()?;
                Some(Box::new(infigraph_docs::watch::document_sink(
                    &sink_root,
                    std::sync::Arc::new(CoordinatorSubmit(submitter, cancel)),
                    debounce,
                )))
            };
            if let Err(e) =
                infigraph_docs::watch::watch_docs_daemon_loop(&root, shutdown, make_sink)
            {
                eprintln!("[doc-watch-daemon] error: {e}");
            }
        }));
    }

    /// Stop the thread, waiting [`DOC_WATCH_STOP_GRACE`] for it. One still
    /// reindexing after that is kept in `stragglers`.
    fn stop(&mut self) {
        self.stop_within(DOC_WATCH_STOP_GRACE)
    }

    fn stop_within(&mut self, grace: std::time::Duration) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.stragglers.retain(|reindex| !reindex.is_finished());
        if let Some(handle) = self.handle.take() {
            if let Err(still_running) = join_within(handle, grace) {
                eprintln!(
                    "{} [doc-watch-daemon] still reindexing {}s after a stop was asked; not \
                     waiting for it any longer",
                    infigraph_core::watch::log_stamp(),
                    grace.as_secs()
                );
                self.stragglers.push(still_running);
            }
        }
    }
}

/// How long a stop waits for a doc reindex that is already running. A reindex
/// cannot be interrupted, so an unbounded join made the whole daemon's
/// shutdown (SIGTERM, `daemon-stop`) wait for it; a daemon stuck inside one
/// ignored every stop for minutes and had to be killed with SIGKILL, which
/// leaves the graph's WAL unreplayed.
const DOC_WATCH_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

/// Joins `handle` if it finishes within `grace`; otherwise leaves it running
/// and hands it back, for a caller that has to wait it out. Dropped, it ends
/// with the process.
fn join_within(
    handle: std::thread::JoinHandle<()>,
    grace: std::time::Duration,
) -> Result<(), std::thread::JoinHandle<()>> {
    let deadline = std::time::Instant::now() + grace;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            return Err(handle);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = handle.join();
    Ok(())
}

#[cfg(test)]
mod doc_watch_straggler_tests {
    use super::DocWatchThread;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// A reindex that outlasts a stop is kept, not dropped: a process that
    /// goes on serving other worktrees waits it out before it lets the
    /// worktree go.
    #[test]
    fn a_reindex_that_outlasts_a_stop_is_kept_and_can_be_waited_out() {
        let done = Arc::new(AtomicBool::new(false));
        let mut thread = DocWatchThread::new(std::path::PathBuf::from("/nowhere"), 0);
        thread.handle = Some(std::thread::spawn({
            let done = Arc::clone(&done);
            move || {
                std::thread::sleep(Duration::from_millis(600));
                done.store(true, Ordering::SeqCst);
            }
        }));

        thread.stop_within(Duration::from_millis(50));

        assert!(!done.load(Ordering::SeqCst), "the stop gave up on it");
        assert_eq!(thread.stragglers.len(), 1, "and kept it");
        DocWatchThread::wait_out_stragglers(std::mem::take(&mut thread.stragglers));
        assert!(done.load(Ordering::SeqCst), "waited out, it has ended");
    }

    #[test]
    fn a_reindex_that_ends_in_time_leaves_nothing_to_wait_for() {
        let mut thread = DocWatchThread::new(std::path::PathBuf::from("/nowhere"), 0);
        thread.handle = Some(std::thread::spawn(|| {}));
        thread.stop_within(Duration::from_secs(5));
        assert!(thread.stragglers.is_empty());
    }
}

#[cfg(test)]
mod join_within_tests {
    use super::join_within;
    use std::time::{Duration, Instant};

    #[test]
    fn a_thread_that_finishes_in_time_is_joined() {
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(50)));
        assert!(join_within(handle, Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn a_thread_that_does_not_finish_is_given_up_on_at_the_deadline() {
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(5)));
        let started = Instant::now();
        assert!(join_within(handle, Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

pub(crate) fn cmd_watch_stop(root: &Path) -> Result<()> {
    let lock_path = root.join(".infigraph").join("watch.lock");

    if !infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_path) {
        println!("No watcher running.");
        return Ok(());
    }

    stop_via_sentinel(root)?;
    println!("Stop signal sent. Watcher will exit within ~1 second.");
    Ok(())
}

/// The out-of-band stop (#155): works when the daemon cannot take a control
/// frame, because the coordinator checks for this file on its own.
pub(crate) fn stop_via_sentinel(root: &Path) -> Result<()> {
    std::fs::write(root.join(".infigraph").join("watch.stop"), b"")?;
    Ok(())
}

pub(crate) enum DaemonStop {
    Stopped,
    NotRunning,
    /// The daemon could not take the request; the sentinel was written.
    ViaSentinel(String),
}

/// Ask a daemon to stop over its socket, falling back to the `watch.stop`
/// sentinel whenever it cannot act on the request (#155): an incompatible
/// build, no answer, or a refusal -- a wedged coordinator refuses rather
/// than hangs (a full queue, or its own reply timeout), and that is the
/// case the sentinel exists for. A daemon already shutting down counts as
/// stopped.
pub(crate) fn request_daemon_stop(root: &Path) -> Result<DaemonStop> {
    use infigraph_core::daemon::control::{send_control, ControlError};
    use infigraph_core::daemon::coordinator_port::SHUTTING_DOWN;
    match send_control(root, WatchRole::Daemon, WatchAction::Stop) {
        Ok(()) => Ok(DaemonStop::Stopped),
        Err(ControlError::Refused(m)) if m == SHUTTING_DOWN => Ok(DaemonStop::Stopped),
        Err(ControlError::NoDaemon) => Ok(DaemonStop::NotRunning),
        Err(e) => {
            stop_via_sentinel(root)?;
            Ok(DaemonStop::ViaSentinel(e.to_string()))
        }
    }
}

pub(crate) fn cmd_watch_status(root: &Path) -> Result<()> {
    let result = infigraph_core::daemon::control::query_status(root);
    println!(
        "{}",
        infigraph_core::daemon::control::describe_status(root, &result)
    );
    Ok(())
}

/// Whether a daemon is running for `root`: the lock says so, or -- for one
/// whose `watch.lock` was unlinked out from under it -- a live
/// `infigraph daemon` process has `root` as its cwd, or the daemon that
/// hosts the repository's worktrees says it serves `root` (a host's cwd is
/// beside the graph, not in any worktree). A caller that trusted the lock
/// alone would report "No daemon running" (stop) or start a second writer
/// beside the first (restart).
fn daemon_present(root: &Path) -> bool {
    use infigraph_core::daemon::lifecycle as lc;
    lc::daemon_is_alive(&root.join(".infigraph").join("watch.lock"))
        || !lc::find_daemons_for(root).is_empty()
        || infigraph_core::daemon::host::host_of(root).is_some()
}

/// [`stop_daemon_and_wait`] for a worktree served by `host`, the process that
/// serves every worktree of its repository: ask the worktree's coordinator to
/// stop, and wait for its `watch.lock` to come free, which it does last,
/// after the coordinator has returned and its document watcher has stopped.
/// If the worktree's own endpoint does not get it there, the host is asked to
/// let it go. The host itself is never signalled here.
fn stop_hosted_root_and_wait(
    root: &Path,
    host: &infigraph_core::daemon::host::Host,
    budget: std::time::Duration,
) -> Result<()> {
    use infigraph_core::daemon::control::ControlError;
    use infigraph_core::daemon::host as hosting;
    use infigraph_core::daemon::lifecycle as lc;
    let lock_path = root.join(".infigraph").join("watch.lock");
    let spelled = infigraph_core::project::canonicalize_lenient(root);
    // The lock, and then the host's own word: the lock's file can be removed
    // from under a host that still serves the worktree, and a missing file
    // reads as free.
    let still_served = || {
        if lc::daemon_is_alive(&lock_path) {
            return true;
        }
        match hosting::serves(&host.store_dir, &spelled) {
            Ok(serves) => serves,
            Err(ControlError::NoDaemon) => false,
            // Exiting, or not answering: it has let go once it is gone.
            Err(_) => !lc::live_daemons(&[host.pid]).is_empty(),
        }
    };
    let let_go = |budget: std::time::Duration| {
        let until = std::time::Instant::now() + budget;
        loop {
            if !still_served() {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let asked_at = std::time::Instant::now();
    // The worktree's own endpoint first: its coordinator answers once it has
    // taken the stop. One that is not reached this way is not waited for.
    if matches!(request_daemon_stop(root)?, DaemonStop::Stopped) && let_go(budget) {
        return Ok(());
    }
    let asked = hosting::ask_to_release(&host.store_dir, &spelled);
    if let_go(budget) {
        return Ok(());
    }
    let pid = host.pid;
    anyhow::bail!(
        "daemon {pid}, which hosts this repository's worktrees, did not stop serving {} within \
         {}s of a stop request and of being asked to let it go ({}), so it may still write there: \
         a write that is under way is finished first. Retry in a moment; `infigraph kill {pid}` \
         stops the daemon for every worktree, and each is served again on its next command.",
        root.display(),
        asked_at.elapsed().as_secs(),
        match asked {
            Ok(true) => "it took the request".to_string(),
            Ok(false) => "it says it does not serve it".to_string(),
            Err(e) => e.to_string(),
        }
    )
}

/// Ask `root`'s daemon to stop, then wait up to 10s for its PROCESS to exit,
/// not merely for the lock to look free. A daemon releases `watch.lock`
/// while it is still draining in-flight work and closing the graph, so
/// polling liveness alone returns early: `daemon-restart` once spawned a
/// replacement alongside a daemon that still had the graph open read-write
/// (sittir, 2026-09-08), and `git worktree remove` fails half-done when a
/// daemon keeps writing into the directory it is deleting. Errs if the
/// process has not exited in time.
pub(crate) fn stop_daemon_and_wait(root: &Path) -> Result<()> {
    use infigraph_core::daemon::lifecycle as lc;
    const BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
    let lock_path = root.join(".infigraph").join("watch.lock");
    // A worktree its repository's host serves has no process of its own to
    // wait out or to signal: the process serves the other worktrees too.
    if let Some(host) = infigraph_core::daemon::host::host_of(root) {
        return stop_hosted_root_and_wait(root, &host, BUDGET);
    }
    // Never signalled from here, whatever a lock's payload says: it serves
    // other worktrees.
    let host_pid = infigraph_core::daemon::host::host_at(root).map(|host| host.pid);
    // Read the holder BEFORE asking it to stop: the lock payload naming it
    // is gone by the time we need it to confirm the exit.
    let holder_pid = infigraph_core::lockfile::read_holder(&lock_path).map(|h| h.pid);
    // The lock and the socket are how a daemon is normally reached and
    // judged, and both are plain files that a half-finished `git worktree
    // remove`, a `git clean` or a hand `rm` can take from a live process. So
    // the process itself -- `infigraph daemon` with this root as its cwd --
    // is a second witness, taken before anything is asked of it.
    let mut candidates: Vec<u32> = holder_pid.into_iter().collect();
    for pid in lc::find_daemons_for(root) {
        if !candidates.contains(&pid) {
            candidates.push(pid);
        }
    }
    candidates.retain(|pid| Some(*pid) != host_pid);
    // Whatever the stop's outcome, the checks below decide whether the
    // daemon actually went.
    request_daemon_stop(root)?;
    let confirmed = lc::confirm_daemon_exited(&lock_path, holder_pid, BUDGET);
    // A daemon that took the request but is unreachable never exits on it,
    // and `confirmed` cannot tell (a missing lock file reads as free):
    // whatever is still running gets the graceful signal.
    let still_running = lc::live_daemons(&candidates);
    let survivors = lc::terminate_and_wait(&still_running, BUDGET);
    if survivors.is_empty() && (confirmed || !lc::daemon_is_alive(&lock_path)) {
        return Ok(());
    }
    match survivors.first().copied().or(holder_pid) {
        Some(pid) => anyhow::bail!(
            "daemon {pid} did not exit within 10s of a stop request and a SIGTERM, so it may \
             still hold the graph. Check `infigraph ps` (which will not list it once it has \
             released watch.lock) and, if it is still running, `infigraph kill {pid}`, then retry."
        ),
        None => anyhow::bail!("daemon did not exit within 10s of a stop request"),
    }
}

/// Stop the detached `scip-enrich` still running for `root`, if any, and say
/// so. `infigraph index` leaves it running after it returns and it keeps
/// writing into `.infigraph/`, so a `git worktree remove` racing it fails
/// half-done. The worktree hook reaches this before the remove
/// (`daemon-stop --wait`) and after it (`worktree teardown`), which works
/// once the directory is gone because the child is found by its argv and cwd.
pub(crate) fn stop_scip_enrich_for(root: &Path) {
    let root = infigraph_core::project::canonicalize_lenient(root);
    let stopped = infigraph_core::daemon::lifecycle::stop_scip_enrich(
        &root,
        std::time::Duration::from_secs(10),
    );
    if !stopped.is_empty() {
        println!(
            "Stopped {} scip-enrich process(es) for {}.",
            stopped.len(),
            root.display()
        );
    }
}

pub(crate) fn cmd_daemon_stop(root: &Path, wait: bool) -> Result<()> {
    // Before the "no daemon" early return below: a child can outlive, or
    // exist without, any daemon. And before the daemon stops, since its
    // imports are routed to the daemon.
    if wait {
        stop_scip_enrich_for(root);
    }
    // The everyday "no daemon running yet" case answers at once rather than
    // going through the control client's startup grace.
    let lock_path = root.join(".infigraph").join("watch.lock");
    // Under `--wait` the lock file is not the last word (see
    // `daemon_present`); the everyday no-daemon case stays a single probe.
    let present = if wait {
        daemon_present(root)
    } else {
        infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_path)
    };
    if !present {
        println!("No daemon running.");
        return Ok(());
    }
    if wait {
        use infigraph_core::daemon::host as hosting;
        let host = hosting::host_of(root);
        stop_daemon_and_wait(root)?;
        // A host whose last worktree this was has exited by now: the wait
        // above is for the process then, as it is for a daemon of one root.
        match host.filter(|was| hosting::host_at(root).is_some_and(|now| now.pid == was.pid)) {
            Some(host) => println!(
                "Stopped serving this worktree. The daemon (PID {}) goes on serving the \
                 repository's other worktrees.",
                host.pid
            ),
            None => println!("Daemon stopped and exited."),
        }
        return Ok(());
    }
    match request_daemon_stop(root)? {
        DaemonStop::Stopped => println!("Daemon stopped."),
        DaemonStop::NotRunning => println!("No daemon running."),
        DaemonStop::ViaSentinel(why) => {
            println!(
                "Daemon did not take the stop request ({why}); wrote the stop sentinel instead."
            )
        }
    }
    Ok(())
}

pub(crate) fn cmd_daemon_restart(root: &Path) -> Result<()> {
    use infigraph_core::daemon::host as hosting;
    use infigraph_core::daemon::lifecycle as lc;
    // A restart is of the process: a fresh one is what clears a wedged
    // daemon or picks up a new build. Where one process hosts the worktrees
    // of the repository, that process is what goes, asked the graceful way a
    // signal asks every worktree at once; the others are served again by the
    // new one on their next command. The host is the one to replace whether
    // or not it serves this worktree yet: this worktree's next daemon would
    // be handed to it otherwise, and nothing would have restarted.
    let host = hosting::host_of(root).or_else(|| {
        infigraph_core::place::StorePlace::of(root)
            .is_shared()
            .then(|| hosting::host_at(root))
            .flatten()
    });
    // A daemon of this worktree alone, which a change of
    // `[graph] shared_worktrees` can leave beside a host.
    let own_daemon = {
        let lock = root.join(".infigraph").join("watch.lock");
        let holder = infigraph_core::lockfile::read_holder(&lock).map(|h| h.pid);
        let host_pid = host.as_ref().map(|host| host.pid);
        (lc::daemon_is_alive(&lock) && holder != host_pid) || !lc::find_daemons_for(root).is_empty()
    };
    if own_daemon {
        // A daemon can only stop itself (`Control { role: Daemon }` has no
        // real Restart), so stop it and re-spawn from the CLI side, mirroring
        // `ensure_daemon_running`. Refusing to spawn when the old one has
        // not gone is strictly better than quietly creating a second writer.
        stop_daemon_and_wait(root).context("refusing to start a second daemon alongside it")?;
    }
    if let Some(host) = &host {
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
        let pid = host.pid;
        let survivors = lc::terminate_and_wait(&[pid], BUDGET);
        // The lock too: a process this build cannot tell for a daemon is
        // never signalled, and reads as no survivor.
        let still_host = hosting::host_at(root).is_some_and(|now| now.pid == pid);
        if !survivors.is_empty() || still_host {
            anyhow::bail!(
                "refusing to start a second daemon alongside it: daemon {pid}, which hosts \
                 this repository's worktrees, did not exit within 15s of a SIGTERM, so it \
                 still holds the graph. It finishes a write that is under way first, for any \
                 of its worktrees: retry in a moment. Check `infigraph ps` and, if it stays, \
                 `infigraph kill {pid}`, then retry."
            );
        }
    }

    let hosted_line = || {
        println!(
            "It hosted every worktree of this repository; the others are served again on their \
             next command."
        )
    };
    let watch_binary = std::env::current_exe()?;
    match lc::ensure_daemon_running_required(root, &watch_binary) {
        lc::DaemonStartOutcome::Spawned => {
            println!("Daemon restarted.");
            if host.is_some() {
                hosted_line();
            }
            Ok(())
        }
        // Another worktree's command can start the new host first.
        lc::DaemonStartOutcome::AlreadyRunning if host.is_some() => {
            println!("Daemon restarted (another worktree's command started the new one first).");
            hosted_line();
            Ok(())
        }
        lc::DaemonStartOutcome::AlreadyRunning => {
            println!("Daemon already running (unexpected after a confirmed stop).");
            Ok(())
        }
        lc::DaemonStartOutcome::Failed(e) => {
            anyhow::bail!("failed to restart daemon: {e}")
        }
    }
}

pub(crate) fn watch_cli_action_to_watch_action(action: &crate::WatchCliAction) -> WatchAction {
    match action {
        crate::WatchCliAction::Enable => WatchAction::Enable,
        crate::WatchCliAction::Disable => WatchAction::Disable,
        crate::WatchCliAction::Start => WatchAction::Start,
        crate::WatchCliAction::Stop => WatchAction::Stop,
        crate::WatchCliAction::Restart => WatchAction::Restart,
    }
}

pub(crate) fn cmd_watch_control(
    root: &Path,
    role: WatchRole,
    action: crate::WatchCliAction,
) -> Result<()> {
    let watch_action = watch_cli_action_to_watch_action(&action);
    if matches!(watch_action, WatchAction::Enable | WatchAction::Disable) {
        // Persisted regardless of whether a daemon is currently running --
        // the policy is meant to survive restarts, so it must apply the
        // next time one starts even if none is up right now.
        infigraph_core::watch::config::write_watch_policy(
            root,
            role,
            watch_action == WatchAction::Enable,
        )?;
    }

    // Same liveness check as cmd_daemon_stop/cmd_daemon_restart -- avoids a
    // WATCH_CONTROL_TIMEOUT hang on the everyday "no daemon running" case.
    // Enable/Disable already did their durable work above; Start/Stop/
    // Restart have nothing to act on without a live daemon.
    let lock_path = root.join(".infigraph").join("watch.lock");
    if !infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_path) {
        if matches!(watch_action, WatchAction::Enable | WatchAction::Disable) {
            println!("{role:?}: policy persisted; no daemon currently running to notify.");
        } else {
            println!("No daemon running.");
        }
        return Ok(());
    }

    infigraph_core::daemon::control::send_control(root, role, watch_action)?;
    println!("{role:?}: {watch_action:?} done.");
    Ok(())
}

pub(crate) fn acquire_watch_lock(lock_path: &Path) -> Result<infigraph_core::lockfile::LockFile> {
    infigraph_core::lockfile::try_acquire(lock_path, "cli-watch")?.ok_or_else(|| {
        // Name the actual holder (#100 item 4's confusion: "another watcher
        // is already running" fired right after an auto-watch had spawned
        // one -- factually true, but unexplained). read_holder is
        // best-effort: a mid-write payload still yields the generic form.
        match infigraph_core::lockfile::read_holder(lock_path) {
            Some(h) => anyhow::anyhow!(
                "another watcher is already running: {} (PID {}) -- often the auto-watch \
                 spawned by a recent infigraph command; `infigraph ps` lists it, \
                 `infigraph watch-stop` stops it",
                h.role,
                h.pid
            ),
            None => anyhow::anyhow!("another watcher is already running"),
        }
    })
}

/// [`acquire_watch_lock`] for a root a host takes on. Whoever asked for the
/// root is already polling its lock, and a liveness probe holds the lock for
/// the instant it looks, so one attempt can lose to the very client it is
/// made for. A probe is gone at once; a daemon is not, and still refuses.
fn acquire_watch_lock_past_probes(lock_path: &Path) -> Result<infigraph_core::lockfile::LockFile> {
    const TRIES: u32 = 40;
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(25);
    for _ in 0..TRIES {
        if let Some(lock) = infigraph_core::lockfile::try_acquire(lock_path, "cli-watch")? {
            return Ok(lock);
        }
        let held_by_a_probe = infigraph_core::lockfile::read_holder(lock_path)
            .is_none_or(|holder| holder.role.ends_with("probe"));
        if !held_by_a_probe {
            break;
        }
        std::thread::sleep(PAUSE);
    }
    acquire_watch_lock(lock_path)
}

pub(crate) fn cmd_scip_import(root: &Path, index_path: &Path) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init()?;

    let backend = prism.backend().context("graph not initialized")?;
    let abs_index = if index_path.is_absolute() {
        index_path.to_path_buf()
    } else {
        root.join(index_path)
    };

    println!("Importing SCIP index from {}", abs_index.display());
    let stats = backend.import_scip_index(&abs_index, Some(root))?;
    println!("{}", stats.report());
    Ok(())
}

pub(crate) fn cmd_index_docs(root: &Path) -> Result<()> {
    #[cfg(feature = "remote")]
    if infigraph_core::daemon::lifecycle::is_remote_backend() {
        let ns = infigraph_core::multi::Registry::load()
            .ok()
            .and_then(|reg| reg.resolve_repo_namespace(root));
        return cmd_index_docs_remote(root, ns.as_deref());
    }
    let start = std::time::Instant::now();
    let stats = infigraph_docs::ops::request_index_docs(root, false)?;
    println!(
        "{}",
        infigraph_docs::ops::stats_report("Document indexing", &stats, start.elapsed())
    );
    Ok(())
}

/// Remote (Neo4j + Postgres) mode keeps its direct write path: the store is
/// a real client/server database, and embeddings go to pgvector.
#[cfg(feature = "remote")]
pub(crate) fn cmd_index_docs_remote(root: &Path, namespace: Option<&str>) -> Result<()> {
    let start = std::time::Instant::now();
    let mut idx = infigraph_docs::DocIndex::open(root)?;
    if let Some(ns) = namespace {
        idx.set_namespace(ns);
    }
    idx.set_skip_file_embeddings(true);
    idx.init()?;
    let result = idx.index()?;
    let elapsed = start.elapsed();
    println!(
        "Document indexing complete in {:.1}s\n  Files scanned: {}\n  Files indexed: {}\n  Chunks created: {}",
        elapsed.as_secs_f64(), result.total_files, result.indexed_files, result.total_chunks
    );
    let store = idx.store().context("doc store not initialized")?;
    let stats = store.stats()?;
    println!(
        "  Total documents in store: {}\n  Total chunks in store: {}",
        stats.document_count, stats.chunk_count
    );
    let pg = infigraph_core::meta::PostgresMetaStore::connect_from_env_cached()?;
    pg.init_schema()?;
    let chunk_refs: Vec<&infigraph_docs::chunk::Chunk> = result.new_chunks.iter().collect();
    let changed_refs: Vec<&str> = result.changed_files.iter().map(|s| s.as_str()).collect();
    let count =
        infigraph_docs::embed::update_doc_embeddings_remote(store, pg, &chunk_refs, &changed_refs)?;
    if count > 0 {
        println!("Saved {} doc embeddings to Postgres pgvector", count);
    }
    Ok(())
}

pub(crate) fn cmd_reindex_docs(root: &Path) -> Result<()> {
    let start = std::time::Instant::now();
    let stats = infigraph_docs::ops::request_index_docs(root, true)?;
    println!(
        "{}",
        infigraph_docs::ops::stats_report("Document full reindex", &stats, start.elapsed())
    );
    Ok(())
}

pub(crate) fn cmd_clean_docs(root: &Path) -> Result<()> {
    infigraph_docs::ops::clean_docs(root)?;
    println!("Document index cleaned; document indexing is off for this project.");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_index_confluence(
    root: &Path,
    base_url: &str,
    space: &str,
    page_ids: Option<Vec<String>>,
    pat: Option<String>,
    email: Option<String>,
    api_token: Option<String>,
    follow_links: bool,
    follow_depth: usize,
    max_pages: usize,
) -> Result<()> {
    let client = if let Some(pat) = pat {
        infigraph_confluence::ConfluenceClient::new(base_url, &pat)
    } else if let (Some(email), Some(token)) = (email, api_token) {
        infigraph_confluence::ConfluenceClient::new_basic(base_url, &email, &token)
    } else {
        anyhow::bail!("Provide either --pat or both --email and --api-token for authentication");
    };

    let crawl = if follow_links {
        infigraph_confluence::CrawlOptions {
            follow_links: true,
            follow_depth,
            max_pages,
            same_space_only: true,
        }
    } else {
        infigraph_confluence::CrawlOptions::no_follow()
    };

    let start = std::time::Instant::now();
    let sync = infigraph_confluence::ConfluenceSync::new(client, space);

    let idx = infigraph_docs::DocIndex::open_existing(root)?;
    let store = idx.store().context("DocStore not initialized")?;

    let ids = page_ids.as_deref();
    let result = sync.sync_with_options(store, root, ids, &crawl)?;
    let elapsed = start.elapsed();

    println!(
        "Confluence sync complete in {:.1}s\n  Pages fetched: {}\n  Pages indexed: {}\n  Pages deleted: {}\n  Chunks created: {}\n  Links created: {}",
        elapsed.as_secs_f64(),
        result.pages_fetched,
        result.pages_indexed,
        result.pages_deleted,
        result.chunks_created,
        result.links_created,
    );

    let stats = store.stats()?;
    println!(
        "  Total documents in store: {}\n  Total chunks in store: {}",
        stats.document_count, stats.chunk_count
    );
    Ok(())
}

pub(crate) fn cmd_list_files(root: &Path, glob: Option<&str>) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;

    let backend = prism.backend().context("graph not initialized")?;
    let in_view = backend.scope().holds("s");
    let rows = backend.raw_query(&format!(
        "MATCH (s:Symbol) WHERE {in_view} RETURN DISTINCT s.file ORDER BY s.file"
    ))?;

    if rows.is_empty() {
        println!("No files indexed. Run 'infigraph index' first.");
        return Ok(());
    }

    let glob_pat = glob.unwrap_or("");
    let mut files: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.first().map(|s| s.as_str()))
        .filter(|f| glob_pat.is_empty() || infigraph_mcp::tools::helpers::glob_matches(glob_pat, f))
        .collect();
    files.dedup();

    println!("{} source files:", files.len());
    for f in &files {
        println!("  {}", f);
    }
    Ok(())
}

pub(crate) fn cmd_generate_test_context(
    root: &Path,
    file: Option<&str>,
    limit: usize,
) -> Result<()> {
    let registry = bundled_registry()?;
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init_read_only()?;

    let backend = prism.backend().context("graph not initialized")?;
    let ctx = backend.generate_test_context(file, limit, None)?;

    print!("{}", symbol_text::test_context(&ctx, root));
    Ok(())
}

pub(crate) fn cmd_delete_project(root: &Path) -> Result<()> {
    let project_path = PathBuf::from(root);

    // Stop watcher before removing data
    let lock_path = project_path.join(".infigraph").join("watch.lock");
    if infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_path) {
        let sentinel = project_path.join(".infigraph").join("watch.stop");
        let _ = std::fs::write(&sentinel, b"");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    // Remove the .infigraph directory within the project
    let infigraph_dir = project_path.join(".infigraph");
    if infigraph_dir.exists() {
        std::fs::remove_dir_all(&infigraph_dir).context("failed to remove .infigraph directory")?;
    }

    // Unregister from the global registry
    use infigraph_core::multi::Registry;
    let to_remove = Registry::update(|registry| Ok(registry.deregister_by_path(&project_path)))?;

    if to_remove.is_empty() {
        println!(
            "Removed .infigraph directory from {}. (Project was not in the global registry.)",
            root.display()
        );
    } else {
        println!(
            "Removed .infigraph directory and unregistered '{}' from global registry.",
            to_remove.join(", ")
        );
    }
    Ok(())
}

pub(crate) fn cmd_memory_context(
    root: &Path,
    query: &str,
    file: Option<&str>,
    depth: &str,
    sources: &str,
    limit: usize,
) -> Result<()> {
    let path = root.to_string_lossy();
    let mut args = json!({
        "path": path.as_ref(),
        "query": query,
        "depth": depth,
        "sources": sources,
        "limit": limit,
    });
    if let Some(f) = file {
        args["file"] = json!(f);
    }
    let result = infigraph_mcp::tools::memory_context::tool_memory_context(&args)?;
    println!("{result}");
    Ok(())
}

pub(crate) fn cmd_consolidate_memory(root: &Path, threshold: f64, cross_owner: bool) -> Result<()> {
    let path = root.to_string_lossy();
    let args = json!({
        "path": path.as_ref(),
        "threshold": threshold,
        "cross_owner": cross_owner,
    });
    let result = infigraph_mcp::tools::session::tool_consolidate_memory(&args)?;
    println!("{result}");
    Ok(())
}

pub(crate) fn cmd_purge_sessions(root: &Path, days: u32) -> Result<()> {
    let path = root.to_string_lossy();
    let args = json!({
        "path": path.as_ref(),
        "older_than_days": days,
    });
    let result = infigraph_mcp::tools::session::tool_purge_sessions(&args)?;
    println!("{result}");
    Ok(())
}

/// Color only when stdout is a real terminal and the user hasn't opted out
/// via `NO_COLOR` (https://no-color.org/) — piped/redirected output (logs,
/// CI, `| less`) stays plain so it greps and diffs cleanly.
/// Color on a terminal unless `NO_COLOR` is set; plain text otherwise, so
/// pipes and scripts keep the stable format.
fn doctor_report_style(verbose: bool) -> infigraph_core::doctor::ReportStyle {
    use std::io::IsTerminal;
    if std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal() {
        infigraph_core::doctor::ReportStyle::Color { verbose }
    } else {
        infigraph_core::doctor::ReportStyle::Plain
    }
}

pub(crate) fn cmd_doctor(
    root: &Path,
    global: bool,
    verbose: bool,
    docs_sync: bool,
    missing_symbols: bool,
    json: bool,
) -> Result<()> {
    if missing_symbols {
        return print_missing_symbols(root, global, json);
    }
    use infigraph_core::doctor::{
        assemble_context, format_report, projects_in_scope, run_doctor, CheckStatus, DoctorScope,
    };

    let scope = if global {
        DoctorScope::Global
    } else {
        let canonical_root = root.canonicalize().context("invalid project root")?;
        DoctorScope::Project(canonical_root)
    };
    let ctx = assemble_context(scope);
    let projects = projects_in_scope(&ctx);
    let mut report = run_doctor(ctx);
    // The document-link checks read the document store, which core cannot.
    for project in &projects {
        report
            .checks
            .extend(infigraph_docs::link_check::check_project(
                project, docs_sync,
            ));
    }
    print!("{}", format_report(&report, doctor_report_style(verbose)));

    match report.worst_status() {
        CheckStatus::Pass => Ok(()),
        CheckStatus::Warn => anyhow::bail!("doctor found warnings"),
        CheckStatus::Fail => std::process::exit(2),
    }
}

/// `doctor --missing-symbols`: every document key that resolves to no live
/// symbol, one line per place it is written (or a JSON array of the same rows).
/// It is a listing, not a check, so it exits 0 whatever it finds.
fn print_missing_symbols(root: &Path, global: bool, json: bool) -> Result<()> {
    if global {
        anyhow::bail!("--missing-symbols lists one project: run it from the project root");
    }
    let canonical_root = root.canonicalize().context("invalid project root")?;
    let rows = infigraph_docs::link_check::missing_symbols(&canonical_root)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("every document key resolves to a live symbol");
        return Ok(());
    }
    println!("{} key(s) resolve to no live symbol:", rows.len());
    for row in &rows {
        println!(
            "{}:{}  {}  -- {}",
            row.document, row.line, row.hint, row.reason
        );
    }
    Ok(())
}

/// `infigraph gc` (R7.1): evict registry entries for deleted projects,
/// optionally also age-stale ones. Planning/mutation live in
/// `infigraph_core::gc` (pure, tested there); this owns the user-facing
/// report, the confirmation-free-but-auditable persistence, and the R6.3
/// audit lines -- written only AFTER the registry save succeeds, so the
/// audit never records an eviction that didn't actually persist.
pub(crate) fn cmd_gc(root: &Path, dry_run: bool, stale_days: Option<u64>) -> Result<()> {
    let registry = infigraph_core::multi::Registry::load()?;
    let plan =
        infigraph_core::gc::plan_registry_gc(&registry, stale_days, std::time::SystemTime::now());

    // Independent of the registry plan above: a daemon can be watching a
    // deleted directory (a test's ephemeral tempdir, a project someone
    // `rm -rf`'d without `infigraph delete`) that was never a registry
    // entry in the first place, so this must not be gated on
    // `plan.is_empty()`. See `find_orphaned_daemons`'s doc comment for why
    // this needs a live-process sweep rather than the registry/lock-file
    // path the eviction above uses.
    let orphaned_daemons = infigraph_core::daemon::lifecycle::find_orphaned_daemons();

    if plan.is_empty() && orphaned_daemons.is_empty() {
        println!("Registry is clean -- nothing to evict.");
        return Ok(());
    }

    for c in &plan.evictions {
        println!("evict: {} ({}) -- {}", c.name, c.path.display(), c.reason);
    }
    for (group, member) in &plan.dangling_group_members {
        println!("prune: group '{group}' member '{member}' (no longer registered)");
    }
    for d in &orphaned_daemons {
        println!(
            "kill: infigraph daemon pid {} -- watched root no longer exists ({})",
            d.pid,
            d.cwd.display()
        );
    }

    if dry_run {
        println!(
            "\nDry run -- nothing changed. Re-run without --dry-run to evict {} entr{} and kill {} orphaned daemon{}.",
            plan.evictions.len(),
            if plan.evictions.len() == 1 { "y" } else { "ies" },
            orphaned_daemons.len(),
            if orphaned_daemons.len() == 1 { "" } else { "s" },
        );
        return Ok(());
    }

    infigraph_core::multi::Registry::update(|stored| {
        infigraph_core::gc::execute_registry_gc(stored, &plan);
        Ok(())
    })?;

    for c in &plan.evictions {
        infigraph_core::audit::audit_log(
            "gc",
            "evict-registry-entry",
            &c.reason.to_string(),
            &c.path.display().to_string(),
        );
    }
    for (group, member) in &plan.dangling_group_members {
        infigraph_core::audit::audit_log(
            "gc",
            "prune-group-member",
            "member no longer registered",
            &format!("{group}/{member}"),
        );
    }
    for d in &orphaned_daemons {
        infigraph_core::daemon::lifecycle::kill_orphaned_daemon(d.pid);
        infigraph_core::audit::audit_log(
            "gc",
            "kill-orphaned-daemon",
            "watched root no longer exists",
            &format!("pid {} ({})", d.pid, d.cwd.display()),
        );
    }
    // Every orphaned daemon killed above was already confirmed watching a
    // directory that no longer exists, so there's provably no WAL left
    // behind by *that* kill to find. This still runs, same as `kill`'s own
    // call: it sweeps every project this process knows about, so it also
    // catches damage from something else entirely (a `kill -9` run outside
    // `infigraph kill`, a crashed process) -- the same reasoning `doctor`
    // itself runs on every invocation rather than only after a change.
    if !orphaned_daemons.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(500));
        report_post_kill_wal_integrity(root);
    }

    println!(
        "\nEvicted {} registry entr{}, pruned {} group member(s), killed {} orphaned daemon{}. Audit: ~/.infigraph/logs/audit.log",
        plan.evictions.len(),
        if plan.evictions.len() == 1 { "y" } else { "ies" },
        plan.dangling_group_members.len(),
        orphaned_daemons.len(),
        if orphaned_daemons.len() == 1 { "" } else { "s" },
    );
    Ok(())
}

/// `infigraph ps` (R2.2.4): every process the durable state knows about.
pub(crate) fn cmd_ps(root: &Path) -> Result<()> {
    let registry = infigraph_core::multi::Registry::load().unwrap_or_default();
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let scope = infigraph_core::ps::ps_scope(&registry, &canonical_root);
    let scope_refs: Vec<&Path> = scope.iter().map(|p| p.as_path()).collect();
    let rows = infigraph_core::ps::list_infigraph_processes(&scope_refs);

    if rows.is_empty() {
        println!("No infigraph processes recorded (no instance registrations, no lock holders).");
        return Ok(());
    }

    // #155: ask every live daemon how it is doing, all at once.
    let daemon_rows: Vec<(usize, std::path::PathBuf)> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.alive && r.evidence.iter().any(|e| e.contains("watch.lock")))
        .filter_map(|(i, r)| r.projects.first().map(|p| (i, std::path::PathBuf::from(p))))
        .collect();
    let roots: Vec<_> = daemon_rows.iter().map(|(_, p)| p.clone()).collect();
    let statuses: std::collections::HashMap<usize, _> = daemon_rows
        .iter()
        .map(|(i, _)| *i)
        .zip(infigraph_core::daemon::control::query_status_many(&roots))
        .collect();

    let installed = infigraph_core::daemon::installed_build_hash();
    println!(
        "{:<8} {:<6} {:<10} {:<10} {:<28} {:<12} {:<7} {:<9} {:<9} {:<19} PROJECT / EVIDENCE",
        "PID", "STATE", "UPTIME", "RSS", "ROLE", "LEASES", "IDLE", "CODE", "DOCS", "BUILD"
    );
    for (i, r) in rows.iter().enumerate() {
        let state = if r.alive { "live" } else { "dead" };
        let uptime = r
            .uptime_secs
            .map(infigraph_core::ps::format_uptime)
            .unwrap_or_else(|| "-".to_string());
        let rss = r
            .rss_bytes
            .map(|b| format!("{} MB", b / (1024 * 1024)))
            .unwrap_or_else(|| "-".to_string());
        let [leases, idle, code, docs] = ps_status_cells(statuses.get(&i));
        let build = ps_build_cell(r, installed.as_deref());
        println!(
            "{:<8} {:<6} {:<10} {:<10} {:<28} {:<12} {:<7} {:<9} {:<9} {:<19} {} [{}]",
            r.pid,
            state,
            uptime,
            rss,
            r.roles.join(","),
            leases,
            idle,
            code,
            docs,
            build,
            r.projects.join(", "),
            r.evidence.join(",")
        );
        if !r.alive {
            println!(
                "         ^ stale lock -- holder is gone; `infigraph doctor` explains, deleting the lock file is safe"
            );
        }
        if let Some(Ok(status)) = statuses.get(&i) {
            if let Some(line) = ps_lease_owners_line(&status.lease_owners) {
                println!("         ^ {line}");
            }
        }
    }
    let (older, total) = infigraph_core::ps::older_build_servers(&rows, installed.as_deref());
    if let (true, Some(installed)) = (older > 0, installed.as_deref()) {
        println!(
            "\n{older} of {total} MCP servers run an older build than the installed {}; \
             reconnect them (`/mcp` in Claude Code, or restart the client).",
            installed.chars().take(12).collect::<String>()
        );
    }
    Ok(())
}

/// `ps`'s BUILD cell: the build a process registered, with "older" when it is
/// an MCP server that is not the installed one; `-` for a row no registration
/// names.
fn ps_build_cell(row: &infigraph_core::ps::ProcessRow, installed: Option<&str>) -> String {
    let Some(hash) = row.build_hash.as_deref() else {
        return "-".to_string();
    };
    let short: String = hash.chars().take(12).collect();
    if infigraph_core::ps::runs_older_build(row, installed) {
        format!("{short} older")
    } else {
        short
    }
}

/// Who holds the leases that keep a daemon alive, for the row under it in
/// `ps`. `None` when it reports no owners (no leases, or a daemon built before
/// it said).
fn ps_lease_owners_line(
    owners: &[infigraph_core::daemon::read_protocol::LeaseOwner],
) -> Option<String> {
    if owners.is_empty() {
        return None;
    }
    let held: Vec<String> = owners
        .iter()
        .map(|o| {
            if o.name.is_empty() {
                format!("pid {}", o.pid)
            } else {
                format!("pid {} ({})", o.pid, o.name)
            }
        })
        .collect();
    Some(format!("leased by {}", held.join(", ")))
}

/// `ps`'s LEASES, IDLE, CODE and DOCS cells for one row: `None` for a row
/// that is not a live daemon.
fn ps_status_cells(
    status: Option<
        &std::result::Result<
            infigraph_core::daemon::read_protocol::StatusReport,
            infigraph_core::daemon::control::ControlError,
        >,
    >,
) -> [String; 4] {
    use infigraph_core::daemon::control::ControlError;
    use infigraph_core::daemon::read_protocol::RoleState;
    let role = |s: RoleState| match s {
        RoleState::NotOwned => "-".to_string(),
        s => s.to_string(),
    };
    match status {
        None => ["-".into(), "-".into(), "-".into(), "-".into()],
        Some(Ok(r)) => [
            r.leases.to_string(),
            r.idle_secs
                .map(|s| format!("{s}s"))
                .unwrap_or_else(|| "-".into()),
            role(r.code),
            role(r.docs),
        ],
        Some(Err(ControlError::Incompatible)) => {
            ["incompatible".into(), "".into(), "".into(), "".into()]
        }
        Some(Err(_)) => ["no reply".into(), "".into(), "".into(), "".into()],
    }
}

/// `infigraph kill` (R2.2.4): guarded terminate, audited (R6.3).
pub(crate) fn cmd_kill(root: &Path, pid: u32, force: bool) -> Result<()> {
    match infigraph_core::ps::kill_infigraph_process(pid, force) {
        Ok(name) => {
            let how = if force { "SIGKILL" } else { "SIGTERM" };
            infigraph_core::audit::audit_log(
                "kill",
                if force {
                    "kill-forced"
                } else {
                    "kill-graceful"
                },
                "operator requested via infigraph kill",
                &format!("pid={pid} name={name}"),
            );
            println!("Sent {how} to {name} (pid {pid}). Audit: ~/.infigraph/logs/audit.log");

            // A graceful SIGTERM needs a moment to actually exit before a WAL
            // it left mid-write would even show up as "holder is dead" --
            // give it the same window `ensure_daemon_running`'s own prune
            // path allows. A forced SIGKILL is already dead by the time
            // kill() returns, so there's nothing to wait for.
            if !force {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            report_post_kill_wal_integrity(root);
            sweep_orphaned_read_endpoints(root);
            Ok(())
        }
        Err(refusal) => anyhow::bail!("refusing to kill pid {pid}: {refusal}"),
    }
}

/// Sweeps every project this process knows about (the registry, plus
/// `root` if it isn't already registered) for a WAL a just-killed process
/// left mid-write -- the exact damage `infigraph_core::doctor::
/// check_one_wal_integrity` exists to catch, run here so a `kill`/`gc`
/// action surfaces it immediately instead of waiting for the next `doctor`
/// run (or, worse, the next unrelated command that happens to try opening
/// that graph -- see github.com/pradeepmouli/infigraph#92). Cheap: this
/// only stats/reads lock and WAL files, never opens the database.
pub(crate) fn report_post_kill_wal_integrity(root: &Path) {
    let registry = infigraph_core::multi::Registry::load().unwrap_or_default();
    let mut projects: Vec<PathBuf> = registry.repos.values().map(|e| e.path.clone()).collect();
    if let Ok(canonical_root) = root.canonicalize() {
        if !projects.iter().any(|p| p == &canonical_root) {
            projects.push(canonical_root);
        }
    }

    let mut header_printed = false;
    for project in &projects {
        let result = infigraph_core::doctor::check_one_wal_integrity(project);
        if result.status == infigraph_core::doctor::CheckStatus::Pass {
            continue;
        }
        if !header_printed {
            println!("\nPost-kill check found graph damage:");
            header_printed = true;
        }
        println!("  ! {}: {}", result.name, result.message);
        if let Some(remediation) = &result.remediation {
            println!("    -> {remediation}");
        }
    }
}

/// Remove the read-service socket of every known project that no longer
/// has a live daemon.
///
/// Killing a daemon is exactly when these become garbage. A SIGTERM the
/// daemon handles drops its listener and cleans up on its own; a SIGKILL,
/// or a shutdown that overruns its budget and hard-exits, runs no code at
/// all and leaves the socket bound. The next daemon for that project then
/// fails to bind and every routed read for it reports "no daemon read
/// service is listening" -- 120 such sockets had accumulated in `/tmp`
/// before this was found.
///
/// Gated on the daemon actually being gone: unlinking a *live* daemon's
/// endpoint would take a working project offline. Sweeping every project
/// rather than just the killed pid's is deliberate and free -- the pid
/// alone does not name a root, the same projects are already being walked
/// for `report_post_kill_wal_integrity`, and this is the natural moment to
/// collect litter left by earlier kills.
pub(crate) fn sweep_orphaned_read_endpoints(root: &Path) {
    let registry = infigraph_core::multi::Registry::load().unwrap_or_default();
    let mut projects: Vec<PathBuf> = registry.repos.values().map(|e| e.path.clone()).collect();
    if let Ok(canonical_root) = root.canonicalize() {
        if !projects.iter().any(|p| p == &canonical_root) {
            projects.push(canonical_root);
        }
    }

    for project in &projects {
        let lock_path = project.join(".infigraph").join("watch.lock");
        if infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_path) {
            continue;
        }
        infigraph_core::daemon::read_endpoint::ReadEndpoint::for_root(project).unlink();
    }
}

/// `infigraph verify` (R3.4.1): offline consistency check, doctor-style
/// output, CI-friendly exit codes (0 pass / 1 warn / 2 fail).
pub(crate) fn cmd_verify(root: &Path, verbose: bool) -> Result<()> {
    use infigraph_core::doctor::{format_report, CheckStatus, DoctorReport, DoctorScope};

    let canonical_root = root.canonicalize().context("invalid project root")?;
    let checks = infigraph_core::verify::run_verify(&canonical_root);
    let report = DoctorReport {
        checks,
        scope: DoctorScope::Project(canonical_root),
    };
    print!("{}", format_report(&report, doctor_report_style(verbose)));
    match report.worst_status() {
        CheckStatus::Pass => Ok(()),
        CheckStatus::Warn => anyhow::bail!("verify found warnings"),
        CheckStatus::Fail => std::process::exit(2),
    }
}

#[cfg(test)]
mod shutdown_watchdog_tests {
    use super::{
        watchdog_should_defer, SHUTDOWN_WATCHDOG_GRACE, SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
    };
    use std::time::Duration;

    /// Within the ordinary grace period, defer regardless of whether any
    /// write work is in progress -- this is the original, unconditional
    /// R5.4 budget for the common (nothing in flight) case.
    #[test]
    fn defers_unconditionally_within_the_grace_period() {
        assert!(watchdog_should_defer(
            Duration::from_secs(1),
            SHUTDOWN_WATCHDOG_GRACE,
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
            false,
        ));
        assert!(watchdog_should_defer(
            Duration::from_secs(1),
            SHUTDOWN_WATCHDOG_GRACE,
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
            true,
        ));
    }

    /// Past the grace period with nothing in flight: this is the original
    /// wedged-drain case the watchdog exists for -- must NOT keep
    /// deferring, or a truly stuck daemon becomes unkillable again.
    #[test]
    fn does_not_defer_past_grace_with_nothing_in_flight() {
        assert!(!watchdog_should_defer(
            SHUTDOWN_WATCHDOG_GRACE + Duration::from_millis(1),
            SHUTDOWN_WATCHDOG_GRACE,
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
            false,
        ));
    }

    /// The actual bug being fixed: past the grace period, with `index.lock`
    /// still held by this process (real write work in progress, e.g. a
    /// multi-minute full reindex), the watchdog must keep deferring rather
    /// than hard-kill mid-write and leave an unreplayed WAL behind.
    #[test]
    fn defers_past_grace_while_an_index_op_is_genuinely_in_progress() {
        assert!(watchdog_should_defer(
            SHUTDOWN_WATCHDOG_GRACE + Duration::from_secs(30),
            SHUTDOWN_WATCHDOG_GRACE,
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
            true,
        ));
    }

    /// Even confirmed in-progress write work doesn't defer forever -- the
    /// ceiling remains as a backstop against a write that's actually stuck
    /// (e.g. wedged on a lock while still technically holding index.lock).
    #[test]
    fn stops_deferring_once_the_in_progress_ceiling_is_exceeded() {
        assert!(!watchdog_should_defer(
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING + Duration::from_secs(1),
            SHUTDOWN_WATCHDOG_GRACE,
            SHUTDOWN_WATCHDOG_IN_PROGRESS_CEILING,
            true,
        ));
    }
}

#[cfg(test)]
mod watch_cli_action_tests {
    use super::watch_cli_action_to_watch_action;
    use crate::WatchCliAction;
    use infigraph_core::daemon_protocol::WatchAction;

    #[test]
    fn maps_each_cli_action_to_its_protocol_counterpart() {
        assert_eq!(
            watch_cli_action_to_watch_action(&WatchCliAction::Enable),
            WatchAction::Enable
        );
        assert_eq!(
            watch_cli_action_to_watch_action(&WatchCliAction::Disable),
            WatchAction::Disable
        );
        assert_eq!(
            watch_cli_action_to_watch_action(&WatchCliAction::Start),
            WatchAction::Start
        );
        assert_eq!(
            watch_cli_action_to_watch_action(&WatchCliAction::Stop),
            WatchAction::Stop
        );
        assert_eq!(
            watch_cli_action_to_watch_action(&WatchCliAction::Restart),
            WatchAction::Restart
        );
    }
}

#[cfg(test)]
mod served_roots_tests {
    use super::{Served, Standing};
    use std::path::Path;

    fn served_root(served: &Served, root: &Path) -> std::sync::mpsc::Receiver<()> {
        let (stop, stopped) = std::sync::mpsc::channel();
        served
            .add(
                root,
                stop,
                served.token.child_token(),
                root.join(".infigraph").join("watch.lock"),
            )
            .unwrap();
        stopped
    }

    #[test]
    fn a_root_on_its_way_out_is_waited_for_and_then_gone() {
        let served = std::sync::Arc::new(Served::new(None));
        let (a, b) = (Path::new("/repo/a"), Path::new("/repo/b"));
        let _a = served_root(&served, a);
        let _b = served_root(&served, b);
        let soon = std::time::Duration::from_secs(5);
        assert_eq!(served.wait_while_leaving(a, soon), Standing::Served);
        assert_eq!(
            served.wait_while_leaving(Path::new("/repo/never"), soon),
            Standing::Gone
        );

        // Its coordinator has returned and it has yet to leave the list: not
        // served, and not startable either.
        served.mark_leaving(a);
        assert_eq!(
            served.wait_while_leaving(a, std::time::Duration::from_millis(50)),
            Standing::StillLeaving
        );
        assert_eq!(served.wait_while_leaving(b, soon), Standing::Served);

        let leaving = std::sync::Arc::clone(&served);
        let gone = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            leaving.remove(Path::new("/repo/a"));
        });
        assert_eq!(served.wait_while_leaving(a, soon), Standing::Gone);
        gone.join().unwrap();
    }

    #[test]
    fn a_host_says_which_roots_it_serves_until_its_last_has_gone() {
        use infigraph_core::daemon::host::{Answer, Request, Serves, EXITING};
        let served = std::sync::Arc::new(Served::new(Some("/repo/.git/infigraph".into())));
        let (a, b) = (Path::new("/repo/a"), Path::new("/repo/b"));
        let _a = served_root(&served, a);
        let asks = |root: &Path| {
            served.answer(
                Path::new("/repo/.git/infigraph"),
                &Request::Serves(Serves {
                    served_root: root.to_path_buf(),
                }),
                0,
            )
        };
        assert_eq!(asks(a), Ok(Answer::Is(true)));
        assert_eq!(asks(b), Ok(Answer::Is(false)));

        // Its last root gone, the host is on its way out: "no" would read as
        // a host that goes on serving the others.
        served.remove(a);
        assert_eq!(asks(a), Err(EXITING.to_string()));
        assert_eq!(asks(b), Err(EXITING.to_string()));
    }

    #[test]
    fn letting_one_root_go_stops_that_root_only() {
        let served = Served::new(None);
        let (a, b) = (Path::new("/repo/a"), Path::new("/repo/b"));
        let a_stopped = served_root(&served, a);
        let b_stopped = served_root(&served, b);
        let token_of = |root: &Path| served.state().roots[root].token.clone();
        let (a_token, b_token) = (token_of(a), token_of(b));

        assert!(served.release(a));
        assert!(a_stopped.try_recv().is_ok(), "its coordinator was not told");
        assert!(a_token.is_cancelled(), "its tasks were not cancelled");
        assert!(
            b_stopped.try_recv().is_err(),
            "another root was told to stop"
        );
        assert!(!b_token.is_cancelled());
        assert!(
            !served.token.is_cancelled(),
            "the whole process was stopped"
        );
        assert_eq!(
            served.wait_while_leaving(a, std::time::Duration::from_millis(10)),
            Standing::StillLeaving,
            "a root told to stop still reads as served"
        );
        assert!(!served.release(Path::new("/repo/never")));
    }
}

#[cfg(test)]
mod daemon_liveness_guard_tests {
    use super::{cmd_daemon_stop, cmd_watch_control};
    use crate::WatchCliAction;
    use infigraph_core::daemon_protocol::WatchRole;

    // Regression coverage for a Task 12 review finding: without an upfront
    // daemon_is_alive check, these commands would submit into an unattended
    // staging dir and block for the full WATCH_CONTROL_TIMEOUT (30s) before
    // reporting an opaque protocol error -- the exact failure mode
    // index.rs's FullReindex path already guards against (see its own
    // comment re: incident #100). No daemon is ever started here; a bound
    // far below the 30s timeout is what proves the guard actually fired
    // rather than the call happening to return quickly for some other
    // reason.
    const GUARD_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn cmd_daemon_stop_returns_promptly_when_no_daemon_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        cmd_daemon_stop(tmp.path(), false).unwrap();
        assert!(
            start.elapsed() < GUARD_BOUND,
            "cmd_daemon_stop should fail fast on a missing daemon, not wait out the protocol timeout"
        );
    }

    // cmd_daemon_restart has no dedicated test here: once daemon_is_alive
    // is false, it falls through to ensure_daemon_running_required, which
    // actually spawns a detached daemon process -- not something to trigger
    // from a fast unit test (would leak a real orphan process pointed at a
    // tempdir). Its liveness guard is structurally identical to
    // cmd_daemon_stop's (same check, same early condition), verified by
    // code review rather than a spawning test.

    #[test]
    fn cmd_watch_control_start_returns_promptly_when_no_daemon_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        cmd_watch_control(tmp.path(), WatchRole::Code, WatchCliAction::Start).unwrap();
        assert!(
            start.elapsed() < GUARD_BOUND,
            "cmd_watch_control(Start) should fail fast on a missing daemon"
        );
    }

    #[test]
    fn cmd_watch_control_enable_still_persists_policy_when_no_daemon_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        // Enable/Disable must not hang either, and -- unlike Start/Stop/
        // Restart -- must still succeed: the policy is meant to survive
        // restarts, so it has to apply the next time a daemon starts even
        // if none is running right now.
        let result = cmd_watch_control(tmp.path(), WatchRole::Code, WatchCliAction::Enable);
        assert!(
            start.elapsed() < GUARD_BOUND,
            "cmd_watch_control(Enable) should not block on notifying a daemon that isn't running"
        );
        assert!(
            result.is_ok(),
            "Enable's durable policy write must still succeed with no daemon running"
        );
    }

    /// End-to-end: `cmd_watch_control(Disable)` must actually persist to
    /// `config.toml`, readable back via `watch_enabled_at` -- closes Task 12's
    /// stubbed `write_watch_policy_to_config` (which returned `Ok(())` and
    /// wrote nothing, so the above test passed against the stub too; this
    /// one fails against it).
    #[test]
    fn cmd_watch_control_disable_is_readable_back_via_watch_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();
        cmd_watch_control(tmp.path(), WatchRole::Code, WatchCliAction::Disable).unwrap();

        let config_path = tmp.path().join(".infigraph").join("config.toml");
        let contents = std::fs::read_to_string(&config_path)
            .expect("cmd_watch_control(Disable) must write config.toml");
        let doc: toml_edit::DocumentMut = contents.parse().unwrap();
        assert_eq!(
            doc["watch"]["enabled"].as_bool(),
            Some(false),
            "expected a persisted watch.enabled = false, got: {contents}"
        );
    }
}

#[cfg(test)]
mod ps_status_tests {
    use super::{ps_lease_owners_line, ps_status_cells};

    #[test]
    fn the_lease_owners_line_names_each_holder() {
        use infigraph_core::daemon::read_protocol::LeaseOwner;
        assert_eq!(ps_lease_owners_line(&[]), None);
        let owners = vec![
            LeaseOwner {
                pid: 26947,
                name: "infigraph-mcp".into(),
            },
            LeaseOwner {
                pid: 4,
                name: String::new(),
            },
        ];
        assert_eq!(
            ps_lease_owners_line(&owners).as_deref(),
            Some("leased by pid 26947 (infigraph-mcp), pid 4")
        );
    }

    use infigraph_core::daemon::control::ControlError;
    use infigraph_core::daemon::read_protocol::{RoleState, StatusReport};

    fn report() -> StatusReport {
        StatusReport {
            pid: 1,
            build: "b".into(),
            leases: 3,
            idle_secs: Some(42),
            grace_secs: 1800,
            idle_check_secs: 60,
            work_in_flight: false,
            code: RoleState::Running,
            docs: RoleState::NotOwned,
            degraded: Vec::new(),
            judged: Vec::new(),
            lease_owners: Vec::new(),
        }
    }

    #[test]
    fn ps_cells_cover_every_status_outcome() {
        assert_eq!(ps_status_cells(None), ["-", "-", "-", "-"]);
        assert_eq!(
            ps_status_cells(Some(&Ok(report()))),
            ["3", "42s", "running", "-"]
        );
        let leased = StatusReport {
            idle_secs: None,
            ..report()
        };
        assert_eq!(ps_status_cells(Some(&Ok(leased)))[1], "-");
        assert_eq!(
            ps_status_cells(Some(&Err(ControlError::Incompatible)))[0],
            "incompatible"
        );
        assert_eq!(
            ps_status_cells(Some(&Err(ControlError::Unresponsive)))[0],
            "no reply"
        );
    }
}
