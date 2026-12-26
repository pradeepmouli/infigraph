//! `infigraph doctor` (R6.4) — health checks for the infigraph installation:
//! registry consistency, lock health, watcher liveness, disk space, sidecar
//! freshness, toolchain/binary validity. See
//! docs/superpowers/specs/2026-07-30-infigraph-doctor-design.md.

use std::path::{Path, PathBuf};

use crate::instances;
use crate::multi::{Registry, RepoEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub category: &'static str,
    pub name: String,
    pub status: CheckStatus,
    pub message: String,
    pub remediation: Option<String>,
}

impl CheckResult {
    pub fn pass(
        category: &'static str,
        name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            category,
            name: name.into(),
            status: CheckStatus::Pass,
            message: message.into(),
            remediation: None,
        }
    }

    pub fn warn(
        category: &'static str,
        name: impl Into<String>,
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            category,
            name: name.into(),
            status: CheckStatus::Warn,
            message: message.into(),
            remediation: Some(remediation.into()),
        }
    }

    pub fn fail(
        category: &'static str,
        name: impl Into<String>,
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            category,
            name: name.into(),
            status: CheckStatus::Fail,
            message: message.into(),
            remediation: Some(remediation.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DoctorScope {
    Project(PathBuf),
    Global,
}

#[derive(Debug)]
pub struct DoctorReport {
    pub checks: Vec<CheckResult>,
    pub scope: DoctorScope,
}

impl DoctorReport {
    pub fn worst_status(&self) -> CheckStatus {
        let mut worst = CheckStatus::Pass;
        for check in &self.checks {
            match (worst, check.status) {
                (_, CheckStatus::Fail) => return CheckStatus::Fail,
                (CheckStatus::Pass, CheckStatus::Warn) => worst = CheckStatus::Warn,
                _ => {}
            }
        }
        worst
    }
}

pub struct DoctorContext {
    pub registry: Registry,
    pub scope: DoctorScope,
    pub installed_build_hash: String,
    pub disk_free_bytes: Option<u64>,
    pub scan_roots: Vec<PathBuf>,
}

/// Reads `INFIGRAPH_SCAN_ROOTS` (colon-separated) or
/// `~/.infigraph/scan_roots.txt` (one path per line). Empty if neither is
/// configured -- callers must treat that as "not configured," not "no
/// projects found."
pub(crate) fn scan_roots_from_env() -> Vec<PathBuf> {
    if let Ok(val) = std::env::var("INFIGRAPH_SCAN_ROOTS") {
        return val
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = home {
        let path = home.join(".infigraph").join("scan_roots.txt");
        if let Ok(content) = std::fs::read_to_string(&path) {
            return content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .collect();
        }
    }
    Vec::new()
}

/// Build hash of the installed `infigraph` CLI binary -- the one daemons get
/// spawned from -- queried from the binary itself (`daemon::installed_build_hash_of`),
/// never taken from this process's own compile-time `build_hash()`: doctor
/// may be running inside an `infigraph-mcp` that predates the install, in
/// which case its own hash is the stale one and every "holder is running
/// build X, installed binary is Y" line would be inverted (#135). Resolves
/// the CLI as a sibling of the current executable (for the CLI itself that
/// is itself). `None` if the binary can't be located or queried.
fn installed_cli_build_hash() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let cli = crate::daemon::lifecycle::resolve_cli_binary_sibling_of(&exe).ok()?;
    crate::daemon::installed_build_hash_of(&cli)
}

/// Assembles the context once: one registry load, one disk-free check, one
/// binary-info lookup. Individual check functions never touch the
/// filesystem/registry directly -- only this function does.
///
/// `installed_build_hash` falls back to this process's own build only when
/// the installed CLI binary cannot be queried at all (see
/// `installed_cli_build_hash`).
pub fn assemble_context(scope: DoctorScope) -> DoctorContext {
    let registry = Registry::load().unwrap_or_default();
    let disk_dir = match &scope {
        DoctorScope::Project(p) => p.clone(),
        DoctorScope::Global => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let disk_free_bytes = fs2::available_space(&disk_dir).ok();
    DoctorContext {
        registry,
        scope,
        installed_build_hash: installed_cli_build_hash()
            .unwrap_or_else(|| crate::build_hash().to_string()),
        disk_free_bytes,
        scan_roots: scan_roots_from_env(),
    }
}

/// Finds the registry entry whose path canonicalizes to the same location
/// as `project_path`. `RepoEntry.path` may have been recorded with a
/// different (but equivalent) representation than a fresh canonicalize of
/// the caller's path, so both sides are canonicalized before comparing.
pub fn find_repo_entry<'a>(registry: &'a Registry, project_path: &Path) -> Option<&'a RepoEntry> {
    let target = project_path.canonicalize().ok()?;
    registry
        .repos
        .values()
        .find(|entry| entry.path.canonicalize().ok().as_deref() == Some(target.as_path()))
}

/// Resolves `ctx.scope` into the list of project paths this context covers:
/// a single path for `Project`, every registered repo's path for `Global`.
/// Shared by every check category that needs to iterate "the projects in
/// scope" rather than duplicating the match on `DoctorScope`.
pub fn projects_in_scope(ctx: &DoctorContext) -> Vec<PathBuf> {
    match &ctx.scope {
        DoctorScope::Project(path) => vec![path.clone()],
        DoctorScope::Global => ctx
            .registry
            .repos
            .values()
            .map(|e| e.path.clone())
            .collect(),
    }
}

const CATEGORY: &str = "registry";

pub fn check_registry(ctx: &DoctorContext) -> Vec<CheckResult> {
    match &ctx.scope {
        DoctorScope::Project(path) => vec![check_project_registration(&ctx.registry, path)],
        DoctorScope::Global => {
            let mut results: Vec<CheckResult> = ctx
                .registry
                .repos
                .values()
                .map(check_registered_path_still_exists)
                .collect();
            results.push(check_unregistered_projects(ctx));
            results
        }
    }
}

/// Whether `project_path` holds an index -- a graph or a document store --
/// rather than only the user's files in `.infigraph/` (the `config.toml`,
/// sessions and restore points `infigraph worktree clean` leaves behind). Only
/// a project that holds one is expected to be in the registry.
fn holds_an_index(project_path: &Path) -> bool {
    let infigraph_dir = project_path.join(".infigraph");
    crate::graph::names::store_present(&infigraph_dir) || infigraph_dir.join("docs.kuzu").exists()
}

fn check_project_registration(registry: &Registry, project_path: &Path) -> CheckResult {
    match find_repo_entry(registry, project_path) {
        Some(entry) => CheckResult::pass(
            CATEGORY,
            format!("{}: registration", entry.name),
            format!(
                "registered ({} symbols, {} modules)",
                entry.symbol_count, entry.module_count
            ),
        ),
        None if !holds_an_index(project_path) => CheckResult::pass(
            CATEGORY,
            format!("{}: registration", project_path.display()),
            "not an indexed infigraph project (no graph or document index) -- nothing to check",
        ),
        None => CheckResult::fail(
            CATEGORY,
            format!("{}: registration", project_path.display()),
            "project has .infigraph state but is not in the instance registry",
            // `infigraph index` takes no path argument -- it always acts on
            // the current directory -- so a remediation naming one is not
            // copy-pasteable. Emit a form that actually runs.
            format!(
                "run `cd {} && infigraph index` to re-register it",
                project_path.display()
            ),
        ),
    }
}

fn check_registered_path_still_exists(entry: &RepoEntry) -> CheckResult {
    if !entry.is_gone() {
        CheckResult::pass(
            CATEGORY,
            format!("{}: path exists", entry.name),
            entry.path.display().to_string(),
        )
    } else {
        CheckResult::warn(
            CATEGORY,
            format!("{}: path exists", entry.name),
            format!(
                "registry entry points at a path that no longer exists: {}",
                entry.path.display()
            ),
            "run `infigraph gc` to evict it (add --stale-days N to also evict long-unindexed projects)",
        )
    }
}

/// Walks the configured scan roots (bounded depth: root + one level of
/// children) looking for `.infigraph` directories with no matching registry
/// entry. Reports itself as explicitly skipped when no scan roots are
/// configured, rather than silently implying a clean scan.
fn check_unregistered_projects(ctx: &DoctorContext) -> CheckResult {
    if ctx.scan_roots.is_empty() {
        return CheckResult::warn(
            CATEGORY,
            "unregistered-project discovery",
            "skipped: no scan roots configured",
            "set INFIGRAPH_SCAN_ROOTS or write ~/.infigraph/scan_roots.txt to enable unregistered-project discovery",
        );
    }

    let mut unregistered = Vec::new();
    let mut unreadable_roots = Vec::new();
    for root in &ctx.scan_roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            unreadable_roots.push(root.display().to_string());
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if !holds_an_index(&path) {
                continue;
            }
            if find_repo_entry(&ctx.registry, &path).is_none() {
                unregistered.push(path);
            }
        }
    }

    if !unregistered.is_empty() {
        let names: Vec<String> = unregistered
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        CheckResult::fail(
            CATEGORY,
            format!("unregistered-project discovery: {}", names.join(", ")),
            format!(
                "{} project(s) have .infigraph state but are not in the registry",
                unregistered.len()
            ),
            "run `cd <path> && infigraph index` in each to register it",
        )
    } else if !unreadable_roots.is_empty() {
        CheckResult::warn(
            CATEGORY,
            "unregistered-project discovery",
            format!(
                "scanned {} of {} root(s); could not read: {}",
                ctx.scan_roots.len() - unreadable_roots.len(),
                ctx.scan_roots.len(),
                unreadable_roots.join(", ")
            ),
            "check that the scan root(s) exist and are readable, or edit INFIGRAPH_SCAN_ROOTS / \
             ~/.infigraph/scan_roots.txt to remove them",
        )
    } else {
        CheckResult::pass(
            CATEGORY,
            "unregistered-project discovery",
            format!("scanned {} root(s), no drift found", ctx.scan_roots.len()),
        )
    }
}

const LOCK_CATEGORY: &str = "locks";

use crate::lockfile;

fn is_pid_alive(pid: u32) -> bool {
    crate::instances::current_process_start_time(pid).is_some()
}

fn check_one_lock(project_path: &Path, lock_name: &str, installed_build_hash: &str) -> CheckResult {
    let lock_path = project_path.join(".infigraph").join(lock_name);
    let label = format!("{}: {}", project_path.display(), lock_name);

    if !lock_path.exists() {
        return CheckResult::pass(LOCK_CATEGORY, label, "no lock file present");
    }

    let Some(holder) = lockfile::read_holder(&lock_path) else {
        // `LockFile::Drop` truncates the payload to zero bytes on a clean
        // release so readers never see a stale identity -- a zero-byte lock
        // is the normal, healthy post-release state, not a problem. Only a
        // non-empty payload that fails to parse indicates something is
        // actually wrong (mid-write torn read, old/incompatible format).
        let empty = std::fs::metadata(&lock_path)
            .map(|m| m.len() == 0)
            .unwrap_or(false);
        return if empty {
            CheckResult::pass(LOCK_CATEGORY, label, "lock released (empty payload)")
        } else {
            CheckResult::warn(
                LOCK_CATEGORY,
                label,
                "lock file has an unreadable holder payload",
                format!(
                    "if no infigraph process is running for this project, delete {}",
                    lock_path.display()
                ),
            )
        };
    };

    if !lockfile::holder_is_alive(&holder) {
        return CheckResult::warn(
            LOCK_CATEGORY,
            label,
            format!(
                "holder PID {} is not running (stale lock{})",
                holder.pid,
                if holder.holder_started_at != 0 && is_pid_alive(holder.pid) {
                    " -- the PID was recycled by an unrelated process"
                } else {
                    ""
                }
            ),
            format!(
                "safe to delete -- the recorded holder process is gone: rm {}",
                lock_path.display()
            ),
        );
    }

    if holder.build_hash != installed_build_hash {
        let remediation = if lock_name == "watch.lock" {
            format!(
                "run `infigraph watch-stop` from {} to stop it -- it restarts automatically \
                 (now on the installed build) on the next indexing/search call",
                project_path.display()
            )
        } else if holder.role.contains("watch") {
            format!(
                "held by the watch daemon (role: {}); run `infigraph watch-stop` from {} to \
                 restart it on the installed build",
                holder.role,
                project_path.display()
            )
        } else {
            format!(
                "held by a `{}` operation, not a persistent watcher -- it releases on its own \
                 once that command finishes; if it's actually stuck, run `infigraph kill {}` \
                 (add --force for SIGKILL)",
                holder.role, holder.pid
            )
        };
        return CheckResult::warn(
            LOCK_CATEGORY,
            label,
            format!(
                "holder (PID {}) is running build {}, installed binary is {}",
                holder.pid, holder.build_hash, installed_build_hash
            ),
            remediation,
        );
    }

    CheckResult::pass(
        LOCK_CATEGORY,
        label,
        format!("held by live PID {} on the installed build", holder.pid),
    )
}

