use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use notify::{Config, RecursiveMode, Watcher};

use infigraph_core::watch::registration::Registration;

use crate::{is_document_file, DocIndex};

pub fn watch_docs(
    root: &Path,
    debounce_ms: u64,
    stop_rx: mpsc::Receiver<()>,
    log_prefix: &str,
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let config = Config::default().with_poll_interval(Duration::from_millis(debounce_ms));
    // Registration can stall on a backed-up `fseventsd` for over a minute;
    // a stop must not wait it out (see `Registration`).
    let watch_root = root.to_path_buf();
    let registered = Registration::start(root, move || {
        let mut watcher = notify::RecommendedWatcher::new(tx, config)?;
        watcher.watch(&watch_root, RecursiveMode::Recursive)?;
        Ok(watcher)
    })
    .unless_stopped(|| stop_rx.try_recv().is_ok());
    let Some(watcher) = registered else {
        log(log_prefix, "stopped");
        return Ok(());
    };
    let _watcher = watcher?;

    // notify's recursive watch has no directory exclusion of its own -- it
    // subscribes to the entire tree, `.infigraph`/`target`/`node_modules`
    // included. `is_document_file` alone isn't enough of a filter: a build
    // tool continuously regenerating e.g. `target/doc/*.html` or coverage
    // `*.xml`/`*.svg` output matches it on every write, setting `pending`
    // forever even though `collect_doc_files` (which respects the same
    // ignore rules) will never actually index anything under `target/` --
    // observed live as an infinite "reindexed: 0 files, 0 chunks" loop.
    let mut ignore_matcher = LiveMatcher::new(
        root,
        Duration::from_secs(infigraph_core::ignore_rules::MATCHER_REBUILD_SECS),
    );

    let debounce = Duration::from_millis(debounce_ms);
    let mut last_reindex = Instant::now();
    // How long the last reindex took: the next one waits `reindex_gap`.
    let mut last_run = Duration::ZERO;
    // What set `pending`, for the log line that follows.
    let mut trigger = Trigger::default();
    // Start with one catch-up reindex, run once the watch above is live. A
    // document written before then -- while no watcher was attached, or in
    // the gap between attaching and the stream starting -- produced an
    // event nobody received, and would otherwise stay unindexed until some
    // other change happened to touch the tree (#198). The reindex is
    // incremental, so unchanged files cost a hash check. The code watcher
    // catches up the same way (`catches_drift_from_before_it_was_running`).
    let mut pending = true;
    trigger.note_catch_up();

    loop {
        if stop_rx.try_recv().is_ok() {
            log(log_prefix, "stopped");
            break;
        }

        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ok(event)) => {
                if let Some(first) = first_warranting(
                    &event.kind,
                    &event.paths,
                    ignore_matcher.current(Instant::now()),
                ) {
                    pending = true;
                    trigger.note(first);
                }
            }
            Ok(Err(e)) => log(log_prefix, &format!("watch error: {e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if pending && last_reindex.elapsed() >= reindex_gap(debounce, last_run) {
            let started = Instant::now();
            let wrote = match reindex_if_enabled(root, log_prefix, &trigger) {
                // Another docs operation (index-docs, clean-docs, a read)
                // holds the lock: keep `pending` and try on the next tick
                // rather than block a stop behind it.
                Reindex::Busy => continue,
                Reindex::Done { wrote } => wrote,
            };
            last_run = started.elapsed();
            trigger = Trigger::default();
            // Nothing written means nothing for a combined group to pick up.
            if wrote {
                match crate::combined::schedule_group_doc_refresh(root) {
                    Ok(count) if count > 0 => log(
                        log_prefix,
                        &format!("refreshing {count} combined document group(s)"),
                    ),
                    Ok(_) => {}
                    Err(e) => log(log_prefix, &format!("combined refresh error: {e}")),
                }
            }
            pending = false;
            last_reindex = Instant::now();
        }
    }

    Ok(())
}

/// The document watcher's ignore matcher, rebuilt every `every`.
///
/// A matcher built once at start answers for the rules as they were then:
/// an edit to `.gitignore` or `[ignore] docs` would leave a running watcher
/// more permissive than the next walk, so it would mark files the indexer
/// never stores (#189). The code producer rebuilds on a tick for the same
/// reason; this loop has no timer of its own, so it asks on each event.
struct LiveMatcher {
    root: std::path::PathBuf,
    every: Duration,
    built: Instant,
    matcher: infigraph_core::ignore_rules::IgnoreMatcher,
}

impl LiveMatcher {
    fn new(root: &Path, every: Duration) -> Self {
        LiveMatcher {
            root: root.to_path_buf(),
            every,
            built: Instant::now(),
            matcher: Self::build(root),
        }
    }

    fn build(root: &Path) -> infigraph_core::ignore_rules::IgnoreMatcher {
        infigraph_core::ignore_rules::IgnoreMatcher::build(
            root,
            infigraph_core::ignore_rules::Domain::Docs,
        )
    }

    /// The matcher as of `now`.
    fn current(&mut self, now: Instant) -> &infigraph_core::ignore_rules::IgnoreMatcher {
        if now.saturating_duration_since(self.built) >= self.every {
            self.matcher = Self::build(&self.root);
            self.built = now;
        }
        &self.matcher
    }
}

/// What one debounced reindex attempt came to.
enum Reindex {
    /// The docs lock is held elsewhere; try again next tick.
    Busy,
    /// Ran, or had nothing to do because docs are off. `wrote` is whether
    /// it changed the index: a run that found every document as it was
    /// leaves a combined group nothing to pick up.
    Done { wrote: bool },
}

/// What set `pending`: the first path that warranted a reindex since the last
/// one and how many events did, so a loop can be named from the log alone.
#[derive(Debug, Default, Clone)]
struct Trigger {
    first: Option<std::path::PathBuf>,
    events: usize,
    catch_up: bool,
}

impl Trigger {
    fn note(&mut self, path: &Path) {
        self.events += 1;
        if self.first.is_none() {
            self.first = Some(path.to_path_buf());
        }
    }

    /// The reindex a watcher starts with, for documents written before it
    /// was attached (#198).
    fn note_catch_up(&mut self) {
        self.catch_up = true;
    }

    fn describe(&self) -> String {
        match (&self.first, self.catch_up) {
            (Some(first), _) => format!(
                "first: {}, {} event(s) coalesced{}",
                first.display(),
                self.events,
                if self.catch_up {
                    ", after catch-up"
                } else {
                    ""
                }
            ),
            (None, true) => "catch-up after attaching".to_string(),
            (None, false) => "no path recorded".to_string(),
        }
    }
}

/// A timestamped watcher log line: `daemon.log` lines had no time, so the
/// rate of a loop could not be read off them.
fn log(prefix: &str, message: &str) {
    eprintln!(
        "{} [{prefix}] {message}",
        infigraph_core::watch::log_stamp()
    );
}

