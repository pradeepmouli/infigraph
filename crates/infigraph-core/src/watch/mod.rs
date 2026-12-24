pub mod batch;
pub mod code_queue;
pub mod config;
pub mod producer;
pub mod queued;
pub mod registration;
pub mod sink;

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio_util::sync::CancellationToken;

use crate::daemon::queue::IndexWorkQueue;
use crate::daemon::run_write_coordinator;
use crate::daemon::task::Task;
use crate::CodeIndex;

crate::settings! {
    watch {
        doc_daemon_poll_ms: u64 = 1000,
        index_via_daemon: crate::settings::Toggle = crate::settings::Toggle(false),
        auto_start_on_boot: crate::settings::Toggle = crate::settings::Toggle(true),
        reap_scan_secs: u64 = 600,
        storm_threshold: u64 = 200,
    }
}

/// A single file-change event emitted by the watcher.
#[derive(Clone)]
pub struct WatchEvent {
    pub kind: WatchEventKind,
    pub path: PathBuf,
    /// True if this file has cross-file CALLS edges — full reindex needed to re-resolve them.
    pub has_cross_file_calls: bool,
    /// The coordinator's own graph handle, lent to the handler on the events the coordinator
    /// raises from its loop thread (`Some`); `None` on those raised elsewhere (the file-event
    /// producer). A handler that has to touch the graph in answer to an event uses this one,
    /// never a `CodeIndex` of its own: a process holds exactly one `Database` per graph file
    /// (#149).
    pub held: Option<HeldStore>,
}

/// The write coordinator's graph handle, lent to an event handler for the length of its call.
///
/// A handler borrows the store ([`index`](Self::index)) and cannot clone it out, and must not
/// keep the event, or a clone of it, past its call. A kept one pins the old `Database` across a
/// poison and reopen: the coordinator waits for the retired store's last holder before it opens
/// the next (`RETIRED_STORE_WAIT`), so retention stalls that reopen rather than corrupting
/// anything.
///
/// A handler whose write to the graph failed says so with [`report_failed`](Self::report_failed);
/// the coordinator then drops the held handle and reopens it, as it does for a failed drain, and
/// raises no further event of that batch.
#[derive(Clone)]
pub struct HeldStore {
    index: Arc<CodeIndex>,
    failed: Arc<std::sync::atomic::AtomicBool>,
}

