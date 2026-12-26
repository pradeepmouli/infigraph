pub(crate) mod backoff;
pub mod control;
pub mod coordinator_port;
pub(crate) mod drain;
pub(crate) mod embed_settle;
pub mod fault;
pub mod host;
pub mod idle_exit;
pub(crate) mod job_gate;
pub mod lease;
pub mod lifecycle;
pub mod liveness;
pub mod queue;
pub mod read_endpoint;
pub mod read_guard;
pub mod read_protocol;
pub mod read_service;
pub mod reindex_gate;
pub mod search;
pub mod task;
pub mod writes;

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::daemon::backoff::ReopenBackoff;
use crate::daemon::coordinator_port::WriteReply;
use crate::daemon::queue::IndexWorkQueue;
use crate::daemon::task::Task;
use crate::daemon_protocol::{WatchAction, WatchRole, WriteRequest, WriteResult};
use crate::ops::{begin_index_op, IndexOpOutcome};
use crate::project::{path_identity, PathIdentity};
use crate::watch::{config, producer, CodeWatch, WatchEvent, WatchEventKind};
use crate::CodeIndex;
use std::collections::VecDeque;

/// How long one coordinator tick waits before looking again. The fsevent
/// half moved to `producer::run_producer`, so this loop no longer blocks on
/// a watch receiver -- but every remaining job it has (reaping finished
/// background work, serving `.request` files, scheduling drains) is still
/// polled, on the same ~200ms cadence `rx.recv_timeout` used to impose.
const COORDINATOR_TICK: Duration = Duration::from_millis(200);

/// Read-service workers. Fixed so a burst of clients waits for a free
/// worker instead of spawning unbounded threads inside the daemon.
const READ_SERVICE_WORKERS: usize = 8;

/// How often the coordinator considers folding an idle WAL (#149). Coarse on
/// purpose: the fold itself takes the exclusive checkpoint window, so probing
/// it at `COORDINATOR_TICK` would contend with readers for no benefit.
const IDLE_CHECKPOINT_PROBE: Duration = Duration::from_secs(2);

/// How often the coordinator loop re-checks whether the on-disk binary has
/// changed since this process started. Deliberately independent of
/// `periodic_secs` (which can be 0 for the plain `infigraph daemon` -- see
/// its call site) -- staleness detection must run even when no other
/// periodic pass is configured.
const BUILD_HASH_CHECK_INTERVAL: Duration = Duration::from_secs(300);

/// How long after a SCIP import lands, with no other import arriving, the
/// daemon reconciles embeddings. One enrichment imports one `.scip` per
/// indexer; reconciling after each re-read every symbol and rewrote
/// `embeddings.bin` and `clone-bodies.bin` once per indexer (two full passes in
/// one cycle on a 220k-symbol graph). Waiting for the imports to stop makes it
/// one pass per cycle.
const SCIP_EMBED_SETTLE: Duration = Duration::from_secs(30);

/// Whether the embeddings that SCIP imports left behind are due: the last
/// import is `SCIP_EMBED_SETTLE` old and none is running.
fn scip_embeddings_due(last_import: Option<std::time::Instant>, import_running: bool) -> bool {
    !import_running && last_import.is_some_and(|at| at.elapsed() >= SCIP_EMBED_SETTLE)
}

fn build_hash_check_interval() -> Duration {
    std::env::var("INFIGRAPH_TEST_BUILD_HASH_CHECK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(BUILD_HASH_CHECK_INTERVAL)
}

crate::settings! {
    scip {
        // R3.3.4a: how many AST generations SCIP enrichment may lag before
        // the daemon re-runs it on its own. 0 disables the automatic
        // trigger entirely (`infigraph rebuild` still enriches).
        index_staleness_threshold: u64 = 50,
        // How often the coordinator compares the two counters -- the same
        // coarse cadence as the build-hash self-check, and for the same
        // reason: the check itself is cheap, what it can start is not.
        index_staleness_check_secs: u64 = 300,
        // How long after the daemon starts the staleness trigger waits before
        // it may start an enrichment. A restart, the whole-project true-up and
        // an editing burst all land in the first minutes, and enrichment is
        // the heaviest thing the daemon does. A `scip-enrich` a person runs is
        // unaffected, and so is `[scip] index_staleness_threshold`.
        start_grace_secs: u64 = 180,
    }
}

/// Resolved `scip` settings (env > TOML > default; no CLI surface today).
/// `RawScip::default()` rather than a clap parse: nothing on this path
/// takes command-line flags, and the daemon reads this once at startup.
pub fn scip_settings(root: &Path) -> Scip {
    Scip::resolve_or_default(
        RawScip::default(),
        crate::settings_file::ConfigScope::Project(root),
    )
}

const DEFAULT_IDLE_GRACE_SECS: u64 = 1800;
const DEFAULT_IDLE_CHECK_SECS: u64 = 60;
const DEFAULT_CLIENT_RELEASE_SECS: u64 = 1800;

// The idle settings. Each field is `Optional` so that "stated" can be told from
// "left to the default": the defaults are applied in `idle_settings_from_layers`,
// after the deprecated `[daemon_idle]` keys below have had their say.
crate::settings! {
    daemon {
        // #38: how long a daemon with no lease and no request waits before
        // exiting. 0 disables idle exit -- a watcher that never stops.
        // Default `DEFAULT_IDLE_GRACE_SECS`.
        idle_grace_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
        // How often the coordinator evaluates it. Coarse: the check is
        // cheap, but an exit an extra minute late costs nothing. Default
        // `DEFAULT_IDLE_CHECK_SECS`.
        idle_check_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
        // Client side: how long a process keeps a lease it is not using
        // before releasing it (`daemon::lease`), so an idle session stops
        // keeping its daemon alive. 0 never releases. Default
        // `DEFAULT_CLIENT_RELEASE_SECS`.
        client_release_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
    }
}

// DEPRECATED: the pre-`daemon` names of the same three settings. Still read, so
// an existing `[daemon_idle]` table or `INFIGRAPH_DAEMON_IDLE_CLIENT_RELEASE_SECS`
// keeps working; a `daemon` key, when stated anywhere, wins. `doctor` reports
// any `[daemon_idle]` key still set. (The env names of the other two are the
// same string under both groups, so there is nothing to carry for them.)
crate::settings! {
    daemon_idle {
        grace_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
        check_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
        client_release_secs: crate::settings::Optional<u64> = crate::settings::Optional(None),
    }
}

/// The daemon's idle-exit settings, resolved: how long a daemon with no lease
/// and no request waits before exiting (`0` disables), how often the
/// coordinator evaluates it, and how long a client keeps a lease it is not
/// using (`0` never releases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonIdleSettings {
    pub grace_secs: u64,
    pub check_secs: u64,
    pub client_release_secs: u64,
}

/// Resolved idle settings. Read once at coordinator start, like every other
/// daemon-lifetime setting.
pub fn daemon_idle_settings(root: &Path) -> DaemonIdleSettings {
    let docs = crate::settings_file::layers(crate::settings_file::ConfigScope::Project(root));
    let layers: Vec<&toml_edit::Item> = docs.iter().flatten().map(|doc| doc.as_item()).collect();
    idle_settings_from_layers(&layers)
}

/// [`daemon_idle_settings`] over explicit config documents, nearest layer first.
/// A value that does not parse is warned about once and that group falls back
/// to stating nothing, so the default applies.
pub fn idle_settings_from_layers(layers: &[&toml_edit::Item]) -> DaemonIdleSettings {
    let new = Daemon::resolve_layers(RawDaemon::default(), layers).unwrap_or_else(|e| {
        crate::settings::warn_once(&format!("{e}; using the defaults"));
        Daemon::default()
    });
    let old = DaemonIdle::resolve_layers(RawDaemonIdle::default(), layers).unwrap_or_else(|e| {
        crate::settings::warn_once(&format!(
            "{e}; ignoring the deprecated [daemon_idle] values"
        ));
        DaemonIdle::default()
    });
    // New name if stated in any layer, else the deprecated one, else the default.
    let pick = |new: crate::settings::Optional<u64>,
                old: crate::settings::Optional<u64>,
                default| { new.0.or(old.0).unwrap_or(default) };
    DaemonIdleSettings {
        grace_secs: pick(new.idle_grace_secs, old.grace_secs, DEFAULT_IDLE_GRACE_SECS),
        check_secs: pick(new.idle_check_secs, old.check_secs, DEFAULT_IDLE_CHECK_SECS),
        client_release_secs: pick(
            new.client_release_secs,
            old.client_release_secs,
            DEFAULT_CLIENT_RELEASE_SECS,
        ),
    }
}

/// The deprecated `[daemon_idle]` keys a config states, each with its
/// replacement, for `doctor` to report. Pairs of (deprecated, replacement),
/// worded as they appear in `config.toml`.
pub fn deprecated_daemon_idle_keys(layers: &[&toml_edit::Item]) -> Vec<(String, String)> {
    const RENAMED: [(&str, &str); 3] = [
        ("grace_secs", "idle_grace_secs"),
        ("check_secs", "idle_check_secs"),
        ("client_release_secs", "client_release_secs"),
    ];
    let mut found = Vec::new();
    for (old, new) in RENAMED {
        let stated = layers
            .iter()
            .any(|doc| doc.get("daemon_idle").and_then(|s| s.get(old)).is_some());
        if stated {
            found.push((format!("[daemon_idle] {old}"), format!("[daemon] {new}")));
        }
    }
    found
}

/// The generation half of R3.3.4a's automatic SCIP re-enrichment: has the graph
/// moved far enough to look at its files *now*? Which indexers then run, if
/// any, is `scip::freshness::behind`'s answer.
///
/// - `threshold == 0` disables the feature.
/// - `scip_generation <= 0` means SCIP has never run on this graph
///   (doctor's own R3.3.4 rule): a project that never opted into SCIP must
///   not have the daemon start running external indexers for it.
/// - `last_attempt_ast_generation` is the AST generation at which the
///   daemon last *started* an enrichment. Until the graph has moved a
///   further `threshold` past it, no retry -- otherwise a project whose
///   indexers are missing or whose import keeps failing would re-run
///   minutes of external indexers on every check interval for as long as
///   the user keeps editing, since a failed attempt never stamps
///   `scip_generation`. A look that found no indexer behind is recorded
///   the same way: nothing was enriched, so nothing moved the stamp.
pub(crate) fn scip_enrichment_due(
    ast_generation: i64,
    scip_generation: i64,
    last_attempt_ast_generation: Option<i64>,
    threshold: u64,
) -> bool {
    if threshold == 0 || crate::scip_switch::never_enriched(scip_generation) {
        return false;
    }
    let threshold = i64::try_from(threshold).unwrap_or(i64::MAX);
    if last_attempt_ast_generation
        .is_some_and(|last| ast_generation.saturating_sub(last) < threshold)
    {
        return false;
    }
    ast_generation.saturating_sub(scip_generation) >= threshold
}

/// Whether a revision replay may start at this AST generation. Due when this
/// daemon has made no attempt yet, or when the AST generation has moved at
/// least `threshold` (`[scip] index_staleness_threshold`, the knob the drift
/// retry reads) since the last started attempt. A language that stays behind
/// (no indexer, or an indexer that imports nothing) is therefore retried once
/// per `threshold` generations, not after every edit batch. `scip_enrichment_due`
/// is the drift rule and is unchanged.
fn revision_replay_due(ast_generation: i64, last_attempt: Option<i64>, threshold: u64) -> bool {
    let threshold = i64::try_from(threshold).unwrap_or(i64::MAX);
    last_attempt.is_none_or(|last| ast_generation.saturating_sub(last) >= threshold)
}

/// The languages a revision replay re-runs now: the ledger's behind languages
/// that are detected and enabled (`scip_switch::replay_languages`). An
/// unreadable ledger replays nothing.
fn revision_replay_languages(
    root: &Path,
    scip_generation: i64,
    detected: &std::collections::HashSet<String>,
) -> Vec<String> {
    let Some(entries) = crate::scip::ledger_entries(&root.join(".infigraph")) else {
        return Vec::new();
    };
    crate::scip_switch::replay_languages(root, scip_generation, &entries, detected)
}

/// Runs `on_started` once `take_lock` has the enrich lock: the one place an
/// enrichment job becomes an attempt. A busy lock (`take_lock` gives `None`)
/// returns without running it, so it is not an attempt.
fn begin_enrichment_job<G>(
    take_lock: impl FnOnce() -> Option<G>,
    on_started: impl FnOnce(),
) -> Option<G> {
    let guard = take_lock()?;
    on_started();
    Some(guard)
}

#[cfg(test)]
mod revision_replay_tests {
    use super::*;

    /// The spacing rule: the first attempt in a daemon's life is due, then a
    /// replay waits until the AST generation has moved `threshold` past the
    /// last started attempt. An indexer that keeps failing is retried once per
    /// threshold's worth of edits, however many checks run.
    #[test]
    fn a_revision_replay_is_spaced_by_the_staleness_threshold() {
        const T: u64 = 50;
        assert!(revision_replay_due(5, None, T), "the first attempt is due");
        assert!(
            !revision_replay_due(54, Some(5), T),
            "49 generations after the last attempt is not due"
        );
        assert!(
            revision_replay_due(55, Some(5), T),
            "50 generations after the last attempt is due"
        );
        let mut last = None;
        let mut attempts = 0;
        for _ in 0..50 {
            if revision_replay_due(5, last, T) {
                attempts += 1;
                last = Some(5);
            }
        }
        assert_eq!(attempts, 1, "50 checks at one generation, one attempt");
    }

    /// A busy enrich lock is not an attempt: the start hook never runs, so the
    /// retry gate is not stamped and the replay is due again next check. The
    /// lock is supplied, so "busy" is exact rather than a racing second open.
    #[test]
    fn a_busy_enrich_lock_is_not_an_attempt() {
        let mut started = false;
        let busy: Option<()> = begin_enrichment_job(|| None, || started = true);
        assert!(busy.is_none());
        assert!(!started, "a busy lock must not count as started");

        let mut started_now = false;
        let free = begin_enrichment_job(|| Some(()), || started_now = true);
        assert!(free.is_some());
        assert!(started_now, "a job that holds the lock has started");
    }
}

/// What one SCIP-enrichment run is asked to cover: which languages'
/// indexers to run, and the AST generation the graph was at when the run
/// was decided -- the value the eventual import stamps as enriched (see
/// `GraphStore::stamp_scip_generation_conn`), since the graph keeps moving
/// while the indexers run.
///
/// `scip_generation` is the graph's enrichment stamp as it stood when the
/// run was decided, carried alongside so the import can tell whether the
/// graph still holds the enrichment a previous identical `.scip` produced
/// (#184, `scip::scip_import_is_redundant`). It is read at the trigger
/// rather than at import time on purpose: by the time minutes of indexer
/// work finish, a rebuild may have reset it, and that reset is exactly the
/// signal that a skip would be unsafe.
///
/// `input_digests` is each indexer's inputs in the graph at that same moment
/// (`scip::freshness`): what an indexer that finds nothing to import is settled
/// with, and what says whether an unchanged output may be skipped.
#[derive(Debug, Clone, PartialEq)]
pub struct ScipEnrichJob {
    pub languages: Vec<String>,
    pub ast_generation: i64,
    pub scip_generation: i64,
    pub input_digests: crate::scip::freshness::InputDigests,
}

/// `ScipEnrichJob::input_digests` for the graph `prism` holds. Empty when they
/// cannot be read, which costs a record or a skipped import, never a run.
fn scip_input_digests(prism: &CodeIndex) -> crate::scip::freshness::InputDigests {
    prism
        .backend()
        .and_then(|b| b.scip_inputs().ok())
        .map(|inputs| crate::scip::freshness::input_digests(&inputs))
        .unwrap_or_default()
}

/// Starts SCIP enrichment as its own background task on `drain_rt`. The
/// one code path behind both triggers -- a just-finished full reindex and
/// the R3.3.4a staleness check -- so they can never drift apart.
/// `Task::spawn_blocking` dispatches via the ambient
/// `tokio::task::spawn_blocking`, which needs a runtime context on the
/// coordinator's (plain OS) thread -- `drain_rt.enter()` scopes that
/// context to just this call, matching `try_start_full_reindex`'s
/// identical need.
///
/// `on_started` runs once this job holds the enrich lock, just before the
/// indexers run. It is the attempt's stamp: a skip for a busy lock never runs
/// it, so a busy lock does not count as an attempt.
fn spawn_scip_enrich(
    drain_rt: &tokio::runtime::Runtime,
    daemon_token: &CancellationToken,
    on_started: impl FnOnce() + Send + 'static,
    cb: Arc<FullReindexCallback>,
    root: PathBuf,
    job: ScipEnrichJob,
    submitter: coordinator_port::WriteSubmitter,
) -> Task<()> {
    let _guard = drain_rt.enter();
    Task::spawn_blocking(daemon_token, "scip-enrich", move |token| {
        // `[scip] disable`: the languages to enrich are the detected ones
        // minus the disabled ones, decided here for both triggers.
        let detected: std::collections::HashSet<String> = job.languages.iter().cloned().collect();
        let enabled = crate::scip_switch::enabled_languages(&root, &detected);
        if enabled.is_empty() {
            eprintln!(
                "[daemon] SCIP enrichment: every detected language ({}) is disabled by \
                 [scip] disable; nothing to run",
                job.languages.join(", ")
            );
            return;
        }
        let job = ScipEnrichJob {
            languages: job
                .languages
                .into_iter()
                .filter(|lang| enabled.contains(lang))
                .collect(),
            ..job
        };
        // One enrichment per project at a time, whoever started it: the
        // detached `scip-enrich` child and a foreground `index --no-embed`
        // hold the same lock. The loser has already logged why it skipped.
        let Some(_enriching) = begin_enrichment_job(
            || crate::scip::try_begin_enrichment(&root, "daemon"),
            on_started,
        ) else {
            return;
        };
        cb(root, job, token, submitter);
    })
}

/// Build hash of the binary at `binary`, as a fresh subprocess of it reports
/// via the hidden `print-build-hash` subcommand: trimmed stdout, or `None` if
/// the spawn failed or it exited non-zero. `None` means "couldn't check,"
/// not "confirmed stale" -- callers must never treat it as a mismatch.
///
/// This is the only way to learn what is *installed*: `crate::build_hash()`
/// is a compile-time constant baked into whichever process is asking, which
/// is exactly wrong when that process is the out-of-date one -- an
/// `infigraph-mcp` started before an install judging a daemon spawned after
/// it (#135), or a daemon judging itself after a rebuild (#134).
///
/// Test-only escape hatch: when `INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE`
/// is set, reads that file directly instead of spawning a subprocess.
/// `std::env::current_exe()` inside a `cargo test` binary resolves to the
/// test harness, not the real `infigraph` binary, so tests that exercise
/// these paths in-process have no other way to simulate a mismatch;
/// `print-build-hash`'s own handling of this same env var is covered
/// separately (`crates/infigraph-cli/tests/print_build_hash.rs`).
pub fn installed_build_hash_of(binary: &std::path::Path) -> Option<String> {
    if let Ok(path) = std::env::var("INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE") {
        return std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string());
    }
    let output = std::process::Command::new(binary)
        .arg("print-build-hash")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What one probe of the installed binary found, with the stamp of the file it
/// was taken from.
type ProbedBuild = (std::path::PathBuf, std::time::SystemTime, u64, String);

/// How long a failed probe of an unchanged binary is not repeated.
const FAILED_PROBE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// What the probe has learned: the build it read, and the stamp it last
/// failed on, with when.
struct ProbeCache {
    found: Option<ProbedBuild>,
    failed: Option<(
        std::path::PathBuf,
        std::time::SystemTime,
        u64,
        std::time::Instant,
    )>,
}

impl ProbeCache {
    const fn new() -> Self {
        ProbeCache {
            found: None,
            failed: None,
        }
    }
}

/// `probe(cli)`, remembered while `cli`'s (mtime, length) stays as it was. A
/// probe that fails -- the file mid-install, an unsigned binary killed at
/// start -- is `None` and is not taken as an answer: the next call asks again,
/// except that an unchanged file is not asked again for
/// [`FAILED_PROBE_RETRY`], so a broken install costs one subprocess per period
/// and not one per tool call. A different stamp (the install finished) is
/// probed at once.
fn probe_if_changed(
    cache: &std::sync::Mutex<ProbeCache>,
    cli: &std::path::Path,
    probe: &dyn Fn(&std::path::Path) -> Option<String>,
    now: std::time::Instant,
) -> Option<String> {
    let meta = std::fs::metadata(cli).ok()?;
    let (mtime, len) = (meta.modified().ok()?, meta.len());
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((path, at, size, hash)) = guard.found.as_ref() {
            if path == cli && *at == mtime && *size == len {
                return Some(hash.clone());
            }
        }
        if let Some((path, at, size, when)) = guard.failed.as_ref() {
            if path == cli
                && *at == mtime
                && *size == len
                && now.saturating_duration_since(*when) < FAILED_PROBE_RETRY
            {
                return None;
            }
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    match probe(cli).filter(|h| !h.is_empty()) {
        Some(hash) => {
            guard.found = Some((cli.to_path_buf(), mtime, len, hash.clone()));
            guard.failed = None;
            Some(hash)
        }
        None => {
            guard.failed = Some((cli.to_path_buf(), mtime, len, now));
            None
        }
    }
}

/// Build hash of the infigraph install this process's binary sits in: the
/// `infigraph` CLI beside `current_exe()` (`resolve_cli_binary_sibling_of`,
/// the only supported way to ask for the sibling; `infigraph` and
/// `infigraph-mcp` are installed together, so the CLI's hash stands for both).
/// A stat per call; the subprocess runs on first use and after the file
/// changes. `None`: could not check, never "stale". With
/// `INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE` set nothing is remembered, so a
/// test can change the answer.
pub fn installed_build_hash() -> Option<String> {
    static CACHE: std::sync::Mutex<ProbeCache> = std::sync::Mutex::new(ProbeCache::new());
    let cli = lifecycle::resolve_cli_binary_sibling_of(&std::env::current_exe().ok()?).ok()?;
    if std::env::var_os("INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE").is_some() {
        return installed_build_hash_of(&cli);
    }
    probe_if_changed(
        &CACHE,
        &cli,
        &installed_build_hash_of,
        std::time::Instant::now(),
    )
}

/// Warn, once per binary path per process, when the `infigraph` CLI this
/// process is about to spawn reports a different build than this process
/// itself (#141). Mixed builds are how a graph gets written on one lbug
/// storage version and read on another (#140): a `cargo test` binary next
/// to a stale `<target-dir>/debug/infigraph`, or an `infigraph-mcp` that
/// outlived an install. A silent mismatch used to surface only as "No
/// results across repos"; this names both hashes and the path up front.
/// Never refuses -- an undeterminable hash, or a genuinely mixed install,
/// is the caller's decision (`prune_stale_daemon` judges the daemon side).
pub fn warn_if_cli_build_differs(cli: &std::path::Path) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static CHECKED: OnceLock<Mutex<HashSet<std::path::PathBuf>>> = OnceLock::new();
    let first_time = CHECKED
        .get_or_init(Default::default)
        .lock()
        .map(|mut seen| seen.insert(cli.to_path_buf()))
        .unwrap_or(false);
    if !first_time {
        return;
    }
    let Some(theirs) = installed_build_hash_of(cli) else {
        return;
    };
    if theirs != crate::build_hash() {
        eprintln!(
            "[build] warning: {} reports build {theirs}, but this process is build {} -- \
             mixed builds index on one lbug storage version and read on another; rebuild or \
             reinstall so every infigraph binary matches (for a test target dir: \
             `cargo build -p infigraph-cli`; see pradeepmouli/infigraph#141)",
            cli.display(),
            crate::build_hash()
        );
    }
}

/// The daemon's own view: what does the binary it was launched from report
/// now? (The binary on disk may have been replaced since this process
/// started -- that is the whole point of the check.)
fn current_on_disk_build_hash() -> Option<String> {
    installed_build_hash_of(&std::env::current_exe().ok()?)
}

/// Callback for in-process SCIP enrichment after a successful daemon full
/// reindex, or when enrichment falls too far behind. It must NOT open an
/// `CodeIndex`/`Database` on the live graph path -- Kuzu only allows safe
/// concurrent access within one process's `Database` object, not across two,
/// even in the same process -- so it writes by submitting a
/// `WriteRequest::ScipImport`, which the coordinator serves on its own handle.
///
/// The loop that invokes this callback does NOT hold `index.lock` around
/// the call -- the callback is responsible for acquiring it itself, scoped
/// narrowly around whichever part of its own work actually touches the
/// graph. Holding it for the callback's entire duration (as an earlier
/// version of this design did) blocks every other daemon write for
/// however long any graph-independent work inside the callback takes --
/// e.g. running external SCIP indexer binaries, which can take minutes on
/// a real repo.
/// The `CancellationToken` is this callback's own child token (from the
/// `Task::spawn_blocking` it runs inside) -- a cooperative-cancellation
/// checkpoint for whatever synchronous, potentially long-running work the
/// callback does (e.g. `run_scip_indexers`' between-indexer-launch check).
///
/// It receives the project root, not the daemon's `CodeIndex`: enrichment
/// runs external indexers for minutes and submits its import as a request,
/// so it never needs the graph -- and holding the prism for that long kept
/// its `Database` alive past `poison_watch_db`, which is how a reopen came to
/// open a second `Database` on the same file (#166).
pub type FullReindexCallback = dyn Fn(PathBuf, ScipEnrichJob, CancellationToken, coordinator_port::WriteSubmitter)
    + Send
    + Sync;

/// Caller-supplied handle on doc-watching, which lives in `infigraph-docs`,
/// a crate this one does not depend on. The coordinator dispatches
/// `Control { role: Docs, .. }` to it and asks it whether the loop is live
/// for `Status`; the owner of that loop (today: `cmd_daemon`) decides what
/// start/stop mean for it. `Err(msg)` is the reply the client gets.
pub trait DocsHandle: Send + Sync {
    fn control(&self, action: WatchAction) -> std::result::Result<(), String>;
    fn is_running(&self) -> bool;
    /// Whether a doc reindex is running right now: work in flight, which
    /// defers the idle exit (#203).
    fn is_busy(&self) -> bool;
    /// Index this project's documents for `WriteRequest::IndexDocs`. Called
    /// on a background task, never the coordinator thread, and blocks until
    /// done. `Err(msg)` is the reply the client gets. Required, with no
    /// default: a handle that forgot it would silently refuse every
    /// `index-docs`.
    fn index_docs(
        &self,
        full: bool,
    ) -> std::result::Result<crate::daemon_protocol::DocIndexStats, String>;
    /// Index and drop the documents named by `WriteRequest::IndexDocPaths`,
    /// with the same calling rules as [`DocsHandle::index_docs`]. Returns
    /// how many documents it wrote or removed. Required, for the same reason.
    fn index_doc_paths(
        &self,
        upserts: &[String],
        removals: &[String],
        whole: bool,
    ) -> std::result::Result<usize, String>;
    /// Called once, when the coordinator has its port: the handle through
    /// which the daemon's own document watcher submits `IndexDocPaths` to
    /// this coordinator, the way a client would. A handle with no watcher of
    /// its own ignores it.
    fn bind_submitter(
        &self,
        _submitter: coordinator_port::WriteSubmitter,
        _cancel: CancellationToken,
    ) {
    }
    /// Record and forget entry acknowledgements for
    /// `WriteRequest::AckDocEntries`, with the same calling rules as
    /// [`DocsHandle::index_docs`]. Returns `(stored, dropped)`. Required, for
    /// the same reason.
    fn ack_docs(
        &self,
        acks: &[crate::daemon_protocol::DocAck],
        drop: &[String],
    ) -> std::result::Result<(usize, usize), String>;
}

/// The reply to `IndexDocs` and `AckDocEntries` from a coordinator started
/// without a docs handle: every in-process watcher, which serves no socket writes anyway.
pub const NO_DOCS_INDEXER: &str =
    "this daemon does not index documents: it was not started by `infigraph daemon`";

/// Whether a path should be treated as gone: nothing exists there any more,
/// or (unix) what is there is not what `original` identified. For the
/// watched root, the second case is what leaks daemons (#136): a test's
/// `TempDir` is removed while the daemon is still writing into `.infigraph/`
/// (health beacon, logs, a reindex reacting to the deletions themselves),
/// every one of those writes goes through `create_dir_all`, and the root is
/// resurrected under the same path -- so an `exists()` check keeps passing
/// and the daemon watches a directory nobody owns, forever (415 such roots
/// and a dozen daemons were found on one dev machine). Comparing against
/// the identity captured at startup catches the resurrected root; on
/// platforms with no identity it degrades to `exists()`.
fn path_is_gone(root: &Path, original: Option<PathIdentity>) -> bool {
    if crate::project::known_missing(root) {
        return true;
    }
    match (original, path_identity(root)) {
        (Some(started_on), Some(now)) => started_on != now,
        _ => false,
    }
}

/// The daemon's write coordinator: reaps and schedules index-shaped work
/// (drains, full reindexes, SCIP enrichment), serves `.request` files, and
/// owns the code-watch producer `Task<()>`'s lifecycle.
///
/// Filesystem watching itself is NOT done here -- it runs in
/// `producer::run_producer` on `CodeWatch`'s own runtime, feeding the same
/// `queue` this loop drains. That separation is the point: a
/// `Control { role: Code, action: Stop }` request stops the producer
/// while this loop keeps running and keeps serving writes.
///
/// `docs_control` lets a caller that owns a doc-watch loop (the CLI daemon)
/// have `Control { role: Docs, .. }` requests dispatched to it; `None`
/// answers those requests with an error instead.
/// Markers that make a directory a *project* rather than a place projects
/// live. Deliberately broader than "has a `.git` directory", which would be
/// wrong twice over: a git worktree's `.git` is a FILE, not a directory (this
/// repo's own `scratchpad/wt-*` worktrees are indexed), and a subdirectory of
/// a repo has no `.git` at all yet is a perfectly ordinary root to index
/// (`crates/infigraph-mcp` here has its own graph).
fn looks_like_a_project(dir: &Path) -> bool {
    // An already-indexed directory counts as a project when identifying
    // CHILDREN -- someone chose to index it. It must NOT count for the root
    // under test: `init()` creates `.infigraph/graph` before `index()` runs,
    // so a root that failed this check once would pass it forever after.
    // That is not hypothetical -- it let a test index 33,683 files across 57
    // sibling repositories, the exact outcome the check exists to prevent.
    has_project_marker(dir) || crate::place::code_store_present(dir)
}

/// The durable markers only: a VCS root in any form, or a build manifest.
/// Deliberately excludes "has already been indexed" -- see above.
fn has_project_marker(dir: &Path) -> bool {
    // A VCS marker in any form -- `.git` may be a directory (clone) or a file
    // (worktree, submodule).
    for vcs in [".git", ".hg", ".svn", ".jj"] {
        if dir.join(vcs).exists() {
            return true;
        }
    }
    for manifest in [
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "setup.py",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "composer.json",
        "Gemfile",
        "mix.exs",
        "CMakeLists.txt",
    ] {
        if dir.join(manifest).is_file() {
            return true;
        }
    }
    false
}

/// Set to bypass [`ensure_watchable_root`] for a root that really is meant to
/// be watched as one project despite containing several.
pub const ALLOW_CONTAINER_ROOT_ENV: &str = "INFIGRAPH_ALLOW_CONTAINER_ROOT";

