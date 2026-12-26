//! Cross-process "ensure a watcher daemon is running for this repo"
//! primitive, shared by the CLI's `infigraph watch` auto-start and MCP's
//! opportunistic/bootstrap watch-start paths (toggle-gated — see
//! `watch_daemon_mode_enabled`). Generalizes what used to be CLI-only
//! (`spawn_watcher`/`ensure_watcher_running` in `infigraph-cli`), which
//! assumed the calling process *was* the binary to re-exec
//! (`std::env::current_exe()`) — that assumption breaks when the caller is
//! `infigraph-mcp`, which has no `watch` subcommand of its own. Callers now
//! pass the target binary path explicitly.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Result;

/// Every variable whose mere presence means "don't opportunistically start a
/// watcher here" -- the CI detectors plus the explicit `INFIGRAPH_NO_WATCH`
/// opt-out. Public because tests that exercise the opportunistic auto-start
/// path have to suppress exactly this set to reach it (GitHub Actions sets
/// both `CI` and `GITHUB_ACTIONS` on every runner, so an
/// `ensure_daemon_running` == `Spawned` assertion is otherwise unreachable
/// under CI on every platform). Exporting it keeps those tests driven by
/// this list rather than by hand-copied duplicates that drift out of sync.
pub const CI_ENV_VARS: &[&str] = &[
    "CI",
    "GITHUB_ACTIONS",
    "JENKINS_URL",
    "BUILDKITE",
    "GITLAB_CI",
    "INFIGRAPH_NO_WATCH",
];

/// True under CI or when watching has been explicitly opted out of via
/// `INFIGRAPH_NO_WATCH`. Single source of truth — previously duplicated
/// verbatim as `infigraph-cli::index::is_ci()`.
pub fn is_ci_env() -> bool {
    CI_ENV_VARS.iter().any(|v| std::env::var_os(v).is_some())
}

/// Whether the active backend is remote (Neo4j/Postgres) rather than the
/// default local Kùzu. Single source of truth — previously duplicated as
/// `is_neo4j_backend()` (infigraph-cli) and `is_remote_mode()`
/// (infigraph-mcp), both checking the same `INFIGRAPH_BACKEND` env var.
/// File watching is meaningless under remote mode: reindexing there is
/// driven by webhooks, not local file-change events.
pub fn is_remote_backend() -> bool {
    crate::selected_backend() == crate::BackendChoice::Neo4j
}

/// Whether daemon-mode watching is active. Aliases `daemon_backend_selected`
/// (`INFIGRAPH_BACKEND=daemon`) rather than reading its own env var --
/// `INFIGRAPH_WATCH_DAEMON` used to be an independent toggle, but setting it
/// without also selecting the daemon backend left a real hazard: the
/// watcher would become a real daemon process holding its own `Database`
/// handle on the live graph, while the calling process -- still on the
/// local Kuzu backend -- opened a second, independent `Database` object on
/// the same path for its own writes. One env var now controls both.
pub fn watch_daemon_mode_enabled() -> bool {
    crate::daemon_backend_selected()
}

/// Outcome of an `ensure_daemon_running` call.
#[derive(Debug, PartialEq, Eq)]
pub enum DaemonStartOutcome {
    /// A daemon is already alive for this repo (lock held), watching is
    /// inapplicable (CI / remote backend), or the project simply hasn't been
    /// indexed yet (no `.infigraph` at `root`) — no-op either way. The
    /// "not indexed yet" case is a benign precondition-not-met state (e.g.
    /// the very first `infigraph index` on a fresh project, before
    /// `.infigraph` exists), not an actionable failure, so it's folded into
    /// this silent variant rather than `Failed`.
    AlreadyRunning,
    /// This call won the lock race and spawned a new daemon process.
    Spawned,
    /// Spawn was attempted but failed (e.g. binary not found, OS-level spawn
    /// error, lock-probe I/O error).
    Failed(String),
}

/// Ensure a detached `infigraph watch` daemon is running for `root`,
/// re-exec'ing `watch_binary` (the CLI binary path — the CLI passes its own
/// `current_exe()`; MCP passes a resolved sibling binary path, since
/// `infigraph-mcp` has no `watch` subcommand). Coordinates through the same
/// `.infigraph/watch.lock` every watcher entry point already uses, so this
/// is safe to call redundantly from multiple processes — at most one spawn
/// wins. Note: there is a narrow, pre-existing race between the trial lock
/// probe below and the daemon's own lock acquisition at startup — this
/// mirrors the original CLI implementation's behavior exactly and is not
/// newly introduced here; closing it is out of scope for this plan.
///
/// Respects the CI/`INFIGRAPH_NO_WATCH` opt-out -- appropriate here, since
/// every caller of this function wants a daemon purely for the file-watching
/// *convenience*, which is fine to skip in CI/sandboxed environments. A
/// caller for whom a daemon is a hard correctness requirement instead (i.e.
/// `INFIGRAPH_BACKEND=daemon` was explicitly selected, so writes have
/// nowhere to go without one) must use [`ensure_daemon_running_required`],
/// which does not honor that opt-out.
pub fn ensure_daemon_running(root: &Path, watch_binary: &Path) -> DaemonStartOutcome {
    if is_ci_env() {
        return DaemonStartOutcome::AlreadyRunning;
    }
    ensure_daemon_running_required(root, watch_binary)
}

/// Like [`ensure_daemon_running`], but does not honor the CI/
/// `INFIGRAPH_NO_WATCH` convenience opt-out -- for callers where a daemon is
/// a hard requirement, not a nicety. `INFIGRAPH_BACKEND=daemon` is an
/// explicit request that every write route through a daemon; suppressing
/// the one thing that makes that possible because `INFIGRAPH_NO_WATCH`
/// happened to also be set (e.g. leaked from a shared shell profile) used to
/// mean every write silently blocked for its own multi-minute timeout
/// instead of either working or failing fast. Still respects
/// [`is_remote_backend`]: a daemon is meaningless under the Neo4j backend
/// regardless of which opt-out is in play.
/// "A daemon exists to serve this root's routed access" -- not a
/// convenience, a hard requirement.
///
/// `INFIGRAPH_BACKEND=daemon` means every covered write *and, since reads
/// were routed, every read* goes through a daemon. No daemon means a write
/// blocks until its own multi-minute timeout with nothing consuming the
/// request, and a read fails outright. So this both (a) attempts to start
/// one regardless of the CI/`INFIGRAPH_NO_WATCH` opt-out -- that opt-out
/// skips an optional convenience, and a backend the caller explicitly
/// selected is not optional -- and (b) fails fast with an actionable
/// message rather than letting the first access discover the problem.
///
/// Shared by `CodeIndex::init` (code graph) and `DocIndex::init`
/// (documents), so both routed stores get the same guarantee.
pub fn ensure_daemon_for_routed_access(root: &Path) -> anyhow::Result<()> {
    use anyhow::Context;

    let lock_path = root.join(".infigraph").join("watch.lock");
    if daemon_is_alive(&lock_path) {
        crate::daemon::lease::hold(root);
        return Ok(());
    }

    let watch_binary = std::env::current_exe()
        .map_err(anyhow::Error::from)
        .and_then(|exe| resolve_cli_binary_sibling_of(&exe))
        .context("could not locate the infigraph CLI binary to start a daemon")?;

    if let DaemonStartOutcome::Failed(e) = ensure_daemon_running_required(root, &watch_binary) {
        anyhow::bail!(
            "reads and writes for {} go through a daemon (the default backend), but starting \
             one failed: {e}. Start one manually with `infigraph daemon`, or set {}={} to \
             work locally in this process.",
            root.display(),
            crate::BACKEND_ENV,
            crate::LOCAL_BACKEND
        );
    }

    if !wait_for_daemon_ready(&lock_path, std::time::Duration::from_secs(10)) {
        return Err(no_daemon_came_up(
            root,
            "reads would fail and writes would block until their own timeout instead of \
             failing here",
        ));
    }
    Ok(())
}

