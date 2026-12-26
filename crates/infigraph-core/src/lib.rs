// std's eprintln!/eprint! are shadowed: see `stderr_macros`. Textual scope: this `mod` comes before every other,
// so all of them see the macros.
#[macro_use]
mod stderr_macros;

mod analysis;
pub mod audit;
pub mod bench;
pub mod bridges;
pub mod byte_reader;
pub mod check;
pub mod child;
pub mod claude_md;
pub mod clone;
pub mod clone_detect;
pub mod cluster;
pub mod concerns;
pub mod config;
pub mod daemon;
pub mod daemon_protocol;
pub mod degraded;
pub mod diff;
pub mod dirty;
pub mod docs_switch;
pub mod doctor;
pub mod embed;
pub mod export;
pub mod extract;
pub mod gc;
pub mod git_blame;
pub mod graph;
pub mod heap;
pub mod idle_cache;
pub mod ignore_rules;
pub mod instances;
pub mod lang;
pub mod last_run;
pub mod learned;
pub mod lockfile;
pub mod logrotate;
pub mod manifest;
pub mod meta;
pub mod model;
pub mod multi;
pub mod ops;
pub mod path_scope;
pub mod patterns;
pub mod pending_paths;
pub mod phase_clock;
pub mod pipelines_trust;
pub mod place;
pub mod pools;
pub mod probe;
pub mod proclog;
pub mod project;
pub mod ps;
pub mod quarantine;
pub mod recovery;
pub mod refactor;
pub mod reflection;
mod report;
pub mod resolve;
pub mod review;
pub mod routes;
pub mod scip;
pub mod scip_switch;
pub mod scratch;
pub mod search;
pub mod security;
pub mod sequence;
pub mod settings;
pub mod settings_file;
pub mod slots;
pub mod snapshot;
pub mod structured;
pub mod taint;
pub mod verify;
pub mod viz;
pub mod vuln;
pub mod watch;
pub mod watchdog;
pub mod worktree;
pub mod worktree_clean;
pub mod write_phase;

/// Re-exported so a downstream crate's `infigraph_core::settings!` expansion
/// can reach `paste::paste!` via `$crate::paste::paste!`, and `toml_edit::Item`
/// via `$crate::toml_edit::Item`, without needing their own direct
/// dependency on either crate.
pub use inventory;
pub use paste;
pub use toml_edit;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use rayon::prelude::*;
use sha2::{Digest, Sha256};

use graph::lock_probe::ProbeFor;
use graph::GraphStore;
use lang::LanguageRegistry;
use model::FileExtraction;

/// Escape a value for interpolation into a Cypher string literal.
///
/// Backslash first, then quote -- reversing the order would re-escape the
/// backslashes just inserted. Escaping only the quote is not merely weaker
/// but wrong: Kuzu's literal parser consumes an unescaped backslash as an
/// escape sequence, so the value stored is not the value given (Windows
/// paths, raw-string literals in symbol names). Two hand-rolled quote-only
/// copies of this existed and both were bugs; `infigraph-docs` now shares
/// this one, which is why it is `pub`.
pub fn escape_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Short git SHA this binary was built from ("-dirty" when the tree had
/// uncommitted changes; "unknown" outside a git checkout). Stamped into
/// lock-file identity payloads so stale-binary holders are identifiable.
pub fn build_hash() -> &'static str {
    env!("INFIGRAPH_BUILD_HASH")
}

// The open-failure classifiers (`is_lock_contention_error`,
// `is_transient_wal_open_race_error`, `is_storage_version_mismatch_error`)
// and their context lines live in `graph::store`, next to the open itself,
// so every wipe-on-open-failure path in the workspace shares one list
// (R3.1.1, #143). `init()` below is the one caller that tells the classes
// apart, because it retries the transient one.
use graph::store::{
    is_lock_contention_error, is_storage_version_mismatch_error, is_transient_open_error,
    open_contention_context, storage_version_mismatch_context,
};

/// Open a Kùzu database -- the graph, or `infigraph-docs`'s `docs.kuzu` --
/// retrying briefly on lock contention (AIF3X-331 #36).
///
/// The graph is single-writer: while a watcher's per-reindex write holds the
/// lock (~milliseconds), a concurrent open fails with "Could not set lock on
/// file". That window is transient, so rather than hard-fail a reader/opener
/// immediately, poll with exponential backoff (1ms doubling to a 200ms cap) up
/// to `budget`, then surface the error. A genuinely stuck holder still fails
/// after the budget. Non-lock errors (e.g. real corruption) return immediately
/// so the caller's wipe/rebuild path isn't delayed.
///
/// Waiting is done with `probe` (see `graph::lock_probe`), NOT by calling
/// `open` again: lbug leaks one file descriptor per open that loses the
/// lock race, so a poll loop built on re-opening turns a long-held lock
/// into an fd leak (7,600 fds on one daemon in the sittir incident). Only
/// when the probe reports the lock free -- or when the platform has no
/// probe (`LockProbe::Unsupported`) -- is `open` tried again.
pub fn open_kuzu_with_retry<T>(
    mut open: impl FnMut() -> Result<T>,
    mut probe: impl FnMut() -> graph::lock_probe::LockProbe,
    budget: std::time::Duration,
) -> Result<T> {
    use graph::lock_probe::LockProbe;
    let start = std::time::Instant::now();
    let mut delay = std::time::Duration::from_millis(1);
    let mut last_err = match open() {
        Ok(v) => return Ok(v),
        Err(e) if is_transient_open_error(&e) => e,
        Err(e) => return Err(e),
    };
    loop {
        let remaining = match budget.checked_sub(start.elapsed()) {
            Some(r) if !r.is_zero() => r,
            _ => return Err(last_err),
        };
        let mut backoff = || {
            std::thread::sleep(delay.min(remaining));
            delay = (delay * 2).min(std::time::Duration::from_millis(200));
        };
        match probe() {
            LockProbe::Locked(_) => {
                backoff();
                continue;
            }
            LockProbe::Free => {}
            LockProbe::Unsupported => backoff(),
        }
        match open() {
            Ok(v) => return Ok(v),
            Err(e) if is_transient_open_error(&e) => last_err = e,
            Err(e) => return Err(e),
        }
    }
}

/// The main entry point for the infigraph framework.
pub struct CodeIndex {
    root: PathBuf,
    db_path: PathBuf,
    /// Where `db_path` is, and whether other worktrees keep their graph there
    /// too ([`place::StorePlace`]).
    place: place::StorePlace,
    registry: std::sync::Arc<LanguageRegistry>,
    backend_kind: BackendKind,
    /// When set, all file paths and symbol IDs are prefixed with `{namespace}/`.
    /// Used for multi-repo indexing into a shared Neo4j DB to prevent collisions.
    namespace: Option<String>,
}

/// Which graph backend is active.
enum BackendKind {
    /// Embedded Kùzu (default).
    Kuzu(graph::KuzuBackend),
    /// Not yet initialized — `init()` or `init_read_only()` must be called.
    Uninit,
    /// Remote Neo4j sidecar via Bolt.
    #[cfg(feature = "neo4j")]
    Neo4j(graph::Neo4jBackend),
    /// Routes writes through a DaemonKuzu daemon instead of opening its
    /// own embedded Kuzu connection. Selected via `INFIGRAPH_BACKEND=daemon`.
    DaemonKuzu(graph::DaemonKuzuBackend),
}

/// The `INFIGRAPH_BACKEND` variable's name, as a constant. It predates the
/// `settings!` macro's `INFIGRAPH_{CATEGORY}_{FIELD}` convention, so it is a
/// bare name that has to be spelled out; spell it out once.
pub const BACKEND_ENV: &str = "INFIGRAPH_BACKEND";

crate::settings_enum! {
    /// Which graph backend a process uses (`INFIGRAPH_BACKEND`).
    pub enum BackendChoice {
        /// Open the graph in this process.
        Kuzu = "kuzu",
        /// Route reads and writes through this project's daemon.
        Daemon = "daemon",
        /// Remote Neo4j + Postgres.
        Neo4j = "neo4j",
    }
}

/// The backend value meaning "open the graph in this process", as opposed to
/// routing through a daemon.
///
/// Prefer setting this explicitly over *unsetting* [`BACKEND_ENV`] when a
/// process or child must not route. The two are equivalent only for as long
/// as local is also the default, and #159 flips that -- at which point every
/// `env_remove` that meant "run locally" quietly starts meaning the
/// opposite. The daemon spawning itself (`daemon::lifecycle`), `infigraph
/// daemon` run by hand (`info_commands`), and the out-of-process health
/// probe ([`crate::probe`]) all depend on the local backend for
/// correctness, not preference: routing there means a daemon that routes to
/// itself and deadlocks, or a probe that reports on a socket instead of the
/// file it was asked about.
pub const LOCAL_BACKEND: &str = BackendChoice::Kuzu.as_str();

/// The backend value meaning "route through this project's daemon". Named
/// here so the one place that decides the default and the one place that
/// tests for it cannot drift apart.
pub const DAEMON_BACKEND: &str = BackendChoice::Daemon.as_str();

/// What `init()` prints when it gives up on a graph that will not open and
/// destroys it to start over ([`CodeIndex::init`]'s last branch). The upgrade
/// smoke test (`infigraph-cli/tests/upgrade_smoke.rs`) fails any open of a
/// previous release's graph that printed it: a wipe-and-rebuild-from-source
/// leaves the same symbols behind, so only this notice (and what the source
/// cannot regenerate) tells it from a clean open. Every build that has had
/// this branch has begun its message this way.
pub const OPEN_FAILED_NOTICE: &str = "[graph] open failed";

crate::settings! {
    backend {
        #[legacy = "INFIGRAPH_BACKEND"]
        selected: BackendChoice = BackendChoice::Daemon,
    }
}

/// The active backend, for callers that cannot fail: a value that does not
/// parse is logged and the default used. `daemon_backend_selected()` and
/// `daemon::lifecycle::is_remote_backend()` are thin wrappers over this.
/// Anything about to open a store goes through [`validated_backend`]
/// instead, so a typo stops the process rather than silently picking a
/// backend (#74).
pub fn selected_backend() -> BackendChoice {
    Backend::resolve_or_default(RawBackend::default(), settings_file::ConfigScope::User).selected
}

/// The active backend, or a Config error naming the bad value and the valid
/// ones. Called at CLI/MCP startup and by every `CodeIndex::init*`.
pub fn validated_backend() -> Result<BackendChoice> {
    Backend::resolve(RawBackend::default(), settings_file::ConfigScope::User)
        .map(|backend| backend.selected)
        .map_err(|e| anyhow::anyhow!("invalid backend setting: {e}"))
}

/// Startup check for the CLI and the MCP server: every registered settings
/// group must resolve for the project at `root` (#199; the backend among
/// them, #74), and a remote backend must answer. Returns the backend so the
/// caller can log it.
pub fn check_settings_at_startup(root: &Path) -> Result<BackendChoice> {
    let errors = settings::check_all(settings_file::ConfigScope::Project(root));
    if !errors.is_empty() {
        anyhow::bail!("invalid settings: {}", settings::SettingsError(errors));
    }
    let backend = validated_backend()?;
    #[cfg(feature = "neo4j")]
    if backend == BackendChoice::Neo4j {
        graph::Neo4jBackend::connect_from_env()?
            .ping()
            .context("the neo4j backend is selected but Neo4j is not reachable")?;
    }
    Ok(backend)
}