/// Refuse to watch a directory that is a *container of projects* rather than a
/// project.
///
/// A stale MCP instance was found on this machine rooted at
/// `~/GitHub.nosync` -- 57 sibling repositories -- where it would treat the
/// whole tree as a single project: one graph spanning everything, every
/// repo's `node_modules` and `target` reachable, and each repo's own
/// `.gitignore` out of scope because the root is above all of them.
///
/// The check is deliberately NOT "does this have a `.git` directory". That
/// test rejects worktrees (whose `.git` is a file) and repo subdirectories
/// (which have none), both of which are indexed here today. What actually
/// went wrong is narrower and is what this tests for: the root is not itself
/// a project, yet several of its immediate children are.
///
/// One child is allowed: a directory holding a single project is an ordinary
/// way to lay out a checkout, and refusing it would be surprising.
pub fn ensure_watchable_root(root: &Path) -> Result<()> {
    // Before the marker check and the container override: `$HOME` is not a
    // container of projects side by side, a dotfiles repo gives it a marker,
    // and its `.infigraph/` is the global store every project shares. A
    // daemon rooted there once parsed 230,498 files into it (#207).
    if crate::project::is_global_store_root(root) {
        anyhow::bail!(
            "refusing to watch {} -- it is your home directory, whose .infigraph/ is the global \
             store every project shares. Point the watcher at a project.",
            root.display(),
        );
    }
    if std::env::var_os(ALLOW_CONTAINER_ROOT_ENV).is_some() || has_project_marker(root) {
        return Ok(());
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(()); // unreadable is someone else's error to report
    };
    let mut children: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| looks_like_a_project(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if children.len() < 2 {
        return Ok(());
    }
    children.sort();
    let shown: Vec<&str> = children.iter().take(3).map(|s| s.as_str()).collect();
    anyhow::bail!(
        "refusing to watch {} -- it is not a project itself, but {} of its subdirectories are \
         ({}{}). Watching it would index them all into one graph, with each project's own \
         ignore rules out of scope. Point the watcher at a project, or set {}=1 if this really \
         is meant to be one project.",
        root.display(),
        children.len(),
        shown.join(", "),
        if children.len() > 3 { ", ..." } else { "" },
        ALLOW_CONTAINER_ROOT_ENV,
    )
}

/// A read-only view of the coordinator's *current* `CodeIndex`, shared with
/// the daemon's read service.
///
/// `Option` because the coordinator opens its prism lazily and drops it
/// again on `poison_watch_db`; the read service must cope with both.
pub type PrismBeacon = Arc<Mutex<Option<Arc<CodeIndex>>>>;

/// The watch session's shared `CodeIndex`, together with the beacon that
/// publishes it to the read service.
///
/// A newtype rather than a bare `Option<Arc<Infigraph>>` so that publishing
/// cannot be forgotten. The prism is opened lazily by `watch_db` and dropped
/// by `poison_watch_db` -- after a full reindex swaps the graph file, for
/// instance -- and a read service that captured the handle it saw at startup
/// would keep serving a replaced `Database`. That is the second-handle
/// failure `tests/read_service.rs` pins, and it is silent: stale or empty
/// rows, no error. Every mutation here goes through `set`/`clear`, which
/// update the beacon in the same breath.
pub(crate) struct HeldPrism {
    held: Option<Arc<CodeIndex>>,
    beacon: PrismBeacon,
    /// The store `clear` let go of, for as long as anything else holds it.
    /// `GraphStore` rather than `CodeIndex` because the store owns the
    /// `Database` and is shared on its own (`CodeIndex::graph_store`).
    retired: Option<std::sync::Weak<crate::graph::GraphStore>>,
    /// The graph file `held` was opened on -- see [`HeldPrism::graph_replaced`].
    graph_identity: Option<PathIdentity>,
    /// Whether other coordinators of this process hold the same store: see
    /// [`HeldPrism::on_shared_store`].
    store_wide: bool,
}

/// How long `watch_db` waits for a released graph handle to be dropped by
/// its last other holder before giving up for this attempt.
const RETIRED_STORE_WAIT: Duration = Duration::from_secs(30);

impl HeldPrism {
    pub(crate) fn new() -> Self {
        Self {
            held: None,
            beacon: Arc::new(Mutex::new(None)),
            retired: None,
            graph_identity: None,
            store_wide: false,
        }
    }

    /// The handle of a coordinator whose graph other coordinators of this
    /// process hold too, each for its own worktree. Letting go of it for
    /// cause ([`HeldPrism::clear`]) then tells the others to let go as well.
    pub(crate) fn on_shared_store() -> Self {
        Self {
            store_wide: true,
            ..Self::new()
        }
    }

    /// A handle the read service resolves per request.
    pub(crate) fn beacon(&self) -> PrismBeacon {
        self.beacon.clone()
    }

    pub(crate) fn current(&self) -> Option<Arc<CodeIndex>> {
        self.held.clone()
    }

    pub(crate) fn as_ref(&self) -> Option<&Arc<CodeIndex>> {
        self.held.as_ref()
    }

    pub(crate) fn is_none(&self) -> bool {
        self.held.is_none()
    }

    pub(crate) fn set(&mut self, prism: Arc<CodeIndex>, graph_path: &Path) {
        self.graph_identity = path_identity(graph_path);
        self.held = Some(Arc::clone(&prism));
        *self.beacon.lock().unwrap_or_else(|e| e.into_inner()) = Some(prism);
    }

    pub(crate) fn clear(&mut self) {
        // Beacon first, so the last `Arc` still drops inside
        // `poison_watch_db`'s `write_phase` breadcrumb (#132) rather than on
        // whichever read-service thread happened to hold the final clone.
        *self.beacon.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.retired = self
            .held
            .as_ref()
            .and_then(|p| p.graph_store())
            .map(|store| {
                // The other coordinators hold this same store. Without the
                // mark they would keep it open, and the wait below, which is
                // for the store to close, would never end.
                if self.store_wide {
                    store.retire();
                }
                Arc::downgrade(&store)
            });
        self.held = None;
        self.graph_identity = None;
    }

    /// Let go of the handle with nothing wrong with it, to free what it
    /// holds while idle. Unlike [`HeldPrism::clear`], the next open may get
    /// the very same store back, if another coordinator still holds it, and
    /// does not wait for it to close.
    pub(crate) fn release(&mut self) {
        *self.beacon.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.held = None;
        self.graph_identity = None;
    }

    /// Whether another holder of this handle's store marked it as one to
    /// let go of ([`crate::graph::GraphStore::retire`]).
    pub(crate) fn store_retired(&self) -> bool {
        self.held
            .as_ref()
            .and_then(|p| p.graph_store())
            .is_some_and(|store| store.is_retired())
    }

    /// Whether the graph file this prism was opened on has since been
    /// deleted or replaced (#165). The handle then serves, and writes into,
    /// an unlinked file nobody else can see, and pins its disk space: the
    /// sittir daemon held ~11GB of deleted `graph` and `graph.shadow` open
    /// through its ENOSPC stall. lbug checkpoints in place, so a changed
    /// identity only ever means another process swapped the file.
    pub(crate) fn graph_replaced(&self, graph_path: &Path) -> bool {
        self.held.is_some() && path_is_gone(graph_path, self.graph_identity)
    }

    /// Wait until no one still holds the store `clear` released, so that
    /// opening a new one cannot put two `Database`s on one file in this
    /// process (#149, #166). A reader mid-request or a background task can
    /// hold a clone past `poison_watch_db`; after a full-reindex swap the old
    /// handle still addresses its WAL by the *live* path.
    ///
    /// Waits rather than refuses: holders are normally brief (a read), and a
    /// refusal in `finish_full_reindex` would roll back a good rebuild. Counts
    /// holders through the `Weak` without upgrading it, so this never becomes
    /// the last owner and closes the `Database` here by accident.
    /// [`HeldPrism::wait_for_retired_store`] as an open waits: for a graph
    /// this coordinator has to itself, up to [`RETIRED_STORE_WAIT`], since
    /// whoever still holds the store is a read about to finish. For a graph
    /// other coordinators hold too, not at all. They let go at their own
    /// next tick or task, which this loop thread cannot hurry, and it has
    /// requests of its own to answer meanwhile. The open is refused
    /// ([`crate::graph::shared::HeldRetired`]) and asked for again.
    fn wait_for_released_store(&mut self) -> Result<()> {
        if !self.store_wide {
            return self.wait_for_retired_store(RETIRED_STORE_WAIT);
        }
        match &self.retired {
            Some(retired) if std::sync::Weak::strong_count(retired) > 0 => {
                Err(anyhow::Error::new(crate::graph::shared::HeldRetired {
                    graph: PathBuf::new(),
                }))
            }
            _ => {
                self.retired = None;
                Ok(())
            }
        }
    }

    fn wait_for_retired_store(&mut self, budget: Duration) -> Result<()> {
        let Some(retired) = &self.retired else {
            return Ok(());
        };
        let start = std::time::Instant::now();
        while std::sync::Weak::strong_count(retired) > 0 {
            if start.elapsed() >= budget {
                anyhow::bail!(
                    "the previously released graph handle is still held by {} other owner(s) \
                     after {}s -- not opening a second Database on the same file (#166)",
                    std::sync::Weak::strong_count(retired),
                    budget.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.retired = None;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_write_coordinator<MR, F>(
    root: &Path,
    make_registry: MR,
    debounce_ms: u64,
    stop_rx: mpsc::Receiver<()>,
    on_event: impl Fn(WatchEvent) + Send + Sync + 'static,
    periodic_secs: u64,
    on_periodic: Option<F>,
    serve_requests: bool,
    on_full_reindex: Option<Arc<FullReindexCallback>>,
    daemon_token: &CancellationToken,
    docs_control: Option<Arc<dyn DocsHandle>>,
    // Serves `Store::Docs` reads. `None` leaves the daemon graph-only, and a
    // document read then gets an explicit refusal rather than silently
    // opening `docs.kuzu` in the client. Supplied by the caller because
    // `infigraph-docs` depends on this crate, not the reverse.
    docs_reads: Option<read_service::DocReadSources>,
) -> Result<()>
where
    MR: Fn() -> Result<crate::lang::LanguageRegistry> + Send + 'static,
    F: Fn(&crate::IndexResult) + Send + 'static,
{
    // Some watch backends (e.g. FSEvents on macOS) deliver absolute,
    // symlink-resolved event paths regardless of how `root` was specified.
    // If `root` is relative, or traverses a symlink (macOS temp dirs live
    // under /var, itself a symlink to /private/var), `path.strip_prefix(root)`
    // below silently fails for every event and all changes are dropped.
    let root = &root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    // Before anything else: a root that is really a folder of repositories
    // must not become one graph. Checked here rather than at each caller --
    // `watch_project`, `watch_project_auto_resolve` and the daemon all funnel
    // through this function, and guarding call sites individually is how a
    // guard ends up covering three of four of them.
    ensure_watchable_root(root)?;
    // A coordinator is the one writer of a graph it has to itself. A daemon
    // says so for its whole process (`place::this_process_serves_one_root`)
    // and gets the checkout's own graph; a watcher started inside a process
    // that opens a shared graph would be a second writer of other worktrees'
    // graph, each believing it is alone.
    let place = crate::place::StorePlace::of(root);
    // A graph other coordinators of this process write too. Whatever would
    // replace the file is left alone for one: see each use.
    let shared = place.is_shared();
    if shared && !crate::place::process_hosts_roots() {
        anyhow::bail!(
            "{} keeps its graph with the other worktrees of its repository \
             ([graph] shared_worktrees), and only the repository's daemon watches such a \
             worktree: a watcher in this process would be a second writer of the others' \
             graph. Run `infigraph index` in the worktree to bring it up to date",
            root.display()
        );
    }

    // Bound here, before the language-registry build below, which costs
    // seconds in a debug build. The CLI takes `watch.lock` -- every
    // caller's "daemon is ready" signal -- well before this function is
    // even entered, so anything slower than this leaves a window where the
    // daemon looks ready but answers no reads. The store is resolved per
    // request, so binding does not need it to exist yet.
    let mut held_prism = if shared {
        HeldPrism::on_shared_store()
    } else {
        HeldPrism::new()
    };
    // #149's idle-WAL fold, on its own interval rather than every tick.
    let mut last_idle_checkpoint = std::time::Instant::now();

    // The read service: bound here, alongside the write coordinator, and
    // torn down when this function returns (`ReadService` shuts down on
    // drop, so every early return is covered).
    //
    // It resolves the store per request through the beacon rather than
    // capturing one, because `held_prism` is opened lazily and dropped again
    // on `poison_watch_db`. It shares nothing else with the write pipeline:
    // no `index.lock`, no work queue, no place on this loop.
    //
    // A bind failure is logged, not fatal. The daemon's write duties are
    // independent of it, and killing the daemon here would stop writes too;
    // a client that cannot reach the service gets an explicit "no daemon
    // read service is listening" from `RemoteExec` rather than a silent
    // wrong answer.
    // Only a daemon serves reads. `run_write_coordinator` also drives plain
    // in-process watching (`watch_project`, serve_requests=false), which is
    // not a daemon: it must not bind this project's read endpoint -- a real
    // daemon may already own it -- and must not hold the graph open, or an
    // ordinary local `infigraph index` is locked out for the watcher's
    // whole lifetime.
    //
    // Bound through `bind_read_service` so the tick below can bind it again
    // when its socket file is removed (#187).
    // #38: who still needs this daemon. Owned here, not by the service, so a
    // #187 rebind keeps counting into the same place.
    let liveness = liveness::Liveness::of_coordinator();
    // The process stops counting this coordinator's clients when it returns,
    // whoever still holds the record.
    struct Returned(Arc<liveness::Liveness>);
    impl Drop for Returned {
        fn drop(&mut self) {
            self.0.coordinator_returned();
        }
    }
    let _returned = Returned(liveness.clone());
    let idle = daemon_idle_settings(root);
    // #155: what `Status` reads, and the channel `Control` reaches this loop
    // through. Owned here, like `liveness`, so a #187 rebind keeps it.
    let (port, port_rx) =
        coordinator_port::CoordinatorPort::new(idle.grace_secs, idle.check_secs.max(1));
    if serve_requests {
        // A daemon is running again: the last one's idle exit is history.
        idle_exit::clear(root);
    }
    if let Some(docs) = &docs_control {
        port.state.set_role(
            WatchRole::Docs,
            crate::daemon::read_protocol::RoleState::Starting,
        );
        // The document watcher submits its index runs to this coordinator
        // like any client, so a docs run and a code run share one door.
        docs.bind_submitter(
            coordinator_port::WriteSubmitter::new(port.clone()),
            daemon_token.clone(),
        );
    }
    let mut bind_read_service: Box<dyn FnMut() -> Option<read_service::ReadService>> =
        if !serve_requests {
            Box::new(|| None)
        } else {
            let beacon = held_prism.beacon();
            let source: read_service::StoreSource = Arc::new(move || {
                beacon
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .and_then(|prism| prism.graph_store())
            });
            // Collect endpoints abandoned by daemons that died without
            // cleaning up (#162). Neither `ReadEndpoint::unlink` nor
            // `cmd_kill`'s sweep reaches a root nobody registered, so those
            // sockets otherwise accumulate forever. The age floor keeps this
            // from racing a peer daemon that has just bound its own endpoint
            // and not yet reached `accept`.
            const ORPHAN_SOCKET_AGE: std::time::Duration =
                std::time::Duration::from_secs(6 * 60 * 60);
            let swept = read_endpoint::sweep_orphaned_endpoints(ORPHAN_SOCKET_AGE);
            if swept > 0 {
                eprintln!("[read] swept {swept} read endpoint(s) left by daemons that are gone");
            }
            // #204: write sidecars whose client died before this daemon read them.
            let swept = crate::scratch::sweep_older_than(
                &root.join(".infigraph").join(writes::SIDECAR_DIR),
                SIDECAR_STALE_AFTER,
                &["json", "arrow"],
            );
            if swept > 0 {
                eprintln!("[daemon] swept {swept} write sidecar(s) left by clients that are gone");
            }

            let root = root.to_path_buf();
            let liveness = liveness.clone();
            let port = port.clone();
            Box::new(move || {
                match read_service::ReadService::start_serving(
                    &root,
                    source.clone(),
                    docs_reads.clone(),
                    READ_SERVICE_WORKERS,
                    liveness.clone(),
                    Some(port.clone()),
                ) {
                    Ok(svc) => Some(svc),
                    Err(e) => {
                        eprintln!(
                            "[read] could not bind the read service for {}: {e:#}",
                            root.display()
                        );
                        None
                    }
                }
            })
        };
    let mut read_service = bind_read_service();

    // Build the registry ONCE for the whole watch session (#58): it serves
    // both file-extension filtering here and every `watch_db` open below
    // via `CodeIndex::open_shared`. It used to be built twice serially
    // (filter + first drain's open), which alone consumed ~5s in debug
    // builds and pushed the daemon's first request reply past callers'
    // timeouts. The full-reindex side-path build keeps its own fresh
    // `make_registry()` call -- a rebuild takes far longer than a registry
    // build, so sharing buys nothing there.
    let shared_registry: Arc<crate::lang::LanguageRegistry> = Arc::new(make_registry()?);

    // Open the graph now rather than on the first write.
    //
    // `watch_db` is lazy by design: when the daemon only served writes,
    // holding no `Database` until there was work to do was free. Now that
    // reads route through this process, "the daemon holds the graph" has to
    // be true from startup -- otherwise a freshly started daemon on an
    // already-indexed repo refuses every read until something happens to
    // trigger a write. Best-effort: a failure here (no graph yet, or another
    // process still holding it) is not fatal, and the loop's existing
    // `reopen_backoff` path retries on demand exactly as before.
    if serve_requests {
        if let Err(e) = watch_db(root, &shared_registry, &mut held_prism) {
            eprintln!("[read] graph not open at daemon start (will retry on demand): {e:#}");
        }
    }

    let mut changes_since_periodic: usize = 0;
    let mut last_periodic = std::time::Instant::now();
    /// How often the watcher re-checks pending dirty marks against the
    /// filesystem. Only reads a small log, and only acts when a marked path
    /// has vanished, so it is cheap to run often; the cost of running it
    /// rarely is a stale-results banner that stays up until the next watcher
    /// restart.
    const DIRTY_SWEEP_INTERVAL: Duration = Duration::from_secs(300);
    let mut last_dirty_sweep = std::time::Instant::now();

    // Shared DB connection for the watch session — see `watch_db`'s doc
    // comment for the platform split (held open on non-Windows, reopened
    // per call on Windows).
    // Paces reopen attempts after `watch_db` fails (typically: the graph is
    // locked by another process) -- see `backoff::ReopenBackoff`.
    let mut reopen_backoff = ReopenBackoff::new();
    // Paces idle folds that did not happen (#166). Separate from
    // `reopen_backoff` and deliberately surviving a reopen: a fold that
    // cannot succeed would otherwise run again on every fresh handle, and
    // sittir logged ~1,600 of them two seconds apart.
    let mut fold_backoff = ReopenBackoff::new();
    // The last reason a fold was skipped, so an unchanged reason is logged
    // once rather than once per attempt.
    let mut last_fold_skip: Option<String> = None;
    // What the graph weighed at the last growth sample, and whether a fold
    // was attempted since -- see `growth_note` (#166).
    let live_graph = crate::place::graph_of(root);
    let mut growth_sample = (
        std::time::Instant::now(),
        crate::graph::store_util::graph_family_bytes(&live_graph),
    );
    let mut folded_since_sample = false;

    // Accumulates index-shaped work from every producer (the code-watch
    // task, the periodic mark below, ad-hoc daemon-protocol requests) so
    // it's drained as one combined execution per tick instead of each
    // producer racing its own stale plan against the others -- see
    // docs/superpowers/specs/2026-08-03-daemon-index-work-queue-design.md.
    //
    // `Arc<Mutex<_>>` because it is the ONLY state the code-watch task and
    // this loop share -- no Kuzu connection, no `held_prism`, no drain
    // bookkeeping crosses that boundary -- and because the drain itself runs
    // on a background task while producers keep filling it under the mutex.
    let queue = Arc::new(Mutex::new(IndexWorkQueue::new()));
    // The checkout's own: faults, the dirty set, the stop sentinel, logs.
    let infigraph_dir = root.join(".infigraph");
    // The graph's: for a root that shares nothing, the same directory; for a
    // worktree whose graph is shared, the repository's (`place`). The
    // recovery sentinel, the size and compaction baselines and the graph's
    // lock are found here.
    let store_dir = place.dir().to_path_buf();
    // #183: the live graph file, for the compaction escalation check below.
    // Derived once rather than per tick, since the check runs every
    // `COORDINATOR_TICK`.
    let graph_path = place.graph();

    // R3.3.5's dirty-set recovery now runs inside `run_producer` (once per
    // producer start), not here -- it is watch-side recovery, and keeping a
    // second copy on this side would double-enqueue every recovered path
    // the moment both halves run against the same queue.

    // Code-watching runs as its own cancellable task feeding `queue`, so a
    // `Control { role: Code, .. }` request can stop and restart it
    // without this loop noticing. Its registry is the same one built above:
    // building a second would cost seconds in debug builds (#58).
    let on_event_shared: Arc<dyn Fn(WatchEvent) + Send + Sync> = Arc::new(on_event);
    let mut code_watch = CodeWatch::new(
        daemon_token,
        producer::ProducerConfig {
            root: root.to_path_buf(),
            registry: Arc::clone(&shared_registry),
            debounce_ms,
            // Callers with a periodic pass keep that pass's cadence for the
            // ignore-matcher rebuild, exactly as this loop used to do
            // inline. Callers without one (the daemon: `periodic_secs == 0`)
            // used to never rebuild it at all; a 5-minute floor gives them
            // mid-session `.gitignore` edits without a restart.
            ignore_rebuild_secs: if periodic_secs > 0 {
                periodic_secs
            } else {
                crate::ignore_rules::MATCHER_REBUILD_SECS
            },
        },
        Arc::clone(&queue),
        Arc::clone(&on_event_shared),
    )?;
    // Honor the persisted enable/disable policy on every start of this
    // loop (fresh daemon, crash-restart, `daemon-restart`) -- not just when
    // spawning a new daemon. Without this gate, `watch disable` stops a
    // *live* daemon's code-watching but a restart silently resumes it,
    // since the policy previously only gated whether a daemon got spawned
    // at all, never what an already-running one does once it's up.
    if config::watch_enabled_at(root, "watch") {
        code_watch.start();
    }

    // Drains run here instead of inline so a large one (a whole-project
    // reindex can take minutes) doesn't stop this loop from accepting
    // fsevents, periodic ticks and further requests for its whole duration.
    // One worker is enough -- `drain_in_flight` allows at most one drain at
    // a time, and the drain itself is a `spawn_blocking` task.
    // Timers on: the shutdown bounds its wait for a started docs write with
    // `tokio::time::timeout`.
    let drain_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("infigraph-drain")
        .enable_time()
        .build()?;
    let mut drain_in_flight: Option<InFlightDrain> = None;
    // See the recovery marker's handling for a graph worktrees share.
    let mut scanned_after_recovery = false;
    // When this coordinator last gave the index lock back after a drain.
    let mut drain_reaped_at: Option<std::time::Instant> = None;
    let mut full_reindex_in_flight: Option<PendingFullReindex> = None;
    let mut scip_in_flight: Option<Task<()>> = None;
    // A `WriteRequest::ScipImport` (client-submitted, or the daemon's own
    // `on_full_reindex` callback submitting one after `run_scip_indexers`
    // produces a `.scip` file) running in the background via
    // `try_start_scip_import`, reaped by `finish_scip_import` below.
    // Independent of `scip_in_flight` above -- that one tracks the OLD
    // direct-callback SCIP-enrichment path's own background task, not this
    // request-driven import.
    let mut scip_import_in_flight: Option<PendingScipImport> = None;
    // When the last SCIP import landed and its embeddings are not yet
    // reconciled (see `SCIP_EMBED_SETTLE`).
    let mut scip_embeddings_pending_since: Option<std::time::Instant> = None;
    // What drains wrote and no embeddings update has covered yet, and how long
    // it waits for the next drain (see `embed_settle`).
    let mut pending_embeddings = embed_settle::PendingEmbeddings::default();
    let embed_settle = embed_settle::Settle::from_settings();
    // A `WriteRequest::IndexDocs` running on `docs_control` (docs opt-in),
    // reaped by `finish_docs_write` below.
    let mut docs_write_in_flight: Option<PendingDocsWrite> = None;
    // #204: every write that has arrived and not yet started, in order.
    let mut deferred: std::collections::VecDeque<(
        crate::daemon_protocol::WriteRequest,
        coordinator_port::WriteReply,
    )> = std::collections::VecDeque::new();
    // The first tick sweeps: a pre-#204 client may be waiting already.
    let mut last_legacy_sweep = std::time::Instant::now() - LEGACY_SWEEP_INTERVAL;
    // #183: when the per-table compaction drift was last sampled. `None`
    // until the first sample, so the first idle tick measures immediately
    // rather than waiting out a full interval.
    let mut last_compaction_sample: Option<std::time::Instant> = None;
    // Symbol ids written under an older scheme (`graph::id_scheme`): when the
    // held graph was last checked, and whether a rebuild was asked for. Asked
    // once per daemon lifetime, so a rebuild that somehow leaves the graph
    // outdated cannot loop; the degraded mode stays visible if it does.
    let mut last_ids_check: Option<std::time::Instant> = None;
    let mut ids_rebuild_requested = false;
    // Resolved once, like `scip_settings` below: enabling compaction takes a
    // daemon restart, which is how every other daemon-lifetime setting
    // behaves. The thresholds it consults are re-read per call, because those
    // are the numbers an operator tunes while watching a graph misbehave.
    let compaction_enabled = crate::graph::Graph::resolve_or_default(
        crate::graph::RawGraph::default(),
        crate::settings_file::ConfigScope::of_infigraph_dir(Some(&infigraph_dir)),
    )
    .compaction
    .0;

    let sentinel = root.join(".infigraph").join("watch.stop");

    // Set by a `Control { role: Daemon, action: Stop|Restart }` request, which
    // the loop takes at its bottom and leaves on at once (#155).
    // Deliberately NOT derived from `daemon_token.is_cancelled()`:
    // `daemon_token` is the root of the *background-work* cancellation
    // hierarchy, and a caller is entitled to hand this loop an
    // already-cancelled one to mean "run, but let nothing you spawn survive"
    // -- reading it as a loop-exit signal would make that caller's very first
    // tick a shutdown.
    let mut shutdown_requested = false;

    let build_hash_check_interval = build_hash_check_interval();
    let mut last_build_hash_check = std::time::Instant::now();

    // R3.3.4a: automatic SCIP re-enrichment. Read once here, like the
    // build-hash interval above -- a settings change takes a daemon
    // restart, which is how every other daemon setting behaves.
    let scip_settings = scip_settings(root);
    let scip_staleness_threshold = scip_settings.index_staleness_threshold;
    let scip_staleness_check_interval =
        Duration::from_secs(scip_settings.index_staleness_check_secs);
    let scip_start_grace = Duration::from_secs(scip_settings.start_grace_secs);
    let coordinator_started = std::time::Instant::now();
    let mut last_scip_staleness_check = std::time::Instant::now();
    // The AST generation at which the last enrichment attempt (either
    // trigger) started -- see `scip_enrichment_due` for why it gates retries.
    // Shared with the job the staleness trigger spawns, which records it once
    // it has actually started (`spawn_scip_enrich`): a busy enrich lock is not
    // an attempt.
    let last_scip_attempt_ast_generation: Arc<std::sync::Mutex<Option<i64>>> =
        Arc::new(std::sync::Mutex::new(None));

    // Which directory this daemon started on, not just whether *a* directory
    // exists at that path -- see `path_is_gone`.
    let root_identity = path_identity(root);
    let mut self_watch = crate::watchdog::SelfWatch::new("watch");
    let cache_idle = crate::idle_cache::idle_timeout();
    let mut quiet_release = crate::heap::QuietRelease::default();
    let mut last_cache_check = std::time::Instant::now();
    let mut reindex_gate = reindex_gate::ReindexGate::machine();
    let mut job_gate = job_gate::JobGate::machine();
    let mut restart_for: Option<String> = None;

    let idle_grace = Duration::from_secs(idle.grace_secs);
    let idle_check = Duration::from_secs(idle.check_secs.max(1));
    let mut last_idle_check = std::time::Instant::now();

    // Published at the bottom of every iteration and after every control
    // request; until the first, `Status` reports the port's `Starting`.
    let mut policy = read_policy(root);
    // Test-only: park the loop so tests can observe a busy coordinator.
    // Resolved once, like `build_hash_check_interval`'s test hook.
    let stall_file = std::env::var_os("INFIGRAPH_TEST_COORDINATOR_STALL_FILE").map(PathBuf::from);
    // Work that defers the idle exit and that `Status` reports, stated once:
    // the idle check and the published state must never disagree on it.
    macro_rules! work_in_flight {
        () => {
            drain_in_flight.is_some()
                || full_reindex_in_flight.is_some()
                || scip_in_flight.is_some()
                || scip_import_in_flight.is_some()
                || docs_write_in_flight.is_some()
                || docs_control.as_ref().is_some_and(|d| d.is_busy())
                || !deferred.is_empty()
                || job_gate.is_waiting()
                || port.in_flight() > 0
        };
    }

    loop {
        if let Some(stall) = &stall_file {
            while stall.exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if stop_rx.try_recv().is_ok() {
            eprintln!("[watch] stop channel signaled -- shutting down");
            break;
        }

        if sentinel.exists() {
            let _ = std::fs::remove_file(&sentinel);
            eprintln!("[watch] watch.stop sentinel found -- shutting down");
            break;
        }

        // Self-terminate once the watched root is gone (`rm -rf`'d project,
        // a test's tempdir, a removed worktree that skipped `worktree
        // teardown`) -- including a root that was deleted and then recreated
        // at the same path, which `exists()` alone cannot see (#136). No
        // dedicated poll timer needed for this -- the loop
        // already ticks every `COORDINATOR_TICK`, so this check rides that
        // existing cadence for free. Without it, a daemon whose target
        // directory disappeared keeps running forever: `prune_stale_holder`
        // only reaps a *dead* holder, and this process is very much alive,
        // just watching nothing. `infigraph gc --global` sweeps the
        // registry for the same condition as a backstop for a daemon that's
        // wedged and never reaches this check.
        if path_is_gone(root, root_identity) {
            eprintln!(
                "[watch] {} no longer exists (or was deleted and recreated) -- shutting down",
                root.display()
            );
            break;
        }

        // #38: nobody holds a lease and nothing has touched this daemon for
        // its grace -- leave through the same clean shutdown as a vanished
        // root. Never mid-write: in-flight work defers the exit.
        if serve_requests && last_idle_check.elapsed() >= idle_check {
            last_idle_check = std::time::Instant::now();
            let work_in_flight = work_in_flight!();
            let idle_for = liveness.idle_for(liveness::now_secs());
            if liveness::idle_exit_due(idle_for, idle_grace, work_in_flight) {
                let idle_secs = idle_for.map(|d| d.as_secs()).unwrap_or(0);
                eprintln!(
                    "[watch] idle for {}s with no lease on {} -- shutting down",
                    idle_secs,
                    root.display()
                );
                // So "no watcher running" afterwards says why (it left on
                // purpose), until the next daemon clears it.
                idle_exit::record(root, idle_secs);
                break;
            }
        }

        // Rebind the read service if its socket file was removed (#187):
        // macOS reaps `/tmp` entries older than about three days, after which
        // this process kept its fd, `watch.lock` and every sign of health
        // while no client could connect -- for five days, on two projects,
        // before anyone noticed. The old service is dropped (and its accept
        // thread joined) *before* binding again: dropping a listener unlinks
        // its path by name, which would otherwise delete the new socket.
        // Rebinding rather than exiting keeps this daemon watching; exiting
        // is the fallback, leaving the next request to start a fresh one.
        if read_service
            .as_ref()
            .is_some_and(|svc| !svc.socket_intact())
        {
            eprintln!("[read] the read endpoint's socket file was removed -- rebinding it");
            drop(read_service.take());
            read_service = bind_read_service();
            if read_service.is_none() {
                eprintln!(
                    "[read] could not rebind the read endpoint -- shutting down so the next \
                     request starts a fresh daemon"
                );
                break;
            }
        }

        // Let go of a graph file that was deleted or replaced under the held
        // handle (#165), so the next open reaches the file actually on disk
        // and the unlinked one's space is freed. Only between tasks: each
        // in-flight one holds its own clone of the handle, and `watch_db`
        // waits for those to drop before reopening. A reopen that cannot
        // happen latches an `OpenFailed` fault for a rebuild to act on.
        if drain_in_flight.is_none()
            && full_reindex_in_flight.is_none()
            && scip_import_in_flight.is_none()
            && held_prism.graph_replaced(&graph_path)
        {
            eprintln!(
                "[watch] {} was deleted or replaced under the open graph handle -- releasing it \
                 so the next write reopens the file on disk",
                graph_path.display()
            );
            poison_watch_db(&mut held_prism);
        }
        // Another worktree's coordinator found the graph handle they both
        // hold unfit to write through again, and is waiting for it to close.
        // Between tasks for the same reason as above.
        if drain_in_flight.is_none()
            && full_reindex_in_flight.is_none()
            && scip_import_in_flight.is_none()
            && held_prism.store_retired()
        {
            eprintln!(
                "[watch] another worktree's coordinator retired the graph handle this one \
                 shares -- releasing it; the next read or write reopens the graph"
            );
            poison_watch_db(&mut held_prism);
        }

        // Self-terminate if the on-disk binary has changed since this
        // process started (#134) -- prune_stale_daemon already handles
        // this correctly for a daemon someone is actively trying to
        // (re)start, but a long-idle project's daemon never gets that
        // lazy check triggered. This rides its own coarse interval rather
        // than every COORDINATOR_TICK, since it spawns a real subprocess.
        if last_build_hash_check.elapsed() >= build_hash_check_interval {
            last_build_hash_check = std::time::Instant::now();
            match current_on_disk_build_hash() {
                Some(current) if current != crate::build_hash() => {
                    eprintln!(
                        "[watch] running build {} but the current binary on disk is {} -- \
                         shutting down so the next request starts a fresh daemon",
                        crate::build_hash(),
                        current
                    );
                    break;
                }
                Some(_) => {}
                None => {
                    eprintln!(
                        "[watch] build-hash self-check couldn't run this interval, will retry"
                    );
                }
            }
        }

        // R5.2 (#19): the daemon watches its own resident memory, open file
        // descriptors and threads. Over a soft ceiling it drops what can be
        // rebuilt -- the HNSW cache, and the graph handle when nothing is
        // using it, which frees lbug's buffer pool; the next request reopens
        // it. Over a hard ceiling it leaves through the same clean shutdown
        // as the build-hash check above, but only once no drain, full
        // reindex or SCIP task is in flight: a write is never cut off, and
        // the next request starts a fresh daemon.
        let idle = drain_in_flight.is_none()
            && full_reindex_in_flight.is_none()
            && scip_in_flight.is_none()
            && scip_import_in_flight.is_none();
        match self_watch.check(std::time::Instant::now()) {
            crate::watchdog::Action::DropCaches => {
                crate::search::service::drop_cache();
                crate::embed::invalidate_caches();
                if idle && shared {
                    // Every coordinator of this process watches the same
                    // memory and gets here on its own; the file closes with
                    // the last of them. Nothing is wrong with the handle, so
                    // nobody is told to drop it and nobody waits for it.
                    held_prism.release();
                } else if idle {
                    poison_watch_db(&mut held_prism);
                }
            }
            crate::watchdog::Action::Restart(why) => restart_for = Some(why),
            crate::watchdog::Action::None => {}
        }
        // In-process watchers share their host's caches, but have no client
        // lease book. Only a daemon can apply the last-client rule; the MCP
        // host maintains its own caches between tool calls.
        if serve_requests && last_cache_check.elapsed() >= Duration::from_secs(1) {
            // A gap this long is work done on this thread: an embeddings update.
            let held_up = last_cache_check.elapsed() >= Duration::from_secs(2);
            last_cache_check = std::time::Instant::now();
            let released = search::maintain_caches(&liveness, cache_idle);
            if released > 0 {
                eprintln!("[cache] released {released} idle search/vector caches");
            }
            // A drain, a rebuild or an import that ran past this tick, or the
            // caches just dropped, leave freed heap behind.
            if !idle || held_up || released > 0 {
                quiet_release.worked(liveness::now_secs());
            }
            if quiet_release.due(
                liveness.last_activity(),
                !idle || liveness.reads_in_flight(),
                liveness::now_secs(),
            ) {
                crate::heap::release_freed();
            }
        }
        if idle {
            if let Some(why) = &restart_for {
                eprintln!(
                    "[watch] watchdog: {why} -- shutting down so the next request starts a \
                     fresh daemon"
                );
                break;
            }
        }

        // Shared drain step, in two halves: reap whatever finished since the
        // last tick (here), then schedule the next one (at the end of the
        // tick). The drain itself combines everything every producer
        // (periodic mark, ad-hoc requests, and the code-watch task's batch
        // flushes and removals) contributed into ONE execution -- the fix for the
        // coalescing bug (see
        // docs/superpowers/specs/2026-08-03-daemon-index-work-queue-design.md).
        // Same lock, same role string, same cross-process contract the
        // batch-flush block used to acquire on its own; only *where* the
        // execution runs changed.
        //
        // Reaping runs first in the tick, before anything else that wants
        // `index.lock`: the task hands the guard back rather than dropping
        // it (so these downstream steps still run under it, exactly as they
        // did when the drain was inline), which means the lock stays held
        // until this block runs. Anything here that blocked on it first
        // would be waiting on itself.
        if drain_in_flight
            .as_ref()
            .is_some_and(|d| d.handle.is_finished())
        {
            let InFlightDrain {
                handle,
                prism,
                removed_in_drain,
                _slot: job_slot,
            } = drain_in_flight.take().expect("checked is_some just above");
            drain_reaped_at = Some(std::time::Instant::now());
            let (guard, finish) = finish_drain(&infigraph_dir, drain_rt.block_on(handle));
            match finish {
                DrainFinish::Completed(outcome) => {
                    fault::clear(&infigraph_dir, None);
                    // Removals are counted here rather than off a raw
                    // fsevent (as they were before the producer split, when
                    // this loop owned the watcher): `add_watch_removal`
                    // writes into the same `queue` this drain came from, so
                    // what the drain actually removed is a strictly better
                    // signal than what an fsevent claimed -- and it is the
                    // only one still visible from this side of the split.
                    // Without it a removals-only session could never trip
                    // the periodic whole-project pass below.
                    changes_since_periodic += outcome.extractions.len() + removed_in_drain.len();
                    // Their embeddings are updated once drains settle (below).
                    // Removals count: a drain that only removed files has
                    // vectors to prune.
                    pending_embeddings.add(
                        outcome
                            .extractions
                            .iter()
                            .map(|e| e.file.clone())
                            .chain(outcome.removals.iter().cloned())
                            .chain(removed_in_drain.iter().cloned()),
                        std::time::Instant::now(),
                    );

                    // R3.3.5: only extractions that actually made it into
                    // `outcome` were confirmed written (a per-file read/parse
                    // failure inside `extract_paths` silently drops that file
                    // rather than failing the whole drain -- see its own doc
                    // comment -- so it correctly stays dirty here for a later
                    // retry instead of being cleared alongside its batch).
                    let mut cleared: Vec<String> =
                        outcome.extractions.iter().map(|e| e.file.clone()).collect();
                    cleared.extend(outcome.unchanged.iter().cloned());
                    cleared.extend(removed_in_drain);
                    if !cleared.is_empty() {
                        if let Err(e) = crate::dirty::clear_dirty(&infigraph_dir, &cleared) {
                            eprintln!("[watch] failed to clear dirty set: {e}");
                        }
                    }
                    if let Some(ref cb) = on_periodic {
                        if !outcome.extractions.is_empty() {
                            cb(&crate::IndexResult {
                                total_files: outcome.extractions.len(),
                                indexed_files: outcome.extractions.len(),
                                extractions: outcome.extractions.clone(),
                                resolve_stats: outcome.resolve_stats.clone(),
                                skipped_errors: Vec::new(),
                            });
                        }
                    }
                    // One lent handle for the batch. A handler whose write failed says so, and
                    // the rest of the batch is not handed a store we now suspect: it is dropped
                    // and reopened as a failed drain's is. The embeddings update waiting on
                    // this drain opens a store of its own when it is due.
                    let held = crate::watch::HeldStore::new(Arc::clone(&prism));
                    let mut handler_failed = false;
                    for extraction in &outcome.extractions {
                        let cross = has_cross_file_calls(&prism, &extraction.file);
                        let abs_path = root.join(&extraction.file);
                        on_event_shared(WatchEvent {
                            kind: WatchEventKind::Modified,
                            path: abs_path,
                            has_cross_file_calls: cross,
                            held: Some(held.clone()),
                        });
                        if held.take_failed() {
                            handler_failed = true;
                            break;
                        }
                    }
                    drop(held);
                    if handler_failed {
                        poison_watch_db(&mut held_prism);
                    }
                }
                // A preflight declined this write before it reached the
                // graph, so the handle it would have used is untouched.
                // Dropping it here is what turned "your project is too
                // large to write to" into "your project cannot be read at
                // all" -- only a *successful* drain restores the handle,
                // and the guard that refused this one guarantees none is
                // coming (#161). `finish_drain` already logged and replied.
                DrainFinish::Refused => {}
                // `finish_drain` already logged and replied to the waiters.
                DrainFinish::Failed => poison_watch_db(&mut held_prism),
            }
            drop(guard);
            drop(job_slot);
        }

        // The embeddings of what drains wrote, once they have settled. This
        // loop thread is the only writer of `embeddings.bin` (clients ask it
        // through `UpdateEmbeddings`), so the update needs no lock of its own,
        // and `index.lock` was released above: holding it here only kept every
        // other writer waiting. Between a drain's reap and the next one's
        // start, so an update never competes with a drain; not during a full
        // reindex, which ends by reconciling every symbol of the graph it
        // swaps in.
        if drain_in_flight.is_none()
            && full_reindex_in_flight.is_none()
            && pending_embeddings.due(embed_settle, std::time::Instant::now())
        {
            if let reindex_gate::Admission::Go(_slot) = job_gate.admit(
                root,
                job_gate::Job::Embeddings,
                false,
                std::time::Instant::now(),
            ) {
                update_settled_embeddings(
                    root,
                    &shared_registry,
                    &mut held_prism,
                    &mut reopen_backoff,
                    &mut pending_embeddings,
                );
            }
        }

        // Reap a finished full-reindex build the same way the regular drain
        // above is reaped: pull the handle, run the fast held-touching finish
        // step on this thread, then (only on full success) schedule SCIP
        // enrichment as its own background task -- never inside the same task,
        // so a `--full` reindex still returns to the client as soon as the
        // rebuild lands, not after SCIP also finishes.
        if full_reindex_in_flight
            .as_ref()
            .is_some_and(|f| f.task.is_finished())
        {
            let PendingFullReindex {
                task,
                replies,
                _slot: reindex_slot,
                in_place,
            } = full_reindex_in_flight
                .take()
                .expect("checked is_some just above");
            let (guard, scheduled_languages) = finish_full_reindex(
                root,
                replies,
                &shared_registry,
                &mut held_prism,
                drain_rt.block_on(task.join()),
            );
            drop(guard);
            if in_place && scheduled_languages.is_none() {
                // The view was emptied and the refill did not finish. There
                // is no old graph to fall back on, as there is for a build
                // aside, so the rows come back the way a watcher that just
                // started brings a graph up to date: every file the view
                // lacks, or holds in another version, is written.
                queue.lock().unwrap().mark_whole_project();
            }
            // The swap is done: another daemon may rebuild now.
            drop(reindex_slot);

            if let Some(languages) = scheduled_languages {
                // The swap reconciled every symbol's embeddings.
                pending_embeddings.clear();
                // The swapped-in graph has fresh counters, so the staleness
                // trigger's retry gate from the old graph is meaningless --
                // whether or not enrichment gets spawned below. Left in
                // place it would suppress the trigger on the new graph
                // until its counter climbed past the old one's.
                *last_scip_attempt_ast_generation.lock().unwrap() = None;
                if scip_in_flight.is_some() {
                    // A previous full reindex's SCIP task is still running --
                    // don't overwrite its tracked handle (we'd lose the ability to
                    // reap/log it) or run two enrichment passes concurrently
                    // against the same connection. This round's enrichment is
                    // simply skipped; the graph itself is still correct (just not
                    // freshly re-enriched) and the next full reindex tries again.
                    eprintln!(
                        "[daemon] a previous SCIP-enrichment task is still running; skipping \
                         enrichment for this reindex (detected languages: {})",
                        languages.join(", ")
                    );
                } else if !crate::scip_switch::scip_enabled(root) {
                    // `[scip] enabled = false`: nothing implicit starts.
                    eprintln!(
                        "[daemon] SCIP enrichment is off ([scip] enabled); skipping it for \
                         this reindex"
                    );
                } else if let (Some(cb), Some(prism)) =
                    (on_full_reindex.clone(), held_prism.current())
                {
                    // `finish_full_reindex` only hands back languages on a
                    // successful swap+reopen, so `prism` is the new graph
                    // and this is its generation.
                    let ast_generation = prism
                        .backend()
                        .and_then(|b| b.current_ast_generation().ok())
                        .unwrap_or(0);
                    // A freshly rebuilt graph reads 0 here, which can never
                    // match a recorded value -- so the #184 content check
                    // always re-imports after a rebuild, with no special
                    // case for it.
                    let scip_generation = prism
                        .backend()
                        .and_then(|b| b.current_scip_generation().ok())
                        .unwrap_or(0);
                    *last_scip_attempt_ast_generation.lock().unwrap() = Some(ast_generation);
                    scip_in_flight = Some(spawn_scip_enrich(
                        &drain_rt,
                        daemon_token,
                        || {},
                        cb,
                        root.to_path_buf(),
                        ScipEnrichJob {
                            languages,
                            ast_generation,
                            scip_generation,
                            input_digests: scip_input_digests(&prism),
                        },
                        coordinator_port::WriteSubmitter::new(port.clone()),
                    ));
                }
            }
        }

        // Reap a finished SCIP-enrichment task. Nobody is waiting on a reply for
        // this one -- it isn't client-requested -- so this only needs to log a
        // panic and free the slot.
        if scip_in_flight.as_ref().is_some_and(|s| s.is_finished()) {
            let task = scip_in_flight.take().expect("checked is_some just above");
            if let Err(join_err) = drain_rt.block_on(task.join()) {
                eprintln!("[watch] scip-enrich task panicked: {join_err}");
            }
        }

        // R3.3.4a: re-run SCIP enrichment on the daemon's own initiative once
        // the graph's AST generation has drifted `scip_staleness_threshold`
        // past its SCIP generation. Until this existed, enrichment only ever
        // ran after a full reindex (the `periodic_secs` branch below is dead
        // for every caller, and marks an AST rescan anyway, not SCIP). Rides
        // its own coarse interval like the build-hash check: the comparison
        // is two cheap reads, but what it can start (external indexer runs,
        // a multi-minute import) is not. Only when nothing else is in
        // flight and the queue is empty -- enrichment is heavy, and
        // starting it into an edit storm just makes it stale again before
        // it lands. Same guard set the post-full-reindex trigger has for
        // `scip_in_flight` (never two enrichments against one connection).
        if serve_requests
            && on_full_reindex.is_some()
            && scip_staleness_threshold > 0
            && coordinator_started.elapsed() >= scip_start_grace
            && last_scip_staleness_check.elapsed() >= scip_staleness_check_interval
        {
            last_scip_staleness_check = std::time::Instant::now();
            let idle = drain_in_flight.is_none()
                && full_reindex_in_flight.is_none()
                && scip_in_flight.is_none()
                && scip_import_in_flight.is_none()
                && queue.lock().unwrap().is_empty();
            if idle && reopen_backoff.should_attempt() {
                // `watch_db` rather than `held_prism` alone: a daemon that
                // has served no writes yet holds nothing open, and the
                // graph can be stale from before this process started.
                match watch_db(root, &shared_registry, &mut held_prism) {
                    Ok(prism) => {
                        reopen_backoff.succeeded(root);
                        // Off means the staleness check finds nothing due, so
                        // it neither starts enrichment nor logs about it.
                        let due = prism
                            .backend()
                            .filter(|_| crate::scip_switch::scip_enabled(root))
                            .and_then(|backend| {
                                let ast = backend.current_ast_generation();
                                let scip = backend.current_scip_generation();
                                match (ast, scip) {
                                    (Ok(ast), Ok(scip)) => {
                                        let last =
                                            *last_scip_attempt_ast_generation.lock().unwrap();
                                        if scip_enrichment_due(
                                            ast,
                                            scip,
                                            last,
                                            scip_staleness_threshold,
                                        ) {
                                            let languages = backend.scip_inputs().map(|inputs| {
                                                let behind =
                                                    crate::scip::freshness::behind(root, &inputs);
                                                if !inputs.is_empty() && behind.languages.is_empty()
                                                {
                                                    // Recorded like an attempt: the next look,
                                                    // and the next such line, wait for another
                                                    // threshold of writes.
                                                    *last_scip_attempt_ast_generation
                                                        .lock()
                                                        .unwrap() = Some(ast);
                                                    eprintln!(
                                                        "[daemon] SCIP enrichment is {} AST \
                                                         generations behind (threshold {}), but no \
                                                         indexer's files changed; nothing to re-run",
                                                        ast - scip,
                                                        scip_staleness_threshold,
                                                    );
                                                }
                                                behind.languages
                                            });
                                            Some((ast, scip, false, languages))
                                        } else if revision_replay_due(
                                            ast,
                                            last,
                                            scip_staleness_threshold,
                                        ) {
                                            match backend.distinct_languages() {
                                                Ok(detected) => {
                                                    let detected: std::collections::HashSet<
                                                        String,
                                                    > = detected.into_iter().collect();
                                                    let languages = revision_replay_languages(
                                                        root, scip, &detected,
                                                    );
                                                    (!languages.is_empty())
                                                        .then(|| (ast, scip, true, Ok(languages)))
                                                }
                                                Err(e) => {
                                                    eprintln!(
                                                        "[daemon] SCIP revision replay couldn't \
                                                         list the graph's languages: {e}"
                                                    );
                                                    None
                                                }
                                            }
                                        } else {
                                            None
                                        }
                                    }
                                    (Err(e), _) | (_, Err(e)) => {
                                        eprintln!(
                                            "[daemon] SCIP staleness check couldn't read the \
                                         generation counters: {e}"
                                        );
                                        None
                                    }
                                }
                            });
                        match due {
                            Some((ast, scip, replay, Ok(languages))) if !languages.is_empty() => {
                                if replay {
                                    eprintln!(
                                        "[daemon] SCIP import ledger is behind revision {} for \
                                         {} -- replaying the enrichment",
                                        crate::scip::SCIP_IMPORT_REVISION,
                                        languages.join(", ")
                                    );
                                } else {
                                    eprintln!(
                                        "[daemon] SCIP enrichment is {} AST generations behind \
                                         (threshold {}) -- re-enriching {}",
                                        ast - scip,
                                        scip_staleness_threshold,
                                        languages.join(", ")
                                    );
                                }
                                // Recorded once the job holds the enrich lock,
                                // not here: a busy lock is not an attempt.
                                let stamp = Arc::clone(&last_scip_attempt_ast_generation);
                                let cb = on_full_reindex.clone().expect("checked is_some above");
                                scip_in_flight = Some(spawn_scip_enrich(
                                    &drain_rt,
                                    daemon_token,
                                    move || *stamp.lock().unwrap() = Some(ast),
                                    cb,
                                    root.to_path_buf(),
                                    ScipEnrichJob {
                                        languages,
                                        ast_generation: ast,
                                        scip_generation: scip,
                                        input_digests: scip_input_digests(&prism),
                                    },
                                    coordinator_port::WriteSubmitter::new(port.clone()),
                                ));
                            }
                            // Nothing behind (said above), or an empty graph:
                            // that one leaves the retry gate alone, so a later
                            // populated graph gets its chance.
                            Some((_, _, _, Ok(_))) => {}
                            Some((_, _, _, Err(e))) => {
                                eprintln!(
                                    "[daemon] SCIP staleness check couldn't list the graph's \
                                     languages: {e}"
                                );
                            }
                            None => {}
                        }
                    }
                    Err(e) => log_reopen_failure(root, "watch", &mut reopen_backoff, &e),
                }
            }
        }

        // Reap a finished SCIP import the same way a full-reindex build is
        // reaped: pull the handle, run the fast `held`-touching finish step
        // on this thread (logging, embedding refresh, reply-write), then
        // give the touched files the same `on_event` notification an
        // ordinary drain gives its own extracted files -- otherwise a
        // consumer relying on it (cross-file-dependents awareness) never
        // learns these files changed, since a SCIP import writes directly
        // to the graph rather than through `IndexWorkQueue`/`execute_drain`.
        if scip_import_in_flight
            .as_ref()
            .is_some_and(|p| p.task.is_finished())
        {
            let PendingScipImport {
                task,
                reply,
                indexer_label,
                _slot: job_slot,
            } = scip_import_in_flight
                .take()
                .expect("checked is_some just above");
            let (guard, touched_files) = finish_scip_import(
                reply,
                indexer_label.as_deref(),
                drain_rt.block_on(task.join()),
            );
            drop(guard);
            drop(job_slot);
            if !touched_files.is_empty() {
                scip_embeddings_pending_since = Some(std::time::Instant::now());
            }

            let mut handler_failed = false;
            if let Some(prism) = held_prism.as_ref() {
                let held = crate::watch::HeldStore::new(Arc::clone(prism));
                for file in &touched_files {
                    let cross = has_cross_file_calls(prism, file);
                    on_event_shared(WatchEvent {
                        kind: WatchEventKind::Modified,
                        path: root.join(file),
                        has_cross_file_calls: cross,
                        held: Some(held.clone()),
                    });
                    if held.take_failed() {
                        handler_failed = true;
                        break;
                    }
                }
            }
            if handler_failed {
                // The borrow of `held_prism` above has ended; the reconcile below finds no
                // store and puts itself back to retry once the next one is open.
                poison_watch_db(&mut held_prism);
            }
        }
        // Not while a full reindex is refilling this worktree's view in
        // place: the reconcile drops the vectors of symbols the graph lacks,
        // and for the length of the refill that is most of them.
        if !full_reindex_in_flight
            .as_ref()
            .is_some_and(|rebuild| rebuild.in_place)
            && scip_embeddings_due(
                scip_embeddings_pending_since,
                scip_import_in_flight.is_some(),
            )
        {
            if let reindex_gate::Admission::Go(_slot) = job_gate.admit(
                root,
                job_gate::Job::Embeddings,
                false,
                std::time::Instant::now(),
            ) {
                scip_embeddings_pending_since = None;
                if reconcile_embeddings_after_scip(root, &held_prism) {
                    pending_embeddings.clear();
                } else {
                    // No store open (a failed handler's was just dropped): try again after
                    // the next settle, when the loop has reopened it.
                    scip_embeddings_pending_since = Some(std::time::Instant::now());
                }
            }
        }
        if pending_embeddings.is_empty() && scip_embeddings_pending_since.is_none() {
            job_gate.stopped_waiting(root, job_gate::Job::Embeddings);
        }
        if docs_write_in_flight
            .as_ref()
            .is_some_and(|p| p.task.is_finished())
        {
            let PendingDocsWrite { task, reply, what } = docs_write_in_flight
                .take()
                .expect("checked is_some just above");
            finish_docs_write(reply, what, drain_rt.block_on(task.join()));
        }

        // R3.3.5: sweep dirty marks whose file no longer exists.
        //
        // `watch::producer`'s startup recovery already resolves these, but
        // only once per watcher lifetime, and the periodic pass below cannot
        // help because it is gated on `changes_since_periodic > 0` -- an
        // orphaned mark produces no changes, so a quiet project never trips
        // it. A watcher that stays up for days therefore keeps reporting
        // "results may be stale" for a file that will never drain.
        //
        // Queues removals rather than clearing directly: a vanished file
        // whose rows are still in the graph is *genuine* staleness, and the
        // removal is the work that reconciles it. The drain clears the mark
        // once it has actually run.
        if last_dirty_sweep.elapsed() >= DIRTY_SWEEP_INTERVAL {
            last_dirty_sweep = std::time::Instant::now();
            match crate::dirty::orphaned_dirty(&infigraph_dir, root) {
                Ok(gone) if !gone.is_empty() => {
                    eprintln!(
                        "[watch] sweeping {} dirty mark(s) whose file is gone",
                        gone.len()
                    );
                    let mut q = queue.lock().unwrap();
                    for rel in gone {
                        q.add_watch_removal(rel);
                    }
                }
                Ok(_) => {}
                Err(e) => eprintln!("[watch] dirty sweep failed: {e}"),
            }
        }

        // Periodic SCIP refresh: if changes accumulated and enough time passed
        if periodic_secs > 0
            && changes_since_periodic > 0
            && last_periodic.elapsed() >= Duration::from_secs(periodic_secs)
        {
            if on_periodic.is_some() {
                // Marks the queue rather than indexing directly -- the
                // shared drain step below runs the actual scan/upsert/
                // resolve pass and invokes `on_periodic` with the real
                // `DrainOutcome`, folded into whatever else this tick's
                // other producers also contributed.
                queue.lock().unwrap().mark_whole_project();
                changes_since_periodic = 0;
                last_periodic = std::time::Instant::now();
            } else {
                changes_since_periodic = 0;
                last_periodic = std::time::Instant::now();
            }
        }

        // Serve writes -- daemon-mode only (never from in-process MCP watcher
        // threads, which always pass serve_requests=false). A write arrives on
        // the port (#204) and wakes the `recv_timeout` at the bottom of this
        // loop at once; it is routed here, with everything else deferred.
        if serve_requests {
            // R3.1.4a/c: translate a pending dead-holder-WAL sentinel into a
            // queued FullReindex (or a crash-loop refusal) before routing the
            // deferred writes below, so this same tick starts it rather than
            // waiting a full COORDINATOR_TICK.
            // Not for a graph worktrees share. The rebuild this asks for
            // replaces the file, and with it every other worktree's rows, so
            // the marker is only looked at (asking whether a rebuild is
            // wanted counts attempts and can clear it) and stays for a
            // rebuild that keeps every view. What this coordinator can do
            // for its own worktree it does, once: a graph that was set aside
            // and made again is empty, and a scan of the worktree writes
            // whatever the graph lacks of it.
            let wanted = if !shared {
                crate::recovery::recovery_rebuild_wanted(&store_dir)
            } else {
                if !scanned_after_recovery && crate::recovery::pending_recovery(&store_dir) {
                    scanned_after_recovery = true;
                    eprintln!(
                        "[watch] the graph this worktree shares with its repository's other \
                         worktrees was left behind by a writer that died, which for a graph of \
                         one checkout queues a rebuild. A rebuild of this file from one \
                         worktree would drop the others' rows, so none was queued: this \
                         worktree is scanned, and whatever the graph lacks of it is written"
                    );
                    queue.lock().unwrap().mark_whole_project();
                }
                Ok(false)
            };
            match wanted {
                Ok(true) => {
                    // A faulted graph is unusable until rebuilt: no slot wait.
                    reindex_gate.recovery_is_pending();
                    request_internal_rebuild(&mut deferred, full_reindex_in_flight.is_some())
                }
                Ok(false) => {}
                Err(e) => eprintln!("[watch] recovery-sentinel handling failed: {e}"),
            }

            // #183: scheduled compaction. Deliberately inside `serve_requests`
            // -- only a real daemon submits. An in-process watcher thread
            // dropping a discretionary `FullReindex` would put a rebuild
            // outside the single-writer reasoning this whole design rests on.
            //
            // Escalation runs every tick because it is two file stats on
            // bytes already known. The per-table measurement runs only while
            // idle and at most every `COMPACTION_SAMPLE_INTERVAL`, so the
            // expensive read cannot land at a bad moment by construction.
            if compaction_enabled && !shared {
                let escalate = escalation_due(&store_dir, &graph_path);
                // The same idleness the SCIP staleness probe above computes,
                // including `scip_in_flight` (a distinct task from
                // `scip_import_in_flight`) and an empty queue. Compaction is
                // heavier than enrichment, so it takes the stricter guard,
                // never a looser one.
                let idle = drain_in_flight.is_none()
                    && full_reindex_in_flight.is_none()
                    && scip_in_flight.is_none()
                    && scip_import_in_flight.is_none()
                    && queue.lock().unwrap().is_empty();
                let sample_due = last_compaction_sample
                    .is_none_or(|t| t.elapsed() >= COMPACTION_SAMPLE_INTERVAL);

                // Skipped entirely when escalating: the rebuild is already
                // decided, and measuring would only cost a read to confirm it.
                let drift = if idle && sample_due && !escalate {
                    last_compaction_sample = Some(std::time::Instant::now());
                    // Only measures a graph the daemon already holds open.
                    // Deliberately not `watch_db`, which the SCIP staleness
                    // probe uses to force an open -- opening the graph purely
                    // to decide whether to rebuild it is a worse trade than
                    // waiting for the next sample.
                    held_prism
                        .as_ref()
                        .and_then(|p| p.graph_store())
                        .and_then(|store| {
                            let now = crate::graph::compaction::table_page_stats(
                                &store,
                                crate::graph::compaction::ACCOUNTED_TABLES,
                            )?;
                            let baseline =
                                crate::graph::compaction::read_compaction_baseline(&store_dir);
                            let scope = crate::settings_file::ConfigScope::of_infigraph_dir(Some(
                                &infigraph_dir,
                            ));
                            let cfg = crate::graph::Graph::resolve_or_default(
                                crate::graph::RawGraph::default(),
                                scope,
                            );
                            Some(crate::graph::compaction::compaction_due(
                                &now,
                                &baseline,
                                cfg.compaction_drift_ratio,
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0),
                            ))
                        })
                        .unwrap_or(false)
                } else {
                    false
                };

                if escalate || drift {
                    let projected = crate::graph::store_util::graph_family_bytes(&graph_path);
                    match crate::graph::store_util::check_disk_headroom(&store_dir, projected) {
                        Ok(()) => {
                            eprintln!(
                                "[daemon] compaction: requesting a rebuild ({})",
                                if escalate { "escalated" } else { "drift" }
                            );
                            request_internal_rebuild(
                                &mut deferred,
                                full_reindex_in_flight.is_some(),
                            );
                        }
                        Err(e) => eprintln!("[daemon] compaction: skipped, {e}"),
                    }
                }
            }

            // Ids written by an older infigraph cannot be adopted file by file
            // (`graph::id_scheme`): rebuild the graph whole, through the same
            // queue and slot gate as compaction. Only a graph the daemon
            // already holds open is looked at, and only while nothing else
            // is writing.
            if last_ids_check.is_none_or(|t| t.elapsed() >= IDS_SCHEME_CHECK_INTERVAL)
                && drain_in_flight.is_none()
                && full_reindex_in_flight.is_none()
            {
                last_ids_check = Some(std::time::Instant::now());
                match held_prism
                    .as_ref()
                    .and_then(|p| p.graph_store())
                    .and_then(|store| crate::graph::id_scheme::outdated_in(&store))
                {
                    Some(true) => {
                        crate::degraded::live::set(
                            root,
                            crate::degraded::DegradedMode::IdsOutdated,
                        );
                        if !ids_rebuild_requested && !shared {
                            ids_rebuild_requested = true;
                            eprintln!(
                                "[daemon] ids: the graph's symbol ids predate this infigraph; \
                                 requesting a rebuild"
                            );
                            request_internal_rebuild(&mut deferred, false);
                        }
                    }
                    Some(false) => {
                        crate::degraded::live::clear(root, crate::degraded::IDS_OUTDATED)
                    }
                    None => {}
                }
            }

            if last_legacy_sweep.elapsed() >= LEGACY_SWEEP_INTERVAL {
                last_legacy_sweep = std::time::Instant::now();
                let sweep = refuse_legacy_requests(&infigraph_dir);
                if sweep.refused > 0 {
                    eprintln!(
                        "[daemon] refused {} file-drop request(s) from a pre-#204 client",
                        sweep.refused
                    );
                }
                if sweep.rebuild_wanted && !shared {
                    request_internal_rebuild(&mut deferred, full_reindex_in_flight.is_some());
                }
            }

            // #204: every write waits here until it can start, in arrival
            // order. A write whose client has left is dropped, not started.
            let dropped = drop_gone(&mut deferred);
            if dropped > 0 {
                eprintln!("[daemon] dropped {dropped} write(s): their clients disconnected");
            }
            for (request, reply) in std::mem::take(&mut deferred) {
                let updates_embeddings = matches!(request, WriteRequest::UpdateEmbeddings { .. });
                let request = pending_embeddings.folded_into(request);
                match route_write(
                    root,
                    request,
                    reply,
                    &queue,
                    &shared_registry,
                    &make_registry,
                    &mut held_prism,
                    &mut reopen_backoff,
                    drain_in_flight.is_some(),
                    &mut full_reindex_in_flight,
                    &drain_rt,
                    daemon_token,
                    scip_import_in_flight.is_some(),
                    docs_control.as_ref(),
                    docs_write_in_flight.is_some(),
                    &mut reindex_gate,
                    &mut job_gate,
                ) {
                    Routed::Done => {
                        if updates_embeddings {
                            pending_embeddings.clear();
                        }
                    }
                    Routed::Started(PendingWork::FullReindex(p)) => {
                        full_reindex_in_flight = Some(p);
                        // Any rebuild answers a pending recovery sentinel,
                        // except one that rebuilds no file (a shared graph).
                        let answered = if shared {
                            Ok(())
                        } else {
                            crate::recovery::rebuild_started(&store_dir)
                        };
                        if let Err(e) = answered {
                            eprintln!("[watch] recovery-sentinel handling failed: {e}");
                        }
                    }
                    Routed::Started(PendingWork::ScipImport(p)) => scip_import_in_flight = Some(p),
                    Routed::Started(PendingWork::DocsWrite(p)) => docs_write_in_flight = Some(p),
                    Routed::NotYet(request, reply) => defer_write(&mut deferred, request, reply),
                }
            }
            // A rebuild that was waiting for a slot and whose request is
            // gone (its client left) is no longer waiting.
            if !deferred
                .iter()
                .any(|(r, _)| *r == WriteRequest::FullReindex)
            {
                reindex_gate.stopped_waiting(root);
            }
            if !deferred
                .iter()
                .any(|(r, _)| matches!(r, WriteRequest::ScipImport { .. }))
            {
                job_gate.stopped_waiting(root, job_gate::Job::ScipImport);
            }
        } else if crate::recovery::pending_recovery(&store_dir) {
            // A pending sentinel asks for a full reindex, and only the
            // request-serving branch above can grant it: draining it queues
            // a `FullReindex` that only a daemon routes. Draining it here
            // would clear the sentinel and queue nothing -- strictly worse
            // than not draining, since the signal would be gone.
            //
            // So say so instead of failing silently. A project watched only
            // by an in-process MCP thread otherwise sits with a quarantined
            // graph and no symbols indefinitely, which is exactly how one was
            // found five hours after its graph went away.
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "[watch] {} has a pending recovery (its graph was quarantined and needs a \
                     full reindex), but this watcher does not serve write requests -- run \
                     `infigraph daemon` in that directory, or `infigraph rebuild`, or it \
                     will stay empty",
                    root.display()
                );
            }
        }

        // Schedule: only when nothing's in flight, so at most one drain runs
        // at a time and this loop never waits on its own background task's
        // `index.lock`.
        let (queued, awaited) = {
            let q = queue.lock().unwrap();
            (!q.is_empty(), q.has_waiters())
        };
        if !queued {
            job_gate.stopped_waiting(root, job_gate::Job::Drain);
        }
        // The machine-wide cap is asked last, before any lock is taken: while
        // it says wait, the queue keeps collecting and this loop keeps
        // serving, so what waited is one drain when its turn comes.
        // On a graph worktrees share, the lock a drain gave back stays free
        // for one tick. The other coordinators ask for it once a tick and do
        // not wait, so a worktree with edits arriving steadily, taking the
        // lock again in the pass that released it, would keep them out for
        // as long as the edits last.
        let yields_turn =
            shared && drain_reaped_at.is_some_and(|at| at.elapsed() < COORDINATOR_TICK);
        let admitted = if queued
            && drain_in_flight.is_none()
            && full_reindex_in_flight.is_none()
            && !yields_turn
            && reopen_backoff.should_attempt()
        {
            job_gate.admit(
                root,
                job_gate::Job::Drain,
                awaited,
                std::time::Instant::now(),
            )
        } else {
            reindex_gate::Admission::Wait
        };
        if let reindex_gate::Admission::Go(job_slot) = admitted {
            match begin_index_op(root, "infigraph daemon", index_lock_wait(shared)) {
                Ok(IndexOpOutcome::Acquired(guard)) => {
                    match watch_db(root, &shared_registry, &mut held_prism) {
                        Ok(prism) => {
                            reopen_backoff.succeeded(root);
                            let drained = queue.lock().unwrap().drain();
                            // R3.3.5: captured before `drained` moves into the
                            // task -- `DrainOutcome` only reports successful
                            // extractions, not removals, and a removal's
                            // `backend.remove_file` error is already
                            // swallowed by `execute_drain` itself (best-effort,
                            // matching the rest of that code path), so "was
                            // part of a drain that returned Ok" is the same
                            // confidence level the removal path itself offers.
                            let removed_in_drain: Vec<String> =
                                drained.removals.iter().cloned().collect();
                            let task_prism = Arc::clone(&prism);
                            let handle = drain_rt.spawn_blocking(move || DrainTaskOutput {
                                result: crate::daemon::drain::execute_drain(&task_prism, drained),
                                guard,
                            });
                            drain_in_flight = Some(InFlightDrain {
                                handle,
                                prism,
                                removed_in_drain,
                                _slot: job_slot,
                            });
                        }
                        Err(e) => log_reopen_failure(root, "watch", &mut reopen_backoff, &e),
                    }
                }
                // Another worktree's coordinator has the turn: said once
                // a tick would fill the log for as long as its work takes.
                Ok(IndexOpOutcome::AlreadyRunning(_)) if shared => {}
                Ok(o @ IndexOpOutcome::AlreadyRunning(_)) => {
                    // Queue contents are NOT cleared here -- queue.drain()
                    // only runs inside the Acquired arm above, so whatever
                    // was pending stays queued for the next tick's attempt.
                    eprintln!(
                        "[watch] index operation busy ({}), retrying next tick",
                        o.skip_note().unwrap_or_default()
                    );
                }
                Err(e) => {
                    eprintln!("[watch] index operation busy ({e}), retrying next tick");
                    fault::record_if_fault(&root.join(".infigraph"), &e, fault::FaultClass::of);
                }
            }
        }

        // #149: fold an idle WAL so NEW external readers can open the graph.
        // `checkpoint_if_wal_large` rides `write_lock` and so only fires on
        // the next write, which an idle daemon never performs -- that gap is
        // the whole issue, and it left a 6.6MB WAL blocking every fresh
        // read-only open for ~45 minutes on sittir. Rides this loop's tick
        // like the other periodic checks, but on its own coarse interval:
        // a checkpoint takes the exclusive window, so probing every 200ms
        // would be pure contention. `checkpoint_if_idle` re-checks the WAL's
        // mtime itself, so a busy graph is skipped rather than serialized.
        if idle_fold_probe_due(
            last_idle_checkpoint.elapsed(),
            &fold_backoff,
            scip_import_in_flight.is_some(),
        ) {
            last_idle_checkpoint = std::time::Instant::now();
            let idle_after = Duration::from_secs(crate::graph::store::checkpoint_idle_secs(
                crate::settings_file::ConfigScope::Project(root),
            ));
            // The file is every worktree's. Its other coordinators guard
            // only their own work against a fold, so on a shared graph this
            // one folds in its turn or not at all: with the index lock,
            // asked for without waiting, and let go once the fold is done.
            let turn = shared
                .then(|| begin_index_op(root, "infigraph daemon (idle fold)", Duration::ZERO));
            let has_turn = matches!(&turn, None | Some(Ok(IndexOpOutcome::Acquired(_))));
            let fold = (has_turn && !idle_after.is_zero())
                .then(|| held_prism.as_ref().and_then(|p| p.graph_store()))
                .flatten()
                .map(|store| store.checkpoint_if_idle(idle_after));
            drop(turn);
            folded_since_sample |= matches!(
                fold,
                Some(
                    crate::graph::store::IdleFold::Folded
                        | crate::graph::store::IdleFold::NotFolded(_)
                )
            );
            let settled = settle_idle_fold(fold, &mut fold_backoff, &mut last_fold_skip);
            if let Some(line) = settled.log {
                eprintln!("{line}");
            }
            if settled.reopen {
                // A handle that must not fold again: reopen, exactly as a
                // failed drain does. Closing it still runs lbug's
                // checkpoint-on-close, which its Rust `SystemConfig` (0.20.4)
                // has no switch for -- the exposure the drain path already
                // carries, under the same breadcrumb.
                poison_watch_db(&mut held_prism);
            }
        }

        if growth_sample.0.elapsed() >= GROWTH_SAMPLE_EVERY {
            let now = crate::graph::store_util::graph_family_bytes(&live_graph);
            let active: Vec<&str> = [
                (drain_in_flight.is_some(), "drain"),
                (full_reindex_in_flight.is_some(), "full reindex"),
                (scip_import_in_flight.is_some(), "SCIP import"),
                (scip_in_flight.is_some(), "SCIP enrichment"),
                (folded_since_sample, "idle fold"),
            ]
            .into_iter()
            .filter_map(|(on, what)| on.then_some(what))
            .collect();
            if let Some(line) =
                growth_note(growth_sample.1, now, growth_sample.0.elapsed(), &active)
            {
                eprintln!("{line}");
            }
            growth_sample = (std::time::Instant::now(), now);
            folded_since_sample = false;
        }

        port.state.set_work_in_flight(work_in_flight!());
        publish_roles(&port.state, &code_watch, docs_control.as_ref(), policy);

        // #155: wait on the control channel instead of sleeping, so a control
        // request wakes the loop at once. Everything queued is served now.
        let mut next = port_rx.recv_timeout(COORDINATOR_TICK).ok();
        while let Some(msg) = next.take() {
            match msg {
                // #204: routed on the next iteration, with everything else
                // that is waiting to start.
                coordinator_port::PortMsg::Write { request, reply } => {
                    defer_write(&mut deferred, request, reply);
                }
                coordinator_port::PortMsg::Control(coordinator_port::ControlMsg {
                    request,
                    reply,
                }) => {
                    let outcome = apply_watch_control(
                        request.role,
                        request.action,
                        &mut code_watch,
                        docs_control.as_ref(),
                    );
                    let daemon_stop = is_daemon_stop(request.role, request.action, &outcome);
                    if matches!(request.action, WatchAction::Enable | WatchAction::Disable) {
                        policy = read_policy(root);
                    }
                    publish_roles(&port.state, &code_watch, docs_control.as_ref(), policy);
                    // Replied before any teardown starts, so the client learns the
                    // stop was accepted.
                    let _ = reply.send(outcome);
                    if daemon_stop {
                        // Two separate signals, deliberately: the token tears down
                        // background work, the flag ends this loop. See
                        // `shutdown_requested`'s declaration.
                        shutdown_requested = true;
                        daemon_token.cancel();
                        break;
                    }
                }
            }
            next = port_rx.try_recv().ok();
        }
        // A control stop ends the loop here, before another iteration can
        // start any new work.
        if shutdown_requested {
            eprintln!("[watch] daemon stop requested over control -- shutting down");
            break;
        }
    }

    // Stop the producer before answering the queue and waiting out the
    // in-flight work below: it shares `queue`, and anything it adds after
    // this point would be enqueued for a drain that is never going to run.
    code_watch.stop();

    // Refuse new requests, and tell every write that has not started that
    // it never will (#204).
    answer_pending_writes(port_rx, &mut deferred, &queue);

    // A drain still running when the loop exits holds `index.lock` and a
    // connection to the graph. Wait it out rather than returning into a
    // process teardown that would drop both mid-write.
    if let Some(in_flight) = drain_in_flight.take() {
        let (guard, _) = finish_drain(&infigraph_dir, drain_rt.block_on(in_flight.handle));
        drop(guard);
    }

    // Same reasoning as the drain cleanup above -- a full reindex or a SCIP
    // task still running when the loop exits holds `index.lock` (and, for
    // the full reindex, a connection to the graph). Wait it out.
    if let Some(in_flight) = full_reindex_in_flight.take() {
        let (guard, _) = finish_full_reindex(
            root,
            in_flight.replies,
            &shared_registry,
            &mut held_prism,
            drain_rt.block_on(in_flight.task.join()),
        );
        drop(guard);
    }
    // Cancel before waiting, not just wait: the callback's indexer runner
    // checks its token between launches, so a shutdown that lands mid-run
    // stops starting further multi-minute indexers instead of finishing
    // the whole set first. Its import wait (`WriteSubmitter::submit`)
    // observes the same token, so an import this loop will no longer serve
    // ends at once instead of holding the join (#138, #204).
    if let Some(in_flight) = scip_in_flight.take() {
        drain_rt.block_on(in_flight.stop());
    }
    // Same reasoning again -- a SCIP import still running when the loop
    // exits also holds `index.lock`. No `on_event_shared` notification pass
    // here (unlike the tick-time reap block above): the process is already
    // tearing down, nothing is left running to act on the notification.
    if let Some(in_flight) = scip_import_in_flight.take() {
        let (guard, touched_files) = finish_scip_import(
            in_flight.reply,
            in_flight.indexer_label.as_deref(),
            drain_rt.block_on(in_flight.task.join()),
        );
        drop(guard);
        if !touched_files.is_empty() {
            scip_embeddings_pending_since = Some(std::time::Instant::now());
        }
    }
    // Imports whose embeddings were still waiting to settle are reconciled
    // now rather than left for the next daemon to find stale.
    if scip_embeddings_pending_since.take().is_some()
        && reconcile_embeddings_after_scip(root, &held_prism)
    {
        pending_embeddings.clear();
    }
    // Likewise the drains whose embeddings had not settled. Only through a
    // store that is already open, and not into a project that is gone.
    if !pending_embeddings.is_empty() && !path_is_gone(root, root_identity) {
        if let Some(backend) = held_prism.as_ref().and_then(|p| p.backend()) {
            run_settled_update(root, backend, &mut pending_embeddings);
        }
    }
    // A docs index that started gets `DOCS_WRITE_STOP_GRACE` to finish and
    // answer its client (#204 D3: started work is never cancelled). It cannot
    // be interrupted, so an unbounded wait made the whole daemon's shutdown
    // (SIGTERM, `daemon-stop`) wait for it: a daemon stuck inside one ignored
    // every stop for minutes and had to be killed with SIGKILL. Past the
    // grace it is left to end with the process, and its client is told so.
    let mut abandoned_docs_write = false;
    if let Some(PendingDocsWrite { task, reply, what }) = docs_write_in_flight.take() {
        // Built inside the runtime: `tokio::time::timeout` registers its timer
        // when it is created, and outside a runtime context that panics.
        // A coordinator on a shared graph does not give up: its process goes
        // on serving other worktrees, so the write would not end with the
        // process, and whoever waits for this worktree to be let go is
        // waiting for exactly this write to stop.
        let joined = drain_rt.block_on(async {
            let join = task.join();
            tokio::pin!(join);
            match tokio::time::timeout(DOCS_WRITE_STOP_GRACE, &mut join).await {
                Ok(joined) => Some(joined),
                Err(_) if shared => {
                    eprintln!(
                        "[daemon] {} {what} is still running {}s after a stop was asked; \
                         waiting for it, because this process goes on serving other worktrees",
                        crate::watch::log_stamp(),
                        DOCS_WRITE_STOP_GRACE.as_secs()
                    );
                    Some(join.await)
                }
                Err(_) => None,
            }
        });
        match joined {
            Some(joined) => finish_docs_write(reply, what, joined),
            None => {
                eprintln!(
                    "[daemon] {} {what} is still running {}s after a stop was asked; not \
                     waiting for it any longer",
                    crate::watch::log_stamp(),
                    DOCS_WRITE_STOP_GRACE.as_secs()
                );
                drop(reply);
                abandoned_docs_write = true;
            }
        }
    }

    // Last, so the joins above have answered their clients: let every
    // connection thread finish writing its reply (a Daemon Stop's above
    // all) before the process exits under it.
    if !port.wait_idle(Duration::from_secs(2)) {
        eprintln!(
            "[daemon] {} connection thread(s) still replying at shutdown",
            port.in_flight()
        );
    }

    // Dropping the runtime would wait for the blocking thread of a docs write
    // that was given up on.
    if abandoned_docs_write {
        drain_rt.shutdown_background();
    }

    Ok(())
}

/// A drain executing on the background task, plus everything the loop
/// thread needs to finish it: the shared graph connection its downstream
/// steps run against. Its waiters travel inside the task; `execute_drain`
/// answers them, and `WriteReply`'s `Drop` answers them if it panics.
struct InFlightDrain {
    handle: tokio::task::JoinHandle<DrainTaskOutput>,
    prism: Arc<CodeIndex>,
    /// R3.3.5: paths this drain's `DrainedQueue.removals` named, captured
    /// before the queue moved into the task -- cleared from the persistent
    /// dirty set alongside `outcome.extractions` once the drain confirms
    /// success. See the capture site's comment for why removals get this
    /// same best-effort treatment rather than a stricter per-path check.
    removed_in_drain: Vec<String>,
    /// This drain's machine-wide background-job slot, when it holds one.
    _slot: Option<crate::slots::Slot>,
}

/// What the background drain task hands back. The `index.lock` guard rides
/// along so the loop thread keeps holding it across the post-drain steps
/// (embedding update, cross-file-call event emission) instead of those
/// running unlocked.
struct DrainTaskOutput {
    guard: crate::ops::IndexOpGuard,
    result: Result<crate::daemon::drain::DrainOutcome>,
}

/// How a drain ended, from the perspective of the one decision that turns
/// on it: whether the daemon's shared read handle is still trustworthy.
enum DrainFinish {
    /// The drain ran. `Box` keeps this enum small -- `DrainOutcome` carries
    /// every extraction from the batch, and clippy rightly objects to a
    /// variant that dwarfs its siblings.
    Completed(Box<crate::daemon::drain::DrainOutcome>),
    /// A preflight guard declined the write before it touched the graph
    /// (`is_write_refusal`). Nothing was written, so the read handle is
    /// exactly as valid as it was -- keep it. Poisoning here is what made a
    /// too-large graph unreadable instead of merely un-writable (#161).
    Refused,
    /// The drain failed in a way that may have left the handle stale, or
    /// panicked out of an unknown state. Poison it.
    Failed,
}

/// Collects a finished drain task. Returns the index-op guard to keep held
/// (absent if the task panicked, since it was dropped during the unwind)
/// and what became of the drain.
///
/// Neither failure mode leaves a client waiting: `execute_drain` answers
/// every waiter with its error, and a panic drops them, which answers each
/// with `DROPPED` (`WriteReply`'s `Drop`).
fn finish_drain(
    infigraph_dir: &Path,
    joined: std::result::Result<DrainTaskOutput, tokio::task::JoinError>,
) -> (Option<crate::ops::IndexOpGuard>, DrainFinish) {
    match joined {
        Ok(DrainTaskOutput {
            guard,
            result: Ok(outcome),
        }) => (Some(guard), DrainFinish::Completed(Box::new(outcome))),
        Ok(DrainTaskOutput {
            guard,
            result: Err(e),
        }) => {
            eprintln!("[watch] drain failed: {e}");
            fault::record_if_fault(infigraph_dir, &e, fault::FaultClass::of);
            let finish = if crate::graph::growth_gate::is_write_refusal(&e) {
                DrainFinish::Refused
            } else {
                DrainFinish::Failed
            };
            (Some(guard), finish)
        }
        Err(join_err) => {
            eprintln!("[watch] drain task panicked: {join_err}");
            // A panic can unwind out of anything, including mid-write --
            // assume the handle is suspect.
            (None, DrainFinish::Failed)
        }
    }
}

// (open_transient below opens a short-lived Infigraph instance for batch work.)

fn open_transient(root: &Path, registry: &Arc<crate::lang::LanguageRegistry>) -> Result<CodeIndex> {
    // Reuses the watch session's already-built registry (#58): building the
    // 62-pack registry takes seconds in debug builds, and doing it again
    // here put the daemon's first request reply right at the edge of
    // callers' timeouts. `CodeIndex::open_shared` exists for exactly this.
    let mut prism = CodeIndex::open_shared(root, Arc::clone(registry))?;
    prism.init()?;
    Ok(prism)
}

/// Acquires the watch session's shared DB connection, opening it if not
/// already held. On non-Windows platforms this connection is reused across
/// the whole watch session rather than reopened per batch/event — see
/// `run_write_coordinator`'s doc comment for why that matters. If an
/// operation on the returned connection fails, call `poison_watch_db` so the
/// next call reopens fresh (e.g. after the on-disk database was replaced out
/// from under a live connection, such as a concurrent `infigraph index
/// --full` against a project this watcher is also watching).
///
/// Returns an `Arc` clone rather than a borrow so the background drain task
/// can hold the *same* `CodeIndex` -- and therefore the same in-process
/// `kuzu::Database` -- that the loop thread keeps using. Each graph
/// operation opens its own short-lived `Connection` from that shared
/// `Database` (see `GraphStore::connection`), which is the concurrency
/// pattern lbug documents as safe. Opening a second `Database` on the same
/// file for the drain would be a materially weaker guarantee.
fn watch_db(
    root: &Path,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
) -> Result<Arc<CodeIndex>> {
    if cfg!(windows) {
        return reopen_watch_db(root, registry, held);
    }
    open_watch_db(root, registry, held)
}

/// The held connection, opened first if `poison_watch_db` (or nothing yet)
/// left none -- but only once the store it released is gone (#166).
fn open_watch_db(
    root: &Path,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
) -> Result<Arc<CodeIndex>> {
    // A handle another worktree's coordinator retired goes before the read
    // or write this was asked for, not only at the tick's own check, which a
    // coordinator with work back to back never reaches between two tasks.
    if held.store_retired() {
        poison_watch_db(held);
    }
    if held.is_none() {
        let opened = held.wait_for_released_store().and_then(|()| {
            let _phase = crate::write_phase::enter(&"daemon: open graph", 0);
            open_transient(root, registry)
        });
        held.set(Arc::new(note_open(root, opened)?), &graph_path(root));
    }
    Ok(held.current().expect("just set"))
}

/// Windows' `watch_db`: release the held connection and open a fresh one on
/// every call, which Windows' mandatory file locking was once thought to
/// need. Whether it still does is unverified (#174); either way the handle
/// stays held *between* calls, so this never freed the file for other
/// processes.
///
/// Release, then open, never the reverse (#174): opening first put a second
/// `Database` on the graph file beside the held one on every call -- the
/// #149 invariant -- for as long as a drain or a read still held a clone.
/// The read service sees no prism for the open's duration, which
/// `RemoteExec` retries as `NOT_READY`.
fn reopen_watch_db(
    root: &Path,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
) -> Result<Arc<CodeIndex>> {
    if held.store_wide {
        // Nothing is wrong with the handle, so nothing is said against it:
        // `poison_watch_db` here would have the other worktrees'
        // coordinators drop theirs on every call of this one.
        held.release();
    } else {
        poison_watch_db(held);
    }
    open_watch_db(root, registry, held)
}

/// The live graph file the daemon's prism opens.
fn graph_path(root: &Path) -> PathBuf {
    crate::place::graph_of(root)
}

/// The live, identified process holding the graph's writer lock, if there is
/// one: the holder `graph::lock_probe` names (the fcntl owner of the graph
/// file) matched to an identity payload that names that same pid and still
/// passes `lockfile::holder_is_alive`. A holder no payload names, or one that
/// no longer exists, is not a wait: `None`, and the open decides as before.
fn graph_writer_wait(root: &Path) -> Option<crate::degraded::DegradedMode> {
    use crate::graph::lock_probe::{probe_graph_lock, LockProbe, ProbeFor};
    let pid = match probe_graph_lock(&graph_path(root), ProbeFor::Write) {
        LockProbe::Locked(Some(pid)) => pid,
        _ => return None,
    };
    let infigraph_dir = root.join(".infigraph");
    let payloads = [
        crate::ops::index_lock_path(root),
        // The graph's own lock is beside the graph, wherever that is.
        crate::graph::db_lock_path(&graph_path(root)),
        infigraph_dir.join(crate::scip::SCIP_ENRICH_LOCK),
    ];
    payloads.iter().find_map(|path| {
        let info = crate::lockfile::read_holder(path)?;
        (info.pid == pid && crate::lockfile::holder_is_alive(&info)).then(|| {
            crate::degraded::DegradedMode::GraphHeldByWriter {
                pid,
                summary: crate::lockfile::holder_summary(&info),
            }
        })
    })
}

/// Report the writer wait, if there is one, as the daemon's live degraded
/// mode. True when the open should wait rather than fail or back off.
fn wait_for_graph_writer(root: &Path) -> bool {
    match graph_writer_wait(root) {
        Some(mode) => {
            crate::degraded::live::set(root, mode);
            true
        }
        None => false,
    }
}

/// Publish how an open of the daemon's graph went (#165): a failure the
/// backoff cannot outwait latches an `OpenFailed` fault -- including a
/// released handle that never lets go, which is how a daemon ends up
/// pinning a deleted graph -- and a success clears it. A lock failure whose
/// holder is a live, identified process is a wait instead (see
/// `graph_writer_wait`): nothing is latched, and the wait is reported.
fn note_open(root: &Path, opened: Result<CodeIndex>) -> Result<CodeIndex> {
    let infigraph_dir = root.join(".infigraph");
    match &opened {
        Ok(_) => {
            fault::clear(&infigraph_dir, Some(fault::FaultClass::OpenFailed));
            crate::degraded::live::clear(root, crate::degraded::GRAPH_HELD_BY_WRITER);
        }
        // The other worktrees' coordinators are letting go of the handle:
        // a wait inside this process, and no fault of the graph's.
        Err(e) if crate::graph::shared::is_held_retired(e) => {}
        Err(e) => {
            let lock_failure = crate::graph::store::lock_contention_in_chain(e);
            if !(lock_failure && wait_for_graph_writer(root)) {
                fault::record_if_fault(&infigraph_dir, e, fault::FaultClass::of_open_failure);
            }
        }
    }
    opened
}

/// Drops the watch session's shared DB connection so the next `watch_db`
/// call reopens fresh. See `watch_db`'s doc comment for when to call this.
fn poison_watch_db(held: &mut HeldPrism) {
    // Dropping the last `Arc` closes the lbug Database, which checkpoints
    // on close -- name it in case that is where the process aborts (#132).
    let _phase = crate::write_phase::enter(&"daemon: drop held graph (checkpoint on close)", 0);
    held.clear();
}

/// How often the coordinator samples the graph's on-disk size.
const GROWTH_SAMPLE_EVERY: Duration = Duration::from_secs(10);

/// Growth between two samples that earns a log line.
const GROWTH_NOTE_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// A daemon-log line for a jump in the graph's on-disk size, naming what was
/// in flight when it happened -- or `None` for ordinary growth.
///
/// #166 could not say which operation took sittir from 2 GB to 21 GB: the
/// breakers only run on write paths, and the log recorded refusals after the
/// fact, never the growth itself. Sampling from the coordinator catches
/// growth from any path -- a drain, SCIP, a fold, lbug's own automatic
/// checkpoint -- without instrumenting each one.
fn growth_note(before: u64, after: u64, over: Duration, active: &[&str]) -> Option<String> {
    const MB: u64 = 1024 * 1024;
    let grew = after.checked_sub(before)?;
    if grew < GROWTH_NOTE_MIN_BYTES {
        return None;
    }
    let during = if active.is_empty() {
        "nothing tracked in flight (a write between samples, or lbug's own checkpoint)".to_string()
    } else {
        active.join(", ")
    };
    Some(format!(
        "[growth] graph grew {} MB -> {} MB (+{} MB) in {}s during: {during}",
        before / MB,
        after / MB,
        grew / MB,
        over.as_secs()
    ))
}

/// What the coordinator does after one idle-fold probe (#166).
#[derive(Debug, PartialEq)]
struct IdleFoldAction {
    /// A line for the daemon log.
    log: Option<String>,
    /// The held graph must be reopened: its handle may not fold again.
    reopen: bool,
}

/// Whether the coordinator should probe for an idle fold now: its interval
/// has passed, the fold backoff (#166) allows an attempt, and no SCIP import
/// is writing (#178). An import commits statement by statement for minutes,
/// and a fold squeezed between two of them folds a half-written import --
/// and adds its own checkpoint to the import's post-commit ones (#179).
fn idle_fold_probe_due(
    since_last_probe: Duration,
    backoff: &ReopenBackoff,
    scip_import_running: bool,
) -> bool {
    since_last_probe >= IDLE_CHECKPOINT_PROBE && backoff.should_attempt() && !scip_import_running
}

/// Book-keeping for one idle-fold probe (#166).
///
/// - `Folded` resets the backoff.
/// - `Busy` (another process's fold, or a writer mid-transaction) is
///   transient: no backoff, nothing logged.
/// - `Guarded` backs off and logs once per distinct reason, since the same
///   refusal on every attempt says nothing new; `last_skip` keeps it.
/// - `Failed`/`Disabled` back off, always log, and ask for a reopen. The
///   backoff survives the reopen, so a fold that cannot succeed runs at most
///   once per backoff period rather than once per probe -- sittir logged
///   ~1,600 of them two seconds apart.
fn settle_idle_fold(
    fold: Option<crate::graph::store::IdleFold>,
    backoff: &mut ReopenBackoff,
    last_skip: &mut Option<String>,
) -> IdleFoldAction {
    use crate::graph::store::{FoldError, IdleFold};
    let quiet = IdleFoldAction {
        log: None,
        reopen: false,
    };
    let e = match fold {
        None | Some(IdleFold::NotDue) | Some(IdleFold::NotFolded(FoldError::Busy(_))) => {
            return quiet
        }
        Some(IdleFold::Folded) => {
            backoff.record_success();
            *last_skip = None;
            return quiet;
        }
        Some(IdleFold::NotFolded(e)) => e,
    };
    let delay = backoff.record_failure();
    let reason = e.to_string();
    let line = format!(
        "[daemon] idle fold not done (consecutive: {}, next attempt in {}s): {reason}",
        backoff.consecutive_failures(),
        delay.as_secs()
    );
    if let FoldError::Guarded(_) = e {
        let repeat = last_skip.as_deref() == Some(reason.as_str());
        *last_skip = Some(reason);
        return IdleFoldAction {
            log: (!repeat).then_some(line),
            reopen: false,
        };
    }
    *last_skip = None;
    IdleFoldAction {
        log: Some(line),
        reopen: true,
    }
}

/// Serves one write via `serve_write`, wrapped in the same `index.lock`
/// acquisition (`begin_index_op`) the pre-`IndexWorkQueue` per-request loop
/// used. `route_write`'s index-shaped variants are coordinated through the
/// shared queue and drain step instead, but everything else executes
/// immediately here -- doing so unlocked would let it race the periodic
/// reindex, the queue's own drain, or a concurrent CLI `infigraph rebuild`,
/// violating the single-writer invariant. On contention the reply is handed
/// back and the write stays deferred, retried on a later tick.
/// Does nothing while this daemon's own drain is in flight. That drain holds
/// `index.lock` until the loop thread reaps it -- so blocking here to wait
/// for that lock would park the only thread that can release it, a
/// self-deadlock broken only by the 30s acquire timeout. Returning instead
/// hands the reply back, so the write stays deferred -- already this
/// function's contention behaviour: a later tick, after the drain is reaped, serves it.
/// How long a coordinator waits for `index.lock` on its own loop thread.
///
/// Thirty seconds for a graph it has to itself: whoever holds the lock is
/// another process, and the wait is the queue. None for a graph worktrees
/// share: the holder is, as a rule, another coordinator of this very process,
/// and a loop parked on the lock answers no control request and sees no stop
/// for as long as that coordinator's build takes. It asks once and comes back
/// at its next tick, with its work still queued.
fn index_lock_wait(shared: bool) -> Duration {
    if shared {
        Duration::ZERO
    } else {
        Duration::from_secs(30)
    }
}

fn serve_request_locked(
    root: &Path,
    request: &WriteRequest,
    reply: WriteReply,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
    drain_in_flight: bool,
) -> std::result::Result<(), WriteReply> {
    // While backing off, or contended below, the reply is handed back and
    // the write stays deferred -- served on a later tick.
    if drain_in_flight || !reopen_backoff.should_attempt() {
        return Err(reply);
    }
    let shared = crate::place::StorePlace::of(root).is_shared();
    match begin_index_op(root, "infigraph daemon", index_lock_wait(shared)) {
        Ok(IndexOpOutcome::Acquired(_guard)) => {
            serve_on_graph(root, request, reply, registry, held, reopen_backoff)
        }
        Ok(IndexOpOutcome::AlreadyRunning(_)) if shared => Err(reply),
        Ok(o @ IndexOpOutcome::AlreadyRunning(_)) => {
            eprintln!(
                "[daemon] request-serving busy ({}), retrying next tick",
                o.skip_note().unwrap_or_default()
            );
            Err(reply)
        }
        Err(e) => {
            eprintln!("[daemon] request-serving busy ({e}), retrying next tick");
            fault::record_if_fault(&root.join(".infigraph"), &e, fault::FaultClass::of);
            Err(reply)
        }
    }
}

/// Serves `request` against the daemon's graph handle, opening it first if
/// needed. The caller decides whether `index.lock` is held around this:
/// `serve_request_locked` holds it for every write that changes the graph;
/// `UpdateEmbeddings` (reads the graph, writes only `embeddings.bin`) does
/// not. Hands the reply back, leaving the write deferred, while a live
/// writer holds the graph or the reopen backs off.
fn serve_on_graph(
    root: &Path,
    request: &WriteRequest,
    reply: WriteReply,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
) -> std::result::Result<(), WriteReply> {
    // A live writer holds the graph: the write waits for it. No open
    // attempt, no backoff step, no latch -- the same deferral as a
    // backoff, so the client's own timeout is the only limit.
    if held.is_none() {
        if wait_for_graph_writer(root) {
            return Err(reply);
        }
        crate::degraded::live::clear(root, crate::degraded::GRAPH_HELD_BY_WRITER);
    }
    match watch_db(root, registry, held) {
        Ok(prism) => {
            reopen_backoff.succeeded(root);
            let _slow =
                crate::phase_clock::SlowOp::start(|| format!("write request {}", request.kind()));
            reply.send(crate::daemon_protocol::serve_write(&prism, request));
            Ok(())
        }
        Err(e)
            if crate::graph::store::lock_contention_in_chain(&e) && wait_for_graph_writer(root) =>
        {
            Err(reply)
        }
        Err(e) => {
            log_reopen_failure(root, "daemon", reopen_backoff, &e);
            Err(reply)
        }
    }
}

/// Serves a client's `UpdateEmbeddings` without `index.lock`: it reads the
/// graph and writes only `embeddings.bin`, whose one writer is this loop
/// thread, so the lock would only keep every graph writer waiting behind a
/// slow embedding. Unlike `serve_request_locked` it need not defer for the
/// daemon's own drain: that deferral exists because waiting for the lock
/// would park the thread that releases it, and there is no lock here.
fn serve_embeddings_unlocked(
    root: &Path,
    request: &WriteRequest,
    reply: WriteReply,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
) -> std::result::Result<(), WriteReply> {
    if !reopen_backoff.should_attempt() {
        return Err(reply);
    }
    serve_on_graph(root, request, reply, registry, held, reopen_backoff)
}

/// One log line per failed reopen, carrying the attempt count and the
/// backoff delay so a stuck holder shows up in the daemon log as an
/// escalating series rather than an identical line every tick. `{e:#}`
/// prints the whole context chain, which is where `CodeIndex::init`
/// names the lock holder's pid.
fn log_reopen_failure(root: &Path, tag: &str, backoff: &mut ReopenBackoff, e: &anyhow::Error) {
    // Not a failure to back off from: the other worktrees' coordinators are
    // letting go of the handle, and the next tick asks again.
    if crate::graph::shared::is_held_retired(e) {
        return;
    }
    let delay = backoff.failed(root);
    eprintln!(
        "[{tag}] failed to reopen graph connection (consecutive failures: {}), next attempt in \
         {}s: {e:#}",
        backoff.consecutive_failures(),
        delay.as_secs()
    );
}

/// What the background full-reindex build task computes: a verified-good
/// fresh graph sitting at `graph.rebuilding`, or (via the `Result` this is
/// wrapped in) the reason it isn't. The swap itself, and everything that
/// touches `held`, happens afterward on the loop thread
/// (`finish_full_reindex`) -- `spawn_blocking`'s `'static` bound can't
/// capture `&mut Option<Arc<Infigraph>>`.
struct FullReindexBuildOutcome {
    indexed_files: usize,
    detected_languages: Vec<String>,
}

/// What the background build task hands back. The `index.lock` guard rides
/// along so the loop thread keeps holding it across the swap, matching
/// `DrainTaskOutput`'s shape.
struct FullReindexTaskOutput {
    guard: crate::ops::IndexOpGuard,
    result: Result<FullReindexBuildOutcome>,
    /// What the build lost while it ran (#209), for the `reindex` record
    /// `finish_full_reindex` writes once the swap has landed or not.
    tally: crate::last_run::Tally,
    /// Whether the build wrote this worktree's rows again inside the graph
    /// its repository's worktrees share, so that there is nothing to swap
    /// in. Decided once, when the build started: asked again at the swap, a
    /// setting changed in between would have the two halves disagree.
    in_place: bool,
}

/// A full-reindex build executing on the background `Task<T>`, plus every
/// client owed its result.
struct PendingFullReindex {
    task: Task<FullReindexTaskOutput>,
    /// Every client owed this rebuild's result: the request that started it,
    /// then each `FullReindex` that arrived while it ran (#164).
    replies: Vec<WriteReply>,
    /// This rebuild's machine-wide slot (#150), when the cap applies. Held
    /// here, on the coordinator, until the rebuild has been swapped in.
    _slot: Option<crate::slots::Slot>,
    /// See [`FullReindexTaskOutput::in_place`]. While such a build runs, the
    /// worktree's view is part empty, and nothing that prunes against the
    /// graph may run against it.
    in_place: bool,
}

impl PendingFullReindex {
    /// Answer another `FullReindex` with this rebuild's result.
    fn join(&mut self, reply: WriteReply) {
        self.replies.push(reply);
    }
}

/// What the background SCIP-import task hands back. Mirrors
/// `FullReindexTaskOutput`'s shape (the `index.lock` guard rides along so
/// the loop thread keeps holding it across the reply-write step).
struct ScipImportTaskOutput {
    guard: crate::ops::IndexOpGuard,
    result: Result<crate::scip::ImportStats>,
}

/// A `WriteRequest::ScipImport` executing on the background `Task<T>`, plus
/// what the loop thread needs to finish it once it completes. Mirrors
/// `PendingFullReindex` -- SCIP import used to run synchronously inside
/// `serve_request_locked` (blocking the whole coordinator loop -- no
/// draining, no other request-serving, nothing -- for the entire import
/// duration on a large repo), the exact defect this background-task path
/// fixes.
struct PendingScipImport {
    task: Task<ScipImportTaskOutput>,
    reply: WriteReply,
    /// The indexer this import came from, recovered from the scratch file's
    /// run-unique name (#139) before the task consumes and deletes it. Rides
    /// here rather than on `ScipImportTaskOutput` so it survives a task
    /// panic -- the arm where knowing which indexer died matters most (#186).
    /// `None` for a user's own `scip-import --index <path>`, which has no
    /// indexer behind it.
    indexer_label: Option<String>,
    /// This import's machine-wide background-job slot, when it holds one.
    _slot: Option<crate::slots::Slot>,
}

/// A `WriteRequest::IndexDocs` or `AckDocEntries` running on the docs handle,
/// and the client owed its result. One at a time, of either kind: a second
/// waits in `deferred`.
struct PendingDocsWrite {
    task: Task<std::result::Result<WriteResult, String>>,
    reply: WriteReply,
    /// What the task does, for the message when it dies without an answer.
    what: &'static str,
}

/// What `route_write` starts for the coordinator's main loop to track:
/// either kind of background work it might have started this tick, so the
/// loop can track and reap whichever one it is on a later tick. The two
/// kinds are tracked as separate `Option` fields in the loop's own state
/// (`full_reindex_in_flight`/`scip_import_in_flight`), not merged into one
/// slot -- a full reindex and a client-submitted SCIP import are
/// independent and can be in flight at the same time -- or a docs index,
/// which touches no graph and runs alongside either.
enum PendingWork {
    FullReindex(PendingFullReindex),
    ScipImport(PendingScipImport),
    DocsWrite(PendingDocsWrite),
}

/// The expensive, `held`-independent part of a full reindex: build a fresh
/// database at `graph.rebuilding`, scan/extract/upsert/resolve every file,
/// derive TESTED_BY edges. Runs entirely against its own connection, opened
/// fresh inside this call -- deliberately takes no `&mut Option<Arc<Infigraph>>`
/// so it can run inside `spawn_blocking`'s `'static` closure. The live graph
/// is never touched here; only `finish_full_reindex` (loop thread) swaps it
/// in.
///
/// `token` is checked once, right after the cheap leftover-cleanup step and
/// before the expensive Kuzu open+scan+upsert+resolve sequence -- abandoning
/// the build at (or before) this point is always safe, since nothing that
/// touches the live graph has happened yet. Nothing inside the expensive
/// sequence itself is cancellation-aware; a cancellation observed after this
/// checkpoint still runs to completion (still safe, just not responsive).
fn build_full_reindex(
    root: &Path,
    registry: crate::lang::LanguageRegistry,
    token: &CancellationToken,
    in_place: bool,
) -> Result<FullReindexBuildOutcome> {
    if in_place {
        return rebuild_view_in_place(root, registry, token);
    }
    const REBUILDING_NAME: &str = crate::graph::names::REBUILDING;
    let rebuilding_path = root.join(".infigraph").join(REBUILDING_NAME);

    // Clean up any stale leftover from a previously-interrupted rebuild
    // attempt (e.g. the daemon was killed mid-rebuild last time) before
    // starting a new one. Unconditional, and covering the WAL family as
    // well as the base image -- see the original function's comment (now
    // removed) for why a surviving WAL sibling permanently wedges every
    // future full reindex if left in place.
    let _ = std::fs::remove_dir_all(&rebuilding_path);
    let _ = std::fs::remove_file(&rebuilding_path);
    crate::graph::remove_wal_family(&rebuilding_path);

    if token.is_cancelled() {
        return Err(anyhow::anyhow!(
            "full reindex build cancelled before starting"
        ));
    }

    let build_result = CodeIndex::open_local_kuzu_at(root, registry, rebuilding_path.clone())
        .and_then(|fresh| {
            let backend = fresh
                .backend()
                .ok_or_else(|| anyhow::anyhow!("freshly-opened backend was not initialized"))?;
            let mut scan = fresh.scan_changed_files(backend)?;
            let detected_languages: std::collections::HashSet<String> = scan
                .extractions
                .iter()
                .map(|e| e.language.clone())
                .collect();
            if !scan.extractions.is_empty() {
                backend.upsert_files_bulk(&scan.extractions, true)?;
            }
            // #150: everything is in the graph now, and resolution reads
            // only a small part of each extraction. Holding the rest through
            // it was most of this build's Rust heap.
            let indexed_files = scan.extractions.len();
            for extraction in &mut scan.extractions {
                extraction.reduce_to_resolution_inputs();
            }
            let _resolve_stats = backend.resolve_calls(&scan.extractions, None)?;
            drop(scan);
            // The swap replaces the graph wholesale, so whatever TESTED_BY
            // edges the live graph had are about to be discarded -- derive
            // them here or they are gone for good. `None` scope means
            // "everything", matching how the local `--full` path calls it.
            // Non-fatal, mirroring that path's warn-and-continue.
            if let Err(e) = backend.derive_tested_by_edges(None) {
                eprintln!("[daemon] full-reindex: TESTED_BY derivation failed: {e}");
            }
            Ok(FullReindexBuildOutcome {
                indexed_files,
                detected_languages: detected_languages.into_iter().collect(),
            })
        });

    if build_result.is_err() {
        // The live graph was never touched -- clean up the incomplete
        // rebuild attempt so the next full reindex doesn't inherit a
        // half-built `graph.rebuilding` or a foreign-ID WAL.
        let _ = std::fs::remove_dir_all(&rebuilding_path);
        let _ = std::fs::remove_file(&rebuilding_path);
        crate::graph::remove_wal_family(&rebuilding_path);
    }

    build_result
}

/// [`build_full_reindex`] for a worktree whose graph is its repository's.
///
/// There is no building aside and no swap: the file holds the other
/// worktrees' rows, and a file built from this worktree alone would replace
/// them. This worktree's view is emptied and filled again where it is, as
/// `infigraph index --full` does for it. Until it is full again, a read of
/// this worktree sees part of it; the other worktrees' reads are unchanged.
///
/// Opens the store the loop thread holds (one `Database` per file in a
/// process), in the same view.
fn rebuild_view_in_place(
    root: &Path,
    registry: crate::lang::LanguageRegistry,
    token: &CancellationToken,
) -> Result<FullReindexBuildOutcome> {
    if token.is_cancelled() {
        return Err(anyhow::anyhow!(
            "full reindex build cancelled before starting"
        ));
    }
    let mut prism = CodeIndex::open_shared(root, Arc::new(registry))?;
    prism.init()?;
    // The view only: the vectors and the rest beside the checkout stay, as
    // they do across a rebuild of a graph of one checkout (see
    // `swap_in_full_reindex`), and the loop thread may be writing them.
    let refill = (|| {
        prism.empty_view_in_shared_graph()?;
        let result = prism.index()?;
        let detected_languages: std::collections::HashSet<String> = result
            .extractions
            .iter()
            .map(|e| e.language.clone())
            .collect();
        if let Some(backend) = prism.backend() {
            if let Err(e) = backend.derive_tested_by_edges(None) {
                eprintln!("[daemon] full-reindex: TESTED_BY derivation failed: {e}");
            }
        }
        Ok(FullReindexBuildOutcome {
            indexed_files: result.indexed_files,
            detected_languages: detected_languages.into_iter().collect(),
        })
    })();
    refill.map_err(|e: anyhow::Error| {
        e.context(
            "this worktree's rows in the graph it shares may have been removed and only \
             partly written again; the daemon scans the worktree to complete them, and a \
             full reindex asked again does the same",
        )
    })
}

/// Loop-thread entry point for a `WriteRequest::FullReindex` when none is
/// running (`route_write` joins one that is, #164). Does the
/// cheap, synchronous gating (never overlap a queue drain -- both write the
/// same live graph) and, if clear, acquires
/// `index.lock` and hands the expensive build off to `drain_rt` so this loop
/// keeps ticking (accepting fsevents, other requests, the stop signal) for
/// the whole multi-minute rebuild instead of blocking on it. Returns `None`
/// `Err(reply)` when it cannot start yet (busy), so the caller defers it;
/// `Ok(None)` when an early failure already answered; `Ok(Some)` when a build
/// was scheduled -- the caller must track the returned handle and reap it
/// via `finish_full_reindex` on a later tick.
#[allow(clippy::too_many_arguments)]
fn try_start_full_reindex<MR>(
    root: &Path,
    reply: WriteReply,
    queue: &Arc<Mutex<crate::daemon::queue::IndexWorkQueue>>,
    make_registry: &MR,
    drain_in_flight: bool,
    drain_rt: &tokio::runtime::Runtime,
    daemon_token: &CancellationToken,
    gate: &mut reindex_gate::ReindexGate,
) -> std::result::Result<Option<PendingFullReindex>, WriteReply>
where
    MR: Fn() -> Result<crate::lang::LanguageRegistry>,
{
    // Never overlap a queue drain -- same invariant every locked write path
    // in this loop preserves; both touch the same live graph. (A second full
    // reindex never gets here: it joins the running one, #164.) Deferring here (rather than blocking)
    // gets "wait for whichever is in progress to finish first" for free:
    // `begin_index_op` below serializes on the same `index.lock` either
    // one takes regardless, but skipping the attempt when we already know
    // it's busy avoids spawning a task that's certain to lose the race.
    //
    // Deliberately does NOT check for an in-flight SCIP task: SCIP's
    // external-indexer phase touches nothing in the graph (see
    // `run_scip_indexers` in infigraph-cli), and its import phase acquires
    // `index.lock` itself, narrowly, around just that step -- so it
    // already serializes correctly against a concurrent full reindex
    // without needing a loop-level gate here too. Gating on it here would
    // reintroduce the exact regression this split fixed: SCIP's slow,
    // graph-independent indexer-running phase blocking every other write
    // for its entire duration.
    if drain_in_flight {
        return Err(reply);
    }

    // #150: at most `[index] max_concurrent_reindexes` daemons rebuild at
    // once on this machine. Asked before any lock is taken, so waiting holds
    // nothing: the request goes back to `deferred` and the graph keeps being
    // served. Every early return below drops the slot again.
    let slot = match gate.admit(root, std::time::Instant::now()) {
        reindex_gate::Admission::Go(slot) => slot,
        reindex_gate::Admission::Wait => return Err(reply),
    };

    // Asked once for this rebuild: how it waits, how it builds and how it
    // lands all follow from it.
    let in_place = crate::place::StorePlace::of(root).is_shared();
    let guard = match begin_index_op(
        root,
        "infigraph daemon (full reindex)",
        index_lock_wait(in_place),
    ) {
        Ok(IndexOpOutcome::Acquired(guard)) => guard,
        Ok(IndexOpOutcome::AlreadyRunning(_)) if in_place => return Err(reply),
        Ok(o @ IndexOpOutcome::AlreadyRunning(_)) => {
            eprintln!(
                "[daemon] full-reindex busy ({}), retrying next tick",
                o.skip_note().unwrap_or_default()
            );
            return Err(reply);
        }
        Err(e) => {
            eprintln!("[daemon] full-reindex busy ({e}), retrying next tick");
            fault::record_if_fault(&root.join(".infigraph"), &e, fault::FaultClass::of);
            return Err(reply);
        }
    };

    // Anything only queued (not yet executing) is genuinely moot -- the
    // full reindex is about to re-scan every file from disk regardless of
    // what was pending. Its waiters still get answered, just with a
    // superseded reply rather than silence.
    for waiter in queue.lock().unwrap().drain().waiters {
        waiter.reply.send(WriteResult::Err {
            message: "superseded by a full reindex; resubmit if still needed".to_string(),
        });
    }

    let registry = match make_registry() {
        Ok(r) => r,
        Err(e) => {
            reply.send(WriteResult::Err {
                message: format!("full reindex failed: could not build language registry: {e}"),
            });
            drop(guard);
            return Ok(None);
        }
    };

    let root_buf = root.to_path_buf();
    // `Task::spawn_blocking` dispatches via the ambient `tokio::task::
    // spawn_blocking`, which needs a runtime context on this (plain OS)
    // thread -- `drain_rt.enter()` scopes that context to just this call, so
    // the task still runs on `drain_rt`'s blocking pool, matching every
    // other `spawn_blocking` in this loop.
    let task = {
        let _guard = drain_rt.enter();
        Task::spawn_blocking(daemon_token, "full-reindex-build", move |token| {
            let run = crate::last_run::begin(crate::last_run::Kind::Reindex);
            let result = build_full_reindex(&root_buf, registry, &token, in_place);
            FullReindexTaskOutput {
                result,
                guard,
                tally: run.end(),
                in_place,
            }
        })
    };

    Ok(Some(PendingFullReindex {
        task,
        replies: vec![reply],
        _slot: slot,
        in_place,
    }))
}

/// How long the coordinator waits between per-table compaction samples
/// (#183). A constant, not a setting: nothing suggests a project-specific
/// value, and a graph cannot cross from below the drift ratio to past the
/// escalation point inside one interval -- the fastest movement observed is
/// tens of megabytes per import against hundreds of megabytes of headroom.
const COMPACTION_SAMPLE_INTERVAL: Duration = Duration::from_secs(600);

/// How often the daemon looks at the held graph's id scheme while it is idle.
const IDS_SCHEME_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Whether the graph is close enough to refusal that a rebuild should happen
/// regardless of idleness (#183).
///
/// Being refused blocks *all* indexing, so an interruption is the lesser
/// harm. Costs no new measurement: `graph_growth_ratio` reads bytes already
/// stat'd on every write path, which is why this can run every tick while
/// the per-table drift sample cannot.
///
/// Settings are resolved per call rather than once before the loop, unlike
/// `scip_settings` above. The read is a small TOML and this runs on a 200ms
/// tick; the trade is that a `compaction_escalate_pct` change takes effect
/// without a daemon restart, where a SCIP settings change does not.
///
/// "Close to refusal" is measured against both of the refusal's conditions:
/// the ratio, and the `growth_min_bytes` floor below which the ratio never
/// refuses. The same percentage applies to each, so a graph still well under
/// the floor is not rebuilt out from under its user for a refusal that
/// cannot happen yet, while one approaching it escalates ahead of the refusal.
fn escalation_due(infigraph_dir: &Path, graph_path: &Path) -> bool {
    let scope = crate::settings_file::ConfigScope::of_infigraph_dir(Some(infigraph_dir));
    let cfg = crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope);
    let Some(ratio) = crate::graph::store_util::graph_growth_ratio(infigraph_dir, graph_path)
    else {
        return false; // no baseline -- nothing to be close to
    };
    let pct = cfg.compaction_escalate_pct;
    ratio.saturating_mul(100) >= cfg.growth_max_ratio.saturating_mul(pct)
        && crate::graph::store_util::graph_family_bytes(graph_path).saturating_mul(100)
            >= cfg.growth_min_bytes.saturating_mul(pct)
}

/// Queue a rebuild the daemon asked for itself (compaction, auto-recovery),
/// unless one is already waiting or running -- the same collapsing the fixed
/// `compaction.request` file name used to give for free (#204). A client's
/// waiting `FullReindex` counts: it rebuilds the same tree. Queuing a
/// `FullReindex` rather than any new *kind* of write is what keeps
/// single-writer true by construction (#183).
///
/// Records no `recovery::record_recovery_attempt` for compaction: that
/// budget protects corruption recovery, which is not discretionary.
/// Compaction rate-limits itself through `stamped_at` in its own sidecar --
/// see `graph::compaction::MIN_REBUILD_INTERVAL`.
fn request_internal_rebuild(deferred: &mut VecDeque<(WriteRequest, WriteReply)>, running: bool) {
    if running
        || deferred
            .iter()
            .any(|(r, _)| *r == WriteRequest::FullReindex)
    {
        return;
    }
    deferred.push_back((WriteRequest::FullReindex, WriteReply::internal()));
}

/// Loop-thread entry point for a `WriteRequest::ScipImport`. Mirrors
/// `try_start_full_reindex`'s shape, but much simpler: a SCIP import writes
/// directly into the live graph in place (`CodeIndex::import_scip`'s own
/// bulk COPY/UNWIND, protected by `GraphStore::write_lock`), there is no
/// build-then-swap -- so no snapshot/retire/rollback machinery is needed
/// here, only the background-task-plus-reply plumbing.
///
/// Returns `None` if nothing was started (busy, or an early failure already
/// replied and cleaned up the request file itself); `Some` if an import was
/// scheduled -- the caller must track the returned handle and reap it via
/// `finish_scip_import` on a later tick.
#[allow(clippy::too_many_arguments)]
fn try_start_scip_import(
    root: &Path,
    reply: WriteReply,
    scip_path: &Path,
    enriched_ast_generation: Option<i64>,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
    drain_in_flight: bool,
    full_reindex_in_flight: bool,
    scip_import_in_flight: bool,
    drain_rt: &tokio::runtime::Runtime,
    daemon_token: &CancellationToken,
    job_gate: &mut job_gate::JobGate,
) -> std::result::Result<Option<PendingScipImport>, WriteReply> {
    // Same "never overlap" reasoning as `try_start_full_reindex`'s gate --
    // this writes the same live graph a drain or a full reindex writes.
    // Two SCIP imports at once are also refused: `CodeIndex::import_scip`
    // itself serializes via `GraphStore::write_lock`, so a second one would
    // just block inside the background task rather than run concurrently,
    // silently doubling this loop's in-flight bookkeeping for no benefit.
    // While backing off a failed reopen the request stays in place, served
    // on a later tick -- the same contract as `serve_request_locked`.
    // Without this a pending import with nothing held reopened the graph on
    // every 200ms tick (#166).
    if drain_in_flight
        || full_reindex_in_flight
        || scip_import_in_flight
        || !reopen_backoff.should_attempt()
    {
        return Err(reply);
    }

    // The machine-wide cap, asked before the graph is opened or a lock taken.
    // Not treated as awaited: an import is background work whoever sent it,
    // and the wait is short against the minutes its sender allows.
    let slot = match job_gate.admit(
        root,
        job_gate::Job::ScipImport,
        false,
        std::time::Instant::now(),
    ) {
        reindex_gate::Admission::Go(slot) => slot,
        reindex_gate::Admission::Wait => return Err(reply),
    };

    // Needs the daemon's own already-open connection -- `CodeIndex::
    // import_scip` must not open a second `Database` on the same live graph
    // path (Kuzu only allows safe concurrent access within one process's
    // `Database` object, not across two, even in the same process).
    let prism = match watch_db(root, registry, held) {
        Ok(p) => {
            reopen_backoff.succeeded(root);
            p
        }
        Err(e) => {
            log_reopen_failure(root, "daemon scip-import", reopen_backoff, &e);
            return Err(reply);
        }
    };

    let shared = crate::place::StorePlace::of(root).is_shared();
    let guard = match begin_index_op(
        root,
        "infigraph daemon (scip import)",
        index_lock_wait(shared),
    ) {
        Ok(IndexOpOutcome::Acquired(guard)) => guard,
        Ok(IndexOpOutcome::AlreadyRunning(_)) if shared => return Err(reply),
        Ok(o @ IndexOpOutcome::AlreadyRunning(_)) => {
            eprintln!(
                "[daemon] scip-import busy ({}), retrying next tick",
                o.skip_note().unwrap_or_default()
            );
            return Err(reply);
        }
        Err(e) => {
            eprintln!("[daemon] scip-import busy ({e}), retrying next tick");
            fault::record_if_fault(&root.join(".infigraph"), &e, fault::FaultClass::of);
            return Err(reply);
        }
    };

    // Read the indexer off the scratch name before the closure takes
    // ownership -- the task deletes the file, so there is nothing left to
    // derive it from by the time the reap path logs (#186).
    let indexer_label = crate::scip::scratch_indexer_label(scip_path).map(str::to_owned);
    let scip_path = scip_path.to_path_buf();

    let task = {
        let _guard = drain_rt.enter();
        Task::spawn_blocking(daemon_token, "scip-import", move |_token| {
            let result = prism.import_scip_enriched_at(&scip_path, enriched_ast_generation);
            // Best-effort cleanup of the `.scip` file regardless of
            // outcome, mirroring the old direct-write path's behavior.
            let _ = std::fs::remove_file(&scip_path);
            ScipImportTaskOutput { guard, result }
        })
    };

    Ok(Some(PendingScipImport {
        task,
        reply,
        indexer_label,
        _slot: slot,
    }))
}

/// How long a stop waits for a docs write that is already running.
const DOCS_WRITE_STOP_GRACE: Duration = Duration::from_secs(20);

/// Puts a write that cannot start yet at the back of the line. An
/// `IndexDocPaths` joins the one already waiting instead (the paths merge, the
/// newer ask winning, as in `PendingPaths::merge`), so a burst of edits behind
/// a running index is one run when its turn comes, not one per edit. The
/// joined request's client is told at once that it was merged: it asked the
/// daemon to look at those paths, and the waiting request will.
fn defer_write(
    deferred: &mut std::collections::VecDeque<(WriteRequest, WriteReply)>,
    request: WriteRequest,
    reply: WriteReply,
) {
    if let WriteRequest::IndexDocPaths {
        upserts,
        removals,
        whole,
    } = request
    {
        let waiting = deferred.iter_mut().find_map(|(r, _)| match r {
            WriteRequest::IndexDocPaths {
                upserts,
                removals,
                whole,
            } => Some((upserts, removals, whole)),
            _ => None,
        });
        if let Some((waiting_upserts, waiting_removals, waiting_whole)) = waiting {
            let mut pending = crate::pending_paths::PendingPaths::<()>::new();
            for rel in std::mem::take(waiting_removals) {
                pending.remove_tree(rel);
            }
            for rel in std::mem::take(waiting_upserts) {
                pending.upsert(rel, ());
            }
            let mut newer = crate::pending_paths::PendingPaths::<()>::new();
            for rel in removals {
                newer.remove_tree(rel);
            }
            for rel in upserts {
                newer.upsert(rel, ());
            }
            if whole {
                newer.mark_whole();
            }
            if *waiting_whole {
                pending.mark_whole();
            }
            pending.merge(newer);
            let crate::pending_paths::Taken {
                upserts: merged_upserts,
                removals: merged_removals,
                whole: merged_whole,
                ..
            } = pending.take();
            let mut merged_upserts: Vec<String> = merged_upserts.into_keys().collect();
            let mut merged_removals: Vec<String> = merged_removals.into_iter().collect();
            merged_upserts.sort();
            merged_removals.sort();
            *waiting_upserts = merged_upserts;
            *waiting_removals = merged_removals;
            *waiting_whole = merged_whole;
            reply.send(WriteResult::Ok {
                total_files: 0,
                indexed_files: 0,
            });
            return;
        }
        deferred.push_back((
            WriteRequest::IndexDocPaths {
                upserts,
                removals,
                whole,
            },
            reply,
        ));
        return;
    }
    deferred.push_back((request, reply));
}

/// Loop-thread entry point for `WriteRequest::IndexDocs` and
/// `AckDocEntries`: hands it to the docs handle on a background task, like a
/// SCIP import, so a first index (embeddings included, minutes on a large
/// tree) never blocks code-graph writes. It needs no `index.lock`: it writes
/// only the document store, which the docs lock guards. With no handle there
/// is nothing to run it, and the client is told why at once. `Err` hands the
/// request back: one docs write is already running, try again next tick.
fn try_start_docs_write(
    docs: Option<&Arc<dyn DocsHandle>>,
    request: WriteRequest,
    reply: WriteReply,
    in_flight: bool,
    drain_rt: &tokio::runtime::Runtime,
    daemon_token: &CancellationToken,
) -> std::result::Result<Option<PendingDocsWrite>, (WriteRequest, WriteReply)> {
    let Some(docs) = docs else {
        reply.send(WriteResult::Err {
            message: NO_DOCS_INDEXER.to_string(),
        });
        return Ok(None);
    };
    if in_flight {
        return Err((request, reply));
    }
    let docs = Arc::clone(docs);
    let (name, what): (&str, &'static str) = match &request {
        WriteRequest::AckDocEntries { .. } => ("docs-ack", "document acknowledgement"),
        _ => ("docs-index", "document indexing"),
    };
    let task = {
        let _guard = drain_rt.enter();
        Task::spawn_blocking(daemon_token, name, move |_token| match request {
            WriteRequest::AckDocEntries { acks, drop } => docs
                .ack_docs(&acks, &drop)
                .map(|(stored, dropped)| WriteResult::DocsAcked { stored, dropped }),
            WriteRequest::IndexDocs { full } => docs.index_docs(full).map(WriteResult::DocsIndexed),
            WriteRequest::IndexDocPaths {
                upserts,
                removals,
                whole,
            } => docs
                .index_doc_paths(&upserts, &removals, whole)
                .map(|files| WriteResult::Ok {
                    total_files: upserts.len() + removals.len(),
                    indexed_files: files,
                }),
            other => Err(format!("{} is not a docs write", other.kind())),
        })
    };
    Ok(Some(PendingDocsWrite { task, reply, what }))
}

/// Answers the client of a finished docs write. A task that died without an
/// answer (a panic) is an error naming `what` it was doing, never a client
/// left to time out.
fn finish_docs_write(
    reply: WriteReply,
    what: &str,
    joined: std::result::Result<std::result::Result<WriteResult, String>, tokio::task::JoinError>,
) {
    let result = match joined {
        Ok(Ok(result)) => {
            if let WriteResult::DocsIndexed(stats) = &result {
                eprintln!(
                    "[daemon] documents indexed: {} of {} files, {} chunks ({} documents in store)",
                    stats.files_indexed,
                    stats.files_scanned,
                    stats.chunks_created,
                    stats.documents_in_store
                );
            }
            result
        }
        Ok(Err(message)) => WriteResult::Err { message },
        Err(e) => WriteResult::Err {
            message: format!("{what} task failed: {e}"),
        },
    };
    reply.send(result);
}

/// Loop-thread finish for a completed SCIP import: logs one structured
/// completion line, writes the reply (embeddings are reconciled later, once
/// the cycle's imports have settled: `scip_embeddings_due`), and returns the touched-files list (over-approximated
/// -- every file the SCIP index covered, see `ImportStats::touched_files`)
/// so the caller can give them the same `on_event` notification an ordinary
/// drain gives its extracted files.
fn finish_scip_import(
    reply: WriteReply,
    indexer_label: Option<&str>,
    joined: std::result::Result<ScipImportTaskOutput, tokio::task::JoinError>,
) -> (Option<crate::ops::IndexOpGuard>, Vec<String>) {
    // `SCIP {label} ...` matches the family `info_commands.rs` already prints
    // for every skipped/failed/abandoned import (#186).
    let labelled = |verb: &str| match indexer_label {
        Some(label) => format!("SCIP {label} {verb}"),
        None => format!("SCIP {verb}"),
    };
    let ScipImportTaskOutput { guard, result } = match joined {
        Ok(output) => output,
        Err(join_err) => {
            eprintln!("[daemon] {} panicked: {join_err}", labelled("import task"));
            reply.send(WriteResult::Err {
                message: format!("daemon scip-import task panicked: {join_err}"),
            });
            return (None, Vec::new());
        }
    };

    let touched_files = match result {
        Ok(stats) => {
            eprintln!(
                "[daemon] {}",
                crate::scip::scip_import_log_line(indexer_label, &stats)
            );
            let touched = stats.touched_files.clone();
            reply.send(WriteResult::ScipImportOk(stats));
            touched
        }
        Err(e) => {
            reply.send(WriteResult::Err {
                message: format!("SCIP import failed: {e:#}"),
            });
            Vec::new()
        }
    };

    (Some(guard), touched_files)
}

/// Reconciles embeddings with the symbols a SCIP enrichment added or enriched,
/// once its imports have settled (`SCIP_EMBED_SETTLE`).
///
/// Returns `false`, having done nothing, when no store is open to reconcile through; it never
/// opens one itself.
fn reconcile_embeddings_after_scip(root: &Path, held: &HeldPrism) -> bool {
    let Some(backend) = held.as_ref().and_then(|prism| prism.backend()) else {
        return false;
    };
    // `update_embeddings` returns the total embedding count on disk after
    // reconciling, not how many it re-embedded (unchanged inputs are skipped
    // by hash) -- log it as exactly that.
    match crate::embed::update_embeddings(backend, root, &[]) {
        Ok(n) if n > 0 => {
            eprintln!("[daemon] scip-import: embeddings reconciled ({n} symbols)")
        }
        Ok(_) => {}
        Err(e) => eprintln!("[daemon] scip-import: embedding update failed: {e}"),
    }
    true
}

/// Runs the embeddings update that settled drains left pending, through the
/// daemon's own store, opening it first if needed. Left pending while a live
/// writer holds the graph or the reopen backs off.
fn update_settled_embeddings(
    root: &Path,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
    pending: &mut embed_settle::PendingEmbeddings,
) {
    if !reopen_backoff.should_attempt() || (held.is_none() && wait_for_graph_writer(root)) {
        return;
    }
    match watch_db(root, registry, held) {
        Ok(prism) => {
            reopen_backoff.succeeded(root);
            if let Some(backend) = prism.backend() {
                run_settled_update(root, backend, pending);
            }
        }
        Err(e) => log_reopen_failure(root, "watch", reopen_backoff, &e),
    }
}

/// One update over everything `pending` holds. A failure is logged and
/// recorded (`last_run`) and the files are not retried: the generation marker
/// stays behind, which is what reports the vectors as stale.
fn run_settled_update(
    root: &Path,
    backend: &dyn crate::graph::GraphBackend,
    pending: &mut embed_settle::PendingEmbeddings,
) {
    let files = pending.take();
    let changed: Vec<&str> = files.iter().map(String::as_str).collect();
    if let Err(e) = crate::embed::update_embeddings(backend, root, &changed) {
        eprintln!("[watch] embedding update failed: {e}");
    }
}

/// Give one rebuild's result to every client waiting on it (#164).
fn answer_all(replies: Vec<WriteReply>, result: WriteResult) {
    for reply in replies {
        reply.send(result.clone());
    }
}

/// Loop-thread finish for a completed full-reindex build: poison the
/// daemon's own connection, swap the verified-good rebuilt graph in for the
/// live one (still under `graph.lock`, not `index.lock` -- see the
/// `graph_lock` comment below), reopen and reconcile embeddings, and reply.
/// Mirrors `finish_drain`'s "task does the heavy work, loop thread does the
/// `held`-touching part" split.
///
/// Returns the `index.lock` guard to drop (absent if the task panicked, since
/// it was dropped during the unwind -- same convention as `finish_drain`),
/// and `Some(detected_languages)` only when the swap fully succeeded --
/// that's the signal the caller uses to schedule SCIP enrichment. Any
/// failure path returns `None` for languages: don't enrich a reindex that
/// didn't actually land.
fn finish_full_reindex(
    root: &Path,
    replies: Vec<WriteReply>,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    joined: std::result::Result<FullReindexTaskOutput, tokio::task::JoinError>,
) -> (Option<crate::ops::IndexOpGuard>, Option<Vec<String>>) {
    let (tally, build_error) = match &joined {
        Ok(output) => (
            output.tally.clone(),
            output.result.as_ref().err().map(|e| format!("{e:#}")),
        ),
        Err(join_err) => (
            crate::last_run::Tally::default(),
            Some(format!("the build task panicked: {join_err}")),
        ),
    };
    let finished = swap_in_full_reindex(root, replies, registry, held, joined);
    // `Some(languages)` only when the swap fully succeeded (see above).
    record_reindex_run(root, tally, build_error, finished.1.is_some());
    finished
}

/// The `reindex` last-run record (#209): written once the outcome is known,
/// because a build that succeeded and then failed to swap in did not land.
fn record_reindex_run(
    root: &Path,
    tally: crate::last_run::Tally,
    build_error: Option<String>,
    landed: bool,
) {
    let (ok, summary) = if landed {
        (true, "full reindex landed".to_string())
    } else if let Some(error) = build_error {
        (false, format!("full reindex failed: {error}"))
    } else {
        (
            false,
            "full reindex was built but did not land; see daemon.log".to_string(),
        )
    };
    crate::last_run::record(
        &root.join(".infigraph"),
        crate::last_run::Kind::Reindex,
        crate::last_run::RunRecord::new(ok, summary, tally),
    );
}

/// [`finish_full_reindex`] up to the record: swap the rebuilt graph in and
/// answer the waiters.
fn swap_in_full_reindex(
    root: &Path,
    replies: Vec<WriteReply>,
    registry: &Arc<crate::lang::LanguageRegistry>,
    held: &mut HeldPrism,
    joined: std::result::Result<FullReindexTaskOutput, tokio::task::JoinError>,
) -> (Option<crate::ops::IndexOpGuard>, Option<Vec<String>>) {
    let FullReindexTaskOutput {
        guard,
        result,
        in_place,
        ..
    } = match joined {
        Ok(output) => output,
        Err(join_err) => {
            eprintln!("[watch] full-reindex task panicked: {join_err}");
            answer_all(
                replies,
                WriteResult::Err {
                    message: format!("daemon full-reindex task panicked: {join_err}"),
                },
            );
            return (None, None);
        }
    };

    let (indexed_files, detected_languages) = match result {
        Ok(outcome) => (outcome.indexed_files, outcome.detected_languages),
        Err(e) => {
            fault::record_if_fault(&root.join(".infigraph"), &e, fault::FaultClass::of);
            answer_all(
                replies,
                WriteResult::Err {
                    message: format!("full reindex failed: {e:#}"),
                },
            );
            return (Some(guard), None);
        }
    };

    if in_place {
        // Built in place (`rebuild_view_in_place`): there is nothing to swap
        // and nothing to reopen, and the size baselines stay as they were,
        // because one view filled again says nothing about the file's size.
        fault::clear(&root.join(".infigraph"), None);
        match watch_db(root, registry, held) {
            Ok(prism) => {
                if let Some(backend) = prism.backend() {
                    if let Err(e) = crate::embed::update_embeddings(backend, root, &[]) {
                        eprintln!("[daemon] full-reindex: embedding update failed: {e}");
                    }
                }
            }
            Err(e) => eprintln!(
                "[daemon] full-reindex: the graph did not reopen for the embedding update: {e:#}"
            ),
        }
        answer_all(
            replies,
            WriteResult::FullReindexOk {
                total_files: indexed_files,
                indexed_files,
                detected_languages: detected_languages.clone(),
            },
        );
        return (Some(guard), Some(detected_languages));
    }

    const LIVE_NAME: &str = crate::graph::names::STEM;
    const REBUILDING_NAME: &str = crate::graph::names::REBUILDING;
    let infigraph_dir = root.join(".infigraph");
    let rebuilding_path = infigraph_dir.join(REBUILDING_NAME);
    let live_path = infigraph_dir.join(LIVE_NAME);

    // The live graph was never touched up to this point -- only now, with a
    // verified-good fresh build in hand, do we poison the daemon's own
    // handle and swap. Rows from `infigraph ingest` are in no source file, so
    // they are read out of the old graph first and put back after the reopen.
    let old_store = held.as_ref().and_then(|p| p.graph_store());
    crate::structured::carry::save(&infigraph_dir, &live_path, old_store.as_deref());
    drop(old_store);
    poison_watch_db(held);

    // Replacing the live graph on disk is a graph-level write, so it takes
    // the same advisory lock every writer takes -- `index.lock` (held by
    // `guard`) does not cover writers that only take `graph.lock`, notably
    // `init()`'s corruption-retry calling `wipe_graph`. Scoped narrowly to
    // the destructive section, matching `wipe_graph`: the reopen further
    // down re-acquires this same lock through `GraphStore`, so holding it
    // any wider would deadlock against ourselves.
    let graph_lock = match crate::lockfile::acquire(
        &crate::graph::db_lock_path(&live_path),
        "full-reindex-swap",
        Duration::from_secs(5),
    ) {
        Ok(l) => l,
        Err(e) => {
            answer_all(
                replies,
                WriteResult::Err {
                    message: format!(
                    "full reindex rebuilt successfully but could not take the graph write lock \
                     to swap it in: {e:#}. The live graph at {} was left untouched; the rebuilt \
                     graph remains at {}",
                    live_path.display(),
                    rebuilding_path.display()
                ),
                },
            );
            return (Some(guard), None);
        }
    };

    // Bind the retirement destination rather than discarding it -- if the
    // move-aside succeeds but the rename below fails, `live_path` no longer
    // exists (it's now this destination), so an error message that names
    // `live_path` would point an operator at a path that's already gone and
    // never say where the real data actually went.
    // #175: judged now, against the baseline this rebuild replaces. A graph
    // past its growth guard is kept aside only for rollback, and discarded
    // once the swap is verified below -- as a restore point it is the bloat
    // the rebuild exists to remove, at its full size.
    let retired_refusal =
        crate::graph::store_util::check_graph_growth_ratio(&infigraph_dir, &live_path).err();
    let retired_path: Option<PathBuf> = if live_path.exists() {
        // Two backup mechanisms, deliberately layered. create_snapshot gives
        // a whole-`.infigraph/`-tree safety net matching the local
        // `infigraph rebuild` path (R3.2.1/docs/DESIGN-hardening.md
        // §3.2), so a restore brings back graph and sidecars together.
        // retire_previous_graph then does the actual move-aside of the live
        // graph file -- a *rename*, not a delete, so a failure below (the
        // swap-in rename itself, or the swapped-in graph failing to reopen)
        // can restore the exact prior live graph with a single rename back
        // (see `roll_back_to_retired`), rather than the graph having been
        // permanently removed before the swap was even attempted -- the gap
        // an earlier version of this function had, caught by adversarial
        // review before it shipped.
        match crate::snapshot::create_snapshot(&infigraph_dir) {
            Ok(_snapshot_dest) => {
                match crate::quarantine::retire_previous_graph(&infigraph_dir, LIVE_NAME) {
                    Ok(dest) => Some(dest),
                    Err(e) => {
                        answer_all(
                            replies,
                            WriteResult::Err {
                                message: format!(
                                    "full reindex rebuilt successfully but could not move the old \
                                 graph aside: {e:#}. The live graph at {} was left untouched; \
                                 the rebuilt graph remains at {}",
                                    live_path.display(),
                                    rebuilding_path.display()
                                ),
                            },
                        );
                        drop(graph_lock);
                        return (Some(guard), None);
                    }
                }
            }
            Err(e) => {
                answer_all(
                    replies,
                    WriteResult::Err {
                        message: format!(
                        "full reindex rebuilt successfully but could not snapshot the old graph \
                         aside: {e:#}. The live graph at {} was left untouched; the rebuilt \
                         graph remains at {}",
                        live_path.display(),
                        rebuilding_path.display()
                    ),
                    },
                );
                drop(graph_lock);
                return (Some(guard), None);
            }
        }
    } else {
        None
    };

    // Unconditional, regardless of which branch above ran: a `graph.wal*`
    // family can still be sitting at `live_path` even after a successful
    // retire (a copy-then-remove fallback can leave the original in place),
    // and when there was no base image to retire at all, an orphaned
    // `graph.wal*` from an earlier crash could still be here. Either way,
    // renaming the rebuilt graph on top of a foreign-ID WAL would make the
    // graph we just swapped in unopenable, so clear it unconditionally
    // right before the swap.
    crate::graph::remove_wal_family(&live_path);

    let swap = std::fs::rename(&rebuilding_path, &live_path);
    if swap.is_ok() {
        // The base image moved; its WAL-family siblings have to follow it
        // or a not-yet-checkpointed WAL belonging to the graph we just
        // swapped in is lost -- and worse, it stays behind at the rebuild
        // path for a later reindex to inherit. Same rename-then-copy
        // fallback the retirement path uses, for the same reason: a silent
        // failure here leaves a foreign WAL where it does damage.
        for src in crate::graph::wal_family_paths(&rebuilding_path) {
            let name = src.file_name().unwrap_or_default().to_string_lossy();
            let suffix = name.strip_prefix(REBUILDING_NAME).unwrap_or(&name);
            let dest = infigraph_dir.join(format!("{LIVE_NAME}{suffix}"));
            if let Err(e) = crate::quarantine::move_wal_sibling(&src, &dest) {
                eprintln!(
                    "[daemon] full-reindex: could not carry WAL sibling {} across to {} ({e:#}) \
                     -- the swapped-in graph may be missing uncheckpointed writes; the leftover \
                     is cleaned up by the next full reindex",
                    src.display(),
                    dest.display()
                );
            }
        }
    }
    if let Err(e) = &swap {
        // The rebuilt graph is verified-good and still sitting at
        // `rebuilding_path` -- nothing was lost. Roll the prior live graph
        // back into place immediately, while `graph_lock` is still held
        // (this is a plain rename, not a `GraphStore::open`, so no
        // deadlock risk) -- a failed swap must not leave the project
        // without a live graph at all, closing the outage window an
        // earlier version of this function had (caught by adversarial
        // review before it shipped).
        let rollback_note = roll_back_to_retired(&live_path, &retired_path);
        drop(graph_lock);
        eprintln!(
            "[daemon] full-reindex swap failed after a successful rebuild: {e} -- \
             {rollback_note}; the rebuilt graph is at {} -- check both by hand",
            rebuilding_path.display()
        );
        answer_all(
            replies,
            WriteResult::Err {
                message: format!(
                    "full reindex rebuilt successfully but the swap failed: {e}. {rollback_note}; \
                 the rebuilt graph is at {}",
                    rebuilding_path.display()
                ),
            },
        );
        return (Some(guard), None);
    }
    // graph_lock must be released before watch_db below -- it opens a fresh
    // GraphStore, which takes the same lock for schema init, and this
    // process already holding it would deadlock against itself.
    drop(graph_lock);

    // The swap succeeded -- verify the new graph actually opens before
    // declaring success and discarding the ability to roll back.
    let mut reopened = watch_db(root, registry, held);
    // #148: a single failed open in a single process is not a corruption
    // verdict. Examine the image out of process first; if it is fine (or
    // was made fine by setting a torn WAL aside) the reopen gets one more
    // try, and only a genuinely unopenable image is quarantined.
    let mut swap_reopen = None;
    // A refusal because the graph is already held says nothing about the
    // image, so it is never put to the corruption question below.
    let refused_as_held = reopened
        .as_ref()
        .err()
        .is_some_and(crate::graph::store::lock_contention_in_chain);
    if refused_as_held {
        swap_reopen = Some(SwapReopen::Undecided {
            note: format!(
                "the swapped-in graph at {} is still live and nothing was quarantined; \
                 restart the daemon",
                live_path.display()
            ),
        });
    } else if reopened.is_err() {
        let outcome = recover_or_quarantine_swapped_in_graph(
            &infigraph_dir,
            LIVE_NAME,
            &live_path,
            &retired_path,
        );
        if matches!(outcome, SwapReopen::GraphIsHealthy) {
            // Worth a line even when the retry then succeeds: on the
            // `Recovered` verdict a torn WAL was just filed aside, and an
            // operator reading `FullReindexOk` alone would never know.
            eprintln!(
                "[daemon] full-reindex: the swapped-in graph opens in a fresh probe process, \
                 so the failed reopen was not its fault -- retrying rather than quarantining a \
                 healthy graph (#148)"
            );
            reopened = watch_db(root, registry, held);
        }
        swap_reopen = Some(outcome);
    }
    match reopened {
        Ok(prism) => {
            // R3.1.4d/#100: this is a *verified* healthy checkpoint -- the
            // swap succeeded and the swapped-in graph just reopened -- so
            // it's the right moment to refresh the growth-ratio breaker's
            // baseline. Ordinary incremental writes deliberately do not
            // (see `stamp_healthy_graph_size`'s doc comment).
            crate::graph::stamp_healthy_graph_size(&infigraph_dir, &live_path);
            fault::clear(&infigraph_dir, None);
            if let Some(store) = prism.graph_store() {
                crate::structured::carry::restore(&infigraph_dir, &store);
            }
            // #183: the same verified checkpoint re-stamps the compaction
            // baseline. This is what makes `MIN_REBUILD_INTERVAL` work at
            // all -- `stamped_at` is the rate limiter, so a baseline that
            // never advances leaves the one-hour floor silently disengaged.
            // Measured after the swap and reopen, so the numbers describe the
            // graph that is now live rather than the one just retired.
            if let Some(store) = prism.graph_store() {
                if let Some(stats) = crate::graph::compaction::table_page_stats(
                    &store,
                    crate::graph::compaction::ACCOUNTED_TABLES,
                ) {
                    crate::graph::compaction::stamp_compaction_baseline(&infigraph_dir, &stats);
                }
            }
            if let (Some(refusal), Some(retired)) = (&retired_refusal, &retired_path) {
                eprintln!(
                    "[daemon] full-reindex: discarding the retired graph {} -- it was past its \
                     growth guard, so it is no restore point worth its disk (#175): {refusal}",
                    retired.display()
                );
                crate::quarantine::discard_set_aside(retired);
            }

            // Reconcile embeddings against the NEW graph -- update_embeddings
            // queries the live symbol set and prunes anything not in it, so
            // this converges embeddings.bin to the rebuilt graph regardless
            // of whether it was wiped first (it wasn't, deliberately).
            if let Some(backend) = prism.backend() {
                if let Err(e) = crate::embed::update_embeddings(backend, root, &[]) {
                    eprintln!("[daemon] full-reindex: embedding update failed: {e}");
                }
            }
            answer_all(
                replies,
                WriteResult::FullReindexOk {
                    total_files: indexed_files,
                    indexed_files,
                    detected_languages: detected_languages.clone(),
                },
            );
            (Some(guard), Some(detected_languages))
        }
        Err(reopen_err) => {
            // Say what actually happened to the graph, per verdict. The
            // old wording announced a quarantine unconditionally, which
            // was already untrue on the lock-failure path and is untrue
            // for every healthy image now that one is possible.
            let disposition = match swap_reopen {
                Some(SwapReopen::Quarantined { rollback_note }) => format!(
                    "the graph opens neither with its WAL nor without it, so it was \
                     quarantined as corruption evidence; {rollback_note}"
                ),
                Some(SwapReopen::GraphIsHealthy) => format!(
                    "a fresh probe process opened AND scanned the swapped-in graph at {} \
                     successfully -- it is not corrupt, and it is still live. Something \
                     transient outlasted two reopen attempts here; refusing to quarantine a \
                     healthy graph. Retry the reindex, or restart the daemon.",
                    live_path.display()
                ),
                Some(SwapReopen::Undecided { note }) => note,
                // Unreachable: `swap_reopen` is set on every path that can
                // leave `reopened` an Err.
                None => "no verdict was reached".to_string(),
            };
            eprintln!(
                "[daemon] full-reindex: swapped-in graph failed to reopen: {reopen_err:#} -- \
                 {disposition}"
            );
            answer_all(
                replies,
                WriteResult::Err {
                    message: format!(
                        "full reindex swap completed but the new graph failed to reopen: \
                     {reopen_err:#}. {disposition}"
                    ),
                },
            );
            (Some(guard), None)
        }
    }
}

/// What became of a graph the daemon swapped in but could not reopen.
#[derive(Debug)]
enum SwapReopen {
    /// A fresh process opens the graph, so our own reopen failed for a
    /// reason that had nothing to do with the image. Nothing was moved
    /// aside and the rebuilt graph is still live; the caller should try
    /// reopening once more (#148).
    GraphIsHealthy,
    /// The graph opens neither with its WAL nor without it. It has been
    /// filed as corruption evidence and the prior live graph rolled back
    /// into place; the note describes how that rollback went.
    Quarantined { rollback_note: String },
    /// The lock guarding those renames could not be taken, so no verdict
    /// was reached and nothing was moved aside.
    Undecided { note: String },
}

/// `finish_full_reindex` swapped a freshly built graph in and then could not
/// reopen it. Decide what that means for the image and act on it: quarantine
/// it as verified-bad (R3.1.2) and roll the prior live graph back into place
/// rather than leaving a broken graph live or the project graph-less.
///
/// Takes `graph.lock` itself for those renames -- no `GraphStore::open`
/// happens here, so there is no deadlock risk against the lock
/// `finish_full_reindex` dropped before reopening. Without it a concurrent
/// single-file write could race the rollback, the same class of gap
/// `full_reindex_wipe` closes on the local path.
fn recover_or_quarantine_swapped_in_graph(
    infigraph_dir: &Path,
    graph_name: &str,
    live_path: &Path,
    retired_path: &Option<PathBuf>,
) -> SwapReopen {
    recover_or_quarantine_swapped_in_graph_with(
        infigraph_dir,
        graph_name,
        live_path,
        retired_path,
        crate::probe::graph_opens,
    )
}

/// [`recover_or_quarantine_swapped_in_graph`] with the health probe
/// injected. A test binary must never reach the real probe: `current_exe()`
/// there is libtest's harness, which re-runs the whole suite instead of
/// probing (see [`crate::probe`]).
fn recover_or_quarantine_swapped_in_graph_with(
    infigraph_dir: &Path,
    graph_name: &str,
    live_path: &Path,
    retired_path: &Option<PathBuf>,
    probe: impl Fn(&Path) -> crate::probe::Probe,
) -> SwapReopen {
    match crate::lockfile::acquire(
        &crate::graph::db_lock_path(live_path),
        "full-reindex-rollback",
        std::time::Duration::from_secs(5),
    ) {
        Ok(_lock) => {
            // Ask the same question the other two quarantine sites ask,
            // through the same verdict type, rather than inferring
            // corruption from the one open that happened to fail here.
            // Only `NotRecoverable` permits a quarantine; the other two
            // outcomes mean the image is fine and the caller may retry.
            let verdict = crate::quarantine::try_recover_by_setting_wal_aside_with(
                infigraph_dir,
                graph_name,
                probe,
            );
            if verdict.is_usable() {
                return SwapReopen::GraphIsHealthy;
            }
            if verdict == crate::quarantine::WalRecovery::Indeterminate {
                return SwapReopen::Undecided {
                    note: "the probe that decides the swapped-in graph's fate gave no verdict \
                           (its `[graph] probe of` line says why); nothing was quarantined"
                        .to_string(),
                };
            }
            debug_assert!(verdict.permits_quarantine());
            let _ = crate::quarantine::quarantine_graph(infigraph_dir, graph_name);
            SwapReopen::Quarantined {
                rollback_note: roll_back_to_retired(live_path, retired_path),
            }
        }
        Err(e) => SwapReopen::Undecided {
            note: format!(
                "could not acquire the graph lock to roll back: {e:#} -- manual recovery needed"
            ),
        },
    }
}

/// Attempt to restore the graph `retire_previous_graph` moved aside (see
/// `finish_full_reindex`'s `retired_path`) back to `live_path`, after
/// either the swap-in rename failed or the swapped-in graph failed to
/// reopen. Returns a human-readable note for both the daemon log and the
/// `WriteResult` error message.
fn roll_back_to_retired(live_path: &Path, retired_path: &Option<PathBuf>) -> String {
    match retired_path {
        Some(prev) if prev.exists() => match std::fs::rename(prev, live_path) {
            Ok(()) => "the prior live graph was restored".to_string(),
            Err(e) => format!(
                "the prior live graph at {} could NOT be restored: {e:#} -- manual recovery needed",
                prev.display()
            ),
        },
        Some(prev) => format!(
            "no prior graph to restore from (expected at {}, already gone)",
            prev.display()
        ),
        None => "there was no prior graph to restore (this was a from-scratch build)".to_string(),
    }
}

/// What became of one write the coordinator tried to route.
enum Routed {
    /// Queued, joined, served, or already answered.
    Done,
    /// Background work the loop must track and reap.
    Started(PendingWork),
    /// Cannot start yet (busy, backing off): deferred again, in order.
    NotYet(WriteRequest, WriteReply),
}

/// Routes one write (#204): the four index-shaped variants join the shared
/// queue with their reply as a waiter; `FullReindex` and `ScipImport` start
/// background work (or join the running rebuild, #164); `IndexDocs` runs on
/// the docs handle's background task (one at a time); everything else is
/// served under `index.lock` on this thread (`serve_request_locked`).
#[allow(clippy::too_many_arguments)]
fn route_write<MR>(
    root: &Path,
    request: WriteRequest,
    reply: WriteReply,
    queue: &Arc<Mutex<crate::daemon::queue::IndexWorkQueue>>,
    registry: &Arc<crate::lang::LanguageRegistry>,
    make_registry: &MR,
    held: &mut HeldPrism,
    reopen_backoff: &mut ReopenBackoff,
    drain_in_flight: bool,
    full_reindex_in_flight: &mut Option<PendingFullReindex>,
    drain_rt: &tokio::runtime::Runtime,
    daemon_token: &CancellationToken,
    scip_import_in_flight: bool,
    docs: Option<&Arc<dyn DocsHandle>>,
    docs_write_in_flight: bool,
    reindex_gate: &mut reindex_gate::ReindexGate,
    job_gate: &mut job_gate::JobGate,
) -> Routed
where
    MR: Fn() -> Result<crate::lang::LanguageRegistry>,
{
    use crate::daemon::queue::{Waiter, WaiterKind};

    // Each queue arm holds the queue lock across its items-plus-waiter pair,
    // so a drain scheduled concurrently can never take the items without
    // the waiter that's blocked on them (which would leave that client
    // waiting for a reply no later drain owes it).
    match request {
        WriteRequest::Index { paths: None } => {
            let mut q = queue.lock().unwrap();
            q.mark_whole_project();
            q.add_waiter(Waiter {
                kind: WaiterKind::Index,
                use_learned: false,
                reply,
                paths: None,
            });
            Routed::Done
        }
        WriteRequest::Index { paths: Some(paths) } => {
            let mut q = queue.lock().unwrap();
            let mut rel_paths = Vec::with_capacity(paths.len());
            for p in paths {
                // `p` may be absolute -- `CodeIndex::index_file`/`index_files`
                // both forward the caller's path verbatim (absolute paths are
                // an explicitly documented option), and `extract_paths` joins
                // it onto `root` unnormalized, which for an absolute path is
                // a no-op join that leaves it absolute.
                let rel = p
                    .strip_prefix(root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| p.to_string_lossy().replace('\\', "/"));
                q.add_raw(rel.clone());
                rel_paths.push(rel);
            }
            q.add_waiter(Waiter {
                kind: WaiterKind::Index,
                use_learned: false,
                reply,
                paths: Some(rel_paths),
            });
            Routed::Done
        }
        WriteRequest::UpsertFilesBulk {
            extractions_path,
            only_changed,
            resolve_too,
            // `existing_hashes_empty` is a snapshot the client captured when
            // it built this request; `execute_drain` recomputes the same
            // flag at actual drain time, from the backend's live file-hash
            // state -- strictly fresher, especially once other producers'
            // work has been folded into the same drain. Dropped
            // deliberately, not an oversight.
            ..
        } => {
            match crate::daemon_protocol::read_extractions_json(&extractions_path) {
                Ok(extractions) => {
                    let mut q = queue.lock().unwrap();
                    let rel_paths: Vec<String> =
                        extractions.iter().map(|e| e.file.clone()).collect();
                    for extraction in extractions {
                        if only_changed {
                            q.add_structured_if_changed(extraction);
                        } else {
                            q.add_structured(extraction);
                        }
                    }
                    q.add_waiter(Waiter {
                        kind: if resolve_too {
                            WaiterKind::UpsertAndResolve
                        } else {
                            WaiterKind::UpsertFilesBulk
                        },
                        use_learned: false,
                        reply,
                        paths: Some(rel_paths),
                    });
                    drop(q);
                    std::fs::remove_file(&extractions_path).ok();
                }
                Err(e) => reply.send(unreadable_sidecar(&extractions_path, &e)),
            }
            Routed::Done
        }
        WriteRequest::RemoveFiles { files } => {
            let mut q = queue.lock().unwrap();
            let rel_paths = files.clone();
            for f in files {
                q.add_removal(f);
            }
            q.add_waiter(Waiter {
                kind: WaiterKind::RemoveFiles,
                use_learned: false,
                reply,
                paths: Some(rel_paths),
            });
            Routed::Done
        }
        WriteRequest::ResolveCalls {
            extractions_path,
            use_learned,
        } => {
            match crate::daemon_protocol::read_extractions_json(&extractions_path) {
                Ok(extractions) => {
                    let mut q = queue.lock().unwrap();
                    for extraction in extractions {
                        q.add_resolve_only(extraction);
                    }
                    q.add_waiter(Waiter {
                        kind: WaiterKind::ResolveCalls,
                        use_learned,
                        reply,
                        // ResolveCalls replies carry `ResolveStats` (call-edge
                        // counts), not a file count -- not path-attributable
                        // the way Index/UpsertFilesBulk/RemoveFiles are.
                        paths: None,
                    });
                    drop(q);
                    std::fs::remove_file(&extractions_path).ok();
                }
                Err(e) => reply.send(unreadable_sidecar(&extractions_path, &e)),
            }
            Routed::Done
        }
        // #164: only one rebuild, ever. One already running answers this
        // request too; a second would rebuild the same tree again, and any
        // file that changes meanwhile reaches the graph through the watcher.
        WriteRequest::FullReindex => match full_reindex_in_flight.as_mut() {
            Some(running) => {
                running.join(reply);
                Routed::Done
            }
            None => match try_start_full_reindex(
                root,
                reply,
                queue,
                make_registry,
                drain_in_flight,
                drain_rt,
                daemon_token,
                reindex_gate,
            ) {
                Ok(Some(p)) => Routed::Started(PendingWork::FullReindex(p)),
                Ok(None) => Routed::Done,
                Err(reply) => Routed::NotYet(WriteRequest::FullReindex, reply),
            },
        },
        WriteRequest::ScipImport {
            scip_path,
            enriched_ast_generation,
        } => match try_start_scip_import(
            root,
            reply,
            &scip_path,
            enriched_ast_generation,
            registry,
            held,
            reopen_backoff,
            drain_in_flight,
            full_reindex_in_flight.is_some(),
            scip_import_in_flight,
            drain_rt,
            daemon_token,
            job_gate,
        ) {
            Ok(Some(p)) => Routed::Started(PendingWork::ScipImport(p)),
            Ok(None) => Routed::Done,
            Err(reply) => Routed::NotYet(
                WriteRequest::ScipImport {
                    scip_path,
                    enriched_ast_generation,
                },
                reply,
            ),
        },
        docs_write @ (WriteRequest::IndexDocs { .. }
        | WriteRequest::IndexDocPaths { .. }
        | WriteRequest::AckDocEntries { .. }) => {
            match try_start_docs_write(
                docs,
                docs_write,
                reply,
                docs_write_in_flight,
                drain_rt,
                daemon_token,
            ) {
                Ok(Some(p)) => Routed::Started(PendingWork::DocsWrite(p)),
                Ok(None) => Routed::Done,
                Err((request, reply)) => Routed::NotYet(request, reply),
            }
        }
        // Deferred while this worktree's view is being refilled in place,
        // for the reason the SCIP reconcile is: it prunes against the graph.
        embed @ WriteRequest::UpdateEmbeddings { .. }
            if full_reindex_in_flight
                .as_ref()
                .is_some_and(|rebuild| rebuild.in_place) =>
        {
            Routed::NotYet(embed, reply)
        }
        embed @ WriteRequest::UpdateEmbeddings { .. } => {
            match serve_embeddings_unlocked(root, &embed, reply, registry, held, reopen_backoff) {
                Ok(()) => Routed::Done,
                Err(reply) => Routed::NotYet(embed, reply),
            }
        }
        other => match serve_request_locked(
            root,
            &other,
            reply,
            registry,
            held,
            reopen_backoff,
            drain_in_flight,
        ) {
            Ok(()) => Routed::Done,
            Err(reply) => Routed::NotYet(other, reply),
        },
    }
}

fn unreadable_sidecar(path: &Path, e: &anyhow::Error) -> WriteResult {
    WriteResult::Err {
        message: format!(
            "could not read the write's sidecar {}: {e:#}",
            path.display()
        ),
    }
}

/// At shutdown: close the port, and answer every write that has not started
/// -- still in the channel, deferred, or queued for a drain -- with
/// `SHUTTING_DOWN`, rather than leaving `Drop` to say `DROPPED` (#204).
fn answer_pending_writes(
    port_rx: mpsc::Receiver<coordinator_port::PortMsg>,
    deferred: &mut VecDeque<(WriteRequest, WriteReply)>,
    queue: &Arc<Mutex<crate::daemon::queue::IndexWorkQueue>>,
) {
    let shutting_down = || WriteResult::Err {
        message: coordinator_port::SHUTTING_DOWN.to_string(),
    };
    for msg in port_rx.try_iter() {
        // A control message's reply sender drops here, which its thread
        // already reports as shutting down.
        if let coordinator_port::PortMsg::Write { reply, .. } = msg {
            reply.send(shutting_down());
        }
    }
    drop(port_rx);
    for (_, reply) in deferred.drain(..) {
        reply.send(shutting_down());
    }
    let queued = queue.lock().unwrap_or_else(|e| e.into_inner()).drain();
    for waiter in queued.waiters {
        waiter.reply.send(shutting_down());
    }
}

/// Remove deferred writes whose clients have disconnected (#204 D3),
/// returning how many.
fn drop_gone(deferred: &mut VecDeque<(WriteRequest, WriteReply)>) -> usize {
    let before = deferred.len();
    deferred.retain(|(_, reply)| !reply.is_gone());
    before - deferred.len()
}

/// How often the daemon answers file-drop requests from pre-#204 clients.
/// Well under the 30s those clients wait for control and the minutes they
/// wait for writes, so they fail fast instead of timing out.
const LEGACY_SWEEP_INTERVAL: Duration = Duration::from_secs(2);

/// Age past which a write sidecar is assumed orphaned by a client that died
/// before the daemon read it. Matches the SCIP scratch backstop.
const SIDECAR_STALE_AFTER: Duration = Duration::from_secs(6 * 3600);

/// What one legacy sweep found.
#[derive(Debug, Default)]
struct LegacySweep {
    /// Pre-#204 client requests answered with an error.
    refused: usize,
    /// A pre-#204 daemon left its own rebuild request (compaction or
    /// auto-recovery), which is kept as a rebuild rather than refused.
    rebuild_wanted: bool,
}

/// The names a pre-#204 daemon gave its own rebuild requests.
const LEGACY_INTERNAL_REQUESTS: [&str; 2] = ["compaction.request", "auto-recovery.request"];

/// Answer every file-drop request a pre-#204 client left in `requests/` with
/// an error naming this build, and remove it with its sidecars (#204 D5). A
/// pre-#204 daemon's own rebuild requests are not a client's: they become a
/// rebuild, so an upgrade does not lose one. Remove one release after #204
/// ships: by then no such client or daemon remains.
fn refuse_legacy_requests(infigraph_dir: &Path) -> LegacySweep {
    let mut sweep = LegacySweep::default();
    let dir = infigraph_dir.join("requests");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return sweep;
    };
    let result = WriteResult::Err {
        message: format!(
            "this daemon (build {}) no longer accepts file-drop requests; restart the client \
             (MCP: /mcp reconnect)",
            crate::build_hash()
        ),
    };
    let json = serde_json::to_string(&result).expect("WriteResult::Err always serializes");
    let requests: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "request"))
        .collect();
    for path in requests {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if LEGACY_INTERNAL_REQUESTS.contains(&name) {
            sweep.rebuild_wanted = true;
        } else {
            let _ = crate::daemon_protocol::write_atomic(&path.with_extension("result"), &json);
            sweep.refused += 1;
        }
        std::fs::remove_file(&path).ok();
        remove_legacy_sidecars(&dir, &path);
    }
    sweep
}

