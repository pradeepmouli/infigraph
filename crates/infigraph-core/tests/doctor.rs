use std::collections::HashMap;
use std::path::PathBuf;

use infigraph_core::doctor::{
    check_disk, check_global_claude_md, check_growth_breaker, check_locks,
    check_one_project_instruction_blocks, check_registry, check_scip_staleness, check_sidecars,
    check_toolchain, check_wal_integrity, check_watchers, check_worktrees, find_repo_entry,
    format_report, projects_in_scope, run_doctor, CheckResult, CheckStatus, DoctorContext,
    DoctorReport, DoctorScope, ReportStyle,
};
// Only the Linux/macOS-gated tests below use these -- `check_graph_holders`
// inspects /proc or lsof, neither of which exists on Windows.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use infigraph_core::doctor::check_graph_holders;
use infigraph_core::graph::{GraphStore, Scope};
use infigraph_core::lockfile::LockInfo;
use infigraph_core::multi::{Registry, RepoEntry};

fn repo_entry(name: &str, path: &str) -> RepoEntry {
    RepoEntry {
        name: name.to_string(),
        path: PathBuf::from(path),
        languages: vec!["rust".to_string()],
        symbol_count: 100,
        module_count: 10,
        last_indexed_commit: None,
    }
}

fn ctx_for(scope: DoctorScope, registry: Registry) -> DoctorContext {
    DoctorContext {
        registry,
        scope,
        installed_build_hash: "testhash".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    }
}

/// #135: `installed_build_hash` must describe the binary on disk, not the
/// process running doctor -- an `infigraph-mcp` started before an install
/// used to report its own (stale) hash as "installed", inverting every
/// stale-build warning. Uses #134's test hatch to stand in for the
/// `print-build-hash` subprocess.
#[test]
fn installed_build_hash_comes_from_the_installed_binary_not_the_judge() {
    let dir = tempfile::TempDir::new().unwrap();
    let override_path = dir.path().join("build-hash.txt");
    std::fs::write(&override_path, "on-disk-hash\n").unwrap();
    std::env::set_var("INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE", &override_path);

    let ctx = infigraph_core::doctor::assemble_context(DoctorScope::Global);

    std::env::remove_var("INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE");
    assert_eq!(
        ctx.installed_build_hash, "on-disk-hash",
        "must come from the installed binary, not crate::build_hash()"
    );
    assert_ne!(ctx.installed_build_hash, infigraph_core::build_hash());
}

#[test]
fn find_repo_entry_matches_canonicalized_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();

    let mut repos = HashMap::new();
    repos.insert(
        "myproj".to_string(),
        repo_entry("myproj", project.to_str().unwrap()),
    );
    let registry = Registry {
        repos,
        groups: HashMap::new(),
    };

    let found = find_repo_entry(&registry, &project);
    assert!(
        found.is_some(),
        "must find the entry by canonicalized path match"
    );
    assert_eq!(found.unwrap().name, "myproj");
}

#[test]
fn find_repo_entry_returns_none_for_unregistered_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };

    assert!(find_repo_entry(&registry, &project).is_none());
}

#[test]
fn check_registry_project_scope_passes_when_registered() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();

    let mut repos = HashMap::new();
    repos.insert(
        "myproj".to_string(),
        repo_entry("myproj", project.to_str().unwrap()),
    );
    let registry = Registry {
        repos,
        groups: HashMap::new(),
    };
    let ctx = ctx_for(DoctorScope::Project(project.clone()), registry);

    let results = check_registry(&ctx);
    let registration = results
        .iter()
        .find(|r| r.name.contains("registration"))
        .expect("must produce a registration check result");
    assert_eq!(registration.status, CheckStatus::Pass);
}

#[test]
fn check_registry_project_scope_fails_when_unregistered() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    // An `.infigraph` holding a graph, with no matching registry entry,
    // represents a genuinely orphaned/indexed-but-unregistered project. A dir
    // with no `.infigraph` at all was never indexed, and one holding only the
    // user's files (what `worktree clean` leaves) is not an index: both must
    // PASS instead -- see run_doctor_passes_registration_for_never_indexed_dir.
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    std::fs::write(
        project
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
        b"g",
    )
    .unwrap();
    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    let ctx = ctx_for(DoctorScope::Project(project.clone()), registry);

    let results = check_registry(&ctx);
    let registration = results
        .iter()
        .find(|r| r.name.contains("registration"))
        .expect("must produce a registration check result");
    assert_eq!(registration.status, CheckStatus::Fail);
    assert!(
        registration.remediation.is_some(),
        "a FAIL must carry remediation text"
    );
}

#[test]
fn check_registry_global_scope_without_scan_roots_reports_skipped() {
    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    let mut ctx = ctx_for(DoctorScope::Global, registry);
    ctx.scan_roots = Vec::new();

    let results = check_registry(&ctx);
    let discovery = results
        .iter()
        .find(|r| r.name.contains("unregistered-project discovery"))
        .expect("must produce a discovery check result even with no scan roots");
    assert_eq!(discovery.status, CheckStatus::Warn);
    assert!(
        discovery.message.to_lowercase().contains("skipped"),
        "must say explicitly it was skipped, not imply a clean scan: {}",
        discovery.message
    );
}

#[test]
fn check_registry_global_scope_with_scan_roots_finds_unregistered_project() {
    let dir = tempfile::TempDir::new().unwrap();
    let scan_root = dir.path().join("projects");
    let unregistered = scan_root.join("orphan-proj");
    std::fs::create_dir_all(unregistered.join(".infigraph")).unwrap();
    std::fs::write(
        unregistered
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
        b"g",
    )
    .unwrap();

    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    let mut ctx = ctx_for(DoctorScope::Global, registry);
    ctx.scan_roots = vec![scan_root];

    let results = check_registry(&ctx);
    let discovery = results
        .iter()
        .find(|r| r.name.contains("orphan-proj"))
        .expect("must find the unregistered project under the scan root");
    assert_eq!(discovery.status, CheckStatus::Fail);
}

#[test]
fn check_registry_warns_when_a_scan_root_is_unreadable() {
    // An unreadable scan root (typo'd path, unmounted, permission-denied)
    // must not be silently skipped and reported as a clean scan -- it must
    // downgrade to WARN and name the root(s) it could not read.
    let dir = tempfile::TempDir::new().unwrap();
    let good_root = dir.path().join("good-root");
    std::fs::create_dir_all(&good_root).unwrap();
    let bad_root = dir.path().join("does-not-exist");

    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    let mut ctx = ctx_for(DoctorScope::Global, registry);
    ctx.scan_roots = vec![good_root, bad_root.clone()];

    let results = check_registry(&ctx);
    let discovery = results
        .iter()
        .find(|r| r.name.contains("unregistered-project discovery"))
        .expect("must produce an unregistered-project discovery result");
    assert_eq!(discovery.status, CheckStatus::Warn);
    assert!(
        discovery.message.contains(bad_root.to_str().unwrap()),
        "message should name the unreadable root: {}",
        discovery.message
    );
}

#[test]
fn projects_in_scope_project_returns_single_path() {
    let project_path = PathBuf::from("/path/to/project");
    let registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    let ctx = DoctorContext {
        registry,
        scope: DoctorScope::Project(project_path.clone()),
        installed_build_hash: "testhash".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    };

    let paths = projects_in_scope(&ctx);
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0], project_path);
}

#[test]
fn projects_in_scope_global_returns_all_registered_repos() {
    let dir = tempfile::TempDir::new().unwrap();
    let proj1 = dir.path().join("proj1");
    let proj2 = dir.path().join("proj2");
    std::fs::create_dir_all(&proj1).unwrap();
    std::fs::create_dir_all(&proj2).unwrap();

    let mut repos = HashMap::new();
    repos.insert(
        "proj1".to_string(),
        repo_entry("proj1", proj1.to_str().unwrap()),
    );
    repos.insert(
        "proj2".to_string(),
        repo_entry("proj2", proj2.to_str().unwrap()),
    );

    let registry = Registry {
        repos,
        groups: HashMap::new(),
    };
    let ctx = DoctorContext {
        registry,
        scope: DoctorScope::Global,
        installed_build_hash: "testhash".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    };

    let paths = projects_in_scope(&ctx);
    assert_eq!(paths.len(), 2);
    assert!(paths.contains(&proj1));
    assert!(paths.contains(&proj2));
}

