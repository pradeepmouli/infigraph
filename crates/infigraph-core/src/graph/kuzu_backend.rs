use super::gated::GatedConnection;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};

use crate::learned::LearnedStore;
use crate::model::FileExtraction;
use crate::resolve::ResolveStats;

use super::backend::{
    CallsServiceEdge, Concern, CrossServiceEdgeCandidate, GraphBackend, ResolvesToEdge,
    TaintFlowEdge,
};
use super::queries::GraphQuery;
use super::scip_carry::ScipCarry;
use super::scope::Scope;
use super::store::GraphStore;
use super::store_util::IncomingEdges;
use super::{
    ApiSymbol, ArchitectureStats, BranchInfo, ComplexityRow, DeadCodeRow, FileDeps, GraphStats,
    ImpactRow, ReferenceRow, SymbolDetail, SymbolMeta, SymbolRow, SymbolWithDocstring, TestContext,
    TestCoverage, TypeHierarchy,
};

/// Whether `query` is a bare transaction-control statement.
///
/// These are no-ops on every path that opens a fresh connection per call:
/// the transaction dies with the connection that opened it, so a later
/// COMMIT would fail with "No active transaction". Extracted so the local
/// backend and `DaemonKuzuBackend`'s daemon-routed reads answer identically
/// rather than drifting.
pub(crate) fn is_transaction_control(query: &str) -> bool {
    let trimmed = query.trim_end_matches(';').trim();
    trimmed.eq_ignore_ascii_case("BEGIN TRANSACTION")
        || trimmed.eq_ignore_ascii_case("BEGIN")
        || trimmed.eq_ignore_ascii_case("COMMIT")
        || trimmed.eq_ignore_ascii_case("ROLLBACK")
}

/// The body of `KuzuBackend::raw_query`, reachable with only a store.
///
/// How many views `store` holds, by its `View` table.
fn views_in(store: &GraphStore) -> Result<usize> {
    let conn = store.connection()?;
    Ok(super::views::ViewRegistry::load(&conn)?.len())
}

/// The daemon's read service serves from an `Arc<GraphStore>` and has no
/// `KuzuBackend` to call the trait method on, but must not re-derive this:
/// the transaction-control no-op below is load-bearing, and a hand-rolled
/// connection + stringify in the read service would silently drop it.
///
/// Each call opens a fresh Connection (see GraphStore::connection), so
/// BEGIN TRANSACTION/COMMIT/ROLLBACK issued through this method can never
/// span multiple statements -- the transaction dies with the connection that
/// opened it, and a later call's COMMIT then fails with "No active
/// transaction." Kuzu auto-commits each statement individually outside an
/// explicit transaction, so no-op these exactly like Neo4jBackend::raw_query
/// already does, rather than let every multi-statement "transactional" write
/// silently break.
pub(crate) fn raw_query_on(store: &GraphStore, query: &str) -> Result<Vec<Vec<String>>> {
    if is_transaction_control(query) {
        return Ok(Vec::new());
    }
    let conn = store.connection()?;
    // The statement is the caller's own text and carries its own scope
    // (`scope::prepare_caller_cypher`); the scope of this `GraphQuery` is not used.
    let q = GraphQuery::new(&conn, store.sole_scope());
    q.raw_query(query)
}

/// Kùzu-backed graph storage (embedded, local mode).
///
/// Wraps existing `GraphStore` + `GraphQuery`. All write methods acquire
/// the write lock internally. Single-writer — concurrent `upsert_files_bulk`
/// calls will serialize on the lock.
pub struct KuzuBackend {
    /// Shared, so the daemon's read service can serve from the SAME
    /// `Database` this backend writes through. There must be exactly one
    /// `Database` per graph file in a process: a second handle cannot see
    /// the first's uncommitted WAL and silently serves stale or empty
    /// results (#149, and `tests/read_service.rs` pins it).
    store: std::sync::Arc<GraphStore>,
    /// The view this handle reads and writes. A backend value is a handle for one view.
    scope: Scope,
}

impl KuzuBackend {
    /// Opens the store's one view, whatever its number. A store that several worktrees
    /// share has no such view, and is refused (`views::SeveralViews`): see
    /// [`Self::open_in_view`].
    pub fn open(path: &Path) -> Result<Self> {
        let store = super::shared::open_writer(path)?;
        let scope = store.only_view()?;
        Ok(Self { store, scope })
    }

    /// Opens the store as `scope`, a view the caller looked up for its root
    /// (`ViewRegistry`): the way into a store that holds more than one.
    pub fn open_in_view(path: &Path, scope: Scope) -> Result<Self> {
        let store = super::shared::open_writer(path)?;
        let scope = scope.with_keys(store.has_keys());
        Ok(Self { store, scope })
    }

    /// A writer on a graph worktrees share, in the view of `root`, which is registered
    /// on its first use.
    pub fn open_for_root(path: &Path, root: &Path) -> Result<Self> {
        let store = super::shared::open_writer(path)?;
        let scope = store.view_for(root).map_err(|e| {
            if super::views::is_view_refusal(&e) {
                e
            } else {
                super::views::view_unsettled(root, e)
            }
        })?;
        Ok(Self { store, scope })
    }

    /// A reader of a graph worktrees share, in the view of `root`. A root with no view
    /// is an error ([`super::views::NoView`]): reading registers nothing.
    pub fn open_read_only_for_root(path: &Path, root: &Path) -> Result<Self> {
        let store = GraphStore::open_read_only(path)?;
        let scope = store.view_of(root)?;
        Ok(Self::from_store(store).in_view(scope))
    }

    /// [`KuzuBackend::open_read_only_or_degrade`] in the view of `root`.
    pub fn open_read_only_or_degrade_for_root(
        path: &Path,
        root: &Path,
    ) -> Result<(Self, Option<super::store::DegradeReason>)> {
        let (store, reason) = GraphStore::open_read_only_or_degrade(path)?;
        let scope = store.view_of(root)?;
        Ok((Self::from_store(store).in_view(scope), reason))
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let store = GraphStore::open_read_only(path)?;
        let scope = store.only_view()?;
        Ok(Self::from_store(store).in_view(scope))
    }

    pub fn open_read_only_or_degrade(
        path: &Path,
    ) -> Result<(Self, Option<super::store::DegradeReason>)> {
        let (store, reason) = GraphStore::open_read_only_or_degrade(path)?;
        let scope = store.only_view()?;
        Ok((Self::from_store(store).in_view(scope), reason))
    }

