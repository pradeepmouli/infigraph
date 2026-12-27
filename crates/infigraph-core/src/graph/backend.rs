use std::collections::HashMap;

use anyhow::Result;

use super::scope::Scope;

use std::path::Path;

use crate::learned::LearnedStore;
use crate::manifest::ManifestResult;
use crate::model::FileExtraction;
use crate::path_scope::PathScope;
use crate::resolve::ResolveStats;
use crate::scip::ImportStats;
use crate::structured::{IngestResult, SchemaMeta};

use super::{
    ApiSymbol, ArchitectureStats, BranchInfo, ComplexityRow, DeadCodeRow, FileDeps, GraphStats,
    ImpactRow, ReferenceRow, SymbolDetail, SymbolMeta, SymbolRow, SymbolWithDocstring, TestContext,
    TestCoverage, TypeHierarchy,
};

/// A single detected dynamic-URL/route match, to be written as a
/// `CALLS_SERVICE` edge from the calling symbol to the matched route
/// handler.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CallsServiceEdge {
    pub symbol_id: String,
    pub target_id: String,
    pub method: String,
    pub path: String,
}

/// One detected taint flow, to be written as a `TAINT_FLOW` self-edge on
/// the symbol the flow was found in. Only the four properties the edge
/// actually stores travel here -- the richer `taint::TaintFlow` keeps the
/// file, line numbers, category and sanitizer for reporting.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaintFlowEdge {
    pub symbol_id: String,
    pub source_kind: String,
    pub sink_kind: String,
    pub path: String,
}

/// A code-smell/concern match, to be written as a `Concern` node linked to
/// its symbol via `HAS_CONCERN`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Concern {
    pub symbol_id: String,
    pub kind: String,
    pub detail: String,
}

/// A resolved dynamic-dispatch/reflection site, to be written as a
/// `RESOLVES_TO` edge from the calling symbol to its resolved target.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResolvesToEdge {
    pub caller_symbol: String,
    pub target: String,
    pub mechanism: String,
    pub config_source: String,
}

/// One candidate cross-service edge: an ExternalService target node to
/// MERGE (idempotent — safe to run group_link repeatedly) plus the
/// CALLS_SERVICE edge to CREATE if it doesn't already exist. The
/// existence check and the two writes all happen inside the backend
/// implementation, not the caller — this is why the read (the existence
/// check) is safe to route through the same daemon call as the writes:
/// server-side, it runs against the real connection, not the wrapper's
/// read-only one.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CrossServiceEdgeCandidate {
    pub target_id: String,
    pub target_name: String,
    pub docstring: String,
    pub caller_symbol_id: String,
    pub method: String,
    pub path: String,
    pub target_service: String,
    /// "http", "grpc", or "package" -- lets a CALLS_SERVICE edge be
    /// distinguished from HTTP/gRPC/shared-package traffic without parsing
    /// `method`. Matches the `protocol` column CALLS_SERVICE was given for
    /// exactly this purpose (see graph/schema.rs).
    pub protocol: String,
}

/// Backend-agnostic graph storage interface.
///
/// KuzuBackend wraps the existing embedded Kùzu store (local mode).
/// Neo4jBackend (Phase 2) connects to a sidecar via Bolt (remote mode).
/// All methods are synchronous — async backends use internal `block_on`.
pub trait GraphBackend: Send + Sync {
    // ── Lifecycle / metadata ─────────────────────────────────────────

    /// The view this handle reads and writes. A backend value is a handle for one view:
    /// every method below answers for it, and a caller that writes its own statement
    /// for [`raw_query`](Self::raw_query) takes its predicates from here. A backend whose
    /// graph has no `views` column returns [`Scope::UNSCOPED`].
    fn scope(&self) -> Scope;

    fn stats(&self) -> Result<GraphStats>;
    fn get_file_hashes(&self) -> Result<HashMap<String, String>>;
    fn get_all_symbols(&self) -> Result<Vec<(String, String, String, String)>>;

    // ── Read: symbol queries ─────────────────────────────────────────