/// Whether `INFIGRAPH_BACKEND` selects the daemon backend. This is the exact
/// condition `CodeIndex::init` dispatches `BackendKind::DaemonKuzu` on,
/// exposed for callers that must know *before* `init()` -- notably
/// `cmd_index`, which otherwise takes `.infigraph/index.lock` and deadlocks
/// against the daemon that needs that same lock to serve its writes.
///
/// Prefer `CodeIndex::is_daemon_backend` once you have an initialized
/// instance; that reports what was actually opened rather than what was
/// requested.
pub fn daemon_backend_selected() -> bool {
    selected_backend() == BackendChoice::Daemon
}

// Self-update / install plumbing (`infigraph install`, `infigraph update`,
// the MCP webhook's exec path). `dir` empty means "unset" -- callers fall
// back to `~/.local/bin`. `INFIGRAPH_INSTALL_DIR` already fits the
// convention; the other three predate the macro and exist upstream (and in
// install.sh/release.sh), so their fields carry `#[legacy]` names.
// Canonical `INFIGRAPH_INSTALL_{BIN,GH_HOST,GH_OWNER}` also work; legacy
// wins.
crate::settings! {
    install {
        dir: String = String::new(),
        #[legacy = "INFIGRAPH_BIN"]
        bin: String = "/app/infigraph".to_string(),
        #[legacy = "INFIGRAPH_GH_HOST"]
        gh_host: String = "github.com".to_string(),
        #[legacy = "INFIGRAPH_GH_OWNER"]
        gh_owner: String = "intuit".to_string(),
    }
}

/// Resolves the `install` group -- see the group's declaration above.
pub fn install_settings() -> Install {
    Install::resolve_or_default(RawInstall::default(), settings_file::ConfigScope::User)
}

/// Opt-in toggle for handing a whole `index()`/`index_files()` job to the
/// daemon as a single `WriteRequest::Index`, instead of the default (parse
/// locally, let the individual graph writes route themselves through the
/// daemon). Off by default; only consulted under `INFIGRAPH_BACKEND=daemon`.
/// Overridable via `INFIGRAPH_WATCH_INDEX_VIA_DAEMON`.
pub fn index_via_daemon_mode_enabled() -> bool {
    let cli = watch::RawWatch::parse_from(std::iter::empty::<String>());
    watch::Watch::resolve_or_default(cli, settings_file::ConfigScope::User)
        .index_via_daemon
        .0
}

impl CodeIndex {
    /// Backoff schedule (ms) for retrying a non-lock-contention graph open
    /// failure before concluding it's genuine corruption. See `init()`.
    const OPEN_RETRY_BACKOFF_MS: [u64; 3] = [200, 500, 1000];

    /// Open a project directory. Creates `.infigraph/` if it doesn't exist.
    pub fn open(root: &Path, registry: LanguageRegistry) -> Result<Self> {
        Self::open_shared(root, std::sync::Arc::new(registry))
    }

    /// Open a project directory using a registry already shared via `Arc`.
    /// Use this instead of `open` when indexing many repos in one run
    /// (e.g. `group index`/`group build`) to avoid rebuilding the language
    /// registry (~62 tree-sitter packs) once per repo.
    pub fn open_shared(root: &Path, registry: std::sync::Arc<LanguageRegistry>) -> Result<Self> {
        let root = root.canonicalize().context("invalid project root")?;
        let place = place::StorePlace::of(&root);
        let db_path = place.graph();
        scip::use_language_registry(registry.clone());
        Ok(Self {
            root,
            db_path,
            place,
            registry,
            backend_kind: BackendKind::Uninit,
            namespace: None,
        })
    }

    /// Opens a plain, non-daemon-routed `CodeIndex` at an explicit
    /// `db_path`, bypassing `init()`'s `INFIGRAPH_BACKEND` env-var
    /// branching entirely. Used by the daemon's own full-reindex handler
    /// (`serve_full_reindex_request` in `watch/mod.rs`) to build a fresh
    /// graph at a side path (e.g. `.infigraph/graph.rebuilding`) from
    /// *inside* the daemon process itself -- which must never route back
    /// through the daemon protocol to reach its own rebuild, regardless of
    /// what `INFIGRAPH_BACKEND` is set to in this process's environment.
    #[allow(dead_code)]
    pub(crate) fn open_local_kuzu_at(
        root: &Path,
        registry: LanguageRegistry,
        db_path: PathBuf,
    ) -> Result<Self> {
        let root = root.canonicalize().context("invalid project root")?;
        let kb = graph::KuzuBackend::open(&db_path)?;
        let registry = std::sync::Arc::new(registry);
        scip::use_language_registry(registry.clone());
        // A graph at a path the caller chose is nobody's shared place.
        let place = place::StorePlace::private(&root);
        Ok(Self {
            root,
            db_path,
            place,
            registry,
            backend_kind: BackendKind::Kuzu(kb),
            namespace: None,
        })
    }

    /// Create the graph in this process when there is nothing yet to route
    /// to, so a never-indexed project can bootstrap under the routed default
    /// (#159).
    ///
    /// Routing cannot bootstrap itself, in two independent ways.
    /// `DaemonKuzuBackend::open` takes a *read-only* Kùzu connection and a
    /// read-only connection cannot create a database; and
    /// `ensure_daemon_running_required` declines to spawn anything while
    /// `.infigraph/` is absent, since "not indexed yet" used to mean "no
    /// daemon needed". Together those made `infigraph index` on a new
    /// project fail after the 10s readiness wait, reporting that
    /// `INFIGRAPH_BACKEND=daemon is set` to a user who had set nothing.
    ///
    /// Doing it here rather than teaching the daemon to bootstrap keeps the
    /// creating write in the process that asked for it: the daemon's own
    /// `init` runs pinned to [`LOCAL_BACKEND`], so a daemon spawned against
    /// an empty project would work too -- but only after this process had
    /// already waited out a spawn it had no way to know was needed.
    ///
    /// A no-op once the graph exists, which is every call after the first.
    /// A writer on this project's graph: in this root's view where worktrees
    /// share the graph, in the graph's one view otherwise.
    fn open_writer(&self) -> Result<graph::KuzuBackend> {
        if self.place.is_shared() {
            graph::KuzuBackend::open_for_root(&self.db_path, &self.root)
        } else {
            graph::KuzuBackend::open(&self.db_path)
        }
    }

    /// A reader of this project's graph, as [`CodeIndex::open_writer`].
    fn open_reader(&self) -> Result<graph::KuzuBackend> {
        if self.place.is_shared() {
            graph::KuzuBackend::open_read_only_for_root(&self.db_path, &self.root)
        } else {
            graph::KuzuBackend::open_read_only(&self.db_path)
        }
    }

    fn open_reader_or_degrade(&self) -> Result<(graph::KuzuBackend, Option<graph::DegradeReason>)> {
        if self.place.is_shared() {
            graph::KuzuBackend::open_read_only_or_degrade_for_root(&self.db_path, &self.root)
        } else {
            graph::KuzuBackend::open_read_only_or_degrade(&self.db_path)
        }
    }

