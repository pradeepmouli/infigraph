use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::gated::GatedConnection;
use anyhow::Result;
use arrow::array::{Array, Int64Array, StringArray};
use arrow::datatypes::DataType;

use super::parquet_loader;
use super::scope::Scope;
use super::store::{GraphStore, WriteLock};
use super::store_util::{
    copy_edges_with_bad_record_retry, escape, fwd_slash_path, staging_parquet,
    unwind_edges_from_pairs,
};
use crate::model::{FileExtraction, RelationKind, Statement, Symbol};

fn strings<R>(rows: &[R], cell: impl Fn(&R) -> &str) -> Arc<dyn Array> {
    Arc::new(StringArray::from_iter_values(rows.iter().map(cell)))
}

fn integers<R>(rows: &[R], cell: impl Fn(&R) -> i64) -> Arc<dyn Array> {
    Arc::new(Int64Array::from_iter_values(rows.iter().map(cell)))
}

fn base_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The edges whose kind `is_kind` accepts, between two symbols of `known_ids`, in the
/// order they were extracted.
fn between_symbols<'a>(
    extractions: &'a [FileExtraction],
    known_ids: &'a HashSet<&'a str>,
    is_kind: impl Fn(&RelationKind) -> bool + 'a,
) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    extractions
        .iter()
        .flat_map(|e| &e.relations)
        .filter(move |rel| is_kind(&rel.kind))
        .map(|rel| (rel.source_id.as_str(), rel.target_id.as_str()))
        .filter(|(src, tgt)| known_ids.contains(src) && known_ids.contains(tgt))
}

/// `pairs` without the repeats, each at its first place.
fn distinct<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(&'a str, &'a str)> {
    let mut seen = HashSet::new();
    pairs.filter(|pair| seen.insert(*pair)).collect()
}