    /// Wrap an already-opened GraphStore (avoids double-open), as view 0. The
    /// constructors that take a path ask the store which view is its one; a caller that
    /// wraps a store itself gives the handle its view with [`Self::in_view`].
    ///
    /// Still takes the store by value: all 21 call sites hand over an owned
    /// one, and sharing is this type's business, not theirs.
    pub fn from_store(store: GraphStore) -> Self {
        let scope = store.sole_scope();
        Self {
            store: std::sync::Arc::new(store),
            scope,
        }
    }

    /// This handle, for `scope`: a view the caller looked up, or was handed by a test
    /// that writes several views into one store.
    pub fn in_view(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    /// A handle to this backend's store, so the daemon's read service can
    /// serve from the same `Database` the write path uses.
    pub fn store(&self) -> std::sync::Arc<GraphStore> {
        self.store.clone()
    }

    /// Access underlying GraphStore (escape hatch for callers that
    /// still need raw Kùzu access during migration).
    pub fn inner(&self) -> &GraphStore {
        &self.store
    }
}

impl GraphBackend for KuzuBackend {
    // ── Lifecycle / metadata ─────────────────────────────────────────

    fn scope(&self) -> Scope {
        self.scope
    }

    fn views_in_store(&self) -> usize {
        views_in(&self.store).unwrap_or(1)
    }

    fn stats(&self) -> Result<GraphStats> {
        self.store.stats(self.scope)
    }

    fn get_file_hashes(&self) -> Result<HashMap<String, String>> {
        self.store.get_file_hashes(self.scope)
    }

    fn get_all_symbols(&self) -> Result<Vec<(String, String, String, String)>> {
        self.store.get_all_symbols(self.scope)
    }

    // ── Read: symbol queries ─────────────────────────────────────────

    fn symbols_in_file(&self, file: &str) -> Result<Vec<SymbolRow>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.symbols_in_file(file)
    }