    fn bootstrap_graph_for_routing(&self) -> Result<()> {
        if self.place.is_shared() {
            // A daemon is started for a root that has an `.infigraph` of its
            // own. The graph is the repository's, and may be there already
            // when this worktree is used for the first time.
            let own = self.root.join(".infigraph");
            std::fs::create_dir_all(&own).with_context(|| {
                format!(
                    "could not create {} to route through a daemon",
                    own.display()
                )
            })?;
        }
        if self.db_path.exists() {
            return Ok(());
        }
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "could not create {} to bootstrap the graph",
                    parent.display()
                )
            })?;
        }
        // Opening creates the database and its schema; dropping it
        // checkpoints and releases the write lock, so the daemon that starts
        // next inherits a complete, foldable graph rather than a live WAL.
        drop(self.open_writer().with_context(|| {
            format!(
                "could not create the graph at {} to bootstrap routed access",
                self.db_path.display()
            )
        })?);
        Ok(())
    }

    /// Initialize the graph store (creates DB on first run).
    /// On corruption, wipes the graph directory and retries.
    ///
    /// Opens the embedded graph in this process as `scope`, whatever backend is
    /// configured. A store has one view until worktrees share one, so nothing in the
    /// product calls this; the tests of the worktree scope index and read as a view
    /// other than the sole one, to see that every write carries its view and no read
    /// crosses into another.
    #[doc(hidden)]
    pub fn init_kuzu_in_view(&mut self, scope: graph::Scope) -> Result<()> {
        let kb = graph::KuzuBackend::open_in_view(&self.db_path, scope)?;
        self.backend_kind = BackendKind::Kuzu(kb);
        Ok(())
    }

    /// Backend selection via `INFIGRAPH_BACKEND` env var:
    /// - `daemon` (default): route reads and writes through this project's
    ///   daemon, auto-starting one if none is listening (#159)
    /// - `kuzu`: open the embedded Kùzu graph DB in this process
    /// - `neo4j`: remote Neo4j sidecar via Bolt (requires `neo4j` feature)
    pub fn init(&mut self) -> Result<()> {
        self.init_backend()?;
        // The graph of a worktree that shares one is in the repository's
        // directory, and opening it makes nothing in the checkout. What an
        // index writes beside the graph is still the checkout's: vectors,
        // the search cache, last-run records. Their directory has to exist.
        if self.place.is_shared() {
            let own = self.root.join(".infigraph");
            std::fs::create_dir_all(&own)
                .with_context(|| format!("failed to create {}", own.display()))?;
        }
        Ok(())
    }

    /// [`CodeIndex::init`]'s choice and open of the backend.
    fn init_backend(&mut self) -> Result<()> {
        // Refuse a folder of repositories HERE, not in `index()`: `init` is
        // what creates `.infigraph/graph`, and the check must run before that
        // file exists. Guarding only `index()` was useless -- `init` had
        // already made the root look indexed by the time it ran.
        crate::daemon::ensure_watchable_root(&self.root)?;
        // Validated, not `selected_backend()`: a value that does not parse
        // must stop here rather than open some backend (#74).
        match validated_backend()? {
            BackendChoice::Daemon => {
                self.bootstrap_graph_for_routing()?;
                let dk = graph::DaemonKuzuBackend::open(&self.root)?;
                self.backend_kind = BackendKind::DaemonKuzu(dk);
                // Selecting this backend implies daemon-mode watching: every
                // covered write routes through a daemon, so without one running
                // each would block for its full timeout before failing.
                //
                // Reads depend on it too now. They did not when this was
                // written -- `open_read` opened the graph file directly -- but
                // since reads were routed, no daemon means no reads at all.
                crate::daemon::lifecycle::ensure_daemon_for_routed_access(&self.root)?;
                Ok(())
            }
            #[cfg(feature = "neo4j")]
            BackendChoice::Neo4j => {
                let neo = graph::Neo4jBackend::connect_from_env()?;
                neo.init_schema()?;
                self.backend_kind = BackendKind::Neo4j(neo);
                Ok(())
            }
            #[cfg(not(feature = "neo4j"))]
            BackendChoice::Neo4j => {
                anyhow::bail!("neo4j backend requested but binary compiled without `neo4j` feature")
            }
            BackendChoice::Kuzu => match open_kuzu_with_retry(
                || self.open_writer(),
                || graph::lock_probe::probe_graph_lock(&self.db_path, ProbeFor::Write),
                std::time::Duration::from_secs(3),
            ) {
                Ok(kb) => {
                    self.backend_kind = BackendKind::Kuzu(kb);
                    Ok(())
                }
                Err(first_err) if is_lock_contention_error(&first_err) => {
                    // Another live process (e.g. a running `infigraph watch`) holds
                    // this database open -- not corruption. Wiping here would destroy
                    // a perfectly good graph out from under that process.
                    let context = open_contention_context(&first_err, &self.db_path);
                    Err(first_err).context(context)
                }
                Err(first_err) if is_storage_version_mismatch_error(&first_err) => {
                    // Written by an infigraph on a different lbug version:
                    // readable by *that* build, unreadable by this one. Not
                    // corruption, so no retry, no quarantine, no wipe (#140).
                    Err(first_err).with_context(|| storage_version_mismatch_context(&self.db_path))
                }
                Err(first_err) if graph::is_refused_open(&first_err) => {
                    // Turned away by rule: a graph a newer build wrote, or a store
                    // several worktrees share opened by one checkout alone. The file
                    // is whole, so no retry and no recovery, which would set every
                    // worktree's graph aside and serve an empty one.
                    Err(first_err).with_context(|| {
                        format!(
                            "the graph at {} was left as it was (not quarantined)",
                            self.db_path.display()
                        )
                    })
                }
                Err(first_err) if graph::is_undecided_open(&first_err) => {
                    // The probe could not decide after an earlier opener died.
                    // Nothing is known about the graph: refuse now, with no
                    // retry in place and no recovery attempt, so the probe runs
                    // once per init. Its death record stays for the next open.
                    Err(first_err).with_context(|| {
                        format!(
                            "the graph at {} was left as it was (not quarantined)",
                            self.db_path.display()
                        )
                    })
                }
                Err(first_err) => {
                    // Some Kuzu IO errors (e.g. a short read while a concurrent
                    // writer is mid-checkpoint) look identical to genuine
                    // corruption at open time but resolve themselves once that
                    // writer finishes. Retry with backoff before concluding the
                    // graph is unrecoverable -- wiping destroys real data if the
                    // first failure was just a transient race, and a single
                    // fixed-delay retry isn't enough for a slower writer (e.g. a
                    // large SCIP import mid-checkpoint).
                    let mut last_err = first_err;
                    let mut recovered = None;
                    for delay_ms in Self::OPEN_RETRY_BACKOFF_MS {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        match self.open_writer() {
                            Ok(kb) => {
                                recovered = Some(kb);
                                break;
                            }
                            Err(e) if is_lock_contention_error(&e) => {
                                // Now unambiguously another live process holding the
                                // db open, not a transient checkpoint race -- stop
                                // retrying and report it as such.
                                let context = open_contention_context(&e, &self.db_path);
                                return Err(e).context(context);
                            }
                            Err(e) if is_storage_version_mismatch_error(&e) => {
                                // Same refusal as above: a version mismatch
                                // surfacing only after a transient first
                                // failure must still never reach the wipe.
                                return Err(e).with_context(|| {
                                    storage_version_mismatch_context(&self.db_path)
                                });
                            }
                            Err(e) if graph::is_refused_open(&e) => {
                                // And a refusal by rule that only shows once the
                                // file opens at all.
                                return Err(e).with_context(|| {
                                    format!(
                                        "the graph at {} was left as it was (not quarantined)",
                                        self.db_path.display()
                                    )
                                });
                            }
                            Err(e) => last_err = e,
                        }
                    }

                    if let Some(kb) = recovered {
                        self.backend_kind = BackendKind::Kuzu(kb);
                        Ok(())
                    } else {
                        // R3.1.4d/#100: this write-mode auto-recovery independently
                        // wipes and rebuilds a persistently-unopenable graph -- route
                        // it through the same crash-loop bookkeeping the
                        // read-triggered path (`open_read_only_or_degrade`) uses, so
                        // a daemon-restart crash-rebuild cascade reaching this path on
                        // its first queued write (before any read ever creates that
                        // path's sentinel) still trips the breaker. Mirrors
                        // the coordinator's check-then-record sequence
                        // (`recovery::recovery_rebuild_wanted`, then
                        // `recovery::rebuild_started`; adversarial review finding).
                        let infigraph_dir = self.db_path.parent().unwrap_or(&self.root);
                        let attempts = crate::recovery::recent_recovery_attempts(infigraph_dir)
                            .unwrap_or_default();
                        if attempts.len() >= crate::recovery::CRASH_LOOP_THRESHOLD {
                            let _ =
                                crate::recovery::write_crash_loop_marker(infigraph_dir, &attempts);
                            anyhow::bail!(crate::recovery::crash_loop_refusal(attempts.len()));
                        }
                        // Say what this actually does. It quarantines the
                        // unreadable graph and opens a fresh, EMPTY one -- it
                        // does not re-index anything, so the caller continues
                        // against a graph with zero symbols until a reindex
                        // runs. The old wording ("rebuilding...") promised a
                        // rebuild this path has never performed, and a project
                        // was found sitting on a 0-symbol graph whose
                        // "rebuild" had in fact succeeded.
                        // Try recovery BEFORE announcing a quarantine. The
                        // message below is load-bearing for operators, and
                        // printing "quarantining ... starting an EMPTY one"
                        // and then silently recovering would be worse than
                        // saying nothing.
                        if let (Some(parent), Some(name)) =
                            (self.db_path.parent(), self.db_path.file_name())
                        {
                            if self.db_path.exists() {
                                use crate::quarantine::WalRecovery;
                                match crate::quarantine::try_recover_by_setting_wal_aside(
                                    parent,
                                    &name.to_string_lossy(),
                                ) {
                                    WalRecovery::Recovered => {
                                        crate::degraded::clear_open_undecided(parent);
                                        let kb = self.open_writer()?;
                                        self.backend_kind = BackendKind::Kuzu(kb);
                                        return Ok(());
                                    }
                                    // The graph opens as it stands, in a fresh
                                    // process. Every error-string
                                    // classification has already had its say --
                                    // the retry loop returned early on lock
                                    // contention and on a storage-version
                                    // mismatch, and the WAL-aside attempt has
                                    // ruled on a torn tail. What is left is a
                                    // corruption verdict derived entirely from
                                    // an error THIS process happened to see,
                                    // against an image that demonstrably works.
                                    // Refuse rather than destroy it.
                                    WalRecovery::AlreadyHealthy => {
                                        crate::degraded::clear_open_undecided(parent);
                                        return Err(last_err).context(format!(
                                            "the graph at {} did not open here, but a fresh \
                                             probe process opened AND scanned it successfully \
                                             -- it is not corrupt. Something transient (most \
                                             likely a concurrent writer mid-checkpoint) \
                                             outlasted the retry budget. Refusing to quarantine \
                                             a healthy graph; retry the operation.",
                                            self.db_path.display()
                                        ));
                                    }
                                    // Nothing was decided: the probe was killed from
                                    // outside, could not start, or ran out of time.
                                    // Quarantining now would discard a graph nobody
                                    // has shown to be bad, so refuse the open
                                    // transiently and leave the attempt uncounted.
                                    WalRecovery::Indeterminate => {
                                        crate::degraded::report_open_undecided(parent);
                                        return Err(anyhow::Error::new(graph::UndecidedOpen {
                                            graph: self.db_path.display().to_string(),
                                        }))
                                        .context(format!(
                                            "the open failed first with: {last_err:#}"
                                        ));
                                    }
                                    WalRecovery::NotRecoverable => {
                                        crate::degraded::clear_open_undecided(parent);
                                    }
                                }
                            }
                        }
                        eprintln!(
                            "{OPEN_FAILED_NOTICE} after {} attempts ({last_err}), quarantining \
                             the corrupt graph and starting an EMPTY one -- the project has no \
                             symbols until a full reindex runs",
                            Self::OPEN_RETRY_BACKOFF_MS.len() + 1
                        );
                        // Record the attempt BEFORE the open that can fail.
                        // It used to be recorded only after a successful
                        // open, so a rebuild that kept failing never
                        // incremented the counter and the crash-loop breaker
                        // could not trip on the one failure mode it exists
                        // for. Observed: a project whose recovery-attempts.log
                        // was missing the very attempt that left it with no
                        // graph file at all.
                        let _ = crate::recovery::record_recovery_attempt(infigraph_dir);
                        Self::wipe_graph(&self.db_path).with_context(|| {
                            "refusing to wipe: graph write lock is held by a live process"
                        })?;
                        // Ask for the reindex this path cannot do itself. A
                        // daemon's `serve_requests` tick drains this sentinel
                        // into a real `FullReindex`; without it the empty
                        // graph below is simply the project's new state and
                        // nothing ever refills it. `dead_pid` is 0 because
                        // this path is reached on any durable open failure,
                        // not only a dead holder -- `recovery_rebuild_wanted`
                        // keys off the sentinel's existence, not that field.
                        let _ = crate::recovery::mark_recovery_needed_recorded(
                            infigraph_dir,
                            0,
                            &self.db_path,
                        );
                        let kb = self.open_writer().with_context(|| {
                            format!("graph still unreadable after wipe (was: {last_err})")
                        })?;
                        self.backend_kind = BackendKind::Kuzu(kb);
                        Ok(())
                    }
                }
            },
        }
    }

    fn wipe_graph(db_path: &Path) -> Result<()> {
        // A wipe must never race a live writer: take the same per-graph lock
        // writers hold. Busy here means a live process -- refuse, don't destroy.
        let lock_path = crate::graph::db_lock_path(db_path);
        let _lock =
            crate::lockfile::acquire(&lock_path, "graph-wipe", std::time::Duration::from_secs(5))?;

        // Quarantine (rename aside) instead of delete: this path only runs
        // after init()'s retry/backoff verdict concludes the graph is
        // durably unopenable and no live process holds it (see the caller).
        // Per R3.1.2, an automatic corruption verdict must not destroy the
        // evidence -- a human may need it to diagnose what went wrong.
        if let (Some(parent), Some(name)) = (db_path.parent(), db_path.file_name()) {
            if db_path.exists() {
                let _ = crate::quarantine::quarantine_graph(parent, &name.to_string_lossy());
            }
        }
        // quarantine_graph best-effort-moves the base path + `.wal`/`.wal.*`
        // family together; fall through to remove anything it couldn't move
        // (e.g. if db_path didn't exist, or a partial failure left remnants)
        // so a freshly recreated database never inherits stale WAL state.
        let _ = std::fs::remove_dir_all(db_path);
        let _ = std::fs::remove_file(db_path);
        crate::graph::remove_wal_family(db_path);
        Ok(())
    }

    /// Initialize the graph store in read-only mode.
    /// Safe for concurrent access while a watcher writes.
    ///
    /// Respects `INFIGRAPH_BACKEND` env var:
    /// - `neo4j`: connects to remote Neo4j sidecar (no local DB)
    /// - default: opens embedded Kùzu in read-only mode
    pub fn init_read_only(&mut self) -> Result<()> {
        // Reads are daemon-routed too, not just writes. Without this the
        // read-only entry points -- which is most of the CLI and both of
        // infigraph-mcp's helpers -- would keep opening the graph file
        // directly under INFIGRAPH_BACKEND=daemon, and "the daemon is the
        // only process that opens the graph" would be false for nearly
        // every read.
        // Validated, not `selected_backend()`: a value that does not parse
        // must stop here rather than open some backend (#74).
        match validated_backend()? {
            BackendChoice::Daemon => {
                crate::daemon::lifecycle::ensure_daemon_for_routed_access(&self.root)?;
                let dk = graph::DaemonKuzuBackend::open(&self.root)?;
                self.backend_kind = BackendKind::DaemonKuzu(dk);
                Ok(())
            }
            #[cfg(feature = "neo4j")]
            BackendChoice::Neo4j => {
                let neo = graph::Neo4jBackend::connect_from_env()?;
                self.backend_kind = BackendKind::Neo4j(neo);
                Ok(())
            }
            #[cfg(not(feature = "neo4j"))]
            BackendChoice::Neo4j => {
                anyhow::bail!("neo4j backend requested but binary compiled without `neo4j` feature")
            }
            BackendChoice::Kuzu => {
                // Retry briefly on lock contention: a reader landing during a
                // watcher's per-reindex write window should wait it out, not
                // hard-fail (AIF3X-331 #36).
                let kb = open_kuzu_with_retry(
                    || self.open_reader(),
                    || graph::lock_probe::probe_graph_lock(&self.db_path, ProbeFor::Read),
                    std::time::Duration::from_secs(3),
                )?;
                self.backend_kind = BackendKind::Kuzu(kb);
                Ok(())
            }
        }
    }

    /// Like [`init_read_only`](Self::init_read_only), but degrades to the
    /// most recent pre-crash snapshot on a dead-holder WAL instead of
    /// failing outright -- see `graph::store::open_read_only_or_degrade`.
    /// Neo4j has no local-graph crash-recovery concept, so it always
    /// returns `Ok(None)` there.
    pub fn init_read_only_or_degrade(&mut self) -> Result<Option<graph::DegradeReason>> {
        // Reads are daemon-routed too, not just writes. Without this the
        // read-only entry points -- which is most of the CLI and both of
        // infigraph-mcp's helpers -- would keep opening the graph file
        // directly under INFIGRAPH_BACKEND=daemon, and "the daemon is the
        // only process that opens the graph" would be false for nearly
        // every read.
        // Validated, not `selected_backend()`: a value that does not parse
        // must stop here rather than open some backend (#74).
        match validated_backend()? {
            BackendChoice::Daemon => {
                crate::daemon::lifecycle::ensure_daemon_for_routed_access(&self.root)?;
                let dk = graph::DaemonKuzuBackend::open(&self.root)?;
                self.backend_kind = BackendKind::DaemonKuzu(dk);
                // No local graph file to degrade from -- the daemon owns it, the
                // same reason the Neo4j arm returns None.
                Ok(None)
            }
            #[cfg(feature = "neo4j")]
            BackendChoice::Neo4j => {
                let neo = graph::Neo4jBackend::connect_from_env()?;
                self.backend_kind = BackendKind::Neo4j(neo);
                Ok(None)
            }
            #[cfg(not(feature = "neo4j"))]
            BackendChoice::Neo4j => {
                anyhow::bail!("neo4j backend requested but binary compiled without `neo4j` feature")
            }
            BackendChoice::Kuzu => {
                let (kb, reason) = open_kuzu_with_retry(
                    || self.open_reader_or_degrade(),
                    || graph::lock_probe::probe_graph_lock(&self.db_path, ProbeFor::Read),
                    std::time::Duration::from_secs(3),
                )?;
                self.backend_kind = BackendKind::Kuzu(kb);
                Ok(reason)
            }
        }
    }

    /// A full reindex is the most expensive operation in the write
    /// protocol -- on a large repo it can legitimately run for many
    /// minutes. `daemon::writes::submit`'s timeout is a hard deadline (the
    /// daemon only answers once the whole index finishes), so a tight budget
    /// here would abort a *working* reindex partway and report it as a
    /// timeout.
    const DAEMON_FULL_REINDEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
    /// A scoped `index_files` call is normally a watcher-sized batch, so a
    /// shorter budget still can't truncate real work but surfaces a dead
    /// daemon twice as fast.
    const DAEMON_SCOPED_INDEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

    /// Index all supported files in the project, building the graph.
    /// Skips files whose content hash matches the stored hash (incremental).
    pub fn index(&self) -> Result<IndexResult> {
        // Also checked in `init` (before the graph exists, which is the
        // load-bearing one). Kept here as the belt to that braces: found when
        // Codex spawned two `infigraph-mcp` servers rooted at
        // `~/GitHub.nosync` (57 sibling repos), because that config names no
        // project and the binary takes its root from the cwd. Indexing there
        // pulls every repo into one graph, with each project's own ignore
        // rules out of scope because the root sits above all of them.
        crate::daemon::ensure_watchable_root(&self.root)?;
        if self.delegates_whole_index_to_daemon() {
            return self.index_via_daemon(None, Self::DAEMON_FULL_REINDEX_TIMEOUT);
        }
        let backend = self.backend().context("call init() first")?;
        self.index_via_backend(backend)
    }

    /// Whether `index()`/`index_files()` should hand the *entire* job to the
    /// daemon rather than parsing locally and letting the individual backend
    /// writes route themselves.
    ///
    /// Off by default. `DaemonKuzuBackend` implements `upsert_files_bulk`,
    /// `remove_file` and `resolve_calls` as real daemon-routed writes, so the
    /// ordinary `index_via_backend` path works under `DaemonKuzu` like any
    /// other backend -- and keeps the client's own `extractions` and
    /// `resolve_stats`, which the daemon-side path cannot return (see
    /// `index_via_daemon`).
    fn delegates_whole_index_to_daemon(&self) -> bool {
        self.is_daemon_backend() && index_via_daemon_mode_enabled()
    }

    /// Whether writes go through a daemon process instead of a connection
    /// this process owns. Callers use this to avoid holding
    /// `.infigraph/index.lock` across a daemon round-trip: the daemon
    /// acquires that same lock to serve any request, so a caller that holds
    /// it while waiting deadlocks.
    pub fn is_daemon_backend(&self) -> bool {
        matches!(self.backend_kind, BackendKind::DaemonKuzu(_))
    }

    /// Ask the daemon to do the indexing on its own write-mode connection.
    ///
    /// Opt-in via `INFIGRAPH_WATCH_INDEX_VIA_DAEMON=1` (see
    /// `delegates_whole_index_to_daemon`); `index_file` also uses it
    /// unconditionally, since `upsert_file` is still a Tier-3 stub.
    ///
    /// This never recurses: the daemon serves the request against its own
    /// `CodeIndex`, which is always `BackendKind::Kuzu` because `cmd_daemon`
    /// and `spawn_daemon` both strip `INFIGRAPH_BACKEND` from the daemon
    /// process's environment.
    fn index_via_daemon(
        &self,
        paths: Option<Vec<PathBuf>>,
        timeout: std::time::Duration,
    ) -> Result<IndexResult> {
        let request = crate::daemon_protocol::WriteRequest::Index { paths };
        let opts = crate::daemon::writes::WriteOpts {
            timeout,
            cancel: None,
            on_slot_wait: None,
        };
        match crate::daemon::writes::submit(&self.root, &request, opts)? {
            crate::daemon_protocol::WriteResult::Ok {
                total_files,
                indexed_files,
            } => Ok(IndexResult {
                total_files,
                indexed_files,
                // The daemon did the parsing and resolving on its side and
                // the protocol deliberately doesn't ship either back (see
                // WriteResult's doc comment) -- so these are genuinely
                // unavailable client-side, not defaults papering over a
                // failure.
                extractions: Vec::new(),
                resolve_stats: resolve::ResolveStats::default(),
                skipped_errors: Vec::new(),
            }),
            crate::daemon_protocol::WriteResult::Err { message } => Err(anyhow::anyhow!(message)),
            other => Err(anyhow::anyhow!(
                "unexpected WriteResult for Index: {other:?}"
            )),
        }
    }

    /// Import a SCIP index file into the graph. Thin wrapper matching
    /// index()/index_files()'s shape, so the daemon protocol has a single
    /// clean entry point rather than reaching for prism.backend() directly.
    pub fn import_scip(&self, scip_path: &Path) -> Result<crate::scip::ImportStats> {
        self.import_scip_enriched_at(scip_path, None)
    }

    /// `import_scip` that records which AST generation the enrichment
    /// started from -- see `GraphBackend::import_scip_index_enriched_at`.
    pub fn import_scip_enriched_at(
        &self,
        scip_path: &Path,
        enriched_ast_generation: Option<i64>,
    ) -> Result<crate::scip::ImportStats> {
        let backend = self.backend().context("call init() first")?;
        backend.import_scip_index_enriched_at(scip_path, Some(&self.root), enriched_ast_generation)
    }

    /// Scans every file under `self.root`, hash-diffs against what the
    /// backend already has, and extracts only what changed. Does not write
    /// anything -- callers (both `index_via_backend` and the daemon drain's
    /// whole-project handling) own the upsert/resolve/prune steps, so this
    /// stays a pure "what needs work" computation reusable by both.
    pub(crate) fn scan_changed_files(
        &self,
        backend: &dyn graph::GraphBackend,
    ) -> Result<ScanResult> {
        let files = self.collect_files()?;
        let total = files.len();

        let existing_hashes = backend.get_file_hashes().unwrap_or_default();

        let ns = &self.namespace;
        let done = std::sync::atomic::AtomicUsize::new(0);
        // R4.3.1 (#77): a per-file failure (unreadable file, parser error)
        // must neither abort the run nor vanish -- it's collected and
        // reported. Expected skips (unchanged hash, no language pack for
        // the extension) are None: not errors, not worth reporting.
        let outcomes: Vec<Option<std::result::Result<FileExtraction, String>>> = files
            .par_iter()
            .map(|path| {
                let raw_rel = path
                    .strip_prefix(&self.root)
                    .ok()?
                    .to_string_lossy()
                    .replace('\\', "/");
                let rel_path = match ns {
                    Some(prefix) => format!("{}/{}", prefix, raw_rel),
                    None => raw_rel.clone(),
                };
                let source = match std::fs::read(path) {
                    Ok(s) => s,
                    Err(e) => return Some(Err(format!("{rel_path}: {e}"))),
                };
                let hash = {
                    let mut h = Sha256::new();
                    h.update(&source);
                    format!("{:x}", h.finalize())
                };
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let pct = n * 100 / total;
                let prev_pct = (n - 1) * 100 / total;
                if (pct / 25) > (prev_pct / 25) || n == total {
                    eprintln!("Parsing: {}/{} ({}%)", n, total, pct);
                }
                if existing_hashes.get(&rel_path).map(|s| s.as_str()) == Some(hash.as_str()) {
                    return None;
                }
                let pack = self.registry.for_file_with_content(&rel_path, &source)?;
                match extract::extract_file(&rel_path, &source, pack) {
                    Ok(extraction) => Some(Ok(extraction)),
                    Err(e) => Some(Err(format!("{rel_path}: {e}"))),
                }
            })
            .collect();
        let mut extractions = Vec::new();
        let mut skipped_errors = Vec::new();
        for outcome in outcomes.into_iter().flatten() {
            match outcome {
                Ok(extraction) => extractions.push(extraction),
                Err(reason) => skipped_errors.push(reason),
            }
        }

        let current_files: std::collections::HashSet<String> = files
            .iter()
            .filter_map(|p| {
                p.strip_prefix(&self.root).ok().map(|r| {
                    let raw = r.to_string_lossy().replace('\\', "/");
                    match ns {
                        Some(prefix) => format!("{}/{}", prefix, raw),
                        None => raw,
                    }
                })
            })
            .collect();
        let stale_files: Vec<String> = existing_hashes
            .keys()
            .filter(|k| !current_files.contains(k.as_str()))
            .cloned()
            .collect();

        Ok(ScanResult {
            total_files: total,
            extractions,
            stale_files,
            skipped_errors,
        })
    }

    /// Extracts `rel_paths` fresh from disk, unconditionally (no hash
    /// comparison -- the caller has already decided these need re-parsing).
    /// Used by the daemon drain for `Raw` queue entries.
    #[allow(dead_code)]
    pub(crate) fn extract_paths(&self, rel_paths: &[String]) -> Vec<FileExtraction> {
        rel_paths
            .par_iter()
            .filter_map(|rel_path| {
                let abs = self.root.join(rel_path);
                let source = std::fs::read(&abs).ok()?;
                let pack = self.registry.for_file_with_content(rel_path, &source)?;
                extract::extract_file(rel_path, &source, pack).ok()
            })
            .collect()
    }

    /// Backend-agnostic index path (used for Neo4j and future backends).
    fn index_via_backend(&self, backend: &dyn graph::GraphBackend) -> Result<IndexResult> {
        let scan = self.scan_changed_files(backend)?;
        let indexed = scan.extractions.len();

        // Before the write: the daemon resolves calls as part of it, and a
        // call must not resolve to a symbol that is about to be removed.
        if !scan.stale_files.is_empty() {
            eprintln!(
                "[index] pruning {} stale file(s) from graph",
                scan.stale_files.len()
            );
            for f in &scan.stale_files {
                let _ = backend.remove_file(f);
            }
        }

        let mut resolved_with_write = None;
        if !scan.extractions.is_empty() {
            eprintln!("Writing: {} files (backend bulk)", indexed);
            let write_start = std::time::Instant::now();
            resolved_with_write = backend.upsert_files_bulk_resolving(
                &scan.extractions,
                backend.get_file_hashes().unwrap_or_default().is_empty(),
                true,
            )?;
            eprintln!("Write complete: {}s", write_start.elapsed().as_secs());
        }

        // R4.3.1 (#77): failures are reported, never silently dropped --
        // the summary names the count and the first few offenders; all of
        // them ride in IndexResult.skipped_errors for the caller.
        if !scan.skipped_errors.is_empty() {
            eprintln!(
                "[index] skipped {} file(s) with errors:",
                scan.skipped_errors.len()
            );
            for err in scan.skipped_errors.iter().take(5) {
                eprintln!("[index]   {err}");
            }
            if scan.skipped_errors.len() > 5 {
                eprintln!("[index]   ... and {} more", scan.skipped_errors.len() - 5);
            }
        }

        // R3.3.5: reconcile the persistent dirty set (docs/DESIGN-hardening.md
        // §3.3.5) against what this hash-diff scan just found and wrote. Any
        // path a crashed watcher left dirty is naturally rediscovered here --
        // that's exactly what "changed since the graph's stored hash" means --
        // so any manual `infigraph index`/`ln` run drains it without needing
        // to special-case reading the dirty set before scanning. A no-op for
        // a namespaced remote-mode path, whose dirty-log entry (if any) was
        // recorded unprefixed by a local watcher; harmless, just misses the
        // reconciliation for that case.
        let mut reconciled: Vec<String> = scan.extractions.iter().map(|e| e.file.clone()).collect();
        reconciled.extend(scan.stale_files.iter().cloned());
        if !reconciled.is_empty() {
            let infigraph_dir = self.root.join(".infigraph");
            if let Err(e) = dirty::clear_dirty(&infigraph_dir, &reconciled) {
                eprintln!("[index] failed to reconcile dirty set: {e}");
            }
        }

        let resolve_start = std::time::Instant::now();
        if !scan.extractions.is_empty() {
            eprintln!("Resolving: calls + inheritance for {} files", indexed);
        }
        let resolve_stats = resolved_with_write
            .map_or_else(|| backend.resolve_calls(&scan.extractions, None), Ok)
            .unwrap_or_else(|e| {
                eprintln!("warning: call resolution failed: {e}");
                resolve::ResolveStats {
                    total_calls: 0,
                    resolved: 0,
                    unresolved: 0,
                    learned_resolved: 0,
                    inherits_resolved: 0,
                }
            });
        if !scan.extractions.is_empty() {
            eprintln!(
                "Resolve complete: {}s ({} resolved, {} unresolved)",
                resolve_start.elapsed().as_secs(),
                resolve_stats.resolved,
                resolve_stats.unresolved
            );
        }

        Ok(IndexResult {
            total_files: scan.total_files,
            indexed_files: indexed,
            extractions: scan.extractions,
            resolve_stats,
            skipped_errors: scan.skipped_errors,
        })
    }

    /// Get graph statistics.
    pub fn stats(&self) -> Result<graph::GraphStats> {
        self.backend().context("call init() first")?.stats()
    }

    /// Access the underlying graph store (for direct Kùzu queries).
    /// Returns None when using Neo4j backend or before init.
    pub fn store(&self) -> Option<&GraphStore> {
        match &self.backend_kind {
            BackendKind::Kuzu(kb) => Some(kb.inner()),
            _ => None,
        }
    }

    /// Access the graph backend (works for all backend types).
    /// Returns None only before init() / init_read_only().
    pub fn backend(&self) -> Option<&dyn graph::GraphBackend> {
        match &self.backend_kind {
            BackendKind::Kuzu(kb) => Some(kb),
            BackendKind::Uninit => None,
            #[cfg(feature = "neo4j")]
            BackendKind::Neo4j(neo) => Some(neo),
            BackendKind::DaemonKuzu(dk) => Some(dk),
        }
    }

    /// The embedded graph store behind this instance, when there is one.
    ///
    /// `None` for `Uninit`, and for the Neo4j and DaemonKuzu backends, which
    /// own no local `Database`. The daemon uses this to hand its read
    /// service the SAME store its write path uses -- there must be exactly
    /// one `Database` per graph file in a process, because a second handle
    /// cannot see the first's uncommitted WAL (#149).
    pub fn graph_store(&self) -> Option<std::sync::Arc<graph::GraphStore>> {
        match &self.backend_kind {
            BackendKind::Kuzu(kb) => Some(kb.store()),
            _ => None,
        }
    }

    /// For a full reindex of a worktree whose graph is shared with others:
    /// empties this worktree's view, and removes from the checkout what was
    /// built from it. The graph file stays, and so does every other
    /// worktree's view. Called on an open index, so a graph a dead writer
    /// left is recovered by the open, as for any index.
    ///
    /// `false`, with nothing touched, for a root that shares nothing:
    /// [`ops::wipe_before_full_reindex`] cleared that one before the open.
    ///
    /// Refuses, with the view as it was, when the graph is past a size
    /// guard. Emptying a view frees nothing in a file other views weigh on,
    /// so the writes that fill it again would all be refused.
    pub fn start_over_in_shared_graph(&mut self) -> Result<bool> {
        if !self.empty_view_in_shared_graph()? {
            return Ok(false);
        }
        ops::wipe_view_sidecars(&self.root.join(".infigraph"))
            .context("removing what was built from this worktree's view")?;
        Ok(true)
    }

    /// The graph's half of [`CodeIndex::start_over_in_shared_graph`]: this worktree's
    /// rows go, and what was built from them beside the checkout (vectors, the search
    /// cache, SCIP's scratch) stays. For the daemon, whose loop thread may be writing
    /// those files while a full reindex runs on another, and which brings the vectors
    /// in line with the refilled view when it is done, as it does after a rebuild of a
    /// graph of its own.
    pub fn empty_view_in_shared_graph(&mut self) -> Result<bool> {
        if !self.place.is_shared() {
            return Ok(false);
        }
        let store = self
            .graph_store()
            .context("the graph worktrees share is not open in this process")?;
        if let Err(guard) =
            graph::store_util::check_graph_growth_ratio(self.place.dir(), store.db_path())
        {
            anyhow::bail!(
                "{}the graph this worktree shares with its repository's other worktrees is \
                 past a size guard, and a full reindex of one worktree does not shrink it, so \
                 this worktree's view is left as it is. The guard said: {guard}. For a shared \
                 graph, raise the limit it names or run `infigraph restamp-baseline`; \
                 `infigraph rebuild` in one worktree is not the remedy here",
                graph::growth_gate::WRITE_REFUSED_PREFIX
            );
        }
        {
            let lock = store.write_lock()?;
            let conn = store.connection()?;
            let view = store.view_of(&self.root)?;
            store.clear_view(&conn, &lock, view)?;
        }
        Ok(true)
    }

    /// Access the language registry.
    pub fn registry(&self) -> &LanguageRegistry {
        &self.registry
    }

    /// Get the project root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Set a namespace prefix for multi-repo indexing into a shared DB.
    /// All file paths and symbol IDs will be prefixed with `{namespace}/`.
    pub fn set_namespace(&mut self, ns: &str) {
        self.namespace = Some(ns.to_string());
        // Mirror to the Neo4j backend so File nodes get f.repo = ns at write time.
        #[cfg(feature = "neo4j")]
        if let BackendKind::Neo4j(ref mut neo) = self.backend_kind {
            neo.set_write_namespace(ns);
        }
    }

    /// Scope Neo4j read queries to a single repo by its directory name.
    /// No-op for Kuzu (single-repo by design).
    #[cfg(feature = "neo4j")]
    pub fn set_repo_filter(&mut self, repo: &str) {
        if let BackendKind::Neo4j(ref mut neo) = self.backend_kind {
            neo.set_repo_filter(repo);
        }
    }

    /// Index (or re-index) a single file by its path on disk.
    /// Path may be absolute or relative to project root.
    pub fn index_file(&self, path: &Path) -> Result<()> {
        // `upsert_file` is a Tier-3 stub under DaemonKuzu, so route through
        // the daemon instead. There is no single-file `WriteRequest`
        // primitive, so this goes via the full `index_files` path -- a
        // little heavier than a bare `upsert_file` (it re-resolves calls),
        // but correct, and this method has no production caller today
        // (only the watcher's own server-side loop indexes single files,
        // and that never runs under DaemonKuzu).
        if self.is_daemon_backend() {
            return self
                .index_via_daemon(
                    Some(vec![path.to_path_buf()]),
                    Self::DAEMON_SCOPED_INDEX_TIMEOUT,
                )
                .map(|_| ());
        }
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            path.to_string_lossy().replace('\\', "/")
        };
        let abs = self.root.join(&rel);
        let source = std::fs::read(&abs).with_context(|| format!("read {}", abs.display()))?;
        let pack = self
            .registry
            .for_file_with_content(&rel, &source)
            .with_context(|| format!("no language for {rel}"))?;
        let extraction = extract::extract_file(&rel, &source, pack)?;
        self.backend()
            .context("call init() first")?
            .upsert_file(&extraction)
    }

    /// Index a batch of files by path, returning an IndexResult with all extractions.
    pub fn index_files(&self, paths: &[PathBuf]) -> Result<IndexResult> {
        let empty_result = || IndexResult {
            total_files: 0,
            indexed_files: 0,
            extractions: Vec::new(),
            skipped_errors: Vec::new(),
            resolve_stats: resolve::ResolveStats {
                total_calls: 0,
                resolved: 0,
                unresolved: 0,
                learned_resolved: 0,
                inherits_resolved: 0,
            },
        };

        if paths.is_empty() {
            return Ok(empty_result());
        }

        if self.delegates_whole_index_to_daemon() {
            return self.index_via_daemon(Some(paths.to_vec()), Self::DAEMON_SCOPED_INDEX_TIMEOUT);
        }

        let extractions: Vec<FileExtraction> = paths
            .par_iter()
            .filter_map(|path| {
                let rel = if path.is_absolute() {
                    path.strip_prefix(&self.root)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace('\\', "/")
                } else {
                    path.to_string_lossy().replace('\\', "/")
                };
                let abs = self.root.join(&rel);
                let source = std::fs::read(&abs).ok()?;
                let pack = self.registry.for_file_with_content(&rel, &source)?;
                extract::extract_file(&rel, &source, pack).ok()
            })
            .collect();

        let extractions = {
            let mut seen = std::collections::HashSet::new();
            extractions
                .into_iter()
                .filter(|e| seen.insert(e.file.clone()))
                .collect::<Vec<_>>()
        };

        let indexed = extractions.len();

        let backend = self.backend().context("call init() first")?;
        let mut resolved_with_write = None;
        if !extractions.is_empty() {
            let existing_hashes = backend.get_file_hashes().unwrap_or_default();
            // Every file named is written, changed or not: a caller names an
            // unchanged one to have its edges into a changed one redone.
            resolved_with_write = backend.upsert_files_bulk_resolving(
                &extractions,
                existing_hashes.is_empty(),
                false,
            )?;
        }
        let resolve_stats = resolved_with_write
            .map_or_else(|| backend.resolve_calls(&extractions, None), Ok)
            .unwrap_or_else(|e| {
                eprintln!("warning: call resolution failed: {e}");
                resolve::ResolveStats {
                    total_calls: 0,
                    resolved: 0,
                    unresolved: 0,
                    learned_resolved: 0,
                    inherits_resolved: 0,
                }
            });

        Ok(IndexResult {
            total_files: paths.len(),
            indexed_files: indexed,
            extractions,
            resolve_stats,
            // index_files feeds through extract_paths, whose silent
            // per-file drop is load-bearing for the dirty-set retry
            // semantics (R3.3.5) -- failure aggregation there is a
            // separate change, not defaulted-away data.
            skipped_errors: Vec::new(),
        })
    }

    /// Detect cross-language bridges (FFI, JNI, cgo, gRPC, P/Invoke, WASM, ctypes).
    pub fn detect_bridges(&self) -> Result<bridges::BridgeScanResult> {
        bridges::detect_bridges(&self.root)
    }

    /// Remove a deleted file from the graph.
    pub fn remove_file(&self, path: &Path) -> Result<()> {
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            path.to_string_lossy().replace('\\', "/")
        };
        self.backend()
            .context("call init() first")?
            .remove_file(&rel)
    }

    /// Remove all indexed files whose relative path starts with the given prefix.
    /// Handles directory removal where individual file Remove events may not fire.
    pub fn remove_files_by_prefix(&self, path: &Path) -> Result<usize> {
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            path.to_string_lossy().replace('\\', "/")
        };
        let prefix = if rel.ends_with('/') {
            rel
        } else {
            format!("{rel}/")
        };
        let backend = self.backend().context("call init() first")?;
        let in_view = backend.scope().holds("f");
        let rows = backend.raw_query(&format!(
            "MATCH (f:File) WHERE f.id STARTS WITH '{}' AND {in_view} RETURN f.id",
            prefix.replace('\'', "\\'")
        ))?;
        let count = rows.len();
        for row in &rows {
            if let Some(file_id) = row.first() {
                let _ = backend.remove_file(file_id);
            }
        }
        Ok(count)
    }

    fn collect_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        let walker =
            crate::ignore_rules::walk_builder(&self.root, crate::ignore_rules::Domain::Code)
                .build();

        for result in walker {
            let entry = match result {
                Ok(e) => e,
                Err(_) => continue,
            };
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let path = entry.path();
                let as_str = path.to_string_lossy();
                // Dependency lockfiles never enter the graph: machine-generated,
                // huge, and `index_manifests` already covers their manifests.
                if !crate::graph::store_util::is_lockfile(&as_str)
                    && self.registry.for_file(&as_str).is_some()
                {
                    files.push(path.to_path_buf());
                }
            }
        }
        Ok(files)
    }
}