/// How long the next reindex waits after the last started: the debounce, or
/// ten times what the last one took if that is longer, so a trigger that
/// never stops can occupy the indexer a tenth of the time at most (and the
/// daemon's idle check, which counts a reindex as work in flight, finds it
/// idle the rest). Capped so a single slow run cannot park the watcher.
fn reindex_gap(debounce: Duration, last_run: Duration) -> Duration {
    const DUTY: u32 = 10;
    const CAP: Duration = Duration::from_secs(60);
    debounce.max((last_run * DUTY).min(CAP))
}

/// Reindexes run by this process, for the tests that count them.
static REINDEX_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many doc reindexes this process has started.
pub fn reindex_runs() -> usize {
    REINDEX_RUNS.load(Ordering::SeqCst)
}

/// A test pads each reindex by this many milliseconds, so a slow index can be
/// had without a large fixture.
const REINDEX_PAD_ENV: &str = "INFIGRAPH_TEST_DOC_REINDEX_PAD_MS";

/// Test hook: makes every document index run take at least
/// `INFIGRAPH_TEST_DOC_REINDEX_PAD_MS` longer, as a large document set does.
pub(crate) fn pad_for_test() {
    if let Some(pad) = std::env::var(REINDEX_PAD_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_millis(pad));
    }
}

/// One reindex, under the docs lock and only while docs are on. The switch
/// is re-read *under* the lock: `clean-docs` turns it off before it takes
/// the lock to delete, so a reindex that gets the lock after it must not
/// recreate what it deleted.
fn reindex_if_enabled(root: &Path, log_prefix: &str, trigger: &Trigger) -> Reindex {
    // Before the lock, not only under it: taking the lock creates its
    // directory, so a project removed while its watcher is attached (the
    // deletions themselves mark the tree dirty) would be brought back.
    if !root.join(".infigraph").is_dir() || !infigraph_core::docs_switch::docs_enabled(root) {
        return Reindex::Done { wrote: false };
    }
    // Another project's run in this process: as busy as this project's own.
    let Some(_turn) = try_index_turn() else {
        return Reindex::Busy;
    };
    let _op = match infigraph_core::docs_switch::try_lock_docs_op(root) {
        Ok(Some(guard)) => guard,
        Ok(None) => return Reindex::Busy,
        Err(e) => {
            log(log_prefix, &format!("docs lock error: {e}"));
            return Reindex::Done { wrote: false };
        }
    };
    if !infigraph_core::docs_switch::docs_enabled(root) {
        return Reindex::Done { wrote: false };
    }
    let _reindexing = ReindexGuard::enter(root);
    REINDEX_RUNS.fetch_add(1, Ordering::SeqCst);
    let started = Instant::now();
    log(
        log_prefix,
        &format!(
            "document change detected ({}), reindexing...",
            trigger.describe()
        ),
    );
    pad_for_test();
    let mut idx = match DocIndex::open(root) {
        Ok(i) => i,
        Err(e) => {
            log(log_prefix, &format!("open error: {e}"));
            return Reindex::Done { wrote: false };
        }
    };
    if let Err(e) = idx.init() {
        log(log_prefix, &format!("init error: {e}"));
        return Reindex::Done { wrote: false };
    }
    match idx.index() {
        Ok(r) => {
            let wrote = r.indexed_files > 0 || r.bfs_discovered > 0 || r.pruned > 0;
            log(
                log_prefix,
                &format!(
                    "reindexed: {} files, {} chunks ({}, {}ms)",
                    r.indexed_files,
                    r.total_chunks,
                    if wrote { "changed" } else { "unchanged" },
                    started.elapsed().as_millis()
                ),
            );
            Reindex::Done { wrote }
        }
        Err(e) => {
            log(log_prefix, &format!("index error: {e}"));
            Reindex::Done { wrote: false }
        }
    }
}

/// Whether a *creation* of any of `paths` warrants a reindex (the tests' view
/// of [`first_warranting`]; a document file warrants one whatever the kind).
#[cfg(test)]
pub(crate) fn paths_warrant_reindex(
    paths: &[std::path::PathBuf],
    ignore_matcher: &infigraph_core::ignore_rules::IgnoreMatcher,
) -> bool {
    first_warranting(
        &notify::EventKind::Create(notify::event::CreateKind::Any),
        paths,
        ignore_matcher,
    )
    .is_some()
}

/// Whether a watch event touching `paths` should schedule a reindex.
///
/// A document file is the obvious case. A newly created DIRECTORY is the
/// non-obvious one, and it is why a doc added in a brand-new subdirectory
/// used to be missed on Linux entirely.
///
/// `notify`'s inotify backend installs recursive watches one directory at a
/// time: when it sees a directory created it adds a watch for it, but any
/// file created inside during that gap generates an event nobody is
/// listening for yet. `mkdir docs/tutorials && echo ... > docs/tutorials/x.md`
/// loses the file event, and since a directory has no extension
/// `is_document_file` rejected the directory event too -- so nothing marked
/// the tree dirty and the document stayed unindexed until something else
/// happened to touch the project. A `git checkout` that adds a docs
/// subdirectory hits this squarely.
///
/// macOS FSEvents watches the subtree rather than individual directories and
/// reports the file path itself, so the same code worked there -- which is
/// why this only ever failed on Linux.
///
/// Treating the directory itself as reason enough is safe because the
/// reindex is a full re-collect: whatever landed inside during the gap is
/// picked up. Ignored directories (`target/`, `node_modules/`) are still
/// excluded, and directory creation is far rarer than the file writes the
/// storm guard above worries about.
///
/// Only a directory *arriving* counts (`Create`, or a rename into place),
/// never one merely changing: FSEvents reports the parent directory, and the
/// project root, as modified whenever anything inside is written, so a
/// generator rewriting source files (not documents) made one reindex per
/// burst, each ending "0 files, 0 chunks (unchanged)" -- some 8,000 in a
/// day on one worktree.
///
/// `skips`, not `is_ignored`: the watcher gives the answer the walk gives,
/// hidden entries included.
pub(crate) fn first_warranting<'a>(
    kind: &notify::EventKind,
    paths: &'a [std::path::PathBuf],
    ignore_matcher: &infigraph_core::ignore_rules::IgnoreMatcher,
) -> Option<&'a std::path::PathBuf> {
    paths.iter().find(|p| {
        let is_dir = p.is_dir();
        if ignore_matcher.skips(p, is_dir) {
            return false;
        }
        is_document_file(p) || (is_dir && directory_arrived(kind))
    })
}