    fn find_symbol_by_id(&self, id: &str) -> Result<Option<SymbolDetail>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.find_symbol_by_id(id)
    }

    fn symbols_in_range(&self, file: &str, start: u32, end: u32) -> Result<Vec<SymbolDetail>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.symbols_in_range(file, start, end)
    }

    fn skeleton(&self, file: &str) -> Result<String> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.skeleton(file)
    }

    // ── Read: graph traversal ────────────────────────────────────────

    fn callers_of(&self, symbol_id: &str) -> Result<Vec<String>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.callers_of(symbol_id)
    }

    fn callees_of(&self, symbol_id: &str) -> Result<Vec<String>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.callees_of(symbol_id)
    }

    fn branches_of(&self, symbol_id: &str) -> Result<Vec<BranchInfo>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.branches_of(symbol_id)
    }

    fn transitive_impact(&self, id: &str, max_depth: u32) -> Result<Vec<ImpactRow>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.transitive_impact(id, max_depth)
    }

    fn find_all_references(&self, id: &str) -> Result<Vec<ReferenceRow>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.find_all_references(id)
    }

    fn cross_cutting_for(&self, id: &str) -> Result<Vec<(String, String)>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.cross_cutting_for(id)
    }

    // ── Read: aggregate queries ──────────────────────────────────────

    fn get_api_surface(&self) -> Result<Vec<ApiSymbol>> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.get_api_surface()
    }

    fn get_file_deps(&self, file: &str) -> Result<FileDeps> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.get_file_deps(file)
    }

    fn get_type_hierarchy(&self, id: &str, max_depth: u32) -> Result<TypeHierarchy> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.get_type_hierarchy(id, max_depth)
    }

    fn get_test_coverage(&self) -> Result<TestCoverage> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.get_test_coverage()
    }

    fn generate_test_context(
        &self,
        file_filter: Option<&str>,
        limit: usize,
        test_type: Option<&str>,
    ) -> Result<TestContext> {
        let conn = self.store.connection()?;
        let q = GraphQuery::new(&conn, self.scope);
        q.generate_test_context(file_filter, limit, test_type)
    }

    // ── Read: raw query ──────────────────────────────────────────────

    fn raw_query(&self, query: &str) -> Result<Vec<Vec<String>>> {
        raw_query_on(&self.store, query)
    }

    // ── Phase-2: backend-agnostic query methods ──────────────────────

    fn symbol_metadata(&self, id: &str) -> Result<Option<SymbolMeta>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).symbol_metadata(id)
    }

    fn get_complexity_ranking(&self, file_filter: Option<&str>) -> Result<Vec<ComplexityRow>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).get_complexity_ranking(file_filter)
    }

    fn list_indexed_files(&self) -> Result<Vec<String>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).list_indexed_files()
    }

    fn find_uncalled_symbols(&self) -> Result<Vec<DeadCodeRow>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).find_uncalled_symbols()
    }

    fn get_architecture_stats(&self) -> Result<ArchitectureStats> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).get_architecture_stats()
    }

    fn symbols_with_docstring(
        &self,
        kind_filter: Option<&[&str]>,
    ) -> Result<Vec<SymbolWithDocstring>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).symbols_with_docstring(kind_filter)
    }

    fn upsert_similar_edge(&self, id_a: &str, id_b: &str, score: f32) -> Result<()> {
        let conn = self.store.connection()?;
        let in_view = self.scope.holds_all(&["a", "b"]);
        let views = self.scope.bit();
        crate::graph::view_share::part_from_shared_edges(
            &conn,
            &format!(
                "MATCH (a:Symbol)-[r:SIMILAR_TO]->(b:Symbol) WHERE {} AND {} AND {in_view}",
                self.scope.id_is_for("Symbol", "a", id_a),
                self.scope.id_is_for("Symbol", "b", id_b)
            ),
            self.scope,
        )?;
        conn.query(&format!(
            "MATCH (a:Symbol), (b:Symbol) WHERE {} AND {} AND {in_view} \
             MERGE (a)-[r:SIMILAR_TO {{views: {views}}}]->(b) SET r.score = {}",
            self.scope.id_is_for("Symbol", "a", id_a),
            self.scope.id_is_for("Symbol", "b", id_b),
            score
        ))
        .map_err(|e| anyhow::anyhow!("upsert_similar_edge failed: {}", e))?;
        Ok(())
    }

    // ── Write ────────────────────────────────────────────────────────

    fn upsert_file(&self, extraction: &FileExtraction) -> Result<()> {
        self.store.upsert_file(extraction, self.scope)
    }

    fn upsert_files_bulk(
        &self,
        extractions: &[FileExtraction],
        existing_hashes_empty: bool,
    ) -> Result<()> {
        if extractions.is_empty() {
            return Ok(());
        }

        let write_lock = self.store.write_lock()?;

        // Preflight disk headroom before any COPY/UNWIND write -- covers both
        // full reindex and incremental/watch batches, which both funnel
        // through this function (see store_util::check_disk_headroom).
        if let Some(dir) = self.store.db_dir() {
            let projected = crate::graph::store_util::estimate_extractions_write_bytes(extractions);
            if let Err(shortfall) = crate::graph::store_util::check_disk_headroom(dir, projected) {
                anyhow::bail!(
                    "{}{shortfall}",
                    crate::graph::growth_gate::WRITE_REFUSED_PREFIX
                );
            }
            // R3.1.4d/#100: circuit breaker against the runaway-graph-growth
            // pattern, same call site as the disk-headroom preflight above.
            if let Err(msg) =
                crate::graph::store_util::check_graph_growth_ratio(dir, self.store.db_path())
            {
                anyhow::bail!("{}{msg}", crate::graph::growth_gate::WRITE_REFUSED_PREFIX);
            }
        }

        // A file the graph already holds with this content, whole and enriched,
        // is left as it is: writing its rows again would put back the same AST
        // rows and drop what `ScipCarry` cannot place (a SCIP symbol with no
        // owner in the file). The bulk write still counts as one generation
        // below.
        let whole = if existing_hashes_empty {
            HashSet::new()
        } else {
            self.unchanged_enriched_files(extractions)
        };
        let to_write: Cow<'_, [FileExtraction]> = if whole.is_empty() {
            Cow::Borrowed(extractions)
        } else {
            let changed = extractions.iter().filter(|e| !whole.contains(&e.file));
            Cow::Owned(changed.cloned().collect())
        };
        let extractions: &[FileExtraction] = &to_write;
        if extractions.is_empty() {
            let conn = self.store.connection()?;
            self.store
                .bump_ast_generation_conn(&conn, &write_lock, self.scope)?;
            return Ok(());
        }

        // On a store of several views a file's version may be another view's too, and a
        // bulk load can neither take a row that is there nor leave one in place: every
        // file goes the per-file way, which does both (`view_share`).
        let several_views = {
            let conn = self.store.connection()?;
            self.store.several_views(&conn)?
        };
        let use_csv = !several_views && (existing_hashes_empty || extractions.len() > 100);
        let batch = extractions.len() as u64;

        // Both branches run their delete(+insert) inside
        // `GraphStore::transaction` (#119): a failed upsert rolls the whole
        // batch back instead of leaving a half-applied batch open on a
        // connection that is about to be dropped. Each lbug call is
        // bracketed by a `write_phase` so a C++ abort names it (#132).
        // Edges into the replaced symbols from files this batch does not
        // re-extract are read now and written back after the rewrite (see
        // `IncomingEdges`). A fresh batch deletes nothing, so it has none.
        // The COPYs below need the WAL folded first (lbug #1524/#1650). Do it NOW, before
        // the capture and the delete: a refusal after the delete transaction committed
        // would leave the batch's rows gone and the captured incoming edges only in
        // memory, so a retry restores the rows but not those edges. (The fold the first
        // COPY asks for after the delete can still refuse in a rare case; that is no
        // worse than any COPY error on this path was before.)
        if use_csv && !existing_hashes_empty {
            self.store
                .fold_before_copy()
                .map_err(|refusal| anyhow::anyhow!(refusal.message()))?;
        }
        // So is what a SCIP import put on the symbols this batch leaves
        // unchanged (see `ScipCarry`).
        let (incoming, scip) = if existing_hashes_empty {
            Default::default()
        } else {
            let files: Vec<&str> = extractions.iter().map(|e| e.file.as_str()).collect();
            let conn = self.store.connection()?;
            (
                IncomingEdges::capture(&conn, &files, self.scope)?,
                ScipCarry::capture(&conn, extractions, self.scope)?,
            )
        };

        let files: Vec<&str> = files_of(extractions).collect();
        // What the write's last transaction still has to put back, the files it then
        // marks whole besides the ones written, and the ones written.
        let mut carried = None;
        let mut callers: Vec<String> = Vec::new();
        let written: Vec<&str>;
        if use_csv {
            // Parquet bulk path: delete stale → COPY FROM → folders
            let _phase = crate::write_phase::enter(&"bulk-index: delete batch", batch);
            callers = self
                .store
                .transaction(|conn| {
                    if existing_hashes_empty {
                        // The caller saw no file in the graph. A half-written version
                        // would still be in the load's way.
                        crate::graph::complete::discard_incomplete(
                            &self.store,
                            conn,
                            &write_lock,
                            &files,
                            self.scope,
                        )?;
                        return Ok(Vec::new());
                    }
                    // The files outside the batch that own the edges read above are
                    // short of them from this commit to the write's last one.
                    let callers = crate::graph::complete::mark_incomplete(
                        conn,
                        &incoming.source_files(),
                        self.scope,
                    )?;
                    self.delete_files_data(conn, extractions, &write_lock)?;
                    Ok(callers)
                })
                .context("delete transaction for the bulk-index batch")?;
            let _phase = crate::write_phase::enter(&"bulk-index: COPY FROM parquet", batch);
            let conn = self.store.connection()?;
            self.store
                .upsert_all_parquet_conn(&conn, extractions, &write_lock, self.scope)?;
            drop(conn);
            carried = Some((scip, incoming));
            written = files.clone();
        } else {
            // Per-file UNWIND path for small incremental updates. The gate
            // re-runs the growth check every few files (#132 gap 1): the
            // preflight above only saw the graph once, before the batch.
            let _phase = crate::write_phase::enter(&"bulk-index: per-file UNWIND", batch);
            let mut gate = self.store.growth_gate(GROWTH_CHECK_EVERY_FILES);
            let reached = self
                .store
                .transaction(|conn| {
                    self.delete_files_data(conn, extractions, &write_lock)?;
                    if several_views {
                        // Rows first, then edges: a file's edge to a file later in the
                        // batch must find its target, as it does in a bulk load. A
                        // version another view wrote is taken as it stands.
                        for extraction in extractions {
                            conn.key_map_file(
                                self.scope,
                                &extraction.file,
                                &extraction.content_hash,
                            )?;
                        }
                        let reached = crate::graph::view_share::reach_versions(
                            conn,
                            extractions,
                            self.scope,
                        )?;
                        for extraction in extractions {
                            if reached.contains(&extraction.file) {
                                continue;
                            }
                            gate.tick()?;
                            self.store.insert_version(conn, extraction, self.scope)?;
                        }
                        for extraction in extractions {
                            gate.tick()?;
                            self.store
                                .write_version_edges(conn, extraction, self.scope)?;
                        }
                        if existing_hashes_empty || extractions.len() > 100 {
                            // A view of its own would have loaded this batch in bulk,
                            // and the bulk load ties each import to the file it names.
                            crate::graph::view_share::write_batch_imports(
                                conn,
                                extractions,
                                self.scope,
                            )?;
                        }
                        scip.restore(conn)?;
                        incoming.restore(conn)?;
                        return Ok(reached);
                    }
                    for extraction in extractions {
                        gate.tick()?;
                        self.store.upsert_file_conn_no_delete(
                            conn,
                            extraction,
                            &write_lock,
                            self.scope,
                        )?;
                    }
                    scip.restore(conn)?;
                    incoming.restore(conn)?;
                    Ok(HashSet::new())
                })
                .context("index transaction for the incremental batch")?;
            // A version taken from another view is whole already, and not this view's
            // to mark.
            written = files
                .iter()
                .copied()
                .filter(|file| !reached.contains(*file))
                .collect();
        }

        // Upsert folder hierarchy
        let _phase = crate::write_phase::enter(&"bulk-index: folders + generation bump", batch);
        let conn = self.store.connection()?;
        self.store
            .upsert_folders_bulk_conn(&conn, &files, &write_lock, self.scope)?;
        drop(conn);

        // The write's last transaction. Everything a version needs is in the graph or
        // goes in here, and the mark is its last statement: a write that is cut off
        // anywhere before this commit leaves the versions untrusted, and the next index
        // writes them again.
        self.store
            .transaction(|conn| {
                if let Some((scip, incoming)) = carried {
                    scip.restore(conn)?;
                    incoming.restore(conn)?;
                }
                // R3.3.3: bump once per completed write, so sidecars built from a
                // now-stale generation can be detected rather than served.
                self.store
                    .bump_ast_generation_conn(conn, &write_lock, self.scope)?;
                let whole = written
                    .iter()
                    .copied()
                    .chain(callers.iter().map(String::as_str));
                crate::graph::complete::mark_complete(conn, whole, self.scope)
            })
            .context("the last transaction of the index batch")?;

        if let Some(dir) = self.store.db_dir() {
            crate::graph::store_util::stamp_healthy_graph_size_if_unset(
                dir,
                &dir.join(crate::graph::names::STEM),
            );
        }

        Ok(())
    }

    fn remove_file(&self, file: &str) -> Result<()> {
        self.store.remove_file(file, self.scope)
    }

    fn current_ast_generation(&self) -> Result<i64> {
        self.store.current_ast_generation_in(self.scope)
    }

    fn current_scip_generation(&self) -> Result<i64> {
        self.store.current_scip_generation_in(self.scope)
    }

    fn distinct_languages(&self) -> Result<Vec<String>> {
        let conn = self.store.connection()?;
        let in_view = self.scope.holds("m");
        let rows = GraphQuery::new(&conn, self.scope).raw_query(&format!(
            "MATCH (m:Module) WHERE {in_view} RETURN DISTINCT m.language"
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .filter(|l| !l.is_empty())
            .collect())
    }

    fn scip_inputs(&self) -> Result<Vec<crate::scip::freshness::ScipInput>> {
        let conn = self.store.connection()?;
        GraphQuery::new(&conn, self.scope).scip_inputs()
    }

    fn derive_tested_by_edges(&self, _changed_files: Option<&[&str]>) -> Result<usize> {
        self.store.derive_tested_by_edges(self.scope)
    }

    fn write_calls_service_edges(&self, edges: &[CallsServiceEdge]) -> Result<()> {
        if edges.is_empty() {
            return Ok(());
        }
        let _lock = self.store.write_lock()?;
        let in_view = self.scope.holds_all(&["s", "t"]);
        let views = self.scope.bit();
        self.store.transaction(|conn| {
            for edge in edges {
                let src_is = self.scope.id_is_for("Symbol", "s", &edge.symbol_id);
                let tgt_is = self.scope.id_is_for("Symbol", "t", &edge.target_id);
                let method_esc = crate::escape_str(&edge.method);
                let path_esc = crate::escape_str(&edge.path);
                crate::graph::view_share::part_from_shared_edges(
                    conn,
                    &format!(
                        "MATCH (s:Symbol)-[r:CALLS_SERVICE]->(t:Symbol) \
                         WHERE {src_is} AND {tgt_is} AND {in_view} AND r.method = '{method_esc}' \
                         AND r.path = '{path_esc}' AND r.target_service = ''"
                    ),
                    self.scope,
                )?;
                // MERGE, not CREATE: a repeat of the same edge must converge,
                // or every re-link grows the table by the whole batch (#166).
                conn.query(&format!(
                    "MATCH (s:Symbol), (t:Symbol) WHERE {src_is} AND {tgt_is} AND {in_view} \
                     MERGE (s)-[:CALLS_SERVICE {{method: '{method_esc}', path: '{path_esc}', target_service: '', views: {views}}}]->(t)"
                ))
                .map_err(|e| anyhow::anyhow!("failed to create CALLS_SERVICE edge: {e}"))?;
            }
            Ok(())
        })
    }

    fn replace_taint_flows(&self, flows: &[TaintFlowEdge]) -> Result<()> {
        let _lock = self.store.write_lock()?;
        let in_view_r = self.scope.holds("r");
        let in_view = self.scope.holds("s");
        let views = self.scope.bit();
        self.store.transaction(|conn| {
            if self.store.several_views(conn)? {
                crate::graph::view_share::drop_edges(
                    conn,
                    &format!("MATCH (s:Symbol)-[r:TAINT_FLOW]->(:Symbol) WHERE {in_view}"),
                    self.scope,
                )
                .map_err(|e| anyhow::anyhow!("failed to clear existing taint flows: {e}"))?;
            } else {
                conn.query(&format!(
                    "MATCH ()-[r:TAINT_FLOW]->() WHERE {in_view_r} DELETE r"
                ))
                .map_err(|e| anyhow::anyhow!("failed to clear existing taint flows: {e}"))?;
            }
            for flow in flows {
                let sym_is = self.scope.id_is_for("Symbol", "s", &flow.symbol_id);
                let src_esc = crate::escape_str(&flow.source_kind);
                let sink_esc = crate::escape_str(&flow.sink_kind);
                let path_esc = crate::escape_str(&flow.path);
                conn.query(&format!(
                    "MATCH (s:Symbol) WHERE {sym_is} AND {in_view} \
                     CREATE (s)-[:TAINT_FLOW {{source_kind: '{src_esc}', sink_kind: '{sink_esc}', path: '{path_esc}', views: {views}}}]->(s)"
                ))
                .map_err(|e| anyhow::anyhow!("failed to create TAINT_FLOW edge: {e}"))?;
            }
            Ok(())
        })
    }

    fn replace_concerns(&self, concerns: &[Concern]) -> Result<()> {
        let _lock = self.store.write_lock()?;
        let in_view_c = self.scope.holds("c");
        let in_view = self.scope.holds_all(&["s", "c"]);
        let views = self.scope.bit();
        self.store.transaction(|conn| {
            conn.query(&format!(
                "MATCH (c:Concern) WHERE {in_view_c} DETACH DELETE c"
            ))
                .map_err(|e| anyhow::anyhow!("failed to clear existing concerns: {e}"))?;
            for c in concerns {
                let sym_is = self.scope.id_is_for("Symbol", "s", &c.symbol_id);
                let kind_esc = crate::escape_str(&c.kind);
                let detail_esc = crate::escape_str(&c.detail);
                let concern_id = format!("{}::{}", c.symbol_id, c.kind);
                let id_esc = crate::escape_str(&concern_id);
                let key = self.scope.key_field_for("Concern", &concern_id);
                let concern_is = self.scope.id_is_for("Concern", "c", &concern_id);
                conn.query(&format!(
                    "CREATE (c:Concern {{{key}id: '{id_esc}', kind: '{kind_esc}', detail: '{detail_esc}', views: {views}}})"
                ))
                .map_err(|e| anyhow::anyhow!("failed to create Concern node: {e}"))?;
                conn.query(&format!(
                    "MATCH (s:Symbol), (c:Concern) WHERE {sym_is} AND {concern_is} AND {in_view} CREATE (s)-[:HAS_CONCERN {{views: {views}}}]->(c)"
                ))
                .map_err(|e| anyhow::anyhow!("failed to link Concern to its symbol: {e}"))?;
            }
            Ok(())
        })
    }

    fn replace_resolves_to(&self, edges: &[ResolvesToEdge]) -> Result<()> {
        let _lock = self.store.write_lock()?;
        let in_view_r = self.scope.holds("r");
        let in_view = self.scope.holds_all(&["s", "t"]);
        let views = self.scope.bit();
        self.store.transaction(|conn| {
            if self.store.several_views(conn)? {
                crate::graph::view_share::drop_edges(
                    conn,
                    &format!("MATCH (s:Symbol)-[r:RESOLVES_TO]->(t:Symbol) WHERE {in_view}"),
                    self.scope,
                )
                .map_err(|e| anyhow::anyhow!("failed to clear existing RESOLVES_TO edges: {e}"))?;
            } else {
                conn.query(&format!(
                    "MATCH ()-[r:RESOLVES_TO]->() WHERE {in_view_r} DELETE r"
                ))
                .map_err(|e| anyhow::anyhow!("failed to clear existing RESOLVES_TO edges: {e}"))?;
            }
            for edge in edges {
                let src_is = self.scope.id_is_for("Symbol", "s", &edge.caller_symbol);
                let tgt_is = self.scope.id_is_for("Symbol", "t", &edge.target);
                let mech_esc = crate::escape_str(&edge.mechanism);
                let cfg_esc = crate::escape_str(&edge.config_source);
                conn.query(&format!(
                    "MATCH (s:Symbol), (t:Symbol) WHERE {src_is} AND {tgt_is} AND {in_view} \
                     CREATE (s)-[:RESOLVES_TO {{mechanism: '{mech_esc}', config_source: '{cfg_esc}', views: {views}}}]->(t)"
                ))
                .map_err(|e| anyhow::anyhow!("failed to create RESOLVES_TO edge: {e}"))?;
            }
            Ok(())
        })
    }

    fn write_cross_service_edges(&self, candidates: &[CrossServiceEdgeCandidate]) -> Result<usize> {
        let _lock = self.store.write_lock()?;
        let views = self.scope.bit();
        let in_view_t = self.scope.holds("t");
        let in_view = self.scope.holds_all(&["caller", "r"]);
        let in_view_ends = self.scope.holds_all(&["caller", "target"]);
        let mut created = 0;
        for c in candidates {
            let target_id = crate::escape_str(&c.target_id);
            let target_name = crate::escape_str(&c.target_name);
            let docstring = crate::escape_str(&c.docstring);
            let target_is = self.scope.id_is_for("Symbol", "t", &c.target_id);
            let target_key = self.scope.key_field_for("Symbol", &c.target_id);
            let caller_is = self
                .scope
                .id_is_for("Symbol", "caller", &c.caller_symbol_id);
            let far_is = self.scope.id_is_for("Symbol", "target", &c.target_id);
            let method = crate::escape_str(&c.method);
            let path = crate::escape_str(&c.path);
            let target_svc = crate::escape_str(&c.target_service);
            let protocol = crate::escape_str(&c.protocol);

            // Not a MERGE: a MERGE matches the row whatever view holds it, and would
            // leave this view without the target.
            let have_target = self.raw_query(&format!(
                "MATCH (t:Symbol) WHERE {target_is} AND {in_view_t} RETURN t.id"
            ))?;
            if have_target.is_empty() {
                let create_target = format!(
                    "CREATE (t:Symbol {{{target_key}id: '{target_id}', name: '{target_name}', \
                     kind: 'ExternalService', file: '(external)', start_line: 0, end_line: 0, \
                     signature_hash: '', language: 'external', visibility: 'public', \
                     parent: '', docstring: '{docstring}', complexity: 0, views: {views}}})"
                );
                self.raw_query(&create_target)?;
            }

            let check_edge = format!(
                "MATCH (caller:Symbol)-[r:CALLS_SERVICE]->(target:Symbol) WHERE {caller_is} AND {far_is} AND {in_view} RETURN caller.id"
            );
            let existing = self.raw_query(&check_edge)?;
            if !existing.is_empty() {
                continue;
            }

            let create_edge = format!(
                "MATCH (caller:Symbol), (target:Symbol) WHERE {caller_is} AND {far_is} AND {in_view_ends} \
                 CREATE (caller)-[:CALLS_SERVICE {{method: '{method}', path: '{path}', target_service: '{target_svc}', protocol: '{protocol}', views: {views}}}]->(target)"
            );
            self.raw_query(&create_edge)?;
            created += 1;
        }
        Ok(created)
    }

    fn upsert_dependencies(&self, result: &crate::manifest::ManifestResult) -> Result<()> {
        let views = self.scope.bit();
        let in_view_d = self.scope.holds("d");
        let in_view = self.scope.holds_all(&["m", "d"]);
        for dep in &result.deps {
            let id = format!("{}::{}", dep.ecosystem, dep.name);
            let dep_is = self.scope.id_is_for("Dependency", "d", &id);
            let check = format!("MATCH (d:Dependency) WHERE {dep_is} AND {in_view_d} RETURN d.id");
            let existing = self.raw_query(&check)?;
            if existing.is_empty() {
                let insert = format!(
                    "CREATE (d:Dependency {{{}id: '{}', name: '{}', version: '{}', ecosystem: '{}', is_dev: {}, views: {views}}})",
                    self.scope.key_field_for("Dependency", &id),
                    crate::escape_str(&id), crate::escape_str(&dep.name), crate::escape_str(&dep.version), crate::escape_str(&dep.ecosystem), dep.is_dev
                );
                self.raw_query(&insert)?;
            } else {
                let update = format!(
                    "MATCH (d:Dependency) WHERE {dep_is} AND {in_view_d} SET d.version = '{}', d.is_dev = {}",
                    crate::escape_str(&dep.version),
                    dep.is_dev
                );
                self.raw_query(&update)?;
            }

            // Scope the DEPENDS_ON edge to THIS repo's modules. Without the repo guard,
            // `m.file CONTAINS 'pyproject.toml'` matches every repo's manifest module in a
            // shared graph, cross-linking one repo's deps onto all others.
            //
            // MERGE on the endpoints, then SET: one edge per module and dependency,
            // updated in place. An unconditional CREATE added an edge on every run
            // (#166), and merging on `is_dev` too would add a second edge whenever
            // a dependency moved between dev and regular.
            let manifest_base =
                crate::escape_str(result.manifest_file.rsplit('/').next().unwrap_or(""));
            let rel = if let Some(repo) = self.repo_filter() {
                let r = crate::escape_str(repo);
                format!(
                    "MATCH (m:Module), (d:Dependency) \
                     WHERE m.file STARTS WITH '{r}/' AND m.file CONTAINS '{manifest_base}' AND {dep_is} AND {in_view} \
                     MERGE (m)-[e:DEPENDS_ON {{views: {views}}}]->(d) SET e.is_dev = {}",
                    dep.is_dev
                )
            } else {
                format!(
                    "MATCH (m:Module), (d:Dependency) WHERE m.file CONTAINS '{manifest_base}' AND {dep_is} AND {in_view} \
                     MERGE (m)-[e:DEPENDS_ON {{views: {views}}}]->(d) SET e.is_dev = {}",
                    dep.is_dev
                )
            };
            self.raw_query(&rel)?;
        }
        Ok(())
    }

    fn store_clusters(
        &self,
        idx_to_id: &[String],
        community: &[usize],
        modularity: f64,
    ) -> Result<crate::cluster::ClusterStats> {
        let _lock = self.store.write_lock()?;
        let views = self.scope.bit();
        let in_view_r = self.scope.holds("r");
        let in_view_c = self.scope.holds("c");
        let in_view = self.scope.holds_all(&["s", "c"]);
        self.raw_query(&format!(
            "MATCH (s:Symbol)-[r:MEMBER_OF]->(c:Cluster) WHERE {in_view_r} DELETE r"
        ))?;
        self.raw_query(&format!("MATCH (c:Cluster) WHERE {in_view_c} DELETE c"))?;

        let mut comm_members: HashMap<usize, Vec<usize>> = HashMap::new();
        for (node, &comm) in community.iter().enumerate() {
            comm_members.entry(comm).or_default().push(node);
        }

        let mut cluster_sizes = Vec::new();

        for (cluster_idx, members) in comm_members.values().enumerate() {
            let cluster_id = format!("cluster_{}", cluster_idx);
            let cluster_name = format!("Cluster {}", cluster_idx);

            let mut files: Vec<&str> = Vec::new();
            for &node in members {
                let sym_id = &idx_to_id[node];
                if let Some((file, _)) = sym_id.rsplit_once("::") {
                    if !files.contains(&file) {
                        files.push(file);
                    }
                }
            }
            files.truncate(5);
            let description = format!(
                "{} symbols across files: {}",
                members.len(),
                files.join(", ")
            );

            let create_cluster = format!(
                "CREATE (c:Cluster {{{}id: '{}', name: '{}', description: '{}', views: {views}}})",
                self.scope.key_field_for("Cluster", &cluster_id),
                crate::escape_str(&cluster_id),
                crate::escape_str(&cluster_name),
                crate::escape_str(&description),
            );
            self.raw_query(&create_cluster)?;

            for &node in members {
                let sym_id = &idx_to_id[node];
                let create_edge = format!(
                    "MATCH (s:Symbol), (c:Cluster) WHERE {} AND {} AND {in_view} CREATE (s)-[:MEMBER_OF {{views: {views}}}]->(c)",
                    self.scope.id_is_for("Symbol", "s", sym_id),
                    self.scope.id_is_for("Cluster", "c", &cluster_id),
                );
                self.raw_query(&create_edge)?;
            }

            cluster_sizes.push(members.len());
        }

        Ok(crate::cluster::ClusterStats {
            num_clusters: cluster_sizes.len(),
            cluster_sizes,
            modularity,
        })
    }

    fn store_config_bindings(&self, bindings: &[crate::config::ConfigBindingWire]) -> Result<()> {
        let _lock = self.store.write_lock()?;
        let views = self.scope.bit();
        let in_view_c = self.scope.holds("c");
        let in_view = self.scope.holds_all(&["s", "c"]);
        self.raw_query(&format!(
            "MATCH (c:ConfigBinding) WHERE {in_view_c} DETACH DELETE c"
        ))?;

        for b in bindings {
            let id = format!("{}::{}::{}", b.symbol_id, b.kind, b.key);
            let id_esc = crate::escape_str(&id);
            let kind_esc = crate::escape_str(&b.kind);
            let key_esc = crate::escape_str(&b.key);
            let val_esc = crate::escape_str(&b.value);
            let profile_esc = crate::escape_str(&b.profile);
            let src_esc = crate::escape_str(&b.source_file);
            let sym_is = self.scope.id_is_for("Symbol", "s", &b.symbol_id);
            let binding_is = self.scope.id_is_for("ConfigBinding", "c", &id);
            let key = self.scope.key_field_for("ConfigBinding", &id);

            self.raw_query(&format!(
                "CREATE (c:ConfigBinding {{{key}id: '{id_esc}', kind: '{kind_esc}', key: '{key_esc}', value: '{val_esc}', `profile`: '{profile_esc}', source_file: '{src_esc}', views: {views}}})"
            ))?;
            self.raw_query(&format!(
                "MATCH (s:Symbol), (c:ConfigBinding) WHERE {sym_is} AND {binding_is} AND {in_view} CREATE (s)-[:HAS_CONFIG {{views: {views}}}]->(c)"
            ))?;
        }

        Ok(())
    }

    // ── Resolve ──────────────────────────────────────────────────────

    fn resolve_calls(
        &self,
        extractions: &[FileExtraction],
        learned: Option<&LearnedStore>,
    ) -> Result<ResolveStats> {
        crate::resolve::resolve_calls_incremental(&self.store, extractions, learned, self.scope)
    }

    fn re_resolve_for_files(
        &self,
        files: &[String],
        extractions: &[FileExtraction],
        learned: Option<&LearnedStore>,
    ) -> Result<ResolveStats> {
        crate::resolve::re_resolve_for_files(&self.store, files, extractions, learned, self.scope)
    }

    fn import_scip_index(
        &self,
        index_path: &std::path::Path,
        project_root: Option<&std::path::Path>,
    ) -> Result<crate::scip::ImportStats> {
        crate::scip::import_scip_index(index_path, &self.store, project_root, self.scope)
    }

    fn import_scip_index_enriched_at(
        &self,
        index_path: &std::path::Path,
        project_root: Option<&std::path::Path>,
        enriched_ast_generation: Option<i64>,
    ) -> Result<crate::scip::ImportStats> {
        crate::scip::import_scip_index_enriched_at(
            index_path,
            &self.store,
            project_root,
            enriched_ast_generation,
            self.scope,
        )
    }

    fn ingest_structured_data(
        &self,
        schema: &crate::structured::SchemaMeta,
        data: &[serde_json::Value],
    ) -> Result<crate::structured::IngestResult> {
        let _lock = self.store.write_lock()?;
        let conn = self.store.connection()?;
        crate::structured::ingest_data(&conn, schema, data, self.scope)
    }

    fn ingest_structured_file(
        &self,
        schema: &crate::structured::SchemaMeta,
        path: &std::path::Path,
    ) -> Result<crate::structured::IngestResult> {
        let _lock = self.store.write_lock()?;
        let conn = self.store.connection()?;
        crate::structured::ingest_file(&conn, schema, path, self.scope)
    }

    fn ingest_structured_directory(
        &self,
        schema: &crate::structured::SchemaMeta,
        dir: &std::path::Path,
    ) -> Result<crate::structured::IngestResult> {
        let _lock = self.store.write_lock()?;
        let conn = self.store.connection()?;
        crate::structured::ingest_directory(&conn, schema, dir, self.scope)
    }
}