pub struct IndexResult {
    pub total_files: usize,
    pub indexed_files: usize,
    pub extractions: Vec<FileExtraction>,
    pub resolve_stats: resolve::ResolveStats,
    /// Files that FAILED extraction (unreadable, parser error) --
    /// "<path>: <reason>" (R4.3.1, #77). Distinct from expected skips
    /// (unchanged hash, no language pack), which are not errors. A bad
    /// file never aborts the run and never disappears silently: it lands
    /// here for the caller to report.
    pub skipped_errors: Vec<String>,
}

/// The result of `CodeIndex::scan_changed_files`: everything that needs
/// work, without having written anything yet.
pub(crate) struct ScanResult {
    pub total_files: usize,
    pub extractions: Vec<FileExtraction>,
    pub stale_files: Vec<String>,
    /// "<path>: <reason>" per file that failed extraction (R4.3.1).
    pub skipped_errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test for a data-loss bug: `CodeIndex::init()` used to
    /// treat every Kuzu open failure as corruption and wipe the graph --
    /// including plain lock contention from another live process (e.g. a
    /// running `infigraph watch`), destroying its data. `is_lock_contention_error`
    /// is the check that now distinguishes the two. A genuine two-OS-process
    /// reproduction isn't exercised here -- `Database::new()` doesn't
    /// conflict across two `CodeIndex` instances in the *same* process, only
    /// across separate processes, and this codebase deliberately avoids
    /// fork()-based tests given the tokio/rayon runtime state that would be
    /// undefined in a forked child (same reasoning as `scip_enrich_exit_message`
    /// in infigraph-cli's index.rs, which tests extracted logic rather than
    /// the full spawn path for the same class of reason).
    #[test]
    fn is_lock_contention_error_matches_kuzu_lock_message() {
        let err = anyhow::anyhow!(
            "failed to open kuzu db: IO exception: Could not set lock on file : /repo/.infigraph/graph"
        );
        assert!(is_lock_contention_error(&err));
    }