/// The error for a daemon-routed operation when no daemon came up after an
/// auto-start attempt -- one wording for every caller, with `consequence`
/// saying what this caller cannot do without one. The opt-out is spelled as
/// an explicit local backend: since #159 an *unset* `INFIGRAPH_BACKEND` is
/// the daemon backend, so "unset it to work locally" is wrong advice.
pub fn no_daemon_came_up(root: &Path, consequence: &str) -> anyhow::Error {
    // Where worktrees share one graph, a worktree is in it once a command
    // that indexes has run there, which is also what makes its `.infigraph`.
    let shared = crate::place::StorePlace::of(root).is_shared();
    if shared && !root.join(".infigraph").exists() {
        return anyhow::anyhow!(
            "{} has not been indexed into the graph its repository's worktrees share, so \
             {consequence}. Run `infigraph index` there.",
            root.display()
        );
    }
    let unindexed_worktree = !shared
        && crate::project::is_linked_worktree_root(root)
        && !crate::place::code_store_present(root);
    if unindexed_worktree {
        return anyhow::anyhow!(
            "{} is a linked worktree with no index of its own, so {consequence}. Run \
             `infigraph worktree init` there (it never reads the checkout's graph).",
            root.display()
        );
    }
    anyhow::anyhow!(
        "no daemon came up for {} (auto-start attempted), and {consequence}. Check \
         `infigraph ps` / the daemon log, start one with `infigraph daemon`, or set {}={} \
         to work locally in this process.",
        root.display(),
        crate::BACKEND_ENV,
        crate::LOCAL_BACKEND
    )
}

/// Make this process lead its own process group, so its descendants can be
/// killed as a unit without any risk of reaching anything else.
///
/// A daemon spawned by [`spawn_daemon`] already leads one (`setsid`), but
/// `infigraph daemon` run straight from a shell does not -- it would sit in
/// that shell job's group, alongside whatever else the user has in the
/// pipeline. [`kill_own_process_group`] refuses to fire unless leadership
/// actually holds, and this is what makes it hold.
///
/// Best-effort: `setpgid` returns `EPERM` when the caller is already a
/// session leader, which is the success case arriving by another name.
pub fn lead_own_process_group() {
    #[cfg(unix)]
    unsafe {
        libc::setpgid(0, 0);
    }
}

/// Whether this process leads its own process group -- i.e. whether the
/// group contains this process and its descendants and nothing else.
pub fn leads_own_process_group() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: both are argument-less getters that cannot fail.
        unsafe { libc::getpgrp() == libc::getpid() }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Kill every descendant of this process, for an exit path that will not