    fn symbols_in_file(&self, file: &str) -> Result<Vec<SymbolRow>>;
    fn find_symbol_by_id(&self, id: &str) -> Result<Option<SymbolDetail>>;
    fn symbols_in_range(&self, file: &str, start: u32, end: u32) -> Result<Vec<SymbolDetail>>;
    fn skeleton(&self, file: &str) -> Result<String>;

    // ── Read: graph traversal ────────────────────────────────────────

    /// All ordinary symbol relationships. Exports and visualizations use the
    /// same list so a new relationship cannot disappear in one format.
    /// Each tuple is (relationship kind, source symbol ID, target symbol ID).
    fn symbol_relationships(&self) -> Result<Vec<(String, String, String)>> {
        let mut edges = Vec::new();
        for &table in super::schema::SYMBOL_EDGE_TABLES {
            let in_view = self.scope().holds_all(&["a", "r"]);
            for row in self.raw_query(&format!(
                "MATCH (a:Symbol)-[r:{table}]->(b:Symbol) WHERE {in_view} RETURN a.id, b.id"
            ))? {
                if row.len() >= 2 {
                    edges.push((table.to_owned(), row[0].clone(), row[1].clone()));
                }
            }
        }
        Ok(edges)
    }

    fn callers_of(&self, symbol_id: &str) -> Result<Vec<String>>;
    fn callees_of(&self, symbol_id: &str) -> Result<Vec<String>>;

    /// Callers of `symbol_id`, optionally excluding test symbols.
    /// When `include_tests` is true this is equivalent to `callers_of`.
    /// Test symbols are those extracted with `SymbolKind::Test` (see
    /// `extract::entities::is_test_by_name_and_path` / `is_test_by_docstring`),
    /// stored as `kind = 'Test'` on the node. Built on `raw_query` so both the
    /// Kuzu and Neo4j backends inherit it without a bespoke impl — the `kind`
    /// filter is plain Cypher supported by both.
    fn callers_of_filtered(&self, symbol_id: &str, include_tests: bool) -> Result<Vec<String>> {
        if include_tests {
            return self.callers_of(symbol_id);
        }
        let in_view = self.scope().holds_all(&["target", "r"]);
        let query = format!(
            "MATCH (caller:Symbol)-[r:CALLS|INJECTS_DEPENDENCY|REGISTERS_MIDDLEWARE]->(target:Symbol) \
             WHERE {} AND caller.kind <> 'Test' AND {in_view} RETURN caller.id",
            self.scope().id_is_for("Symbol", "target", symbol_id)
        );
        Ok(self
            .raw_query(&query)?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect())
    }

    /// Callees of `symbol_id`, optionally excluding test symbols.
    /// When `include_tests` is true this is equivalent to `callees_of`.
    fn callees_of_filtered(&self, symbol_id: &str, include_tests: bool) -> Result<Vec<String>> {
        if include_tests {
            return self.callees_of(symbol_id);
        }
        let in_view = self.scope().holds_all(&["source", "r"]);
        let query = format!(
            "MATCH (source:Symbol)-[r:CALLS]->(callee:Symbol) \
             WHERE {} AND callee.kind <> 'Test' AND {in_view} RETURN callee.id",
            self.scope().id_is_for("Symbol", "source", symbol_id)
        );
        Ok(self
            .raw_query(&query)?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect())
    }
    fn branches_of(&self, symbol_id: &str) -> Result<Vec<BranchInfo>>;
    fn transitive_impact(&self, id: &str, max_depth: u32) -> Result<Vec<ImpactRow>>;
    fn find_all_references(&self, id: &str) -> Result<Vec<ReferenceRow>>;
    fn cross_cutting_for(&self, id: &str) -> Result<Vec<(String, String)>>;