/// Remove a legacy request's sidecars (`<name>.extractions.json`,
/// `<name>.edges.arrow`, `<name>.data.json`) -- every file sharing its
/// name, except the reply its client may still read.
fn remove_legacy_sidecars(dir: &Path, request: &Path) {
    let Some(stem) = request.file_stem().and_then(|s| s.to_str()) else {
        return;
    };
    let prefix = format!("{stem}.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && !name.ends_with(".result") {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

/// Answers a `WatchControl` request. Same `write_atomic`/`WriteResult`
/// shape every other reply in this module uses; the counts are zero because
/// watch-control moves no files through the graph.
/// What a `Control` request does to this daemon's watch roles. `Daemon`'s
/// Stop/Restart only answer `Ok` here; the caller ends the loop.
fn apply_watch_control(
    role: WatchRole,
    action: WatchAction,
    code_watch: &mut CodeWatch,
    docs: Option<&Arc<dyn DocsHandle>>,
) -> std::result::Result<(), String> {
    match role {
        WatchRole::Code => {
            // `drive` takes two closures over one `&mut CodeWatch`; a
            // `RefCell` lends it to whichever runs.
            let code_watch = std::cell::RefCell::new(code_watch);
            action.drive(
                || code_watch.borrow_mut().stop(),
                || code_watch.borrow_mut().start(),
            );
            Ok(())
        }
        WatchRole::Docs => match docs {
            Some(handle) => handle.control(action),
            None => Err("this watcher does not own a doc-watch loop to control".to_string()),
        },
        // Only the process's own exit is expressible here: `Start`
        // is meaningless (you are talking to a daemon, so one
        // exists), and a real `Restart` is the *client's* job --
        // this process can only stop itself. Both stop; the reply
        // is written before cancelling so the caller still gets it.
        WatchRole::Daemon => match action {
            WatchAction::Stop | WatchAction::Restart => Ok(()),
            _ => Err("Control { role: Daemon } only supports Stop/Restart".to_string()),
        },
    }
}

fn is_daemon_stop(
    role: WatchRole,
    action: WatchAction,
    outcome: &std::result::Result<(), String>,
) -> bool {
    matches!(
        (role, action, outcome),
        (
            WatchRole::Daemon,
            WatchAction::Stop | WatchAction::Restart,
            Ok(())
        )
    )
}

/// Publish the watch roles' state for `Status`. Cheap: two atomics; the
/// policy is read by the caller only when it can have changed.
fn publish_roles(
    state: &coordinator_port::DaemonState,
    code_watch: &CodeWatch,
    docs: Option<&Arc<dyn DocsHandle>>,
    policy: [bool; 2],
) {
    state.set_role(
        WatchRole::Code,
        coordinator_port::role_state(code_watch.is_running(), policy[0]),
    );
    state.set_role(
        WatchRole::Docs,
        match docs {
            Some(d) => coordinator_port::role_state(d.is_running(), policy[1]),
            None => crate::daemon::read_protocol::RoleState::NotOwned,
        },
    );
}

fn read_policy(root: &Path) -> [bool; 2] {
    [
        config::watch_enabled_at(root, "watch"),
        config::watch_enabled_at(root, "watch_docs"),
    ]
}

/// Returns true if the file has any resolved dependency edges to/from symbols in other files.
fn has_cross_file_calls(prism: &CodeIndex, rel_path: &str) -> bool {
    let backend = match prism.backend() {
        Some(b) => b,
        None => return false,
    };
    let escaped = rel_path.replace('\'', "\\'");
    let Ok(rel) = crate::graph::schema::dependency_rel_types(|q| backend.raw_query(q)) else {
        return false;
    };
    let in_view_out = backend.scope().holds_all(&["a", "r"]);
    let in_view_in = backend.scope().holds_all(&["b", "r"]);
    let q = format!(
        "MATCH (a:Symbol)-[r:{rel}]->(b:Symbol) WHERE a.file = '{escaped}' AND b.file <> '{escaped}' AND {in_view_out} RETURN count(*) LIMIT 1"
    );
    if let Ok(result) = backend.raw_query(&q) {
        if let Some(row) = result.first() {
            if let Some(val) = row.first() {
                if val.to_string().parse::<u64>().unwrap_or(0) > 0 {
                    return true;
                }
            }
        }
    }
    let q2 = format!(
        "MATCH (a:Symbol)-[r:{rel}]->(b:Symbol) WHERE b.file = '{escaped}' AND a.file <> '{escaped}' AND {in_view_in} RETURN count(*) LIMIT 1"
    );
    if let Ok(result) = backend.raw_query(&q2) {
        if let Some(row) = result.first() {
            if let Some(val) = row.first() {
                return val.to_string().parse::<u64>().unwrap_or(0) > 0;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scip_embeddings_wait_for_the_imports_of_a_cycle_to_stop() {
        let ago = |secs: u64| {
            std::time::Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap()
        };
        // Nothing imported: nothing is due.
        assert!(!scip_embeddings_due(None, false));
        // Just imported, or still importing the next indexer's output: wait.
        assert!(!scip_embeddings_due(Some(ago(1)), false));
        assert!(!scip_embeddings_due(Some(ago(3600)), true));
        // Settled: one reconcile for the whole cycle.
        assert!(scip_embeddings_due(Some(ago(31)), false));
    }
    use protobuf::Message as _;

    /// Everything `route_write` needs, for tests that route
    /// requests without a coordinator loop.
    struct Router {
        root: PathBuf,
        queue: Arc<Mutex<crate::daemon::queue::IndexWorkQueue>>,
        held: HeldPrism,
        drain_rt: tokio::runtime::Runtime,
        daemon_token: CancellationToken,
        registry: Arc<crate::lang::LanguageRegistry>,
        backoff: ReopenBackoff,
        full_reindex: Option<PendingFullReindex>,
        docs: Option<Arc<dyn DocsHandle>>,
        docs_write: Option<PendingDocsWrite>,
        gate: reindex_gate::ReindexGate,
        jobs: job_gate::JobGate,
    }

    impl Router {
        fn new(root: &Path) -> Self {
            let queue = Arc::new(Mutex::new(crate::daemon::queue::IndexWorkQueue::new()));
            let daemon_token = CancellationToken::new();
            let registry = Arc::new(crate::lang::LanguageRegistry::new());
            Self {
                root: root.to_path_buf(),
                queue,
                held: HeldPrism::new(),
                drain_rt: tokio::runtime::Runtime::new().unwrap(),
                daemon_token,
                registry,
                backoff: ReopenBackoff::new(),
                full_reindex: None,
                docs: None,
                docs_write: None,
                gate: reindex_gate::ReindexGate::with(None),
                jobs: job_gate::JobGate::with(None),
            }
        }

        fn with_docs(root: &Path, docs: Arc<dyn DocsHandle>) -> Self {
            let mut router = Self::new(root);
            router.docs = Some(docs);
            router
        }

        /// Route one write. A `FullReindex` it starts is kept as the
        /// in-flight rebuild, exactly as the coordinator loop keeps it.
        fn route(&mut self, request: WriteRequest, reply: WriteReply) -> Routed {
            let routed = route_write(
                &self.root,
                request,
                reply,
                &self.queue,
                &self.registry,
                &|| Ok(crate::lang::LanguageRegistry::new()),
                &mut self.held,
                &mut self.backoff,
                false,
                &mut self.full_reindex,
                &self.drain_rt,
                &self.daemon_token,
                false,
                self.docs.as_ref(),
                self.docs_write.is_some(),
                &mut self.gate,
                &mut self.jobs,
            );
            match routed {
                Routed::Started(PendingWork::FullReindex(p)) => {
                    self.full_reindex = Some(p);
                    Routed::Done
                }
                Routed::Started(PendingWork::DocsWrite(p)) => {
                    self.docs_write = Some(p);
                    Routed::Done
                }
                other => other,
            }
        }

        /// `route`, with a fresh reply whose receiver the test keeps.
        fn route_new(
            &mut self,
            request: WriteRequest,
        ) -> (Routed, std::sync::mpsc::Receiver<WriteResult>) {
            let (reply, rx) = WriteReply::channel();
            (self.route(request, reply), rx)
        }
    }

    /// #150: with every machine-wide reindex slot taken, a `FullReindex` is
    /// not started and not refused: it goes back to the deferred queue,
    /// having taken no lock, and starts once a slot is free. The slot is
    /// then held for as long as the rebuild is in flight.
    #[test]
    fn a_full_reindex_waits_for_a_slot_without_taking_a_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        let slots = tempfile::tempdir().unwrap();
        let pool = crate::slots::SlotPool::new(slots.path().join("slots"), 1);
        let another_daemon = pool.try_claim().unwrap().unwrap();

        let mut router = Router::new(root);
        router.gate = reindex_gate::ReindexGate::with(Some(pool.clone()));

        let (routed, _rx) = router.route_new(WriteRequest::FullReindex);
        assert!(
            matches!(routed, Routed::NotYet(WriteRequest::FullReindex, _)),
            "a rebuild with no slot free must wait in the deferred queue"
        );
        assert!(router.full_reindex.is_none());
        // Nothing was locked while it waits: the index operation is free.
        assert!(
            matches!(
                begin_index_op(root, "test", Duration::ZERO),
                Ok(IndexOpOutcome::Acquired(_))
            ),
            "waiting for a slot took index.lock"
        );

        drop(another_daemon);
        let (routed, _rx) = router.route_new(WriteRequest::FullReindex);
        assert!(matches!(routed, Routed::Done), "it did not start");
        assert!(router.full_reindex.is_some());
        assert!(
            pool.try_claim().unwrap().is_none(),
            "the running rebuild does not hold the slot"
        );

        // Reaped: the slot goes back with the pending rebuild.
        let pending = router.full_reindex.take().unwrap();
        let _ = router.drain_rt.block_on(pending.task.join());
        drop(pending.replies);
        drop(pending._slot);
        assert!(pool.try_claim().unwrap().is_some());
    }

    /// #166: a store `clear` released must not be reopened over while
    /// something still holds it -- two `Database`s on one file in a process
    /// (#149). The wait ends as soon as the last other holder drops it, and
    /// gives up with an error, rather than opening anyway, when it never does.
    /// #165: a graph file swapped under the daemon's held handle is noticed,
    /// so the coordinator can let go of the unlinked one; an untouched graph,
    /// and a released handle, are not.
    #[cfg(not(windows))]
    #[test]
    fn a_graph_replaced_under_the_held_handle_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut held = HeldPrism::new();
        watch_db(root, &registry, &mut held).unwrap();
        let graph = graph_path(root);
        assert!(
            !held.graph_replaced(&graph),
            "nothing has touched the graph yet"
        );

        // What a local-backend `index --full` amounts to: another file now
        // answers to the same path.
        let aside = root.join(crate::graph::names::ASIDE);
        std::fs::rename(&graph, &aside).unwrap();
        std::fs::copy(&aside, &graph).unwrap();
        assert!(held.graph_replaced(&graph));

        poison_watch_db(&mut held);
        assert!(
            !held.graph_replaced(&graph),
            "a released handle pins nothing"
        );
    }

    /// Two coordinators of one process on the graph their worktrees share
    /// hold one store. When one of them lets go of it for cause, the other
    /// has to let go too, or the first waits for a close that never comes.
    #[cfg(not(windows))]
    #[test]
    fn a_handle_one_coordinator_retires_is_let_go_by_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut one = HeldPrism::on_shared_store();
        let mut other = HeldPrism::on_shared_store();
        let first = watch_db(root, &registry, &mut one)
            .unwrap()
            .graph_store()
            .unwrap();
        let same = watch_db(root, &registry, &mut other)
            .unwrap()
            .graph_store()
            .unwrap();
        assert!(
            Arc::ptr_eq(&first, &same),
            "one store per file in a process"
        );
        drop((first, same));
        assert!(!other.store_retired());

        poison_watch_db(&mut one);
        assert!(other.store_retired(), "the other holder is not told");

        // Until the other lets go, the first is refused at once: its loop
        // has requests to answer and is not parked on the wait, nobody new
        // is handed the retired store, and the refusal is no fault of the
        // graph's.
        let graph = graph_path(root);
        let file = path_identity(&graph);
        let asked = std::time::Instant::now();
        let refused = watch_db(root, &registry, &mut one)
            .err()
            .expect("the store is still open in the other coordinator");
        assert!(
            crate::graph::shared::is_held_retired(&refused),
            "{refused:#}"
        );
        let late = open_transient(root, &registry)
            .err()
            .expect("a late opener joined the retired store, or opened a second one");
        assert!(crate::graph::shared::is_held_retired(&late), "{late:#}");
        assert!(crate::graph::store::is_refused_open(&late));
        assert!(asked.elapsed() < Duration::from_secs(2), "it waited");
        assert_eq!(path_identity(&graph), file, "the graph was set aside");
        assert!(
            fault::live_fault(&root.join(".infigraph")).is_none(),
            "a wait inside the process was recorded as a fault"
        );

        // The other coordinator's next read or write lets go of the retired
        // handle first and opens the graph afresh; the first then joins it.
        let fresh = watch_db(root, &registry, &mut other)
            .unwrap()
            .graph_store()
            .unwrap();
        assert!(!fresh.is_retired(), "the reopen got the retired store back");
        let joined = watch_db(root, &registry, &mut one)
            .unwrap()
            .graph_store()
            .unwrap();
        assert!(Arc::ptr_eq(&fresh, &joined));
    }

    /// Letting go of a handle to free memory says nothing against it: the
    /// other coordinator keeps it, and the first gets it back without a wait.
    #[cfg(not(windows))]
    #[test]
    fn a_handle_released_while_idle_is_joined_again_without_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut one = HeldPrism::on_shared_store();
        let mut other = HeldPrism::on_shared_store();
        watch_db(root, &registry, &mut one).unwrap();
        let kept = watch_db(root, &registry, &mut other)
            .unwrap()
            .graph_store()
            .unwrap();

        one.release();
        assert!(!other.store_retired());
        let asked = std::time::Instant::now();
        let again = watch_db(root, &registry, &mut one)
            .unwrap()
            .graph_store()
            .unwrap();
        assert!(asked.elapsed() < Duration::from_secs(5), "it waited");
        assert!(Arc::ptr_eq(&kept, &again));
    }

    /// A coordinator with its graph to itself marks nothing: whoever else
    /// holds its store (a read in flight) goes on as before.
    #[cfg(not(windows))]
    #[test]
    fn a_lone_coordinator_retires_no_store() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut held = HeldPrism::new();
        let store = watch_db(root, &registry, &mut held)
            .unwrap()
            .graph_store()
            .unwrap();
        poison_watch_db(&mut held);
        assert!(!store.is_retired());
    }

    #[test]
    fn a_released_store_still_held_elsewhere_blocks_a_reopen_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::graph::GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap(),
        );
        let mut held = HeldPrism::new();
        held.retired = Some(Arc::downgrade(&store));

        let err = held
            .wait_for_retired_store(Duration::from_millis(200))
            .expect_err("a store still held elsewhere must block the reopen");
        assert!(err.to_string().contains("still held by 1"), "{err}");
        assert!(held.retired.is_some(), "a failed wait keeps watching it");

        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(store);
        });
        held.wait_for_retired_store(Duration::from_secs(10))
            .expect("the wait must end once the last holder drops the store");
        assert!(held.retired.is_none());
        holder.join().unwrap();
    }

    const WRITER_HELPER_ROOT: &str = "INFIGRAPH_TEST_WRITER_HELPER_ROOT";
    const WRITER_HELPER_IDENTIFIED: &str = "INFIGRAPH_TEST_WRITER_HELPER_IDENTIFIED";
    const WRITER_HELPER_READY: &str = "writer-helper.ready";
    const WRITER_HELPER_RELEASE: &str = "writer-helper.release";

    /// Waits for `path` to appear, failing once `budget` is spent. A handshake
    /// with a child process, not a guess at how long it takes.
    fn wait_for_file(path: &Path, budget: Duration) {
        let deadline = std::time::Instant::now() + budget;
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The child the writer-wait tests run. It is not a test of its own: it does
    /// nothing unless `WRITER_HELPER_ROOT` is set. When it runs, it opens the
    /// graph as its writer and, if `WRITER_HELPER_IDENTIFIED` is set, names
    /// itself in `index.lock` as a `scip-enrich` does. It holds both until the
    /// test writes `WRITER_HELPER_RELEASE`.
    #[test]
    fn writer_wait_helper_process() {
        let Some(root) = std::env::var_os(WRITER_HELPER_ROOT) else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut held = HeldPrism::new();
        let _writer =
            reopen_watch_db(&root, &registry, &mut held).expect("the helper opens the graph");
        let _identity = std::env::var_os(WRITER_HELPER_IDENTIFIED).map(|_| {
            crate::lockfile::try_acquire(&crate::ops::index_lock_path(&root), "scip-enrich")
                .expect("index.lock can be taken")
                .expect("index.lock is free")
        });
        std::fs::write(root.join(WRITER_HELPER_READY), b"").unwrap();
        wait_for_file(&root.join(WRITER_HELPER_RELEASE), Duration::from_secs(120));
    }

    fn spawn_writer_holder(root: &Path, identified: bool) -> std::process::Child {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "daemon::tests::writer_wait_helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(WRITER_HELPER_ROOT, root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        if identified {
            cmd.env(WRITER_HELPER_IDENTIFIED, "1");
        }
        let child = cmd.spawn().expect("spawn the writer helper");
        wait_for_file(&root.join(WRITER_HELPER_READY), Duration::from_secs(120));
        child
    }

    /// A live, identified writer: the daemon's open waits for it. Nothing is
    /// latched while it holds the graph, the wait names it, and the wait
    /// clears on the open that succeeds after it has gone.
    #[test]
    fn a_live_identified_writer_is_waited_for_not_latched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let infigraph_dir = root.join(".infigraph");
        let mut writer = spawn_writer_holder(root, true);

        let mut held = HeldPrism::new();
        assert!(
            reopen_watch_db(root, &registry, &mut held).is_err(),
            "the graph is held, so the open must fail"
        );
        assert!(
            fault::live_fault(&infigraph_dir).is_none(),
            "a live writer must not latch OpenFailed"
        );
        let notices = crate::degraded::live::for_root(root);
        let wait = notices
            .iter()
            .find(|n| n.key == crate::degraded::GRAPH_HELD_BY_WRITER)
            .expect("the wait is reported as a live degraded mode");
        assert!(
            wait.message
                .contains(&format!("scip-enrich (PID {}), held", writer.id())),
            "the wait names the holder: {}",
            wait.message
        );

        std::fs::write(root.join(WRITER_HELPER_RELEASE), b"").unwrap();
        assert!(writer.wait().unwrap().success(), "the helper exits cleanly");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while let Err(e) = reopen_watch_db(root, &registry, &mut held) {
            assert!(
                std::time::Instant::now() < deadline,
                "the open never succeeded after the holder exited: {e:#}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            crate::degraded::live::for_root(root)
                .iter()
                .all(|n| n.key != crate::degraded::GRAPH_HELD_BY_WRITER),
            "the wait clears on the open that succeeds"
        );
        assert!(fault::live_fault(&infigraph_dir).is_none());
    }

    /// A writer no live identity names -- here, an `index.lock` payload for a
    /// pid that is gone -- is not a wait: today's latch still happens.
    #[test]
    fn an_unidentified_writer_still_latches_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let infigraph_dir = root.join(".infigraph");
        let mut writer = spawn_writer_holder(root, false);
        let stale = crate::lockfile::LockInfo {
            pid: 0x7fff_fff0,
            role: "scip-enrich".to_string(),
            build_hash: "stale".to_string(),
            acquired_at: 1,
            last_heartbeat: 1,
            holder_started_at: 1,
        };
        std::fs::write(
            crate::ops::index_lock_path(root),
            serde_json::to_string(&stale).unwrap(),
        )
        .unwrap();

        let mut held = HeldPrism::new();
        assert!(reopen_watch_db(root, &registry, &mut held).is_err());
        assert!(
            fault::live_fault(&infigraph_dir).is_some(),
            "a writer no live identity names latches OpenFailed, as before"
        );
        assert!(
            crate::degraded::live::for_root(root)
                .iter()
                .all(|n| n.key != crate::degraded::GRAPH_HELD_BY_WRITER),
            "an unidentified writer is not reported as a wait"
        );

        std::fs::write(root.join(WRITER_HELPER_RELEASE), b"").unwrap();
        assert!(writer.wait().unwrap().success());
    }

    /// #174: Windows' per-call reopen releases the held store, and waits for
    /// every other holder of it to let go, before it opens the next one --
    /// never two `Database`s on one file in this process (#149). A drain task
    /// or an in-flight read holding a clone is exactly such a holder.
    #[test]
    fn a_reopen_opens_nothing_until_the_previous_store_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry = Arc::new(crate::lang::LanguageRegistry::new());
        let mut held = HeldPrism::new();
        let first = reopen_watch_db(root, &registry, &mut held).unwrap();
        let first_store = Arc::downgrade(&first.graph_store().unwrap());

        const HOLD: Duration = Duration::from_millis(1500);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(HOLD);
            drop(first);
        });
        let started = std::time::Instant::now();
        let second = reopen_watch_db(root, &registry, &mut held).unwrap();
        assert_eq!(
            first_store.strong_count(),
            0,
            "the reopen returned while the previous store was still alive"
        );
        assert!(
            started.elapsed() >= HOLD,
            "the reopen did not wait for the holder"
        );
        assert!(Arc::ptr_eq(&second, &held.current().unwrap()));
        holder.join().unwrap();
    }

    /// #166: a jump in the graph's size is logged with what was running, and
    /// ordinary growth or shrinkage is not.
    #[test]
    fn growth_is_noted_only_past_the_threshold_and_names_the_work_in_flight() {
        const MB: u64 = 1024 * 1024;
        let s = Duration::from_secs(10);
        assert_eq!(
            growth_note(100 * MB, 120 * MB, s, &["drain"]),
            None,
            "small growth"
        );
        assert_eq!(
            growth_note(2000 * MB, 70 * MB, s, &[]),
            None,
            "a rebuild shrinks it"
        );

        let line = growth_note(2000 * MB, 2900 * MB, s, &["SCIP import", "idle fold"]).unwrap();
        assert!(line.contains("2000 MB -> 2900 MB (+900 MB)"), "{line}");
        assert!(line.contains("SCIP import, idle fold"), "{line}");

        let quiet = growth_note(0, 100 * MB, s, &[]).unwrap();
        assert!(quiet.contains("nothing tracked in flight"), "{quiet}");
    }

    /// #183: escalation must fire on the byte ratio alone, with no per-table
    /// measurement and no compaction baseline -- that is the whole point of
    /// having a second, always-current signal. Drift asks "is this worth
    /// doing while nobody is looking"; escalation asks "has waiting become
    /// unsafe", and being refused blocks all indexing.
    #[test]
    fn escalation_fires_on_the_byte_ratio_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let infigraph_dir = crate::graph::store_util::floorless_infigraph_dir(tmp.path());
        let graph_path = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4096]).unwrap();
        crate::graph::stamp_healthy_graph_size(&infigraph_dir, &graph_path);
        std::fs::write(&graph_path, vec![0u8; 4096 * 6]).unwrap();

        assert!(
            escalation_due(&infigraph_dir, &graph_path),
            "6x against a 10x cap is past the 50% escalation point"
        );
    }

    #[test]
    fn escalation_does_not_fire_below_the_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let infigraph_dir = crate::graph::store_util::floorless_infigraph_dir(tmp.path());
        let graph_path = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4096]).unwrap();
        crate::graph::stamp_healthy_graph_size(&infigraph_dir, &graph_path);
        std::fs::write(&graph_path, vec![0u8; 4096 * 3]).unwrap();

        assert!(
            !escalation_due(&infigraph_dir, &graph_path),
            "3x is below the 5x escalation point"
        );
    }

    /// Escalation forces a rebuild regardless of idleness because a refusal
    /// is coming. Under the `growth_min_bytes` floor none is: a baseline
    /// stamped at a few KB makes any real graph "6x", and rebuilding it out
    /// from under its user for that would be pure disruption.
    #[test]
    fn escalation_does_not_fire_well_under_the_size_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let infigraph_dir = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&infigraph_dir).unwrap();
        std::fs::write(
            infigraph_dir.join("config.toml"),
            "[graph]\ngrowth_min_bytes = 1000000\n",
        )
        .unwrap();
        let graph_path = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4096]).unwrap();
        crate::graph::stamp_healthy_graph_size(&infigraph_dir, &graph_path);

        std::fs::write(&graph_path, vec![0u8; 4096 * 6]).unwrap();
        assert!(
            !escalation_due(&infigraph_dir, &graph_path),
            "6x, but 24KB against a 1MB floor: no refusal is near"
        );

        // Half the floor is the same 50% the ratio escalates at.
        std::fs::write(&graph_path, vec![0u8; 500_000]).unwrap();
        assert!(
            escalation_due(&infigraph_dir, &graph_path),
            "~122x and half the floor: the refusal is near on both counts"
        );
    }

    mod idle_fold {
        use super::super::{
            idle_fold_probe_due, settle_idle_fold, ReopenBackoff, IDLE_CHECKPOINT_PROBE,
        };

        /// #178: the idle fold waits while a SCIP import is writing, and
        /// otherwise keeps its interval.
        ///
        /// "Writing" means the *import*, specifically. The enrichment task
        /// tracked by `scip_in_flight` only runs the external indexer
        /// binaries, which the callback driving them documents as
        /// "deliberately unlocked -- it can take several minutes on a real
        /// multi-language repo and touches nothing in the graph"
        /// (`infigraph-cli/src/info_commands.rs`). That callback then submits
        /// each `.scip` as an ordinary `WriteRequest::ScipImport`, which is
        /// what sets `scip_import_in_flight`. So this single flag already
        /// covers every graph write, the daemon's own enrichment included.
        #[test]
        fn the_idle_fold_waits_out_a_running_scip_import() {
            let backoff = ReopenBackoff::new();
            assert!(idle_fold_probe_due(IDLE_CHECKPOINT_PROBE, &backoff, false));
            assert!(!idle_fold_probe_due(IDLE_CHECKPOINT_PROBE, &backoff, true));
            assert!(!idle_fold_probe_due(
                IDLE_CHECKPOINT_PROBE / 2,
                &backoff,
                false
            ));
        }

        /// #178 also asked for `scip_in_flight` to gate this probe. It must
        /// not, and this test exists so that ask cannot be implemented from
        /// the issue text without first confronting why it is wrong.
        ///
        /// During an indexer run nothing is writing the graph, so
        /// `scip_import_running` is false by construction and a fold is due
        /// -- which is what this asserts. Withholding the fold for the whole
        /// multi-minute indexer window would reintroduce #149: an unfolded
        /// WAL refuses every NEW read-only open, seen on sittir as 6.6MB held
        /// for ~45 minutes, three times in one day, clearing only on a
        /// daemon restart.
        ///
        /// Note this asserts the same boolean as the first assertion above.
        /// Its value is the name and this reasoning, not extra mechanical
        /// coverage: the guard is against a plausible-looking change, not
        /// against a code path the other test misses.
        #[test]
        fn an_indexer_run_does_not_block_the_idle_fold() {
            let backoff = ReopenBackoff::new();
            assert!(
                idle_fold_probe_due(IDLE_CHECKPOINT_PROBE, &backoff, false),
                "a fold must stay due while only the external indexers run: \
                 they write nothing to the graph, and withholding a fold for \
                 minutes is the #149 regression"
            );
        }
        use crate::graph::store::{FoldError, IdleFold};

        fn failed(why: &str) -> Option<IdleFold> {
            Some(IdleFold::NotFolded(FoldError::Failed(why.into())))
        }
        fn guarded(why: &str) -> Option<IdleFold> {
            Some(IdleFold::NotFolded(FoldError::Guarded(why.into())))
        }

        /// #166: a fold that fails asks for a reopen -- its handle may not
        /// fold again -- and backs off, so the next attempt waits instead of
        /// following two seconds later on the fresh handle. Sittir logged
        /// ~1,600 failing folds at that cadence.
        #[test]
        fn a_failed_fold_reopens_the_graph_and_backs_off() {
            let mut backoff = ReopenBackoff::new();
            let mut last_skip = None;

            let action =
                settle_idle_fold(failed("buffer pool is full"), &mut backoff, &mut last_skip);

            assert!(action.reopen, "a failed handle must be reopened");
            assert!(action
                .log
                .as_deref()
                .is_some_and(|l| l.contains("buffer pool is full")));
            assert!(
                !backoff.should_attempt(),
                "the next fold must wait out the backoff"
            );
            assert_eq!(backoff.consecutive_failures(), 1);
        }

        /// The reopen request is for the probe that failed only. A later probe
        /// that finds nothing due -- a fresh handle, a busy WAL -- must not
        /// reopen a healthy graph just because the failure count is raised.
        #[test]
        fn only_the_failing_probe_asks_for_a_reopen() {
            let mut backoff = ReopenBackoff::new();
            let mut last_skip = None;
            settle_idle_fold(failed("io"), &mut backoff, &mut last_skip);

            for later in [None, Some(IdleFold::NotDue)] {
                let action = settle_idle_fold(later, &mut backoff, &mut last_skip);
                assert!(!action.reopen && action.log.is_none(), "{action:?}");
            }
        }

        /// A guard refusing the same thing on every attempt is logged once,
        /// and never reopens: the handle is fine, the graph or disk is not.
        #[test]
        fn a_repeated_guard_is_logged_once_and_never_reopens() {
            let mut backoff = ReopenBackoff::new();
            let mut last_skip = None;

            let first = settle_idle_fold(guarded("disk full"), &mut backoff, &mut last_skip);
            let second = settle_idle_fold(guarded("disk full"), &mut backoff, &mut last_skip);
            let changed =
                settle_idle_fold(guarded("past the ceiling"), &mut backoff, &mut last_skip);

            assert!(first.log.is_some() && !first.reopen);
            assert!(second.log.is_none() && !second.reopen, "{second:?}");
            assert!(changed.log.is_some(), "a new reason is news");
            assert_eq!(
                backoff.consecutive_failures(),
                3,
                "every refusal still backs off"
            );
        }

        /// Busy is another process's fold or a writer mid-transaction: it
        /// resolves itself, so it neither backs off nor logs. A successful
        /// fold clears the backoff.
        #[test]
        fn busy_is_silent_and_a_successful_fold_resets_the_backoff() {
            let mut backoff = ReopenBackoff::new();
            let mut last_skip = None;
            settle_idle_fold(guarded("disk full"), &mut backoff, &mut last_skip);

            let busy = settle_idle_fold(
                Some(IdleFold::NotFolded(FoldError::Busy(anyhow::anyhow!(
                    "held"
                )))),
                &mut backoff,
                &mut last_skip,
            );
            assert!(busy.log.is_none() && !busy.reopen);
            assert_eq!(backoff.consecutive_failures(), 1, "busy must not back off");

            settle_idle_fold(Some(IdleFold::Folded), &mut backoff, &mut last_skip);
            assert!(backoff.should_attempt());
            assert_eq!(backoff.consecutive_failures(), 0);
            assert!(last_skip.is_none());
        }
    }

    /// A drain runs on a background task, so a panic inside it unwinds on a
    /// thread the watch loop never sees. Its waiters travel inside the task
    /// and drop during the unwind, and `WriteReply`'s `Drop` answers each --
    /// otherwise those clients would sit until their own multi-minute
    /// timeout with no explanation (Review Focus 2). `finish_drain` still
    /// treats the handle as suspect.
    #[test]
    fn a_panicking_drain_still_answers_every_waiter() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, first_rx) = WriteReply::channel();
        let (second, second_rx) = WriteReply::channel();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();

        // The panic is the point of the test, so its default backtrace
        // message would just look like a failure in the log.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let joined = rt.block_on(rt.spawn_blocking(move || -> DrainTaskOutput {
            let _waiters = (first, second);
            panic!("simulated drain panic")
        }));
        std::panic::set_hook(previous_hook);
        assert!(
            joined.is_err(),
            "test setup is wrong: the drain task did not actually panic"
        );

        let (guard, finish) = finish_drain(tmp.path(), joined);
        assert!(
            guard.is_none(),
            "a panicking task drops its index-op guard during the unwind"
        );
        assert!(
            matches!(finish, DrainFinish::Failed),
            "a panic can unwind out of a half-finished write, so the shared \
             read handle must be treated as suspect"
        );
        for rx in [first_rx, second_rx] {
            match rx.recv().expect("every waiter folded into it is answered") {
                WriteResult::Err { message } => {
                    assert_eq!(message, crate::daemon::coordinator_port::DROPPED)
                }
                other => panic!("expected WriteResult::Err, got {other:?}"),
            }
        }
    }

    /// An `execute_drain` failure answers every waiter with the real cause,
    /// exactly once -- not the generic `DROPPED` a panic gets.
    #[test]
    fn a_failed_drain_answers_its_waiters_with_the_cause() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Never initialized: the drain fails at once ("graph not initialized").
        let prism = CodeIndex::open(root, crate::lang::LanguageRegistry::new()).unwrap();

        let mut queue = crate::daemon::queue::IndexWorkQueue::new();
        let mut receivers = Vec::new();
        for _ in 0..2 {
            let (reply, rx) = WriteReply::channel();
            receivers.push(rx);
            queue.add_waiter(crate::daemon::queue::Waiter {
                kind: crate::daemon::queue::WaiterKind::Index,
                use_learned: false,
                reply,
                paths: None,
            });
        }
        assert!(crate::daemon::drain::execute_drain(&prism, queue.drain()).is_err());
        for rx in receivers {
            match rx.recv().unwrap() {
                WriteResult::Err { message } => {
                    assert!(message.starts_with("daemon drain failed:"), "{message}")
                }
                other => panic!("expected the drain's error, got {other:?}"),
            }
            assert!(rx.recv().is_err(), "answered exactly once");
        }
    }

    /// Regression test for a final-review Critical finding: `WriteRequest::Index
    /// { paths: Some(paths) }` used to enqueue each path via
    /// `p.to_string_lossy()` without stripping `root` first, so an absolute
    /// path -- an explicitly documented option on `CodeIndex::index_file`/
    /// `index_files`, both of which forward the caller's path verbatim into
    /// this same request type -- ended up keyed by its absolute string in
    /// the queue. `extract_paths` then joins that onto `root`, which for an
    /// absolute path is a no-op join that leaves it absolute, so
    /// `FileExtraction.file` (and therefore the resulting graph node's id)
    /// ended up absolute too: a second `File` node alongside the real
    /// relative one, un-deduplicated and never cleaned up by `remove_file`.
    #[test]
    fn route_write_normalizes_an_absolute_index_path_to_relative_before_enqueuing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("foo.py"), "def foo():\n    pass\n").unwrap();

        let abs_path = root.join("foo.py");
        let mut router = Router::new(&root);
        let (routed, _rx) = router.route_new(WriteRequest::Index {
            paths: Some(vec![abs_path]),
        });
        assert!(matches!(routed, Routed::Done));

        let drained = router.queue.lock().unwrap().drain();
        assert_eq!(drained.items.len(), 1, "expected exactly one queued item");
        assert!(
            drained.items.contains_key("foo.py"),
            "an absolute input path must be normalized to a root-relative key \
             before enqueuing, got keys: {:?}",
            drained.items.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            drained.waiters[0].paths,
            Some(vec!["foo.py".to_string()]),
            "the waiter's own scoped paths must also be relative"
        );
    }

    /// #164: a `FullReindex` arriving while one runs joins it -- one
    /// rebuild, every client answered with its result -- instead of waiting
    /// its turn to rebuild the same tree again. Six such requests once ran
    /// back to back on sittir.
    #[test]
    fn a_full_reindex_requested_while_one_runs_joins_it_instead_of_queuing_another() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();

        let mut router = Router::new(&root);
        let (routed, first_rx) = router.route_new(WriteRequest::FullReindex);
        assert!(matches!(routed, Routed::Done));
        assert!(
            router.full_reindex.is_some(),
            "the first request starts a rebuild"
        );
        let (routed, second_rx) = router.route_new(WriteRequest::FullReindex);
        assert!(
            matches!(routed, Routed::Done),
            "a second request is accepted, not left to run later"
        );

        let running = router.full_reindex.take().expect("still the one rebuild");
        assert_eq!(
            running.replies.len(),
            2,
            "one rebuild, both clients owed its answer"
        );

        let joined = router.drain_rt.block_on(running.task.join());
        let (guard, _) = finish_full_reindex(
            &root,
            running.replies,
            &router.registry,
            &mut router.held,
            joined,
        );
        drop(guard);
        let first = first_rx.recv().expect("every waiter is answered");
        let second = second_rx.recv().expect("every waiter is answered");
        assert_eq!(first, second, "both get the one rebuild's result");
    }

    /// #204 D3: a write that cannot start yet waits in `deferred`; once its
    /// client has left, it is dropped rather than started.
    /// Review finding (#204): at shutdown every write that has not started
    /// -- still in the port's channel, deferred, or queued for a drain --
    /// is told the daemon is shutting down, not left for `Drop` to answer
    /// with the generic `DROPPED` as the process exits.
    #[test]
    fn at_shutdown_every_unstarted_write_is_told_the_daemon_is_shutting_down() {
        let (port, port_rx) = coordinator_port::CoordinatorPort::new(0, 1);
        let (buffered, buffered_rx) = WriteReply::channel();
        port.admit_write(WriteRequest::FullReindex, buffered, || false)
            .unwrap();
        let (deferred_reply, deferred_rx) = WriteReply::channel();
        let mut deferred = VecDeque::from([(WriteRequest::FullReindex, deferred_reply)]);
        let queue = Arc::new(Mutex::new(crate::daemon::queue::IndexWorkQueue::new()));
        let (queued_reply, queued_rx) = WriteReply::channel();
        queue
            .lock()
            .unwrap()
            .add_waiter(crate::daemon::queue::Waiter {
                kind: crate::daemon::queue::WaiterKind::Index,
                use_learned: false,
                reply: queued_reply,
                paths: None,
            });

        answer_pending_writes(port_rx, &mut deferred, &queue);

        for rx in [buffered_rx, deferred_rx, queued_rx] {
            match rx.recv().unwrap() {
                WriteResult::Err { message } => {
                    assert_eq!(message, coordinator_port::SHUTTING_DOWN)
                }
                other => panic!("expected the shutdown answer, got {other:?}"),
            }
        }
        assert!(deferred.is_empty());
        assert!(queue.lock().unwrap().drain().waiters.is_empty());
    }

    /// Review minors (#204): a pre-#204 client's request is refused with its
    /// sidecars removed; a pre-#204 *daemon's* own rebuild requests are not
    /// refused but become a rebuild, so an upgrade does not lose them.
    #[test]
    fn the_legacy_sweep_refuses_clients_and_keeps_the_daemons_own_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        let requests = dir.path().join("requests");
        std::fs::create_dir_all(&requests).unwrap();
        let full = serde_json::to_string(&WriteRequest::FullReindex).unwrap();
        std::fs::write(requests.join("1-2-3.request"), &full).unwrap();
        std::fs::write(requests.join("1-2-3.extractions.json"), "[]").unwrap();
        std::fs::write(requests.join("1-2-3.edges.arrow"), "x").unwrap();
        std::fs::write(requests.join("compaction.request"), &full).unwrap();
        std::fs::write(requests.join("auto-recovery.request"), &full).unwrap();

        let sweep = refuse_legacy_requests(dir.path());

        assert_eq!(sweep.refused, 1);
        assert!(
            sweep.rebuild_wanted,
            "the daemon's own requests become a rebuild"
        );
        let reply = std::fs::read_to_string(requests.join("1-2-3.result")).unwrap();
        assert!(
            reply.contains("no longer accepts file-drop requests"),
            "{reply}"
        );
        let mut left: Vec<String> = std::fs::read_dir(&requests)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["1-2-3.result"], "sidecars and requests are gone");
    }

    #[test]
    fn internal_rebuilds_collapse_while_one_is_waiting_or_running() {
        let mut deferred = VecDeque::new();
        request_internal_rebuild(&mut deferred, false);
        request_internal_rebuild(&mut deferred, false);
        assert_eq!(
            deferred.len(),
            1,
            "one waiting rebuild absorbs the next request"
        );
        let mut deferred = VecDeque::new();
        request_internal_rebuild(&mut deferred, true);
        assert!(deferred.is_empty(), "a running rebuild absorbs it too");
        let (client, _rx) = WriteReply::channel();
        let mut deferred = VecDeque::from([(WriteRequest::FullReindex, client)]);
        request_internal_rebuild(&mut deferred, false);
        assert_eq!(deferred.len(), 1, "a client's waiting rebuild counts");
    }

    #[test]
    fn a_deferred_write_whose_client_left_is_dropped_not_started() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let mut router = Router::new(&root);
        // A reopen backoff makes a synchronous write `NotYet`.
        router.backoff.record_failure();
        let (reply, _rx) = WriteReply::channel();
        let waiting = reply.client();
        let Routed::NotYet(request, reply) = router.route(
            WriteRequest::UpsertRepo {
                namespace: "n".into(),
            },
            reply,
        ) else {
            panic!("a write that cannot run yet is deferred")
        };
        let mut deferred = VecDeque::from([(request, reply)]);
        assert_eq!(drop_gone(&mut deferred), 0, "its client is still there");
        waiting.set_gone();
        assert_eq!(drop_gone(&mut deferred), 1);
        assert!(deferred.is_empty());
    }

    /// Before the `Task<T>`-based background tracking added here,
    /// `WriteRequest::ScipImport` fell through `route_or_serve_request`'s
    /// match statement to its `_ =>` catch-all, which calls
    /// `serve_request_locked` -> `serve_one_request` *synchronously* on the
    /// coordinator's own thread -- blocking the whole tick loop for the
    /// entire SCIP import. This pins the fix: routing a `ScipImport` request
    /// must return `Some(PendingWork::ScipImport(_))` immediately, with the
    /// `.result` reply not yet written, proving the import was handed off to
    /// a background task rather than run inline.
    /// #166: while a failed reopen is backing off, a pending SCIP import must
    /// wait in place like every other request -- it used to call `watch_db`
    /// on every 200ms tick regardless, reopening the graph five times a
    /// second for as long as the open kept failing.
    #[test]
    fn a_scip_import_waits_out_the_reopen_backoff_without_opening_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let scip_path = root.join("index.scip");
        std::fs::write(
            &scip_path,
            scip::types::Index::default().write_to_bytes().unwrap(),
        )
        .unwrap();

        let mut router = Router::new(&root);
        router.backoff.record_failure();

        let (routed, _rx) = router.route_new(WriteRequest::ScipImport {
            scip_path,
            enriched_ast_generation: None,
        });

        assert!(
            matches!(routed, Routed::NotYet(WriteRequest::ScipImport { .. }, _)),
            "the import must wait for a later tick"
        );
        assert!(router.held.is_none(), "the graph must not have been opened");
        assert!(
            !root
                .join(".infigraph")
                .join(crate::graph::names::STEM)
                .exists(),
            "no graph file may have been created by a reopen attempt"
        );
    }

    /// With every machine-wide job slot taken a SCIP import waits in the
    /// deferred queue, with no graph opened and no lock taken for it.
    #[test]
    fn a_scip_import_waits_for_a_job_slot_without_opening_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let slots = tempfile::tempdir().unwrap();
        let pool = crate::slots::SlotPool::new(slots.path().join("slots"), 1);
        let _another_project = pool.try_claim().unwrap().unwrap();

        let mut router = Router::new(&root);
        router.jobs = job_gate::JobGate::with(Some(pool));
        let (routed, _rx) = router.route_new(WriteRequest::ScipImport {
            scip_path: root.join("index.scip"),
            enriched_ast_generation: None,
        });

        assert!(matches!(
            routed,
            Routed::NotYet(WriteRequest::ScipImport { .. }, _)
        ));
        assert!(router.held.is_none(), "the graph was opened to wait");
        assert!(matches!(
            begin_index_op(&root, "test", Duration::ZERO),
            Ok(IndexOpOutcome::Acquired(_))
        ));
    }

    /// A client's `UpdateEmbeddings` is served while another process holds
    /// `index.lock`: it reads the graph and writes only `embeddings.bin`, so
    /// the graph's write lock would only make it (and the loop thread it
    /// runs on) wait behind, or in front of, an unrelated writer. Any other
    /// write waits for the lock; this one answers at once.
    #[test]
    fn an_embeddings_update_is_served_while_index_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();

        let _held = match begin_index_op(&root, "test holder", Duration::from_secs(5)).unwrap() {
            IndexOpOutcome::Acquired(g) => g,
            _ => panic!("the lock was free"),
        };
        let mut router = Router::new(&root);
        let started = std::time::Instant::now();
        let (routed, rx) = router.route_new(WriteRequest::UpdateEmbeddings { changed: vec![] });
        assert!(
            matches!(routed, Routed::Done),
            "the update must be served, not deferred behind index.lock"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "serving waited for index.lock ({:?})",
            started.elapsed()
        );
        rx.try_recv().expect("the client is answered at once");
    }

    #[test]
    fn route_write_scip_import_is_background_tracked_not_served_synchronously() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();

        // A one-document SCIP index is enough to exercise the routing and
        // completion path. (Not an empty one: an index with no documents is
        // refused by the importer, #73.)
        let scip_path = root.join("index.scip");
        let index = scip::types::Index {
            documents: vec![scip::types::Document {
                relative_path: "a.ts".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        std::fs::write(&scip_path, index.write_to_bytes().unwrap()).unwrap();

        let mut router = Router::new(&root);
        let (routed, rx) = router.route_new(WriteRequest::ScipImport {
            scip_path: scip_path.clone(),
            enriched_ast_generation: None,
        });

        let pending = match routed {
            Routed::Started(PendingWork::ScipImport(p)) => p,
            _ => panic!(
                "expected Routed::Started(PendingWork::ScipImport(_)) -- anything else means \
                 the import fell through to the synchronous serve_request_locked path"
            ),
        };
        // Not answered yet: had it run synchronously on this thread, the
        // reply would already be here.
        assert!(
            rx.try_recv().is_err(),
            "reply already sent -- ScipImport was served synchronously, not backgrounded"
        );

        let joined = router.drain_rt.block_on(pending.task.join());
        let (guard, _touched_files) =
            finish_scip_import(pending.reply, pending.indexer_label.as_deref(), joined);
        assert!(
            guard.is_some(),
            "expected the index-op guard back on a successful import"
        );
        let reply = rx.recv().expect("finish_scip_import must answer");
        assert!(
            matches!(reply, WriteResult::ScipImportOk(_)),
            "expected WriteResult::ScipImportOk, got {reply:?}"
        );
    }

    // --- SCIP staleness auto-re-enrichment: the pure decision ---

    #[test]
    fn scip_enrichment_due_when_gap_reaches_threshold() {
        assert!(scip_enrichment_due(60, 10, None, 50));
        assert!(!scip_enrichment_due(59, 10, None, 50), "gap 49 < 50");
    }

    #[test]
    fn scip_enrichment_never_due_when_threshold_is_zero() {
        assert!(!scip_enrichment_due(1_000, 1, None, 0));
    }

    #[test]
    fn scip_enrichment_never_due_for_a_never_enriched_graph() {
        // scip_generation == 0 means SCIP has never run here (doctor's
        // R3.3.4 rule) -- the daemon must not start running external
        // indexers on a project that never opted into them.
        assert!(!scip_enrichment_due(1_000, 0, None, 50));
    }

    #[test]
    fn scip_enrichment_not_retried_until_a_full_threshold_of_writes_since_the_last_attempt() {
        // An attempt was already made at ast_generation 60 and SCIP did not
        // catch up (indexers missing, import failed). A single write is not
        // grounds to re-run minutes of external indexers -- the gap must
        // have grown by another `threshold` since that attempt. Otherwise a
        // project whose indexer is broken re-runs it every check interval
        // for as long as the user keeps editing.
        assert!(!scip_enrichment_due(60, 10, Some(60), 50));
        assert!(!scip_enrichment_due(61, 10, Some(60), 50));
        assert!(!scip_enrichment_due(109, 10, Some(60), 50));
        assert!(scip_enrichment_due(110, 10, Some(60), 50));
    }

    #[test]
    fn scip_settings_defaults() {
        let s = scip_settings(tempfile::tempdir().unwrap().path());
        assert_eq!(s.index_staleness_threshold, 50);
        assert_eq!(s.index_staleness_check_secs, 300);
        assert_eq!(s.start_grace_secs, 180);
    }

    /// A docs handle whose `index_docs` runs `self.0`.
    struct FakeDocs(fn(bool) -> std::result::Result<crate::daemon_protocol::DocIndexStats, String>);

    impl DocsHandle for FakeDocs {
        fn control(&self, _action: WatchAction) -> std::result::Result<(), String> {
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
            full: bool,
        ) -> std::result::Result<crate::daemon_protocol::DocIndexStats, String> {
            (self.0)(full)
        }
        fn index_doc_paths(
            &self,
            _upserts: &[String],
            _removals: &[String],
            _whole: bool,
        ) -> std::result::Result<usize, String> {
            Ok(2)
        }
        fn ack_docs(
            &self,
            acks: &[crate::daemon_protocol::DocAck],
            drop: &[String],
        ) -> std::result::Result<(usize, usize), String> {
            Ok((acks.len(), drop.len()))
        }
    }

    #[test]
    fn index_docs_without_a_docs_handle_is_refused_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router = Router::new(tmp.path());
        let (routed, rx) = router.route_new(WriteRequest::IndexDocs { full: false });
        assert!(matches!(routed, Routed::Done));
        assert_eq!(
            rx.recv().unwrap(),
            WriteResult::Err {
                message: NO_DOCS_INDEXER.to_string()
            }
        );
    }

    #[test]
    fn index_docs_runs_on_the_docs_handle_and_answers_with_its_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router = Router::with_docs(
            tmp.path(),
            Arc::new(FakeDocs(|full| {
                Ok(crate::daemon_protocol::DocIndexStats {
                    files_indexed: if full { 7 } else { 1 },
                    ..Default::default()
                })
            })),
        );
        let (routed, rx) = router.route_new(WriteRequest::IndexDocs { full: true });
        assert!(matches!(routed, Routed::Done));
        let running = router
            .docs_write
            .take()
            .expect("started on a background task, not served inline");
        finish_docs_write(
            running.reply,
            running.what,
            router.drain_rt.block_on(running.task.join()),
        );
        assert_eq!(
            rx.recv().unwrap(),
            WriteResult::DocsIndexed(crate::daemon_protocol::DocIndexStats {
                files_indexed: 7,
                ..Default::default()
            })
        );
    }

    /// Review Focus 5: one docs index at a time; a second waits in
    /// `deferred` rather than running alongside.
    #[test]
    fn a_second_index_docs_waits_for_the_running_one() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router = Router::with_docs(
            tmp.path(),
            Arc::new(FakeDocs(|_| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                Ok(Default::default())
            })),
        );
        let (_, _first_rx) = router.route_new(WriteRequest::IndexDocs { full: false });
        assert!(router.docs_write.is_some());
        let (routed, _second_rx) = router.route_new(WriteRequest::IndexDocs { full: false });
        assert!(
            matches!(
                routed,
                Routed::NotYet(WriteRequest::IndexDocs { full: false }, _)
            ),
            "a second docs index must wait, not run alongside"
        );
        let running = router.docs_write.take().unwrap();
        finish_docs_write(
            running.reply,
            running.what,
            router.drain_rt.block_on(running.task.join()),
        );
    }

    fn doc_paths(upserts: &[&str], removals: &[&str]) -> WriteRequest {
        WriteRequest::IndexDocPaths {
            upserts: upserts.iter().map(|s| s.to_string()).collect(),
            removals: removals.iter().map(|s| s.to_string()).collect(),
            whole: false,
        }
    }

    /// Requests for paths that wait behind a running docs write are one
    /// request when their turn comes: the paths merge, a removal beats an
    /// older upsert of the same path, and the client of a merged request is
    /// answered at once.
    #[test]
    fn index_doc_paths_requests_waiting_their_turn_coalesce_into_one() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router = Router::with_docs(
            tmp.path(),
            Arc::new(FakeDocs(|_| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                Ok(Default::default())
            })),
        );
        let (_, _running_rx) = router.route_new(WriteRequest::IndexDocs { full: false });
        assert!(router.docs_write.is_some());

        let mut deferred = std::collections::VecDeque::new();
        let mut merged_rxs = Vec::new();
        for request in [
            doc_paths(&["a.md", "dir/b.md"], &[]),
            doc_paths(&["c.md"], &["a.md"]),
            doc_paths(&["dir2/d.md"], &["dir"]),
        ] {
            let (routed, rx) = router.route_new(request);
            let Routed::NotYet(request, reply) = routed else {
                panic!("a docs write behind a running one must wait");
            };
            defer_write(&mut deferred, request, reply);
            merged_rxs.push(rx);
        }

        assert_eq!(deferred.len(), 1, "three waiting asks, one request");
        assert_eq!(
            deferred[0].0,
            doc_paths(&["c.md", "dir2/d.md"], &["a.md", "dir"]),
            "the newer asks win: a.md and dir/b.md are gone, c.md and dir2/d.md are in"
        );
        for rx in &merged_rxs[1..] {
            assert_eq!(
                rx.try_recv().unwrap(),
                WriteResult::Ok {
                    total_files: 0,
                    indexed_files: 0
                },
                "a request folded into a waiting one is answered at once"
            );
        }
        assert!(
            merged_rxs[0].try_recv().is_err(),
            "the request that stayed in line is answered when it runs"
        );
        let running = router.docs_write.take().unwrap();
        finish_docs_write(
            running.reply,
            running.what,
            router.drain_rt.block_on(running.task.join()),
        );
    }

    #[test]
    fn index_doc_paths_runs_on_the_docs_handle_and_reports_whether_it_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router =
            Router::with_docs(tmp.path(), Arc::new(FakeDocs(|_| Ok(Default::default()))));
        let (routed, rx) = router.route_new(doc_paths(&["a.md"], &["old"]));
        assert!(matches!(routed, Routed::Done));
        let running = router.docs_write.take().expect("a background docs write");
        finish_docs_write(
            running.reply,
            running.what,
            router.drain_rt.block_on(running.task.join()),
        );
        assert_eq!(
            rx.recv().unwrap(),
            WriteResult::Ok {
                total_files: 2,
                indexed_files: 2
            }
        );
    }

    /// Review Focus 5: a panicking executor still answers its client.
    #[test]
    fn a_panicking_docs_index_still_answers_its_client() {
        let tmp = tempfile::tempdir().unwrap();
        let mut router = Router::with_docs(
            tmp.path(),
            Arc::new(FakeDocs(|_| panic!("indexer blew up"))),
        );
        let (_, rx) = router.route_new(WriteRequest::IndexDocs { full: false });
        let running = router.docs_write.take().unwrap();
        finish_docs_write(
            running.reply,
            running.what,
            router.drain_rt.block_on(running.task.join()),
        );
        match rx.recv().unwrap() {
            WriteResult::Err { message } => {
                assert!(message.contains("document indexing"), "{message}")
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod watchable_root_tests {
    use super::{ensure_watchable_root, ALLOW_CONTAINER_ROOT_ENV};

    fn project(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("Cargo.toml"), "[package]\n").unwrap();
        p
    }

    /// The case this exists for: a stale instance was found rooted at
    /// `~/GitHub.nosync`, 57 sibling repositories, which it would have
    /// indexed as one project.
    #[test]
    fn a_directory_of_several_projects_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        project(tmp.path(), "repo-a");
        project(tmp.path(), "repo-b");
        let err = ensure_watchable_root(tmp.path())
            .expect_err("a folder holding several projects must not be watched as one");
        let msg = err.to_string();
        assert!(msg.contains("repo-a") && msg.contains("repo-b"), "{msg}");
        assert!(
            msg.contains(ALLOW_CONTAINER_ROOT_ENV),
            "must name the override: {msg}"
        );
    }

    /// A git WORKTREE's `.git` is a file, not a directory. This repo indexes
    /// its own `scratchpad/wt-*` worktrees, so a naive `is_dir` test on
    /// `.git` would refuse roots that work today.
    #[test]
    fn a_worktree_whose_dot_git_is_a_file_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".git"),
            "gitdir: /elsewhere/.git/worktrees/wt",
        )
        .unwrap();
        project(tmp.path(), "child-a");
        project(tmp.path(), "child-b");
        ensure_watchable_root(tmp.path())
            .expect("a worktree is a project even though its .git is a file");
    }

    /// A subdirectory of a repo has no VCS marker at all and is still an
    /// ordinary root -- `crates/infigraph-mcp` in this very workspace is
    /// indexed that way.
    #[test]
    fn a_repo_subdirectory_with_only_a_manifest_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\n").unwrap();
        project(tmp.path(), "sub-a");
        project(tmp.path(), "sub-b");
        ensure_watchable_root(tmp.path()).expect("a manifest makes this a project");
    }

    /// One project inside a plain directory is an ordinary checkout layout,
    /// not the container mistake -- refusing it would be surprising.
    #[test]
    fn a_directory_holding_a_single_project_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        project(tmp.path(), "only-repo");
        ensure_watchable_root(tmp.path()).expect("one child is not a container");
    }

    #[test]
    fn an_empty_directory_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        ensure_watchable_root(tmp.path()).expect("nothing to conflate");
    }

    /// `$HOME` passed every check above -- it holds no two projects side by
    /// side, and a dotfiles repo or a stray manifest makes it "a project" --
    /// so a daemon rooted there parsed 230,498 files into the global store.
    #[test]
    fn the_account_home_is_refused() {
        let home = crate::instances::account_home().expect("the OS knows this account's home");
        let err = ensure_watchable_root(&home).expect_err("home is never a project");
        assert!(err.to_string().contains("home directory"), "{err}");
    }

    /// A directory holding the global store's `registry.json` is the global
    /// store's home, whatever `HOME` says -- and a project marker beside it
    /// does not make it a project.
    #[test]
    fn the_global_store_root_is_refused_even_with_a_project_marker() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();
        std::fs::write(tmp.path().join(".infigraph").join("registry.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\n").unwrap();
        ensure_watchable_root(tmp.path()).expect_err("the global store is never a project");
    }
}