fn write_lock_file(path: &std::path::Path, info: &LockInfo) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string(info).unwrap()).unwrap();
}

#[test]
fn check_locks_passes_for_live_holder_matching_build_hash() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let lock_path = project
        .join(".infigraph")
        .join(infigraph_core::graph::names::LOCK);
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(), // our own PID -- guaranteed alive
            role: "graph-write".to_string(),
            build_hash: "matching-hash".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );
    let registry = infigraph_core::multi::Registry::default();
    let ctx = DoctorContext {
        registry,
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "matching-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let graph_lock = results
        .iter()
        .find(|r| r.name.contains(infigraph_core::graph::names::LOCK))
        .expect("must check graph.lock");
    assert_eq!(graph_lock.status, CheckStatus::Pass);
}

#[test]
fn check_locks_warns_on_build_hash_mismatch() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let lock_path = project
        .join(".infigraph")
        .join(infigraph_core::graph::names::LOCK);
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "graph-write".to_string(),
            build_hash: "old-hash".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "new-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let graph_lock = results
        .iter()
        .find(|r| r.name.contains(infigraph_core::graph::names::LOCK))
        .expect("must check graph.lock");
    assert_eq!(graph_lock.status, CheckStatus::Warn);
    assert!(
        graph_lock.message.contains("build"),
        "message should mention build hash mismatch: {}",
        graph_lock.message
    );
}

/// A stale-build `watch.lock` holder must point at the exact command that
/// clears it, not just prose telling the reader to "restart it" -- doctor's
/// standing convention is every warning/failure names the tool to run.
#[test]
fn check_locks_stale_watch_lock_remediation_names_watch_stop() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "cli-watch".to_string(),
            build_hash: "old-hash".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "new-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let watch_lock = results
        .iter()
        .find(|r| r.name.contains("watch.lock"))
        .expect("must check watch.lock");
    let remediation = watch_lock
        .remediation
        .as_deref()
        .expect("a Warn result must carry remediation text");
    assert!(
        remediation.contains("infigraph watch-stop"),
        "remediation should name the exact command to run: {remediation}"
    );
}

/// `graph.lock` held by the watch daemon's own connection (role contains
/// "watch") gets the same exact-command treatment as `watch.lock` itself.
#[test]
fn check_locks_stale_graph_lock_held_by_watch_role_names_watch_stop() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let lock_path = project
        .join(".infigraph")
        .join(infigraph_core::graph::names::LOCK);
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "watch-daemon-probe".to_string(),
            build_hash: "old-hash".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "new-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let graph_lock = results
        .iter()
        .find(|r| r.name.contains(infigraph_core::graph::names::LOCK))
        .expect("must check graph.lock");
    let remediation = graph_lock
        .remediation
        .as_deref()
        .expect("a Warn result must carry remediation text");
    assert!(
        remediation.contains("infigraph watch-stop"),
        "remediation should name the exact command to run: {remediation}"
    );
}

/// `graph.lock` held by a non-watch, non-persistent operation (e.g. a plain
/// write) gets a different exact command -- `infigraph kill`, not
/// `watch-stop`, since there's no watcher to stop.
#[test]
fn check_locks_stale_graph_lock_non_watch_role_names_kill() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    let lock_path = project
        .join(".infigraph")
        .join(infigraph_core::graph::names::LOCK);
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "graph-write".to_string(),
            build_hash: "old-hash".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "new-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let graph_lock = results
        .iter()
        .find(|r| r.name.contains(infigraph_core::graph::names::LOCK))
        .expect("must check graph.lock");
    let remediation = graph_lock
        .remediation
        .as_deref()
        .expect("a Warn result must carry remediation text");
    assert!(
        remediation.contains("infigraph kill"),
        "remediation should name the exact command to run: {remediation}"
    );
}

#[test]
fn check_locks_passes_on_cleanly_released_zero_byte_lock() {
    // `LockFile::Drop` truncates the payload to zero bytes on a clean
    // release specifically so readers never see a stale identity -- a
    // zero-byte lock is the normal healthy post-release state, not a
    // problem, so this must PASS rather than WARN.
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");
    std::fs::write(&lock_path, b"").unwrap(); // zero-byte, no holder payload

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let watch_lock = results
        .iter()
        .find(|r| r.name.contains("watch.lock"))
        .expect("must check watch.lock even when zero-byte");
    assert_eq!(watch_lock.status, CheckStatus::Pass);
}

#[test]
fn check_locks_warns_on_genuinely_unparseable_lock() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");
    // Non-empty but not valid LockInfo JSON -- genuinely corrupt, not a
    // clean release.
    std::fs::write(&lock_path, b"not valid json garbage").unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let watch_lock = results
        .iter()
        .find(|r| r.name.contains("watch.lock"))
        .expect("must check watch.lock even when unparseable");
    assert_eq!(watch_lock.status, CheckStatus::Warn);
}

#[test]
fn check_locks_passes_when_lock_file_absent() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    // no .infigraph dir at all -- absent lock is not itself a problem

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_locks(&ctx);
    let graph_lock = results
        .iter()
        .find(|r| r.name.contains(infigraph_core::graph::names::LOCK))
        .expect("must still report a result for an absent lock file");
    assert_eq!(graph_lock.status, CheckStatus::Pass);
}

#[test]
fn check_watchers_warns_when_heartbeat_stale_but_pid_alive() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_lock_file(
        &lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "cli-watch".to_string(),
            build_hash: "any-hash".to_string(),
            acquired_at: now - 500,
            last_heartbeat: now - 400, // >300s stale, and distinct from acquired_at
            holder_started_at: 0,
        },
    );

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_watchers(&ctx);
    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must produce a watcher liveness result");
    assert_eq!(watcher.status, CheckStatus::Warn);
    assert!(
        watcher.message.contains("stale"),
        "message should mention stale heartbeat: {}",
        watcher.message
    );
}

#[test]
fn check_watchers_passes_when_no_watch_lock_present() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_watchers(&ctx);
    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must still produce a result when no watcher is running");
    assert_eq!(watcher.status, CheckStatus::Pass);
}

#[test]
fn check_watchers_passes_on_cleanly_released_zero_byte_lock() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");
    std::fs::write(&lock_path, b"").unwrap(); // zero-byte, no holder payload

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_watchers(&ctx);
    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must check watch.lock even when zero-byte");
    assert_eq!(watcher.status, CheckStatus::Pass);
}

#[test]
fn check_watchers_warns_on_genuinely_unparseable_lock() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let lock_path = project.join(".infigraph").join("watch.lock");
    // Non-empty but not valid LockInfo JSON -- genuinely corrupt, not a
    // clean release.
    std::fs::write(&lock_path, b"not valid json garbage").unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };

    let results = check_watchers(&ctx);
    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must check watch.lock even when unparseable");
    assert_eq!(watcher.status, CheckStatus::Warn);
}

#[test]
fn check_disk_fails_below_2gb() {
    // Isolate HOME even though this test asserts nothing about the audit
    // trail: `check_disk` WRITES one below the warn floor. Without this the
    // entry goes to the developer's real ~/.infigraph/logs/audit.log, and --
    // because HOME is process-global -- into whichever sibling test happens
    // to be holding an override at the time. That is precisely how
    // `check_disk_above_warn_floor_writes_no_audit_log_entry` failed on
    // ubuntu CI: it found this test's "5120 MB free" entry in its own temp
    // HOME.
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeOverride::set(tmp.path());

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(1024 * 1024 * 1024), // 1GB
        scan_roots: Vec::new(),
    };
    let results = check_disk(&ctx);
    let free_space = results
        .iter()
        .find(|r| r.name.contains("free space"))
        .unwrap();
    assert_eq!(free_space.status, CheckStatus::Fail);
}