/// run any destructor.
///
/// SCIP indexers are spawned with `tokio::process` and `kill_on_drop(true)`,
/// which reaps them when the future is dropped. The daemon's shutdown
/// watchdog does not drop anything -- it calls `std::process::exit`, and
/// that runs no destructors at all. So `kill_on_drop` never fires, and a
/// `rust-analyzer` run outlives the daemon that wanted it: on sittir one
/// kept going for 51 minutes after its parent was gone, finished, wrote
/// 65 MB of `.scip` nobody would ever read, and left the graph un-enriched
/// (#163). This is the same shape as the read socket, whose `reclaim_name`
/// is also a `Drop` and was defeated by the same hard exit.
///
/// Kills the *group*, not the direct children: `rust-analyzer` spawns
/// `cargo metadata`, so reaping only what we launched leaves grandchildren
/// behind.
///
/// Refuses unless [`leads_own_process_group`] holds. Without that check, an
/// `infigraph daemon` started from an interactive shell would signal that
/// shell job's whole group.
///
/// Deliberately has no unit test. Exercising it means sending `SIGKILL` to
/// the caller's own process group, and a test binary that happened to lead
/// its group would kill the whole test run -- a test that can destroy the
/// suite running it is worse than no test. The precondition it rests on
/// (`pgid == pid` for a real daemon) is verifiable from outside, and the
/// behaviour is verified end to end against a live daemon.
pub fn kill_own_process_group() -> bool {
    #[cfg(unix)]
    {
        if !leads_own_process_group() {
            return false;
        }
        // SAFETY: 0 means "this process's group", which the guard above has
        // just established is ours alone. This kills us too, which is the
        // intent -- the caller is on its way to `exit` regardless, and
        // anything that must happen first must already have happened.
        unsafe {
            libc::killpg(0, libc::SIGKILL);
        }
        true
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Kill the process group led by `pid` -- for reaping a *dead* daemon's
/// descendants from a fresh one (#180 ask 2).
///
/// [`kill_own_process_group`] can only signal the caller's own group, which is
/// no help on the death paths that run no code at all: a `SIGKILL`, or an lbug
/// `SIGABRT` (#132). Those leave the SCIP indexer alive with its output
/// orphaned, and nothing reaps it -- the 6h scratch sweep only deletes files,
/// it never kills processes.
///
/// `pid` doubles as the group id for any real daemon, because
/// [`lead_own_process_group`] makes `pgid == pid`. That is what lets a fresh
/// daemon reap an old run knowing nothing but the pid recorded in its scratch
/// filenames. The group id stays valid while any member lives, so this still
/// reaches the orphans after the leader itself is gone.
///
/// Refuses three cases: our own pid, our own group (which
/// [`kill_own_process_group`] exists for, and which would kill the caller), and
/// pid 0 or 1 -- `killpg(0, ...)` means "every process in the caller's session".
/// Returns whether a signal was actually sent.
pub fn kill_process_group(pid: u32) -> bool {
    #[cfg(unix)]
    {
        signal_process_group(pid, libc::SIGKILL)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// SIGTERM to the process group led by `pid`: the polite half of
/// [`kill_process_group`], with the same refusals. Returns whether a signal
/// was actually sent.
pub fn terminate_process_group(pid: u32) -> bool {
    #[cfg(unix)]
    {
        signal_process_group(pid, libc::SIGTERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// The one place a group is signalled by pid, so the refusals live once: our
/// own pid, our own group, and pid 0 or 1.
#[cfg(unix)]
fn signal_process_group(pid: u32, signal: libc::c_int) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    // SAFETY: argument-less getter that cannot fail.
    if unsafe { libc::getpgrp() } == pid as i32 {
        return false;
    }
    // SAFETY: `pid` is a positive group id, and is neither ours nor
    // reserved -- both checked above. A group that is already gone fails
    // with ESRCH, which is the no-op case arriving as an error.
    unsafe {
        libc::killpg(pid as i32, signal);
    }
    true
}

pub fn ensure_daemon_running_required(root: &Path, watch_binary: &Path) -> DaemonStartOutcome {
    let outcome = start_or_find_daemon(root, watch_binary);
    // Lease whatever daemon now serves this root (#38): every client passes
    // through here or `ensure_daemon_for_routed_access`, so this is what
    // keeps a daemon alive for as long as anyone uses it. `AlreadyRunning`
    // also covers "not indexed" and "remote", hence the liveness check.
    match &outcome {
        DaemonStartOutcome::Spawned => crate::daemon::lease::hold_spawned(root),
        DaemonStartOutcome::AlreadyRunning
            if daemon_is_alive(&root.join(".infigraph").join("watch.lock")) =>
        {
            crate::daemon::lease::hold(root)
        }
        _ => {}
    }
    outcome
}

fn start_or_find_daemon(root: &Path, watch_binary: &Path) -> DaemonStartOutcome {
    if is_remote_backend() {
        return DaemonStartOutcome::AlreadyRunning;
    }

    // A daemon belongs to a project, never to a directory inside one (#196).
    // Starting one on a subdirectory used to leave `daemon.log` and
    // `watch.lock` in it: the child resolved its cwd back to the project
    // root and lost the race for the real daemon's lock, every time.
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let owner = crate::project::resolve_project_root(&canonical);
    if owner != canonical {
        return DaemonStartOutcome::Failed(format!(
            "{} is inside the project at {} -- a daemon runs only at a project root",
            root.display(),
            owner.display()
        ));
    }

    // Nor to a directory that is not a project at all: `$HOME`, whose
    // `.infigraph` is the global store, or a folder of several projects. The
    // daemon refuses these itself, but refusing here means no daemon is
    // spawned just to be turned away, and the caller hears why (#207).
    if let Err(e) = crate::daemon::ensure_watchable_root(&canonical) {
        return DaemonStartOutcome::Failed(e.to_string());
    }

    let tg_dir = root.join(".infigraph");
    // A linked worktree whose code store is gone (reclaimed by `worktree
    // clean`, never made) is not indexed, however much else its `.infigraph/`
    // holds: a read must not start a daemon there that would make an empty
    // graph. `infigraph worktree init` / `index` makes the store.
    //
    // Where worktrees share one graph the store is the repository's: a
    // worktree is in use once it has an `.infigraph` of its own, which the
    // first command run in it makes, and the repository has a graph.
    //
    // The place's directory, not the graph file, is what a shared worktree
    // waits for: a graph that was set aside or removed is rebuilt by a full
    // index, which is served by the very daemon this starts.
    let place = crate::place::StorePlace::of(&canonical);
    let indexed = tg_dir.exists()
        && if place.is_shared() {
            place.dir().exists()
        } else {
            !crate::project::is_linked_worktree_root(&canonical)
                || crate::graph::names::store_present(&tg_dir)
        };
    if !indexed {
        // Not yet indexed (e.g. the very first `infigraph index` on a fresh
        // project, called before `.infigraph` is created). This is an
        // expected precondition-not-met state, not a failure — treat it the
        // same as "nothing to do" so callers don't surface a spurious
        // "Failed to start watcher" message on ordinary first-time use.
        return DaemonStartOutcome::AlreadyRunning;
    }

    let lock_path = tg_dir.join("watch.lock");
    match crate::lockfile::try_acquire(&lock_path, "watch-daemon-probe") {
        Ok(Some(guard)) => {
            // We won the trial lock — nobody else is watching. Release it
            // immediately (the daemon process re-acquires its own
            // long-lived hold on startup) and spawn.
            drop(guard);
            spawn_daemon(root, &tg_dir, watch_binary)
        }
        Ok(None) => {
            // Judge staleness against the binary we would spawn, not this
            // process's own build -- see `holder_is_stale_build`.
            let installed = crate::daemon::installed_build_hash_of(watch_binary);
            if !prune_stale_daemon(&lock_path, installed.as_deref()) {
                return DaemonStartOutcome::AlreadyRunning;
            }
            // The stale holder was pruned (or was already dead) and the
            // lock should now be free — retry once.
            match crate::lockfile::try_acquire(&lock_path, "watch-daemon-probe") {
                Ok(Some(guard)) => {
                    drop(guard);
                    spawn_daemon(root, &tg_dir, watch_binary)
                }
                Ok(None) => DaemonStartOutcome::AlreadyRunning,
                Err(e) => DaemonStartOutcome::Failed(e.to_string()),
            }
        }
        Err(e) => DaemonStartOutcome::Failed(e.to_string()),
    }
}

/// Whether a daemon currently holds `lock_path` (i.e. is genuinely running,
/// not just left a stale payload behind). The single canonical liveness
/// check for `watch.lock` -- every caller across the CLI, MCP, and core that
/// needs to know "is a daemon here" should use this rather than duplicating
/// the try-acquire-and-release probe.
pub fn daemon_is_alive(lock_path: &Path) -> bool {
    if !lock_path.exists() {
        return false;
    }
    crate::lockfile::try_acquire(lock_path, "daemon-liveness-probe")
        .ok()
        .flatten()
        .is_none()
}

/// Poll [`daemon_is_alive`] until it turns true or `budget` elapses. Exists
/// because daemon startup is asynchronous: `ensure_daemon_running`/
/// `ensure_daemon_running_required` return at spawn time, and the child
/// needs a moment to actually acquire `watch.lock`.
pub fn wait_for_daemon_ready(lock_path: &Path, budget: Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if daemon_is_alive(lock_path) {
            return true;
        }
        if start.elapsed() >= budget {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// One live process this sweep judged to be an orphaned daemon: an
/// `infigraph daemon` still running against a root that no longer exists.
#[derive(Debug, Clone)]
pub struct OrphanedDaemon {
    pub pid: u32,
    pub cwd: PathBuf,
}

/// Find every live `infigraph daemon` process whose watched root has been
/// deleted, without touching any of them.
///
/// This exists as a backstop for the watch loop's own self-check (see
/// `run_write_coordinator`, which now shuts itself down once its root
/// disappears): that check only runs while the loop is actually ticking, so
/// a daemon that's wedged (stuck on a lock, a hung query) never reaches it.
///
/// A daemon's `watch.lock` -- the durable record `prune_stale_daemon` and
/// `infigraph doctor`/`infigraph ps` rely on -- lives *inside* the very
/// directory tree the daemon watches. Once that directory is `rm -rf`'d (a
/// deleted project, a test's tempdir), the lock file goes with it, so none
/// of those lock-file-driven mechanisms can discover the orphan anymore --
/// there is nothing left on disk pointing at it. The only remaining signal
/// is the live process itself: its OS-reported working directory, set once
/// at spawn by `build_daemon_command`'s `current_dir(root)`, still names
/// the now-gone path.
///
/// Three independent signals must all agree before a process counts as an
/// orphan (binary name, `daemon` in its own argv, and a genuinely missing
/// cwd) -- the same "don't trust a bare identity match" discipline
/// `prune_stale_daemon` documents for its own PID-reuse guard.
pub fn find_orphaned_daemons() -> Vec<OrphanedDaemon> {
    scan_live_processes(|pid, name, cmd, cwd| {
        is_orphaned_daemon(name, cmd, cwd).then(|| OrphanedDaemon {
            pid,
            // Checked non-None by `is_orphaned_daemon` just above.
            cwd: cwd
                .expect("cwd checked by is_orphaned_daemon")
                .to_path_buf(),
        })
    })
}

/// The one scan of live processes that both finders run: each process's pid,
/// name, argv and OS-reported cwd go to `pick`, and whatever it returns is
/// collected. Name and argv are the identity signals; see
/// [`is_infigraph_running`].
fn scan_live_processes<T>(
    mut pick: impl FnMut(u32, &str, &[String], Option<&Path>) -> Option<T>,
) -> Vec<T> {
    let mut sys = sysinfo::System::new();
    // Argv and cwd are the identity signals, and `sysinfo` loads neither
    // unless asked: a plain `refresh_processes` leaves every command line
    // empty, which matched nothing, silently.
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing()
            .with_cmd(sysinfo::UpdateKind::Always)
            .with_cwd(sysinfo::UpdateKind::Always),
    );

    let mut found = Vec::new();
    for (pid, proc) in sys.processes() {
        let cmd: Vec<String> = proc
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if let Some(item) = pick(
            pid.as_u32(),
            &proc.name().to_string_lossy(),
            &cmd,
            proc.cwd(),
        ) {
            found.push(item);
        }
    }
    found
}

/// Whether a process is an `infigraph <subcommand>`: the binary is named
/// `infigraph`, and `subcommand` is one of its own argv entries. The identity
/// half of every decision that has to find a process by what it is rather
/// than by a file on disk.
fn is_infigraph_running(proc_name: &str, cmd: &[String], subcommand: &str) -> bool {
    let lower = proc_name.to_ascii_lowercase();
    (lower == "infigraph" || lower == "infigraph.exe") && cmd.iter().any(|a| a == subcommand)
}

/// The three-signal decision `find_orphaned_daemons` applies to each live
/// process: binary name, `daemon` present in its own argv, and a `cwd` that
/// genuinely no longer exists on disk. Factored out as a pure function of
/// already-observed facts (rather than inline in the `sysinfo` loop above)
/// so it's directly unit-testable without spawning a real process.
fn is_orphaned_daemon(proc_name: &str, cmd: &[String], cwd: Option<&Path>) -> bool {
    if !is_infigraph_running(proc_name, cmd, "daemon") {
        return false;
    }
    match cwd {
        Some(cwd) => !cwd.exists(),
        None => false,
    }
}

/// Whether a live process is `infigraph <subcommand>` running for `root`: the
/// same name-and-argv identity as [`is_orphaned_daemon`], and a cwd that is
/// `root`. `index` spawns `scip-enrich`, and `ensure_daemon_running` a
/// daemon, with `current_dir(root)`, so the OS-reported cwd names the root
/// even after the directory is gone (which is what lets `worktree teardown`
/// find them then) and even after the files a daemon is normally found by
/// (`watch.lock`, its socket) have been unlinked. Both sides go through
/// `canonicalize_lenient`, since the OS reports a resolved path and a removed
/// directory cannot be canonicalized whole.
fn subcommand_belongs_to(
    proc_name: &str,
    cmd: &[String],
    cwd: Option<&Path>,
    root: &Path,
    subcommand: &str,
) -> bool {
    if !is_infigraph_running(proc_name, cmd, subcommand) {
        return false;
    }
    cwd.is_some_and(|cwd| {
        crate::project::canonicalize_lenient(&without_deleted_suffix(cwd))
            == crate::project::canonicalize_lenient(root)
    })
}

/// The path a process's reported cwd names once Linux's removal marker is
/// taken off. For a process whose directory was removed, `readlink
/// /proc/<pid>/cwd` is `<path> (deleted)` (macOS reports `<path>`), and
/// `sysinfo` strips that marker from `exe` but not from `cwd`. Stripped only
/// when the marked path does not exist, so a live directory that really is
/// named `... (deleted)` is left alone.
fn without_deleted_suffix(cwd: &Path) -> PathBuf {
    const MARK: &str = " (deleted)";
    match cwd.to_str().and_then(|s| s.strip_suffix(MARK)) {
        Some(bare) if !cwd.exists() => PathBuf::from(bare),
        _ => cwd.to_path_buf(),
    }
}

/// Every live `infigraph <subcommand>` running for `root`.
fn find_subcommand_for(root: &Path, subcommand: &str) -> Vec<u32> {
    scan_live_processes(|pid, name, cmd, cwd| {
        subcommand_belongs_to(name, cmd, cwd, root, subcommand).then_some(pid)
    })
}

/// Every live `infigraph daemon` running for `root`, found by what it is
/// rather than by the lock or socket files it normally answers through.
pub fn find_daemons_for(root: &Path) -> Vec<u32> {
    find_subcommand_for(root, "daemon")
}

/// The subset of `pids` that are still running AND still an `infigraph
/// daemon` (zombies do not count). Candidate pids are collected before a
/// stop request and then waited on for seconds, so "some process has this
/// pid" is not enough to signal it: the pid may have been reused, or a stale
/// lock payload may name a process that was never this root's daemon. The
/// cwd is deliberately not compared -- a daemon started by hand with
/// `--path` runs elsewhere.
pub fn live_daemons(pids: &[u32]) -> Vec<u32> {
    let named = scan_live_processes(|pid, name, cmd, _cwd| {
        (pids.contains(&pid) && is_infigraph_running(name, cmd, "daemon")).then_some(pid)
    });
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    named
        .into_iter()
        .filter(|pid| crate::ps::running_process(&sys, sysinfo::Pid::from_u32(*pid)).is_some())
        .collect()
}

/// SIGTERM every pid in `pids` that is still an `infigraph daemon` (the
/// graceful path [`kill_orphaned_daemon`] documents), wait up to `budget`,
/// and return those still running as one. Identity is re-checked before the
/// signal and on every pass, so a pid that has gone and been reused is
/// neither signalled nor reported as a survivor.
pub fn terminate_and_wait(pids: &[u32], budget: std::time::Duration) -> Vec<u32> {
    let mut alive = live_daemons(pids);
    for pid in &alive {
        kill_orphaned_daemon(*pid);
    }
    let deadline = std::time::Instant::now() + budget;
    while !alive.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        alive = live_daemons(&alive);
    }
    alive
}

/// Every live detached `infigraph scip-enrich` running for `root`.
pub fn find_scip_enrich_for(root: &Path) -> Vec<u32> {
    find_subcommand_for(root, "scip-enrich")
}

/// Stop every detached `scip-enrich` running for `root`, with everything it
/// started, and wait up to `wait` for them all to be gone. Returns the pids
/// of the `scip-enrich` processes it found.
///
/// `index` leaves the child running after it returns, and it keeps writing
/// into `.infigraph/` -- which makes a `git worktree remove` fail half-done
/// ("Directory not empty"). The worktree hook calls this before the remove
/// (`daemon-stop --wait`) and again after it (`worktree teardown`).
///
/// SIGKILL of the process group, like [`kill_process_group`] is used for
/// everywhere else (R2.5.1): the child installs no handler, and its
/// `kill_on_drop` indexers only die on a drop that a signal never runs, so a
/// gentler signal would be the same kill. It does not clean up its run-unique
/// scratch files when killed; the next enrichment reclaims them
/// (`reclaim_dead_scip_runs`), and a torn-down worktree's are gone with it.
///
/// `index` spawns the child as its own group leader, so the group reaches the
/// indexers and their own children (`rust-analyzer` starts `cargo metadata`).
/// A child spawned by an older binary did not lead a group, so every
/// descendant found through parent links is signalled individually as well.
pub fn stop_scip_enrich(root: &Path, wait: std::time::Duration) -> Vec<u32> {
    #[cfg(unix)]
    {
        let found = find_scip_enrich_for(root);
        if found.is_empty() {
            return found;
        }
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let mut doomed: Vec<u32> = Vec::new();
        for pid in &found {
            doomed.push(*pid);
            let mut frontier = vec![*pid];
            while let Some(parent) = frontier.pop() {
                for (child, proc) in sys.processes() {
                    if proc.parent().map(|p| p.as_u32()) == Some(parent)
                        && !doomed.contains(&child.as_u32())
                    {
                        doomed.push(child.as_u32());
                        frontier.push(child.as_u32());
                    }
                }
            }
        }
        for pid in &found {
            kill_process_group(*pid);
        }
        for pid in &doomed {
            if *pid > 1 && *pid != std::process::id() {
                // SAFETY: a positive pid that is neither reserved nor ours;
                // one that has already gone fails with ESRCH, a no-op.
                unsafe {
                    libc::kill(*pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }

        let deadline = std::time::Instant::now() + wait;
        loop {
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            let any_alive = doomed.iter().any(|pid| {
                crate::ps::running_process(&sys, sysinfo::Pid::from_u32(*pid)).is_some()
            });
            if !any_alive || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        found
    }
    #[cfg(not(unix))]
    {
        let _ = (root, wait);
        Vec::new()
    }
}

/// Terminate an orphaned daemon found by [`find_orphaned_daemons`]. Sends
/// SIGTERM -- the same graceful path Ctrl-C/`infigraph kill` already use,
/// which the watch loop already releases its lock cleanly on receipt of --
/// never SIGKILL: a daemon that's merely slow to notice its root is gone
/// still deserves the chance to shut down cleanly.
pub fn kill_orphaned_daemon(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .output();
    }
}

/// If `lock_path`'s current holder is dead, or alive but running a
/// different build than this process, terminate it and wait briefly for
/// it to actually exit. Returns `true` if the holder was found to be
/// stale (already dead, or signaled and confirmed to have exited), `false`
/// if the holder is live and current, no holder identity could be read at
/// all (nothing actionable to prune), or a signaled holder is still alive
/// once the wait budget runs out.
///
/// That last case matters: the lock file's payload disappearing is not
/// proof the signaled process is gone (`Drop for LockFile` clears the
/// payload and releases the flock before the process finishes unwinding
/// and actually exits), so a caller that treats "lock content gone" as
/// license to spawn a fresh daemon can end up racing a new watcher's
/// startup against the old one's last few hundred ms of shutdown --
/// or, if the signal was never delivered/handled at all, spawning a
/// second permanent watcher alongside a first that never leaves. Waiting
/// on the PID itself catches both.
///
/// PID-reuse guard: `LockInfo` (unlike the MCP instance registry) carries
/// no OS-reported process-start-time to re-verify against, so a bare PID
/// match is not on its own proof this is the process the lock named (same
/// hazard `instances::classify_instances` guards against). Before sending
/// any signal, this checks that the live process at that PID still looks
/// like an infigraph binary — if the PID was recycled for something else
/// entirely, it's left alone.
///
/// `pub`: besides being `ensure_daemon_running_required`'s own internal
/// step, this is also the right thing for a caller to run unconditionally
/// whenever a daemon already exists for a root -- independent of whatever
/// gate controls spawning a *new* daemon from nothing (e.g. MCP's
/// `auto_start_on_boot` toggle). Replacing an already-running stale-build
/// daemon with a fresh one is correctness upkeep, not new background
/// activity, so it shouldn't share that toggle.
/// Pure decision: is a live holder recording `holder_build_hash` stale
/// relative to `installed_build_hash` -- the hash of the binary a fresh
/// daemon would be spawned from (see `daemon::installed_build_hash_of`)?
/// Deliberately NOT relative to `crate::build_hash()`: that is the judging
/// process's own build, which is exactly wrong when the judge is the
/// out-of-date one (#135 -- an `infigraph-mcp` started before an install
/// was SIGTERMing every daemon on the *new* build and respawning it from
/// the on-disk binary it would judge stale again). `None` (couldn't
/// determine what's installed) never justifies signalling a live process.
pub fn holder_is_stale_build(holder_build_hash: &str, installed_build_hash: Option<&str>) -> bool {
    match installed_build_hash {
        Some(installed) => holder_build_hash != installed,
        None => false,
    }
}

pub fn prune_stale_daemon(lock_path: &Path, installed_build_hash: Option<&str>) -> bool {
    let Some(holder) = crate::lockfile::read_holder(lock_path) else {
        return false;
    };
    // Live and current (relative to what's installed): nothing to prune.
    end_daemon_if(
        &holder,
        |h| holder_is_stale_build(&h.build_hash, installed_build_hash),
        std::time::Duration::from_secs(2),
    )
}

/// End the daemon `watch.lock` names under `root` if it has latched a fault
/// that a fresh process can clear (#165) -- a full disk it may itself be
/// holding through an unlinked graph, or a graph it cannot reopen. Called
/// by `rebuild` only: a healthy daemon, or one refusing writes for growth,
/// is never ended, because build-fresh-then-swap exists so readers keep the
/// old graph throughout a rebuild.
///
/// Returns the fault it acted on once that daemon has exited, `Ok(None)`
/// when there was nothing to do, and an error when the daemon would not
/// exit. The caller starts the replacement.
pub fn end_faulted_daemon(
    root: &Path,
) -> anyhow::Result<Option<crate::daemon::fault::DaemonFault>> {
    let infigraph_dir = root.join(".infigraph");
    let Some(fault) =
        crate::daemon::fault::live_fault(&infigraph_dir).filter(|f| f.class.cleared_by_restart())
    else {
        return Ok(None);
    };
    // Only the daemon that recorded the fault: a record is never grounds to
    // end some other process holding the lock.
    let lock_path = infigraph_dir.join("watch.lock");
    let Some(holder) =
        crate::lockfile::read_holder(&lock_path).filter(|h| h.pid == fault.holder.pid)
    else {
        return Ok(None);
    };
    // `daemon-restart`'s budget: a daemon asked to stop first waits out
    // whatever it has in flight.
    if end_daemon_if(&holder, |_| true, std::time::Duration::from_secs(10)) {
        Ok(Some(fault))
    } else {
        anyhow::bail!(
            "the daemon (pid {}) is stuck ({fault}) and did not exit when asked -- \
             `infigraph kill {}`, then retry",
            holder.pid,
            holder.pid
        )
    }
}

/// End the daemon `holder` names when `should_end` says to, and report
/// whether it is gone within `budget`. A pid that is no longer running is
/// already gone.
fn end_daemon_if(
    holder: &crate::lockfile::LockInfo,
    should_end: impl FnOnce(&crate::lockfile::LockInfo) -> bool,
    budget: std::time::Duration,
) -> bool {
    let spid = sysinfo::Pid::from_u32(holder.pid);
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);

    let Some(proc) = crate::ps::running_process(&sys, spid) else {
        // PID isn't running at all -- the lock is simply stale (the holder
        // crashed or was killed without releasing it). Nothing to signal;
        // the caller's retry-acquire will pick up the now-free lock.
        return true;
    };

    if !should_end(holder) {
        return false;
    }

    // Exact match against the real CLI binary names only -- a substring
    // check (e.g. "contains infigraph") would also match this very test
    // binary (`infigraph_core-<hash>`) and any other infigraph-* crate's
    // build/test artifacts, defeating the guard entirely.
    let proc_name = proc.name().to_string_lossy().to_ascii_lowercase();
    let looks_like_infigraph = proc_name == "infigraph" || proc_name == "infigraph.exe";
    if !looks_like_infigraph {
        // The PID was recycled for an unrelated process. Leave it alone --
        // the lock file is just stale metadata pointing at a dead holder;
        // nothing here to terminate.
        return false;
    }

    // Ask it to exit. The watch loop already releases watch.lock cleanly on
    // SIGTERM (the same path Ctrl-C/`kill` already trigger), so this is not
    // a hard kill.
    #[cfg(unix)]
    unsafe {
        libc::kill(holder.pid as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &holder.pid.to_string()])
            .output();
    }

    const DELAY: std::time::Duration = std::time::Duration::from_millis(100);
    let attempts = (budget.as_millis() / DELAY.as_millis()).max(1) as u32;
    wait_for_pid_exit(spid, &mut sys, attempts, DELAY)
}

/// Confirm a daemon that was asked to stop is *really* gone: the lock must
/// be free AND the process that held it must have left the process table.
///
/// [`daemon_is_alive`] alone is not enough. A daemon releases `watch.lock`
/// while it is still draining in-flight work and closing the graph, so a
/// caller polling only the lock can spawn a replacement while the old
/// process still has the graph open read-write -- two writers on one graph,
/// and the orphan is invisible to `infigraph ps`, which enumerates lock
/// holders and so cannot see a process that has already let go of one.
/// Observed on sittir (2026-09-08): a `daemon-restart` landing while the old
/// daemon was importing SCIP results left it alive holding `graph` and
/// `docs.kuzu`, and the replacement logged `init error: ... locked by PID
/// <orphan>` on every document change until the orphan was killed by hand.
///
/// `holder_pid` must be read from the lock *before* the stop request is
/// sent -- by the time this matters the payload naming it is already gone.
/// `None` means the caller could not determine a holder, in which case a
/// free lock is the only available evidence.
pub fn confirm_daemon_exited(
    lock_path: &Path,
    holder_pid: Option<u32>,
    budget: std::time::Duration,
) -> bool {
    const DELAY: std::time::Duration = std::time::Duration::from_millis(100);
    let attempts = (budget.as_millis() / DELAY.as_millis()).max(1) as u32;

    // The lock half first: it is the cheap check, and until it clears the
    // holder has not even begun releasing.
    let mut lock_free = false;
    for _ in 0..attempts {
        if !daemon_is_alive(lock_path) {
            lock_free = true;
            break;
        }
        std::thread::sleep(DELAY);
    }
    if !lock_free {
        return false;
    }

    // Then the process half, via the same helper `prune_stale_daemon` uses
    // after its own SIGTERM -- one definition of "wait for a pid to go".
    match holder_pid {
        None => true,
        Some(pid) => {
            let mut sys = sysinfo::System::new();
            wait_for_pid_exit(sysinfo::Pid::from_u32(pid), &mut sys, attempts, DELAY)
        }
    }
}

/// Poll `sys` for `pid` up to `attempts` times, `delay` apart. Returns
/// `true` as soon as the PID is no longer found running, `false` if it's
/// still alive after the last attempt. Split out from [`prune_stale_daemon`]
/// so the wait-then-confirm logic is testable against a real, deterministic
/// child process instead of a live SIGTERM/signal-handling race.
fn wait_for_pid_exit(
    pid: sysinfo::Pid,
    sys: &mut sysinfo::System,
    attempts: u32,
    delay: std::time::Duration,
) -> bool {
    for _ in 0..attempts {
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        if crate::ps::running_process(sys, pid).is_none() {
            return true;
        }
        std::thread::sleep(delay);
    }
    false
}

/// Build (without spawning) the `Command` used to launch a detached
/// `infigraph daemon` child for `root`. Exposed as `pub` — separate from
/// [`spawn_daemon`] — so integration tests can assert on the command's
/// configuration (e.g. its env mutations) directly, without needing to
/// actually spawn and observe a real child process.
pub fn build_daemon_command(root: &Path, tg_dir: &Path, watch_binary: &Path) -> Command {
    // Append, never truncate: multiple spawn attempts can race to acquire
    // watch.lock (see ensure_daemon_running's probe-then-spawn window), and
    // every attempt -- winner and losers alike -- opens this same file for
    // its child's stderr before the race is decided. O_APPEND makes each
    // write atomically seek-to-end, so a losing child's short "another
    // watcher is already running" message lands after the winner's output
    // instead of truncating it away.
    let log_path = tg_dir.join("daemon.log");
    // R7.3 (#83): cap before handing the file to the child as its stderr.
    // Rotate-at-spawn is the only safe point -- once the fd is inherited,
    // the child appends for its whole lifetime.
    crate::logrotate::rotate_if_over(&log_path, 10 * 1024 * 1024);
    let stderr_target = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(f) => Stdio::from(f),
        Err(_) => Stdio::null(),
    };

    let mut cmd = Command::new(watch_binary);
    cmd.arg("daemon")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_target)
        // Pin, don't unset: the daemon must open the graph itself, and
        // once local stops being the default (#159) an unset variable
        // means "route", i.e. route to the daemon we are spawning.
        .env(crate::BACKEND_ENV, crate::LOCAL_BACKEND);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    cmd
}

/// Wait on a spawned daemon from a parked thread, so its exit is collected
/// at once instead of leaving it as this process's zombie until we exit.
/// `setsid` detaches the daemon's session, not its parentage: a long-lived
/// spawner (the MCP server) is still its parent, and on Linux every daemon it
/// outlived used to linger in the process table. The thread only waits; it
/// dies with this process, and a daemon outliving us is reparented as usual.
fn reap_in_background(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name("infigraph-daemon-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn spawn_daemon(root: &Path, tg_dir: &Path, watch_binary: &Path) -> DaemonStartOutcome {
    // #141: say so up front if the daemon we are about to launch is not the
    // build we are (one subprocess, once per binary path per process).
    crate::daemon::warn_if_cli_build_differs(watch_binary);
    let mut cmd = build_daemon_command(root, tg_dir, watch_binary);
    match cmd.spawn() {
        Ok(child) => {
            reap_in_background(child);
            DaemonStartOutcome::Spawned
        }
        Err(e) => DaemonStartOutcome::Failed(e.to_string()),
    }
}

/// Locate the `infigraph` CLI binary as a sibling of the currently-running
/// executable (used by MCP, which has no `watch` subcommand of its own).
pub fn resolve_cli_binary_sibling_of(current_exe: &Path) -> Result<std::path::PathBuf> {
    let dir = current_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no parent directory for {}", current_exe.display()))?;
    let name = if cfg!(windows) {
        "infigraph.exe"
    } else {
        "infigraph"
    };
    let candidate = dir.join(name);
    if candidate.exists() {
        return Ok(candidate);
    }
    // A `cargo test` executable is not a sibling of the CLI: it sits below
    // the profile directory that holds `infigraph`, and how far below depends
    // on cargo's layout -- `<profile>/deps/<test>-<hash>` (old) or
    // `<profile>/build/<pkg>/<hash>/out/<test>` (observed with cargo 1.100.0,
    // no config key of ours selecting it). So walk up to the nearest ancestor
    // that is a profile directory (it has a `deps` or `build` directory) and
    // take its CLI; never a fixed depth. The walk ends at a directory holding
    // `Cargo.toml` or `.git` (a test run from an odd location must not climb
    // into an unrelated tree). Production installs place `infigraph` and
    // `infigraph-mcp` as true siblings, so the check above already succeeds
    // for them and this walk is never reached.
    for ancestor in dir.ancestors().skip(1) {
        let is_profile_dir = ancestor.join("deps").is_dir() || ancestor.join("build").is_dir();
        if is_profile_dir && ancestor.join(name).exists() {
            return Ok(ancestor.join(name));
        }
        if ancestor.join("Cargo.toml").exists() || ancestor.join(".git").exists() {
            break;
        }
    }
    Err(anyhow::anyhow!(
        "expected infigraph CLI binary at {}",
        candidate.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::{daemon_is_alive, holder_is_stale_build, prune_stale_daemon};
    // Only the `cfg(unix)` tests below call these.
    #[cfg(unix)]
    use super::{confirm_daemon_exited, wait_for_pid_exit};
    use crate::lockfile::LockInfo;

    /// A profile directory under `root` holding a fake CLI, with `layout`'s
    /// test executable directory made; returns (the exe path, the CLI path).
    fn profile_with_cli(
        root: &std::path::Path,
        exe_dir: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let profile = root.join("target").join("release");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        std::fs::create_dir_all(profile.join("build")).unwrap();
        let cli = profile.join("infigraph");
        std::fs::write(&cli, "").unwrap();
        let dir = profile.join(exe_dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("some_test-1234"), cli)
    }

    #[test]
    fn a_test_executable_in_the_old_layout_finds_the_profiles_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let (exe, cli) = profile_with_cli(tmp.path(), "deps");
        assert_eq!(super::resolve_cli_binary_sibling_of(&exe).unwrap(), cli);
    }

    #[test]
    fn a_test_executable_in_the_per_hash_layout_finds_the_profiles_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let (exe, cli) = profile_with_cli(tmp.path(), "build/infigraph-core/0123456789abcdef/out");
        assert_eq!(super::resolve_cli_binary_sibling_of(&exe).unwrap(), cli);
    }

    #[test]
    fn a_profile_without_the_cli_is_an_error_and_never_borrows_one_from_above() {
        let tmp = tempfile::tempdir().unwrap();
        let (exe, cli) = profile_with_cli(tmp.path(), "build/infigraph-core/0123/out");
        std::fs::remove_file(&cli).unwrap();
        // A binary of the same name above the profile belongs to something else.
        std::fs::write(tmp.path().join("target").join("infigraph"), "").unwrap();
        std::fs::write(tmp.path().join("infigraph"), "").unwrap();
        assert!(super::resolve_cli_binary_sibling_of(&exe).is_err());
    }

    #[test]
    fn the_walk_stops_at_a_project_root_before_reaching_a_profile_directory() {
        let tmp = tempfile::tempdir().unwrap();
        // A profile with a CLI exists, but the executable lives in a project
        // (Cargo.toml) that is not inside it.
        let (_, _cli) = profile_with_cli(tmp.path(), "deps");
        let project = tmp.path().join("target").join("release").join("other");
        let nested = project.join("x").join("y");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(project.join("Cargo.toml"), "").unwrap();
        assert!(super::resolve_cli_binary_sibling_of(&nested.join("t")).is_err());
    }

    fn write_lock_info(path: &std::path::Path, info: &LockInfo) {
        std::fs::write(path, serde_json::to_string(info).unwrap()).unwrap();
    }

    /// `infigraph index` in `$HOME` used to spawn a daemon there, which
    /// attached a doc watcher to the whole home directory before its own root
    /// check refused (#207). No spawn is attempted at all now: the binary
    /// path here does not exist, so any spawn would fail with a different
    /// message.
    #[test]
    fn no_daemon_is_started_for_the_global_store_root() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();
        std::fs::write(tmp.path().join(".infigraph").join("registry.json"), "{}").unwrap();
        match super::start_or_find_daemon(
            tmp.path(),
            std::path::Path::new("/nonexistent/infigraph"),
        ) {
            super::DaemonStartOutcome::Failed(msg) => {
                assert!(msg.contains("home directory"), "{msg}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn daemon_is_alive_when_lock_held() {
        let tmp = tempfile::tempdir().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&tg_dir).unwrap();
        let lock_path = tg_dir.join("watch.lock");

        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        file.lock_exclusive().unwrap();

        assert!(daemon_is_alive(&lock_path));

        file.unlock().unwrap();
        assert!(!daemon_is_alive(&lock_path));
    }

    #[test]
    fn daemon_is_alive_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        // No `.infigraph` dir at all — simulates probing a project that was
        // never indexed. `daemon_is_alive` must be a pure read: it must not
        // create the lock file (or its parent dir) as a side effect of
        // merely checking status.
        let infigraph_dir = tmp.path().join(".infigraph");
        let lock_path = infigraph_dir.join("watch.lock");
        assert!(!infigraph_dir.exists());

        assert!(!daemon_is_alive(&lock_path));

        assert!(
            !infigraph_dir.exists(),
            "daemon_is_alive must not create .infigraph as a side effect of probing"
        );
        assert!(
            !lock_path.exists(),
            "daemon_is_alive must not create watch.lock as a side effect of probing"
        );
    }

    /// A holder PID that no longer exists at all: the lock is simply stale
    /// (the process crashed or was `kill -9`'d without releasing it), so
    /// there's nothing to signal — but it must still be reported as prunable
    /// so the caller retries the acquisition.
    /// #196: a daemon is never started for a directory inside a project --
    /// not even when a stray `.infigraph/` there passes the "has a store"
    /// precondition -- and the refusal leaves no `daemon.log` behind.
    #[test]
    fn a_daemon_is_never_started_inside_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        std::fs::write(root.join(".infigraph").join(crate::graph::names::STEM), b"").unwrap();
        let sub = root.join("packages").join("src");
        std::fs::create_dir_all(sub.join(".infigraph")).unwrap();

        let outcome = super::ensure_daemon_running_required(
            &sub,
            std::path::Path::new("/nonexistent/infigraph"),
        );
        match outcome {
            super::DaemonStartOutcome::Failed(msg) => {
                assert!(msg.contains("inside the project"), "{msg}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!sub.join(".infigraph").join("daemon.log").exists());
    }

    #[test]
    fn prune_stale_daemon_reports_dead_pid_as_prunable() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("watch.lock");

        write_lock_info(
            &lock_path,
            &LockInfo {
                pid: std::process::id() + 1_000_000, // implausible as a real live pid
                role: "cli-watch".to_string(),
                build_hash: "some-old-build".to_string(),
                acquired_at: 0,
                last_heartbeat: 0,
                holder_started_at: 0,
            },
        );

        assert!(
            prune_stale_daemon(&lock_path, Some(crate::build_hash())),
            "a dead holder PID must be reported as prunable"
        );
    }

    /// A holder that's alive and on the current build has nothing to prune
    /// — this is the ordinary "a watcher is already running and up to date"
    /// case, and must be a true no-op (no signal sent, lock untouched). If
    /// this incorrectly sent SIGTERM to our own PID, the test process would
    /// terminate here rather than reach the assertion.
    #[test]
    fn prune_stale_daemon_leaves_live_current_build_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("watch.lock");

        write_lock_info(
            &lock_path,
            &LockInfo {
                pid: std::process::id(),
                role: "cli-watch".to_string(),
                build_hash: crate::build_hash().to_string(),
                acquired_at: 0,
                last_heartbeat: 0,
                holder_started_at: 0,
            },
        );

        assert!(
            !prune_stale_daemon(&lock_path, Some(crate::build_hash())),
            "a live holder on the current build must not be pruned"
        );
    }

    /// #135: staleness is relative to the *installed* binary, never to this
    /// process's own build. A holder on the installed build is current even
    /// when the judge was built from something else; an unknown installed
    /// hash never justifies a signal.
    #[test]
    fn holder_is_stale_build_is_relative_to_the_installed_binary_only() {
        assert!(
            !holder_is_stale_build("installed-hash-X", Some("installed-hash-X")),
            "holder on the installed build is current, whatever this judge was built from"
        );
        assert!(
            holder_is_stale_build("older-hash", Some("installed-hash-X")),
            "holder on a different build than what's installed is stale"
        );
        assert!(
            !holder_is_stale_build("anything", None),
            "unknown installed hash must never be treated as stale"
        );
        // The judge's own hash is irrelevant: a holder matching what's
        // installed is current even though it differs from crate::build_hash().
        assert_ne!("installed-hash-X", crate::build_hash());
        assert!(!holder_is_stale_build(
            "installed-hash-X",
            Some("installed-hash-X")
        ));
    }

    /// PID-reuse guard: a live PID with a mismatched build_hash is only
    /// terminated if the live process at that PID still looks like an
    /// infigraph binary. This test's own PID is alive with a deliberately
    /// mismatched build_hash, but the running process is a `cargo test`
    /// binary (name never contains "infigraph") — so this must be a no-op,
    /// not a self-inflicted SIGTERM.
    #[test]
    fn prune_stale_daemon_does_not_signal_a_live_non_infigraph_process() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("watch.lock");

        write_lock_info(
            &lock_path,
            &LockInfo {
                pid: std::process::id(),
                role: "cli-watch".to_string(),
                build_hash: "definitely-not-the-current-build".to_string(),
                acquired_at: 0,
                last_heartbeat: 0,
                holder_started_at: 0,
            },
        );

        assert!(
            !prune_stale_daemon(&lock_path, Some(crate::build_hash())),
            "a live PID whose process name doesn't look like infigraph must not be pruned/signaled"
        );
    }

    /// The daemon-restart orphan (observed on sittir, 2026-09-08):
    /// `cmd_daemon_restart` confirmed the old daemon was gone by polling
    /// `daemon_is_alive(&lock_path)` -- a check on the LOCK, not on the
    /// process. A stopping daemon releases `watch.lock` while it is still
    /// draining in-flight work and closing the graph, so that wait returned
    /// early and a replacement was spawned while the old process still had
    /// the graph open read-write. The orphan was invisible to `infigraph
    /// ps` (which enumerates lock holders) and blocked every doc reindex
    /// behind it. A free lock must never be accepted as proof on its own.
    #[test]
    #[cfg(unix)]
    fn confirm_daemon_exited_is_false_while_the_recorded_holder_still_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("watch.lock");
        std::fs::write(&lock_path, b"").unwrap();

        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        assert!(
            !daemon_is_alive(&lock_path),
            "precondition: the lock itself must look free, as it does mid-shutdown"
        );

        assert!(
            !confirm_daemon_exited(
                &lock_path,
                Some(child.id()),
                std::time::Duration::from_millis(300)
            ),
            "a free lock must not be accepted as proof the holder process has exited"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// The ordinary case: lock free and the holder really gone.
    #[test]
    #[cfg(unix)]
    fn confirm_daemon_exited_is_true_once_the_holder_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("watch.lock");
        std::fs::write(&lock_path, b"").unwrap();

        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();

        assert!(
            confirm_daemon_exited(&lock_path, Some(pid), std::time::Duration::from_secs(3)),
            "a free lock plus an exited holder is a confirmed shutdown"
        );
    }

    /// An already-exited (and reaped) PID must be reported as gone on the
    /// very first check -- the ordinary "the signal worked" case.
    #[test]
    #[cfg(unix)]
    fn wait_for_pid_exit_returns_true_once_the_child_actually_exits() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = sysinfo::Pid::from_u32(child.id());
        child.wait().unwrap(); // let it fully exit and reap before polling
        let mut sys = sysinfo::System::new();

        assert!(
            wait_for_pid_exit(pid, &mut sys, 5, std::time::Duration::from_millis(10)),
            "an already-exited (and reaped) PID must be reported as gone on the first check"
        );
    }

    /// A spawned daemon is reaped when it exits, so it never lingers as its
    /// spawner's zombie (Linux lists zombies; a long-lived MCP server spawns
    /// daemons and used to collect one per daemon it outlived).
    #[test]
    #[cfg(unix)]
    fn a_reaped_in_background_child_leaves_no_zombie() {
        let child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        super::reap_in_background(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // SAFETY: waitpid with WNOHANG on our own child's pid.
            let got = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            if got == -1 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ECHILD),
                    "the child is no longer ours to wait on: it was reaped"
                );
                return;
            }
            assert_ne!(got, pid, "the child was left for us to reap: a zombie");
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// An exited child its parent has not reaped yet is gone: Linux still
    /// lists the zombie, and treating it as running is how `rebuild` called
    /// a daemon that had exited on its SIGTERM "stuck" whenever the
    /// daemon's parent had not waited on it (CI, ubuntu only).
    #[test]
    #[cfg(unix)]
    fn wait_for_pid_exit_treats_an_unreaped_child_as_gone() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = sysinfo::Pid::from_u32(child.id());
        // Let it exit without reaping it, so it stays a zombie.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut sys = sysinfo::System::new();

        let gone = wait_for_pid_exit(pid, &mut sys, 5, std::time::Duration::from_millis(10));
        child.wait().unwrap();
        assert!(
            gone,
            "an exited but unreaped child must be reported as gone"
        );
    }

    /// The gap the old code had: it treated the lock *file's* payload
    /// disappearing as proof the signaled holder was gone, and always
    /// returned `true` regardless -- so a caller could spawn a second
    /// daemon while the first was still fully alive. A process still
    /// running once the wait budget is exhausted must be reported as
    /// NOT confirmed-exited.
    #[test]
    #[cfg(unix)]
    fn wait_for_pid_exit_returns_false_when_the_process_outlives_the_budget() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = sysinfo::Pid::from_u32(child.id());
        let mut sys = sysinfo::System::new();

        assert!(
            !wait_for_pid_exit(pid, &mut sys, 3, std::time::Duration::from_millis(20)),
            "a process still running once the budget is exhausted must not be reported as exited"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// `build_daemon_command` must open `daemon.log` in append mode: a losing
    /// spawn attempt racing against an already-running daemon (see
    /// `ensure_daemon_running`'s probe-then-spawn window) must not truncate
    /// away the winner's existing log content.
    #[test]
    fn build_daemon_command_appends_to_an_existing_log_instead_of_truncating() {
        let tmp = tempfile::tempdir().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&tg_dir).unwrap();
        std::fs::write(tg_dir.join("daemon.log"), b"previous daemon's output\n").unwrap();

        // Building the command opens (but doesn't write to) the log for the
        // child's stderr; drop it immediately, as a real spawn would hand
        // the fd to the child rather than writing through it here.
        let _cmd =
            super::build_daemon_command(tmp.path(), &tg_dir, std::path::Path::new("infigraph"));

        let contents = std::fs::read_to_string(tg_dir.join("daemon.log")).unwrap();
        assert_eq!(
            contents, "previous daemon's output\n",
            "opening the log for a new spawn attempt must not truncate prior content"
        );
    }

    /// The pure decisions tested below are only as good as the facts they are fed.
    /// `sysinfo` does not load a process's argv or cwd unless asked to, and
    /// the scan once did not ask -- so both finders saw every live process
    /// with an empty command line and no cwd, and matched nothing, while
    /// their synthetic-fact tests passed. This scans a real process: this one.
    #[test]
    fn the_live_scan_reports_a_processs_argv_and_cwd() {
        let me = std::process::id();
        let seen = super::scan_live_processes(|pid, _name, cmd, cwd| {
            (pid == me).then(|| (cmd.to_vec(), cwd.map(|c| c.to_path_buf())))
        });
        let (cmd, cwd) = seen
            .into_iter()
            .next()
            .expect("the scan never saw this process");
        assert!(!cmd.is_empty(), "the scan saw no argv for a live process");
        assert_eq!(
            cwd.map(|c| crate::project::canonicalize_lenient(&c)),
            Some(crate::project::canonicalize_lenient(
                &std::env::current_dir().unwrap()
            ))
        );
    }

    /// A candidate pid that is alive but is not an `infigraph daemon` (a
    /// reused pid, a stale lock payload) must be neither signalled nor
    /// reported as a survivor.
    #[cfg(unix)]
    #[test]
    fn a_live_process_that_is_not_a_daemon_is_left_alone() {
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = other.id();
        assert!(super::live_daemons(&[pid]).is_empty());
        let survivors = super::terminate_and_wait(&[pid], std::time::Duration::from_millis(300));
        assert!(survivors.is_empty(), "reported as a daemon survivor");
        assert!(
            other.try_wait().unwrap().is_none(),
            "an unrelated process was signalled"
        );
        let _ = other.kill();
        let _ = other.wait();
    }

    /// `subcommand_belongs_to` is the pure decision `find_scip_enrich_for` and
    /// `find_daemons_for` apply per live process, built on the same
    /// name-and-argv predicate as `is_orphaned_daemon`: `index` spawns
    /// `scip-enrich` (and `ensure_daemon_running` the daemon) with
    /// `current_dir(root)`, so the OS-reported cwd names the root even after
    /// the directory is gone.
    mod subcommand_belongs_to_tests {
        use super::super::subcommand_belongs_to;
        use std::path::Path;

        fn scip_enrich_belongs_to(
            name: &str,
            cmd: &[String],
            cwd: Option<&Path>,
            root: &Path,
        ) -> bool {
            subcommand_belongs_to(name, cmd, cwd, root, "scip-enrich")
        }

        #[test]
        fn a_daemon_is_found_by_the_same_rule() {
            let tmp = tempfile::tempdir().unwrap();
            let daemon = argv("daemon");
            assert!(subcommand_belongs_to(
                "infigraph",
                &daemon,
                Some(tmp.path()),
                tmp.path(),
                "daemon"
            ));
            assert!(!scip_enrich_belongs_to(
                "infigraph",
                &daemon,
                Some(tmp.path()),
                tmp.path()
            ));
        }

        fn argv(sub: &str) -> Vec<String> {
            vec!["/usr/local/bin/infigraph".to_string(), sub.to_string()]
        }

        #[test]
        fn matches_a_scip_enrich_running_in_the_root() {
            let tmp = tempfile::tempdir().unwrap();
            assert!(scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                Some(tmp.path()),
                tmp.path()
            ));
        }

        #[test]
        fn matches_after_the_directory_is_gone() {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("wt");
            std::fs::create_dir_all(&root).unwrap();
            let cwd = root.canonicalize().unwrap();
            std::fs::remove_dir_all(&root).unwrap();
            assert!(scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                Some(&cwd),
                &root
            ));
        }

        /// Linux reports the cwd of a process whose directory was removed as
        /// `<path> (deleted)` (`readlink /proc/<pid>/cwd`); `sysinfo` strips
        /// that suffix from `exe` but not from `cwd`. macOS reports the bare
        /// path, which is why the test above passed there while `worktree
        /// teardown` found nothing to stop on Linux CI.
        #[test]
        fn matches_the_cwd_linux_reports_for_a_removed_directory() {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("wt");
            std::fs::create_dir_all(&root).unwrap();
            let canonical = root.canonicalize().unwrap();
            std::fs::remove_dir_all(&root).unwrap();
            let reported = std::path::PathBuf::from(format!("{} (deleted)", canonical.display()));
            assert!(scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                Some(&reported),
                &root
            ));
            // Another root's removed directory is still not this one's.
            let other = tmp.path().join("other");
            assert!(!scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                Some(&reported),
                &other
            ));
        }

        #[test]
        fn leaves_another_roots_enrichment_alone() {
            let a = tempfile::tempdir().unwrap();
            let b = tempfile::tempdir().unwrap();
            assert!(!scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                Some(a.path()),
                b.path()
            ));
        }

        #[test]
        fn is_not_fooled_by_another_subcommand_or_binary() {
            let tmp = tempfile::tempdir().unwrap();
            for (name, sub) in [("infigraph", "daemon"), ("python3", "scip-enrich")] {
                assert!(!scip_enrich_belongs_to(
                    name,
                    &argv(sub),
                    Some(tmp.path()),
                    tmp.path()
                ));
            }
            assert!(!scip_enrich_belongs_to(
                "infigraph",
                &argv("scip-enrich"),
                None::<&Path>,
                tmp.path()
            ));
        }
    }

    /// `is_orphaned_daemon` is the pure decision `find_orphaned_daemons`
    /// applies per live process -- exercised here directly with synthetic
    /// facts rather than a real spawned process, since a real daemon's own
    /// self-check (`run_write_coordinator`'s root-existence check)
    /// would race this test's own deletion the moment it's spawned.
    mod is_orphaned_daemon_tests {
        use super::super::is_orphaned_daemon;

        #[test]
        fn matches_a_daemon_process_whose_cwd_is_gone() {
            let tmp = tempfile::tempdir().unwrap();
            let gone = tmp.path().join("gone-project");
            std::fs::create_dir_all(&gone).unwrap();
            std::fs::remove_dir_all(&gone).unwrap();

            assert!(is_orphaned_daemon(
                "infigraph",
                &["/usr/local/bin/infigraph".to_string(), "daemon".to_string()],
                Some(&gone),
            ));
        }

        #[test]
        fn does_not_match_when_cwd_still_exists() {
            let tmp = tempfile::tempdir().unwrap();
            assert!(
                !is_orphaned_daemon(
                    "infigraph",
                    &["/usr/local/bin/infigraph".to_string(), "daemon".to_string()],
                    Some(tmp.path()),
                ),
                "a daemon watching a directory that still exists is healthy, not orphaned"
            );
        }

        #[test]
        fn does_not_match_a_differently_named_binary() {
            let tmp = tempfile::tempdir().unwrap();
            let gone = tmp.path().join("gone-project");
            std::fs::create_dir_all(&gone).unwrap();
            std::fs::remove_dir_all(&gone).unwrap();

            assert!(
                !is_orphaned_daemon(
                    "infigraph-mcp",
                    &[
                        "/usr/local/bin/infigraph-mcp".to_string(),
                        "daemon".to_string()
                    ],
                    Some(&gone),
                ),
                "must not match an unrelated binary that merely shares a substring, \
                 same discipline prune_stale_daemon's own guard documents"
            );
        }

        #[test]
        fn does_not_match_an_infigraph_process_that_is_not_the_daemon_role() {
            let tmp = tempfile::tempdir().unwrap();
            let gone = tmp.path().join("gone-project");
            std::fs::create_dir_all(&gone).unwrap();
            std::fs::remove_dir_all(&gone).unwrap();

            assert!(
                !is_orphaned_daemon(
                    "infigraph",
                    &["/usr/local/bin/infigraph".to_string(), "index".to_string()],
                    Some(&gone),
                ),
                "a plain `infigraph index` invocation must never be mistaken for a daemon"
            );
        }

        #[test]
        fn does_not_match_when_cwd_could_not_be_determined() {
            assert!(
                !is_orphaned_daemon(
                    "infigraph",
                    &["/usr/local/bin/infigraph".to_string(), "daemon".to_string()],
                    None,
                ),
                "no cwd signal at all must never be treated as proof the root is gone"
            );
        }
    }
}