pub fn check_locks(ctx: &DoctorContext) -> Vec<CheckResult> {
    let projects = projects_in_scope(ctx);

    let mut results = Vec::new();
    for project in &projects {
        results.push(check_one_lock(
            project,
            crate::graph::names::LOCK,
            &ctx.installed_build_hash,
        ));
        results.push(check_one_lock(
            project,
            "watch.lock",
            &ctx.installed_build_hash,
        ));
    }
    results
}

const WAL_CATEGORY: &str = "graph-integrity";

/// Whether `project_path`'s graph has a WAL left by a holder that's no
/// longer running -- the exact condition `GraphStore::open`/
/// `open_read_only` already refuse to touch directly (see
/// `crate::graph::unclean_shutdown_wal_holder`'s own doc comment and
/// github.com/pradeepmouli/infigraph#92: replaying a torn WAL has crashed
/// the whole process before, with no catchable `Result`). Proactively
/// surfacing it here means a person finds out from `doctor`/`verify`, not
/// from the next unrelated command that happens to open this graph.
///
/// This is exactly the state killing a graph-lock holder can leave behind
/// mid-write -- see `kill`'s and `gc`'s own post-kill call into this same
/// check.
pub fn check_one_wal_integrity(project_path: &Path) -> CheckResult {
    let db_path = project_path
        .join(".infigraph")
        .join(crate::graph::names::STEM);
    let lock_path = crate::graph::db_lock_path(&db_path);
    let label = format!("{}: graph WAL integrity", project_path.display());

    match crate::graph::unclean_shutdown_wal_holder(&db_path, &lock_path) {
        Some(pid) => CheckResult::warn(
            WAL_CATEGORY,
            label,
            format!(
                "unreplayed WAL left by dead process {pid} -- opening this graph directly \
                 risks crashing (see github.com/pradeepmouli/infigraph#92)"
            ),
            "run `infigraph rebuild`",
        ),
        None => CheckResult::pass(WAL_CATEGORY, label, "no unreplayed WAL from a dead holder"),
    }
}

pub fn check_wal_integrity(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .map(|p| check_one_wal_integrity(p))
        .collect()
}

const GROWTH_CATEGORY: &str = "graph growth";

/// #153: once the runaway-growth breaker (#100) latches, every write path
/// refuses, so indexing stops completely -- but the refusal only ever went
/// to `.infigraph/daemon.log`. On 2026-09-08 this repo sat wedged with a
/// 18486MB graph through 133 refused watcher drains; the only user-visible
/// symptom was `search` saying results "may be stale". A latched breaker is
/// a hard failure of the tool's core function, so it reports as `Fail`.
///
/// Observe-only, like every other check: this stats the graph and reads the
/// recorded baseline, and opens nothing.
pub fn check_one_growth_breaker(project_path: &Path) -> Option<CheckResult> {
    let infigraph_dir = project_path.join(".infigraph");
    let graph_path = infigraph_dir.join(crate::graph::names::STEM);
    if !graph_path.exists() {
        return None; // nothing indexed here -- not this check's business
    }
    let label = format!("{}: graph growth breaker", project_path.display());
    match crate::graph::store_util::check_graph_growth_ratio(&infigraph_dir, &graph_path) {
        // #180 ask 5: `Ok` means "proceed", and for a write path that correctly
        // covers both "within the cap" and "no baseline exists, so nothing was
        // compared". Reporting the second as a PASS reading "within the growth
        // cap" states the result of a comparison that never happened -- the same
        // false-assurance shape as a gate whose own docs claim it runs when it
        // does not. The absolute ceiling does still apply with no baseline, so
        // this is a WARN rather than a FAIL.
        Ok(()) if !crate::graph::store_util::healthy_baseline_recorded(&infigraph_dir) => {
            Some(CheckResult::warn(
                GROWTH_CATEGORY,
                label,
                "no growth baseline is recorded, so the ratio guard is not in effect -- \
                 only the absolute ceiling is protecting this graph",
                "run `infigraph rebuild` to rebuild compactly and record a baseline, or \
                 `infigraph restamp-baseline` to accept the current graph as healthy",
            ))
        }
        Ok(()) => Some(CheckResult::pass(
            GROWTH_CATEGORY,
            label,
            "graph is within the growth cap",
        )),
        Err(msg) => Some(CheckResult::fail(
            GROWTH_CATEGORY,
            label,
            format!("the growth breaker has latched and ALL indexing is blocked -- {msg}"),
            "run `infigraph rebuild`, which rebuilds compactly and re-stamps the baseline",
        )),
    }
}

pub fn check_growth_breaker(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .filter_map(|p| check_one_growth_breaker(p))
        .collect()
}

const COMPACTION_CATEGORY: &str = "graph compaction";

/// Per-table pages-per-row against the last rebuild's baseline (#183).
///
/// Reads the sidecar and opens the graph read-only, changing nothing. Note
/// the contrast with [`check_one_growth_breaker`] directly above, which
/// opens *nothing*: drift cannot be answered from file sizes, so this one
/// does open the graph. Read-only and precedented --
/// `check_one_project_scip_staleness` does the same.
///
/// Reported whether or not automatic compaction is enabled. Naming the table
/// that is bloating is useful either way; the toggle only decides who acts
/// on it.
pub fn check_one_compaction_drift(project_path: &Path) -> Option<CheckResult> {
    let infigraph_dir = project_path.join(".infigraph");
    let graph_path = infigraph_dir.join(crate::graph::names::STEM);
    if !graph_path.exists() {
        return None; // nothing indexed here -- not this check's business
    }
    let label = format!("{}: graph compaction drift", project_path.display());

    let baseline = crate::graph::compaction::read_compaction_baseline(&infigraph_dir);
    if baseline.tables.is_empty() {
        return Some(CheckResult::warn(
            COMPACTION_CATEGORY,
            label,
            "no compaction baseline is recorded, so drift cannot be measured",
            "run `infigraph rebuild`, which records one after rebuilding compactly",
        ));
    }

    let observed = crate::graph::observe::ObservedGraph::open(project_path, &graph_path).ok()?;
    let tables: Vec<&str> = crate::graph::compaction::ACCOUNTED_TABLES.to_vec();
    let now = observed
        .with_exec(|exec| crate::graph::compaction::table_page_stats_via(exec, &tables))
        .ok()??;

    let scope = crate::settings_file::ConfigScope::of_infigraph_dir(Some(&infigraph_dir));
    let cfg = crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope);

    // `f64` here, unlike `compaction_due`'s cross-multiplication, and both are
    // right: the predicate must not round a genuine 2.9x down to 2, while this
    // is formatting a fraction for a human. The float ban applies to settings
    // fields, which must implement `FromStr + FromTomlItem`, not to local
    // arithmetic.
    let worst = now
        .iter()
        .filter_map(|(name, cur)| {
            let base = baseline.tables.get(name)?;
            if cur.rows == 0 || base.rows == 0 || base.pages == 0 {
                return None;
            }
            let drift =
                (cur.pages as f64 / cur.rows as f64) / (base.pages as f64 / base.rows as f64);
            Some((name.clone(), drift))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));

    let due = crate::graph::compaction::compaction_due(
        &now,
        &baseline,
        cfg.compaction_drift_ratio,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );

    match worst {
        Some((table, drift)) if due => Some(CheckResult::warn(
            COMPACTION_CATEGORY,
            label,
            format!(
                "`{table}` holds {drift:.2}x the pages per row it did after the last \
                 rebuild -- that space is dead row versions nothing reclaims"
            ),
            if cfg.compaction.0 {
                "automatic compaction is enabled; the daemon will rebuild when idle"
            } else {
                "run `infigraph rebuild`, or enable `[graph] compaction` to have the \
                 daemon do it when idle"
            },
        )),
        Some((table, drift)) => Some(CheckResult::pass(
            COMPACTION_CATEGORY,
            label,
            format!("worst drift is `{table}` at {drift:.2}x its post-rebuild baseline"),
        )),
        None => Some(CheckResult::pass(
            COMPACTION_CATEGORY,
            label,
            "no table has enough rows to measure drift yet",
        )),
    }
}

pub fn check_compaction_drift(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .filter_map(|p| check_one_compaction_drift(p))
        .collect()
}

const WATCHER_HEARTBEAT_STALE_SECS: u64 = 300;

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const WATCHER_CATEGORY: &str = "watchers";

/// The part of the watcher check that reads `watch.lock` itself. It must run
/// before any status query: that query's liveness probe takes the lock when
/// it is free, which rewrites the payload this reads. `Ok(holder)` means the
/// lock names a live holder and the daemon must be asked.
fn watcher_lock_precheck(
    project_path: &Path,
) -> std::result::Result<lockfile::LockInfo, CheckResult> {
    let lock_path = project_path.join(".infigraph").join("watch.lock");
    let label = format!("{}: watcher liveness", project_path.display());

    if !lock_path.exists() {
        return Err(CheckResult::pass(
            WATCHER_CATEGORY,
            label,
            match crate::daemon::idle_exit::note(project_path) {
                Some(why) => format!("no watcher running: {why}"),
                None => "no watcher running".to_string(),
            },
        ));
    }

    let Some(holder) = lockfile::read_holder(&lock_path) else {
        // Same empty-vs-unparseable distinction as check_one_lock: a
        // zero-byte watch.lock is the normal state after a clean release.
        let empty = std::fs::metadata(&lock_path)
            .map(|m| m.len() == 0)
            .unwrap_or(false);
        return Err(if empty {
            CheckResult::pass(WATCHER_CATEGORY, label, "watcher released (empty payload)")
        } else {
            CheckResult::warn(
                WATCHER_CATEGORY,
                label,
                "watch.lock has an unreadable holder payload",
                format!(
                    "if no infigraph process is running for this project, delete {}",
                    lock_path.display()
                ),
            )
        });
    };

    if !is_pid_alive(holder.pid) {
        return Err(CheckResult::warn(
            WATCHER_CATEGORY,
            label,
            format!("watch.lock holder PID {} is not running", holder.pid),
            format!(
                "stale lock -- safe to delete if you don't expect a watcher here: rm {}",
                lock_path.display()
            ),
        ));
    }

    Ok(holder)
}