#[test]
fn check_disk_warns_below_10gb() {
    // Isolate HOME even though this test asserts nothing about the audit
    // trail: `check_disk` WRITES one below the warn floor. Without this the
    // entry goes to the developer's real ~/.infigraph/logs/audit.log, and --
    // because HOME is process-global -- into whichever sibling test happens
    // to be holding an override at the time. That is precisely how
    // `check_disk_above_warn_floor_writes_no_audit_log_entry` failed on
    // ubuntu CI: it found this test's "5120 MB free" entry in its own temp
    // HOME.
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeOverride::set(tmp.path());

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(5 * 1024 * 1024 * 1024), // 5GB
        scan_roots: Vec::new(),
    };
    let results = check_disk(&ctx);
    let free_space = results
        .iter()
        .find(|r| r.name.contains("free space"))
        .unwrap();
    assert_eq!(free_space.status, CheckStatus::Warn);
}

#[test]
fn check_disk_passes_above_10gb() {
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024), // 50GB
        scan_roots: Vec::new(),
    };
    let results = check_disk(&ctx);
    let free_space = results
        .iter()
        .find(|r| r.name.contains("free space"))
        .unwrap();
    assert_eq!(free_space.status, CheckStatus::Pass);
}

/// R3.1.4: a shrinking disk has already caused a real, undiagnosable MCP
/// process kill (an uncatchable SIGKILL logs nothing anywhere). `doctor`
/// only reports the *current* free-space number to whoever happens to run
/// it -- the audit trail is what lets a human later confirm a low reading
/// actually happened, well before the eventual kill. HOME-dependent (like
/// `audit.rs`'s own test), so this sets/restores it around the call.
#[test]
fn check_disk_below_warn_floor_writes_an_audit_log_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeOverride::set(tmp.path());

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(5 * 1024 * 1024 * 1024), // 5GB -- warn, not fail
        scan_roots: Vec::new(),
    };
    check_disk(&ctx);

    let content = std::fs::read_to_string(tmp.path().join(".infigraph/logs/audit.log")).unwrap();

    assert!(
        content.contains("role=disk") && content.contains("action=low-free-space"),
        "expected a disk audit entry, got: {content}"
    );
}

/// Companion to the warn-floor test above: a healthy disk must NOT spam
/// the audit trail -- only an actual low reading is worth a permanent
/// record.
#[test]
fn check_disk_above_warn_floor_writes_no_audit_log_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeOverride::set(tmp.path());

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024), // 50GB -- healthy
        scan_roots: Vec::new(),
    };
    check_disk(&ctx);

    // Assert about DISK entries specifically, not "the audit log is empty".
    //
    // `audit_log` is written by quarantine, recovery, instance registration
    // and snapshot as well as by `check_disk`, and its path is derived from
    // `HOME` -- which this test overrides. Any sibling test in this binary
    // that happens to write an audit entry while that override is live lands
    // in this temp file, and an "is the log empty?" assertion then fails over
    // an entry that has nothing to do with disk. That is exactly how this
    // test failed in CI. The claim it is actually making is narrower and is
    // what it now checks; the sibling above already matches on `role=disk`
    // the same way.
    let audit_path = tmp.path().join(".infigraph/logs/audit.log");
    let content = std::fs::read_to_string(&audit_path).unwrap_or_default();
    let disk_entries: Vec<&str> = content
        .lines()
        .filter(|l| l.contains("role=disk"))
        .collect();

    assert!(
        disk_entries.is_empty(),
        "a healthy disk reading must not write a disk audit entry, got: {disk_entries:?}"
    );
}

#[test]
fn check_sidecars_warns_when_embeddings_older_than_graph_by_over_an_hour() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();

    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);
    std::fs::write(&graph_path, b"graph-data").unwrap();
    let embeddings_path = infigraph_dir.join("embeddings.bin");
    std::fs::write(&embeddings_path, b"stale-embeddings").unwrap();

    // Back-date the embeddings file by 2 hours relative to the graph file.
    let graph_mtime = std::fs::metadata(&graph_path).unwrap().modified().unwrap();
    let stale_mtime = graph_mtime - std::time::Duration::from_secs(2 * 60 * 60);
    let stale_file = std::fs::File::open(&embeddings_path).unwrap();
    stale_file.set_modified(stale_mtime).unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "h".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };
    let results = check_sidecars(&ctx);
    let sidecar = results
        .iter()
        .find(|r| r.name.contains("embeddings.bin"))
        .unwrap();
    assert_eq!(sidecar.status, CheckStatus::Warn);
}

#[test]
fn check_toolchain_passes_and_reports_installed_version() {
    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Global,
        installed_build_hash: "abc123".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    };
    let results = check_toolchain(&ctx);
    let version = results.iter().find(|r| r.name.contains("version")).unwrap();
    assert_eq!(version.status, CheckStatus::Pass);
    assert!(version.message.contains("abc123"));
}

#[test]
fn check_disk_graph_size_uses_canonicalized_path_lookup() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();

    // The graph store is a *file* in the current layout, not a directory --
    // it must be a file here so the fix (path_size, which handles files) is
    // actually exercised; a directory would silently mask the bug it fixes.
    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);
    let graph_bytes = 3 * 1024 * 1024; // exact, non-zero expected size: 3 MB
    std::fs::write(&graph_path, vec![b'x'; graph_bytes]).unwrap();

    // Register the project under a path representation that differs
    // textually from the scope's path but resolves to the same location on
    // disk, so the lookup genuinely has to canonicalize rather than
    // succeeding on a trivial string equality match.
    let registry_path = project.join(".");
    let mut repos = HashMap::new();
    repos.insert(
        "myproj".to_string(),
        repo_entry("myproj", registry_path.to_str().unwrap()),
    );
    let registry = Registry {
        repos,
        groups: HashMap::new(),
    };

    let ctx = DoctorContext {
        registry,
        scope: DoctorScope::Project(project.clone()),
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    };

    let results = check_disk(&ctx);
    let graph_size = results
        .iter()
        .find(|r| r.name.contains("graph size"))
        .expect("must find graph size result for matched project");
    assert_eq!(graph_size.status, CheckStatus::Pass);
    assert!(
        graph_size.message.contains("3 MB"),
        "expected exact 3 MB size from the file-based graph store, got: {}",
        graph_size.message
    );
}

#[test]
fn run_doctor_aggregates_every_check_category() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    // A `.infigraph` directory with no matching registry entry represents a
    // genuinely orphaned/indexed-but-unregistered project (not a
    // never-indexed one -- see run_doctor_passes_registration_for_never_indexed_dir
    // for that case), so the registration check should still FAIL here.
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    std::fs::write(
        project
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
        b"g",
    )
    .unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project),
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    };

    let report = run_doctor(ctx);
    let categories: std::collections::HashSet<&str> =
        report.checks.iter().map(|c| c.category).collect();
    assert!(categories.contains("registry"));
    // registration check on an orphaned .infigraph dir must FAIL, making the
    // aggregate worst status FAIL -- proves run_doctor doesn't silently drop it
    assert_eq!(report.worst_status(), CheckStatus::Fail);
}

#[test]
fn run_doctor_passes_registration_for_never_indexed_dir() {
    // A bare directory with no `.infigraph` state at all was never indexed --
    // it's not "orphaned," so the registration check must PASS, not FAIL.
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();

    let ctx = DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project),
        installed_build_hash: "h".to_string(),
        disk_free_bytes: Some(50 * 1024 * 1024 * 1024),
        scan_roots: Vec::new(),
    };

    let report = run_doctor(ctx);
    let registration = report
        .checks
        .iter()
        .find(|c| c.name.contains("registration"))
        .expect("must produce a registration result");
    assert_eq!(registration.status, CheckStatus::Pass);
}

fn sample_report() -> DoctorReport {
    DoctorReport {
        scope: DoctorScope::Project(PathBuf::from("/tmp/x")),
        checks: vec![
            CheckResult {
                category: "disk",
                name: "disk: free space".to_string(),
                status: CheckStatus::Pass,
                message: "10 GB free".to_string(),
                remediation: None,
            },
            CheckResult {
                category: "locks",
                name: "/tmp/x: graph.lock".to_string(),
                status: CheckStatus::Warn,
                message: "stale".to_string(),
                remediation: Some("delete it".to_string()),
            },
            CheckResult {
                category: "registry",
                name: "registration".to_string(),
                status: CheckStatus::Fail,
                message: "not registered".to_string(),
                remediation: Some("run infigraph index".to_string()),
            },
        ],
    }
}