/// #161: the daemon poisons its shared read handle on drain failure, which
/// is right for a failure that could have left it stale and wrong for a
/// refusal.
///
/// Every `refusing to index --` guard declines *before* the write reaches
/// the graph, so the handle is exactly as valid as it was. Treating that as
/// a failure is what turned a too-large graph from un-writable into
/// unreadable: each refused drain dropped the handle, and only a
/// *successful* drain restores one, which the breaker that refused it
/// guarantees will never arrive. sittir logged 15 refusals and answered
/// every read with "the daemon has no graph open yet", advising a retry
/// that could not help.
#[cfg(test)]
mod refused_drain_tests {
    use super::*;
    use crate::ops::{begin_index_op, IndexOpOutcome};
    use std::time::Duration;

    fn drain_err(root: &std::path::Path, err: anyhow::Error) -> DrainFinish {
        let guard = match begin_index_op(root, "test", Duration::ZERO).unwrap() {
            IndexOpOutcome::Acquired(g) => g,
            IndexOpOutcome::AlreadyRunning(_) => panic!("test setup is wrong: lock contended"),
        };
        let joined: std::result::Result<DrainTaskOutput, tokio::task::JoinError> =
            Ok(DrainTaskOutput {
                guard,
                result: Err(err),
            });
        finish_drain(root, joined).1
    }