/// Whether `kind` says a path came into being (created, or renamed in), as
/// opposed to a path that was already there changing.
fn directory_arrived(kind: &notify::EventKind) -> bool {
    use notify::event::ModifyKind;
    matches!(
        kind,
        notify::EventKind::Create(_) | notify::EventKind::Modify(ModifyKind::Name(_))
    )
}

/// One documents index run at a time in a process. A run holds its store
/// open with a buffer pool and a set of engine threads of its own, sized for
/// one at a time; the store's own lock used to be the process's, which made
/// that so by accident. Reads are not bound by this: a store that is only
/// read is open for the length of a query.
static INDEX_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Wait for this process's turn to index documents. Taken before the
/// project's docs lock, never under it: a project that waits here for
/// another's run must not hold its own readers off meanwhile.
pub(crate) fn index_turn() -> std::sync::MutexGuard<'static, ()> {
    INDEX_TURN.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`index_turn`] for a caller that comes back later instead of waiting.
pub(crate) fn try_index_turn() -> Option<std::sync::MutexGuard<'static, ()>> {
    match INDEX_TURN.try_lock() {
        Ok(turn) => Some(turn),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// The projects whose documents are being reindexed in this process, once
/// for each reindex. The daemon counts one as work in flight, so its idle
/// exit never cuts a reindex short (#203). By project: a daemon that hosts
/// several worktrees asks for each, and one worktree's reindex is not
/// another's work.
static REINDEXING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Whether a doc reindex of `root` is running in this process right now.
pub fn reindex_in_progress(root: &Path) -> bool {
    reindex_in_progress_at(&infigraph_core::project::canonicalize_lenient(root))
}

/// [`reindex_in_progress`] for a root that is already in its canonical
/// spelling, for a caller that asks several times a second.
pub fn reindex_in_progress_at(canonical_root: &Path) -> bool {
    REINDEXING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|root| root == canonical_root)
}

/// Marks a doc reindex of one project as running for as long as it is held.
pub(crate) struct ReindexGuard(PathBuf);

impl ReindexGuard {
    pub(crate) fn enter(root: &Path) -> Self {
        let root = infigraph_core::project::canonicalize_lenient(root);
        REINDEXING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(root.clone());
        ReindexGuard(root)
    }
}

impl Drop for ReindexGuard {
    fn drop(&mut self) {
        let mut running = REINDEXING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = running.iter().position(|root| *root == self.0) {
            running.swap_remove(at);
        }
    }
}

/// How often the daemon loop re-reads `[docs] enabled` while deciding whether to attach or
/// detach a `watch_docs` session. Overridable via
/// `INFIGRAPH_WATCH_DOC_DAEMON_POLL_MS` so tests don't wait through a real 1s tick.
fn attach_poll_interval(root: &Path) -> Duration {
    let cli = infigraph_core::watch::RawWatch::parse_from(std::iter::empty::<String>());
    Duration::from_millis(
        infigraph_core::watch::Watch::resolve_or_default(
            cli,
            infigraph_core::settings_file::ConfigScope::Project(root),
        )
        .doc_daemon_poll_ms,
    )
}

/// The name the daemon's document sink goes by when it is attached to, and
/// detached from, the producer watching the root.
pub const DOC_SINK_NAME: &str = "docs";

/// How often the document sink asks for a whole-tree pass although no event
/// was lost: events are never taken as complete.
const DOC_TRUE_UP_EVERY: Duration = Duration::from_secs(15 * 60);

/// The sink that feeds the document index: an [`IndexingSink`] over
/// [`DocIndex`](crate::DocIndex) whose index runs go through `submit`.
/// `debounce_ms` is the quiet time after the last change before a run is
/// asked for (never less than half a second).
pub fn document_sink(
    root: &Path,
    submit: Arc<dyn crate::path_queue::DocSubmit>,
    debounce_ms: u64,
) -> infigraph_core::watch::queued::IndexingSink<crate::DocIndex> {
    use infigraph_core::watch::queued::{IndexingSink, Pacing, Queued};
    IndexingSink::new(
        DOC_SINK_NAME,
        infigraph_core::ignore_rules::Domain::Docs,
        Queued::new(crate::path_queue::DocQueue::new(root, submit)),
        Pacing {
            debounce: Duration::from_millis(debounce_ms.max(500)),
            true_up_every: Some(DOC_TRUE_UP_EVERY),
            // A document run counts as work in flight for the daemon's idle
            // exit (#203): ten times its cost between runs keeps a trigger
            // that never stops from keeping a daemon busy nearly all the time.
            run_gap_factor: 10,
            run_gap_cap: Duration::from_secs(60),
            ..Pacing::default()
        },
    )
}

/// Drive doc-watching for `root` as part of the merged code+doc daemon (see
/// `infigraph_core::daemon::lifecycle`). Documents have no subscription of
/// their own any more: the code producer owns the one on the root, triages
/// every event, and offers a document path to the sink this loop attaches.
/// The loop attaches `make_sink()`'s sink while `[docs] enabled` is on
/// (`docs_switch::docs_enabled`), detaches it when the switch goes off, and
/// attaches a fresh one when it comes back. A sink that is not ready
/// (`make_sink` returns `None`: the coordinator has not bound its port yet) is
/// asked for again on the next poll. Documents are opt-in: the switch decides,
/// not whether `docs.kuzu` exists, and the first index run after attaching
/// creates the store. Exits once `shutdown` is set, detaching on the way out.
/// Blocks until then.
///
/// Stopping and starting doc-watching is the daemon's `Control(Docs, ..)`
/// (#155): stop sets `shutdown` and joins this thread, start spawns a new
/// one. There is deliberately no stop file: a loop paused by a file is a
/// state the daemon cannot report.
pub fn watch_docs_daemon_loop(
    root: &Path,
    shutdown: Arc<AtomicBool>,
    make_sink: impl Fn() -> Option<Box<dyn infigraph_core::watch::sink::WatchSink>>,
) -> Result<()> {
    use infigraph_core::watch::sink::{request_attach, request_detach};
    let poll = attach_poll_interval(root);
    let enabled = || infigraph_core::docs_switch::docs_enabled(root);
    let mut attached = false;
    while !shutdown.load(Ordering::Relaxed) {
        let wanted = enabled();
        if wanted && !attached {
            if let Some(sink) = make_sink() {
                eprintln!(
                    "[doc-watch-daemon] attaching the document sink for {}",
                    root.display()
                );
                request_attach(root, sink);
                attached = true;
            }
        } else if !wanted && attached {
            eprintln!("[doc-watch-daemon] detaching: document indexing is off");
            request_detach(root, DOC_SINK_NAME);
            attached = false;
        }
        std::thread::sleep(poll);
    }
    if attached {
        request_detach(root, DOC_SINK_NAME);
        // Until the producer has applied it, the sink is still listening and a
        // document written now would be indexed after the stop.
        infigraph_core::watch::sink::wait_applied(root, DETACH_WAIT);
    }
    eprintln!("[doc-watch-daemon] stopped");
    Ok(())
}