/// How many files the incremental per-file loop writes between growth
/// checks (`GrowthGate`). Two `stat`s per check; 25 keeps that under one
/// percent of the per-file cost while still bounding a runaway batch.
const GROWTH_CHECK_EVERY_FILES: usize = 25;

impl KuzuBackend {
    /// The files of `extractions` whose rows a write would only put back: the
    /// graph holds the same content hash, and the file whole and with SCIP data
    /// on it (`GraphQuery::whole_enriched_files`). A file SCIP never touched
    /// has nothing to lose and is written as always. A failed read answers
    /// none.
    fn unchanged_enriched_files(&self, extractions: &[FileExtraction]) -> HashSet<String> {
        let find = || -> Result<HashSet<String>> {
            let stored = self.get_file_hashes()?;
            let same: Vec<&str> = extractions
                .iter()
                .filter(|e| stored.get(&e.file) == Some(&e.content_hash))
                .map(|e| e.file.as_str())
                .collect();
            let conn = self.store.connection()?;
            GraphQuery::new(&conn, self.scope).whole_enriched_files(&same)
        };
        find().unwrap_or_else(|e| {
            eprintln!("warning: could not look for unchanged files; writing them all: {e:#}");
            HashSet::new()
        })
    }

    /// Delete all graph data for the given files. Caller manages the transaction.
    fn delete_files_data(
        &self,
        conn: &GatedConnection<'_>,
        extractions: &[FileExtraction],
        witness: &crate::graph::store::WriteLock,
    ) -> Result<()> {
        let file_list: Vec<String> = extractions
            .iter()
            .map(|e| format!("'{}'", crate::escape_str(&e.file)))
            .collect();
        let files: Vec<&str> = files_of(extractions).collect();
        // A version that was never written to its end goes first, whole: the deletes
        // below reach a file's statements through an edge such a version may lack.
        crate::graph::complete::discard_incomplete(&self.store, conn, witness, &files, self.scope)?;
        if self.store.several_views(conn)? {
            return crate::graph::view_share::leave_files(conn, &files, self.scope);
        }
        let files_in = file_list.join(", ");
        // Every row is found by the file's path, never by a key, so that a row the view's
        // map has lost is still replaced (see `GraphStore::remove_file_conn`).
        let in_view_f = self.scope.holds("f");
        let in_view_s = self.scope.holds("s");
        let in_view_m = self.scope.holds("m");

        let _ = conn.query(&format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE s.file IN [{files_in}] AND {in_view_s} DETACH DELETE st"
        ));
        let _ = conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.file IN [{files_in}] AND {in_view_s} DETACH DELETE s"
        ));
        let _ = conn.query(&format!(
            "MATCH (f:File) WHERE f.id IN [{files_in}] AND {in_view_f} DETACH DELETE f"
        ));
        let _ = conn.query(&format!(
            "MATCH (m:Module) WHERE m.file IN [{files_in}] AND {in_view_m} DETACH DELETE m"
        ));

        Ok(())
    }
}