    #[test]
    fn is_lock_contention_error_does_not_match_genuine_corruption() {
        let err = anyhow::anyhow!(
            "failed to open kuzu db: Runtime exception: Database ID for temporary file \
             '/repo/.infigraph/graph.wal.checkpoint' does not match the current database."
        );
        assert!(
            !is_lock_contention_error(&err),
            "a genuine format/ID mismatch must still be treated as corruption and wiped"
        );
    }

    /// #140: lbug's storage-version refusal is "this build cannot read that
    /// graph" -- recognised on its own, and by none of the other classifiers.
    #[test]
    fn is_storage_version_mismatch_error_matches_lbug_header_message() {
        let err = anyhow::anyhow!(
            "failed to open kuzu db: Runtime exception: Trying to read a database file with a \
             different version. Database file version: 44, Current build storage version: 43"
        );
        assert!(is_storage_version_mismatch_error(&err));
        assert!(!is_lock_contention_error(&err));
        assert!(!graph::store::is_transient_wal_open_race_error(&err));
    }

    /// A live writer's checkpoint makes a concurrent read-only open fail
    /// with lbug's own "retry later" message (sittir, 2026-09-02: every
    /// post-write read-only open in `infigraph index`, registration
    /// included, died on it seconds after the daemon accepted the write).
    /// It must be retried like lock contention and never read as
    /// corruption by the wipe-on-open recovery.
    #[test]
    fn checkpoint_in_progress_is_transient_not_corruption() {
        // lbug 0.23's wording, then the one before it.
        for state in [
            "checkpoint recovery is pending. If another process is checkpointing, retry after \
             it finishes",
            "checkpoint is in progress. Please retry later.",
        ] {
            let err = anyhow::anyhow!(
                "failed to open kuzu db (read-only): Runtime exception: Cannot open database in \
                 read-only mode while {state}"
            );
            assert!(graph::store::is_checkpoint_in_progress_error(&err), "{err}");
            assert!(is_transient_open_error(&err));
            assert!(graph::open_failure_is_not_corruption(&err));
            assert!(!is_lock_contention_error(&err));
        }
    }

