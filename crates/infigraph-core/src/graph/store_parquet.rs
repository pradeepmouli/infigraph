use std::sync::Arc;

use super::gated::GatedConnection;
use anyhow::Result;
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::DataType;

use super::parquet_loader;
use super::scope::Scope;
use super::store::{GraphStore, WriteLock};
use super::store_util::{
    copy_edges_with_bad_record_retry, escape, fwd_slash_path, staging_parquet,
    unwind_edges_from_pairs,
};
use crate::model::{FileExtraction, RelationKind};

/// Where the bulk loader looks for the module an import names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportsFrom {
    /// Among the files of the batch, and the loader writes the `IMPORTS` edges. Right
    /// when the batch is every file the graph will hold: a full index.
    TheBatch,
    /// Among every module the graph holds, which the loader cannot see: it writes no
    /// `IMPORTS` edge, and its caller writes them once the batch is loaded
    /// (`store_util::write_resolved_imports`). For a batch over a graph that holds other
    /// files, where an import mostly names a file outside the batch, and where the one
    /// file of the batch that answers to a name is not the only one that does.
    TheGraph,
}

impl GraphStore {
    /// Create Folder nodes and edges for a set of file paths in bulk.
    /// More efficient than per-file upsert_folder_hierarchy calls.
    pub fn upsert_folders_bulk(&self, file_paths: &[&str], scope: Scope) -> Result<()> {
        let lock = self.write_lock()?;
        let conn = self.connection()?;
        self.upsert_folders_bulk_conn(&conn, file_paths, &lock, scope)
    }