    #[test]
    fn a_refused_drain_keeps_the_read_handle() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();

        let refusal = anyhow::anyhow!(
            "{}graph at /x/graph is 2019 MB, 31x its recorded healthy size (63 MB)",
            crate::graph::growth_gate::WRITE_REFUSED_PREFIX
        );
        assert!(
            matches!(drain_err(tmp.path(), refusal), DrainFinish::Refused),
            "a preflight refusal never touched the graph, so the read handle \
             must survive it"
        );
    }

    #[test]
    fn an_ordinary_drain_failure_still_poisons() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();

        let failure =
            anyhow::anyhow!("Query execution failed: Invalid transaction type to rollback.");
        assert!(
            matches!(drain_err(tmp.path(), failure), DrainFinish::Failed),
            "the distinction must stay narrow -- poisoning exists for a graph \
             replaced under a live connection, and that case must keep working"
        );
    }
}

#[cfg(test)]
mod root_identity_tests {
    use super::*;

    #[test]
    fn an_untouched_root_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        let started_on = path_identity(&root);
        assert!(!path_is_gone(&root, started_on));
    }

    #[test]
    fn a_deleted_path_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        let started_on = path_identity(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(path_is_gone(&root, started_on));
    }

    /// The #136 shape: the root vanishes and something (a `create_dir_all`
    /// under `.infigraph/`) puts a new directory back at the same path.
    #[cfg(unix)]
    #[test]
    fn a_deleted_and_recreated_path_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        let started_on = path_identity(&root);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        assert!(
            root.exists(),
            "the recreated root exists -- exists() alone would keep the daemon alive"
        );
        // If this ever fails, the message says why rather than just that it
        // did: the two ways the identity can come up equal are the inode
        // being recycled (Linux does this) and the filesystem reporting no
        // birth time to break the tie.
        let started = started_on.expect("identity captured while the root existed");
        let now = path_identity(&root).expect("the recreated root exists");
        assert!(
            path_is_gone(&root, started_on),
            "a recreated root was not detected as gone.\n               started: {started:?}\n  now:     {now:?}\n               inode recycled: {}\n  birth time available: {}",
            started.1 == now.1,
            started.2.is_some() && now.2.is_some(),
        );
    }

    #[test]
    fn without_a_captured_identity_it_degrades_to_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        assert!(!path_is_gone(&root, None));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(path_is_gone(&root, None));
    }

    /// A root that cannot be examined has not been deleted: one permission or
    /// I/O error on a coordinator tick must not shut the daemon down.
    #[cfg(unix)]
    #[test]
    fn a_root_that_cannot_be_examined_is_not_gone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir(&root).unwrap();
        let started_on = path_identity(&root);

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let gone = path_is_gone(&root, started_on);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(!gone);
    }
}