    /// Every file under `dir`, by name, with its bytes: what must not change.
    fn dir_bytes(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                (e.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }

    /// An opener died inside the open, and the probe that decides the graph
    /// cannot finish. `CodeIndex::init` must refuse with the typed error,
    /// ask the probe exactly once, and leave every file as it was: no
    /// retry in place, no recovery attempt, no quarantine.
    #[test]
    fn an_undecided_probe_after_an_open_death_is_asked_once_and_quarantines_nothing() {
        use crate::probe::{test_seam, Probe};
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let infigraph_dir = root.join(".infigraph");
        std::fs::create_dir_all(&infigraph_dir).unwrap();
        drop(graph::GraphStore::open(&infigraph_dir.join(graph::names::STEM)).unwrap());
        std::fs::write(
            infigraph_dir.join(format!(
                "{}2147483600.1",
                graph::names::OPEN_SENTINEL_PREFIX
            )),
            r#"{"pid":2147483600,"started_at":1}"#,
        )
        .unwrap();
        let before = dir_bytes(&infigraph_dir);

        let guard = test_seam::force(Probe::Indeterminate);
        let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
        let err = ig.init().expect_err("an undecided probe refuses the open");

        assert!(
            graph::is_undecided_open(&err),
            "the refusal is the typed undecided error: {err:#}"
        );
        assert_eq!(guard.calls(), 1, "the probe is asked once per init");
        // The orphaned sentinel is swept into `open-deaths.log` before the
        // probe is asked, as every opener does; that is the only new file.
        let after = dir_bytes(&infigraph_dir);
        assert_eq!(
            after.get("code.kuzu"),
            before.get("code.kuzu"),
            "the graph is byte-identical"
        );
        assert!(
            after
                .keys()
                .all(|k| before.contains_key(k) || k == "open-deaths.log"),
            "nothing is quarantined or written beside the graph: {:?}",
            after.keys()
        );
    }

    #[test]
    fn is_storage_version_mismatch_error_does_not_match_genuine_corruption() {
        let err = anyhow::anyhow!(
            "failed to open kuzu db: Runtime exception: Database ID for temporary file \
             '/repo/.infigraph/graph.wal.checkpoint' does not match the current database."
        );
        assert!(
            !is_storage_version_mismatch_error(&err),
            "a genuine format/ID mismatch must still take the corruption path"
        );
    }

    // AIF3X-331 #36: open_kuzu_with_retry waits out a transient lock-contention
    // window (a watcher's per-reindex write) instead of hard-failing a reader.

    #[test]
    fn open_kuzu_retry_succeeds_after_transient_lock_contention() {
        use std::cell::Cell;
        // Fail with a lock error the first 3 attempts, then succeed — models a
        // reindex write that releases the lock a few polls in.
        let attempts = Cell::new(0);
        let result = open_kuzu_with_retry(
            || {
                let n = attempts.get() + 1;
                attempts.set(n);
                if n <= 3 {
                    Err(anyhow::anyhow!(
                        "failed to open kuzu db: IO exception: Could not set lock on file : /x/.infigraph/graph"
                    ))
                } else {
                    Ok(n)
                }
            },
            || graph::lock_probe::LockProbe::Unsupported,
            std::time::Duration::from_secs(2),
        );
        assert_eq!(
            result.unwrap(),
            4,
            "should retry past the transient lock window and succeed on the 4th open"
        );
    }

    #[test]
    fn open_kuzu_retry_retries_a_transient_wal_open_race_and_succeeds() {
        use std::cell::Cell;
        // A live writer mid-checkpoint can make a concurrent read-only open
        // transiently fail this way (the sittir self-graph incident,
        // 2026-08-31) -- must retry past it, not hard-fail immediately.
        let attempts = Cell::new(0);
        let result = open_kuzu_with_retry(
            || {
                let n = attempts.get() + 1;
                attempts.set(n);
                if n <= 2 {
                    Err(anyhow::anyhow!(
                        "failed to open kuzu db (read-only): Runtime exception: Corrupted wal \
                         file. Read out invalid WAL record type."
                    ))
                } else {
                    Ok(n)
                }
            },
            || graph::lock_probe::LockProbe::Unsupported,
            std::time::Duration::from_secs(2),
        );
        assert_eq!(
            result.unwrap(),
            3,
            "should retry past the transient WAL race and succeed once the writer's checkpoint finishes"
        );
    }

    #[test]
    fn open_kuzu_retry_does_not_retry_a_dead_holder_wal_corruption_message() {
        // unclean_shutdown_wal_holder's own bail (raised before Database::new
        // is ever called) is deliberately worded differently and is genuine,
        // already-diagnosed corruption -- must not be mistaken for the
        // transient live-writer race and retried away.
        let attempts = std::cell::Cell::new(0);
        let result: Result<()> = open_kuzu_with_retry(
            || {
                attempts.set(attempts.get() + 1);
                Err(anyhow::anyhow!(
                    "graph has an unreplayed WAL from process 1234, which is no longer running \
                     (unclean shutdown) -- refusing to open it directly"
                ))
            },
            || graph::lock_probe::LockProbe::Unsupported,
            std::time::Duration::from_secs(2),
        );
        assert!(result.is_err());
        assert_eq!(
            attempts.get(),
            1,
            "a dead-holder corruption message must not be retried"
        );
    }

    #[test]
    fn open_kuzu_retry_surfaces_error_after_budget() {
        // Persistent lock contention must still fail once the budget expires,
        // so a genuinely stuck holder doesn't hang forever.
        let attempts = std::cell::Cell::new(0);
        let start = std::time::Instant::now();
        let result: Result<()> = open_kuzu_with_retry(
            || {
                attempts.set(attempts.get() + 1);
                Err(anyhow::anyhow!(
                    "failed to open kuzu db: IO exception: Could not set lock on file : /x/.infigraph/graph"
                ))
            },
            || graph::lock_probe::LockProbe::Unsupported,
            std::time::Duration::from_millis(50),
        );
        assert!(
            result.is_err(),
            "persistent lock contention must eventually error"
        );
        assert!(is_lock_contention_error(&result.unwrap_err()));
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(50),
            "should have waited out the full budget before failing"
        );
        assert!(attempts.get() >= 2, "should have retried at least once");
    }