    pub fn upsert_folders_bulk_conn(
        &self,
        conn: &GatedConnection<'_>,
        file_paths: &[&str],
        _witness: &WriteLock,
        scope: Scope,
    ) -> Result<()> {
        let views = scope.bit();
        let mut all_folders: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for file_path in file_paths {
            let parts: Vec<&str> = file_path.rsplitn(2, '/').collect();
            if parts.len() < 2 {
                continue;
            }
            let dir_path = parts[1];
            let segments: Vec<&str> = dir_path.split('/').collect();
            for i in 0..segments.len() {
                all_folders.insert(segments[..=i].join("/"));
            }
        }

        if all_folders.is_empty() {
            return Ok(());
        }

        // Write Folder nodes to parquet
        let folder_pq = staging_parquet("infigraph_folders");
        {
            let ids: Vec<&str> = all_folders.iter().map(|s| s.as_str()).collect();
            let names: Vec<&str> = all_folders
                .iter()
                .map(|fp| fp.rsplit_once('/').map(|(_, n)| n).unwrap_or(fp.as_str()))
                .collect();
            let paths: Vec<&str> = all_folders.iter().map(|s| s.as_str()).collect();
            parquet_loader::write_node_parquet(
                &folder_pq,
                &[
                    ("id", DataType::Utf8),
                    ("name", DataType::Utf8),
                    ("path", DataType::Utf8),
                    ("views", DataType::Int64),
                ],
                vec![
                    Arc::new(StringArray::from(ids)),
                    Arc::new(StringArray::from(names)),
                    Arc::new(StringArray::from(paths)),
                    Arc::new(Int64Array::from(vec![views; all_folders.len()])),
                ],
            )?;
        }

        // Collect edge pairs in memory
        let cf_pairs: Vec<(String, String)> = all_folders
            .iter()
            .filter_map(|child| {
                child
                    .rsplit_once('/')
                    .map(|(p, _)| p)
                    .and_then(|parent_path| {
                        if all_folders.contains(parent_path) {
                            Some((parent_path.to_string(), child.clone()))
                        } else {
                            None
                        }
                    })
            })
            .collect();

        let cfile_pairs: Vec<(String, String)> = file_paths
            .iter()
            .filter_map(|fp| {
                let parts: Vec<&str> = fp.rsplitn(2, '/').collect();
                if parts.len() < 2 {
                    return None;
                }
                Some((parts[1].to_string(), fp.to_string()))
            })
            .collect();

        // #153: same gap as the node COPYs in `upsert_all_parquet_conn` --
        // these three run straight through `conn.query` rather than through
        // the self-gating `copy_edges_with_bad_record_retry`, so nothing
        // re-checked growth between them.
        let mut gate = self.growth_gate(1);
        gate.tick()?;
        // COPY only into an EMPTY Folder table (a fresh or full index). Once folders
        // exist, a COPY of paths that include them fails by design, and a node COPY that
        // fails while the table holds rows not yet checkpointed loses keys and leaves
        // rolled-back rows behind (lbug #1524/#1650, heap corruption): the incremental
        // path is the MERGE one, never a COPY that is expected to fail.
        // Any view's folders: the COPY fails on a key another view already wrote.
        let folders_exist = conn
            .query("MATCH (f:Folder) RETURN f.id LIMIT 1")
            .map(|mut r| r.next().is_some())
            .unwrap_or(true);
        let copy_ok = !folders_exist
            && conn
                .query(&format!(
                    "COPY Folder (id, name, path, views) FROM '{}'",
                    fwd_slash_path(&folder_pq)
                ))
                .is_ok();

        if copy_ok {
            // Write edge parquet files and COPY FROM
            let cf_pq = staging_parquet("infigraph_contains_folder");
            let cf_refs: Vec<(&str, &str)> = cf_pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            parquet_loader::write_scoped_edge_parquet(&cf_pq, &cf_refs, views)?;
            gate.tick()?;
            if let Err(e) = conn.query(&format!(
                "COPY CONTAINS_FOLDER (views) FROM '{}'",
                fwd_slash_path(&cf_pq)
            )) {
                eprintln!("warn: COPY CONTAINS_FOLDER failed ({e}), using UNWIND fallback");
                unwind_edges_from_pairs(
                    self,
                    conn,
                    &cf_refs,
                    "CONTAINS_FOLDER",
                    "Folder",
                    "Folder",
                    scope,
                )?;
            }
            let _ = std::fs::remove_file(&cf_pq);

            let cfile_pq = staging_parquet("infigraph_contains_file");
            let cfile_refs: Vec<(&str, &str)> = cfile_pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            // The file names a `File` by its key; the fallback below takes the ids.
            let cfile_keys =
                super::store_util::key_pairs(conn, scope, "Folder", "File", &cfile_pairs)?;
            let cfile_key_refs: Vec<(&str, &str)> = cfile_keys
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            parquet_loader::write_scoped_edge_parquet(&cfile_pq, &cfile_key_refs, views)?;
            gate.tick()?;
            if let Err(e) = conn.query(&format!(
                "COPY CONTAINS_FILE (views) FROM '{}'",
                fwd_slash_path(&cfile_pq)
            )) {
                eprintln!("warn: COPY CONTAINS_FILE failed ({e}), using UNWIND fallback");
                unwind_edges_from_pairs(
                    self,
                    conn,
                    &cfile_refs,
                    "CONTAINS_FILE",
                    "Folder",
                    "File",
                    scope,
                )?;
            }
            let _ = std::fs::remove_file(&cfile_pq);
        } else {
            // Incremental path: some folders may already exist. Use UNWIND with MERGE semantics.
            const CHUNK: usize = 500;
            for chunk in all_folders.iter().collect::<Vec<_>>().chunks(CHUNK) {
                let items: Vec<String> = chunk
                    .iter()
                    .map(|fp| {
                        let name = fp.rsplit_once('/').map(|(_, n)| n).unwrap_or(fp);
                        format!(
                            "{{id: '{}', name: '{}', path: '{}'}}",
                            escape(fp),
                            escape(name),
                            escape(fp)
                        )
                    })
                    .collect();
                let _ = conn.query(&format!(
                    "UNWIND [{}] AS f MERGE (d:Folder {{id: f.id}}) ON CREATE SET d.name = f.name, d.path = f.path, d.views = {views} ON MATCH SET d.name = f.name, d.path = f.path",
                    items.join(", ")
                ));
            }
            let cf_refs: Vec<(&str, &str)> = cf_pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            unwind_edges_from_pairs(
                self,
                conn,
                &cf_refs,
                "CONTAINS_FOLDER",
                "Folder",
                "Folder",
                scope,
            )?;
            let cfile_refs: Vec<(&str, &str)> = cfile_pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            unwind_edges_from_pairs(
                self,
                conn,
                &cfile_refs,
                "CONTAINS_FILE",
                "Folder",
                "File",
                scope,
            )?;
        }

        let _ = std::fs::remove_file(&folder_pq);
        Ok(())
    }