/// Plain output (MCP, pipes, NO_COLOR) is unchanged byte for byte: tools
/// and the MCP dispatch test match on it.
#[test]
fn plain_report_is_unchanged() {
    assert_eq!(
        format_report(&sample_report(), ReportStyle::Plain),
        "== disk ==\n[✓] disk: free space: 10 GB free\n\n\
         == locks ==\n[!] /tmp/x: graph.lock: stale\n  -> delete it\n\n\
         == registry ==\n[✗] registration: not registered\n  -> run infigraph index\n\n\
         1 PASS, 1 WARN, 1 FAIL\n"
    );
}

#[test]
fn color_report_uses_icons_tallies_and_styled_names() {
    let out = format_report(&sample_report(), ReportStyle::Color { verbose: true });
    // Section header: bold name and its tally.
    assert!(
        out.contains("\x1b[1m▌locks\x1b[0m  \x1b[33m⚠ 1\x1b[0m"),
        "{out}"
    );
    // Check line: colored icon, dimmed project path, bold check name.
    assert!(
        out.contains("  \x1b[33m⚠\x1b[0m \x1b[2m/tmp/x:\x1b[0m \x1b[1mgraph.lock\x1b[0m: stale"),
        "{out}"
    );
    assert!(
        out.contains("  \x1b[31m✖\x1b[0m \x1b[1mregistration\x1b[0m: not registered"),
        "{out}"
    );
    // Remediation.
    assert!(out.contains("    \x1b[36m↳ delete it\x1b[0m"), "{out}");
    // Summary with colored counts.
    assert!(
        out.contains(
            "\x1b[32m✔ 1 passed\x1b[0m · \x1b[33m⚠ 1 warning\x1b[0m · \x1b[31m✖ 1 failed\x1b[0m"
        ),
        "{out}"
    );
    // Verbose shows passing checks too.
    assert!(out.contains("10 GB free"), "{out}");
}

#[test]
fn color_report_collapses_all_passing_sections_unless_verbose() {
    let out = format_report(&sample_report(), ReportStyle::Color { verbose: false });
    assert!(
        out.contains("\x1b[1m▌disk\x1b[0m  \x1b[32m✔ 1 passed\x1b[0m"),
        "{out}"
    );
    assert!(
        !out.contains("10 GB free"),
        "an all-pass section collapses: {out}"
    );
    // Sections with anything to act on still list every check.
    assert!(
        out.contains("stale") && out.contains("not registered"),
        "{out}"
    );
}

/// Serializes tests that mutate a process-global environment variable --
/// `INFIGRAPH_REGISTRY_INSTANCES_DIR` and `HOME` -- mirroring the `ENV_LOCK`
/// convention used by other integration test binaries in this workspace
/// (e.g. `startup_watch.rs`); not reusable across files, since each
/// `tests/*.rs` compiles to its own crate.
///
/// Poison-tolerant: one test panicking while holding this must not convert
/// every later test in the binary into a second, misleading failure.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `HOME` at `path` for as long as it is held, restoring the previous
/// value on drop, and holds [`ENV_LOCK`] for that whole window.
///
/// Both parts are load-bearing. `HOME` is process-global, so two tests
/// overriding it concurrently both write their audit log under whichever
/// value won: one then reads a path that was never created ("No such file
/// or directory"), and the other finds an audit entry it never asked for
/// and fails accusing a healthy disk of writing one. Those are precisely
/// the two `check_disk_*` audit tests, which between them failed on macOS
/// in four of five consecutive CI runs.
///
/// Restoring on *drop* rather than at the end of the test body matters
/// just as much: the previous code restored only after its assertions, so
/// the first failure left `HOME` pointing into a deleted tempdir for every
/// later test in this binary -- turning one real failure into a cascade.
struct HomeOverride {
    previous: Option<std::ffi::OsString>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl HomeOverride {
    fn set(path: &std::path::Path) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", path);
        Self {
            previous,
            _guard: guard,
        }
    }
}

impl Drop for HomeOverride {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
    }
}

fn write_alive_watch_lock(lock_path: &std::path::Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_lock_file(
        lock_path,
        &LockInfo {
            pid: std::process::id(),
            role: "cli-watch".to_string(),
            build_hash: "any-hash".to_string(),
            acquired_at: now - 10,
            last_heartbeat: now, // fresh, and distinct from acquired_at
            holder_started_at: 0,
        },
    );
}

/// #202: a lock payload naming a live PID, with no daemon answering on the
/// project's socket, is a warning -- judged by asking the daemon, not the MCP
/// instance registry -- and it points at daemon.log (R3.1.4g/#115).
#[test]
fn check_watchers_warns_when_a_live_holder_answers_no_status_query() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    write_alive_watch_lock(&project.join(".infigraph").join("watch.lock"));

    let ctx = ctx_for(DoctorScope::Project(project.clone()), Registry::default());
    let results = check_watchers(&ctx);

    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must produce a watcher liveness result");
    assert_eq!(watcher.status, CheckStatus::Warn);
    assert!(
        watcher
            .message
            .contains("no daemon holds the lock or listens"),
        "{}",
        watcher.message
    );
    assert!(
        watcher.message.contains("daemon.log"),
        "message should point at the daemon.log path: {}",
        watcher.message
    );
}

/// The counterpart: a daemon answering on the project's socket with a client
/// leasing it passes, and says so (#202).
#[test]
fn check_watchers_passes_for_a_daemon_with_a_client_leasing() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    write_alive_watch_lock(&project.join(".infigraph").join("watch.lock"));

    let liveness = std::sync::Arc::new(infigraph_core::daemon::liveness::Liveness::new());
    liveness.lease_opened();
    let (port, _rx) = infigraph_core::daemon::coordinator_port::CoordinatorPort::new(1800, 60);
    let svc = infigraph_core::daemon::read_service::ReadService::start_serving(
        &project,
        std::sync::Arc::new(|| None),
        None,
        2,
        liveness,
        Some(port),
    )
    .unwrap();

    let ctx = ctx_for(DoctorScope::Project(project.clone()), Registry::default());
    let results = check_watchers(&ctx);
    svc.shutdown();

    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must produce a watcher liveness result");
    assert_eq!(watcher.status, CheckStatus::Pass, "{}", watcher.message);
    assert!(
        watcher.message.contains("1 clients leasing"),
        "{}",
        watcher.message
    );
}

#[test]
fn check_worktrees_warns_on_teardown_candidate() {
    let main = tempfile::TempDir::new().unwrap();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(main.path())
            .status()
            .unwrap()
            .success());
    };
    git(&["init"]);
    git(&["config", "user.email", "t@t.com"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(main.path().join("a.py"), "x = 1\n").unwrap();
    git(&["add", "a.py"]);
    git(&["commit", "-m", "init"]);

    let parent = tempfile::TempDir::new().unwrap();
    let wt_path = parent.path().join("wt1");
    assert!(std::process::Command::new("git")
        .args(["worktree", "add", "-b", "gone", wt_path.to_str().unwrap()])
        .current_dir(main.path())
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args(["worktree", "remove", "--force", wt_path.to_str().unwrap()])
        .current_dir(main.path())
        .status()
        .unwrap()
        .success());

    let mut registry = Registry {
        repos: HashMap::new(),
        groups: HashMap::new(),
    };
    registry.repos.insert(
        "main-repo".to_string(),
        repo_entry("main-repo", main.path().to_str().unwrap()),
    );
    registry.repos.insert(
        "wt1".to_string(),
        repo_entry("wt1", wt_path.to_str().unwrap()),
    );

    let ctx = ctx_for(DoctorScope::Project(main.path().to_path_buf()), registry);
    let results = check_worktrees(&ctx);

    let teardown_warning = results
        .iter()
        .find(|r| r.name.contains("wt1"))
        .expect("must flag the removed-but-registered worktree");
    assert_eq!(teardown_warning.status, CheckStatus::Warn);
    assert!(teardown_warning
        .remediation
        .as_ref()
        .unwrap()
        .contains("infigraph worktree teardown"));
}

fn project_with_graph(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let project = dir.join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let graph_path = infigraph_dir.join(infigraph_core::graph::names::STEM);
    (project, graph_path)
}

#[test]
fn check_scip_staleness_warns_when_scip_generation_behind_ast_generation() {
    let dir = tempfile::TempDir::new().unwrap();
    let (project, graph_path) = project_with_graph(dir.path());

    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        // ast_generation=3, scip_generation=1 -- 2 generations behind.
    }

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_scip_staleness(&ctx);
    let check = results
        .iter()
        .find(|r| r.name.contains("SCIP enrichment"))
        .expect("a check must be reported once SCIP has run at least once");
    assert_eq!(check.status, CheckStatus::Warn);
    assert!(
        check.message.contains("2 AST generations behind"),
        "message: {}",
        check.message
    );
}

