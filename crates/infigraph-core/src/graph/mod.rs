mod backend;
pub mod compaction;
pub mod complete;
pub mod cozo_store;
pub mod daemon_kuzu_backend;
pub mod edge_census;
pub mod gate;
pub mod gated;
pub(crate) mod growth_gate;
pub mod id_scheme;
mod kuzu_backend;
pub mod lock_probe;
pub mod migrate;
pub mod names;
#[cfg(feature = "neo4j")]
mod neo4j_backend;
pub mod observe;
pub mod parquet_loader;
mod queries;
pub mod query_exec;
pub mod remote_exec;
pub mod rows;
pub(crate) mod schema;
mod scip_carry;
pub mod scope;
mod session_store;
pub(crate) mod shared;
pub mod store;
mod store_bench;
mod store_bulk;
mod store_parquet;
pub(crate) mod store_util;
mod store_write;
pub mod symbol_text;
pub mod test_templates;
pub mod trace;
pub mod view_map;
pub(crate) mod view_share;
pub mod views;

pub use backend::{
    filter_dead_code_candidates, filter_dead_code_candidates_in, find_dead_code, CallsServiceEdge,
    Concern, CrossServiceEdgeCandidate, GraphBackend, ResolvesToEdge, TaintFlowEdge,
    DEAD_CODE_ENTRY_POINTS,
};
pub use cozo_store::CozoStore;
pub use daemon_kuzu_backend::DaemonKuzuBackend;
pub use kuzu_backend::KuzuBackend;
// The daemon's read service serves from a bare `Arc<GraphStore>`; this is
// how it reaches `raw_query`'s transaction-control handling without one.
pub(crate) use kuzu_backend::is_transaction_control;
pub(crate) use kuzu_backend::raw_query_on;
#[cfg(feature = "neo4j")]
pub use neo4j_backend::Neo4jBackend;
pub use queries::{
    format_skeleton, ApiSymbol, ArchitectureStats, BranchInfo, ComplexityRow, CoverageRow,
    DeadCodeRow, ExampleTest, FileDeps, FileHotspot, GraphQuery, HierarchyNode, HubFunction,
    ImpactRow, KindCount, LanguageCount, ReferenceRow, SkeletonSymbol, SymbolDetail, SymbolMeta,
    SymbolRow, SymbolWithDocstring, TestContext, TestCoverage, TestTarget, TypeHierarchy,
};
pub use schema::{add_views_where_missing, KEYED_NODE_TABLES, SCHEMA_VERSION, SCOPED_NODE_TABLES};
pub use scope::Scope;
pub use session_store::{
    caller_key, owner_of, record_id, session_key, EmbeddingSweep, Owner, Scan, SessionData,
    SessionStore, Skipped, SESSION_ENV_VARS,
};
pub use store::{
    db_lock_path, is_checkpoint_in_progress_error, is_lock_contention_error, is_refused_open,
    is_storage_version_mismatch_error, is_transient_open_error, is_transient_wal_open_race_error,
    is_undecided_open, lbug_checkpoint_lock_holders, lbug_checkpoint_lock_paths,
    lock_contention_context, non_corruption_open_context, open_failure_is_not_a_fault,
    open_failure_is_not_corruption, other_live_graph_holder, remove_wal_family, rw_database_stats,
    storage_version_mismatch_context, unclean_shutdown_wal_holder, validate_db_file,
    wal_family_paths, DegradeReason, GraphCorruption, GraphStats, GraphStore, RwDatabaseStats,
    UndecidedOpen, WriteLock,
};
pub use store_util::stamp_healthy_graph_size;
pub use test_templates::{test_templates_for, TestTemplate};
pub use views::is_several_views;