/// #148: the full-reindex swap is the last quarantine site that used to
/// infer a corruption verdict from a single failed open in a single process
/// -- the defect class fixed for the read path in 5818aa1 and for
/// `CodeIndex::init` in d511a0b. The probe is injected here for the reason
/// [`crate::probe`] documents: in a test binary `current_exe()` is libtest's
/// harness, so the real probe re-runs the whole suite instead of probing.
#[cfg(test)]
mod swapped_in_graph_reopen_tests {
    use super::*;

    /// `.infigraph/` holding a freshly swapped-in `graph` and the prior live
    /// graph already retired to the `previous` pool -- the exact on-disk
    /// state `finish_full_reindex` is in when its reopen fails.
    fn after_a_swap() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path().join(".infigraph");
        std::fs::create_dir_all(&infigraph_dir).unwrap();
        let live = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&live, b"the freshly rebuilt graph").unwrap();
        let retired = infigraph_dir.join(crate::graph::names::sibling(".previous.1"));
        std::fs::write(&retired, b"the stale prior graph").unwrap();
        (dir, infigraph_dir, live, retired)
    }

    fn corrupt_pool_entries(infigraph_dir: &Path) -> Vec<String> {
        std::fs::read_dir(infigraph_dir)
            .unwrap()
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.starts_with(crate::graph::names::CORRUPT_PREFIX))
            .collect()
    }

    #[test]
    fn a_swapped_in_graph_a_fresh_process_can_open_is_not_quarantined() {
        let (_dir, infigraph_dir, live, retired) = after_a_swap();

        let outcome = recover_or_quarantine_swapped_in_graph_with(
            &infigraph_dir,
            crate::graph::names::STEM,
            &live,
            &Some(retired.clone()),
            |_| crate::probe::Probe::Opens,
        );

        assert!(
            matches!(outcome, SwapReopen::GraphIsHealthy),
            "a graph a fresh process opens is not why our own reopen failed, got {outcome:?}"
        );
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"the freshly rebuilt graph",
            "the rebuild must still be live -- it was never shown to be bad"
        );
        assert!(
            corrupt_pool_entries(&infigraph_dir).is_empty(),
            "a healthy graph must never be filed as corruption evidence"
        );
        assert!(
            retired.exists(),
            "the rollback candidate must be left where it is"
        );
    }

    #[test]
    fn a_swapped_in_graph_no_process_can_open_is_quarantined_and_rolled_back() {
        let (_dir, infigraph_dir, live, retired) = after_a_swap();

        let outcome = recover_or_quarantine_swapped_in_graph_with(
            &infigraph_dir,
            crate::graph::names::STEM,
            &live,
            &Some(retired.clone()),
            |_| crate::probe::Probe::DoesNotOpen,
        );

        match outcome {
            SwapReopen::Quarantined { rollback_note } => assert!(
                rollback_note.contains("restored"),
                "unexpected rollback note: {rollback_note}"
            ),
            other => panic!("expected a quarantine verdict, got {other:?}"),
        }
        assert_eq!(
            corrupt_pool_entries(&infigraph_dir).len(),
            1,
            "the unopenable graph belongs in the corruption-evidence pool"
        );
        assert!(!retired.exists(), "the retired graph was rolled back");
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"the stale prior graph",
            "the prior live graph is back in place"
        );
    }
}