/// The watcher verdict once the daemon has been asked (#202).
fn watcher_status_verdict(
    project_path: &Path,
    holder: lockfile::LockInfo,
    status: std::result::Result<
        crate::daemon::read_protocol::StatusReport,
        crate::daemon::control::ControlError,
    >,
) -> CheckResult {
    let label = format!("{}: watcher liveness", project_path.display());
    let log = project_path.join(".infigraph").join("daemon.log");
    // A daemon that answers has proven itself alive -- better evidence than a
    // lock heartbeat, which `cli-watch` never updates (R2.3.5). The heartbeat
    // heuristics only diagnose a holder that does not answer.
    let e = match status {
        Ok(report) => return watcher_verdict(label, &report, &log),
        Err(e) => e,
    };
    let pid = holder.pid;
    // last_heartbeat == acquired_at means this lock type has never called
    // LockFile::heartbeat() (true for cli-watch as of this writing) -- report
    // that explicitly rather than treating "never updated" as "just stale."
    if holder.last_heartbeat == holder.acquired_at {
        return CheckResult::warn(
            WATCHER_CATEGORY,
            label,
            format!(
                "watcher (PID {}) is alive, but this lock type never updates its heartbeat -- cannot distinguish frozen from idle",
                holder.pid
            ),
            "no action needed unless the watcher is suspected frozen; this is a known gap (see R2.3.5 in DESIGN-hardening.md)",
        );
    }

    if lockfile::is_holder_wedged(
        holder.last_heartbeat,
        now_epoch_secs(),
        WATCHER_HEARTBEAT_STALE_SECS,
    ) {
        return CheckResult::warn(
            WATCHER_CATEGORY,
            label,
            format!(
                "watcher (PID {}) heartbeat is stale (>{}s)",
                holder.pid, WATCHER_HEARTBEAT_STALE_SECS
            ),
            format!(
                "the watcher process is alive but not making progress -- run `infigraph watch-stop` \
                 from {} to restart it, or `infigraph kill {}` if that doesn't clear it",
                project_path.display(),
                holder.pid
            ),
        );
    }

    CheckResult::warn(
        WATCHER_CATEGORY,
        label,
        match e {
            crate::daemon::control::ControlError::NoDaemon => format!(
                "watch.lock names live PID {}, but no daemon holds the lock or listens on \
                 its socket -- log: {}",
                pid,
                log.display()
            ),
            e => format!(
                "watcher (PID {}) is alive but did not answer a status query: {e} -- log: {}",
                pid,
                log.display()
            ),
        },
        format!(
            "`infigraph daemon-stop` from {} (falls back to the stop sentinel), or \
             `infigraph kill {}` if that doesn't clear it",
            project_path.display(),
            pid
        ),
    )
}

/// #202: judge a live daemon by what it says about its own clients, not by
/// the MCP instance registry (which misses `path=` reads, group tools and
/// the CLI). Rows are checked top to bottom.
fn watcher_verdict(
    label: String,
    r: &crate::daemon::read_protocol::StatusReport,
    log: &Path,
) -> CheckResult {
    let log = log.display();
    let pass = |msg: String| {
        CheckResult::pass(
            WATCHER_CATEGORY,
            label.clone(),
            format!("{msg} -- log: {log}"),
        )
    };
    if r.leases > 0 {
        return pass(format!(
            "daemon (PID {}) has {} clients leasing",
            r.pid, r.leases
        ));
    }
    if r.grace_secs == 0 {
        return pass(format!(
            "daemon (PID {}) has no clients; idle exit disabled",
            r.pid
        ));
    }
    if r.work_in_flight {
        return pass(format!(
            "daemon (PID {}) is idle, exit deferred by in-flight work",
            r.pid
        ));
    }
    let idle = r.idle_secs.unwrap_or(0);
    let due = r.grace_secs + r.idle_check_secs;
    if idle < due {
        return pass(format!(
            "daemon (PID {}) idle {idle}s, exits in ~{}s",
            r.pid,
            r.grace_secs.saturating_sub(idle)
        ));
    }
    CheckResult::warn(
        WATCHER_CATEGORY,
        label,
        format!(
            "daemon (PID {}) has had no clients for {idle}s and should have exited {}s ago",
            r.pid,
            idle - due
        ),
        format!("check {log} for why the idle exit did not run; `infigraph daemon-stop` stops it"),
    )
}

pub fn check_watchers(ctx: &DoctorContext) -> Vec<CheckResult> {
    let projects = projects_in_scope(ctx);
    // Every daemon asked at once, so doctor over many projects with wedged
    // daemons costs about one status deadline, not one each.
    // The lock payloads are read first, and only the projects whose lock
    // names a live holder are queried (see `watcher_lock_precheck`).
    let prechecks: Vec<_> = projects.iter().map(|p| watcher_lock_precheck(p)).collect();
    let to_ask: Vec<PathBuf> = projects
        .iter()
        .zip(&prechecks)
        .filter(|(_, pre)| pre.is_ok())
        .map(|(p, _)| p.clone())
        .collect();
    let mut statuses = crate::daemon::control::query_status_many(&to_ask).into_iter();
    projects
        .iter()
        .zip(prechecks)
        .flat_map(|(p, pre)| {
            let watcher = match pre {
                Err(done) => done,
                Ok(holder) => watcher_status_verdict(
                    p,
                    holder,
                    statuses
                        .next()
                        .expect("one status per project that needed one"),
                ),
            };
            std::iter::once(watcher).chain(check_one_daemon_fault(p))
        })
        .collect()
}

/// A failure the project's daemon has latched and keeps retrying past no
/// further (#165): the one state in which every write a client sends it
/// fails, and which its log reports only as a retry every tick.
pub fn check_one_daemon_fault(project_path: &Path) -> Option<CheckResult> {
    use crate::daemon::fault::FaultClass;
    let fault = crate::daemon::fault::live_fault(&project_path.join(".infigraph"))?;
    let remediation = match fault.class {
        FaultClass::DiskFull => {
            "free disk space, then `infigraph rebuild`: it replaces the stuck daemon, which \
             releases any deleted graph it still holds open"
        }
        FaultClass::OpenFailed => "`infigraph rebuild` replaces the stuck daemon",
        FaultClass::GrowthRefused => {
            "`infigraph rebuild` -- the daemon still accepts it, and it clears the refusal"
        }
    };
    Some(CheckResult::fail(
        WATCHER_CATEGORY,
        format!("{}: daemon fault", project_path.display()),
        fault.to_string(),
        remediation,
    ))
}

const INSTANCES_CATEGORY: &str = "mcp-instances";

fn check_one_instance(info: &instances::InstanceInfo, installed_build_hash: &str) -> CheckResult {
    let label = format!("{} (PID {}): mcp instance", info.project_path, info.pid);

    if info.build_hash != installed_build_hash {
        return CheckResult::warn(
            INSTANCES_CATEGORY,
            label,
            format!(
                "instance (PID {}) is running build {}, installed binary is {}",
                info.pid,
                if info.build_hash.is_empty() {
                    "unknown (registered before build tracking existed)"
                } else {
                    info.build_hash.as_str()
                },
                installed_build_hash
            ),
            format!(
                "run `infigraph kill {}` to stop it -- your MCP client (e.g. `/mcp reconnect \
                 infigraph` in Claude Code) will start a fresh instance on the installed build \
                 the next time it's used",
                info.pid
            ),
        );
    }

    CheckResult::pass(
        INSTANCES_CATEGORY,
        label,
        format!("live PID {} on the installed build", info.pid),
    )
}

/// Flags a live MCP server instance still running an older build than the
/// one currently installed -- the same staleness check `check_one_lock`
/// already applies to `graph.lock`/`watch.lock` holders (which covers watch
/// daemons), extended to cover MCP server instances too. Neither `gc` nor
/// `check_watchers` can see this: an instance's registry file
/// (`~/.infigraph/instances/<pid>.json`) records only pid/start-time/
/// project/transport/build-hash, nothing about liveness relative to a
/// *different* build being on disk now.
///
/// Project-scoped runs report only instances serving that project; a
/// global run reports every live instance regardless of which project it's
/// attached to, since the instance registry itself is machine-wide, not
/// per-project.
pub fn check_instances(ctx: &DoctorContext) -> Vec<CheckResult> {
    let entries = instances::list_instances();
    let classified =
        instances::classify_instances(&entries, 0, instances::current_process_start_time);

    let scope_project = match &ctx.scope {
        DoctorScope::Project(p) => Some(p.canonicalize().unwrap_or_else(|_| p.clone())),
        DoctorScope::Global => None,
    };

    classified
        .iter()
        .filter(|(_, _, status)| *status == instances::InstanceStatus::LivePeer)
        .filter(|(_, info, _)| match &scope_project {
            Some(target) => Path::new(&info.project_path)
                .canonicalize()
                .map(|p| &p == target)
                .unwrap_or(false),
            None => true,
        })
        .map(|(_, info, _)| check_one_instance(info, &ctx.installed_build_hash))
        .collect()
}

const DISK_CATEGORY: &str = "disk";

const DISK_FAIL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DISK_WARN_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// How much free space `doctor` calls enough. One place for the two floors,
/// so `infigraph worktree clean` reports the same verdict `doctor` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskStatus {
    Ok,
    /// Below the 10 GiB warn floor.
    Low,
    /// Below the 2 GiB floor.
    Critical,
}

pub fn disk_status(free_bytes: u64) -> DiskStatus {
    if free_bytes < DISK_FAIL_BYTES {
        DiskStatus::Critical
    } else if free_bytes < DISK_WARN_BYTES {
        DiskStatus::Low
    } else {
        DiskStatus::Ok
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += metadata.len();
        }
    }
    total
}

/// Size of `path` regardless of whether it's a file or a directory. The
/// graph store (`.infigraph/graph`) is a single file in the current layout
/// but a directory in the legacy layout -- `dir_size` alone silently reports
/// 0 for the (now-common) file case since `read_dir` on a file errors.
pub(crate) fn path_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        dir_size(path)
    } else {
        meta.len()
    }
}

fn disk_scope_label(ctx: &DoctorContext) -> String {
    match &ctx.scope {
        DoctorScope::Project(path) => path.display().to_string(),
        DoctorScope::Global => "global".to_string(),
    }
}

pub fn check_disk(ctx: &DoctorContext) -> Vec<CheckResult> {
    let mut results = Vec::new();

    let free_result = match ctx.disk_free_bytes {
        None => CheckResult::warn(
            DISK_CATEGORY,
            "disk: free space",
            "could not determine free disk space",
            "check filesystem permissions",
        ),
        Some(free) if disk_status(free) == DiskStatus::Critical => {
            let why = format!(
                "only {} MB free (below the 2GB floor)",
                free / (1024 * 1024)
            );
            // R3.1.4's exit-reason logging pass added this: a shrinking
            // disk has already caused a real, hard-to-diagnose MCP process
            // kill (an uncatchable SIGKILL logs nothing anywhere -- see
            // the incident this traces back to). `doctor` only reports the
            // *current* free-space number to whoever happens to run it;
            // the audit trail is what lets a human later confirm the
            // shrinking trend actually happened, at what point, well
            // before the eventual kill.
            crate::audit::audit_log("disk", "critical-free-space", &why, &disk_scope_label(ctx));
            CheckResult::fail(
                DISK_CATEGORY,
                "disk: free space",
                why,
                "free up disk space immediately (`infigraph worktree clean` lists finished worktrees to reclaim) -- low disk has already caused a real MCP server crash mid-index (see I-16/I-17 in DESIGN-hardening.md)",
            )
        }
        Some(free) if disk_status(free) == DiskStatus::Low => {
            let why = format!(
                "{} MB free (below the 10GB warn floor)",
                free / (1024 * 1024)
            );
            crate::audit::audit_log("disk", "low-free-space", &why, &disk_scope_label(ctx));
            CheckResult::warn(
                DISK_CATEGORY,
                "disk: free space",
                why,
                "consider freeing disk space soon (`infigraph worktree clean` lists finished worktrees to reclaim)",
            )
        }
        Some(free) => CheckResult::pass(
            DISK_CATEGORY,
            "disk: free space",
            format!("{} MB free", free / (1024 * 1024)),
        ),
    };
    results.push(free_result);

    // Informational only -- graph size is reported, never classified.
    let projects: Vec<&RepoEntry> = match &ctx.scope {
        DoctorScope::Project(path) => {
            if let Some(entry) = find_repo_entry(&ctx.registry, path) {
                vec![entry]
            } else {
                vec![]
            }
        }
        DoctorScope::Global => ctx.registry.repos.values().collect(),
    };
    for entry in projects {
        let graph_dir = entry
            .path
            .join(".infigraph")
            .join(crate::graph::names::STEM);
        if graph_dir.exists() {
            let size_mb = path_size(&graph_dir) / (1024 * 1024);
            results.push(CheckResult::pass(
                DISK_CATEGORY,
                format!("{}: graph size", entry.name),
                format!("{size_mb} MB (informational only, not classified)"),
            ));
        }
    }

    results
}