/// The paths of the files a batch writes.
fn files_of(extractions: &[FileExtraction]) -> impl Iterator<Item = &str> {
    extractions.iter().map(|e| e.file.as_str())
}

#[cfg(test)]
mod copy_refusal_tests {
    use super::*;
    use crate::model::{FileExtraction, Relation, RelationKind, Span, Symbol, SymbolKind};

    fn symbol(file: &str, name: &str) -> Symbol {
        Symbol {
            scip_id: None,
            id: format!("{file}::{name}"),
            name: name.to_string(),
            kind: SymbolKind::Function,
            span: Span {
                file: file.to_string(),
                start_line: 1,
                start_col: 0,
                end_line: 2,
                end_col: 0,
            },
            signature_hash: format!("hash_{file}_{name}"),
            parent: None,
            language: "python".to_string(),
            visibility: Some("public".to_string()),
            docstring: None,
            complexity: 1,
            parameters: None,
            return_type: None,
        }
    }

    fn extraction(file: &str, calls: Option<&str>) -> FileExtraction {
        let f = symbol(file, "f");
        let relations = calls
            .map(|target| {
                vec![Relation {
                    source_id: f.id.clone(),
                    target_id: format!("{target}::f"),
                    kind: RelationKind::Calls,
                    span: None,
                    receiver: None,
                }]
            })
            .unwrap_or_default();
        FileExtraction {
            file: file.to_string(),
            language: "python".to_string(),
            content_hash: format!("h_{file}"),
            symbols: vec![f],
            relations,
            statements: Vec::new(),
        }
    }