/// A graph whose only language is disabled is not enriched, so a SCIP
/// generation behind the AST's is expected, not a warning.
#[test]
fn check_scip_staleness_does_not_warn_when_every_language_is_disabled() {
    let dir = tempfile::TempDir::new().unwrap();
    let (project, graph_path) = project_with_graph(dir.path());
    std::fs::write(
        project.join(".infigraph/config.toml"),
        "[scip]\ndisable = [\"python\"]\n",
    )
    .unwrap();

    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        conn.query(
            "CREATE (:Module {vkey: 'v0:a.py', id: 'a.py', name: 'a', file: 'a.py', language: 'python', content_hash: 'x'})",
        )
        .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
    }

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_scip_staleness(&ctx);
    let check = results
        .iter()
        .find(|r| r.name.contains("SCIP enrichment"))
        .expect("the check is still reported");
    assert_eq!(check.status, CheckStatus::Pass, "{}", check.message);
    assert!(check.message.contains("not compared"), "{}", check.message);
}

/// A graph two generations behind with one Rust file, and the ledger
/// `rust-analyzer` left for it (`recorded_hash` is that file's content then).
fn scip_check_with_a_ledger_for(recorded_hash: &str) -> infigraph_core::doctor::CheckResult {
    use infigraph_core::scip::freshness::{input_digests, ScipInput};
    let dir = tempfile::TempDir::new().unwrap();
    let (project, graph_path) = project_with_graph(dir.path());
    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        conn.query(
            "CREATE (:Module {vkey: 'v0:a.rs', id: 'a.rs', name: 'a', file: 'a.rs', language: 'rust', content_hash: 'x'})",
        )
        .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
    }
    let digests = input_digests(&[ScipInput {
        file: "a.rs".to_string(),
        language: "rust".to_string(),
        content_hash: recorded_hash.to_string(),
        enriched: 0,
    }]);
    infigraph_core::scip::record_scip_import_with_digest(
        &project.join(".infigraph"),
        "rust-analyzer",
        42,
        1,
        digests.get("rust-analyzer").map(String::as_str),
    );
    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    check_scip_staleness(&ctx)
        .into_iter()
        .find(|r| r.name.contains("SCIP enrichment"))
        .expect("the check is reported")
}

/// `doctor` and the daemon's trigger ask one question (`scip::freshness`):
/// generations alone are not staleness.
#[test]
fn check_scip_staleness_passes_when_no_indexers_files_changed() {
    let check = scip_check_with_a_ledger_for("x");
    assert_eq!(check.status, CheckStatus::Pass, "{}", check.message);
    assert!(check.message.contains("no indexer"), "{}", check.message);
}

#[test]
fn check_scip_staleness_names_the_language_whose_files_changed() {
    let check = scip_check_with_a_ledger_for("older");
    assert_eq!(check.status, CheckStatus::Warn, "{}", check.message);
    assert!(
        check.message.contains("2 AST generations behind"),
        "{}",
        check.message
    );
    assert!(check.message.contains("rust"), "{}", check.message);
}

#[test]
fn check_scip_staleness_passes_when_caught_up() {
    let dir = tempfile::TempDir::new().unwrap();
    let (project, graph_path) = project_with_graph(dir.path());

    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
            .unwrap();
        // ast_generation=1, scip_generation=1 -- fully caught up.
    }

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_scip_staleness(&ctx);
    let check = results
        .iter()
        .find(|r| r.name.contains("SCIP enrichment"))
        .unwrap();
    assert_eq!(check.status, CheckStatus::Pass);
}

#[test]
fn check_scip_staleness_is_silent_when_scip_has_never_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let (project, graph_path) = project_with_graph(dir.path());

    {
        let store = GraphStore::open(&graph_path).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        // ast_generation=2, scip_generation=0 -- SCIP has never run, which
        // is "not yet judged," not "stale" -- must not warn (e.g. a
        // language with no applicable SCIP indexer would warn on every
        // single doctor run otherwise).
    }

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_scip_staleness(&ctx);
    assert!(
        results.is_empty(),
        "a project that has never run SCIP enrichment must not be reported at all: {results:?}"
    );
}

#[test]
fn check_scip_staleness_is_silent_when_no_graph_exists() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_scip_staleness(&ctx);
    assert!(results.is_empty());
}

/// Regression test: the exact real-world incident this check exists for --
/// a process holding `graph.lock` gets killed (via `infigraph kill`, `gc`'s
/// orphaned-daemon sweep, or a bare `kill -9` outside infigraph entirely)
/// mid-write, leaving an unreplayed WAL behind. `doctor` must surface this
/// proactively rather than waiting for the next unrelated command to hit
/// `GraphStore::open`'s own refusal (github.com/pradeepmouli/infigraph#92).
#[test]
fn check_wal_integrity_warns_on_a_wal_left_by_a_dead_holder() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    std::fs::write(
        infigraph_dir.join(infigraph_core::graph::names::sibling(".wal")),
        b"wal",
    )
    .unwrap();

    const DEAD_PID: u32 = 999_999;
    write_lock_file(
        &infigraph_dir.join(infigraph_core::graph::names::LOCK),
        &LockInfo {
            pid: DEAD_PID,
            role: "graph-write".to_string(),
            build_hash: "some-build".to_string(),
            acquired_at: 1000,
            last_heartbeat: 1000,
            holder_started_at: 0,
        },
    );

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_wal_integrity(&ctx);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, CheckStatus::Warn);
    assert!(
        results[0].message.contains(&DEAD_PID.to_string()),
        "message should name the dead holder: {}",
        results[0].message
    );
    assert!(
        results[0]
            .remediation
            .as_deref()
            .unwrap_or("")
            .contains("infigraph rebuild"),
        "remediation should say how to recover: {:?}",
        results[0].remediation
    );
}

#[test]
fn check_wal_integrity_passes_with_no_wal() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();

    let ctx = ctx_for(DoctorScope::Project(project), Registry::default());
    let results = check_wal_integrity(&ctx);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, CheckStatus::Pass);
}