const SIDECAR_CATEGORY: &str = "sidecars";
pub(crate) const SIDECAR_STALE_SECS: u64 = 60 * 60; // 1 hour

/// The store a sidecar is derived from, i.e. the file whose mtime its
/// freshness is judged against, and the command that rebuilds it.
/// `embeddings.bin` comes from the code graph; `docs_embeddings.bin` from
/// the doc store (#64) -- a code-only reindex moves `graph` but never
/// `docs.kuzu`, so judging the doc sidecar against `graph` produced a WARN
/// that no `index-docs` run could ever clear.
fn sidecar_anchor(sidecar_name: &str) -> (&'static str, &'static str) {
    match sidecar_name {
        "docs_embeddings.bin" => ("docs.kuzu", "index-docs"),
        _ => (crate::graph::names::STEM, "index"),
    }
}

fn check_one_sidecar(project_path: &Path, sidecar_name: &str) -> Option<CheckResult> {
    let infigraph_dir = project_path.join(".infigraph");
    let (anchor_name, refresh_command) = sidecar_anchor(sidecar_name);
    let anchor_path = infigraph_dir.join(anchor_name);
    let sidecar_path = infigraph_dir.join(sidecar_name);

    if !sidecar_path.exists() || !anchor_path.exists() {
        return None;
    }

    let label = format!("{}: {}", project_path.display(), sidecar_name);
    match sidecar_lag(project_path, sidecar_name) {
        Some(staleness) if staleness.as_secs() > SIDECAR_STALE_SECS => Some(CheckResult::warn(
            SIDECAR_CATEGORY,
            label,
            format!(
                "sidecar is {} minutes older than {anchor_name}",
                staleness.as_secs() / 60
            ),
            format!(
                "run `cd {} && infigraph {refresh_command}` to refresh it",
                project_path.display()
            ),
        )),
        _ => Some(CheckResult::pass(
            SIDECAR_CATEGORY,
            label,
            format!("fresh relative to {anchor_name}"),
        )),
    }
}

/// How much older than the store it is derived from a sidecar is: `None`
/// when either file is missing or the sidecar is not the older one (two files
/// written within one tick of the filesystem's clock carry the same time). The one
/// derivation of sidecar staleness, shared with `degraded::gather`.
///
/// An embeddings sidecar (`embeddings.bin`, `docs_embeddings.bin`) is
/// confirmed against its store by every successful run, including one that
/// finds nothing to embed and so leaves the file alone; each of those
/// rewrites its generation marker. A sidecar with no marker has only its own
/// time. The sidecar is as fresh as the newer of the two, so a body-only edit stream does not
/// age it into a warning that no `index` run could clear. A failed update
/// moves neither file, and still warns. With no marker the file's own time
/// is all there is.
pub(crate) fn sidecar_lag(project_path: &Path, sidecar_name: &str) -> Option<std::time::Duration> {
    let infigraph_dir = project_path.join(".infigraph");
    let (anchor_name, _) = sidecar_anchor(sidecar_name);
    let mtime = |path: &Path| std::fs::metadata(path).ok()?.modified().ok();
    let anchor_mtime = mtime(&infigraph_dir.join(anchor_name))?;
    let sidecar_path = infigraph_dir.join(sidecar_name);
    let mut confirmed = mtime(&sidecar_path)?;
    if let Some(marker) = mtime(&crate::embed::generation_marker_path(&sidecar_path)) {
        confirmed = confirmed.max(marker);
    }
    anchor_mtime
        .duration_since(confirmed)
        .ok()
        .filter(|lag| !lag.is_zero())
}

const DEGRADED_CATEGORY: &str = "degraded modes";

/// One warning per degraded mode `degraded::gather` reports for the project
/// (#75), in that module's wording, or a single pass. File-time staleness of
/// `embeddings.bin` is left out: [`check_one_sidecar`] reports it from the
/// same `sidecar_lag`. A live daemon's exact answer for it is kept.
fn check_one_project_degraded(project_path: &Path) -> Vec<CheckResult> {
    use crate::degraded::{self, DegradedMode};
    let from_file_times: Vec<degraded::Notice> = degraded::derived_from_disk(project_path)
        .iter()
        .filter(|m| matches!(m, DegradedMode::EmbeddingsStale { .. }))
        .map(DegradedMode::notice)
        .collect();
    let warnings: Vec<CheckResult> = degraded::gather(project_path)
        .into_iter()
        .filter(|n| !from_file_times.contains(n))
        // A worktree `worktree clean` reclaimed has no index on purpose and
        // can be bootstrapped again: not a fault to sweep for. The mode is
        // for the reads that would otherwise land in it.
        .filter(|n| n.key != DegradedMode::WorktreeHasNoIndex.key())
        .map(|n| {
            CheckResult::warn(
                DEGRADED_CATEGORY,
                format!("{}: {}", project_path.display(), n.key),
                n.message,
                n.remedy,
            )
        })
        .collect();
    if warnings.is_empty() {
        return vec![CheckResult::pass(
            DEGRADED_CATEGORY,
            project_path.display().to_string(),
            "none in effect",
        )];
    }
    warnings
}

const LAST_RUNS_CATEGORY: &str = "last runs";

/// One warning per kind of run whose last problem has not been repaired
/// (#209): edges a COPY dropped, call resolution that failed, an embedding
/// update that failed, an indexer's output that was refused. These are events,
/// not states, so they are not degraded modes (#75); the record is what
/// `index`, the daemon and the detached `scip-enrich` wrote when they ended.
fn check_one_project_last_runs(project_path: &Path) -> Vec<CheckResult> {
    use crate::last_run;
    let now = last_run::now_secs();
    let warnings: Vec<CheckResult> = last_run::problems(&project_path.join(".infigraph"))
        .into_iter()
        .map(|(kind, run)| {
            CheckResult::warn(
                LAST_RUNS_CATEGORY,
                format!("{}: {}", project_path.display(), kind.name()),
                last_run::problem_line(kind, &run, now),
                kind.remedy(),
            )
        })
        .collect();
    if warnings.is_empty() {
        return vec![CheckResult::pass(
            LAST_RUNS_CATEGORY,
            project_path.display().to_string(),
            "no run lost or refused anything",
        )];
    }
    warnings
}

pub fn check_last_runs(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_last_runs(p))
        .collect()
}

pub fn check_degraded(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_degraded(p))
        .collect()
}

const KEYLESS_EDGES_CATEGORY: &str = "keyless edges";

pub fn check_keyless_edges(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_keyless_edges(p))
        .collect()
}

/// One row per pair in each keyless edge table (`graph::edge_census`).
///
/// Counted through the observer path: the project's live daemon when there is
/// one, else a read-only open (`ObservedGraph`), never a lease or a daemon
/// start. An absent or unopenable graph is silent, since other checks report
/// it. A census the budget cut short says so: a table it did not reach is
/// "not checked", never a pass.
fn check_one_project_keyless_edges(project_path: &Path) -> Vec<CheckResult> {
    use crate::degraded::DegradedMode;
    use crate::graph::edge_census::{
        census, present_keyless_tables, table_count_query, TableCount, CENSUS_BUDGET,
    };
    use crate::graph::observe::ObservedGraph;

    let graph_path = project_path
        .join(".infigraph")
        .join(crate::graph::names::STEM);
    if !graph_path.exists() {
        return Vec::new();
    }
    let Ok(observed) = ObservedGraph::open(project_path, &graph_path) else {
        return Vec::new();
    };
    let name = project_path.display().to_string();

    // Only the tables this graph holds: an older graph has no REFERENCES or
    // IMPLEMENTS, and counting a missing table would fail the whole census.
    let counted =
        present_keyless_tables(|q| observed.with_query(|g| g.raw_query(q))?).and_then(|present| {
            census(
                CENSUS_BUDGET,
                &present,
                |table: &str, src: &str, dst: &str| {
                    let rows = observed
                        .with_query(|q| q.raw_query(&table_count_query(table, src, dst)))??;
                    match rows.first() {
                        Some(cells) => TableCount::from_cells(cells)
                            .ok_or_else(|| anyhow::anyhow!("unreadable count row for {table}")),
                        // An empty match returns no row: the table holds no edges.
                        None => Ok(TableCount {
                            table: table.to_string(),
                            rows: 0,
                            pairs: 0,
                        }),
                    }
                },
            )
        });
    let census = match counted {
        Ok(census) => census,
        Err(e) => {
            return vec![CheckResult::warn(
                KEYLESS_EDGES_CATEGORY,
                name,
                format!("could not count the keyless edge tables: {e}"),
                "run `infigraph verify`; if it fails, run `infigraph rebuild`",
            )]
        }
    };

    let mut out = Vec::new();
    let extra = census.extra();
    if extra > 0 {
        let tables = census
            .counted
            .iter()
            .filter(|c| c.extra() > 0)
            .map(|c| format!("{} +{}", c.table, c.extra()))
            .collect::<Vec<_>>()
            .join(", ");
        let mode = DegradedMode::KeylessDuplicateEdges {
            extra_rows: extra,
            tables,
        };
        out.push(CheckResult::warn(
            KEYLESS_EDGES_CATEGORY,
            name.clone(),
            mode.message(),
            mode.remedy(),
        ));
    }
    if !census.not_checked.is_empty() {
        out.push(CheckResult::warn(
            KEYLESS_EDGES_CATEGORY,
            name.clone(),
            format!(
                "not checked within {}s: {} (the census ran out of budget, so these tables are \
                 unknown, not clean)",
                CENSUS_BUDGET.as_secs(),
                census.not_checked.join(", ")
            ),
            "run `infigraph doctor` again; if the budget keeps running out, the graph is larger \
             than the budget allows",
        ));
    }
    if out.is_empty() {
        out.push(CheckResult::pass(
            KEYLESS_EDGES_CATEGORY,
            name,
            format!(
                "{} keyless edge tables hold one row per pair",
                census.counted.len()
            ),
        ));
    }
    out
}

pub fn check_sidecars(ctx: &DoctorContext) -> Vec<CheckResult> {
    let projects = projects_in_scope(ctx);

    projects
        .iter()
        .flat_map(|p| {
            [
                "embeddings.bin",
                crate::clone_detect::bodies::BODIES_FILE,
                "docs_embeddings.bin",
            ]
            .into_iter()
            .filter_map(move |name| check_one_sidecar(p, name))
        })
        .collect()
}

const DOCS_CATEGORY: &str = "documents";