    fn count(backend: &KuzuBackend, cypher: &str) -> String {
        let conn = backend.inner().connection().unwrap();
        let mut r = conn.query(cypher).unwrap();
        r.next().unwrap()[0].to_string()
    }

    /// A batch over 100 files into a graph that already holds rows deletes the old rows
    /// and COPYs the new. If the COPY could not run (the fold it needs first was
    /// refused), it must say so BEFORE the delete: after a committed delete the batch's
    /// rows are gone and the captured incoming edges exist only in memory.
    #[test]
    fn a_refused_bulk_batch_deletes_nothing_and_keeps_its_incoming_edges() {
        let dir = tempfile::tempdir().unwrap();
        let backend = KuzuBackend::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        let mut first: Vec<FileExtraction> = (0..101)
            .map(|i| extraction(&format!("pkg/m{i}.py"), None))
            .collect();
        // A file the second batch does not re-extract calls into the first file:
        // an edge INTO a replaced symbol, which only `IncomingEdges` keeps alive.
        first.push(extraction("other/caller.py", Some("pkg/m0.py")));
        backend.upsert_files_bulk(&first, true).unwrap();
        assert_eq!(
            count(&backend, "MATCH (:Symbol {id: 'other/caller.py::f'})-[r:CALLS]->(:Symbol {id: 'pkg/m0.py::f'}) RETURN count(r)"),
            "1",
            "the fixture needs the incoming edge"
        );

        // The handle's fold is latched (a failed fold earlier): every COPY must refuse.
        backend.inner().stop_if_committed_but_fold_failed(
            "Transaction committed successfully, but the post-commit checkpoint failed.",
        );
        let second: Vec<FileExtraction> = (0..101)
            .map(|i| extraction(&format!("pkg/m{i}.py"), None))
            .collect();
        let err = backend
            .upsert_files_bulk(&second, false)
            .expect_err("a latched handle cannot run the batch's COPYs");
        assert!(err.to_string().contains("COPY not run"), "{err}");

        assert_eq!(
            count(
                &backend,
                "MATCH (s:Symbol) WHERE s.file STARTS WITH 'pkg/' RETURN count(s)"
            ),
            "101",
            "the refused batch deleted rows"
        );
        assert_eq!(
            count(&backend, "MATCH (:Symbol {id: 'other/caller.py::f'})-[r:CALLS]->(:Symbol {id: 'pkg/m0.py::f'}) RETURN count(r)"),
            "1",
            "the incoming edge was lost"
        );
    }