/// R3.1.4e (#100 second incident): running doctor must never mutate the
/// state it's inspecting -- no check may spawn a watcher, acquire a lock,
/// or otherwise act as a side effect of diagnosing. A real, fully-indexed
/// project (so every check family -- sidecars, SCIP staleness, WAL
/// integrity, disk, locks -- has real data to look at, not just an empty
/// directory) with no watcher ever started must still show no watch.lock
/// after a full doctor run.
#[test]
fn doctor_never_creates_a_watch_lock_as_a_side_effect() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.py"), "def a():\n    pass\n").unwrap();

    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut prism = infigraph_core::CodeIndex::open(&project, registry).unwrap();
    prism.init().unwrap();
    prism.index().unwrap();
    drop(prism);

    let watch_lock = project.join(".infigraph").join("watch.lock");
    assert!(!watch_lock.exists(), "must not exist before doctor runs");

    let ctx = ctx_for(DoctorScope::Project(project.clone()), Registry::default());
    let _report = run_doctor(ctx);

    assert!(
        !watch_lock.exists(),
        "running doctor must never spawn a watcher as a side effect"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn project_ctx(project: &std::path::Path) -> DoctorContext {
    DoctorContext {
        registry: infigraph_core::multi::Registry::default(),
        scope: DoctorScope::Project(project.to_path_buf()),
        installed_build_hash: "any-hash".to_string(),
        disk_free_bytes: None,
        scan_roots: Vec::new(),
    }
}

/// sittir, Aug 2026: a daemon kept a quarantined `graph.corrupt.<ts>` open
/// for a day (7,600 fds, 78 MB unreclaimable) and `doctor` rated it
/// healthy. Hold such a file open from this process and expect a WARN
/// naming our pid.
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_graph_holders_warns_when_a_quarantined_graph_is_still_held_open() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    let quarantined =
        infigraph_dir.join(infigraph_core::graph::names::sibling(".corrupt.1787856394"));
    std::fs::write(&quarantined, vec![0u8; 4096]).unwrap();
    let _held = std::fs::File::open(&quarantined).unwrap();

    let results = check_graph_holders(&project_ctx(&project));
    let hit = results
        .iter()
        .find(|r| {
            r.name
                .ends_with(infigraph_core::graph::names::sibling(".corrupt.1787856394").as_str())
        })
        .expect("must report the held quarantined file");
    assert_eq!(hit.status, CheckStatus::Warn);
    assert!(
        hit.message.contains(&format!("PID {}", std::process::id())),
        "must name the holding pid: {}",
        hit.message
    );
    assert!(
        hit.remediation
            .as_deref()
            .unwrap_or("")
            .contains("infigraph kill"),
        "remediation should point at `infigraph kill`: {:?}",
        hit.remediation
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_graph_holders_is_quiet_for_an_unheld_quarantined_graph() {
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let infigraph_dir = project.join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    std::fs::write(
        infigraph_dir.join(infigraph_core::graph::names::sibling(".corrupt.1787856394")),
        b"x",
    )
    .unwrap();

    let results = check_graph_holders(&project_ctx(&project));
    assert!(
        results.iter().all(|r| r.status == CheckStatus::Pass),
        "an unheld quarantined file is not a finding: {results:?}"
    );
}

/// Re-exec target: hold the graph at `HOLD_GRAPH_PATH` open until killed.
/// (fcntl locks are per-process, so a holder in *this* process would not
/// register as a conflict -- the doctor check needs a second process.)
#[test]
#[cfg(unix)]
fn hold_graph_helper() {
    let Ok(p) = std::env::var("HOLD_GRAPH_PATH") else {
        return;
    };
    let _held = GraphStore::open(std::path::Path::new(&p)).expect("holder open");
    std::thread::sleep(std::time::Duration::from_secs(60));
}

#[test]
#[cfg(unix)]
fn check_graph_holders_passes_for_a_free_live_graph_and_names_a_held_one() {
    use infigraph_core::graph::lock_probe::{probe_graph_lock, LockProbe, ProbeFor};

    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    let graph = project
        .join(".infigraph")
        .join(infigraph_core::graph::names::STEM);
    drop(GraphStore::open(&graph).unwrap());

    let free = check_graph_holders(&project_ctx(&project));
    let lock = free
        .iter()
        .find(|r| r.name.ends_with("graph lock"))
        .expect("must report the live graph's lock state");
    assert_eq!(lock.status, CheckStatus::Pass);
    assert!(lock.message.contains("not held"), "{}", lock.message);

    // Held by a second process that is not an infigraph binary (this test
    // binary): a finding, naming the pid.
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["hold_graph_helper", "--exact", "--nocapture"])
        .env("HOLD_GRAPH_PATH", &graph)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while probe_graph_lock(&graph, ProbeFor::Write) == LockProbe::Free {
        assert!(
            std::time::Instant::now() < deadline,
            "holder never took the lock"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let held = check_graph_holders(&project_ctx(&project));
    let _ = holder.kill();
    let _ = holder.wait();

    let lock = held
        .iter()
        .find(|r| r.name.ends_with("graph lock"))
        .unwrap();
    assert!(
        lock.message.contains(&format!("PID {}", holder.id())),
        "must name the holder: {}",
        lock.message
    );
    assert_eq!(
        lock.status,
        CheckStatus::Warn,
        "a non-infigraph holder is a finding: {}",
        lock.message
    );
}

// ---------- Growth breaker (#153) ----------

/// #153 defect 2: when the runaway-growth breaker latches, every write is
/// refused, so indexing stops completely. The only trace was a line in
/// `.infigraph/daemon.log`, which nobody reads -- the tool wedged silently
/// for hours. `doctor` is where a user goes when something feels wrong, so
/// a latched breaker has to be a FAIL there, not an absent check.
#[test]
fn doctor_fails_when_the_growth_breaker_is_latched() {
    let dir = tempfile::TempDir::new().unwrap();
    let ig = dir.path().join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    // The ratio guard proper, not its `growth_min_bytes` floor.
    std::fs::write(ig.join("config.toml"), "[graph]\ngrowth_min_bytes = 0\n").unwrap();
    std::fs::write(
        ig.join(infigraph_core::graph::names::STEM),
        vec![0u8; 20_000_000],
    )
    .unwrap();
    // Baseline 1MB against a 20MB graph: 20x, past the 10x default.
    std::fs::write(
        ig.join(infigraph_core::graph::names::HEALTH),
        r#"{"healthy_size_bytes": 1000000}"#,
    )
    .unwrap();

    let ctx = ctx_for(
        DoctorScope::Project(dir.path().to_path_buf()),
        Registry::default(),
    );
    let checks = check_growth_breaker(&ctx);

    let latched = checks
        .iter()
        .find(|c| c.status == CheckStatus::Fail)
        .expect("a latched growth breaker must be reported as FAIL");
    assert!(
        latched.message.contains("refusing"),
        "the check should say writes are being refused: {}",
        latched.message
    );
    assert!(
        latched
            .remediation
            .as_deref()
            .unwrap_or_default()
            .contains("infigraph rebuild"),
        "the remediation must name the rebuild: {:?}",
        latched.remediation
    );
}

/// The companion case: a graph comfortably under the cap must not be
/// reported as a problem.
#[test]
fn doctor_passes_when_the_graph_is_within_the_growth_cap() {
    let dir = tempfile::TempDir::new().unwrap();
    let ig = dir.path().join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    // The ratio guard proper, not its `growth_min_bytes` floor.
    std::fs::write(ig.join("config.toml"), "[graph]\ngrowth_min_bytes = 0\n").unwrap();
    std::fs::write(
        ig.join(infigraph_core::graph::names::STEM),
        vec![0u8; 3_000_000],
    )
    .unwrap();
    std::fs::write(
        ig.join(infigraph_core::graph::names::HEALTH),
        r#"{"healthy_size_bytes": 1000000}"#,
    )
    .unwrap();

    let ctx = ctx_for(
        DoctorScope::Project(dir.path().to_path_buf()),
        Registry::default(),
    );
    let checks = check_growth_breaker(&ctx);
    assert!(
        checks.iter().all(|c| c.status == CheckStatus::Pass),
        "3x growth is under the 10x cap: {checks:?}"
    );
}

/// #180 ask 5: with no baseline recorded, `check_graph_growth_ratio` returns
/// `Ok` because there is nothing to compare against. That is right for a write
/// path -- it should proceed. It was wrong for `doctor`, which mapped it onto a
/// PASS reading "graph is within the growth cap": a claim about the outcome of a
/// comparison that never ran. Only the absolute ceiling guards such a graph, so
/// the honest verdict is WARN -- and it must not be accompanied by a PASS, since
/// removing the false assurance is the entire point.
#[test]
fn doctor_warns_when_no_growth_baseline_is_recorded() {
    let dir = tempfile::TempDir::new().unwrap();
    let ig = dir.path().join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    // A real graph, deliberately with no `graph.health.json` beside it.
    std::fs::write(
        ig.join(infigraph_core::graph::names::STEM),
        vec![0u8; 3_000_000],
    )
    .unwrap();

    let ctx = ctx_for(
        DoctorScope::Project(dir.path().to_path_buf()),
        Registry::default(),
    );
    let checks = check_growth_breaker(&ctx);

    let warned = checks
        .iter()
        .find(|c| c.status == CheckStatus::Warn)
        .expect("a graph with no recorded baseline must WARN, not PASS");
    assert!(
        warned.message.contains("no growth baseline"),
        "the check must say why it cannot judge: {}",
        warned.message
    );
    assert!(
        !checks.iter().any(|c| c.status == CheckStatus::Pass),
        "it must not also report the graph as within the cap: {checks:?}"
    );
    assert!(
        warned
            .remediation
            .as_deref()
            .unwrap_or_default()
            .contains("restamp-baseline"),
        "the remediation should offer the explicit restamp: {:?}",
        warned.remediation
    );
}

/// #183: drift is measured against a graph, so a directory that was never
/// indexed is not this check's business -- it must stay silent rather than
/// report a missing baseline for something that has no graph at all.
#[test]
fn compaction_drift_is_not_reported_for_an_unindexed_project() {
    let dir = tempfile::tempdir().unwrap();
    assert!(infigraph_core::doctor::check_one_compaction_drift(dir.path()).is_none());
}

/// #165: a fault the project's daemon has latched fails the check with the
/// daemon's own error and the class's remedy; a project without one gets no
/// extra line.
#[test]
fn check_one_daemon_fault_reports_a_live_fault_and_nothing_otherwise() {
    use infigraph_core::daemon::fault::{record, FaultClass};
    let dir = tempfile::tempdir().unwrap();
    let infigraph_dir = dir.path().join(".infigraph");
    std::fs::create_dir_all(&infigraph_dir).unwrap();
    assert!(infigraph_core::doctor::check_one_daemon_fault(dir.path()).is_none());

    // This test process stands in for the daemon, so its record is live.
    record(
        &infigraph_dir,
        FaultClass::DiskFull,
        "No space left on device (os error 28)",
    );
    let result = infigraph_core::doctor::check_one_daemon_fault(dir.path())
        .expect("a live fault is reported");
    assert_eq!(result.status, infigraph_core::doctor::CheckStatus::Fail);
    assert!(
        result.message.contains("No space left on device"),
        "{}",
        result.message
    );
    assert!(
        result.remediation.unwrap().contains("infigraph rebuild"),
        "names the command that replaces a stuck daemon"
    );
}

/// Doctor asks every project's daemon at once: three daemons that never
/// answer cost about one status deadline, not three (#155 review).
#[test]
fn check_watchers_queries_daemons_in_parallel() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::TempDir::new().unwrap();
    let mut projects = Vec::new();
    let mut fakes = Vec::new();
    for i in 0..3 {
        let project = dir.path().join(format!("p{i}"));
        std::fs::create_dir_all(project.join(".infigraph")).unwrap();
        write_alive_watch_lock(&project.join(".infigraph").join("watch.lock"));
        let listener = infigraph_core::daemon::read_endpoint::ReadEndpoint::for_root(&project)
            .bind()
            .unwrap();
        // Accept and never answer: a wedged daemon.
        fakes.push(std::thread::spawn(move || {
            if let Ok(Some(s)) = listener.accept_timeout(std::time::Duration::from_secs(5)) {
                std::thread::sleep(std::time::Duration::from_secs(3));
                drop(s);
            }
        }));
        projects.push(project);
    }
    let mut registry = Registry::default();
    for p in &projects {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        registry.repos.insert(
            name.clone(),
            infigraph_core::multi::RepoEntry {
                name,
                path: p.clone(),
                languages: vec![],
                symbol_count: 0,
                module_count: 0,
                last_indexed_commit: None,
            },
        );
    }
    let ctx = ctx_for(DoctorScope::Global, registry);
    let started = std::time::Instant::now();
    let results = check_watchers(&ctx);
    let took = started.elapsed();
    assert_eq!(
        results
            .iter()
            .filter(|r| r.name.contains("watcher liveness") && r.status == CheckStatus::Warn)
            .count(),
        3,
        "{results:?}"
    );
    assert!(
        took < infigraph_core::daemon::control::STATUS_DEADLINE * 2,
        "three unresponsive daemons took {took:?}"
    );
}

/// #202 on a real daemon: `cli-watch` never updates its lock heartbeat
/// (`last_heartbeat == acquired_at`, R2.3.5), so a heartbeat check that ran
/// before the status query meant doctor never reached the lease verdict for
/// any real daemon. A daemon answering `Status` has proven itself alive.
#[test]
fn check_watchers_judges_a_never_heartbeating_daemon_by_its_status() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::TempDir::new().unwrap();
    let project = dir.path().join("myproj");
    std::fs::create_dir_all(project.join(".infigraph")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_lock_file(
        &project.join(".infigraph").join("watch.lock"),
        &LockInfo {
            pid: std::process::id(),
            role: "cli-watch".to_string(),
            build_hash: "any-hash".to_string(),
            acquired_at: now - 10,
            last_heartbeat: now - 10, // exactly what a real daemon's lock holds
            holder_started_at: 0,
        },
    );
    let liveness = std::sync::Arc::new(infigraph_core::daemon::liveness::Liveness::new());
    liveness.lease_opened();
    let (port, _rx) = infigraph_core::daemon::coordinator_port::CoordinatorPort::new(1800, 60);
    let svc = infigraph_core::daemon::read_service::ReadService::start_serving(
        &project,
        std::sync::Arc::new(|| None),
        None,
        2,
        liveness,
        Some(port),
    )
    .unwrap();

    let ctx = ctx_for(DoctorScope::Project(project.clone()), Registry::default());
    let results = check_watchers(&ctx);
    svc.shutdown();

    let watcher = results
        .iter()
        .find(|r| r.name.contains("watcher liveness"))
        .expect("must produce a watcher liveness result");
    assert_eq!(watcher.status, CheckStatus::Pass, "{}", watcher.message);
    assert!(
        watcher.message.contains("1 clients leasing"),
        "{}",
        watcher.message
    );
}

// #207: the instruction blocks nothing maintains any more.

fn write_file(path: &std::path::Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn block(version: u32) -> String {
    format!("<!-- BEGIN INFIGRAPH v{version} -->\n## Infigraph\n<!-- END INFIGRAPH -->\n")
}

#[test]
fn a_project_without_instruction_blocks_reports_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    assert!(check_one_project_instruction_blocks(dir.path()).is_empty());
}

#[test]
fn a_current_project_block_passes() {
    let dir = tempfile::TempDir::new().unwrap();
    let current = infigraph_core::claude_md::VERSION;
    write_file(&dir.path().join(".claude/CLAUDE.md"), &block(current));
    let results = check_one_project_instruction_blocks(dir.path());
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].status, CheckStatus::Pass);
}