#[cfg(test)]
mod extensioned_swap_lock_tests {
    use super::*;

    /// The rollback after a failed reopen takes the live graph's lock. For a
    /// graph with an extension that is `<name>.lock`, not what
    /// `with_extension("lock")` computed, so a writer holding the real one
    /// did not stop the rollback.
    #[test]
    fn the_rollback_waits_for_the_lock_of_a_graph_with_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.kuzu");
        std::fs::write(&live, b"live").unwrap();
        let _writer = crate::lockfile::acquire(
            &crate::graph::db_lock_path(&live),
            "writer",
            Duration::from_secs(1),
        )
        .unwrap();
        let outcome = recover_or_quarantine_swapped_in_graph_with(
            dir.path(),
            "live.kuzu",
            &live,
            &None,
            |_| crate::probe::Probe::DoesNotOpen,
        );
        assert!(
            matches!(outcome, SwapReopen::Undecided { .. }),
            "a held lock must leave the rollback undecided, got {outcome:?}"
        );
        assert!(live.exists(), "nothing was quarantined under a live writer");
    }
}

#[cfg(test)]
mod installed_build_probe_tests {
    use super::*;
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    fn cache() -> std::sync::Mutex<ProbeCache> {
        std::sync::Mutex::new(ProbeCache::new())
    }