    #[test]
    fn open_kuzu_retry_does_not_retry_non_lock_errors() {
        // Genuine corruption must return immediately (no wasted backoff) so the
        // caller's wipe/rebuild path isn't delayed.
        let attempts = std::cell::Cell::new(0);
        let result: Result<()> = open_kuzu_with_retry(
            || {
                attempts.set(attempts.get() + 1);
                Err(anyhow::anyhow!(
                    "failed to open kuzu db: Runtime exception: Database ID mismatch (corrupt)"
                ))
            },
            || graph::lock_probe::LockProbe::Unsupported,
            std::time::Duration::from_secs(5),
        );
        assert!(result.is_err());
        assert_eq!(
            attempts.get(),
            1,
            "a non-lock (corruption) error must not be retried"
        );
    }

    /// Regression for the sittir fd leak: while the probe says the lock is
    /// still held, the retry loop must NOT call `open` again -- each losing
    /// lbug open leaks a file descriptor.
    #[test]
    fn open_kuzu_retry_does_not_reopen_while_probe_reports_locked() {
        let attempts = std::cell::Cell::new(0);
        let probes = std::cell::Cell::new(0);
        let result: Result<()> = open_kuzu_with_retry(
            || {
                attempts.set(attempts.get() + 1);
                Err(anyhow::anyhow!(
                    "failed to open kuzu db: IO exception: Could not set lock on file : /x/.infigraph/graph"
                ))
            },
            || {
                probes.set(probes.get() + 1);
                graph::lock_probe::LockProbe::Locked(Some(4242))
            },
            std::time::Duration::from_millis(80),
        );
        assert!(is_lock_contention_error(&result.unwrap_err()));
        assert_eq!(
            attempts.get(),
            1,
            "a held lock must be waited out via the probe, never by re-opening"
        );
        assert!(probes.get() >= 2, "the wait must actually poll the probe");
    }

    /// Once the probe reports the lock free, exactly one more real open is
    /// attempted (and succeeds here).
    #[test]
    fn open_kuzu_retry_reopens_once_when_probe_reports_free() {
        let attempts = std::cell::Cell::new(0);
        let probes = std::cell::Cell::new(0);
        let result = open_kuzu_with_retry(
            || {
                let n = attempts.get() + 1;
                attempts.set(n);
                if n == 1 {
                    Err(anyhow::anyhow!(
                        "failed to open kuzu db: IO exception: Could not set lock on file : /x/.infigraph/graph"
                    ))
                } else {
                    Ok(n)
                }
            },
            || {
                let n = probes.get() + 1;
                probes.set(n);
                if n < 3 {
                    graph::lock_probe::LockProbe::Locked(None)
                } else {
                    graph::lock_probe::LockProbe::Free
                }
            },
            std::time::Duration::from_secs(2),
        );
        assert_eq!(
            result.unwrap(),
            2,
            "second open must run right after the probe reports free"
        );
        assert_eq!(attempts.get(), 2);
        assert_eq!(probes.get(), 3);
    }

    /// Regression test for a second data-loss bug in the same area: a Kuzu
    /// open failure that isn't lock contention (e.g. a short read while a
    /// concurrent writer is mid-checkpoint) used to be wiped immediately with
    /// no retry, even though the underlying file becomes readable again the
    /// instant that writer finishes. `init()` destroyed a real repo's graph
    /// this way -- the open failed with "Cannot read from file... 0 bytes",
    /// not a lock message, so it fell straight through to `wipe_graph`.
    #[test]
    fn init_recovers_from_transient_open_failure_without_wiping() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        // Build a real graph with a marker symbol, then close it.
        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:marker::survived', id: 'marker::survived', name: 'survived', kind: 'function', \
                 file: 'marker.rs', start_line: 0, end_line: 0, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        let valid_bytes = std::fs::read(&db_path).unwrap();