#[test]
fn an_older_project_block_warns_and_names_index_as_the_fix() {
    let dir = tempfile::TempDir::new().unwrap();
    let old = infigraph_core::claude_md::VERSION - 1;
    write_file(
        &dir.path().join(".claude/CLAUDE.md"),
        &format!("# mine\n\n{}", block(old)),
    );
    let results = check_one_project_instruction_blocks(dir.path());
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].status, CheckStatus::Warn);
    assert!(
        results[0].message.contains(&format!("v{old}")),
        "{results:?}"
    );
    assert!(
        results[0]
            .remediation
            .as_deref()
            .unwrap()
            .contains("infigraph index"),
        "{results:?}"
    );
}

#[test]
fn a_block_in_the_repo_root_claude_md_warns_whatever_its_version() {
    // Nothing writes or refreshes the repo-root file, so even a current
    // block there is a copy that will go stale.
    let dir = tempfile::TempDir::new().unwrap();
    let current = infigraph_core::claude_md::VERSION;
    write_file(&dir.path().join("CLAUDE.md"), &block(current));
    let results = check_one_project_instruction_blocks(dir.path());
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].status, CheckStatus::Warn);
    assert!(results[0].message.contains("CLAUDE.md"), "{results:?}");
}

#[test]
fn a_project_block_in_the_global_claude_md_warns() {
    let home = tempfile::TempDir::new().unwrap();
    write_file(
        &home.path().join(".claude/CLAUDE.md"),
        &format!(
            "<!-- infigraph-primary-search -->\nrules\n<!-- /infigraph-primary-search -->\n\n{}",
            block(3)
        ),
    );
    let result = check_global_claude_md(home.path()).expect("the file exists");
    assert_eq!(result.status, CheckStatus::Warn, "{result:?}");
}