/// The imports of `extractions` that name another file of `extractions`, as
/// `(importing file, imported file)`. An import's target is captured as a bare module
/// name (AIF3X-331 #20b); an external or unknown module has no file here and is skipped.
fn imports_within(extractions: &[FileExtraction]) -> Vec<(&str, &str)> {
    let files: HashSet<&str> = extractions.iter().map(|e| e.file.as_str()).collect();
    let mut module_by_stem: HashMap<String, Vec<&str>> = HashMap::new();
    for e in extractions {
        module_by_stem
            .entry(super::store_util::file_stem(&e.file))
            .or_default()
            .push(e.file.as_str());
    }
    let imports = extractions
        .iter()
        .flat_map(|e| &e.relations)
        .filter(|rel| matches!(rel.kind, RelationKind::Imports | RelationKind::ImportedBy))
        .filter_map(|rel| {
            // The target is "{file}::{module_name}".
            let module_name = rel.target_id.rsplit("::").next().unwrap_or(&rel.target_id);
            let candidates = module_by_stem.get(&super::store_util::import_stem(module_name))?;
            let target = super::store_util::resolve_import_candidate(module_name, candidates)?;
            let source = rel.source_id.as_str();
            (files.contains(source) && target != source).then_some((source, target))
        });
    distinct(imports)
}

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
            parquet_loader::write_scoped_edge_parquet(&cfile_pq, &cfile_refs, views)?;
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

        // Everything below borrows from `extractions`, and each table's rows are
        // gathered, written and dropped before the next table's. A full index hands this
        // function every file of the project at once, so an owned copy of the rows,
        // kept to the end, is a second and third image of the project in memory.
        let known_ids: HashSet<&str> = extractions
            .iter()
            .flat_map(|e| e.symbols.iter().map(|sym| sym.id.as_str()))
            .collect();

        // Write node parquet files
        let mod_pq = staging_parquet("infigraph_index_modules");
        parquet_loader::write_node_parquet(
            &mod_pq,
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
                strings(extractions, |e| &e.file),
                strings(extractions, |e| base_name(&e.file)),
                strings(extractions, |e| &e.file),
                strings(extractions, |e| &e.language),
                strings(extractions, |e| &e.content_hash),
                strings(extractions, |_| ""),
                integers(extractions, |_| views),
            ],
        )?;

        let file_pq = staging_parquet("infigraph_index_files");
        parquet_loader::write_node_parquet(
            &file_pq,
            &[
                ("id", DataType::Utf8),
                ("name", DataType::Utf8),
                ("path", DataType::Utf8),
                ("language", DataType::Utf8),
                ("symbol_count", DataType::Int64),
                ("views", DataType::Int64),
            ],
            vec![
                strings(extractions, |e| &e.file),
                strings(extractions, |e| base_name(&e.file)),
                strings(extractions, |e| &e.file),
                strings(extractions, |e| &e.language),
                integers(extractions, |e| e.symbols.len() as i64),
                integers(extractions, |_| views),
            ],
        )?;

        // The first symbol of each id, with the file it is in.
        let symbols: Vec<(&str, &Symbol)> = {
            let mut seen: HashSet<&str> = HashSet::with_capacity(known_ids.len());
            extractions
                .iter()
                .flat_map(|e| e.symbols.iter().map(move |sym| (e.file.as_str(), sym)))
                .filter(|(_, sym)| seen.insert(sym.id.as_str()))
                .collect()
        };
        let sym_pq = staging_parquet("infigraph_index_symbols");
        parquet_loader::write_rows_parquet(
            &sym_pq,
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
            &symbols,
            |rows| {
                vec![
                    strings(rows, |(_, sym)| &sym.id),
                    strings(rows, |(_, sym)| &sym.name),
                    strings(rows, |(_, sym)| sym.kind.as_str()),
                    strings(rows, |(file, _)| file),
                    integers(rows, |(_, sym)| sym.span.start_line as i64),
                    integers(rows, |(_, sym)| sym.span.end_line as i64),
                    strings(rows, |(_, sym)| &sym.signature_hash),
                    strings(rows, |(_, sym)| &sym.language),
                    strings(rows, |(_, sym)| sym.visibility.as_deref().unwrap_or("")),
                    strings(rows, |(_, sym)| sym.parent.as_deref().unwrap_or("")),
                    strings(rows, |(_, sym)| sym.docstring.as_deref().unwrap_or("")),
                    integers(rows, |(_, sym)| sym.complexity as i64),
                    strings(rows, |(_, sym)| sym.parameters.as_deref().unwrap_or("")),
                    strings(rows, |(_, sym)| sym.return_type.as_deref().unwrap_or("")),
                    strings(rows, |(file, _)| super::store_util::classify_file(file)),
                    strings(rows, |(_, sym)| sym.scip_id.as_deref().unwrap_or("")),
                    integers(rows, |_| views),
                ]
            },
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
            "COPY Module (id, name, file, language, content_hash, summary, views) FROM '{}'",
            fwd_slash_path(&mod_pq)
        ))
        .map_err(|e| anyhow::anyhow!("COPY Module failed: {e}"))?;
        gate.tick()?;
        conn.query(&format!(
            "COPY File (id, name, path, language, symbol_count, views) FROM '{}'",
            fwd_slash_path(&file_pq)
        ))
        .map_err(|e| anyhow::anyhow!("COPY File failed: {e}"))?;
        gate.tick()?;
        conn.query(&format!(
            "COPY Symbol (id, name, kind, file, start_line, end_line, signature_hash, language, visibility, parent, docstring, complexity, parameters, return_type, category, scip_id, views) FROM '{}'",
            fwd_slash_path(&sym_pq)
        )).map_err(|e| anyhow::anyhow!("COPY Symbol failed: {e}"))?;

        let stmt_pq = staging_parquet("infigraph_index_statements");
        let statements: Vec<&Statement> = extractions.iter().flat_map(|e| &e.statements).collect();
        if !statements.is_empty() {
            parquet_loader::write_rows_parquet(
                &stmt_pq,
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
                &statements,
                |rows| {
                    vec![
                        strings(rows, |stmt| &stmt.id),
                        strings(rows, |stmt| stmt.kind.as_str()),
                        strings(rows, |stmt| &stmt.condition),
                        integers(rows, |stmt| stmt.start_line as i64),
                        integers(rows, |stmt| stmt.end_line as i64),
                        integers(rows, |stmt| stmt.depth as i64),
                        strings(rows, |stmt| &stmt.parent_symbol),
                        integers(rows, |_| views),
                    ]
                },
            )?;
            gate.tick()?;
            conn.query(&format!(
                "COPY Statement (id, kind, condition, start_line, end_line, depth, parent_symbol, views) FROM '{}'",
                fwd_slash_path(&stmt_pq)
            ))
            .map_err(|e| anyhow::anyhow!("COPY Statement failed: {e}"))?;
        }

        // Edge tables -- write parquet and COPY FROM with in-memory UNWIND fallback
        let load = |table: &str, pairs: Vec<(&str, &str)>, src_label: &str, dst_label: &str| {
            if pairs.is_empty() {
                return Ok(());
            }
            let edge_pq = staging_parquet(&format!("infigraph_index_{}", table.to_lowercase()));
            copy_edges_with_bad_record_retry(
                self, table, pairs, src_label, dst_label, &edge_pq, scope,
            )
        };
        let of_files = || symbols.iter().map(|(file, sym)| (*file, sym.id.as_str()));
        load("CONTAINS", of_files().collect(), "Module", "Symbol")?;
        load("DEFINES", of_files().collect(), "File", "Symbol")?;
        drop(symbols);

        // The edges of one kind between two symbols of the batch. The two spellings
        // of a kind (`Calls`, `CalledBy`) are one table.
        let calls = between_symbols(extractions, &known_ids, |k| {
            matches!(k, RelationKind::Calls | RelationKind::CalledBy)
        });
        load("CALLS", distinct(calls), "Symbol", "Symbol")?;
        let inherits = between_symbols(extractions, &known_ids, |k| {
            matches!(k, RelationKind::Inherits | RelationKind::InheritedBy)
        });
        load("INHERITS", distinct(inherits), "Symbol", "Symbol")?;
        let implements = between_symbols(extractions, &known_ids, |k| {
            matches!(k, RelationKind::Implements | RelationKind::ImplementedBy)
        });
        load("IMPLEMENTS", implements.collect(), "Symbol", "Symbol")?;
        let tested_by = between_symbols(extractions, &known_ids, |k| {
            matches!(k, RelationKind::TestedBy | RelationKind::Tests)
        });
        load("TESTED_BY", distinct(tested_by), "Symbol", "Symbol")?;
        if imports == ImportsFrom::TheBatch {
            load("IMPORTS", imports_within(extractions), "Module", "Module")?;
        }
        let reads = between_symbols(extractions, &known_ids, |k| *k == RelationKind::Reads);
        load("READS", distinct(reads), "Symbol", "Symbol")?;
        let writes = between_symbols(extractions, &known_ids, |k| *k == RelationKind::Writes);
        load("WRITES", distinct(writes), "Symbol", "Symbol")?;
        let has_statement = statements
            .iter()
            .map(|stmt| (stmt.parent_symbol.as_str(), stmt.id.as_str()))
            .filter(|(parent, _)| known_ids.contains(parent));
        load(
            "HAS_STATEMENT",
            has_statement.collect(),
            "Symbol",
            "Statement",
        )?;
        drop(statements);

        // Custom edge tables
        let custom_names: BTreeSet<&str> = extractions
            .iter()
            .flat_map(|e| &e.relations)
            .filter_map(|rel| match &rel.kind {
                RelationKind::Custom(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        for edge_name in custom_names {
            let pairs = distinct(between_symbols(
                extractions,
                &known_ids,
                |k| matches!(k, RelationKind::Custom(name) if name == edge_name),
            ));
            if pairs.is_empty() {
                continue;
            }
            let _ = super::schema::ensure_custom_edge_table(conn, edge_name);
            load(edge_name, pairs, "Symbol", "Symbol")?;
        }

        // Cleanup node parquet files
        let _ = std::fs::remove_file(&mod_pq);
        let _ = std::fs::remove_file(&file_pq);
        let _ = std::fs::remove_file(&sym_pq);
        let _ = std::fs::remove_file(&stmt_pq);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Relation;

    fn file(path: &str, edges: &[(&str, &str, RelationKind)]) -> FileExtraction {
        FileExtraction {
            file: path.into(),
            language: "python".into(),
            content_hash: String::new(),
            symbols: Vec::new(),
            relations: edges
                .iter()
                .map(|(source, target, kind)| Relation {
                    source_id: (*source).into(),
                    target_id: (*target).into(),
                    kind: kind.clone(),
                    span: None,
                    receiver: None,
                })
                .collect(),
            statements: Vec::new(),
        }
    }

    #[test]
    fn an_edge_is_loaded_once_and_only_between_symbols_of_the_batch() {
        use RelationKind::{CalledBy, Calls, Reads};
        let batch = [file(
            "a.py",
            &[
                ("a.py::f", "a.py::g", Calls),
                ("a.py::g", "a.py::f", Calls),
                ("a.py::f", "a.py::g", CalledBy),
                ("a.py::f", "a.py::elsewhere", Calls),
                ("a.py::f", "a.py::g", Reads),
            ],
        )];
        let known_ids = HashSet::from(["a.py::f", "a.py::g"]);
        let calls = between_symbols(&batch, &known_ids, |k| matches!(k, Calls | CalledBy));
        assert_eq!(
            distinct(calls),
            [("a.py::f", "a.py::g"), ("a.py::g", "a.py::f")]
        );
    }

    #[test]
    fn an_import_names_another_file_of_the_batch_or_nothing() {
        use RelationKind::Imports;
        let batch = [
            file(
                "app/main.py",
                &[
                    ("app/main.py", "app/main.py::helpers", Imports),
                    ("app/main.py", "app/main.py::app.helpers", Imports),
                    ("app/main.py", "app/main.py::fastapi", Imports),
                    ("app/main.py", "app/main.py::main", Imports),
                    ("app/main.py::f", "app/main.py::helpers", Imports),
                ],
            ),
            file("app/helpers.py", &[]),
        ];
        assert_eq!(imports_within(&batch), [("app/main.py", "app/helpers.py")]);
    }
}