        // Corrupt the file so the first open attempt fails, then heal it
        // shortly after -- well within init()'s 300ms retry delay -- to
        // simulate a concurrent writer that was mid-checkpoint.
        std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();
        let healer_path = db_path.clone();
        let healer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::fs::write(&healer_path, &valid_bytes).unwrap();
        });

        let registry = LanguageRegistry::new();
        let mut ig = CodeIndex::open(root, registry).unwrap();
        let result = ig.init();
        healer.join().unwrap();

        assert!(
            result.is_ok(),
            "init() should recover once the transient failure heals: {result:?}"
        );

        let backend = ig.backend().unwrap();
        let rows = backend
            .raw_query("MATCH (s:Symbol) WHERE s.id = 'marker::survived' RETURN s.id")
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "the pre-existing graph must survive a transient failure -- no wipe should occur"
        );
    }

    /// A single fixed-delay retry isn't enough for a slower concurrent writer
    /// (e.g. a large SCIP import still mid-checkpoint). Heal at ~600ms --
    /// past where a lone 300ms retry would already have given up and wiped,
    /// but within OPEN_RETRY_BACKOFF_MS's cumulative 200+500=700ms window --
    /// to prove the backoff schedule covers slower recoveries too.
    #[test]
    fn init_recovers_from_slower_transient_failure_via_backoff() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:marker::slow-heal', id: 'marker::slow-heal', name: 'slow_heal', kind: 'function', \
                 file: 'marker.rs', start_line: 0, end_line: 0, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        let valid_bytes = std::fs::read(&db_path).unwrap();

        std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();
        let healer_path = db_path.clone();
        let healer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            std::fs::write(&healer_path, &valid_bytes).unwrap();
        });

        let registry = LanguageRegistry::new();
        let mut ig = CodeIndex::open(root, registry).unwrap();
        let result = ig.init();
        healer.join().unwrap();

        assert!(
            result.is_ok(),
            "init() should recover via the backoff schedule: {result:?}"
        );

        let backend = ig.backend().unwrap();
        let rows = backend
            .raw_query("MATCH (s:Symbol) WHERE s.id = 'marker::slow-heal' RETURN s.id")
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "a slower-but-still-transient failure must not be wiped either"
        );
    }

    /// Companion to the test above: if the open failure is *not* transient
    /// (the file is durably corrupt, not just briefly unreadable), init()
    /// must still recover by wiping and rebuilding rather than looping
    /// forever or erroring out permanently.
    #[test]
    fn init_wipes_and_rebuilds_on_persistent_corruption() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:marker::wiped', id: 'marker::wiped', name: 'wiped', kind: 'function', \
                 file: 'marker.rs', start_line: 0, end_line: 0, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        // Corrupt permanently -- nothing heals this one.
        std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();

        let registry = LanguageRegistry::new();
        let mut ig = CodeIndex::open(root, registry).unwrap();
        let result = ig.init();

        assert!(
            result.is_ok(),
            "init() must recover from persistent corruption via wipe+rebuild: {result:?}"
        );
        let backend = ig.backend().unwrap();
        let rows = backend
            .raw_query("MATCH (s:Symbol) WHERE s.id = 'marker::wiped' RETURN s.id")
            .unwrap();
        assert_eq!(
            rows.len(),
            0,
            "persistent corruption should have been wiped, not silently ignored"
        );
    }

    /// lbug refuses a second read-write `Database` on a file this process
    /// already has open. That says nothing about the file, so `init` must not
    /// answer it with a wipe.
    #[test]
    fn init_refuses_a_graph_this_process_already_holds_instead_of_wiping_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);
        let holder = GraphStore::open(&db_path).unwrap();

        let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
        let err = ig.init().expect_err("a held graph must be refused");

        assert!(graph::store::lock_contention_in_chain(&err), "got: {err:#}");
        assert!(
            format!("{err:#}").contains("this process"),
            "must not blame another process: {err:#}"
        );
        let set_aside = std::fs::read_dir(root.join(".infigraph"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(crate::graph::names::CORRUPT_PREFIX)
            })
            .count();
        assert_eq!(set_aside, 0, "the held graph was quarantined");
        drop(holder);
    }

    fn set_aside_in(root: &Path) -> usize {
        std::fs::read_dir(root.join(".infigraph"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(crate::graph::names::CORRUPT_PREFIX)
            })
            .count()
    }

    /// A store that several worktrees share is refused to a checkout that opens it by
    /// itself. That is a rule, not a fault of the file: answering it with the recovery
    /// path would set every worktree's graph aside and serve an empty one.
    #[test]
    fn init_refuses_a_store_of_two_views_and_leaves_it_as_it_is() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("project");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);
        {
            let store = GraphStore::open(&db_path).unwrap();
            let lock = store.write_lock().unwrap();
            let conn = store.connection().unwrap();
            store.register_view(&conn, &lock, &root).unwrap();
            store.register_view(&conn, &lock, &other).unwrap();
        }

        let mut ig = CodeIndex::open(&root, LanguageRegistry::new()).unwrap();
        let started = std::time::Instant::now();
        let err = ig.init().expect_err("a store of two views must be refused");

        assert!(graph::is_several_views(&err), "got: {err:#}");
        assert!(format!("{err:#}").contains("2 worktree views"), "{err:#}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the refusal was retried as if it could pass: {:?}",
            started.elapsed()
        );
        assert_eq!(set_aside_in(&root), 0, "the shared store was quarantined");
        let store = GraphStore::open_read_only(&db_path).unwrap();
        let conn = store.connection().unwrap();
        assert_eq!(graph::views::ViewRegistry::load(&conn).unwrap().len(), 2);
    }

    /// The same for a graph a newer build wrote: it is whole, and this build must not
    /// touch it.
    #[test]
    fn init_refuses_a_graph_of_a_newer_schema_and_leaves_it_as_it_is() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);
        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query("MATCH (g:GraphMeta {id: 'singleton'}) SET g.schema_version = 99")
                .unwrap();
        }

        let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
        let err = ig.init().expect_err("a newer graph must be refused");

        assert!(format!("{err:#}").contains("newer infigraph"), "{err:#}");
        assert!(graph::open_failure_is_not_corruption(&err), "{err:#}");
        assert_eq!(set_aside_in(root), 0, "the newer graph was quarantined");
    }

    #[test]
    fn init_quarantines_instead_of_deleting_on_persistent_corruption() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:marker::quarantined', id: 'marker::quarantined', name: 'quarantined', kind: 'function', \
                 file: 'marker.rs', start_line: 0, end_line: 0, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        // Corrupt permanently -- nothing heals this one.
        std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();

        let registry = LanguageRegistry::new();
        let mut ig = CodeIndex::open(root, registry).unwrap();
        let result = ig.init();
        assert!(result.is_ok(), "init() must still recover: {result:?}");

        let infigraph_dir = root.join(".infigraph");
        let quarantine_dirs: Vec<_> = std::fs::read_dir(&infigraph_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(crate::graph::names::CORRUPT_PREFIX)
            })
            .collect();
        assert_eq!(
            quarantine_dirs.len(),
            1,
            "exactly one quarantine dir must exist after a persistent-corruption wipe"
        );
        let quarantined_content = std::fs::read(quarantine_dirs[0].path()).unwrap_or_default();
        assert_eq!(
            quarantined_content, b"not a valid kuzu database file at all",
            "the quarantined file must preserve the exact corrupt content, not be re-created empty"
        );
        drop(ig); // lbug allows one writer per file in a process
        assert!(
            !db_path.exists() || GraphStore::open(&db_path).is_ok(),
            "the live db_path must either be gone or be the freshly rebuilt, openable database \
             -- never the old corrupt content left in place"
        );
    }

    /// Regression test for #140: a graph written by a binary on a
    /// *different lbug storage version* is neither transient nor corrupt --
    /// it is a perfectly good graph this build simply cannot read. `init()`
    /// used to take the corruption branch anyway (retry, quarantine, wipe,
    /// rebuild, `Ok(())`) and serve an empty graph back as healthy. It must
    /// refuse loudly instead, naming both versions, and leave the file
    /// byte-for-byte untouched -- no wipe, no quarantine pool entry.
    #[test]
    fn init_refuses_a_graph_from_a_different_storage_version_instead_of_wiping_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:marker::foreign-version', id: 'marker::foreign-version', name: 'foreign', kind: 'function', \
                 file: 'marker.rs', start_line: 0, end_line: 0, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }

        // Re-stamp the on-disk header with a storage version this build
        // cannot read (one past its own), exactly as a graph left behind by
        // a newer `infigraph` would look to this binary.
        let current = kuzu::get_storage_version();
        let foreign = current + 1;
        let mut bytes = std::fs::read(&db_path).unwrap();
        assert_eq!(&bytes[..4], b"LBUG", "unexpected database header layout");
        assert_eq!(
            u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            current,
            "header must carry this build's storage version before re-stamping"
        );
        bytes[4..12].copy_from_slice(&foreign.to_le_bytes());
        std::fs::write(&db_path, &bytes).unwrap();

        let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
        let err = ig
            .init()
            .expect_err("a storage-version mismatch must be refused, not wiped and rebuilt");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&foreign.to_string()) && msg.contains(&current.to_string()),
            "the refusal must name both the file's and this build's storage version: {msg}"
        );

        assert_eq!(
            std::fs::read(&db_path).unwrap(),
            bytes,
            "the graph file must be left byte-for-byte untouched"
        );
        let quarantined: Vec<_> = std::fs::read_dir(root.join(".infigraph"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(crate::graph::names::CORRUPT_PREFIX)
            })
            .collect();
        assert!(
            quarantined.is_empty(),
            "a version mismatch is not corruption evidence -- nothing may be quarantined"
        );
    }

    /// Regression test (adversarial review of R3.1.4): `init()`'s own
    /// wipe-and-rebuild recovery (used above) independently retries,
    /// quarantines, and rebuilds a persistently-unopenable graph -- but
    /// never checked the crash-loop marker or recorded an attempt. A
    /// restarted daemon reaching this path on its first queued write (before
    /// any *read* ever creates the sentinel `open_read_only_or_degrade`'s
    /// breaker watches) could repeat the crash-restart-rebuild cascade
    /// forever without ever tripping it.
    #[test]
    fn init_trips_the_crash_loop_breaker_after_repeated_wipe_and_rebuild_cycles() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        // The first two persistent-corruption-then-init cycles must each
        // recover normally, exactly as `init_quarantines_instead_of_deleting_on_persistent_corruption`
        // exercises in isolation -- CRASH_LOOP_THRESHOLD is 2.
        for cycle in 0..2 {
            {
                let _store = GraphStore::open(&db_path).unwrap();
            }
            std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();

            let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
            let result = ig.init();
            assert!(
                result.is_ok(),
                "cycle {cycle}: the first two wipe-and-rebuild cycles must still recover: {result:?}"
            );
        }

        // A third occurrence within the crash-loop window must be refused
        // instead of wiping and rebuilding yet again.
        {
            let _store = GraphStore::open(&db_path).unwrap();
        }
        std::fs::write(&db_path, b"not a valid kuzu database file at all").unwrap();

        let mut ig = CodeIndex::open(root, LanguageRegistry::new()).unwrap();
        let err = ig
            .init()
            .expect_err("a third auto-rebuild within the crash-loop window must be refused");
        assert!(
            err.to_string().contains("crash-loop"),
            "must be the distinct crash-loop wording, not another silent wipe-and-rebuild: {err}"
        );
    }

    /// `open_local_kuzu_at` is what the daemon's own full-reindex handler
    /// uses to build its rebuild copy -- it must ALWAYS open a plain, local
    /// Kuzu backend, never route through the daemon protocol, regardless of
    /// what `INFIGRAPH_BACKEND` happens to be set to in this process's own
    /// environment (the daemon's own env has `INFIGRAPH_BACKEND=daemon` set,
    /// since that's how it was told to run as one -- routing its own
    /// internal rebuild back through itself would be circular and would
    /// hang, since nothing would be listening for that self-submitted
    /// request in time).
    #[test]
    fn open_local_kuzu_at_ignores_daemon_backend_env_and_uses_a_custom_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();

        let custom_db_path = root
            .join(".infigraph")
            .join(crate::graph::names::REBUILDING);
        let default_db_path = root.join(".infigraph").join(crate::graph::names::STEM);

        std::env::set_var("INFIGRAPH_BACKEND", "daemon");
        let registry = LanguageRegistry::new();
        let prism = CodeIndex::open_local_kuzu_at(root, registry, custom_db_path.clone()).unwrap();
        std::env::set_var(crate::BACKEND_ENV, crate::LOCAL_BACKEND);

        assert!(
            !prism.is_daemon_backend(),
            "must always open plain Kuzu, never route through the daemon protocol"
        );
        assert!(
            custom_db_path.exists(),
            "backend should have created its database at the custom path"
        );
        assert!(
            !default_db_path.exists(),
            "must not touch the default .infigraph/graph path"
        );

        // Confirm it's genuinely usable, not just constructed.
        let backend = prism.backend().unwrap();
        assert!(backend.get_file_hashes().unwrap().is_empty());
    }
}

#[cfg(test)]
mod extensioned_db_lock_tests {
    use super::*;

    /// A wipe must exclude a writer holding the database's own lock. For a
    /// database with an extension (`x.kuzu`) the lock is `x.kuzu.lock`;
    /// `with_extension("lock")` named `x.lock`, which nobody holds, so the
    /// wipe went ahead under a live writer.
    #[test]
    fn a_wipe_waits_for_the_lock_of_a_database_with_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.kuzu");
        std::fs::write(&db, b"x").unwrap();
        let _writer = lockfile::acquire(
            &graph::db_lock_path(&db),
            "writer",
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert!(
            CodeIndex::wipe_graph(&db).is_err(),
            "the wipe took no lock the writer holds"
        );
        assert!(db.exists(), "a refused wipe destroys nothing");
    }
}
