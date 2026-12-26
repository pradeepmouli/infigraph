use std::collections::HashMap;

use super::gated::GatedConnection;
use super::scip_carry::ScipCarry;
use anyhow::{Context, Result};

use super::schema::ensure_custom_edge_table;
use super::scope::Scope;
use super::store::{GraphStore, WriteLock};
use super::store_util::{escape, IncomingEdges};
use crate::model::{FileExtraction, RelationKind};

impl GraphStore {
    /// Insert a file extraction into the graph.
    /// Removes old data for the file first (incremental update).
    ///
    /// The rows it removes are `scope`'s, and the rows it writes carry `scope`'s bit.
    pub fn upsert_file(&self, extraction: &FileExtraction, scope: Scope) -> Result<()> {
        let lock = self.write_lock()?;

        // Preflight disk headroom before any COPY/UNWIND write (see
        // store_util::check_disk_headroom). This is the single-file write
        // entry point `CodeIndex::index_file` (a public API) reaches --
        // distinct from, and not covered by, the bulk-path preflight in
        // `KuzuBackend::upsert_files_bulk`.
        if let Some(dir) = self.db_dir() {
            let projected = super::store_util::estimate_extractions_write_bytes(
                std::slice::from_ref(extraction),
            );
            if let Err(shortfall) = super::store_util::check_disk_headroom(dir, projected) {
                anyhow::bail!(
                    "{}{shortfall}",
                    crate::graph::growth_gate::WRITE_REFUSED_PREFIX
                );
            }
            // R3.1.4d/#100: circuit breaker against the runaway-graph-growth
            // pattern, same call site as the disk-headroom preflight above.
            if let Err(msg) = super::store_util::check_graph_growth_ratio(dir, self.db_path()) {
                anyhow::bail!("{}{msg}", crate::graph::growth_gate::WRITE_REFUSED_PREFIX);
            }
        }

        let _phase = crate::write_phase::enter(&"index-file: upsert", 1);
        let conn = self.connection()?;
        // The write, the view's generation, then the mark that says the version is
        // whole (`graph::complete`): nothing the version needs comes after the mark.
        let finish = |conn: &GatedConnection<'_>, also: Vec<String>| -> Result<()> {
            self.bump_ast_generation_conn(conn, &lock, scope)?;
            let whole =
                std::iter::once(extraction.file.as_str()).chain(also.iter().map(String::as_str));
            super::complete::mark_complete(conn, whole, scope)
        };
        if self.several_views(&conn)? {
            // All or nothing: a version half written here would be the half another
            // view takes when it comes to hold the same content.
            drop(conn);
            self.transaction(|conn| {
                let also = self.write_file_conn(conn, extraction, &lock, scope)?;
                finish(conn, also)
            })
            .context("writing one file on a store of several views")?;
        } else {
            let also = self.write_file_conn(&conn, extraction, &lock, scope)?;
            finish(&conn, also)?;
        }
        if let Some(dir) = self.db_dir() {
            super::store_util::stamp_healthy_graph_size_if_unset(
                dir,
                &dir.join(crate::graph::names::STEM),
            );
        }
        Ok(())
    }

    /// Replace the rows of one file and say that its version is whole. For a caller
    /// that holds a connection and counts generations itself; [`Self::upsert_file`]
    /// is the write a file edit goes through.
    pub fn upsert_file_conn(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        witness: &WriteLock,
        scope: Scope,
    ) -> Result<()> {
        let also = self.write_file_conn(conn, extraction, witness, scope)?;
        let whole =
            std::iter::once(extraction.file.as_str()).chain(also.iter().map(String::as_str));
        super::complete::mark_complete(conn, whole, scope)
    }

    /// Replace the rows of one file. The version is not marked whole here: the caller
    /// does that last, for this file and for the files this returns, which are the ones
    /// outside it whose edges into it were taken away and put back by this write.
    fn write_file_conn(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        witness: &WriteLock,
        scope: Scope,
    ) -> Result<Vec<String>> {
        // Edges into this file's symbols from other files die with the
        // DETACH DELETE below and are not re-extracted, so read them first.
        let incoming = IncomingEdges::capture(conn, &[extraction.file.as_str()], scope)?;
        let scip = ScipCarry::capture(conn, std::slice::from_ref(extraction), scope)?;
        // A version of the file that was never written to its end goes first, whole.
        let file = [extraction.file.as_str()];
        super::complete::discard_incomplete(self, conn, witness, &file, scope)?;
        if self.several_views(conn)? {
            // Another view may hold these rows: the view lets go of them (`view_share`).
            super::view_share::leave_files(conn, &file, scope)?;
            self.upsert_file_conn_no_delete(conn, extraction, witness, scope)?;
            scip.restore(conn)?;
            incoming.restore(conn)?;
            return Ok(Vec::new());
        }
        // Nothing here is one transaction on a store of one view. The files that own
        // the edges read above are short of them until they are written back.
        let callers = super::complete::mark_incomplete(conn, &incoming.source_files(), scope)?;
        // Remove the file's old rows, each found by the file's path and never by a key
        // (see `remove_file_conn`): `Module` last, `File` by its id.
        let file_lit = escape(&extraction.file);
        let in_view_s = scope.holds("s");
        let in_view_f = scope.holds("f");
        let in_view_m = scope.holds("m");
        let _ = conn.query(&format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE s.file = '{file_lit}' AND {in_view_s} DETACH DELETE st"
        ));
        let _ = conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.file = '{file_lit}' AND {in_view_s} DETACH DELETE s"
        ));
        let _ = conn.query(&format!(
            "MATCH (f:File) WHERE f.id = '{file_lit}' AND {in_view_f} DETACH DELETE f"
        ));
        let _ = conn.query(&format!(
            "MATCH (m:Module) WHERE m.file = '{file_lit}' AND {in_view_m} DETACH DELETE m"
        ));
        self.upsert_file_conn_no_delete(conn, extraction, witness, scope)?;
        scip.restore(conn)?;
        incoming.restore(conn)?;
        Ok(callers)
    }

    pub fn upsert_file_conn_no_delete(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        _witness: &WriteLock,
        scope: Scope,
    ) -> Result<()> {
        // The rows written below are keyed by this version of the file.
        conn.key_map_file(scope, &extraction.file, &extraction.content_hash)?;
        // On a store of several views the version may be there already, written by
        // another view: this one takes it as it stands and inserts no row of it.
        let reached = self.several_views(conn)?
            && super::view_share::reach_versions(conn, std::slice::from_ref(extraction), scope)?
                .contains(&extraction.file);
        if !reached {
            self.insert_version_rows(conn, extraction, scope)?;
        }
        super::complete::cut_write_if_asked("rows")?;
        self.write_version_edges(conn, extraction, scope)?;
        if !reached {
            self.insert_version_statements(conn, extraction, scope)?;
        }
        Ok(())
    }

    /// The rows of one file version, with no edge to any other row. For a batch on a
    /// store of several views, which places every file's rows before it writes any
    /// file's edges ([`Self::write_version_edges`]), so that an edge to a file later in
    /// the batch finds its target. The view's map must name the version already.
    pub(super) fn insert_version(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        scope: Scope,
    ) -> Result<()> {
        self.insert_version_rows(conn, extraction, scope)?;
        self.insert_version_statements(conn, extraction, scope)
    }

    /// The `Module`, `File` and `Symbol` rows of one file version, with the edges that tie
    /// them together.
    fn insert_version_rows(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        scope: Scope,
    ) -> Result<()> {
        let views = scope.bit();
        // Insert module node
        let module_id = &extraction.file;
        let module_name = extraction
            .file
            .rsplit_once('/')
            .map(|(_, f)| f)
            .unwrap_or(&extraction.file);
        let insert_module = format!(
            "CREATE (m:Module {{{}id: '{}', name: '{}', file: '{}', language: '{}', content_hash: '{}', views: {views}, complete: false}})",
            scope.key_field_for("Module", module_id),
            escape(module_id),
            escape(module_name),
            escape(&extraction.file),
            escape(&extraction.language),
            escape(&extraction.content_hash),
        );
        conn.query(&insert_module)
            .context("failed to insert module")?;

        // Insert File node
        let file_name = extraction
            .file
            .rsplit_once('/')
            .map(|(_, f)| f)
            .unwrap_or(&extraction.file);
        let symbol_count = extraction.symbols.len() as i32;
        let insert_file = format!(
            "CREATE (f:File {{{}id: '{}', name: '{}', path: '{}', language: '{}', symbol_count: {}, views: {views}}})",
            scope.key_field_for("File", &extraction.file),
            escape(&extraction.file),
            escape(file_name),
            escape(&extraction.file),
            escape(&extraction.language),
            symbol_count,
        );
        conn.query(&insert_file)
            .context("failed to insert file node")?;

        // Folder hierarchy is handled in bulk by upsert_folders_bulk — skip per-file here

        // Batch insert symbols via UNWIND
        if !extraction.symbols.is_empty() {
            let cat = super::store_util::classify_file(&extraction.file);
            let sym_rows: Vec<String> = extraction.symbols.iter().map(|sym| {
                format!(
                    "{{{}id: '{}', name: '{}', kind: '{}', file: '{}', start_line: {}, end_line: {}, signature_hash: '{}', language: '{}', visibility: '{}', parent: '{}', docstring: '{}', complexity: {}, parameters: '{}', return_type: '{}', category: '{}'}}",
                    scope.key_field_for("Symbol", &sym.id),
                    escape(&sym.id),
                    escape(&sym.name),
                    sym.kind.as_str(),
                    escape(&extraction.file),
                    sym.span.start_line,
                    sym.span.end_line,
                    escape(&sym.signature_hash),
                    escape(&sym.language),
                    escape(sym.visibility.as_deref().unwrap_or("")),
                    escape(sym.parent.as_deref().unwrap_or("")),
                    escape(sym.docstring.as_deref().unwrap_or("")),
                    sym.complexity,
                    escape(sym.parameters.as_deref().unwrap_or("")),
                    escape(sym.return_type.as_deref().unwrap_or("")),
                    cat,
                )
            }).collect();
            let batch_insert = format!(
                "UNWIND [{}] AS s CREATE (:Symbol {{{}id: s.id, name: s.name, kind: s.kind, file: s.file, start_line: s.start_line, end_line: s.end_line, signature_hash: s.signature_hash, language: s.language, visibility: s.visibility, parent: s.parent, docstring: s.docstring, complexity: s.complexity, parameters: s.parameters, return_type: s.return_type, category: s.category, views: {views}}})",
                sym_rows.join(", "),
                scope.key_from("s")
            );
            conn.query(&batch_insert)
                .context("failed to batch insert symbols")?;

            // Batch CONTAINS edges: module -> symbols
            let sym_ids: Vec<&str> = extraction.symbols.iter().map(|s| s.id.as_str()).collect();
            let contains_batch = super::store_util::fanout_edge_statement(
                "Module", "Symbol", "CONTAINS", module_id, &sym_ids, scope,
            );
            self.pass_over(conn, conn.query(&contains_batch).map(|_| ()))?;

            // Batch DEFINES edges: file -> symbols
            let defines_batch = super::store_util::fanout_edge_statement(
                "File",
                "Symbol",
                "DEFINES",
                &extraction.file,
                &sym_ids,
                scope,
            );
            self.pass_over(conn, conn.query(&defines_batch).map(|_| ()))?;
        }
        Ok(())
    }

    /// What becomes of a statement the one-view writers pass over when it fails.
    ///
    /// On a store of several views it is the write's failure. Every write there runs in
    /// one transaction, and the engine ends a transaction at the first statement that
    /// fails: what ran before is undone, and what runs after would commit one statement
    /// at a time, leaving half a version that another view could come to hold. Stopping
    /// here leaves nothing. On a store of one view the failure is passed over, as before.
    fn pass_over<E: std::fmt::Display>(
        &self,
        conn: &GatedConnection<'_>,
        outcome: std::result::Result<(), E>,
    ) -> Result<()> {
        match outcome {
            Err(e) if self.several_views(conn)? => Err(anyhow::anyhow!(
                "a statement of a file's write failed on a store of several views: {e}"
            )),
            _ => Ok(()),
        }
    }

    /// The edges from one file version's rows to whatever they name, in `scope`.
    pub(super) fn write_version_edges(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        scope: Scope,
    ) -> Result<()> {
        // Batch insert relationships grouped by type
        let mut calls_pairs: Vec<(&str, &str)> = Vec::new();
        let mut inherits_pairs: Vec<(&str, &str)> = Vec::new();
        let mut implements_pairs: Vec<(&str, &str)> = Vec::new();
        let mut tested_by_pairs: Vec<(&str, &str)> = Vec::new();
        let mut imports_pairs: Vec<(&str, &str)> = Vec::new();
        let mut reads_pairs: Vec<(&str, &str)> = Vec::new();
        let mut writes_pairs: Vec<(&str, &str)> = Vec::new();
        let mut custom_pairs: HashMap<String, Vec<(&str, &str)>> = HashMap::new();
        for rel in &extraction.relations {
            match &rel.kind {
                RelationKind::Calls | RelationKind::CalledBy => {
                    calls_pairs.push((&rel.source_id, &rel.target_id))
                }
                RelationKind::Inherits | RelationKind::InheritedBy => {
                    inherits_pairs.push((&rel.source_id, &rel.target_id))
                }
                RelationKind::Implements | RelationKind::ImplementedBy => {
                    implements_pairs.push((&rel.source_id, &rel.target_id))
                }
                RelationKind::TestedBy | RelationKind::Tests => {
                    tested_by_pairs.push((&rel.source_id, &rel.target_id))
                }
                RelationKind::Imports | RelationKind::ImportedBy => {
                    imports_pairs.push((&rel.source_id, &rel.target_id))
                }
                RelationKind::Reads => reads_pairs.push((&rel.source_id, &rel.target_id)),
                RelationKind::Writes => writes_pairs.push((&rel.source_id, &rel.target_id)),
                RelationKind::Custom(name) => {
                    custom_pairs
                        .entry(name.clone())
                        .or_default()
                        .push((&rel.source_id, &rel.target_id));
                }
                _ => {}
            }
        }
        for (rel_type, pairs) in [
            ("CALLS", &calls_pairs),
            ("INHERITS", &inherits_pairs),
            ("IMPLEMENTS", &implements_pairs),
            ("TESTED_BY", &tested_by_pairs),
            ("READS", &reads_pairs),
            ("WRITES", &writes_pairs),
        ] {
            super::store_util::write_absent_edges(
                conn, "Symbol", "Symbol", rel_type, pairs, scope,
            )?;
        }
        super::store_util::write_absent_edges(
            conn,
            "Module",
            "Module",
            "IMPORTS",
            &imports_pairs,
            scope,
        )?;
        for (edge_name, pairs) in &custom_pairs {
            self.pass_over(conn, ensure_custom_edge_table(conn, edge_name).map(|_| ()))?;
            super::store_util::write_absent_edges(
                conn, "Symbol", "Symbol", edge_name, pairs, scope,
            )?;
        }
        Ok(())
    }

    /// The `Statement` rows of one file version, each tied to its symbol.
    fn insert_version_statements(
        &self,
        conn: &GatedConnection<'_>,
        extraction: &FileExtraction,
        scope: Scope,
    ) -> Result<()> {
        let views = scope.bit();
        // Insert Statement nodes + HAS_STATEMENT edges
        if !extraction.statements.is_empty() {
            let stmt_rows: Vec<String> = extraction.statements.iter().map(|s| {
                format!(
                    "{{{}id: '{}', kind: '{}', condition: '{}', start_line: {}, end_line: {}, depth: {}, parent_symbol: '{}'}}",
                    scope.key_field_for("Statement", &s.id),
                    escape(&s.id), s.kind.as_str(), escape(&s.condition),
                    s.start_line, s.end_line, s.depth, escape(&s.parent_symbol),
                )
            }).collect();
            let created = conn.query(&format!(
                "UNWIND [{}] AS s CREATE (:Statement {{{}id: s.id, kind: s.kind, condition: s.condition, start_line: s.start_line, end_line: s.end_line, depth: s.depth, parent_symbol: s.parent_symbol, views: {views}}})",
                stmt_rows.join(", "),
                scope.key_from("s")
            ));
            self.pass_over(conn, created.map(|_| ()))?;

            let edge_rows: Vec<String> = extraction
                .statements
                .iter()
                .map(|s| {
                    format!(
                        "{{a: {}, b: {}}}",
                        scope.key_lit_for("Symbol", &s.parent_symbol),
                        scope.key_lit_for("Statement", &s.id)
                    )
                })
                .collect();
            let tied = conn.query(&super::store_util::pair_edge_statement(
                "Symbol",
                "Statement",
                "HAS_STATEMENT",
                &edge_rows.join(", "),
                scope,
            ));
            self.pass_over(conn, tied.map(|_| ()))?;
        }

        Ok(())
    }

    /// Create Folder nodes for each ancestor directory and wire up
    /// CONTAINS_FOLDER (parent -> child) and CONTAINS_FILE (leaf folder -> file) edges.
    #[allow(dead_code)]
    fn upsert_folder_hierarchy(
        &self,
        conn: &GatedConnection<'_>,
        file_path: &str,
        scope: Scope,
    ) -> Result<()> {
        let views = scope.bit();
        let in_view_d = scope.holds("d");
        let in_view_p = scope.holds("p");
        let in_view_c = scope.holds("c");
        let in_view_f = scope.holds("f");
        // Split the file path into components: "src/graph/store.rs" -> ["src", "graph"]
        let parts: Vec<&str> = file_path.rsplitn(2, '/').collect();
        let dir_path = if parts.len() == 2 {
            parts[1]
        } else {
            return Ok(());
        };

        // Collect all ancestor folders: "src/graph" -> ["src", "src/graph"]
        let segments: Vec<&str> = dir_path.split('/').collect();
        let mut folder_paths: Vec<String> = Vec::with_capacity(segments.len());
        for i in 0..segments.len() {
            let path = segments[..=i].join("/");
            folder_paths.push(path);
        }

        // Create Folder nodes (MERGE-style: only create if not exists)
        for folder_path in &folder_paths {
            let folder_name = folder_path
                .rsplit_once('/')
                .map(|(_, n)| n)
                .unwrap_or(folder_path);
            let merge_folder = format!(
                "MERGE (d:Folder {{id: '{}'}}) ON CREATE SET d.views = {views}",
                escape(folder_path),
            );
            // Try MERGE first; if Kuzu doesn't support MERGE, fall back to conditional create
            if conn.query(&merge_folder).is_err() {
                // Check if it already exists
                let check = format!(
                    "MATCH (d:Folder) WHERE d.id = '{}' AND {in_view_d} RETURN d.id",
                    escape(folder_path)
                );
                let mut result = conn
                    .query(&check)
                    .map_err(|e| anyhow::anyhow!("folder check failed: {e}"))?;
                if result.next().is_none() {
                    let create = format!(
                        "CREATE (d:Folder {{id: '{}', name: '{}', path: '{}', views: {views}}})",
                        escape(folder_path),
                        escape(folder_name),
                        escape(folder_path),
                    );
                    let _ = conn.query(&create);
                }
            } else {
                // MERGE succeeded but may not have set name/path; update them
                let update = format!(
                    "MATCH (d:Folder) WHERE d.id = '{}' AND {in_view_d} SET d.name = '{}', d.path = '{}'",
                    escape(folder_path),
                    escape(folder_name),
                    escape(folder_path),
                );
                let _ = conn.query(&update);
            }
        }

        // Create CONTAINS_FOLDER edges between consecutive folders
        for i in 1..folder_paths.len() {
            let parent = &folder_paths[i - 1];
            let child = &folder_paths[i];
            // Check if edge already exists
            let check_edge = format!(
                "MATCH (p:Folder)-[:CONTAINS_FOLDER]->(c:Folder) WHERE p.id = '{}' AND c.id = '{}' AND {in_view_p} RETURN p.id",
                escape(parent),
                escape(child),
            );
            let mut result = conn
                .query(&check_edge)
                .map_err(|e| anyhow::anyhow!("edge check failed: {e}"))?;
            if result.next().is_none() {
                let create_edge = format!(
                    "MATCH (p:Folder), (c:Folder) WHERE p.id = '{}' AND c.id = '{}' AND {in_view_p} AND {in_view_c} CREATE (p)-[:CONTAINS_FOLDER {{views: {views}}}]->(c)",
                    escape(parent),
                    escape(child),
                );
                let _ = conn.query(&create_edge);
            }
        }

        // Create CONTAINS_FILE edge from leaf folder to File node
        if let Some(leaf_folder) = folder_paths.last() {
            let check_edge = format!(
                "MATCH (d:Folder)-[:CONTAINS_FILE]->(f:File) WHERE d.id = '{}' AND {} AND {in_view_d} RETURN d.id",
                escape(leaf_folder),
                scope.id_is_for("File", "f", file_path),
            );
            let mut result = conn
                .query(&check_edge)
                .map_err(|e| anyhow::anyhow!("edge check failed: {e}"))?;
            if result.next().is_none() {
                let create_edge = format!(
                    "MATCH (d:Folder), (f:File) WHERE d.id = '{}' AND {} AND {in_view_d} AND {in_view_f} CREATE (d)-[:CONTAINS_FILE {{views: {views}}}]->(f)",
                    escape(leaf_folder),
                    scope.id_is_for("File", "f", file_path),
                );
                let _ = conn.query(&create_edge);
            }
        }

        Ok(())
    }
}