/// How long a stop waits for the producer to take the sink off. A producer
/// ticks every 200ms; one that is not running never will.
const DETACH_WAIT: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    /// #203: a doc reindex in progress is work in flight, so the daemon's
    /// idle exit waits for it.
    #[test]
    fn a_reindex_guard_marks_a_reindex_in_progress() {
        let root = Path::new("/a-reindex-guard-test/project");
        assert!(!reindex_in_progress(root));
        {
            let _guard = ReindexGuard::enter(root);
            assert!(reindex_in_progress(root));
        }
        assert!(!reindex_in_progress(root));
    }

    /// One process can serve several projects: a reindex of one is not work
    /// in flight for another, and two of one are over only when both are.
    #[test]
    fn a_reindex_is_in_progress_for_its_own_project_only() {
        let (mine, other) = (
            Path::new("/a-reindex-guard-test/mine"),
            Path::new("/a-reindex-guard-test/other"),
        );
        let first = ReindexGuard::enter(mine);
        assert!(reindex_in_progress(mine));
        assert!(!reindex_in_progress(other));
        let second = ReindexGuard::enter(mine);
        drop(first);
        assert!(reindex_in_progress(mine));
        drop(second);
        assert!(!reindex_in_progress(mine));
    }
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    /// A worktree removed while its daemon's watcher is attached: the
    /// deletions mark the tree dirty, and the next tick must find nothing to
    /// do, not re-create `.infigraph/` by taking the docs lock first
    /// (`open_lock_file` creates its directory).
    #[test]
    fn a_reindex_in_a_removed_project_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("removed-worktree");
        let outcome = reindex_if_enabled(&root, "test", &Trigger::default());
        assert!(matches!(outcome, Reindex::Done { wrote: false }));
        assert!(!root.exists(), "the reindex re-created {}", root.display());

        // Present, but without an `.infigraph/`: same.
        std::fs::create_dir_all(&root).unwrap();
        let outcome = reindex_if_enabled(&root, "test", &Trigger::default());
        assert!(matches!(outcome, Reindex::Done { wrote: false }));
        assert!(!root.join(".infigraph").exists());
    }

    const POLL_MS_VAR: &str = "INFIGRAPH_WATCH_DOC_DAEMON_POLL_MS";

    /// Serializes every test that touches [`POLL_MS_VAR`]. Process env is
    /// global and cargo runs this binary's tests on parallel threads, so
    /// without this one test's value lands inside another's read window.
    /// That is exactly how `attach_poll_interval_reads_renamed_env_var`
    /// failed on both macOS and ubuntu in CI: it set 77 and read back
    /// whatever a concurrent fast-poll test had just written or removed.
    pub(super) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Holds [`ENV_LOCK`] and sets the fast poll interval for the caller's
    /// scope, clearing it on drop. Replaces the old
    /// `set_fast_poll`/`clear_fast_poll` pair: a guard cannot be left
    /// unpaired by an early return or a panic, and holding the lock for the
    /// whole scope is what makes the value a test sets the value it reads.
    struct FastPoll {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl FastPoll {
        fn acquire() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var(POLL_MS_VAR, "20");
            Self { _lock: lock }
        }
    }

    impl Drop for FastPoll {
        fn drop(&mut self) {
            std::env::remove_var(POLL_MS_VAR);
        }
    }

    /// The regression this exists for: a brand-new directory must itself be
    /// reason enough to rescan, because with inotify a file created inside
    /// one races the recursive watch being installed and its event is lost.
    #[test]
    fn a_new_directory_warrants_a_reindex_even_though_it_is_not_a_document() {
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let new_dir = tmp.path().join("docs").join("tutorials");
        std::fs::create_dir_all(&new_dir).unwrap();

        assert!(
            !is_document_file(&new_dir),
            "precondition: a directory has no document extension, which is why \
             filtering on that alone dropped it"
        );
        assert!(
            paths_warrant_reindex(&[new_dir], &ignore),
            "a new directory may already contain documents whose own events were lost"
        );
    }

    /// FSEvents reports a directory as modified whenever something inside it
    /// is written, and the project root with it. Those are not documents and
    /// not new directories: a generator rewriting `packages/x/src/*.ts`
    /// caused a reindex per burst that found nothing to index.
    #[test]
    fn a_directory_that_merely_changed_warrants_nothing() {
        use notify::event::{DataChange, MetadataKind, ModifyKind};
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let pkg = tmp.path().join("packages").join("tools");
        std::fs::create_dir_all(&pkg).unwrap();
        for kind in [
            notify::EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            notify::EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            notify::EventKind::Modify(ModifyKind::Any),
            notify::EventKind::Any,
        ] {
            for dir in [pkg.clone(), tmp.path().to_path_buf()] {
                assert!(
                    first_warranting(&kind, std::slice::from_ref(&dir), &ignore).is_none(),
                    "{kind:?} on {} must not schedule a reindex",
                    dir.display()
                );
            }
        }
    }

    /// The case the directory rule exists for: `mkdir docs/new && echo > docs/new/x.md`.
    /// On Linux only the directory's creation may be reported (the file's
    /// event races the watch being installed), and on macOS both are; either
    /// event alone must schedule the reindex.
    #[test]
    fn a_document_created_in_a_brand_new_directory_still_schedules_a_reindex() {
        use notify::event::{CreateKind, ModifyKind, RenameMode};
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let dir = tmp.path().join("docs").join("new");
        std::fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("x.md");
        std::fs::write(&doc, "# x\n").unwrap();

        let dir_created = notify::EventKind::Create(CreateKind::Folder);
        assert!(first_warranting(&dir_created, std::slice::from_ref(&dir), &ignore).is_some());
        let file_created = notify::EventKind::Create(CreateKind::File);
        assert!(first_warranting(&file_created, std::slice::from_ref(&doc), &ignore).is_some());
        // The same directory arriving by `mv`/checkout rather than `mkdir`.
        let renamed = notify::EventKind::Modify(ModifyKind::Name(RenameMode::To));
        assert!(first_warranting(&renamed, std::slice::from_ref(&dir), &ignore).is_some());
    }

    /// A directory renamed into place (a `git checkout`, `mv`) brings
    /// documents with it and no event of their own.
    #[test]
    fn a_directory_renamed_into_place_warrants_a_reindex() {
        use notify::event::{ModifyKind, RenameMode};
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let dir = tmp.path().join("docs");
        std::fs::create_dir_all(&dir).unwrap();
        let kind = notify::EventKind::Modify(ModifyKind::Name(RenameMode::To));
        assert!(first_warranting(&kind, &[dir], &ignore).is_some());
    }

    /// A document rewritten is still a reason, whatever the event's kind.
    #[test]
    fn a_document_modified_warrants_a_reindex_whatever_the_kind() {
        use notify::event::{DataChange, ModifyKind};
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let doc = tmp.path().join("readme.md");
        std::fs::write(&doc, "# hi\n").unwrap();
        let kind = notify::EventKind::Modify(ModifyKind::Data(DataChange::Any));
        assert!(first_warranting(&kind, &[doc], &ignore).is_some());
    }

    #[test]
    fn a_document_file_warrants_a_reindex() {
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let doc = tmp.path().join("readme.md");
        std::fs::write(&doc, "# hi\n").unwrap();
        assert!(paths_warrant_reindex(&[doc], &ignore));
    }

    /// The widening must not become "reindex on anything": a non-document
    /// file still does not qualify, or every build artifact would trigger a
    /// full doc reindex.
    #[test]
    fn a_non_document_file_still_warrants_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ignore = infigraph_core::ignore_rules::IgnoreMatcher::build(
            tmp.path(),
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let src = tmp.path().join("main.rs");
        std::fs::write(&src, "fn main() {}\n").unwrap();
        assert!(!paths_warrant_reindex(&[src], &ignore));
    }

    #[test]
    fn attach_poll_interval_reads_renamed_env_var() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var(POLL_MS_VAR, "77");
        assert_eq!(attach_poll_interval(tmp.path()).as_millis(), 77);
        std::env::remove_var(POLL_MS_VAR);
        assert_eq!(attach_poll_interval(tmp.path()).as_millis(), 1000);
    }
    /// How long a test waits for the doc watcher to attach and index. The
    /// catch-up reindex runs only once the watcher's registration is live,
    /// and that registration (an RPC to `fseventsd` on macOS) was measured
    /// at 7.6s on a dev machine at load average 20+. A wait-until deadline,
    /// so a healthy run never pays it.
    const ATTACH_BUDGET: Duration = Duration::from_secs(30);

    /// `DocIndex` has no `chunk_count()` accessor; the real path is
    /// `DocIndex::store()` (populated only after `init()`) -> `DocBackend::stats()`
    /// -> `DocStoreStats::chunk_count`. Any failure along that path (e.g.
    /// transient contention with a concurrently-writing daemon thread) is
    /// treated as 0, matching what a hypothetical fallible `chunk_count()`
    /// accessor would collapse to.
    ///
    /// This helper opens a second, independent `DocIndex`/`DocStore` handle
    /// against the same `docs.kuzu` while the daemon thread under test may
    /// concurrently be mid-`open`/`init`/`index`/`drop` on its own handle.
    /// That's safe: `DocStore::open` (see `store.rs`) takes the file's one
    /// turn in the process (`OPEN_STORES`) and holds it for the `DocStore`'s
    /// whole lifetime, so two `DocStore::open` calls on this file in this
    /// test binary cannot run concurrently -- the second simply waits
    /// until the first is dropped, it does not error out. Since
    /// `DocIndex::init()`'s wipe-and-rebuild-on-failure path only triggers on
    /// an actual `Err` from `DocStore::open`, ordinary lock contention here
    /// cannot spuriously trip it.
    fn chunk_count(root: &Path) -> usize {
        if !infigraph_core::docs_switch::docs_store_path(root).exists() {
            return 0;
        }
        let mut idx = match crate::DocIndex::open(root) {
            Ok(i) => i,
            Err(_) => return 0,
        };
        if idx.init().is_err() {
            return 0;
        }
        idx.store()
            .and_then(|s| s.stats().ok())
            .map(|s| s.chunk_count)
            .unwrap_or(0)
    }

    use infigraph_core::watch::queued::{IndexingSink, Pacing, Queued};
    use infigraph_core::watch::sink::{
        drain_requests, PathChange, SinkCommand, WatchBatch, WatchSink,
    };

    /// The document sink as the daemon builds it, with the coordinator
    /// replaced by the executor it runs: a submitted write is the same call
    /// `DocWatchHandle` makes.
    fn docs_sink(root: &Path) -> Box<dyn WatchSink> {
        let run_root = root.to_path_buf();
        let submit = move |request: infigraph_core::daemon_protocol::WriteRequest| {
            use infigraph_core::daemon_protocol::{WriteRequest, WriteResult};
            let files = match request {
                WriteRequest::IndexDocPaths {
                    upserts,
                    removals,
                    whole,
                } => crate::ops::index_doc_paths(&run_root, &upserts, &removals, whole)?,
                other => anyhow::bail!("unexpected {}", other.kind()),
            };
            Ok(WriteResult::Ok {
                total_files: 0,
                indexed_files: files,
            })
        };
        Box::new(IndexingSink::<crate::DocIndex>::new(
            DOC_SINK_NAME,
            infigraph_core::ignore_rules::Domain::Docs,
            Queued::new(crate::path_queue::DocQueue::new(root, Arc::new(submit))),
            Pacing {
                debounce: Duration::from_millis(50),
                tick: Duration::from_millis(10),
                ..Pacing::default()
            },
        ))
    }

    /// Runs the loop on a thread. `sinks` counts how often it asked for one.
    fn run_loop(
        root: &Path,
        sinks: Arc<std::sync::atomic::AtomicUsize>,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<Result<()>>) {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (flag, loop_root) = (Arc::clone(&shutdown), root.to_path_buf());
        let handle = std::thread::spawn(move || {
            let sink_root = loop_root.clone();
            watch_docs_daemon_loop(&loop_root, flag, move || {
                sinks.fetch_add(1, Ordering::SeqCst);
                Some(docs_sink(&sink_root))
            })
        });
        (shutdown, handle)
    }

    /// Waits for the loop's attach request and returns the sink, as the
    /// producer would take it.
    fn attached_sink(root: &Path) -> Box<dyn WatchSink> {
        let deadline = std::time::Instant::now() + ATTACH_BUDGET;
        while std::time::Instant::now() < deadline {
            for command in drain_requests(root) {
                if let SinkCommand::Attach(sink) = command {
                    return sink;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the loop never attached a sink");
    }

    /// What the producer would hand the sink for a changed document.
    fn changed(rel: &str) -> WatchBatch {
        WatchBatch {
            changes: vec![(std::path::PathBuf::from(rel), PathChange::Modified)],
            rescan: false,
        }
    }

    #[test]
    fn returns_immediately_when_shutdown_already_set() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let shutdown = Arc::new(AtomicBool::new(true));
        let sinks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&sinks);
        watch_docs_daemon_loop(&root, shutdown, move || {
            counted.fetch_add(1, Ordering::SeqCst);
            None
        })
        .unwrap();
        // The test times out (fails) if the loop does not check shutdown
        // before ever attaching.
        assert_eq!(sinks.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn does_not_attach_or_create_anything_while_docs_are_off() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        std::fs::write(root.join("readme.md"), "# hello\n\nsome content").unwrap();
        let sinks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (shutdown, handle) = run_loop(&root, Arc::clone(&sinks));

        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !infigraph_core::docs_switch::docs_store_path(&root).exists(),
            "a watcher for a project that has not opted in must create nothing"
        );
        assert_eq!(sinks.load(Ordering::SeqCst), 0, "nothing was attached");
        assert!(drain_requests(&root).is_empty());
        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    /// A sink that is not ready yet (the coordinator has not bound its port)
    /// is asked for again, and attached once it is.
    #[test]
    fn a_sink_that_is_not_ready_is_attached_when_it_is() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (flag, counted, sink_root) = (Arc::clone(&shutdown), Arc::clone(&asks), root.clone());
        let handle = std::thread::spawn(move || {
            let loop_root = sink_root.clone();
            watch_docs_daemon_loop(&loop_root, flag, move || {
                // Ready on the third ask.
                (counted.fetch_add(1, Ordering::SeqCst) >= 2).then(|| docs_sink(&sink_root))
            })
        });

        let sink = attached_sink(&root);
        assert!(asks.load(Ordering::SeqCst) >= 3);
        assert_eq!(sink.name(), DOC_SINK_NAME);
        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    /// The loop attaches the sink once docs are on, and a document handed to
    /// that sink is indexed through the executor.
    #[test]
    fn attaches_a_sink_once_docs_are_enabled_and_what_it_is_given_gets_indexed() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        let sinks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (shutdown, handle) = run_loop(&root, Arc::clone(&sinks));

        // Docs are off: nothing attaches. Then they are turned on.
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(sinks.load(Ordering::SeqCst), 0);
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let mut sink = attached_sink(&root);

        std::fs::write(root.join("readme.md"), "# hello\n\nsome content").unwrap();
        sink.accept(changed("readme.md"));
        let deadline = std::time::Instant::now() + ATTACH_BUDGET;
        let mut chunks = 0;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            chunks = chunk_count(&root);
            if chunks > 0 {
                break;
            }
        }
        assert!(
            chunks > 0,
            "readme.md must have been indexed through the sink"
        );

        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    /// Regression test for a real infinite-loop bug (#52): `notify`'s
    /// recursive watch has no directory exclusion of its own, so a
    /// document-extension file written under a safety-excluded directory
    /// (e.g. `target/doc/*.html` from `cargo doc`, coverage `*.xml`/`*.svg`
    /// output, etc.) used to satisfy `is_document_file` alone and set
    /// `pending` just like a real doc change -- except `collect_doc_files`
    /// (which respects the same ignore rules) never actually indexes
    /// anything under `target/`, so the reindex always finds "0 files, 0
    /// chunks" and the next write under `target/` sets `pending` again,
    /// forever. Tests the exact combined predicate `watch_docs`'s event
    /// filter uses directly, rather than through the full threaded
    /// daemon+FSEvents path -- a build artifact under `target/` is excluded
    /// from indexing either way, so observing `chunk_count` alone can't
    /// distinguish "reindex was wrongly attempted" from "correctly
    /// skipped."
    #[test]
    fn document_change_filter_excludes_safety_listed_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("target").join("doc")).unwrap();
        std::fs::write(root.join("readme.md"), "# hello\n").unwrap();

        let ignore_matcher = infigraph_core::ignore_rules::IgnoreMatcher::build(
            &root,
            infigraph_core::ignore_rules::Domain::Docs,
        );
        let real_doc = root.join("readme.md");
        let build_artifact = root.join("target").join("doc").join("index.html");

        assert!(
            is_document_file(&real_doc) && !ignore_matcher.is_ignored(&real_doc, false),
            "a real doc outside any excluded directory must still set pending"
        );
        assert!(
            is_document_file(&build_artifact),
            "sanity check: the build artifact's extension alone looks document-shaped"
        );
        assert!(
            ignore_matcher.is_ignored(&build_artifact, false),
            "a file under target/ must be recognized as safety-excluded"
        );
        assert!(
            !(is_document_file(&build_artifact)
                && !ignore_matcher.is_ignored(&build_artifact, false)),
            "watch_docs's combined filter must reject a build artifact under target/, \
             not just check its extension"
        );
    }

    /// #155 retired the `watch.stop.docs` sentinel: stopping doc-watching is
    /// the daemon's `Control(Docs, Stop)`. A file left by an older MCP server
    /// must neither detach the sink nor be consumed by the loop.
    #[test]
    fn a_stray_stop_docs_file_no_longer_detaches_the_sink() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let (shutdown, handle) = run_loop(&root, Arc::default());
        let _sink = attached_sink(&root);

        std::fs::write(root.join(".infigraph").join("watch.stop.docs"), b"").unwrap();
        std::thread::sleep(Duration::from_millis(400));

        assert!(
            root.join(".infigraph").join("watch.stop.docs").exists(),
            "the loop must not consume (or act on) the retired sentinel"
        );
        assert!(
            drain_requests(&root).is_empty(),
            "and must not detach: it asked for nothing since attaching"
        );
        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    /// Turning the switch off detaches the sink; turning it back on attaches
    /// a fresh one.
    #[test]
    fn the_sink_is_detached_when_docs_go_off_and_attached_again_when_they_return() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let sinks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (shutdown, handle) = run_loop(&root, Arc::clone(&sinks));
        let _first = attached_sink(&root);

        infigraph_core::docs_switch::set_docs_enabled(&root, false).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut detached = false;
        while !detached && std::time::Instant::now() < deadline {
            detached = drain_requests(&root)
                .iter()
                .any(|c| matches!(c, SinkCommand::Detach(DOC_SINK_NAME)));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(detached, "docs went off but the sink stayed attached");

        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let _second = attached_sink(&root);
        assert_eq!(sinks.load(Ordering::SeqCst), 2, "a fresh sink, not the old");
        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    /// Stopping the loop detaches its sink on the way out.
    #[test]
    fn stopping_the_loop_detaches_its_sink() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        let (shutdown, handle) = run_loop(&root, Arc::default());
        let _sink = attached_sink(&root);

        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        assert!(drain_requests(&root)
            .iter()
            .any(|c| matches!(c, SinkCommand::Detach(DOC_SINK_NAME))));
    }

    /// With the switch off, a document change indexes nothing, even for a
    /// sink that was attached when it went off.
    #[test]
    fn a_sink_indexes_nothing_after_docs_are_turned_off() {
        let _poll = FastPoll::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(&root, true).unwrap();
        std::fs::write(root.join("readme.md"), "# hello\n\nsome content").unwrap();
        let mut sink = docs_sink(&root);
        sink.accept(WatchBatch::rescan());
        let deadline = std::time::Instant::now() + ATTACH_BUDGET;
        while chunk_count(&root) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(chunk_count(&root) > 0, "precondition: the sink indexed");

        infigraph_core::docs_switch::set_docs_enabled(&root, false).unwrap();
        let before = chunk_count(&root);
        std::fs::write(root.join("second.md"), "# second\n\nmore content").unwrap();
        sink.accept(changed("second.md"));
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(chunk_count(&root), before, "a sink indexed with docs off");
    }

    /// A stop must end `watch_docs` even while its watcher registration is
    /// stalled -- on macOS an RPC to a backed-up `fseventsd`, seen taking
    /// over a minute on a loaded machine, during which a doc-watch stop (or
    /// the daemon's shutdown, which joins this thread) waited it out.
    #[test]
    fn watch_docs_stops_promptly_while_registration_is_stalled() {
        const STALL: &str = "register-stall";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // Root-relative, so no other watcher in this binary stalls.
        std::env::set_var("INFIGRAPH_TEST_WATCH_REGISTER_STALL_FILE", STALL);
        std::fs::write(root.join(STALL), "").unwrap();

        let (stop_tx, stop_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let watch_root = root.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(watch_docs(&watch_root, 50, stop_rx, "test"));
        });
        let stalled = root.join(format!("{STALL}.stalled"));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !stalled.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(stalled.exists(), "watch_docs never started registering");

        let start = std::time::Instant::now();
        stop_tx.send(()).unwrap();
        let stopped = done_rx.recv_timeout(Duration::from_secs(5));
        // Let the registration thread finish and drop its watcher either way.
        std::fs::remove_file(root.join(STALL)).unwrap();
        stopped
            .expect("a stop must not wait out a stalled watcher registration")
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stopping took {:?} with registration stalled",
            start.elapsed()
        );
    }
}