// Graph-store tunables. The `settings!` field pattern has no attribute
// capture, so per-field docs live on each accessor instead:
// - growth_max_ratio: runaway-growth circuit breaker
//   (`store_util::graph_growth_max_ratio`, #100)
// - growth_min_bytes: size below which the growth_max_ratio breaker never
//   refuses, 0 disables (`store_util::graph_growth_min_bytes`). A baseline
//   stamped after a project's first write can be a few hundred KB, which put
//   the 10x trip point at a few MB of ordinary indexing.
// - checkpoint_idle_secs: how long a WAL must sit unwritten before the
//   daemon folds it into the base image, 0 disables
//   (`GraphStore::checkpoint_if_idle`, #149)
// - max_bytes: absolute ceiling on the live graph (+ its WAL), 0 disables
//   (`store_util::graph_max_bytes`, #153). Unlike growth_max_ratio this is
//   not relative to a baseline and applies even before one is recorded --
//   the ratio guard is only consulted between operations, so a single
//   runaway operation can overshoot it by orders of magnitude.
// - copy_retry_max_batch_multiple: how many times a COPY retry loop may
//   re-spend its own batch before falling back, 0 disables
//   (`store_util::copy_retry_max_batch_multiple`, #157). Bounds one loop,
//   where growth_max_ratio/max_bytes bound the whole store.
// - quarantine_max_bytes: corrupt-base-image byte cap, 0 disables
//   (`quarantine::quarantine_max_bytes`, R7.3 / #100)
// - slow_lock_ms: slow-acquire recording threshold
//   (`lockfile::slow_wait_threshold`)
// - doc_hnsw_threshold: combined-docs HNSW build threshold; also readable
//   by its pre-macro upstream name `INFIGRAPH_DOC_HNSW_THRESHOLD`
//   (`infigraph-docs` `combined_hnsw_threshold`)
// - compaction: opt-in automatic rebuild once dead space accumulates
//   (`graph::compaction`, #183). Off by default: on would have the daemon
//   take the single-writer lock for a full reindex unasked.
// - compaction_drift_ratio: how far a table's pages-per-row may drift above
//   its post-rebuild baseline before a rebuild is due. Measured churn
//   reached 4.05x with rows flat, so 3 fires while churn is still climbing
//   rather than after it plateaus.
// - compaction_escalate_pct: percent of `growth_max_ratio` at which a
//   rebuild is forced regardless of idleness -- being refused blocks all
//   indexing, so an interruption is the lesser harm. A percentage, not an
//   absolute, so raising the cap keeps the same relative distance.
// - shared_worktrees: the worktrees of one git repository keep one graph, in
//   the repository's own directory, each as a view of it (`place`). Read
//   from the main worktree's config, so a repository has one answer. Off by
//   default. Until a daemon serves several worktrees it takes effect only
//   in a process that opens graphs itself (`INFIGRAPH_BACKEND=kuzu`): a
//   process routed through a daemon, and the daemon, keep the checkout's
//   own graph, so one worktree can have both and they are not the same
//   graph.
crate::settings! {
    graph {
        growth_max_ratio: u64 = 10,
        growth_min_bytes: u64 = 128 * 1024 * 1024,
        max_bytes: u64 = 8 * 1024 * 1024 * 1024,
        checkpoint_idle_secs: u64 = 5,
        copy_retry_max_batch_multiple: u64 = 8,
        quarantine_max_bytes: u64 = 1024 * 1024 * 1024,
        slow_lock_ms: u64 = 2000,
        #[legacy = "INFIGRAPH_DOC_HNSW_THRESHOLD"]
        doc_hnsw_threshold: u64 = 200_000,
        compaction: crate::settings::Toggle = crate::settings::Toggle(false),
        compaction_drift_ratio: u64 = 3,
        compaction_escalate_pct: u64 = 50,
        shared_worktrees: crate::settings::Toggle = crate::settings::Toggle(false),
    }
}

pub fn schema_ddl() -> Vec<&'static str> {
    let mut all: Vec<&str> = schema::CREATE_SCHEMA.to_vec();
    all.extend_from_slice(schema::MIGRATIONS);
    all
}

pub fn cozo_schema_ddl() -> Vec<&'static str> {
    cozo_store::cozo_schema_ddl()
}