    #[test]
    fn a_probe_is_remembered_until_the_binary_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("infigraph");
        std::fs::write(&cli, b"one").unwrap();
        let cache = cache();
        let now = Instant::now();
        let calls = Cell::new(0);
        let probe = |_: &std::path::Path| {
            calls.set(calls.get() + 1);
            Some(format!("build{}", calls.get()))
        };
        assert_eq!(
            probe_if_changed(&cache, &cli, &probe, now).as_deref(),
            Some("build1")
        );
        assert_eq!(
            probe_if_changed(&cache, &cli, &probe, now).as_deref(),
            Some("build1")
        );
        assert_eq!(calls.get(), 1, "an unchanged binary is not probed again");
        // A different length is a different file (an install replaced it).
        std::fs::write(&cli, b"longer").unwrap();
        assert_eq!(
            probe_if_changed(&cache, &cli, &probe, now).as_deref(),
            Some("build2")
        );
        assert_eq!(calls.get(), 2);
    }

    /// A broken install is asked about once per period, not once per call; the
    /// period ending, or the file changing, asks again; and a probe that then
    /// succeeds is remembered.
    #[test]
    fn a_failed_probe_is_not_repeated_within_the_retry_period() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("infigraph");
        std::fs::write(&cli, b"half-written").unwrap();
        let cache = cache();
        let start = Instant::now();
        let calls = Cell::new(0);
        let probe = |_: &std::path::Path| {
            calls.set(calls.get() + 1);
            (calls.get() >= 4).then(|| "settled".to_string())
        };
        assert_eq!(probe_if_changed(&cache, &cli, &probe, start), None);
        for tick in 1..10 {
            let now = start + Duration::from_secs(tick);
            assert_eq!(probe_if_changed(&cache, &cli, &probe, now), None);
        }
        assert_eq!(calls.get(), 1, "ten calls within the period: one probe");

        let later = start + FAILED_PROBE_RETRY + Duration::from_secs(1);
        assert_eq!(probe_if_changed(&cache, &cli, &probe, later), None);
        assert_eq!(calls.get(), 2, "the period over: asked again");

        // The install finishes: a new stamp is probed at once.
        std::fs::write(&cli, b"finished install").unwrap();
        assert_eq!(probe_if_changed(&cache, &cli, &probe, later), None);
        assert_eq!(calls.get(), 3);
        let after = later + FAILED_PROBE_RETRY + Duration::from_secs(1);
        assert_eq!(
            probe_if_changed(&cache, &cli, &probe, after).as_deref(),
            Some("settled")
        );
        assert_eq!(
            probe_if_changed(&cache, &cli, &probe, after).as_deref(),
            Some("settled")
        );
        assert_eq!(calls.get(), 4, "a success is remembered");
    }

    #[test]
    fn a_missing_binary_is_unknown() {
        let cache = cache();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            probe_if_changed(
                &cache,
                &dir.path().join("nope"),
                &|_| Some("x".into()),
                Instant::now()
            ),
            None
        );
    }
}