#[cfg(test)]
mod live_matcher_tests {
    use super::*;

    /// A running doc watcher must see an `[ignore] docs` edit made after it
    /// started, or it marks files the next walk will not index.
    #[test]
    fn an_ignore_edit_reaches_a_matcher_that_is_already_built() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        std::fs::write(
            root.join(".infigraph")
                .join(infigraph_core::graph::names::STEM),
            b"x",
        )
        .unwrap();
        std::fs::write(root.join("draft.md"), "# Draft").unwrap();
        let every = Duration::from_secs(300);

        let mut live = LiveMatcher::new(root, every);
        let started = Instant::now();
        assert!(!live
            .current(started)
            .is_ignored(&root.join("draft.md"), false));

        std::fs::write(
            root.join(".infigraph/config.toml"),
            "[ignore]\ndocs = [\"draft.md\"]\n",
        )
        .unwrap();
        assert!(
            !live
                .current(started + every / 2)
                .is_ignored(&root.join("draft.md"), false),
            "inside the interval the matcher is not rebuilt: it is not rebuilt per event"
        );
        assert!(
            live.current(started + every)
                .is_ignored(&root.join("draft.md"), false),
            "once the interval has passed the edit must take effect"
        );
    }
}

/// A "document change detected, reindexing" loop that finds nothing: the doc
/// watcher marked the tree dirty for a path the walk never indexes. The
/// watcher must give the same answer as the walk, so each fixture here asks
/// both about the same file.
#[cfg(test)]
mod churn {
    use super::tests::ENV_LOCK;
    use super::*;
    use infigraph_core::ignore_rules::{Domain, IgnoreMatcher};
    use std::path::PathBuf;