impl HeldStore {
    pub(crate) fn new(index: Arc<CodeIndex>) -> Self {
        Self {
            index,
            failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The coordinator's store, for the length of the handler's call.
    pub fn index(&self) -> &CodeIndex {
        &self.index
    }

    /// The handler's write to the graph failed: the coordinator treats its handle as suspect.
    pub fn report_failed(&self) {
        self.failed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a handler reported a failure since the last call, and forgets it.
    pub(crate) fn take_failed(&self) -> bool {
        self.failed.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

impl std::fmt::Debug for WatchEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchEvent")
            .field("kind", &self.kind)
            .field("path", &self.path)
            .field("has_cross_file_calls", &self.has_cross_file_calls)
            .field("held", &self.held.as_ref().map(|_| "<held store>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEventKind {
    Modified,
    Created,
    Removed,
    WatcherRestarted,
    WatcherDied,
}

impl std::fmt::Display for WatchEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            WatchEventKind::Modified => "modified",
            WatchEventKind::Created => "created",
            WatchEventKind::Removed => "removed",
            WatchEventKind::WatcherRestarted => "watcher-restarted",
            WatchEventKind::WatcherDied => "watcher-died",
        };
        if self.has_cross_file_calls {
            write!(
                f,
                "{kind}: {} [cross-file calls detected — full reindex recommended]",
                self.path.display()
            )
        } else {
            write!(f, "{kind}: {}", self.path.display())
        }
    }
}
/// The coordinator's handle on the code-watch producer `Task<()>`: enough
/// state to stop the live one, and enough to spawn a replacement when a
/// `Control { role: Code, action: Start|Restart }` request asks for
/// one. Stopping cancels the *task's* own child token, leaving `token`
/// (the `code_token` of the spec's hierarchy) intact and reusable -- which
/// is what makes stop-then-start work without rebuilding the hierarchy.
///
/// Constructed by the coordinator rather than its caller because the
/// producer needs the same `LanguageRegistry` the coordinator already built
/// once for the whole session (#58): handing that construction to the
/// caller would mean building the 62-pack registry twice per daemon start.
pub(crate) struct CodeWatch {
    /// Dedicated small runtime for producer tasks, deliberately separate
    /// from `drain_rt` (blocking indexing work only) so a stalled producer
    /// can't stall drain dispatch/reaping, or vice versa.
    rt: tokio::runtime::Runtime,
    token: CancellationToken,
    task: Option<Task<()>>,
    config: producer::ProducerConfig,
    queue: Arc<Mutex<IndexWorkQueue>>,
    on_event: Arc<dyn Fn(WatchEvent) + Send + Sync>,
}

impl CodeWatch {
    pub(crate) fn new(
        daemon_token: &CancellationToken,
        config: producer::ProducerConfig,
        queue: Arc<Mutex<IndexWorkQueue>>,
        on_event: Arc<dyn Fn(WatchEvent) + Send + Sync>,
    ) -> Result<Self> {
        Ok(CodeWatch {
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("infigraph-watch")
                .enable_all()
                .build()?,
            token: daemon_token.child_token(),
            task: None,
            config,
            queue,
            on_event,
        })
    }

    pub(crate) fn start(&mut self) {
        if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        // A producer can self-terminate without cancellation (initial
        // watcher-creation failure, restart budget exhausted, restart
        // failure) -- drop a finished task before respawning, or Start
        // would silently no-op forever after any of those.
        self.task.take();
        let config = self.config.clone();
        let queue = Arc::clone(&self.queue);
        let on_event = Arc::clone(&self.on_event);
        // `Task::spawn` dispatches via the ambient `tokio::task::spawn`,
        // which needs a runtime context on this (plain OS) thread.
        let _guard = self.rt.enter();
        self.task = Some(Task::spawn(&self.token, "code-watch", move |token| {
            producer::run_producer(config, queue, move |evt| on_event(evt), token)
        }));
    }

    pub(crate) fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            // Blocking here is bounded: a producer's `select!` loop has no
            // long synchronous work to finish, so it observes the
            // cancellation on its next poll.
            self.rt.block_on(task.stop());
        }
    }

    /// Whether a producer is live. The same check `start()` makes, so a
    /// producer that ended by itself reads as not running.
    pub(crate) fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }
}
/// Watch a project directory and auto-reindex on file changes.
///
/// On non-Windows platforms, holds one DB connection open for the whole
/// watch session and reuses it across batches — see `watch_db`. Reopening a
/// fresh connection per batch was the original design, but each open/close
/// cycle forces a full Kuzu checkpoint (`forceCheckpointOnClose`), and at
/// sustained watch frequency (roughly once per second of active editing)
/// that turns a long session into thousands of forced checkpoints, which was
/// found to cause severe embedded-graph-file bloat over time (multi-GB
/// write amplification per cycle at scale, independent of actual data
/// growth). Windows keeps the original per-batch close/reopen -- see
/// `reopen_watch_db` for why, and for whether it is still needed (#174).
///
/// Blocks until `stop_rx` receives a signal.
pub fn watch_project<MR>(
    root: &Path,
    make_registry: MR,
    debounce_ms: u64,
    stop_rx: mpsc::Receiver<()>,
    on_event: impl Fn(WatchEvent) + Send + Sync + 'static,
) -> Result<()>
where
    MR: Fn() -> Result<crate::lang::LanguageRegistry> + Send + 'static,
{
    // Phase 3 replaces this with a real token hierarchy passed down from the
    // daemon's own lifetime -- for now, a fresh, unparented token keeps this
    // thin wrapper's existing callers unaffected by the signature change.
    let token = CancellationToken::new();
    run_write_coordinator(
        root,
        make_registry,
        debounce_ms,
        stop_rx,
        on_event,
        0,
        None::<fn(&crate::IndexResult)>,
        false,
        None,
        &token,
        None,
        None,
    )
}
/// Like `watch_project` but automatically re-resolves cross-file call edges
/// when affected by a change, keeping call resolution accurate without user intervention.
///
/// Instead of running a full `prism.index()` (re-parsing every file), this collects
/// the changed file plus its cross-file dependents and uses `prism.index_files()` to
/// re-index only the affected subset, then runs targeted re-resolution via
/// `resolve::re_resolve_for_files()`.
pub fn watch_project_auto_resolve<MR>(
    root: &Path,
    make_registry: MR,
    debounce_ms: u64,
    stop_rx: mpsc::Receiver<()>,
    log_prefix: &str,
) -> Result<()>
where
    MR: Fn() -> Result<crate::lang::LanguageRegistry> + Send + Sync + 'static,
{
    let root_owned = root.to_path_buf();
    let prefix = log_prefix.to_string();
    let factory: Arc<dyn Fn() -> Result<crate::lang::LanguageRegistry> + Send + Sync> =
        Arc::new(make_registry);
    watch_project(root, move || factory(), debounce_ms, stop_rx, {
        move |evt: WatchEvent| {
            match evt.kind {
                WatchEventKind::WatcherRestarted => {
                    eprintln!("[watch {prefix}] watcher restarted after internal failure");
                    return;
                }
                WatchEventKind::WatcherDied => {
                    eprintln!("[watch {prefix}] watcher died permanently");
                    return;
                }
                _ => {}
            }
            if evt.has_cross_file_calls {
                eprintln!("[watch {prefix}] {evt}");
                // The coordinator's own store, handed over with the event. It runs on the
                // coordinator's loop thread, so the targeted reindex, the re-resolution and
                // the embeddings update all go through the one `Database` this process
                // holds on the graph file. Opening a second `CodeIndex` here put a second
                // read-write `Database` beside it (#149): its writes and checkpoints were
                // invisible to the held one, whose next scan could read a torn view of
                // the file.
                let Some(held) = evt.held.as_ref() else {
                    eprintln!(
                        "[watch {prefix}] cross-file calls affected but the event carried no \
                         store -- skipping the targeted reindex"
                    );
                    return;
                };
                let p = held.index();
                let changed_rel = evt
                    .path
                    .strip_prefix(&root_owned)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| evt.path.to_string_lossy().replace('\\', "/"));
                let mut affected_files = vec![evt.path.clone()];

                if let Some(backend) = p.backend() {
                    let deps = get_cross_file_dependents(backend, &changed_rel);
                    for dep_rel in deps {
                        let dep_abs = root_owned.join(&dep_rel);
                        if dep_abs.exists() {
                            affected_files.push(dep_abs);
                        }
                    }
                }

                match p.index_files(&affected_files) {
                    Ok(r) => {
                        eprintln!(
                            "[watch {prefix}] targeted reindex: {}/{} affected files",
                            r.indexed_files, r.total_files
                        );

                        if let Some(backend) = p.backend() {
                            let file_strs: Vec<String> =
                                r.extractions.iter().map(|e| e.file.clone()).collect();
                            match backend.re_resolve_for_files(&file_strs, &r.extractions, None) {
                                Ok(stats) => {
                                    eprintln!("[watch {prefix}] re-resolved: {stats}")
                                }
                                Err(e) => {
                                    eprintln!("[watch {prefix}] re-resolve failed: {e}");
                                    held.report_failed();
                                    // The handle is suspect now: no embeddings update through it.
                                    eprintln!(
                                        "[watch {prefix}] embeddings update skipped after the failed re-resolution"
                                    );
                                    return;
                                }
                            }

                            let changed: Vec<&str> =
                                r.extractions.iter().map(|e| e.file.as_str()).collect();
                            match crate::embed::update_embeddings_routed(
                                backend,
                                &root_owned,
                                &changed,
                            ) {
                                Ok(n) => {
                                    eprintln!("[watch {prefix}] updated {n} embeddings")
                                }
                                Err(e) => {
                                    eprintln!("[watch {prefix}] embedding update failed: {e}")
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[watch {prefix}] targeted reindex failed: {e}");
                        held.report_failed();
                    }
                }
            } else {
                eprintln!("[watch {prefix}] {evt}");
            }
        }
    })
}
/// Feeds one drained debounce batch into the shared queue (R7.4, #84).
/// A reindex storm (mass git checkout, branch switch) floods the batch
/// with hundreds of per-file events; above `storm_threshold`, one
/// whole-project pass beats N per-file extractions -- the drain's
/// scan_changed_files hash-diffs the tree, so unchanged files cost a hash
/// each while every actually-changed file is still picked up, including
/// any the storm's event flood dropped or that arrived after the window
/// closed, and the scan's stale-file sweep prunes removals too.
pub(crate) fn flush_batch_into_queue(
    q: &mut crate::daemon::queue::IndexWorkQueue,
    paths: Vec<PathBuf>,
    root: &Path,
    storm_threshold: usize,
) {
    if paths.len() > storm_threshold {
        eprintln!(
            "[watch] {} files changed in one debounce window (> {}) -- \
             coalescing into a single whole-project pass",
            paths.len(),
            storm_threshold
        );
        q.mark_whole_project();
        return;
    }
    for path in paths {
        let rel = path
            .strip_prefix(root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
        q.add_raw_if_changed(rel);
    }
}
/// Returns the relative paths of files that have cross-file CALLS edges to/from the given file.
fn get_cross_file_dependents(
    backend: &dyn crate::graph::GraphBackend,
    rel_path: &str,
) -> Vec<String> {
    let escaped = rel_path.replace('\'', "\\'");
    let mut dependents = std::collections::HashSet::new();

    let in_view_out = backend.scope().holds_all(&["a", "r"]);
    let q1 = format!(
        "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE a.file = '{escaped}' AND b.file <> '{escaped}' AND {in_view_out} RETURN DISTINCT b.file"
    );
    if let Ok(result) = backend.raw_query(&q1) {
        for row in result {
            if let Some(val) = row.first() {
                dependents.insert(val.to_string());
            }
        }
    }

    let in_view_in = backend.scope().holds_all(&["b", "r"]);
    let q2 = format!(
        "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE b.file = '{escaped}' AND a.file <> '{escaped}' AND {in_view_in} RETURN DISTINCT a.file"
    );
    if let Ok(result) = backend.raw_query(&q2) {
        for row in result {
            if let Some(val) = row.first() {
                dependents.insert(val.to_string());
            }
        }
    }

    dependents.into_iter().collect()
}
/// `2026-10-18T14:03:22Z` for the time now: the prefix of a watcher log line,
/// so a loop can be read off `daemon.log` (those lines carried no time).
pub fn log_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        crate::git_blame::civil_date(secs),
        (secs % 86_400) / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

/// Whether a watcher is subscribed to each directory separately. Where the
/// backend has no such cost to avoid it is: inotify watches directories
/// anyway, and a per-directory subscription is how `.gitignore` is honoured
/// (a recursive one fires on `target/` and `node_modules/`). On macOS every
/// `watch()` rebuilds the FSEvents stream -- an RPC to `fseventsd` -- so
/// registering N directories was O(N^2) (27s for 1,021, a watcher deaf
/// throughout), and one recursive subscription on the root is used instead:
/// the events it delivers for ignored paths are dropped in process by
/// `IgnoreMatcher::skips`, as every event already is, and a new directory
/// needs no subscription of its own.
pub(crate) const WATCHES_EACH_DIRECTORY: bool = !cfg!(target_os = "macos");

/// Whether the backend can be told which directories not to deliver events from
/// (`FSEventStreamSetExclusionPaths`, through the patched `notify` in
/// `patches/notify-6.1.1-exclusions`). Only FSEvents has the call.
pub(crate) const EXCLUDES_AT_THE_BACKEND: bool = cfg!(target_os = "macos");

/// Subscribe `watcher` to every non-ignored directory under `root` (or, where
/// [`WATCHES_EACH_DIRECTORY`] is false, to the whole tree at once).
///
/// Registers each directory NonRecursive rather than the tree Recursive, so
/// `.gitignore`/`.infigraphignore` are honoured -- a recursive subscription
/// has no exclusions and would fire on `target/`, `node_modules/` and the
/// rest.
///
/// A per-directory failure is tolerated (one unreadable directory should not
/// stop the rest being watched) but NOT ignored: watching zero directories
/// is returned as an error rather than `Ok`. Every call used to be `let _ =`
/// and this function always returned `Ok(())`, so a watcher that subscribed
/// to nothing was indistinguishable from a healthy one -- it simply never
/// delivered an event, with no error anywhere to explain why. That is the
/// shape of `watch_triggered_file_removal_contends_with_a_held_index_lock`'s
/// ubuntu failure, where a 60s probe saw zero callbacks.
///
/// Linux is where this matters. Each watched directory costs an inotify
/// watch descriptor and each `RecommendedWatcher` an inotify instance, both
/// capped per user (`fs.inotify.max_user_watches`,
/// `max_user_instances` -- often 128). Exhausting either makes `watch()`
/// fail for every directory at once. macOS's FSEvents has no equivalent
/// per-user cap, which is why a silent total failure would present as
/// Linux-only.
pub(crate) fn register_watch_dirs(
    watcher: &mut RecommendedWatcher,
    root: &Path,
) -> Result<WatchRegistration> {
    if !WATCHES_EACH_DIRECTORY {
        watcher.watch(root, RecursiveMode::Recursive).map_err(|e| {
            anyhow::anyhow!(
                "failed to watch any directory under {} (one recursive subscription was \
                 refused) -- a watcher subscribed to nothing silently delivers no events \
                 forever. First failure: {e}.",
                root.display()
            )
        })?;
        return Ok(WatchRegistration {
            failed: 0,
            first_error: None,
        });
    }
    let mut watched = 0usize;
    let mut failed = 0usize;
    let mut first_err: Option<String> = None;

    for result in crate::ignore_rules::walk_builder(root, crate::ignore_rules::Domain::Code).build()
    {
        let Ok(entry) = result else { continue };
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            match watcher.watch(entry.path(), RecursiveMode::NonRecursive) {
                Ok(()) => watched += 1,
                Err(e) => {
                    failed += 1;
                    if first_err.is_none() {
                        first_err = Some(format!("{}: {e}", entry.path().display()));
                    }
                }
            }
        }
    }

    if watched == 0 {
        anyhow::bail!(
            "failed to watch any directory under {} ({failed} attempt(s) failed) -- a watcher \
             subscribed to nothing silently delivers no events forever. First failure: {}. On \
             Linux this is usually an exhausted inotify budget: check \
             `fs.inotify.max_user_watches` and `fs.inotify.max_user_instances`.",
            root.display(),
            first_err.as_deref().unwrap_or("none reported")
        );
    }
    Ok(WatchRegistration {
        failed,
        first_error: first_err,
    })
}

/// What registering the directories under a root achieved. Some failing while
/// others succeed is not an error (the watcher works for the rest), but it is
/// a degraded mode: changes under the failed paths go unnoticed.
#[derive(Debug)]
pub(crate) struct WatchRegistration {
    pub failed: usize,
    pub first_error: Option<String>,
}

impl WatchRegistration {
    /// Records the outcome against `project_root` (#75): the degraded mode
    /// when some directories failed, which `live::set` warns about once.
    /// `clears` says a clean result ends the mode, which is true only for a
    /// registration of the whole project.
    pub(crate) fn note(&self, project_root: &Path, clears: bool) {
        if self.failed > 0 {
            let mode = crate::degraded::DegradedMode::UnwatchedDirectories {
                failed: self.failed,
                first: self
                    .first_error
                    .clone()
                    .unwrap_or_else(|| "none reported".to_string()),
            };
            crate::degraded::live::set(project_root, mode);
        } else if clears {
            crate::degraded::live::clear(project_root, crate::degraded::UNWATCHED_DIRECTORIES);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A watcher that subscribed to nothing must be an error, not a silent
    /// success. Every `watch()` call here used to be `let _ =` with an
    /// unconditional `Ok(())`, so total failure was indistinguishable from
    /// health: no events, ever, and nothing anywhere saying why.
    ///
    /// A nonexistent root reaches that state deterministically and without
    /// needing to exhaust a real inotify budget -- the walker yields no
    /// directories, so nothing is watched.
    #[test]
    fn watching_no_directories_at_all_is_an_error_not_a_silent_ok() {
        let mut watcher =
            notify::RecommendedWatcher::new(|_evt| {}, notify::Config::default()).unwrap();
        let missing = std::path::Path::new("/definitely/not/a/real/path/for/infigraph/tests");

        let err = super::register_watch_dirs(&mut watcher, missing)
            .expect_err("subscribing to zero directories must not report success");
        let msg = err.to_string();
        assert!(
            msg.contains("failed to watch any directory"),
            "must say plainly that nothing is being watched: {msg}"
        );
        if super::WATCHES_EACH_DIRECTORY {
            assert!(
                msg.contains("inotify"),
                "must point at the usual Linux cause so the reader knows what to check: {msg}"
            );
        }
    }

    /// #75: directories that could not be watched are a degraded mode of the
    /// project, with the count and the first failure. Only a clean
    /// registration of the whole project ends it; a new directory that
    /// registers cleanly says nothing about the others.
    #[test]
    fn partly_failed_registration_is_a_live_degraded_mode() {
        let root = tempfile::tempdir().unwrap();
        let partial = super::WatchRegistration {
            failed: 2,
            first_error: Some("sub: permission denied".to_string()),
        };
        let clean = super::WatchRegistration {
            failed: 0,
            first_error: None,
        };

        partial.note(root.path(), true);
        let live = crate::degraded::live::for_root(root.path());
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(live[0].key, crate::degraded::UNWATCHED_DIRECTORIES);
        assert!(live[0].message.contains('2') && live[0].message.contains("permission denied"));

        clean.note(root.path(), false);
        assert_eq!(crate::degraded::live::for_root(root.path()).len(), 1);

        clean.note(root.path(), true);
        assert_eq!(crate::degraded::live::for_root(root.path()), vec![]);
    }

    /// The ordinary case still succeeds, so the check above cannot be
    /// satisfied by simply refusing everything.
    #[test]
    fn watching_a_real_directory_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("nested")).unwrap();
        let mut watcher =
            notify::RecommendedWatcher::new(|_evt| {}, notify::Config::default()).unwrap();
        super::register_watch_dirs(&mut watcher, dir.path())
            .expect("a real directory tree must register cleanly");
    }

    // `use super::*` is no longer gated: the cross-platform tests below need
    // it, notably for notify's `Watcher` trait, since `RecommendedWatcher::new`
    // is a trait method rather than an inherent one. This is the case the old
    // comment here anticipated -- it gated the imports rather than the whole
    // module precisely "so a future cross-platform test added here still
    // compiles and runs everywhere". `Duration` stays gated because only the
    // macOS test uses it, and an unused import is a hard error under
    // `-D warnings`.
    use super::*;
    #[cfg(target_os = "macos")]
    use std::time::Duration;

    /// Regression test for a macOS-specific bug: `run_write_coordinator`
    /// used to compare raw filesystem-watch event paths against the caller's
    /// `root` exactly as given. FSEvents delivers absolute, symlink-resolved
    /// event paths, so a non-canonical `root` (e.g. a relative path, or one
    /// that traverses a symlink) made `path.strip_prefix(root)` fail for
    /// every event, silently dropping all changes with no error. This is the
    /// same class of bug that made the `infigraph watch` CLI command — which
    /// watched the unresolved `.` — appear to receive no events at all,
    /// prompting a workaround (the kqueue backend) that caused a much larger
    /// file-descriptor leak.
    ///
    /// A custom-prefixed `tempfile::TempDir` reproduces a non-canonical root
    /// deterministically on macOS: it lives under `/var/folders/...`, itself
    /// a symlink to `/private/var/folders/...`. (The default `TempDir::new()`
    /// prefix starts with a dot, which the watcher's own hidden-file filter
    /// would ignore regardless of this bug, so a custom prefix is used to
    /// keep the test isolated to the canonicalization behavior.)
    #[test]
    #[cfg(target_os = "macos")]
    fn watch_project_detects_changes_through_symlinked_root() {
        let tmp = tempfile::Builder::new()
            .prefix("infigraph-watch-test-")
            .tempdir()
            .unwrap();
        let raw_root = tmp.path().to_path_buf();
        let canonical_root = raw_root.canonicalize().unwrap();
        assert_ne!(
            raw_root, canonical_root,
            "test assumption broken: TempDir root is already canonical on this machine"
        );

        let file_path = raw_root.join("watched.txt");
        std::fs::write(&file_path, "v1").unwrap();
        let probe = raw_root.join("probe.txt");

        // Only the paths: an event carries the coordinator's store (`WatchEvent::held`), and one
        // kept past its call would pin it across a reopen.
        let events: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let events_clone = Arc::clone(&events);
        let (stop_tx, stop_rx) = mpsc::channel();

        let handle = std::thread::spawn(move || {
            watch_project(
                &raw_root,
                || Ok(crate::lang::LanguageRegistry::new()),
                50,
                stop_rx,
                move |evt| events_clone.lock().unwrap().push(evt.path),
            )
        });

        // Wait until the watcher is demonstrably live instead of sleeping a
        // fixed time: FSEvents can take well over a second to arm (it did on
        // macOS 27, where a 1s sleep missed the removal every time). A removal
        // is the probe because, with an empty registry, only removals reach
        // `on_event` directly.
        let armed_by = std::time::Instant::now() + Duration::from_secs(30);
        while events.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < armed_by,
                "the watcher never delivered a probe event: either it never armed, or \
                 every event is dropped -- the root.canonicalize() call in \
                 run_write_coordinator may have regressed"
            );
            std::fs::write(&probe, "p").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_file(&probe).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
        // Let any trailing probe events land, then watch only for the real one.
        std::thread::sleep(Duration::from_millis(500));
        events.lock().unwrap().clear();
        std::fs::remove_file(&file_path).unwrap();

        // Poll rather than a single fixed sleep: fast on a quiet machine,
        // robust on a loaded one. ~10s ceiling absorbs fs-notify debounce + load.
        let mut seen = false;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(100));
            if events
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("watched.txt"))
            {
                seen = true;
                break;
            }
        }

        let _ = stop_tx.send(());
        let _ = handle.join();

        assert!(
            seen,
            "watch_project delivered no events for a change under a non-canonical \
             (symlinked) root — the root.canonicalize() call in \
             run_write_coordinator may have regressed"
        );
    }
}