    /// Other Method symbols declared on the same class/interface as `symbol_id`
    /// (siblings), excluding `symbol_id` itself. Method ids are class-scoped
    /// (`file::Class::method`, see extract/entities.rs's find_parent_class) —
    /// this derives the `file::Class::` prefix from `symbol_id` and matches
    /// other Method ids sharing it, entirely from the id string, no extra
    /// Symbol.parent lookup needed. Returns an empty vec (not an error) when
    /// `symbol_id` isn't class-scoped (only one `::`, e.g. a free function) —
    /// there is no "interface" to expand in that case.
    ///
    /// Used to warn callers of `transitive_impact`/`trace_callers` when a
    /// single-method query would silently under-report the true blast radius
    /// of changing the whole interface: querying one method's callers misses
    /// every caller that goes through a sibling method on the same
    /// class/interface (see docs/DESIGN-interface-blast-radius.md).
    fn sibling_methods_of(&self, symbol_id: &str) -> Result<Vec<String>> {
        let Some(prefix_end) = symbol_id.rfind("::") else {
            return Ok(Vec::new());
        };
        let prefix = &symbol_id[..=prefix_end + 1]; // include trailing "::"
        if prefix.matches("::").count() < 2 {
            // Only "file::method" — not class-scoped, nothing to expand.
            return Ok(Vec::new());
        }
        let in_view = self.scope().holds("m");
        let query = format!(
            "MATCH (m:Symbol) WHERE m.id STARTS WITH '{}' AND m.kind = 'Method' \
             AND m.id <> '{}' AND {in_view} RETURN m.id",
            prefix.replace('\'', "\\'"),
            symbol_id.replace('\'', "\\'")
        );
        Ok(self
            .raw_query(&query)?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect())
    }

    // ── Read: aggregate queries ──────────────────────────────────────

    fn get_api_surface(&self) -> Result<Vec<ApiSymbol>>;

    /// `get_api_surface`, optionally excluding test symbols.
    /// When `include_tests` is true this is equivalent to `get_api_surface`.
    ///
    /// For languages where `visibility` is derived from naming convention
    /// rather than a real access modifier (e.g. Python: any non-underscore
    /// name is "public"), every non-underscore test helper and e2e fixture
    /// otherwise qualifies as "public" too, swamping the real API surface
    /// (observed: 3795/5718 symbols in a FastAPI repo, almost all under
    /// app/test/). Filtered here in Rust rather than duplicating a `kind <>
    /// 'Test'` clause across every backend's own query dialect.
    fn get_api_surface_filtered(&self, include_tests: bool) -> Result<Vec<ApiSymbol>> {
        let surface = self.get_api_surface()?;
        if include_tests {
            return Ok(surface);
        }
        Ok(surface.into_iter().filter(|s| s.kind != "Test").collect())
    }
    fn get_file_deps(&self, file: &str) -> Result<FileDeps>;
    fn get_type_hierarchy(&self, id: &str, max_depth: u32) -> Result<TypeHierarchy>;
    fn get_test_coverage(&self) -> Result<TestCoverage>;
    fn generate_test_context(
        &self,
        file_filter: Option<&str>,
        limit: usize,
        test_type: Option<&str>,
    ) -> Result<TestContext>;

    // ── Read: raw query ──────────────────────────────────────────────

    fn raw_query(&self, query: &str) -> Result<Vec<Vec<String>>>;

    /// How many worktree views this handle's store holds. One, until worktrees share a
    /// store: the backend that keeps the view registry overrides this.
    fn views_in_store(&self) -> usize {
        1
    }

    /// Run Cypher a caller wrote (the query tools), for this handle's view: see
    /// [`prepare_caller_cypher`](super::scope::prepare_caller_cypher). Statements this
    /// crate builds carry their scope already and go through [`raw_query`](Self::raw_query).
    fn caller_query(&self, cypher: &str) -> Result<Vec<Vec<String>>> {
        let prepared =
            super::scope::prepare_caller_cypher(cypher, self.scope(), self.views_in_store())?;
        self.raw_query(&prepared)
    }