/// Document indexing is opt-in per project: say whether it is on, and
/// whether `docs.kuzu` agrees with the switch.
fn check_one_project_docs(project_path: &Path) -> CheckResult {
    let enabled = crate::docs_switch::docs_enabled(project_path);
    let present = crate::docs_switch::docs_store_path(project_path).exists();
    let label = format!("{}: documents", project_path.display());
    let cd = project_path.display();
    match (enabled, present) {
        (true, true) => CheckResult::pass(DOCS_CATEGORY, label, "enabled; docs.kuzu present"),
        (false, false) => CheckResult::pass(
            DOCS_CATEGORY,
            label,
            "disabled (opt in with `infigraph index-docs`)",
        ),
        (true, false) => CheckResult::warn(
            DOCS_CATEGORY,
            label,
            "enabled, but docs.kuzu is missing",
            format!("run `cd {cd} && infigraph index-docs`"),
        ),
        // Predates the switch: the daemon records it on at its next start
        // (`migrate_existing_index`), so this is not a leftover to clean.
        (false, true) if crate::docs_switch::docs_enabled_recorded(project_path).is_none() => {
            CheckResult::pass(
                DOCS_CATEGORY,
                label,
                "docs.kuzu predates opt-in; kept on when its daemon next starts",
            )
        }
        (false, true) => CheckResult::warn(
            DOCS_CATEGORY,
            label,
            "disabled, but docs.kuzu is still on disk",
            format!("run `cd {cd} && infigraph clean-docs` to reclaim the space"),
        ),
    }
}

pub fn check_docs(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .map(|p| check_one_project_docs(p))
        .collect()
}

const SCIP_STALENESS_CATEGORY: &str = "scip-staleness";

/// R3.3.4 (docs/DESIGN-hardening.md §3.3.4): compares a project's AST vs.
/// SCIP generation counters (see `GraphStore::current_ast_generation`/
/// `current_scip_generation`) and, where they differ, asks
/// `scip::freshness::behind` which indexers' files changed; it warns when SCIP
/// enrichment has fallen behind the live-watched graph -- the watcher's incremental reindex is
/// AST-only, so this drift is otherwise silent.
///
/// `scip_generation == 0` means SCIP enrichment has never run for this
/// project at all (no applicable indexer for its languages, or it just
/// hasn't happened yet) -- that's "not yet judged," not "stale," so it's
/// deliberately not reported here at all rather than as a false-positive
/// warning on every project without SCIP support.
///
/// Unlike every other doctor check, this one opens the project's graph
/// (read-only) rather than just stat-ing files -- there's no cheaper way to
/// read `GraphMeta`'s counters. Bounded by `projects_in_scope`, same as
/// every other per-project check.
fn check_one_project_scip_staleness(project_path: &Path) -> Option<CheckResult> {
    let graph_path = project_path
        .join(".infigraph")
        .join(crate::graph::names::STEM);
    if !graph_path.exists() {
        return None;
    }
    let observed = crate::graph::observe::ObservedGraph::open(project_path, &graph_path).ok()?;
    let (ast_gen, scip_gen, inputs) = observed
        .with_query(|q| {
            (
                q.generation("ast_generation"),
                q.generation("scip_generation"),
                q.scip_inputs().unwrap_or_default(),
            )
        })
        .ok()?;

    if crate::scip_switch::never_enriched(scip_gen) {
        return None;
    }

    let label = format!("{}: SCIP enrichment", project_path.display());
    let detected: std::collections::HashSet<String> = inputs
        .iter()
        .map(|input| input.language.clone())
        .filter(|l| !l.is_empty())
        .collect();
    if !crate::scip_switch::enrichment_applies(project_path, &detected) {
        // Off, or every language an indexer serves is disabled: the SCIP
        // generation is not expected to follow the AST's.
        return Some(CheckResult::pass(
            SCIP_STALENESS_CATEGORY,
            label,
            "implicit enrichment is off for this project's languages; generations are not compared",
        ));
    }
    if scip_gen < ast_gen {
        // The generations say when to look; the files say whether anything is
        // out of date (`scip::freshness`, the daemon's own question). A graph
        // that lists no file has only the generations to go by.
        let stale = crate::scip::freshness::behind(project_path, &inputs);
        if !inputs.is_empty() && stale.indexers.is_empty() {
            return Some(CheckResult::pass(
                SCIP_STALENESS_CATEGORY,
                label,
                "up to date: no indexer's files changed since its last import",
            ));
        }
        let behind = ast_gen - scip_gen;
        let languages = match stale.describe() {
            of if of.is_empty() => of,
            of => format!(" for {of}"),
        };
        Some(CheckResult::warn(
            SCIP_STALENESS_CATEGORY,
            label,
            format!(
                "SCIP enrichment is {behind} AST generation{} behind the live graph{languages} -- \
                 INHERITS edges and other compiler-verified data may be out of date",
                if behind == 1 { "" } else { "s" }
            ),
            "run `infigraph rebuild` (or re-trigger SCIP enrichment) to refresh it",
        ))
    } else if let Some(warning) = revision_replay_warning(project_path, &label, scip_gen, &detected)
    {
        Some(warning)
    } else {
        Some(CheckResult::pass(
            SCIP_STALENESS_CATEGORY,
            label,
            "up to date with the live graph",
        ))
    }
}

/// The SCIP import ledger is behind the current import revision for a language
/// this project has (`scip_switch::replay_languages`, the same rule the
/// daemon's replay uses): a WARN, with the remedy the project's trigger
/// setting allows. `None` when nothing is behind, or the ledger is unreadable.
fn revision_replay_warning(
    project_path: &Path,
    label: &str,
    scip_gen: i64,
    detected: &std::collections::HashSet<String>,
) -> Option<CheckResult> {
    let entries = crate::scip::ledger_entries(&project_path.join(".infigraph"))?;
    let languages =
        crate::scip_switch::replay_languages(project_path, scip_gen, &entries, detected);
    if languages.is_empty() {
        return None;
    }
    let remedy = if crate::daemon::scip_settings(project_path).index_staleness_threshold > 0 {
        "the daemon replays it after its start grace; or run `infigraph index --full` now"
    } else {
        "run `infigraph index --full`: the daemon's own re-enrichment is off \
         ([scip] index_staleness_threshold = 0)"
    };
    Some(CheckResult::warn(
        SCIP_STALENESS_CATEGORY,
        label.to_string(),
        format!(
            "the SCIP import ledger is behind revision {} for {} -- those languages were \
             enriched before the current import semantics",
            crate::scip::SCIP_IMPORT_REVISION,
            languages.join(", ")
        ),
        remedy,
    ))
}

#[cfg(test)]
mod revision_replay_warning_tests {
    use super::*;

    /// A copy of a live ledger from before revisions: four entries, none with
    /// `importer_revision`.
    const LIVE_SHAPE: &str = r#"{
      "rust-analyzer": {"hash": 5536960326523201910, "scip_generation": 2},
      "scip-go": {"hash": 181646230573971328, "scip_generation": 1333},
      "scip-python": {"hash": 16813754624391336735, "scip_generation": 1283},
      "scip-typescript": {"hash": 4920164732017185868, "scip_generation": 2}
    }"#;

    fn project_with_ledger(ledger: &str) -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        let infigraph = project.path().join(".infigraph");
        std::fs::create_dir_all(&infigraph).unwrap();
        std::fs::write(infigraph.join("scip-imports.json"), ledger).unwrap();
        project
    }

    fn detected(names: &[&str]) -> std::collections::HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_behind_ledger_warns_and_names_the_daemon_remedy_by_default() {
        let project = project_with_ledger(LIVE_SHAPE);
        let warning = revision_replay_warning(project.path(), "p", 5, &detected(&["rust"]))
            .expect("a behind language the project has warns");
        assert_eq!(warning.status, CheckStatus::Warn);
        assert!(warning.message.contains("rust"), "{}", warning.message);
        let remedy = warning.remediation.unwrap_or_default();
        assert!(remedy.contains("daemon replays"), "{remedy}");
    }

    #[test]
    fn a_zero_staleness_threshold_names_only_the_full_index() {
        let project = project_with_ledger(LIVE_SHAPE);
        std::fs::write(
            project.path().join(".infigraph/config.toml"),
            "[scip]\nindex_staleness_threshold = 0\n",
        )
        .unwrap();
        let warning = revision_replay_warning(project.path(), "p", 5, &detected(&["rust"]))
            .expect("the warning stands with the trigger off");
        let remedy = warning.remediation.unwrap_or_default();
        assert!(remedy.contains("index --full"), "{remedy}");
        assert!(!remedy.contains("daemon replays"), "{remedy}");
    }

    #[test]
    fn a_replayed_ledger_and_a_never_enriched_graph_are_silent() {
        let project = project_with_ledger(LIVE_SHAPE);
        for label in ["rust-analyzer", "scip-go", "scip-python", "scip-tsrs"] {
            crate::scip::record_scip_import(&project.path().join(".infigraph"), label, 42, 5);
        }
        assert!(
            revision_replay_warning(project.path(), "p", 5, &detected(&["rust"])).is_none(),
            "a replayed ledger is silent"
        );
        let fresh = project_with_ledger(LIVE_SHAPE);
        assert!(
            revision_replay_warning(fresh.path(), "p", 0, &detected(&["rust"])).is_none(),
            "a graph never enriched is not the replay's business"
        );
    }
}

pub fn check_scip_staleness(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .filter_map(|p| check_one_project_scip_staleness(p))
        .collect()
}

const SCIP_LANGUAGES_CATEGORY: &str = "scip-languages";