    fn touch(root: &Path, rel: &str, text: &str) -> PathBuf {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn warrants(root: &Path, paths: &[PathBuf]) -> bool {
        paths_warrant_reindex(paths, &IgnoreMatcher::build(root, Domain::Docs))
    }

    /// Candidate: directory events under `.git/` (every `git worktree
    /// add/remove/prune`, every commit). The safety list already holds
    /// `.git` and `.infigraph`, so these were expected to be refuted.
    #[test]
    fn git_and_index_internals_never_warrant_a_reindex() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in [
            ".git/objects/ab",
            ".git/worktrees/wt-x",
            ".git/refs/heads",
            ".infigraph/sessions",
            ".infigraph/docs.kuzu.d",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let events = [
            root.join(".git/objects/ab"),
            root.join(".git/worktrees/wt-x"),
            root.join(".git/refs/heads"),
            touch(&root, ".git/worktrees/wt-x/gitdir", "x"),
            touch(&root, ".git/config", "x"),
            touch(&root, ".git/COMMIT_EDITMSG", "x"),
            root.join(".infigraph/sessions"),
            touch(&root, ".infigraph/sessions/session_x.json", "{}"),
            touch(&root, ".infigraph/docs_embeddings.bin", "x"),
        ];
        for event in &events {
            assert!(
                !warrants(&root, std::slice::from_ref(event)),
                "{} marks the tree dirty",
                event.display()
            );
        }
    }

    /// Candidate: a nested worktree under a gitignored `scratchpad/`.
    #[test]
    fn an_ignored_nested_worktree_never_warrants_a_reindex() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        touch(&root, ".gitignore", "/scratchpad/\n");
        let events = [
            touch(&root, "scratchpad/wt-x/docs/a.md", "# a"),
            root.join("scratchpad/wt-x/docs"),
            root.join("scratchpad/wt-x"),
        ];
        for event in &events {
            assert!(
                !warrants(&root, std::slice::from_ref(event)),
                "{} marks the tree dirty",
                event.display()
            );
        }
    }