    /// Return all symbols with 7 columns in fixed order:
    /// [id, name, kind, file, docstring, start_line, end_line].
    /// Used by search to build BM25 index + display results.
    /// Default impl uses raw_query (safe for Kuzu where column order matches RETURN order).
    fn get_symbols_for_search(&self) -> Result<Vec<Vec<String>>> {
        let in_view = self.scope().holds("s");
        self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.name, s.kind, s.file, s.docstring, s.start_line, s.end_line"
        ))
    }

    // ── Phase-2: backend-agnostic query methods ──────────────────────

    fn symbol_metadata(&self, id: &str) -> Result<Option<SymbolMeta>>;
    fn get_complexity_ranking(&self, file_filter: Option<&str>) -> Result<Vec<ComplexityRow>>;
    fn list_indexed_files(&self) -> Result<Vec<String>>;
    fn find_uncalled_symbols(&self) -> Result<Vec<DeadCodeRow>>;
    fn get_architecture_stats(&self) -> Result<ArchitectureStats>;
    fn symbols_with_docstring(
        &self,
        kind_filter: Option<&[&str]>,
    ) -> Result<Vec<SymbolWithDocstring>>;
    fn upsert_similar_edge(&self, id_a: &str, id_b: &str, score: f32) -> Result<()>;

    // ── Write ────────────────────────────────────────────────────────

    /// Insert a single file extraction (delete existing + insert).
    fn upsert_file(&self, extraction: &FileExtraction) -> Result<()>;

    /// Bulk write: delete stale data for given files, bulk-load all
    /// extractions, and upsert folder hierarchy. Owns the full
    /// delete-stale → bulk-insert → folders pipeline.
    /// `existing_hashes` being empty signals a fresh index (no deletes needed).
    fn upsert_files_bulk(
        &self,
        extractions: &[FileExtraction],
        existing_hashes_empty: bool,
    ) -> Result<()>;

    /// [`upsert_files_bulk`](Self::upsert_files_bulk) for a caller that then
    /// resolves the calls of the same files. A backend whose write resolves
    /// them anyway (the daemon's drain) returns the stats, and the caller must
    /// not call [`resolve_calls`](Self::resolve_calls) for them again; `None`
    /// means nothing was resolved.
    ///
    /// `only_changed`: these files are sent because their content differed
    /// from the graph's, so one the graph holds by now may be skipped. `false`
    /// rewrites every one of them, changed or not.
    fn upsert_files_bulk_resolving(
        &self,
        extractions: &[FileExtraction],
        existing_hashes_empty: bool,
        _only_changed: bool,
    ) -> Result<Option<ResolveStats>> {
        self.upsert_files_bulk(extractions, existing_hashes_empty)?;
        Ok(None)
    }

    /// Remove a single file and all its symbols/edges from the graph.
    fn remove_file(&self, file: &str) -> Result<()>;

    /// Derive TESTED_BY edges from naming conventions.
    /// When `changed_files` is provided, only derives edges where at least one
    /// endpoint (test or target) is in the changed set — needed because
    /// DETACH DELETE on target files destroys existing TESTED_BY edges.
    fn derive_tested_by_edges(&self, changed_files: Option<&[&str]>) -> Result<usize>;

    /// Delete all data from the graph (used by `--full` reindex in remote mode).
    /// Default: no-op (local backends wipe `~/.infigraph/` on disk instead).
    fn clear_all_data(&self) -> Result<()> {
        Ok(())
    }

    /// Current AST generation (R3.3.3/docs/DESIGN-hardening.md §3.3.3) --
    /// a monotonically incremented counter bumped once per completed write
    /// (every reindex, including watcher batches). Used by sidecar writers
    /// to record which generation they were built from, so a stale sidecar
    /// can be detected rather than served.
    /// Every backend answers this, and must not answer a default. A value of 0
    /// means "never" (no AST generation has been recorded), so a backend that
    /// keeps no such counter returns an error instead: the callers that read it
    /// through `.ok()` then see the same thing they did, but the choice is made
    /// in the backend, not left as a silent 0 in the trait. Implemented by
    /// `KuzuBackend` and `DaemonKuzuBackend` (the routed read) and by
    /// `Neo4jBackend`, which keeps no counter.
    fn current_ast_generation(&self) -> Result<i64>;

    /// Current SCIP-enrichment generation (R3.3.4/docs/DESIGN-hardening.md
    /// §3.3.4) -- a counter bumped only when `scip::import_scip_index`
    /// actually runs, never by an ordinary AST reindex. Comparing this
    /// against `current_ast_generation` is what lets `doctor` surface
    /// "SCIP enrichment is behind the live-watched graph" instead of
    /// leaving that drift silent. The same contract as
    /// `current_ast_generation`: required, with no default. A 0 is the
    /// never-enriched sentinel, so a routed backend that answered the old
    /// default would make every graph look never enriched (the ledger was
    /// written with 0 that way, and `index` started enrichment on every run).
    fn current_scip_generation(&self) -> Result<i64>;

    /// Every distinct `Module.language` in the graph -- the same field a
    /// full-reindex scan derives its detected-language list from, so the
    /// daemon's staleness-triggered SCIP re-enrichment (R3.3.4a) asks for
    /// the same indexers a post-reindex enrichment would. Unordered.
    /// Default: empty (nothing to enrich), `KuzuBackend`-only override like
    /// the generation counters above.
    fn distinct_languages(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Every file as the SCIP indexers' inputs see it, for
    /// `scip::freshness`. An error, not an empty list, where a backend keeps
    /// no such record: "no files" would read as "nothing to enrich".
    fn scip_inputs(&self) -> Result<Vec<crate::scip::freshness::ScipInput>> {
        anyhow::bail!("this backend does not list its files as SCIP inputs")
    }

    /// Create a Repo node and link all File nodes to it via BELONGS_TO.
    /// Sets `repo` property on File nodes for scoped queries.
    /// Default: no-op (only meaningful for Neo4j multi-repo graphs).
    fn upsert_repo(&self, _repo_name: &str) -> Result<()> {
        Ok(())
    }

    /// The `org/repo` namespace this backend is scoped to, if any.
    /// Lets backend-agnostic analysis passes (manifest deps, clusters) scope their
    /// own Cypher in shared-graph mode. Default: `None` (Kuzu is single-repo).
    fn repo_filter(&self) -> Option<&str> {
        None
    }

    /// Write a batch of `CALLS_SERVICE` edges as a single atomic operation.
    /// Backend owns the transaction — callers don't manage connections
    /// directly (same design as `upsert_files_bulk`/`resolve_calls`). A
    /// no-op for an empty slice.
    fn write_calls_service_edges(&self, edges: &[CallsServiceEdge]) -> Result<()>;

    /// Replace every recorded `Concern` with `concerns` as a single atomic
    /// operation. Backend owns the transaction — callers don't manage
    /// connections directly (same design as `write_calls_service_edges`).
    ///
    /// Previously implemented by issuing `BEGIN TRANSACTION`/`COMMIT`
    /// through `raw_query` -- both backends' `raw_query` deliberately no-op
    /// those (Kùzu: fresh connection per call, so control statements can't
    /// span calls; Neo4j: transactions are driver-level, not Cypher), so
    /// the delete-then-recreate was never actually atomic. A crash mid-loop
    /// could delete all concerns and only recreate some of them.
    /// Replace every recorded `TAINT_FLOW` edge with `flows` as a single
    /// atomic operation. Same design and same prior non-atomicity as
    /// `replace_concerns`: the delete and the per-flow creates each went
    /// through `raw_query`, which hands out a fresh connection per call, so
    /// a crash mid-loop could delete every flow and recreate only some.
    ///
    /// It was also the single largest cost of an incremental reindex --
    /// ~4.5 ms per flow, 2.5 s for a 557-flow corpus, against 0.022 s to
    /// compute those same flows. Clearing is unconditional: a run that finds
    /// no taint must still drop the previous run's edges.
    fn replace_taint_flows(&self, flows: &[TaintFlowEdge]) -> Result<()>;

    fn replace_concerns(&self, concerns: &[Concern]) -> Result<()>;

    /// Replace every recorded `RESOLVES_TO` edge with `edges` as a single
    /// atomic operation. Same design and same prior non-atomicity bug as
    /// `replace_concerns`.
    fn replace_resolves_to(&self, edges: &[ResolvesToEdge]) -> Result<()>;

    /// Write a batch of cross-service call edges for one repo's graph.
    /// Idempotent per candidate (MERGE the target, skip the edge CREATE
    /// if it already exists). Returns the number of edges actually
    /// created (not the number of candidates). No default impl -- see the
    /// Global Constraints note in the implementation plan.
    fn write_cross_service_edges(&self, candidates: &[CrossServiceEdgeCandidate]) -> Result<usize>;

    /// Store a manifest's dependencies as Dependency nodes + DEPENDS_ON
    /// edges. No default impl -- see the Global Constraints note in
    /// docs/superpowers/plans/2026-08-01-daemonkuzu-daemon-wiring-plan.md:
    /// a default written in terms of raw_query would be silently inherited
    /// by the DaemonKuzu wrapper's read-only connection.
    fn upsert_dependencies(&self, result: &ManifestResult) -> Result<()>;

    /// Store cluster-detection results as Cluster nodes + MEMBER_OF edges.
    /// Clears any existing Cluster/MEMBER_OF data first. No default impl
    /// -- see the Global Constraints note in the implementation plan.
    fn store_clusters(
        &self,
        idx_to_id: &[String],
        community: &[usize],
        modularity: f64,
    ) -> Result<crate::cluster::ClusterStats>;

    /// Store detected config bindings as ConfigBinding nodes + HAS_CONFIG
    /// edges. Clears existing ConfigBinding data first. No default impl --
    /// see the Global Constraints note in the implementation plan.
    fn store_config_bindings(&self, bindings: &[crate::config::ConfigBindingWire]) -> Result<()>;

    // ── Resolve ──────────────────────────────────────────────────────

    /// Run call/inheritance resolution for the given extractions.
    /// Backend owns the raw Cypher — callers don't need a Connection.
    fn resolve_calls(
        &self,
        extractions: &[FileExtraction],
        learned: Option<&LearnedStore>,
    ) -> Result<ResolveStats>;

    /// Re-resolve CALLS/INHERITS edges for specific files only.
    /// Deletes existing edges for the given files, then re-resolves
    /// using the full symbol map from the graph.
    fn re_resolve_for_files(
        &self,
        files: &[String],
        extractions: &[FileExtraction],
        learned: Option<&LearnedStore>,
    ) -> Result<ResolveStats>;

    // ── SCIP import ──────────────────────────────────────────────────

    fn import_scip_index(
        &self,
        index_path: &Path,
        project_root: Option<&Path>,
    ) -> Result<ImportStats>;

    /// `import_scip_index` that records which AST generation the
    /// enrichment started from (see `GraphStore::stamp_scip_generation_conn`).
    /// Default: ignores the generation and stamps the current one, which is
    /// right for any backend without generation tracking.
    fn import_scip_index_enriched_at(
        &self,
        index_path: &Path,
        project_root: Option<&Path>,
        _enriched_ast_generation: Option<i64>,
    ) -> Result<ImportStats> {
        self.import_scip_index(index_path, project_root)
    }

    // ── Structured ingestion ────────────────────────────────────────

    fn ingest_structured_data(
        &self,
        schema: &SchemaMeta,
        data: &[serde_json::Value],
    ) -> Result<IngestResult>;

    fn ingest_structured_file(&self, schema: &SchemaMeta, path: &Path) -> Result<IngestResult>;

    fn ingest_structured_directory(&self, schema: &SchemaMeta, dir: &Path) -> Result<IngestResult>;
}