/// `[scip] disable` for one project: what it switches off, names that
/// switch nothing off (a typo is a FAIL: the user believes a language is
/// off and its indexer runs), and indexers that serve several languages
/// and so still run for the rest. Reads configuration only, so unlike the
/// staleness check it opens no graph.
fn check_one_project_scip_languages(project_path: &Path) -> Vec<CheckResult> {
    let disabled = crate::scip_switch::disabled_languages(project_path);
    if disabled.is_empty() {
        return Vec::new();
    }
    let label = format!("{}: SCIP languages", project_path.display());
    let unknown = crate::scip_switch::unknown_languages(project_path);
    if !unknown.is_empty() {
        return vec![CheckResult::fail(
            SCIP_LANGUAGES_CATEGORY,
            label,
            format!(
                "[scip] disable names no language: {}; it disables nothing",
                unknown.join(", ")
            ),
            format!(
                "use one of: {} (to stop indexing a language, not only enriching it, use \
                 `[ignore] code = [\"**/*.py\"]`; see docs/CODE-PARSING.md)",
                crate::scip_switch::known_languages().join(", ")
            ),
        )];
    }
    let names: Vec<String> = disabled
        .iter()
        .map(|d| match d.layer {
            crate::scip_switch::Layer::Project => format!("{} (project)", d.name),
            crate::scip_switch::Layer::UserOrEnvironment => format!("{} (user/env)", d.name),
        })
        .collect();
    let mut detail = format!("implicit enrichment skips: {}", names.join(", "));
    let never = crate::scip_switch::never_enriched_languages(project_path);
    if !never.is_empty() {
        detail.push_str(&format!(
            "; no SCIP indexer serves {}, so it is never enriched either way",
            never.join(", ")
        ));
    }
    for (indexer, tags) in crate::scip::INDEXER_LANGUAGES {
        let off: Vec<&str> = tags
            .iter()
            .copied()
            .filter(|t| disabled.iter().any(|d| d.name == *t))
            .collect();
        if !off.is_empty() && off.len() < tags.len() {
            detail.push_str(&format!(
                "; {indexer} also serves {} and still runs when one of those is present",
                tags.iter()
                    .filter(|t| !off.contains(t))
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    detail.push_str(
        "; to keep a language out of the index itself, use `[ignore] code = [\"**/*.py\"]` \
         in .infigraph/config.toml (docs/CODE-PARSING.md, \"Stopping one language\")",
    );
    vec![CheckResult::pass(SCIP_LANGUAGES_CATEGORY, label, detail)]
}

pub fn check_scip_languages(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_scip_languages(p))
        .collect()
}

const WORKTREE_CATEGORY: &str = "worktrees";

/// Diffs the registry against live git worktrees (always a global scan,
/// regardless of `ctx.scope`, since worktree drift is a git-structure
/// property, not a registry scan-root property).
pub fn check_worktrees(ctx: &DoctorContext) -> Vec<CheckResult> {
    let drift = crate::worktree::find_worktree_drift(&ctx.registry, None);
    let mut results = Vec::new();

    for path in &drift.bootstrap_candidates {
        results.push(CheckResult::warn(
            WORKTREE_CATEGORY,
            format!("{}: unindexed worktree", path.display()),
            "git worktree exists but has not been indexed",
            format!("run `infigraph worktree init {}`", path.display()),
        ));
    }
    for path in &drift.teardown_candidates {
        results.push(CheckResult::warn(
            WORKTREE_CATEGORY,
            format!("{}: removed worktree still registered", path.display()),
            "its directory is gone and git does not list it, but it has a registry entry",
            format!("run `infigraph worktree teardown {}`", path.display()),
        ));
    }
    results
}

const RECOVERY_CATEGORY: &str = "graph-recovery";

/// Two states a project can sit in indefinitely without any other check
/// noticing, both found live on 2026-09-04:
///
/// 1. A pending `recovery-needed` sentinel. The auto-rebuild that consumes
///    it runs only on a daemon's `serve_requests` tick, so a project served
///    by nothing but an in-process MCP watcher never drains it -- one had
///    been waiting five hours with an empty `requests/` directory and no
///    code graph at all.
/// 2. A graph that opens cleanly and contains nothing. The corruption
///    recovery path quarantines the old graph and opens a fresh EMPTY one
///    without re-indexing, so "recovered" and "has no symbols" look
///    identical to every other check here. One project had been serving a
///    0-symbol graph since a wipe twelve days earlier.
fn check_one_project_recovery(project_path: &Path) -> Vec<CheckResult> {
    let infigraph_dir = project_path.join(".infigraph");
    if !infigraph_dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();

    if crate::recovery::pending_recovery(&infigraph_dir) {
        out.push(CheckResult::fail(
            RECOVERY_CATEGORY,
            format!("{}: pending recovery", project_path.display()),
            "a corrupt graph was quarantined and a full reindex was requested, but nothing has performed it -- only a daemon drains this, so a project with no daemon stays empty indefinitely",
            format!(
                "run `cd {} && infigraph daemon` to drain it, or `cd {} && infigraph rebuild`",
                project_path.display(),
                project_path.display()
            ),
        ));
    }

    // An empty-but-openable graph is the recovery path's silent outcome, so
    // judge it by content rather than by whether the file opens.
    if let Ok(symbols) = graph_symbol_count(project_path) {
        if symbols == 0 {
            out.push(CheckResult::fail(
                RECOVERY_CATEGORY,
                format!("{}: empty graph", project_path.display()),
                "the graph opens cleanly but contains no symbols -- the usual cause is a corruption wipe that started a fresh graph and never re-indexed",
                format!(
                    "run `cd {} && infigraph rebuild` to repopulate it",
                    project_path.display()
                ),
            ));
        }
    }
    out
}

/// Symbol count from a read-only open, `Err` when the graph is absent or
/// unopenable -- both of which other checks already report, so this one
/// stays silent rather than double-reporting them.
fn graph_symbol_count(project_path: &Path) -> anyhow::Result<usize> {
    let graph_path = project_path
        .join(".infigraph")
        .join(crate::graph::names::STEM);
    if !graph_path.exists() {
        anyhow::bail!("no graph");
    }
    let observed = crate::graph::observe::ObservedGraph::open(project_path, &graph_path)?;
    let rows = observed.with_query(|q| {
        let in_view = q.scope().holds("s");
        q.raw_query(&format!("MATCH (s:Symbol) WHERE {in_view} RETURN count(s)"))
    })??;
    let n = rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    Ok(n)
}

pub fn check_recovery(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_recovery(p))
        .collect()
}

const GRAPH_HOLDERS_CATEGORY: &str = "graph-holders";

/// Who has the graph open. Two conditions the lock/watcher checks can't
/// see, both from the sittir incident (Aug 2026):
///
/// 1. A live process still holding a **quarantined** graph file open. The
///    quarantine renames `graph` -> `graph.corrupt.<ts>`, but a daemon that
///    had the old file open keeps its inode alive: the bytes are not
///    reclaimable and the daemon keeps operating on a graph nobody else
///    can see. `doctor` rated that daemon healthy for a day.
/// 2. The live graph's fcntl lock held by a process that is not an
///    infigraph binary at all.
///
/// Read-only: probes are `F_GETLK` / `lsof`-style lookups, never an lbug
/// open (which would leak an fd on contention -- see `graph::lock_probe`).
fn check_one_project_graph_holders(project_path: &Path) -> Vec<CheckResult> {
    use crate::graph::lock_probe::{probe_graph_lock, LockProbe, ProbeFor};

    let infigraph_dir = project_path.join(".infigraph");
    let mut results = Vec::new();

    // 1. Quarantined / superseded pool files still held open.
    let mut pool_files: Vec<PathBuf> = std::fs::read_dir(&infigraph_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                            n.starts_with(crate::graph::names::CORRUPT_PREFIX)
                                || n.starts_with(crate::graph::names::PREVIOUS_PREFIX)
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    pool_files.sort();
    for file in pool_files {
        let holders = crate::ps::pids_holding_file(&file);
        if holders.is_empty() {
            continue;
        }
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        let who: Vec<String> = holders
            .iter()
            .map(|pid| {
                format!(
                    "PID {pid} ({})",
                    crate::ps::process_name(*pid).unwrap_or_else(|| "unknown".into())
                )
            })
            .collect();
        results.push(CheckResult::warn(
            GRAPH_HOLDERS_CATEGORY,
            format!("{}: {name}", project_path.display()),
            format!(
                "quarantined graph file is still held open by {} -- {} MB not reclaimable, and \
                 that process is working against a graph nobody else can see",
                who.join(", "),
                size / (1024 * 1024)
            ),
            format!(
                "restart it: `infigraph kill {}` (it respawns on the current graph on the next \
                 indexing/search call)",
                holders
                    .iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        ));
    }

    // 2. Live graph lock holder.
    let graph = infigraph_dir.join(crate::graph::names::STEM);
    if graph.is_file() {
        let label = format!("{}: graph lock", project_path.display());
        results.push(match probe_graph_lock(&graph, ProbeFor::Write) {
            LockProbe::Free => {
                CheckResult::pass(GRAPH_HOLDERS_CATEGORY, label, "not held by any process")
            }
            LockProbe::Locked(Some(pid)) if crate::ps::is_infigraph_process(pid) => {
                CheckResult::pass(
                    GRAPH_HOLDERS_CATEGORY,
                    label,
                    format!(
                        "held by PID {pid} ({})",
                        crate::ps::process_name(pid).unwrap_or_default()
                    ),
                )
            }
            LockProbe::Locked(Some(pid)) => CheckResult::warn(
                GRAPH_HOLDERS_CATEGORY,
                label,
                format!(
                    "held by PID {pid} ({}), which is not an infigraph binary",
                    crate::ps::process_name(pid).unwrap_or_else(|| "unknown".into())
                ),
                "every infigraph writer/reader will wait on and then fail against this lock; \
                 find out what that process is doing with the graph file",
            ),
            LockProbe::Locked(None) => CheckResult::pass(
                GRAPH_HOLDERS_CATEGORY,
                label,
                "held by another process (pid not reported by the OS)",
            ),
            LockProbe::Unsupported => CheckResult::pass(
                GRAPH_HOLDERS_CATEGORY,
                label,
                "lock probe not supported on this platform",
            ),
        });
    }

    results
}

pub fn check_graph_holders(ctx: &DoctorContext) -> Vec<CheckResult> {
    projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_graph_holders(p))
        .collect()
}

const CONFIG_CATEGORY: &str = "config";

/// #74/#199: a bad setting stops every other command at startup, so doctor
/// -- exempt from that check -- is where each one gets explained.
/// A warning per deprecated setting still stated in `config.toml`: it works,
/// and the replacement is named. Today: the `[daemon_idle]` keys, renamed
/// `[daemon]` `idle_grace_secs` / `idle_check_secs` / `client_release_secs`;
/// and a removed key that is now ignored (`[scip] background`).
fn deprecated_setting_warnings(scope: crate::settings_file::ConfigScope<'_>) -> Vec<CheckResult> {
    let docs = crate::settings_file::layers(scope);
    let layers: Vec<&toml_edit::Item> = docs.iter().flatten().map(|doc| doc.as_item()).collect();
    let renamed = crate::daemon::deprecated_daemon_idle_keys(&layers)
        .into_iter()
        .map(|(old, new)| {
            CheckResult::warn(
                CONFIG_CATEGORY,
                old.clone(),
                format!("{old} is deprecated and still honoured; {new} replaces it"),
                format!("rename it to {new} in config.toml (the new key wins if both are set)"),
            )
        });
    let removed = crate::scip_switch::removed_scip_keys(&layers)
        .into_iter()
        .map(|key| {
            CheckResult::warn(
                CONFIG_CATEGORY,
                key.clone(),
                format!("{key} was removed and is ignored: SCIP indexers always run at nice +10"),
                "delete it from config.toml",
            )
        });
    renamed.chain(removed).collect()
}

pub fn check_settings(ctx: &DoctorContext) -> Vec<CheckResult> {
    let scope = match &ctx.scope {
        DoctorScope::Project(root) => crate::settings_file::ConfigScope::Project(root),
        DoctorScope::Global => crate::settings_file::ConfigScope::User,
    };
    let errors = crate::settings::check_all(scope);
    if errors.is_empty() {
        let backend = crate::selected_backend();
        let mut results = vec![CheckResult::pass(
            CONFIG_CATEGORY,
            "settings",
            format!("all settings valid (backend: {backend})"),
        )];
        results.extend(deprecated_setting_warnings(scope));
        return results;
    }
    errors
        .into_iter()
        .map(|e| {
            CheckResult::fail(
                CONFIG_CATEGORY,
                e.setting.clone(),
                e.problem.clone(),
                "fix or unset this setting (env var or config.toml)",
            )
        })
        .collect()
}

const INSTRUCTIONS_CATEGORY: &str = "instructions";

/// #207: agent-instruction blocks that nothing refreshes. Index and daemon
/// start rewrite a project's `.claude/CLAUDE.md` block, but only when they
/// next run, and never the two places an older build also wrote one: the
/// repo-root `CLAUDE.md` and the account's global `~/.claude/CLAUDE.md` (a
/// daemon started in `$HOME`). Claude Code loads every one of them.
pub fn check_instruction_blocks(ctx: &DoctorContext) -> Vec<CheckResult> {
    let mut results: Vec<CheckResult> = projects_in_scope(ctx)
        .iter()
        .flat_map(|p| check_one_project_instruction_blocks(p))
        .collect();
    results.extend(instances::account_home().and_then(|home| check_global_claude_md(&home)));
    results
}

/// The project's `.claude/CLAUDE.md` block against this build's version, and
/// any block in its repo-root `CLAUDE.md`. No block reports nothing: the
/// writer only refreshes a file that already exists, so a project without a
/// `.claude/CLAUDE.md` simply has none.
pub fn check_one_project_instruction_blocks(root: &Path) -> Vec<CheckResult> {
    // The account home's `.claude/CLAUDE.md` is the global file, which
    // `check_global_claude_md` judges by a different rule.
    if instances::is_account_home(root) {
        return Vec::new();
    }
    let current = crate::claude_md::VERSION;
    let mut results = Vec::new();
    let managed = root.join(".claude").join("CLAUDE.md");
    match read_block_version(&managed) {
        Some(v) if v >= current => results.push(CheckResult::pass(
            INSTRUCTIONS_CATEGORY,
            format!("{}: CLAUDE.md block", root.display()),
            format!("{} holds the current v{v} block", managed.display()),
        )),
        Some(v) => results.push(CheckResult::warn(
            INSTRUCTIONS_CATEGORY,
            format!("{}: CLAUDE.md block", root.display()),
            format!(
                "{} holds a v{v} block; this build writes v{current}",
                managed.display()
            ),
            format!(
                "run `cd {} && infigraph index` to rewrite it",
                root.display()
            ),
        )),
        None => {}
    }
    let orphan = root.join("CLAUDE.md");
    if let Some(v) = read_block_version(&orphan) {
        results.push(CheckResult::warn(
            INSTRUCTIONS_CATEGORY,
            format!("{}: root CLAUDE.md block", root.display()),
            format!(
                "{} holds a v{v} block that nothing refreshes; the managed one lives in .claude/CLAUDE.md",
                orphan.display()
            ),
            format!(
                "delete the lines from `{}` to `<!-- END INFIGRAPH -->` in {}",
                crate::claude_md::BEGIN_PREFIX,
                orphan.display()
            ),
        ));
    }
    results
}

/// `home/.claude/CLAUDE.md` must not hold a project block: `infigraph
/// install` already puts the global rules there under its own marker, and
/// every session loads the file. `None` when the file does not exist.
pub fn check_global_claude_md(home: &Path) -> Option<CheckResult> {
    let global = home.join(".claude").join("CLAUDE.md");
    let content = std::fs::read_to_string(&global).ok()?;
    let name = "global CLAUDE.md";
    Some(match crate::claude_md::block_version(&content) {
        None => CheckResult::pass(
            INSTRUCTIONS_CATEGORY,
            name,
            format!("{} holds no project block", global.display()),
        ),
        Some(v) => CheckResult::warn(
            INSTRUCTIONS_CATEGORY,
            name,
            format!(
                "{} holds a v{v} project block (a daemon or index once ran in the home directory), loaded in every session",
                global.display()
            ),
            format!(
                "delete the lines from `{}` to `<!-- END INFIGRAPH -->` in {}; keep the `infigraph-primary-search` block",
                crate::claude_md::BEGIN_PREFIX,
                global.display()
            ),
        ),
    })
}

fn read_block_version(path: &Path) -> Option<u32> {
    crate::claude_md::block_version(&std::fs::read_to_string(path).ok()?)
}

const TOOLCHAIN_CATEGORY: &str = "toolchain";

pub fn check_toolchain(ctx: &DoctorContext) -> Vec<CheckResult> {
    vec![CheckResult::pass(
        TOOLCHAIN_CATEGORY,
        "installed binary: version",
        format!(
            "infigraph {} (build {})",
            env!("CARGO_PKG_VERSION"),
            ctx.installed_build_hash
        ),
    )]
}

/// Runs every check category against `ctx` and aggregates the results. Each
/// category function is already infallible (returns `Vec<CheckResult>`, no
/// `Result`), so no category can panic or propagate a hard error out of
/// `run_doctor` and take out the rest of the report. That's a structural
/// guarantee about the report as a whole -- it does NOT mean every internal
/// problem inside a check is guaranteed to surface as a `Fail`; individual
/// checks are free to degrade to a `Warn`, a `Pass`, or silently omit a
/// result, per that check's own judgment about what the failure means.
pub fn run_doctor(ctx: DoctorContext) -> DoctorReport {
    let mut checks = Vec::new();
    checks.extend(check_registry(&ctx));
    checks.extend(check_locks(&ctx));
    checks.extend(check_wal_integrity(&ctx));
    checks.extend(check_growth_breaker(&ctx));
    checks.extend(check_compaction_drift(&ctx));
    checks.extend(check_graph_holders(&ctx));
    checks.extend(check_watchers(&ctx));
    checks.extend(check_instances(&ctx));
    checks.extend(check_disk(&ctx));
    checks.extend(check_sidecars(&ctx));
    checks.extend(check_degraded(&ctx));
    checks.extend(check_keyless_edges(&ctx));
    checks.extend(check_last_runs(&ctx));
    checks.extend(check_docs(&ctx));
    checks.extend(check_scip_staleness(&ctx));
    checks.extend(check_scip_languages(&ctx));
    checks.extend(check_worktrees(&ctx));
    checks.extend(check_recovery(&ctx));
    checks.extend(check_settings(&ctx));
    checks.extend(check_instruction_blocks(&ctx));
    checks.extend(check_toolchain(&ctx));
    DoctorReport {
        checks,
        scope: ctx.scope,
    }
}

/// Human-readable report, grouped by category, one line per check plus a
/// remediation line when present, ending with a summary count. Shared by
/// the CLI and MCP surfaces.
///
/// `color` wraps each glyph in ANSI SGR codes (green/yellow/red) when true.
/// Callers own the decision of whether color is appropriate for their
/// output stream (a real TTY vs. a pipe, a file, or MCP tool-call text) —
/// this function only renders what it's told.
/// How to render a doctor report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportStyle {
    /// Bracketed glyphs and a `N PASS, N WARN, N FAIL` summary: stable text
    /// for MCP, pipes and `NO_COLOR`.
    Plain,
    /// Icons, colors and per-section tallies for a terminal. Without
    /// `verbose`, a section where every check passed collapses to one line.
    Color { verbose: bool },
}

pub fn format_report(report: &DoctorReport, style: ReportStyle) -> String {
    let mut by_category: std::collections::BTreeMap<&str, Vec<&CheckResult>> =
        std::collections::BTreeMap::new();
    for check in &report.checks {
        by_category.entry(check.category).or_default().push(check);
    }
    let count = |checks: &[&CheckResult], status: CheckStatus| {
        checks.iter().filter(|c| c.status == status).count()
    };
    let all: Vec<&CheckResult> = report.checks.iter().collect();
    let (pass, warn, fail) = (
        count(&all, CheckStatus::Pass),
        count(&all, CheckStatus::Warn),
        count(&all, CheckStatus::Fail),
    );

    let mut out = String::new();
    match style {
        ReportStyle::Plain => {
            for (category, checks) in by_category {
                out.push_str(&format!("== {category} ==\n"));
                for check in checks {
                    let glyph = match check.status {
                        CheckStatus::Pass => "✓",
                        CheckStatus::Warn => "!",
                        CheckStatus::Fail => "✗",
                    };
                    out.push_str(&format!("[{glyph}] {}: {}\n", check.name, check.message));
                    if let Some(remediation) = &check.remediation {
                        out.push_str(&format!("  -> {remediation}\n"));
                    }
                }
                out.push('\n');
            }
            out.push_str(&format!("{pass} PASS, {warn} WARN, {fail} FAIL\n"));
        }
        ReportStyle::Color { verbose } => {
            for (category, checks) in by_category {
                let (p, w, f) = (
                    count(&checks, CheckStatus::Pass),
                    count(&checks, CheckStatus::Warn),
                    count(&checks, CheckStatus::Fail),
                );
                let header = paint(BOLD, &format!("▌{category}"));
                if !verbose && w == 0 && f == 0 {
                    out.push_str(&format!(
                        "{header}  {}\n",
                        paint(GREEN, &format!("✔ {p} passed"))
                    ));
                    continue;
                }
                let tally: Vec<String> = [(GREEN, "✔", p), (YELLOW, "⚠", w), (RED, "✖", f)]
                    .into_iter()
                    .filter(|(_, _, n)| *n > 0)
                    .map(|(sgr, icon, n)| paint(sgr, &format!("{icon} {n}")))
                    .collect();
                out.push_str(&format!("{header}  {}\n", tally.join("  ")));
                for check in checks {
                    let icon = match check.status {
                        CheckStatus::Pass => paint(GREEN, "✔"),
                        CheckStatus::Warn => paint(YELLOW, "⚠"),
                        CheckStatus::Fail => paint(RED, "✖"),
                    };
                    out.push_str(&format!(
                        "  {icon} {}: {}\n",
                        styled_check_name(&check.name),
                        check.message
                    ));
                    if let Some(remediation) = &check.remediation {
                        out.push_str(&format!(
                            "    {}\n",
                            paint(CYAN, &format!("↳ {remediation}"))
                        ));
                    }
                }
                out.push('\n');
            }
            let plural = |n: usize, one: &str, many: &str| {
                format!("{n} {}", if n == 1 { one } else { many })
            };
            out.push_str(&format!(
                "\n{} · {} · {}\n",
                paint(GREEN, &format!("✔ {}", plural(pass, "passed", "passed"))),
                paint(
                    YELLOW,
                    &format!("⚠ {}", plural(warn, "warning", "warnings"))
                ),
                paint(RED, &format!("✖ {}", plural(fail, "failed", "failed"))),
            ));
        }
    }
    out
}

const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const CYAN: &str = "36";

fn paint(sgr: &str, text: &str) -> String {
    format!("\x1b[{sgr}m{text}\x1b[0m")
}

/// A check named `<absolute project path>: <check>` gets its path dimmed and
/// the check itself bold; any other name is bold whole.
fn styled_check_name(name: &str) -> String {
    match name.split_once(": ") {
        Some((path, check)) if Path::new(path).is_absolute() => {
            format!("{} {}", paint(DIM, &format!("{path}:")), paint(BOLD, check))
        }
        _ => paint(BOLD, name),
    }
}

#[cfg(test)]
mod sidecar_anchor_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn touch(path: &Path, age: Duration) {
        std::fs::write(path, b"x").unwrap();
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    const HOURS: u64 = 60 * 60;

    /// #64: a code-only reindex moved `graph` (fresh) while `docs.kuzu` and
    /// the doc sidecar built from it stayed put. The doc sidecar is current.
    // ---- a cleaned worktree is not an unregistered project ----

    #[test]
    fn a_dir_with_only_the_users_files_is_not_an_unregistered_project() {
        // What `worktree clean` leaves: config, sessions, restore points.
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(ig.join("sessions")).unwrap();
        std::fs::write(ig.join("config.toml"), "x = 1").unwrap();
        std::fs::create_dir_all(ig.join("snapshots")).unwrap();

        let result = check_project_registration(&Registry::default(), dir.path());

        assert_eq!(result.status, CheckStatus::Pass, "{}", result.message);
    }

    #[test]
    fn a_dir_with_a_graph_that_is_not_registered_still_fails() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        std::fs::write(ig.join(crate::graph::names::STEM), "g").unwrap();

        let result = check_project_registration(&Registry::default(), dir.path());

        assert_eq!(result.status, CheckStatus::Fail);
    }

    #[test]
    fn docs_sidecar_is_judged_against_the_doc_store_not_the_code_graph() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join(crate::graph::names::STEM), Duration::ZERO);
        touch(&ig.join("docs.kuzu"), Duration::from_secs(3 * HOURS));
        touch(
            &ig.join("docs_embeddings.bin"),
            Duration::from_secs(2 * HOURS),
        );

        let result = check_one_sidecar(dir.path(), "docs_embeddings.bin").unwrap();
        assert_eq!(
            result.status,
            CheckStatus::Pass,
            "doc sidecar newer than docs.kuzu must pass even though graph is newer: {}",
            result.message
        );
        assert!(result.message.contains("docs.kuzu"), "{}", result.message);
    }

    /// A docs run that found nothing to embed leaves `docs_embeddings.bin`
    /// alone and moves its generation marker: the same confirmation, by the
    /// same rule, as for the code sidecar.
    #[test]
    fn a_docs_sidecar_confirmed_by_its_marker_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join("docs.kuzu"), Duration::ZERO);
        touch(
            &ig.join("docs_embeddings.bin"),
            Duration::from_secs(2 * HOURS),
        );
        crate::embed::write_generation_marker(&ig.join("docs_embeddings.bin"), 7).unwrap();
        // The marker was written just now, after docs.kuzu was touched.
        let result = check_one_sidecar(dir.path(), "docs_embeddings.bin").unwrap();
        assert_eq!(result.status, CheckStatus::Pass, "{}", result.message);
        // An old marker confirms nothing.
        touch(
            &ig.join("docs_embeddings.bin.generation"),
            Duration::from_secs(2 * HOURS),
        );
        let result = check_one_sidecar(dir.path(), "docs_embeddings.bin").unwrap();
        assert_eq!(result.status, CheckStatus::Warn, "{}", result.message);
    }

    #[test]
    fn docs_sidecar_older_than_the_doc_store_warns_with_the_doc_reindex_hint() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join("docs.kuzu"), Duration::ZERO);
        touch(
            &ig.join("docs_embeddings.bin"),
            Duration::from_secs(2 * HOURS),
        );

        let result = check_one_sidecar(dir.path(), "docs_embeddings.bin").unwrap();
        assert_eq!(result.status, CheckStatus::Warn, "{}", result.message);
        assert!(result.message.contains("docs.kuzu"), "{}", result.message);
        assert!(
            result
                .remediation
                .as_deref()
                .unwrap_or("")
                .contains("index-docs"),
            "{:?}",
            result.remediation
        );
    }

    #[test]
    fn code_sidecar_is_still_judged_against_the_code_graph() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join(crate::graph::names::STEM), Duration::ZERO);
        touch(&ig.join("embeddings.bin"), Duration::from_secs(2 * HOURS));

        let result = check_one_sidecar(dir.path(), "embeddings.bin").unwrap();
        assert_eq!(result.status, CheckStatus::Warn, "{}", result.message);
        assert!(
            result.message.contains(crate::graph::names::STEM),
            "{}",
            result.message
        );
    }

    #[test]
    fn the_clone_bodies_sidecar_is_judged_against_the_code_graph() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join(crate::graph::names::STEM), Duration::ZERO);
        let name = crate::clone_detect::bodies::BODIES_FILE;
        touch(&ig.join(name), Duration::from_secs(2 * HOURS));

        let result = check_one_sidecar(dir.path(), name).unwrap();
        assert_eq!(result.status, CheckStatus::Warn, "{}", result.message);
        assert!(
            result.message.contains(crate::graph::names::STEM),
            "{}",
            result.message
        );
    }

    /// Without the doc store there is nothing to compare against; the check
    /// stays silent rather than falling back to the wrong anchor.
    #[test]
    fn docs_sidecar_without_a_doc_store_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        touch(&ig.join(crate::graph::names::STEM), Duration::ZERO);
        touch(
            &ig.join("docs_embeddings.bin"),
            Duration::from_secs(2 * HOURS),
        );

        assert!(check_one_sidecar(dir.path(), "docs_embeddings.bin").is_none());
    }
}