    /// Candidate: hidden directories that are not on the safety list. The
    /// walk skips every hidden entry (`hidden(true)`); the matcher did not
    /// model that, and `.claude/**/*.md` or `.github/*.md` is document-shaped.
    #[test]
    fn a_hidden_directory_never_warrants_a_reindex() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let events = [
            touch(&root, ".claude/notes.md", "# n"),
            touch(&root, ".github/ISSUE_TEMPLATE/bug.md", "# b"),
            touch(&root, "docs/.drafts/wip.md", "# w"),
            root.join(".claude"),
            root.join(".github/ISSUE_TEMPLATE"),
            root.join("docs/.drafts"),
        ];
        for event in &events {
            assert!(
                !warrants(&root, std::slice::from_ref(event)),
                "{} marks the tree dirty",
                event.display()
            );
        }
    }

    /// Candidate: the event reaches the watcher spelled differently from the
    /// root the matcher was built for. FSEvents reports resolved paths; a
    /// project reached through a symlink (`GitHub` -> `GitHub.nosync`) has
    /// every event outside the root's spelling, so a rule anchored at the
    /// root (`/scratchpad/`) cannot match it.
    #[cfg(unix)]
    #[test]
    fn an_event_spelled_through_the_resolved_path_is_judged_like_the_given_one() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().canonicalize().unwrap().join("real");
        std::fs::create_dir_all(real.join("proj")).unwrap();
        let link = tmp.path().canonicalize().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let given = link.join("proj");
        let resolved = real.join("proj");
        touch(&resolved, ".gitignore", "/scratchpad/\n");
        touch(&resolved, "scratchpad/wt-x/a.md", "# a");
        touch(&resolved, ".claude/n.md", "# n");
        touch(&resolved, "docs/real.md", "# r");
        let matcher = IgnoreMatcher::build(&given, Domain::Docs);

        for ignored in ["scratchpad/wt-x/a.md", ".claude/n.md"] {
            for base in [&given, &resolved] {
                assert!(
                    !paths_warrant_reindex(&[base.join(ignored)], &matcher),
                    "{} is judged differently when spelled {}",
                    ignored,
                    base.display()
                );
            }
        }
        for base in [&given, &resolved] {
            assert!(
                paths_warrant_reindex(&[base.join("docs/real.md")], &matcher),
                "a real document is missed when spelled {}",
                base.display()
            );
        }
    }

    /// The principle: the watcher answers as the walk does. Every file below
    /// is either indexed by the walk or not, and its event warrants a reindex
    /// exactly when it is.
    #[test]
    fn a_file_event_warrants_a_reindex_exactly_when_the_walk_indexes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        touch(&root, ".gitignore", "/scratchpad/\n/out/\n");
        let files = [
            "README.md",
            "docs/a.md",
            "docs/deep/b.rst",
            "scratchpad/wt/c.md",
            "out/d.md",
            "target/doc/index.html",
            "node_modules/p/readme.md",
            ".claude/e.md",
            ".github/f.md",
            "docs/.drafts/g.md",
            ".git/info/h.md",
            ".infigraph/i.md",
            "src/main.rs",
        ];
        for f in files {
            touch(&root, f, "# x");
        }
        let (walked, _) = crate::walk_doc_files(&root);
        let matcher = IgnoreMatcher::build(&root, Domain::Docs);

        let mut wrong = Vec::new();
        for f in files {
            let path = root.join(f);
            let indexed = walked.contains(&path);
            let warrants = paths_warrant_reindex(std::slice::from_ref(&path), &matcher);
            if indexed != warrants {
                wrong.push(format!("{f}: indexed={indexed} warrants={warrants}"));
            }
        }
        assert!(wrong.is_empty(), "watcher and walk disagree: {wrong:#?}");
    }

    // ---- the running watcher ------------------------------------------

    /// Starts `watch_docs` on `root` (docs on, the debounce small) and waits
    /// for its catch-up reindex. Returns the stop handle and the thread.
    fn attach(root: &Path) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        infigraph_core::docs_switch::set_docs_enabled(root, true).unwrap();
        let (stop_tx, stop_rx) = mpsc::channel();
        let root_owned = root.to_path_buf();
        let before = reindex_runs();
        let handle = std::thread::spawn(move || {
            watch_docs(&root_owned, 50, stop_rx, "churn-test").unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while reindex_runs() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(reindex_runs() > before, "the catch-up reindex never ran");
        // Let the registration settle and the catch-up finish.
        std::thread::sleep(Duration::from_millis(500));
        (stop_tx, handle)
    }

    fn detach((stop_tx, handle): (mpsc::Sender<()>, std::thread::JoinHandle<()>)) {
        let _ = stop_tx.send(());
        handle.join().unwrap();
    }

    /// The loop itself: writes to hidden files start no reindex, writes to a
    /// document do (so the counter is not simply stuck).
    #[test]
    fn writes_the_walk_never_indexes_start_no_reindex() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        touch(&root, "docs/real.md", "# real");
        let watcher = attach(&root);

        let before = reindex_runs();
        for i in 0..30 {
            touch(&root, ".claude/notes.md", &format!("# n {i}"));
            touch(&root, ".github/ISSUE_TEMPLATE/bug.md", &format!("# b {i}"));
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(1500));
        let hidden_runs = reindex_runs() - before;

        touch(&root, "docs/real.md", "# real, changed");
        let deadline = Instant::now() + Duration::from_secs(15);
        while reindex_runs() == before + hidden_runs && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let real_runs = reindex_runs() - before - hidden_runs;
        detach(watcher);

        assert_eq!(
            hidden_runs, 0,
            "writes under hidden directories started {hidden_runs} reindex(es) the walk would not need"
        );
        assert!(real_runs > 0, "a real document change started none");
    }

    /// A trigger that never stops (a formatter rewriting a document with the
    /// same bytes) finds nothing every time. It must not keep the indexer,
    /// and with it the daemon's in-flight accounting, busy: the gap after a
    /// run scales with what the run cost.
    #[test]
    fn a_trigger_that_never_stops_leaves_the_indexer_mostly_idle() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        touch(&root, "docs/real.md", "# real");
        let watcher = attach(&root);

        std::env::set_var(REINDEX_PAD_ENV, "300");
        let stop = Arc::new(AtomicBool::new(false));
        let churn = {
            let (root, stop) = (root.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    touch(&root, "docs/real.md", "# real");
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };
        let (mut busy, mut samples) = (0u32, 0u32);
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            samples += 1;
            if reindex_in_progress(&root) {
                busy += 1;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
        std::env::remove_var(REINDEX_PAD_ENV);
        detach(watcher);

        let fraction = f64::from(busy) / f64::from(samples);
        assert!(
            fraction < 0.25,
            "the indexer was busy {:.0}% of the time: a daemon would never find itself idle",
            fraction * 100.0
        );
    }

    #[test]
    fn the_gap_after_a_run_is_ten_times_its_cost_within_a_cap() {
        let debounce = Duration::from_millis(500);
        assert_eq!(reindex_gap(debounce, Duration::from_millis(8)), debounce);
        assert_eq!(
            reindex_gap(debounce, Duration::from_secs(2)),
            Duration::from_secs(20)
        );
        assert_eq!(
            reindex_gap(debounce, Duration::from_secs(600)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn the_log_names_the_first_path_and_how_many_events_coalesced() {
        let mut trigger = Trigger::default();
        assert_eq!(trigger.describe(), "no path recorded");
        trigger.note_catch_up();
        assert_eq!(trigger.describe(), "catch-up after attaching");
        trigger.note(Path::new("/p/docs/a.md"));
        trigger.note(Path::new("/p/docs/b.md"));
        assert_eq!(
            trigger.describe(),
            "first: /p/docs/a.md, 2 event(s) coalesced, after catch-up"
        );
        let stamp = infigraph_core::watch::log_stamp();
        assert!(
            stamp.len() == 20 && stamp.ends_with('Z') && stamp.as_bytes()[10] == b'T',
            "{stamp}"
        );
    }
}