/// File-path/name fragments that mark a symbol as vendored/third-party
/// rather than app code the user actually owns. `find_uncalled_symbols`
/// has no concept of "vendored" — a minified library or a checked-in
/// diagnostic tool subtree lights up as 100% dead code simply because
/// nothing in the app calls into it, drowning out real findings (observed:
/// 700+ of 12.8k WinEngine candidates were jQuery/d3/modernizr/TraceEvent).
/// Matched case-insensitively against the row's `file` path.
const VENDOR_PATH_FRAGMENTS: &[&str] = &[
    "node_modules/",
    "/vendor/",
    "/vendored/",
    "/third_party/",
    "/thirdparty/",
    "/packages/",
    ".min.js",
    "jquery",
    "modernizr",
    "microsoftajax",
    "d3.v3",
    "d3.min",
    "/traceevent/",
    "/perfview/",
];

fn is_vendor_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    VENDOR_PATH_FRAGMENTS
        .iter()
        .any(|frag| lower.contains(frag))
}

/// Filter raw `find_uncalled_symbols` output down to candidates that are
/// actually worth a human's attention:
///
/// 1. Drops vendored/third-party paths (see `VENDOR_PATH_FRAGMENTS`) — dead
///    by definition, never something the user should "clean up".
/// 2. Collapses interface/implementation splits — when a dead `Method` has
///    sibling methods on the same class (via `sibling_methods_of`) and at
///    least one sibling is NOT in the dead set, this row is the classic
///    "interface declaration + every impl flagged separately, 0 callers
///    each" false positive (each individual symbol looks dead but the
///    *behavior* is reachable through a sibling — most commonly an
///    interface member whose callers only ever go through the concrete
///    type). Dropped rather than merged into one entry: the surviving
///    sibling already represents the reachable behavior in the graph, so
///    keeping a placeholder for the dropped ones would just re-introduce
///    noise under a different name.
///
/// Does NOT attempt markup/XAML reachability or any other language-specific
/// reachability signal — that needs project-root filesystem access this
/// backend-agnostic helper doesn't have, and lives at the tool-call layer
/// instead (see `tool_detect_dead_code`).
pub fn filter_dead_code_candidates(
    backend: &dyn GraphBackend,
    rows: Vec<DeadCodeRow>,
) -> Vec<DeadCodeRow> {
    filter_dead_code_candidates_in(backend, rows, &PathScope::everything())
}