#[cfg(test)]
mod watcher_verdict_tests {
    use super::*;
    use crate::daemon::read_protocol::{RoleState, StatusReport};

    fn report(leases: usize, idle: Option<u64>, grace: u64, busy: bool) -> StatusReport {
        StatusReport {
            pid: 42,
            build: "b".into(),
            leases,
            idle_secs: idle,
            grace_secs: grace,
            idle_check_secs: 60,
            work_in_flight: busy,
            code: RoleState::Running,
            docs: RoleState::NotOwned,
            degraded: Vec::new(),
            judged: Vec::new(),
            lease_owners: Vec::new(),
        }
    }

    fn is_pass(r: &CheckResult) -> bool {
        matches!(r.status, CheckStatus::Pass)
    }

    #[test]
    fn watcher_verdicts_follow_202() {
        let log = Path::new("/p/.infigraph/daemon.log");
        let v = |r| watcher_verdict("w".into(), &r, log);
        let leased = v(report(2, None, 1800, false));
        assert!(
            is_pass(&leased) && leased.message.contains("2 clients leasing"),
            "{}",
            leased.message
        );
        let never = v(report(0, Some(99_999), 0, false));
        assert!(
            is_pass(&never) && never.message.contains("idle exit disabled"),
            "{}",
            never.message
        );
        let deferred = v(report(0, Some(99_999), 1800, true));
        assert!(
            is_pass(&deferred) && deferred.message.contains("deferred by in-flight work"),
            "{}",
            deferred.message
        );
        let waiting = v(report(0, Some(100), 1800, false));
        assert!(
            is_pass(&waiting) && waiting.message.contains("exits in ~1700s"),
            "{}",
            waiting.message
        );
        let overdue = v(report(0, Some(1800 + 60 + 5), 1800, false));
        assert!(
            !is_pass(&overdue) && overdue.message.contains("should have exited"),
            "{}",
            overdue.message
        );
    }
}