/// #38: every client funnels through these two entry points; both must
/// lease, or a future caller path silently never keeps a daemon alive.
#[cfg(test)]
mod lease_entry_point_tests {
    /// A project root with a live daemon, as far as `daemon_is_alive` can
    /// tell: `watch.lock` held by this process. No socket is bound, so the
    /// background attach keeps retrying for its startup grace -- which keeps
    /// `is_held` true for the assertion.
    fn root_with_live_daemon() -> (tempfile::TempDir, crate::lockfile::LockFile) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        let lock =
            crate::lockfile::try_acquire(&root.join(".infigraph").join("watch.lock"), "test")
                .unwrap()
                .unwrap();
        (dir, lock)
    }

    #[test]
    fn the_routed_access_entry_point_leases_a_live_daemon() {
        let (dir, _lock) = root_with_live_daemon();
        super::ensure_daemon_for_routed_access(dir.path()).unwrap();
        assert!(
            crate::daemon::lease::is_held(dir.path()),
            "routed access must hold a lease"
        );
    }

    #[test]
    fn the_required_entry_point_leases_a_live_daemon() {
        let (dir, _lock) = root_with_live_daemon();
        let _ = super::ensure_daemon_running_required(
            dir.path(),
            std::path::Path::new("/nonexistent/infigraph"),
        );
        assert!(
            crate::daemon::lease::is_held(dir.path()),
            "the required entry point must hold a lease"
        );
    }
}