/// [`filter_dead_code_candidates`] reporting only the rows `scope` contains.
///
/// The interface/implementation test still judges a row against the dead set
/// of *every* row, not just the in-scope ones: a sibling that is dead but
/// outside the scope must keep this row reported, exactly as in an unscoped
/// run. So a scoped result is the unscoped one restricted to the scope, and
/// the per-row `sibling_methods_of` lookups are paid only for rows in it.
pub fn filter_dead_code_candidates_in(
    backend: &dyn GraphBackend,
    rows: Vec<DeadCodeRow>,
    scope: &PathScope,
) -> Vec<DeadCodeRow> {
    let non_vendor: Vec<DeadCodeRow> = rows
        .into_iter()
        .filter(|r| !is_vendor_path(&r.file))
        .collect();

    let dead_ids: std::collections::HashSet<String> =
        non_vendor.iter().map(|r| r.id.clone()).collect();

    non_vendor
        .into_iter()
        .filter(|row| scope.contains(&row.file))
        .filter(|row| {
            if row.kind != "Method" {
                return true;
            }
            let siblings = backend.sibling_methods_of(&row.id).unwrap_or_default();
            // Keep only if every sibling is also dead (or there are none) —
            // a live sibling means this row is an interface/impl split, not
            // real dead code.
            siblings.iter().all(|s| dead_ids.contains(s))
        })
        .collect()
}

/// Symbols a dead-code report never lists: the entry points nothing in the
/// graph calls by design.
pub const DEAD_CODE_ENTRY_POINTS: [&str; 4] = ["main", "__init__", "setUp", "tearDown"];

/// The dead-code candidates under `scope`: uncalled functions and methods,
/// minus entry points, vendored paths and interface/implementation splits.
/// The one pipeline the CLI, the MCP tool and the web API all run, so a report
/// means the same thing on every surface.
///
/// A symbol is dead when *nothing* calls it, so callers outside `scope` still
/// count: the scope restricts which symbols are reported, not the call graph.
pub fn find_dead_code(backend: &dyn GraphBackend, scope: &PathScope) -> Result<Vec<DeadCodeRow>> {
    let rows: Vec<DeadCodeRow> = backend
        .find_uncalled_symbols()?
        .into_iter()
        .filter(|r| !DEAD_CODE_ENTRY_POINTS.contains(&r.name.as_str()))
        .collect();
    // A shared remote graph stores `org/repo/<path>`; the scope is spelled
    // relative to the repo.
    let scope = scope.clone().within(backend.repo_filter());
    Ok(filter_dead_code_candidates_in(backend, rows, &scope))
}