    /// A brand-new project's first fold is the one the first COPY asks for, on a schema
    /// of a few KB. If that fold stamped the growth baseline, the 10x ratio would be
    /// measured from the empty schema and the first real index would be refused as "44x
    /// its recorded healthy size". Only a fold that is not a COPY's preflight may stamp;
    /// the stamp after the bulk write records the real size.
    #[test]
    fn the_first_copy_fold_of_a_new_project_does_not_anchor_the_growth_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        // Floor off, so the ratio bites at test size, as it does on a real project
        // past the 128 MiB floor.
        std::fs::write(ig.join("config.toml"), "[graph]\ngrowth_min_bytes = 0\n").unwrap();
        let backend = KuzuBackend::open(&ig.join(crate::graph::names::STEM)).unwrap();
        backend
            .inner()
            .connection()
            .unwrap()
            .query("CREATE (:Symbol {vkey: 'v0:x', id: 'x', name: 'x', kind: 'Function', file: 'x.py'})")
            .unwrap(); // a pending WAL, so the fold has work

        backend.inner().fold_before_copy().unwrap();
        assert!(
            !crate::graph::store_util::healthy_baseline_recorded(&ig),
            "a COPY's preflight fold stamped the empty schema as the healthy size"
        );

        let files: Vec<FileExtraction> = (0..400)
            .map(|i| extraction(&format!("pkg{}/m{i}.py", i % 10), None))
            .collect();
        backend
            .upsert_files_bulk(&files, true)
            .expect("the first bulk write of a new project must not be refused");
        let stamped = std::fs::read_to_string(ig.join(crate::graph::names::HEALTH))
            .expect("the bulk write records the baseline");
        let v: serde_json::Value = serde_json::from_str(&stamped).unwrap();
        let recorded = v["healthy_size_bytes"].as_u64().unwrap();
        let real = std::fs::metadata(ig.join(crate::graph::names::STEM))
            .unwrap()
            .len();
        assert!(
            recorded * 2 > real,
            "the baseline ({recorded}) is far below the graph's real size ({real})"
        );
    }
}