#[cfg(test)]
mod storm_coalescing {
    use crate::daemon::queue::IndexWorkQueue;
    use crate::watch::flush_batch_into_queue;
    use std::path::{Path, PathBuf};

    fn paths(root: &Path, n: usize) -> Vec<PathBuf> {
        (0..n).map(|i| root.join(format!("f{i}.py"))).collect()
    }

    #[test]
    fn under_threshold_batches_enqueue_per_file_raw_items() {
        let root = Path::new("/proj");
        let mut q = IndexWorkQueue::new();
        flush_batch_into_queue(&mut q, paths(root, 3), root, 200);
        let drained = q.drain();
        assert!(!drained.whole_project);
        assert_eq!(drained.items.len(), 3);
        assert!(drained.items.contains_key("f0.py"), "{:?}", drained.items);
    }

    #[test]
    fn storm_sized_batches_coalesce_into_one_whole_project_pass() {
        let root = Path::new("/proj");
        let mut q = IndexWorkQueue::new();
        flush_batch_into_queue(&mut q, paths(root, 201), root, 200);
        let drained = q.drain();
        assert!(drained.whole_project, "must fall back to one scan pass");
        assert!(
            drained.items.is_empty(),
            "no per-file items alongside the whole-project pass: {:?}",
            drained.items.len()
        );
    }

    #[test]
    fn threshold_is_exclusive_a_batch_exactly_at_it_stays_per_file() {
        let root = Path::new("/proj");
        let mut q = IndexWorkQueue::new();
        flush_batch_into_queue(&mut q, paths(root, 200), root, 200);
        let drained = q.drain();
        assert!(!drained.whole_project);
        assert_eq!(drained.items.len(), 200);
    }
}