#[cfg(test)]
mod docs_check_tests {
    use super::*;
    use crate::settings_file::test_support::{PinnedHome, ENV_LOCK};

    fn check(enabled: Option<bool>, store: bool) -> CheckResult {
        let dir = tempfile::tempdir().unwrap();
        if let Some(on) = enabled {
            crate::docs_switch::set_docs_enabled(dir.path(), on).unwrap();
        }
        if store {
            let path = crate::docs_switch::docs_store_path(dir.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }
        check_one_project_docs(dir.path())
    }

    /// `HOME` is restored before the lock is released: a tuple drops its
    /// fields in order.
    fn isolated() -> (PinnedHome, std::sync::MutexGuard<'static, ()>) {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("INFIGRAPH_DOCS_ENABLED");
        (PinnedHome::empty(), guard)
    }

    #[test]
    fn docs_on_with_an_index_passes() {
        let _env = isolated();
        let r = check(Some(true), true);
        assert_eq!(r.status, CheckStatus::Pass, "{}", r.message);
        assert!(r.message.contains("enabled"), "{}", r.message);
    }

    #[test]
    fn docs_off_with_no_index_passes() {
        let _env = isolated();
        let r = check(None, false);
        assert_eq!(r.status, CheckStatus::Pass, "{}", r.message);
        assert!(r.message.contains("disabled"), "{}", r.message);
    }

    #[test]
    fn docs_on_without_an_index_warns_to_index() {
        let _env = isolated();
        let r = check(Some(true), false);
        assert_eq!(r.status, CheckStatus::Warn, "{}", r.message);
        assert!(r.remediation.unwrap().contains("index-docs"));
    }

    /// An index that predates the switch is kept on when its daemon next
    /// starts; until then doctor must not tell the user to delete it.
    #[test]
    fn an_index_that_predates_the_switch_is_not_advised_away() {
        let _env = isolated();
        let r = check(None, true);
        assert_eq!(r.status, CheckStatus::Pass, "{}", r.message);
        assert!(r.message.contains("predates"), "{}", r.message);
    }

    #[test]
    fn an_index_left_while_docs_are_off_warns_to_clean() {
        let _env = isolated();
        let r = check(Some(false), true);
        assert_eq!(r.status, CheckStatus::Warn, "{}", r.message);
        assert!(r.remediation.unwrap().contains("clean-docs"));
    }
}

#[cfg(test)]
mod last_run_check_tests {
    use super::*;
    use crate::last_run::{self, Kind, RunRecord, Tally};

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        dir
    }

    #[test]
    fn a_project_with_no_records_passes_once() {
        let dir = project();
        let results = check_one_project_last_runs(dir.path());
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].status, CheckStatus::Pass);
        assert_eq!(results[0].category, LAST_RUNS_CATEGORY);
    }

    #[test]
    fn a_clean_last_run_passes() {
        let dir = project();
        last_run::record(
            &dir.path().join(".infigraph"),
            Kind::Index,
            RunRecord::new(true, "indexed 2 file(s)", Tally::default()),
        );
        let results = check_one_project_last_runs(dir.path());
        assert!(
            results.iter().all(|r| r.status == CheckStatus::Pass),
            "{results:?}"
        );
    }

    #[test]
    fn a_problem_is_a_warning_naming_the_kind_with_its_remedy() {
        let dir = project();
        let mut lost = Tally::default();
        lost.note(
            "scip-python produced no usable output",
            1,
            "produced an index with no documents",
        );
        last_run::record(
            &dir.path().join(".infigraph"),
            Kind::Scip,
            RunRecord::new(false, "enrichment incomplete", lost),
        );

        let results = check_one_project_last_runs(dir.path());

        let warning = results
            .iter()
            .find(|r| r.status == CheckStatus::Warn)
            .unwrap_or_else(|| panic!("no warning: {results:?}"));
        assert_eq!(warning.category, LAST_RUNS_CATEGORY);
        assert!(warning.name.ends_with("scip"), "{warning:?}");
        for part in ["SCIP enrichment", "no documents", "scip-python"] {
            assert!(warning.message.contains(part), "{part:?} in {warning:?}");
        }
        assert_eq!(warning.remediation.as_deref(), Some(Kind::Scip.remedy()));
    }
}

#[cfg(test)]
mod degraded_check_tests {
    use super::*;
    use crate::settings_file::test_support::{PinnedHome, ENV_LOCK};

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        std::fs::write(
            dir.path()
                .join(".infigraph")
                .join(crate::graph::names::STEM),
            b"graph",
        )
        .unwrap();
        dir
    }

    /// `embeddings.bin` and the clone bodies sidecar built beside it.
    fn embeddings(dir: &Path, older_by: std::time::Duration) {
        for name in ["embeddings.bin", crate::clone_detect::bodies::BODIES_FILE] {
            let path = dir.join(".infigraph").join(name);
            std::fs::write(&path, 10u32.to_le_bytes()).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(std::time::SystemTime::now() - older_by)
                .unwrap();
        }
    }

    #[test]
    fn each_degraded_mode_is_a_warning_with_its_remedy() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = PinnedHome::empty();
        let dir = project();
        let results = check_one_project_degraded(dir.path());
        let missing = results
            .iter()
            .find(|r| r.name.ends_with("embeddings-missing"))
            .unwrap_or_else(|| panic!("no embeddings-missing check: {results:?}"));
        assert_eq!(missing.category, DEGRADED_CATEGORY);
        assert_eq!(missing.status, CheckStatus::Warn);
        let mode = crate::degraded::DegradedMode::EmbeddingsMissing;
        assert_eq!(missing.message, mode.message());
        assert_eq!(missing.remediation.as_deref(), Some(mode.remedy()));
    }

    #[test]
    fn a_project_with_nothing_degraded_passes_once() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = PinnedHome::empty();
        let dir = project();
        embeddings(dir.path(), std::time::Duration::ZERO);
        let results = check_one_project_degraded(dir.path());
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].status, CheckStatus::Pass);
    }

    /// File-time staleness is the sidecars category's finding, by the same
    /// `sidecar_lag`; reporting it here too would say one thing twice.
    #[test]
    fn file_time_staleness_is_left_to_the_sidecars_category() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = PinnedHome::empty();
        let dir = project();
        embeddings(dir.path(), std::time::Duration::from_secs(3 * 3600));
        assert_eq!(
            check_one_sidecar(dir.path(), "embeddings.bin")
                .unwrap()
                .status,
            CheckStatus::Warn
        );
        let results = check_one_project_degraded(dir.path());
        assert!(
            results.iter().all(|r| r.status == CheckStatus::Pass),
            "{results:?}"
        );
    }
}