#[test]
fn the_installs_own_global_block_passes() {
    let home = tempfile::TempDir::new().unwrap();
    write_file(
        &home.path().join(".claude/CLAUDE.md"),
        "<!-- infigraph-primary-search -->\nrules\n<!-- /infigraph-primary-search -->\n",
    );
    let result = check_global_claude_md(home.path()).expect("the file exists");
    assert_eq!(result.status, CheckStatus::Pass, "{result:?}");
}

#[test]
fn no_global_claude_md_reports_nothing() {
    let home = tempfile::TempDir::new().unwrap();
    assert!(check_global_claude_md(home.path()).is_none());
}

/// Runs `f` with `HOME` pointing at an empty directory, so the developer's own
/// `~/.infigraph/config.toml` (the user layer) cannot reach the settings check.
fn with_isolated_home<T>(f: impl FnOnce() -> T) -> T {
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::TempDir::new().unwrap();
    let old = std::env::var_os("HOME");
    std::env::set_var("HOME", home.path());
    let out = f();
    match old {
        Some(h) => std::env::set_var("HOME", h),
        None => std::env::remove_var("HOME"),
    }
    out
}

/// `[daemon_idle]` was renamed `[daemon]` (`idle_grace_secs` and friends). A
/// config still using the old keys works, and `doctor` says what to change.
#[test]
fn check_settings_warns_about_a_deprecated_daemon_idle_key() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("proj");
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    std::fs::write(
        root.join(".infigraph").join("config.toml"),
        "[daemon_idle]\ngrace_secs = 300\n",
    )
    .unwrap();
    let ctx = ctx_for(DoctorScope::Project(root), Registry::default());

    let results = with_isolated_home(|| infigraph_core::doctor::check_settings(&ctx));

    let warn = results
        .iter()
        .find(|r| r.status == CheckStatus::Warn && r.name.contains("[daemon_idle] grace_secs"))
        .unwrap_or_else(|| panic!("no warning about the deprecated key: {results:?}"));
    assert!(
        warn.message.contains("[daemon] idle_grace_secs")
            || warn
                .remediation
                .as_deref()
                .is_some_and(|r| r.contains("[daemon] idle_grace_secs")),
        "{warn:?}"
    );
    assert!(
        results.iter().any(|r| r.status == CheckStatus::Pass),
        "the settings themselves are still valid: {results:?}"
    );
}

/// `[scip] background` was removed. A config that still states it must load
/// (nothing reads the key) and `doctor` says it is ignored.
#[test]
fn check_settings_warns_that_a_removed_scip_background_key_is_ignored() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("proj");
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    std::fs::write(
        root.join(".infigraph").join("config.toml"),
        "[scip]\nbackground = false\n",
    )
    .unwrap();
    let ctx = ctx_for(DoctorScope::Project(root), Registry::default());

    let results = with_isolated_home(|| infigraph_core::doctor::check_settings(&ctx));

    assert!(
        results
            .iter()
            .any(|r| r.status == CheckStatus::Warn && r.name.contains("[scip] background")),
        "no warning about the removed key: {results:?}"
    );
    assert!(
        results.iter().any(|r| r.status == CheckStatus::Pass),
        "a config stating it must still load: {results:?}"
    );
    assert!(
        !results.iter().any(|r| r.status == CheckStatus::Fail),
        "{results:?}"
    );
}

#[test]
fn check_settings_is_quiet_when_only_the_new_daemon_keys_are_used() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("proj");
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    std::fs::write(
        root.join(".infigraph").join("config.toml"),
        "[daemon]\nidle_grace_secs = 300\n",
    )
    .unwrap();
    let ctx = ctx_for(DoctorScope::Project(root), Registry::default());

    let results = with_isolated_home(|| infigraph_core::doctor::check_settings(&ctx));

    assert!(
        results.iter().all(|r| r.status == CheckStatus::Pass),
        "{results:?}"
    );
}

mod scip_languages {
    use super::*;
    use infigraph_core::doctor::check_scip_languages;

    fn ctx_with_config(config: &str) -> (tempfile::TempDir, DoctorContext) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();
        std::fs::write(tmp.path().join(".infigraph/config.toml"), config).unwrap();
        let ctx = ctx_for(
            DoctorScope::Project(tmp.path().to_path_buf()),
            Registry::default(),
        );
        (tmp, ctx)
    }

    #[test]
    fn nothing_disabled_reports_nothing() {
        let (_tmp, ctx) = ctx_with_config("");
        assert!(check_scip_languages(&ctx).is_empty());
    }

    #[test]
    fn a_disabled_language_is_listed_with_the_ignore_recipe() {
        let (_tmp, ctx) = ctx_with_config("[scip]\ndisable = [\"rust\"]\n");
        let checks = check_scip_languages(&ctx);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].status, CheckStatus::Pass);
        assert!(checks[0].message.contains("rust (project)"), "{checks:?}");
        assert!(checks[0].message.contains("[ignore] code"), "{checks:?}");
    }

    #[test]
    fn an_unknown_name_fails_and_lists_the_accepted_ones() {
        let (_tmp, ctx) = ctx_with_config("[scip]\ndisable = [\"rustt\"]\n");
        let checks = check_scip_languages(&ctx);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert!(checks[0].message.contains("rustt"), "{checks:?}");
        assert!(
            checks[0].remediation.as_deref().unwrap().contains("rust"),
            "{checks:?}"
        );
    }
}

/// A project whose graph holds `rows` copies of one INHERITS pair, as a writer
/// from before the idempotent writers left it. The store is closed on return,
/// so doctor opens it the way it opens any project.
fn graph_with_inherits_rows(rows: usize) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    let ig = dir.path().join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    let store = GraphStore::open(&ig.join(infigraph_core::graph::names::STEM)).unwrap();
    {
        let conn = store.connection().unwrap();
        for id in ["a", "b"] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: '{id}', kind: 'Class', file: 'a.py'}})"
            ))
            .unwrap();
        }
        for _ in 0..rows {
            conn.query(
                "MATCH (a:Symbol {id: 'a'}), (b:Symbol {id: 'b'}) CREATE (a)-[:INHERITS]->(b)",
            )
            .unwrap();
        }
    }
    dir
}

#[test]
fn doctor_warns_on_duplicate_keyless_edges_and_names_the_rebuild() {
    use infigraph_core::doctor::check_keyless_edges;

    let dir = graph_with_inherits_rows(2);
    let ctx = ctx_for(
        DoctorScope::Project(dir.path().to_path_buf()),
        Registry::default(),
    );

    let checks = check_keyless_edges(&ctx);
    let warned = checks
        .iter()
        .find(|c| c.status == CheckStatus::Warn && c.message.contains("duplicate edge rows"))
        .unwrap_or_else(|| panic!("two rows for one pair must WARN: {checks:?}"));
    assert!(
        warned
            .message
            .contains("1 duplicate edge rows (INHERITS +1)"),
        "{}",
        warned.message
    );
    assert!(
        warned.message.contains("not in footers"),
        "the limit must be named in the message: {}",
        warned.message
    );
    assert!(
        warned
            .remediation
            .as_deref()
            .unwrap_or_default()
            .contains("infigraph rebuild"),
        "{:?}",
        warned.remediation
    );
}

#[test]
fn doctor_passes_when_every_keyless_table_holds_one_row_per_pair() {
    use infigraph_core::doctor::check_keyless_edges;

    let dir = graph_with_inherits_rows(1);
    let ctx = ctx_for(
        DoctorScope::Project(dir.path().to_path_buf()),
        Registry::default(),
    );

    let checks = check_keyless_edges(&ctx);
    assert!(
        !checks.iter().any(|c| c.status == CheckStatus::Warn),
        "one row per pair must not WARN: {checks:?}"
    );
    let passed = checks
        .iter()
        .find(|c| c.status == CheckStatus::Pass)
        .unwrap_or_else(|| panic!("no pass result: {checks:?}"));
    assert!(
        passed.message.contains(&format!(
            "{} keyless edge tables hold one row per pair",
            infigraph_core::graph::edge_census::KEYLESS_EDGE_TABLES.len()
        )),
        "{}",
        passed.message
    );
}