    /// Bulk write all extractions using COPY FROM Parquet -- binary format eliminates escaping issues.
    /// Used for --full index, and for an incremental batch of more than a hundred files
    /// (`KuzuBackend::upsert_files_bulk`); a smaller one uses upsert_file_conn_no_delete.
    pub fn upsert_all_parquet(&self, extractions: &[FileExtraction], scope: Scope) -> Result<()> {
        if extractions.is_empty() {
            return Ok(());
        }
        let lock = self.write_lock()?;
        let conn = self.connection()?;
        self.upsert_all_parquet_conn(&conn, extractions, &lock, scope)
    }

    pub fn upsert_all_parquet_conn(
        &self,
        conn: &GatedConnection<'_>,
        extractions: &[FileExtraction],
        witness: &WriteLock,
        scope: Scope,
    ) -> Result<()> {
        self.load_parquet_conn(conn, extractions, witness, scope, ImportsFrom::TheBatch)
    }

    /// [`Self::upsert_all_parquet_conn`], saying where an import's module is looked for.
    pub(crate) fn load_parquet_conn(
        &self,
        conn: &GatedConnection<'_>,
        extractions: &[FileExtraction],
        _witness: &WriteLock,
        scope: Scope,
        imports: ImportsFrom,
    ) -> Result<()> {
        if extractions.is_empty() {
            return Ok(());
        }
        let views = scope.bit();
        // The rows loaded below are keyed by these versions of the files.
        for e in extractions {
            conn.key_map_file(scope, &e.file, &e.content_hash)?;
        }

        let mut known_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for e in extractions {
            for sym in &e.symbols {
                known_ids.insert(sym.id.clone());
            }
        }
        let mut sym_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let known_module_ids: std::collections::HashSet<String> =
            extractions.iter().map(|e| e.file.clone()).collect();
        // module-basename (no extension) -> Module file id, for resolving IMPORTS
        // targets (captured as bare module NAMES, not file paths) to the imported
        // file's Module node. See AIF3X-331 #20b — without this the Imports guard
        // below never matched and zero Module->Module edges were created.
        let mut module_by_stem: std::collections::HashMap<String, Vec<&str>> =
            std::collections::HashMap::new();
        for e in extractions {
            module_by_stem
                .entry(super::store_util::file_stem(&e.file))
                .or_default()
                .push(e.file.as_str());
        }

        // Collect all data into vecs
        let mut mod_ids = Vec::new();
        let mut mod_names = Vec::new();
        let mut mod_files = Vec::new();
        let mut mod_langs = Vec::new();
        let mut mod_hashes = Vec::new();
        let mut mod_summaries = Vec::new();
        let mut file_ids = Vec::new();
        let mut file_names = Vec::new();
        let mut file_paths = Vec::new();
        let mut file_langs = Vec::new();
        let mut file_symcounts: Vec<i64> = Vec::new();
        let mut sym_ids = Vec::new();
        let mut sym_names = Vec::new();
        let mut sym_kinds = Vec::new();
        let mut sym_files = Vec::new();
        let mut sym_slines: Vec<i64> = Vec::new();
        let mut sym_elines: Vec<i64> = Vec::new();
        let mut sym_sighashes = Vec::new();
        let mut sym_languages = Vec::new();
        let mut sym_visibilities = Vec::new();
        let mut sym_parents = Vec::new();
        let mut sym_docstrings = Vec::new();
        let mut sym_complexities: Vec<i64> = Vec::new();
        let mut sym_parameters = Vec::new();
        let mut sym_return_types = Vec::new();
        let mut sym_categories = Vec::new();
        let mut sym_scip_ids = Vec::new();
        let mut contains_pairs: Vec<(String, String)> = Vec::new();
        let mut defines_pairs: Vec<(String, String)> = Vec::new();

        let mut calls_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut inh_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut test_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut imp_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut reads_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut writes_seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut calls_pairs: Vec<(String, String)> = Vec::new();
        let mut inh_pairs: Vec<(String, String)> = Vec::new();
        let mut implements_pairs: Vec<(String, String)> = Vec::new();
        let mut test_pairs: Vec<(String, String)> = Vec::new();
        let mut imp_pairs: Vec<(String, String)> = Vec::new();
        let mut reads_pairs: Vec<(String, String)> = Vec::new();
        let mut writes_pairs: Vec<(String, String)> = Vec::new();
        let mut custom_seen: std::collections::HashMap<
            String,
            std::collections::HashSet<(String, String)>,
        > = std::collections::HashMap::new();
        let mut custom_pairs: std::collections::HashMap<String, Vec<(String, String)>> =
            std::collections::HashMap::new();

        let mut stmt_ids: Vec<String> = Vec::new();
        let mut stmt_kinds: Vec<String> = Vec::new();
        let mut stmt_conditions: Vec<String> = Vec::new();
        let mut stmt_slines: Vec<i64> = Vec::new();
        let mut stmt_elines: Vec<i64> = Vec::new();
        let mut stmt_depths: Vec<i64> = Vec::new();
        let mut stmt_parents_sym = Vec::new();
        let mut has_stmt_pairs: Vec<(String, String)> = Vec::new();

        for e in extractions {
            let mod_name = e.file.rsplit_once('/').map(|(_, f)| f).unwrap_or(&e.file);
            mod_ids.push(e.file.clone());
            mod_names.push(mod_name.to_string());
            mod_files.push(e.file.clone());
            mod_langs.push(e.language.clone());
            mod_hashes.push(e.content_hash.clone());
            mod_summaries.push(String::new());

            file_ids.push(e.file.clone());
            file_names.push(mod_name.to_string());
            file_paths.push(e.file.clone());
            file_langs.push(e.language.clone());
            file_symcounts.push(e.symbols.len() as i64);

            for sym in &e.symbols {
                if sym_seen.insert(sym.id.clone()) {
                    sym_ids.push(sym.id.clone());
                    sym_names.push(sym.name.clone());
                    sym_kinds.push(sym.kind.as_str().to_string());
                    sym_files.push(e.file.clone());
                    sym_slines.push(sym.span.start_line as i64);
                    sym_elines.push(sym.span.end_line as i64);
                    sym_sighashes.push(sym.signature_hash.clone());
                    sym_languages.push(sym.language.clone());
                    sym_visibilities.push(sym.visibility.as_deref().unwrap_or("").to_string());
                    sym_parents.push(sym.parent.as_deref().unwrap_or("").to_string());
                    sym_docstrings.push(sym.docstring.as_deref().unwrap_or("").to_string());
                    sym_complexities.push(sym.complexity as i64);
                    sym_parameters.push(sym.parameters.as_deref().unwrap_or("").to_string());
                    sym_return_types.push(sym.return_type.as_deref().unwrap_or("").to_string());
                    sym_categories.push(super::store_util::classify_file(&e.file).to_string());
                    sym_scip_ids.push(sym.scip_id.as_deref().unwrap_or("").to_string());
                    contains_pairs.push((e.file.clone(), sym.id.clone()));
                    defines_pairs.push((e.file.clone(), sym.id.clone()));
                }
            }

            for rel in &e.relations {
                let src = rel.source_id.clone();
                let tgt = rel.target_id.clone();
                match &rel.kind {
                    RelationKind::Imports | RelationKind::ImportedBy
                        if imports == ImportsFrom::TheGraph => {}
                    RelationKind::Imports | RelationKind::ImportedBy => {
                        // tgt is "{file}::{module_name}"; resolve the bare module
                        // name to the imported file's Module id. External/unknown
                        // modules (e.g. "fastapi") have no Module node → skipped.
                        let module_name = tgt.rsplit("::").next().unwrap_or(&tgt);
                        let stem = super::store_util::import_stem(module_name);
                        if let Some(candidates) = module_by_stem.get(&stem) {
                            if let Some(target_file) =
                                super::store_util::resolve_import_candidate(module_name, candidates)
                            {
                                if known_module_ids.contains(&src)
                                    && target_file != src
                                    && imp_seen.insert((src.clone(), target_file.to_string()))
                                {
                                    imp_pairs.push((src, target_file.to_string()));
                                }
                            }
                        }
                    }
                    RelationKind::Custom(name) => {
                        if known_ids.contains(&src)
                            && known_ids.contains(&tgt)
                            && custom_seen
                                .entry(name.clone())
                                .or_default()
                                .insert((src.clone(), tgt.clone()))
                        {
                            custom_pairs
                                .entry(name.clone())
                                .or_default()
                                .push((src, tgt));
                        }
                    }
                    _ => {
                        if !known_ids.contains(&src) || !known_ids.contains(&tgt) {
                            continue;
                        }
                        match &rel.kind {
                            RelationKind::Calls | RelationKind::CalledBy
                                if calls_seen.insert((src.clone(), tgt.clone())) =>
                            {
                                calls_pairs.push((src, tgt));
                            }
                            RelationKind::Inherits | RelationKind::InheritedBy
                                if inh_seen.insert((src.clone(), tgt.clone())) =>
                            {
                                inh_pairs.push((src, tgt));
                            }
                            RelationKind::Implements | RelationKind::ImplementedBy => {
                                implements_pairs.push((src, tgt));
                            }
                            RelationKind::TestedBy | RelationKind::Tests
                                if test_seen.insert((src.clone(), tgt.clone())) =>
                            {
                                test_pairs.push((src, tgt));
                            }
                            RelationKind::Reads
                                if reads_seen.insert((src.clone(), tgt.clone())) =>
                            {
                                reads_pairs.push((src, tgt));
                            }
                            RelationKind::Writes
                                if writes_seen.insert((src.clone(), tgt.clone())) =>
                            {
                                writes_pairs.push((src, tgt));
                            }
                            _ => {}
                        }
                    }
                }
            }

            for stmt in &e.statements {
                stmt_ids.push(stmt.id.clone());
                stmt_kinds.push(stmt.kind.as_str().to_string());
                stmt_conditions.push(stmt.condition.clone());
                stmt_slines.push(stmt.start_line as i64);
                stmt_elines.push(stmt.end_line as i64);
                stmt_depths.push(stmt.depth as i64);
                stmt_parents_sym.push(stmt.parent_symbol.clone());
                if known_ids.contains(&stmt.parent_symbol) {
                    has_stmt_pairs.push((stmt.parent_symbol.clone(), stmt.id.clone()));
                }
            }
        }

        // Write node parquet files
        let mod_pq = staging_parquet("infigraph_index_modules");
        super::store_util::write_keyed_node_parquet(
            &mod_pq,
            super::store_util::key_column(conn, scope, "Module", &mod_ids)?,
            &[
                ("id", DataType::Utf8),
                ("name", DataType::Utf8),
                ("file", DataType::Utf8),
                ("language", DataType::Utf8),
                ("content_hash", DataType::Utf8),
                ("summary", DataType::Utf8),
                ("views", DataType::Int64),
            ],
            vec![
                Arc::new(StringArray::from(mod_ids)),
                Arc::new(StringArray::from(mod_names)),
                Arc::new(StringArray::from(mod_files)),
                Arc::new(StringArray::from(mod_langs)),
                Arc::new(StringArray::from(mod_hashes)),
                Arc::new(StringArray::from(mod_summaries)),
                Arc::new(Int64Array::from(vec![views; extractions.len()])),
            ],
        )?;

        let file_pq = staging_parquet("infigraph_index_files");
        super::store_util::write_keyed_node_parquet(
            &file_pq,
            super::store_util::key_column(conn, scope, "File", &file_ids)?,
            &[
                ("id", DataType::Utf8),
                ("name", DataType::Utf8),
                ("path", DataType::Utf8),
                ("language", DataType::Utf8),
                ("symbol_count", DataType::Int64),
                ("views", DataType::Int64),
            ],
            vec![
                Arc::new(StringArray::from(file_ids)),
                Arc::new(StringArray::from(file_names)),
                Arc::new(StringArray::from(file_paths)),
                Arc::new(StringArray::from(file_langs)),
                Arc::new(Int64Array::from(file_symcounts)),
                Arc::new(Int64Array::from(vec![views; extractions.len()])),
            ],
        )?;

        let sym_pq = staging_parquet("infigraph_index_symbols");
        let sym_views: Arc<dyn arrow::array::Array> =
            Arc::new(Int64Array::from(vec![views; sym_ids.len()]));
        super::store_util::write_keyed_node_parquet(
            &sym_pq,
            super::store_util::key_column(conn, scope, "Symbol", &sym_ids)?,
            &[
                ("id", DataType::Utf8),
                ("name", DataType::Utf8),
                ("kind", DataType::Utf8),
                ("file", DataType::Utf8),
                ("start_line", DataType::Int64),
                ("end_line", DataType::Int64),
                ("signature_hash", DataType::Utf8),
                ("language", DataType::Utf8),
                ("visibility", DataType::Utf8),
                ("parent", DataType::Utf8),
                ("docstring", DataType::Utf8),
                ("complexity", DataType::Int64),
                ("parameters", DataType::Utf8),
                ("return_type", DataType::Utf8),
                ("category", DataType::Utf8),
                ("scip_id", DataType::Utf8),
                ("views", DataType::Int64),
            ],
            vec![
                Arc::new(StringArray::from(sym_ids)),
                Arc::new(StringArray::from(sym_names)),
                Arc::new(StringArray::from(sym_kinds)),
                Arc::new(StringArray::from(sym_files)),
                Arc::new(Int64Array::from(sym_slines)),
                Arc::new(Int64Array::from(sym_elines)),
                Arc::new(StringArray::from(sym_sighashes)),
                Arc::new(StringArray::from(sym_languages)),
                Arc::new(StringArray::from(sym_visibilities)),
                Arc::new(StringArray::from(sym_parents)),
                Arc::new(StringArray::from(sym_docstrings)),
                Arc::new(Int64Array::from(sym_complexities)),
                Arc::new(StringArray::from(sym_parameters)),
                Arc::new(StringArray::from(sym_return_types)),
                Arc::new(StringArray::from(sym_categories)),
                Arc::new(StringArray::from(sym_scip_ids)),
                sym_views,
            ],
        )?;

        // COPY FROM parquet -- node tables first.
        //
        // #153: these four node COPYs are the last writes in this crate that
        // ran with nothing re-checking growth between them. `kuzu_backend`'s
        // preflight sees the graph exactly once, before the whole batch, and
        // this is the branch it takes for every full reindex and every batch
        // over 100 files -- so a single call could carry the graph far past
        // the cap (21MB -> 18486MB on 2026-09-08) before anything looked
        // again. The edge COPYs below already gate themselves inside
        // `copy_edges_with_bad_record_retry`; that gate firing first is what
        // made this look guarded while every node row had already landed --
        // and, unlike the delete half in `kuzu_backend`, outside any
        // transaction that could roll them back.
        let mut gate = self.growth_gate(1);
        gate.tick()?;
        conn.query(&format!(
            "COPY Module ({}id, name, file, language, content_hash, summary, views) FROM '{}'",
            scope.key_column_for("Module"),
            fwd_slash_path(&mod_pq)
        ))
        .map_err(|e| anyhow::anyhow!("COPY Module failed: {e}"))?;
        gate.tick()?;
        conn.query(&format!(
            "COPY File ({}id, name, path, language, symbol_count, views) FROM '{}'",
            scope.key_column_for("File"),
            fwd_slash_path(&file_pq)
        ))
        .map_err(|e| anyhow::anyhow!("COPY File failed: {e}"))?;
        gate.tick()?;
        conn.query(&format!(
            "COPY Symbol ({}id, name, kind, file, start_line, end_line, signature_hash, language, visibility, parent, docstring, complexity, parameters, return_type, category, scip_id, views) FROM '{}'",
            scope.key_column_for("Symbol"),
            fwd_slash_path(&sym_pq)
        )).map_err(|e| anyhow::anyhow!("COPY Symbol failed: {e}"))?;

        let stmt_pq = staging_parquet("infigraph_index_statements");
        if !stmt_ids.is_empty() {
            let stmt_views: Arc<dyn arrow::array::Array> =
                Arc::new(Int64Array::from(vec![views; stmt_ids.len()]));
            super::store_util::write_keyed_node_parquet(
                &stmt_pq,
                super::store_util::key_column(conn, scope, "Statement", &stmt_ids)?,
                &[
                    ("id", DataType::Utf8),
                    ("kind", DataType::Utf8),
                    ("condition", DataType::Utf8),
                    ("start_line", DataType::Int64),
                    ("end_line", DataType::Int64),
                    ("depth", DataType::Int64),
                    ("parent_symbol", DataType::Utf8),
                    ("views", DataType::Int64),
                ],
                vec![
                    Arc::new(StringArray::from(stmt_ids)),
                    Arc::new(StringArray::from(stmt_kinds)),
                    Arc::new(StringArray::from(stmt_conditions)),
                    Arc::new(Int64Array::from(stmt_slines)),
                    Arc::new(Int64Array::from(stmt_elines)),
                    Arc::new(Int64Array::from(stmt_depths)),
                    Arc::new(StringArray::from(stmt_parents_sym)),
                    stmt_views,
                ],
            )?;
            gate.tick()?;
            conn.query(&format!(
                "COPY Statement ({}id, kind, condition, start_line, end_line, depth, parent_symbol, views) FROM '{}'",
                scope.key_column_for("Statement"),
                fwd_slash_path(&stmt_pq)
            ))
            .map_err(|e| anyhow::anyhow!("COPY Statement failed: {e}"))?;
        }

        // Edge tables -- write parquet and COPY FROM with in-memory UNWIND fallback
        #[allow(clippy::type_complexity)]
        let edge_tables: Vec<(&str, &[(String, String)], &str, &str)> = vec![
            ("CONTAINS", &contains_pairs, "Module", "Symbol"),
            ("DEFINES", &defines_pairs, "File", "Symbol"),
            ("CALLS", &calls_pairs, "Symbol", "Symbol"),
            ("INHERITS", &inh_pairs, "Symbol", "Symbol"),
            ("IMPLEMENTS", &implements_pairs, "Symbol", "Symbol"),
            ("TESTED_BY", &test_pairs, "Symbol", "Symbol"),
            ("IMPORTS", &imp_pairs, "Module", "Module"),
            ("READS", &reads_pairs, "Symbol", "Symbol"),
            ("WRITES", &writes_pairs, "Symbol", "Symbol"),
            ("HAS_STATEMENT", &has_stmt_pairs, "Symbol", "Statement"),
        ];

        for (table, pairs, src_label, dst_label) in &edge_tables {
            if pairs.is_empty() {
                continue;
            }
            let edge_pq = staging_parquet(&format!("infigraph_index_{}", table.to_lowercase()));
            copy_edges_with_bad_record_retry(
                self,
                table,
                pairs.to_vec(),
                src_label,
                dst_label,
                &edge_pq,
                scope,
            )?;
        }

        // Custom edge tables
        for (edge_name, pairs) in &custom_pairs {
            if pairs.is_empty() {
                continue;
            }
            let _ = super::schema::ensure_custom_edge_table(conn, edge_name);
            let edge_pq = staging_parquet(&format!("infigraph_index_{}", edge_name.to_lowercase()));
            copy_edges_with_bad_record_retry(
                self,
                edge_name,
                pairs.to_vec(),
                "Symbol",
                "Symbol",
                &edge_pq,
                scope,
            )?;
        }

        // Cleanup node parquet files
        let _ = std::fs::remove_file(&mod_pq);
        let _ = std::fs::remove_file(&file_pq);
        let _ = std::fs::remove_file(&sym_pq);
        let _ = std::fs::remove_file(&stmt_pq);

        Ok(())
    }
}
