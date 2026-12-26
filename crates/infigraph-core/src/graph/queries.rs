use super::gated::GatedConnection;
use super::scope::Scope;
use anyhow::Result;
use serde::Serialize;

use super::test_templates::{test_templates_for, TestTemplate};

/// High-level graph query interface for analysis.
///
/// Read-only by construction: it runs on a [`QueryExec`], which is either a
/// local Kuzu connection or the daemon's read service. The one method that
/// used to write from here (`derive_tested_by_edges`) is now the free
/// function [`derive_tested_by_edges`] taking a connection directly, because
/// a write has no meaning over a read executor.
///
/// A value answers for one view ([`Scope`]): every method keeps a row or an edge only when
/// that view holds it. [`raw_query`](Self::raw_query) is the exception, since its text is
/// the caller's.
pub struct GraphQuery<E: crate::graph::query_exec::QueryExec> {
    exec: E,
    scope: Scope,
}

impl<'a, 'db> GraphQuery<crate::graph::query_exec::LocalExec<'a, 'db>> {
    /// Build over a local Kuzu connection, for one view. The executor is owned
    /// and generic rather than a borrowed trait object.
    pub fn new(conn: &'a GatedConnection<'db>, scope: Scope) -> Self {
        Self {
            exec: crate::graph::query_exec::LocalExec::new(conn),
            scope,
        }
    }
}

impl<E: crate::graph::query_exec::QueryExec> GraphQuery<E> {
    /// Build over any executor -- notably the daemon's read service.
    pub fn new_with(exec: E, scope: Scope) -> Self {
        Self { exec, scope }
    }

    /// The view this value answers for.
    pub fn scope(&self) -> Scope {
        self.scope
    }

    /// A generation counter of this value's view (`ast_generation` or
    /// `scip_generation`); 0 when the view has none yet or it cannot be
    /// read, which every caller treats as "no generation", never as a value.
    ///
    /// Each view counts on its own `View` row. A graph no writer of this schema has
    /// opened has no such table and counts on `GraphMeta`, as its one view always did.
    /// The statement on `View` fails there, and only a graph stamped before the table
    /// answers the second one: a graph of this schema whose `View` read failed has no
    /// generation to give, and `GraphMeta`'s counters there are the ones it stopped at.
    pub fn generation(&self, field: &'static str) -> i64 {
        let first = |rows: Vec<Vec<String>>| -> Option<i64> {
            rows.first()?.first()?.to_string().parse().ok()
        };
        let view = self.scope.view_number();
        match self.exec.query_rows(&format!(
            "MATCH (v:View {{number: {view}}}) RETURN v.{field}"
        )) {
            Ok(rows) => first(rows).unwrap_or(0),
            Err(_) => self
                .exec
                .query_rows(&format!(
                    "MATCH (g:GraphMeta {{id: 'singleton'}}) \
                     WHERE g.schema_version < {since} RETURN g.{field}",
                    since = super::schema::VIEW_TABLE_SINCE_SCHEMA
                ))
                .ok()
                .and_then(first)
                .unwrap_or(0),
        }
    }

    /// Find all symbols in a file.
    pub fn symbols_in_file(&self, file: &str) -> Result<Vec<SymbolRow>> {
        let in_view = self.scope.holds("s");
        let query = format!(
            "MATCH (s:Symbol) WHERE s.file = '{}' AND {in_view} RETURN s.id, s.name, s.kind, s.start_line, s.end_line ORDER BY s.start_line",
            file.replace('\'', "\\'")
        );
        let result = self
            .exec
            .query_rows(&query)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;

        let mut rows = Vec::new();
        for row in result {
            if row.len() >= 5 {
                rows.push(SymbolRow {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    start_line: row[3].to_string().parse().unwrap_or(0),
                    end_line: row[4].to_string().parse().unwrap_or(0),
                });
            }
        }
        Ok(rows)
    }

    /// Find direct callers of a symbol. Also surfaces FastAPI-style DI/middleware
    /// registration sites (INJECTS_DEPENDENCY, REGISTERS_MIDDLEWARE) alongside
    /// real CALLS edges — AIF3X-331 #16: a Depends()/add_middleware() registration
    /// is a real reference to the symbol, and trace_callers should show it instead
    /// of only unit-test callers.
    pub fn callers_of(&self, symbol_id: &str) -> Result<Vec<String>> {
        let in_view = self.scope.holds_all(&["target", "r"]);
        let query = format!(
            "MATCH (caller:Symbol)-[r:CALLS|INJECTS_DEPENDENCY|REGISTERS_MIDDLEWARE]->(target:Symbol) WHERE {} AND {in_view} RETURN caller.id",
            self.scope.id_is_for("Symbol", "target", symbol_id)
        );
        self.collect_strings(&query)
    }

    /// Find what a symbol calls.
    pub fn callees_of(&self, symbol_id: &str) -> Result<Vec<String>> {
        let in_view = self.scope.holds_all(&["source", "r"]);
        let query = format!(
            "MATCH (source:Symbol)-[r:CALLS]->(callee:Symbol) WHERE {} AND {in_view} RETURN callee.id",
            self.scope.id_is_for("Symbol", "source", symbol_id)
        );
        self.collect_strings(&query)
    }

    pub fn branches_of(&self, symbol_id: &str) -> Result<Vec<BranchInfo>> {
        let in_view = self.scope.holds("s");
        let query = format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE {} AND {in_view} \
             RETURN st.kind, st.condition, st.start_line, st.depth ORDER BY st.start_line",
            self.scope.id_is_for("Symbol", "s", symbol_id)
        );
        let result = self
            .exec
            .query_rows(&query)
            .map_err(|e| anyhow::anyhow!("branches_of failed: {e}"))?;
        let mut branches = Vec::new();
        for row in result {
            if row.len() >= 4 {
                branches.push(BranchInfo {
                    kind: row[0].to_string(),
                    condition: row[1].to_string(),
                    line: row[2].to_string().parse().unwrap_or(0),
                    depth: row[3].to_string().parse().unwrap_or(0),
                });
            }
        }
        Ok(branches)
    }

    /// Transitive impact: all symbols affected by a change to the given symbol.
    /// Follows the dependency edges in reverse (who calls, reads, names or
    /// subclasses this, and who depends on those, etc.).
    pub fn transitive_impact(&self, symbol_id: &str, max_depth: u32) -> Result<Vec<ImpactRow>> {
        let rel = crate::graph::schema::dependency_rel_types(|q| self.exec.query_rows(q))?;
        let in_view = self.scope.holds("changed");
        let each_hop = self.scope.each_hop();
        let query = format!(
            "MATCH (changed:Symbol)<-[e:{}* 1..{} {each_hop}]-(affected:Symbol) WHERE {} AND {in_view} RETURN DISTINCT affected.id, affected.name, affected.file, affected.kind",
            rel,
            max_depth,
            self.scope.id_is_for("Symbol", "changed", symbol_id)
        );
        let result = self
            .exec
            .query_rows(&query)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;

        let mut rows = Vec::new();
        for row in result {
            if row.len() >= 4 {
                rows.push(ImpactRow {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    file: row[2].to_string(),
                    kind: row[3].to_string(),
                });
            }
        }
        Ok(rows)
    }

    /// Find symbols in a file whose line range overlaps [start, end].
    pub fn symbols_in_range(&self, file: &str, start: u32, end: u32) -> Result<Vec<SymbolDetail>> {
        let in_view = self.scope.holds("s");
        let query = format!(
            "MATCH (s:Symbol) WHERE s.file = '{}' AND s.start_line <= {} AND s.end_line >= {} AND {in_view} RETURN s.id, s.name, s.kind, s.file, s.start_line, s.end_line ORDER BY s.start_line",
            file.replace('\'', "\\'"),
            end,
            start
        );
        let result = self
            .exec
            .query_rows(&query)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;

        let mut rows = Vec::new();
        for row in result {
            if row.len() >= 6 {
                rows.push(SymbolDetail {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                    start_line: row[4].to_string().parse().unwrap_or(0),
                    end_line: row[5].to_string().parse().unwrap_or(0),
                });
            }
        }
        Ok(rows)
    }

    /// Look up a symbol by its ID and return its file, start_line, end_line.
    pub fn find_symbol_by_id(&self, symbol_id: &str) -> Result<Option<SymbolDetail>> {
        let in_view = self.scope.holds("s");
        let query = format!(
            "MATCH (s:Symbol) WHERE {} AND {in_view} RETURN s.id, s.name, s.kind, s.file, s.start_line, s.end_line",
            self.scope.id_is_for("Symbol", "s", symbol_id)
        );
        let result = self
            .exec
            .query_rows(&query)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;

        if let Some(row) = result.into_iter().next() {
            if row.len() >= 6 {
                return Ok(Some(SymbolDetail {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                    start_line: row[4].to_string().parse().unwrap_or(0),
                    end_line: row[5].to_string().parse().unwrap_or(0),
                }));
            }
        }
        Ok(None)
    }

    /// Find all reference locations for a symbol — file, line, column, and calling symbol.
    /// Returns every place the symbol is called/used, for rename/refactor workflows.
    pub fn find_all_references(&self, symbol_id: &str) -> Result<Vec<ReferenceRow>> {
        let rel = crate::graph::schema::dependency_rel_types(|q| self.exec.query_rows(q))?;
        let in_view = self.scope.holds_all(&["target", "r"]);
        let q = format!(
            "MATCH (caller:Symbol)-[r:{}]->(target:Symbol) \
             WHERE {} AND {in_view} \
             RETURN DISTINCT caller.id, caller.name, caller.file, caller.start_line, target.id",
            rel,
            self.scope.id_is_for("Symbol", "target", symbol_id)
        );
        let result = self
            .exec
            .query_rows(&q)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut rows = Vec::new();
        for row in result {
            if row.len() >= 5 {
                rows.push(ReferenceRow {
                    caller_id: row[0].to_string(),
                    caller_name: row[1].to_string(),
                    file: row[2].to_string(),
                    line: row[3].to_string().parse().unwrap_or(0),
                    target_id: row[4].to_string(),
                });
            }
        }
        Ok(rows)
    }

    /// Get the public API surface: all public symbols + all routes.
    pub fn get_api_surface(&self) -> Result<Vec<ApiSymbol>> {
        let in_view = self.scope.holds("s");
        let q = format!(
            "MATCH (s:Symbol) \
             WHERE (s.visibility = 'public' OR s.kind = 'Route') AND {in_view} \
             RETURN s.id, s.name, s.kind, s.file, s.start_line, s.visibility, s.docstring \
             ORDER BY s.file, s.start_line"
        );
        let result = self
            .exec
            .query_rows(&q)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut rows = Vec::new();
        for row in result {
            if row.len() >= 7 {
                rows.push(ApiSymbol {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                    line: row[4].to_string().parse().unwrap_or(0),
                    visibility: row[5].to_string(),
                    docstring: row[6].to_string(),
                });
            }
        }
        Ok(rows)
    }

    /// Get file-level dependency graph: what this file imports and what imports it.
    pub fn get_file_deps(&self, file: &str) -> Result<FileDeps> {
        let esc = file.replace('\'', "\\'");

        // Files this file imports (outgoing)
        let in_view = self.scope.holds_all(&["m", "r"]);
        let q_out = format!(
            "MATCH (m:Module)-[r:IMPORTS]->(dep:Module) WHERE m.file = '{}' AND {in_view} RETURN dep.file",
            esc
        );
        let r = self
            .exec
            .query_rows(&q_out)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut imports = Vec::new();
        for row in r {
            if let Some(v) = row.first() {
                // #181: no trim. Rows reach here already stringified by
                // `QueryExec` (`v` is a `String`), and neither executor adds
                // a quote -- `LocalExec` maps `Value::to_string()`, whose
                // `Display` writes strings raw, and the routed path forwards
                // those same strings verbatim. `trim_matches('"')` strips
                // leading and trailing quotes *independently*, so it only
                // ever removed a quote that was part of the value.
                let s = v.clone();
                if !s.is_empty() {
                    imports.push(s);
                }
            }
        }

        // Files that import this file (incoming)
        let in_view = self.scope.holds_all(&["dep", "r"]);
        let q_in = format!(
            "MATCH (m:Module)-[r:IMPORTS]->(dep:Module) WHERE dep.file = '{}' AND {in_view} RETURN m.file",
            esc
        );
        let r2 = self
            .exec
            .query_rows(&q_in)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut imported_by = Vec::new();
        for row in r2 {
            if let Some(v) = row.first() {
                // #181: no trim. Rows reach here already stringified by
                // `QueryExec` (`v` is a `String`), and neither executor adds
                // a quote -- `LocalExec` maps `Value::to_string()`, whose
                // `Display` writes strings raw, and the routed path forwards
                // those same strings verbatim. `trim_matches('"')` strips
                // leading and trailing quotes *independently*, so it only
                // ever removed a quote that was part of the value.
                let s = v.clone();
                if !s.is_empty() {
                    imported_by.push(s);
                }
            }
        }

        Ok(FileDeps {
            file: file.to_string(),
            imports,
            imported_by,
        })
    }

    /// Get full type hierarchy for a class/interface: ancestors (up) and descendants (down).
    pub fn get_type_hierarchy(&self, symbol_id: &str, max_depth: u32) -> Result<TypeHierarchy> {
        let root_is = self.scope.id_is_for("Symbol", "root", symbol_id);
        let rel = crate::graph::schema::present_edge_tables(&["INHERITS", "IMPLEMENTS"], |q| {
            self.exec.query_rows(q)
        })?;

        // Ancestors: walk INHERITS edges upward
        let in_view = self.scope.holds("root");
        let each_hop = self.scope.each_hop();
        let q_up = format!(
            "MATCH (root:Symbol)-[e:{}* 1..{} {each_hop}]->(ancestor:Symbol) \
             WHERE {} AND {in_view} \
             RETURN ancestor.id, ancestor.name, ancestor.kind, ancestor.file",
            rel, max_depth, root_is
        );
        let r = self
            .exec
            .query_rows(&q_up)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut ancestors = Vec::new();
        for row in r {
            if row.len() >= 4 {
                ancestors.push(HierarchyNode {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                });
            }
        }

        // Descendants: walk INHERITS edges downward
        let q_down = format!(
            "MATCH (descendant:Symbol)-[e:{}* 1..{} {each_hop}]->(root:Symbol) \
             WHERE {} AND {in_view} \
             RETURN descendant.id, descendant.name, descendant.kind, descendant.file",
            rel, max_depth, root_is
        );
        let r2 = self
            .exec
            .query_rows(&q_down)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut descendants = Vec::new();
        for row in r2 {
            if row.len() >= 4 {
                descendants.push(HierarchyNode {
                    id: row[0].to_string(),
                    name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                });
            }
        }

        // Also get root symbol info
        let root_detail = self.find_symbol_by_id(symbol_id)?;

        Ok(TypeHierarchy {
            root_id: symbol_id.to_string(),
            root_name: root_detail
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            ancestors,
            descendants,
        })
    }

    /// Get test coverage: which symbols have TESTED_BY edges, which don't.
    /// TESTED_BY edges are populated by `derive_tested_by_edges` (run during
    /// indexing), not by extraction directly.
    pub fn get_test_coverage(&self) -> Result<TestCoverage> {
        // Testable kinds
        let in_view = self.scope.holds_all(&["s", "r"]);
        let q_covered = format!(
            "MATCH (s:Symbol)-[r:TESTED_BY]->(t:Symbol) \
             WHERE s.kind IN ['Function','Method','Class','Struct','Trait','Interface'] \
             AND {in_view} \
             RETURN DISTINCT s.id, s.name, s.kind, s.file, t.id"
        );
        let r = self
            .exec
            .query_rows(&q_covered)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut covered = Vec::new();
        for row in r {
            if row.len() >= 5 {
                covered.push(CoverageRow {
                    symbol_id: row[0].to_string(),
                    symbol_name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                    test_id: Some(row[4].to_string()),
                });
            }
        }

        let in_view = self.scope.holds("s");
        let in_view_edge = self.scope.holds("tb");
        let q_uncovered = format!(
            "MATCH (s:Symbol) \
             WHERE s.kind IN ['Function','Method','Class','Struct','Trait','Interface'] \
             AND {in_view} \
             AND NOT EXISTS {{ MATCH (s)-[tb:TESTED_BY]->(:Symbol) WHERE {in_view_edge} }} \
             RETURN s.id, s.name, s.kind, s.file \
             ORDER BY s.file, s.start_line"
        );
        let r2 = self
            .exec
            .query_rows(&q_uncovered)
            .map_err(|e| anyhow::anyhow!("query failed: {e}"))?;
        let mut uncovered = Vec::new();
        for row in r2 {
            if row.len() >= 4 {
                uncovered.push(CoverageRow {
                    symbol_id: row[0].to_string(),
                    symbol_name: row[1].to_string(),
                    kind: row[2].to_string(),
                    file: row[3].to_string(),
                    test_id: None,
                });
            }
        }

        let total = covered.len() + uncovered.len();
        let pct = (covered.len() * 100).checked_div(total).unwrap_or(0);

        Ok(TestCoverage {
            covered_count: covered.len(),
            uncovered_count: uncovered.len(),
            coverage_pct: pct,
            covered,
            uncovered,
        })
    }

    pub fn cross_cutting_for(&self, symbol_id: &str) -> Result<Vec<(String, String)>> {
        let symbol_is = self.scope.id_is_for("Symbol", "s", symbol_id);
        let in_view = self.scope.holds_all(&["s", "e", "c"]);
        let result = self.exec.query_rows(&format!(
            "MATCH (s:Symbol)-[e:HAS_CONCERN]->(c:Concern) WHERE {} AND {in_view} RETURN c.kind, c.detail",
            symbol_is
        )).map_err(|e| anyhow::anyhow!("cross_cutting query failed: {e}"))?;

        let mut out = Vec::new();
        for row in result {
            if row.len() >= 2 {
                out.push((row[0].clone(), row[1].clone()));
            }
        }
        Ok(out)
    }

    /// Run a raw Cypher query and return string results.
    pub fn raw_query(&self, cypher: &str) -> Result<Vec<Vec<String>>> {
        // The single point where this type reaches its executor. Note the
        // direction: `QueryExec` is the primitive and this is the thin
        // wrapper. An executor delegating back into `GraphQuery` would
        // recurse forever, since `GraphQuery` is generic over `QueryExec`.
        self.exec.query_rows(cypher)
    }

    // ── Reads moved down from `GraphStore` ───────────────────────────
    //
    // Same reasoning as the block below: these were Cypher plus row-parsing
    // living on the store, which the remote path has no access to.

    /// Node and edge counts.
    ///
    /// Seven separate counts, exactly as `GraphStore::stats` has always
    /// issued them -- deliberately not folded into one query, so behaviour
    /// is unchanged by the move.
    pub fn stats(&self) -> Result<super::GraphStats> {
        let count = |cypher: &str| -> Result<u64> {
            Ok(self
                .raw_query(cypher)?
                .first()
                .and_then(|row| row.first())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0))
        };
        let nodes = |label: &str| -> Result<u64> {
            let in_view = self.scope.holds("n");
            count(&format!(
                "MATCH (n:{label}) WHERE {in_view} RETURN count(n)"
            ))
        };
        let edges = |table: &str| -> Result<u64> {
            let in_view = self.scope.holds("r");
            count(&format!(
                "MATCH ()-[r:{table}]->() WHERE {in_view} RETURN count(r)"
            ))
        };
        Ok(super::GraphStats {
            symbols: nodes("Symbol")?,
            modules: nodes("Module")?,
            files: nodes("File")?,
            folders: nodes("Folder")?,
            calls: edges("CALLS")?,
            inherits: edges("INHERITS")?,
            contains: edges("CONTAINS")?,
        })
    }

    /// `file -> content_hash` for every indexed module.
    ///
    /// A version that was not written to its end (`graph::complete`) is listed with no
    /// content: the graph holds rows for the file, so the file is known and is removed
    /// when it leaves the disk, and no content on disk matches it, so it is written again.
    pub fn get_file_hashes(&self) -> Result<std::collections::HashMap<String, String>> {
        let in_view = self.scope.holds("m");
        let rows = match self.raw_query(&format!(
            "MATCH (m:Module) WHERE {in_view} RETURN m.file, m.content_hash, m.complete"
        )) {
            Ok(rows) => rows,
            // A graph no writer of this build has opened yet has no such column, and
            // every version it holds counts as whole. Only for that: any other failure
            // is the read's failure, and never "everything is whole".
            Err(e) if format!("{e:#}").contains("complete") && self.predates_complete() => self
                .raw_query(&format!(
                    "MATCH (m:Module) WHERE {in_view} RETURN m.file, m.content_hash, true"
                ))?,
            Err(e) => return Err(e),
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| <[String; 3]>::try_from(r).ok())
            .map(|[file, hash, complete]| {
                let whole = complete.eq_ignore_ascii_case("true");
                (file, if whole { hash } else { String::new() })
            })
            .collect())
    }

    /// Whether the graph's stamp is from a schema whose `Module` rows did not say
    /// whether they are whole, or the graph has no stamp. A stamp that cannot be read
    /// answers no.
    fn predates_complete(&self) -> bool {
        self.raw_query("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version")
            .ok()
            .is_some_and(|rows| {
                let stamp = rows
                    .first()
                    .and_then(|row| row.first()?.parse::<i64>().ok());
                stamp.is_none_or(|stamp| stamp < super::schema::COMPLETE_SINCE_SCHEMA)
            })
    }

    /// Every file as the SCIP indexers' inputs see it (`scip::freshness`): its
    /// language and content hash, and whether a symbol of it carries a SCIP
    /// moniker. That last one tells a file SCIP enriched from one whose rows
    /// were written again since, because a rewrite starts from the AST alone.
    pub fn scip_inputs(&self) -> Result<Vec<crate::scip::freshness::ScipInput>> {
        let (in_view_s, in_view_m) = (self.scope.holds("s"), self.scope.holds("m"));
        let enriched: std::collections::HashMap<String, usize> = self
            .raw_query(&format!(
                "MATCH (s:Symbol) WHERE s.scip_id <> '' AND {in_view_s} RETURN s.file, count(s)"
            ))?
            .into_iter()
            .filter_map(|r| Some((r.first()?.clone(), r.get(1)?.parse().ok()?)))
            .collect();
        let rows = self.raw_query(&format!(
            "MATCH (m:Module) WHERE {in_view_m} RETURN m.file, m.language, m.content_hash"
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| <[String; 3]>::try_from(r).ok())
            .map(
                |[file, language, content_hash]| crate::scip::freshness::ScipInput {
                    enriched: enriched.get(&file).copied().unwrap_or(0),
                    file,
                    language,
                    content_hash,
                },
            )
            .collect())
    }

    /// Those of `files` that hold SCIP data on a symbol and at least as many
    /// symbols as they were written with (`File.symbol_count`): a write that
    /// failed half way leaves fewer.
    pub fn whole_enriched_files(
        &self,
        files: &[&str],
    ) -> Result<std::collections::HashSet<String>> {
        if files.is_empty() {
            return Ok(Default::default());
        }
        let list: Vec<String> = files
            .iter()
            .map(|f| format!("'{}'", crate::escape_str(f)))
            .collect();
        let list = list.join(", ");
        let file_key = self.scope.key_col_for("File");
        let file_keys = files
            .iter()
            .map(|f| self.scope.key_lit_for("File", f))
            .collect::<Vec<_>>()
            .join(", ");
        let (in_view_s, in_view_f) = (self.scope.holds("s"), self.scope.holds("f"));
        let per_file = |query: String| -> Result<std::collections::HashMap<String, i64>> {
            Ok(self
                .raw_query(&query)?
                .into_iter()
                .filter_map(|r| Some((r.first()?.clone(), r.get(1)?.parse().ok()?)))
                .collect())
        };
        let enriched = per_file(format!(
            "MATCH (s:Symbol) WHERE s.file IN [{list}] AND s.scip_id <> '' AND {in_view_s} \
             RETURN s.file, count(s)"
        ))?;
        if enriched.is_empty() {
            return Ok(Default::default());
        }
        let held = per_file(format!(
            "MATCH (s:Symbol) WHERE s.file IN [{list}] AND {in_view_s} RETURN s.file, count(s)"
        ))?;
        let written = per_file(format!(
            "MATCH (f:File) WHERE f.{file_key} IN [{file_keys}] AND {in_view_f} RETURN f.id, f.symbol_count"
        ))?;
        Ok(enriched
            .into_keys()
            .filter(|file| match (held.get(file), written.get(file)) {
                (Some(held), Some(written)) => held >= written,
                _ => false,
            })
            .collect())
    }

    /// Every symbol as `(name, id, file, kind)` -- used by resolve_calls.
    pub fn get_all_symbols(&self) -> Result<Vec<(String, String, String, String)>> {
        let in_view = self.scope.holds("s");
        let rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.name, s.id, s.file, s.kind"
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                // Moved, not cloned: this is every symbol of the graph.
                let mut columns = r.into_iter();
                Some((
                    columns.next()?,
                    columns.next()?,
                    columns.next()?,
                    columns.next()?,
                ))
            })
            .collect())
    }

    /// All symbols with 7 columns in fixed order:
    /// `[id, name, kind, file, docstring, start_line, end_line]`.
    pub fn get_symbols_for_search(&self) -> Result<Vec<Vec<String>>> {
        let in_view = self.scope.holds("s");
        self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.name, s.kind, s.file, s.docstring, s.start_line, s.end_line"
        ))
    }

    // ── Reads moved down from `KuzuBackend` ──────────────────────────
    //
    // These were written against `KuzuBackend` but only ever used
    // `raw_query` plus row-parsing, so they belong here with every other
    // read query. Keeping them upstairs meant the daemon's remote path
    // would have had to re-implement each one over `RemoteExec` -- exactly
    // the duplication this seam exists to avoid. `KuzuBackend` now
    // delegates to them like its other read methods already do.

    pub fn symbol_metadata(&self, id: &str) -> Result<Option<SymbolMeta>> {
        let symbol_is = self.scope.id_is_for("Symbol", "s", id);
        let in_view = self.scope.holds("s");
        let meta_rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {} AND {in_view} RETURN s.docstring, s.complexity",
            symbol_is
        ))?;
        if meta_rows.is_empty() {
            return Ok(None);
        }
        let row = &meta_rows[0];
        let docstring = row.first().cloned().unwrap_or_default();
        let complexity: u32 = row.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);

        let parent_rows = self.raw_query(&format!(
            "MATCH (parent)-[:CONTAINS]->(s:Symbol) WHERE {} AND {in_view} RETURN parent.id, parent.name",
            symbol_is
        ))?;
        let (parent_id, parent_name) = if let Some(pr) = parent_rows.first() {
            (pr.first().cloned(), pr.get(1).cloned())
        } else {
            (None, None)
        };

        Ok(Some(SymbolMeta {
            docstring,
            complexity,
            parent_id,
            parent_name,
        }))
    }

    pub fn get_architecture_stats(&self) -> Result<ArchitectureStats> {
        let in_view = self.scope.holds("s");
        let in_view_m = self.scope.holds("m");
        let in_view_r = self.scope.holds("r");
        let lang_rows = self.raw_query(&format!(
            "MATCH (m:Module) WHERE {in_view_m} RETURN m.language, count(m) ORDER BY count(m) DESC"
        ))?;
        let languages: Vec<LanguageCount> = lang_rows
            .into_iter()
            .filter_map(|r| {
                Some(LanguageCount {
                    language: r.first()?.clone(),
                    count: r.get(1)?.parse().unwrap_or(0),
                })
            })
            .collect();

        let kind_rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.kind, count(s) ORDER BY count(s) DESC"
        ))?;
        let kind_counts: Vec<KindCount> = kind_rows
            .into_iter()
            .filter_map(|r| {
                Some(KindCount {
                    kind: r.first()?.clone(),
                    count: r.get(1)?.parse().unwrap_or(0),
                })
            })
            .collect();

        let hotspot_rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.file, count(s) AS cnt ORDER BY cnt DESC LIMIT 10"
        ))?;
        let hotspot_files: Vec<FileHotspot> = hotspot_rows
            .into_iter()
            .filter_map(|r| {
                Some(FileHotspot {
                    file: r.first()?.clone(),
                    count: r.get(1)?.parse().unwrap_or(0),
                })
            })
            .collect();

        let hub_rows = self.raw_query(&format!(
            "MATCH ()-[r:CALLS]->(s:Symbol) WHERE {in_view_r} \
             RETURN s.name, s.file, count(r) AS calls, s.id, s.kind \
             ORDER BY calls DESC LIMIT 10"
        ))?;
        let hub_functions: Vec<HubFunction> = hub_rows
            .into_iter()
            .filter_map(|r| {
                Some(HubFunction {
                    name: r.first()?.clone(),
                    file: r.get(1)?.clone(),
                    calls: r.get(2)?.parse().unwrap_or(0),
                    id: r.get(3)?.clone(),
                    kind: r.get(4)?.clone(),
                })
            })
            .collect();

        let in_view_inbound = self.scope.holds("inbound");
        let entry_rows = self.raw_query(&format!(
            "MATCH (s:Symbol)-[r:CALLS]->() WHERE s.kind IN ['Function', 'Method'] \
             AND {in_view} AND {in_view_r} \
             AND NOT EXISTS {{ MATCH ()-[inbound:CALLS]->(s) WHERE {in_view_inbound} }} \
             RETURN DISTINCT s.id, s.name, s.kind, s.file ORDER BY s.file, s.name LIMIT 20"
        ))?;
        let entry_points: Vec<DeadCodeRow> = entry_rows
            .into_iter()
            .filter_map(|r| {
                Some(DeadCodeRow {
                    id: r.first()?.clone(),
                    name: r.get(1)?.clone(),
                    kind: r.get(2)?.clone(),
                    file: r.get(3)?.clone(),
                })
            })
            .collect();

        Ok(ArchitectureStats {
            languages,
            kind_counts,
            hotspot_files,
            hub_functions,
            entry_points,
        })
    }

    pub fn get_complexity_ranking(&self, file_filter: Option<&str>) -> Result<Vec<ComplexityRow>> {
        let in_view = self.scope.holds("s");
        let cypher = if let Some(f) = file_filter {
            format!(
                "MATCH (s:Symbol) WHERE (s.kind = 'Function' OR s.kind = 'Method' OR s.kind = 'Test') \
                 AND {in_view} \
                 AND s.file CONTAINS '{}' RETURN s.name, s.file, s.start_line, s.complexity, s.id, s.kind \
                 ORDER BY s.complexity DESC",
                crate::escape_str(f)
            )
        } else {
            format!(
                "MATCH (s:Symbol) WHERE (s.kind = 'Function' OR s.kind = 'Method' OR s.kind = 'Test') \
                 AND {in_view} \
                 RETURN s.name, s.file, s.start_line, s.complexity, s.id, s.kind \
                 ORDER BY s.complexity DESC"
            )
        };
        let rows = self.raw_query(&cypher)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(ComplexityRow {
                    name: r.first()?.clone(),
                    file: r.get(1)?.clone(),
                    start_line: r.get(2)?.parse().unwrap_or(0),
                    complexity: r.get(3)?.parse().unwrap_or(0),
                    id: r.get(4)?.clone(),
                    kind: r.get(5)?.clone(),
                })
            })
            .collect())
    }

    pub fn list_indexed_files(&self) -> Result<Vec<String>> {
        let in_view = self.scope.holds("s");
        let rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN DISTINCT s.file ORDER BY s.file"
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect())
    }

    pub fn find_uncalled_symbols(&self) -> Result<Vec<DeadCodeRow>> {
        let in_view = self.scope.holds("s");
        let in_view_inbound = self.scope.holds("inbound");
        let rows = self.raw_query(&format!(
            "MATCH (s:Symbol) WHERE s.kind IN ['Function', 'Method'] \
             AND {in_view} \
             AND NOT EXISTS {{ MATCH ()-[inbound:CALLS]->(s) WHERE {in_view_inbound} }} \
             RETURN s.id, s.name, s.kind, s.file ORDER BY s.file, s.name"
        ))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(DeadCodeRow {
                    id: r.first()?.clone(),
                    name: r.get(1)?.clone(),
                    kind: r.get(2)?.clone(),
                    file: r.get(3)?.clone(),
                })
            })
            .collect())
    }

    pub fn symbols_with_docstring(
        &self,
        kind_filter: Option<&[&str]>,
    ) -> Result<Vec<SymbolWithDocstring>> {
        let in_view = self.scope.holds("s");
        let cypher = if let Some(kinds) = kind_filter {
            let cond: Vec<String> = kinds
                .iter()
                .map(|k| format!("s.kind = '{}'", crate::escape_str(k)))
                .collect();
            format!(
                "MATCH (s:Symbol) WHERE ({}) AND {in_view} RETURN s.id, s.name, s.kind, s.file, s.docstring",
                cond.join(" OR ")
            )
        } else {
            format!(
                "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.name, s.kind, s.file, s.docstring"
            )
        };
        let rows = self.raw_query(&cypher)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(SymbolWithDocstring {
                    id: r.first()?.clone(),
                    name: r.get(1)?.clone(),
                    kind: r.get(2)?.clone(),
                    file: r.get(3)?.clone(),
                    docstring: r.get(4).cloned().unwrap_or_default(),
                })
            })
            .collect())
    }

    pub fn skeleton(&self, file: &str) -> Result<String> {
        use std::collections::HashMap;

        let esc = file.replace('\'', "\\'");
        let in_view = self.scope.holds("s");
        let query = format!(
            "MATCH (s:Symbol) WHERE s.file = '{esc}' AND {in_view} \
             RETURN s.id, s.name, s.kind, s.start_line, s.end_line, s.complexity, s.parameters, s.return_type, s.visibility, s.parent \
             ORDER BY s.start_line"
        );
        let rows = self.raw_query(&query)?;

        if rows.is_empty() {
            return Ok(format_skeleton(file, &[]));
        }

        let mut fan_in: HashMap<String, usize> = HashMap::new();
        for row in &rows {
            let id = row.first().map(|s| s.as_str()).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let callers = self.callers_of(id).unwrap_or_default();
            fan_in.insert(id.to_string(), callers.len());
        }

        let stmt_query = format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE s.file = '{esc}' AND {in_view} \
             RETURN s.id, count(st) ORDER BY s.id"
        );
        let mut stmt_counts: HashMap<String, usize> = HashMap::new();
        if let Ok(stmt_rows) = self.raw_query(&stmt_query) {
            for sr in &stmt_rows {
                if sr.len() >= 2 {
                    let count: usize = sr[1].parse().unwrap_or(0);
                    stmt_counts.insert(sr[0].clone(), count);
                }
            }
        }

        let nesting_query = format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE s.file = '{esc}' AND {in_view} \
             RETURN s.id, max(st.depth) ORDER BY s.id"
        );
        let mut nesting: HashMap<String, u32> = HashMap::new();
        if let Ok(nest_rows) = self.raw_query(&nesting_query) {
            for nr in &nest_rows {
                if nr.len() >= 2 {
                    let depth: u32 = nr[1].parse().unwrap_or(0);
                    nesting.insert(nr[0].clone(), depth);
                }
            }
        }

        let symbols: Vec<SkeletonSymbol> = rows
            .iter()
            .map(|row| {
                let id = row.first().map(|s| s.to_string()).unwrap_or_default();
                SkeletonSymbol {
                    fan_in: fan_in.get(&id).copied().unwrap_or(0),
                    stmt_count: stmt_counts.get(&id).copied().unwrap_or(0),
                    nesting: nesting.get(&id).copied().unwrap_or(0),
                    id,
                    name: row.get(1).cloned().unwrap_or_default(),
                    kind: row.get(2).cloned().unwrap_or_default(),
                    start_line: row.get(3).cloned().unwrap_or_default(),
                    end_line: row.get(4).cloned().unwrap_or_default(),
                    complexity: row.get(5).and_then(|s| s.parse().ok()).unwrap_or(0),
                    params: row.get(6).cloned().unwrap_or_default(),
                    return_type: row.get(7).cloned().unwrap_or_default(),
                    visibility: row.get(8).cloned().unwrap_or_default(),
                    parent: row.get(9).cloned().unwrap_or_default(),
                }
            })
            .collect();

        Ok(format_skeleton(file, &symbols))
    }

    pub fn generate_test_context(
        &self,
        file_filter: Option<&str>,
        limit: usize,
        test_type: Option<&str>,
    ) -> Result<TestContext> {
        let framework = self.detect_test_framework()?;
        let example_test = self.find_example_test(file_filter)?;
        let templates = test_templates_for(&framework, test_type);

        let in_view = self.scope.holds("s");
        let in_view_edge = self.scope.holds("tb");
        let q = format!(
            "MATCH (s:Symbol) \
             WHERE s.kind IN ['Function','Method','Class','Struct','Trait','Interface'] \
             AND {in_view} \
             AND NOT EXISTS {{ MATCH (s)-[tb:TESTED_BY]->(:Symbol) WHERE {in_view_edge} }} \
             RETURN s.id, s.name, s.kind, s.file, s.start_line, s.end_line, \
                    s.visibility, s.parameters, s.return_type, s.complexity \
             ORDER BY s.complexity DESC, s.file, s.start_line"
        );
        let result = self
            .exec
            .query_rows(&q)
            .map_err(|e| anyhow::anyhow!("generate_test_context query failed: {e}"))?;

        let mut targets = Vec::new();
        for row in result {
            if row.len() < 10 {
                continue;
            }
            let file = row[3].to_string();
            if let Some(f) = file_filter {
                if !file.contains(f) {
                    continue;
                }
            }
            let visibility = row[6].to_string();
            let complexity: u32 = row[9].to_string().parse().unwrap_or(1);
            let vis_score: u32 = if visibility == "public" || visibility == "pub" {
                10
            } else {
                0
            };
            let priority_score = complexity * 5 + vis_score;

            targets.push(TestTarget {
                symbol_id: row[0].to_string(),
                name: row[1].to_string(),
                kind: row[2].to_string(),
                file,
                start_line: row[4].to_string().parse().unwrap_or(0),
                end_line: row[5].to_string().parse().unwrap_or(0),
                visibility,
                parameters: row[7].to_string(),
                return_type: row[8].to_string(),
                complexity,
                callers: Vec::new(),
                callees: Vec::new(),
                branches: Vec::new(),
                priority_score,
            });
        }

        targets.sort_by_key(|t| std::cmp::Reverse(t.priority_score));
        targets.truncate(limit);

        for t in &mut targets {
            t.callers = self.callers_of(&t.symbol_id).unwrap_or_default();
            t.callees = self.callees_of(&t.symbol_id).unwrap_or_default();
            t.branches = self.branches_of(&t.symbol_id).unwrap_or_default();
            t.priority_score += t.callers.len() as u32 * 3;
        }

        targets.sort_by_key(|t| std::cmp::Reverse(t.priority_score));

        Ok(TestContext {
            framework,
            example_test,
            targets,
            templates,
        })
    }

    fn detect_test_framework(&self) -> Result<String> {
        let in_view = self.scope.holds("s");
        let q = format!(
            "MATCH (s:Symbol) WHERE s.kind = 'Test' AND {in_view} RETURN s.docstring LIMIT 20"
        );
        let result = self
            .exec
            .query_rows(&q)
            .map_err(|e| anyhow::anyhow!("detect_test_framework failed: {e}"))?;

        let mut frameworks = std::collections::HashMap::new();
        for row in result {
            let doc = row.first().map(|v| v.to_string()).unwrap_or_default();
            if doc.contains("#[test]")
                || doc.contains("#[tokio::test]")
                || doc.contains("#[rstest]")
            {
                *frameworks.entry("rust (cargo test)").or_insert(0u32) += 1;
            }
            if doc.contains("@Test") || doc.contains("@ParameterizedTest") {
                *frameworks.entry("java (junit)").or_insert(0) += 1;
            }
            if doc.contains("@DataProvider") || doc.contains("org.testng") {
                *frameworks.entry("java (testng)").or_insert(0) += 1;
            }
            if doc.contains("[Test]") || doc.contains("[Fact]") || doc.contains("[Theory]") {
                *frameworks.entry("csharp (nunit/xunit)").or_insert(0) += 1;
            }
            if doc.contains("[TestMethod]") {
                *frameworks.entry("csharp (mstest)").or_insert(0) += 1;
            }
            if doc.contains("@pytest") || doc.contains("@unittest") {
                *frameworks.entry("python (pytest)").or_insert(0) += 1;
            }
        }

        if let Some((fw, _)) = frameworks.into_iter().max_by_key(|(_, count)| *count) {
            return Ok(fw.to_string());
        }

        let in_view_d = self.scope.holds("d");
        let q2 = format!(
            "MATCH (d:Dependency) WHERE d.is_dev = true AND {in_view_d} RETURN d.name LIMIT 100"
        );
        if let Ok(r2) = self.exec.query_rows(&q2) {
            for row in r2 {
                let dep = row.first().cloned().unwrap_or_default();
                match dep.as_str() {
                    "jest" | "vitest" | "mocha" | "ava" | "tap" | "cypress" => {
                        return Ok(format!("javascript ({})", dep))
                    }
                    "pytest" => return Ok("python (pytest)".to_string()),
                    "rspec" | "rspec-core" => return Ok("ruby (rspec)".to_string()),
                    "minitest" => return Ok("ruby (minitest)".to_string()),
                    "phpunit/phpunit" => return Ok("php (phpunit)".to_string()),
                    "flutter_test" => return Ok("dart (flutter_test)".to_string()),
                    "busted" => return Ok("lua (busted)".to_string()),
                    "pfunit" => return Ok("fortran (pfunit)".to_string()),
                    "hspec" | "tasty" | "HUnit" => return Ok(format!("haskell ({})", dep)),
                    "Test::More" | "Test2" => return Ok(format!("perl ({})", dep)),
                    _ => {
                        if dep.contains("kotlin-test") || dep.contains("kotest") {
                            return Ok(format!("kotlin ({})", dep));
                        }
                        if dep.contains("scalatest")
                            || dep.contains("specs2")
                            || dep.contains("munit")
                        {
                            return Ok(format!("scala ({})", dep));
                        }
                        if dep.contains("testng") {
                            return Ok("java (testng)".to_string());
                        }
                        if dep.contains("cucumber") || dep.contains("gherkin") {
                            return Ok("bdd (cucumber)".to_string());
                        }
                    }
                }
            }
        }

        let q3 = format!(
            "MATCH (s:Symbol) WHERE s.kind = 'Test' AND {in_view} \
             RETURN s.language, count(s) ORDER BY count(s) DESC LIMIT 1"
        );
        if let Ok(r3) = self.exec.query_rows(&q3) {
            if let Some(row) = r3.first() {
                let lang = row.first().cloned().unwrap_or_default();
                let fw = match lang.as_str() {
                    "go" => "go (go test)",
                    "elixir" => "elixir (ExUnit)",
                    "swift" => "swift (XCTest)",
                    "erlang" => "erlang (EUnit/CT)",
                    "zig" => "zig (builtin test)",
                    "dart" => "dart (test)",
                    "julia" => "julia (Test)",
                    "rust" => "rust (cargo test)",
                    "python" => "python (unittest/pytest)",
                    "ruby" => "ruby (minitest/rspec)",
                    "lua" => "lua (busted)",
                    "r" => "r (testthat)",
                    "haskell" => "haskell (hspec/tasty)",
                    "ocaml" => "ocaml (alcotest/ounit)",
                    "fortran" => "fortran (pfunit)",
                    "powershell" => "powershell (pester)",
                    "bash" => "bash (bats)",
                    _ if !lang.is_empty() => return Ok(format!("{} (detected)", lang)),
                    _ => "unknown",
                };
                if fw != "unknown" {
                    return Ok(fw.to_string());
                }
            }
        }

        Ok("unknown".to_string())
    }

    fn find_example_test(&self, file_filter: Option<&str>) -> Result<Option<ExampleTest>> {
        let in_view = self.scope.holds("s");
        let q = if let Some(f) = file_filter {
            format!(
                "MATCH (s:Symbol) WHERE s.kind = 'Test' AND s.file CONTAINS '{}' AND {in_view} \
                 RETURN s.id, s.name, s.file, s.start_line, s.end_line LIMIT 1",
                f.replace('\'', "\\'")
            )
        } else {
            format!(
                "MATCH (s:Symbol) WHERE s.kind = 'Test' AND {in_view} \
                 RETURN s.id, s.name, s.file, s.start_line, s.end_line LIMIT 1"
            )
        };

        let result = self
            .exec
            .query_rows(&q)
            .map_err(|e| anyhow::anyhow!("find_example_test failed: {e}"))?;

        if let Some(row) = result.into_iter().next() {
            if row.len() >= 5 {
                return Ok(Some(ExampleTest {
                    symbol_id: row[0].to_string(),
                    name: row[1].to_string(),
                    file: row[2].to_string(),
                    start_line: row[3].to_string().parse().unwrap_or(0),
                    end_line: row[4].to_string().parse().unwrap_or(0),
                }));
            }
        }
        Ok(None)
    }

    fn collect_strings(&self, query: &str) -> Result<Vec<String>> {
        let result = self.exec.query_rows(query)?;
        let mut out = Vec::new();
        for row in result {
            if let Some(val) = row.first() {
                out.push(val.clone());
            }
        }
        Ok(out)
    }
}

/// Derive TESTED_BY edges from CALLS: if a Test symbol calls a non-test
/// symbol, create (called)-[:TESTED_BY]->(test). Returns edges created.
///
/// A free function taking a connection, not a `GraphQuery` method: this is
/// the only write that ever lived on that type, and `GraphQuery` now runs on
/// a read-only executor that would refuse it.
///
/// It replaces the edges of `scope` and leaves every other view's alone.
pub fn derive_tested_by_edges(conn: &GatedConnection, scope: Scope) -> Result<usize> {
    let in_view = scope.holds("r");
    let in_view_call = scope.holds_all(&["t", "c"]);
    let views = scope.bit();
    if conn.store().several_views(conn)? {
        let in_view_s = scope.holds("s");
        let _ = super::view_share::drop_edges(
            conn,
            &format!("MATCH (s:Symbol)-[r:TESTED_BY]->(t:Symbol) WHERE {in_view_s}"),
            scope,
        );
    } else {
        let _ = conn.query(&format!(
            "MATCH (s:Symbol)-[r:TESTED_BY]->(t:Symbol) WHERE {in_view} DELETE r"
        ));
    }
    conn.query(&format!(
        "MATCH (t:Symbol)-[c:CALLS]->(s:Symbol) \
         WHERE t.kind = 'Test' AND s.kind <> 'Test' AND {in_view_call} \
         CREATE (s)-[:TESTED_BY {{views: {views}}}]->(t)"
    ))
    .map_err(|e| anyhow::anyhow!("derive TESTED_BY failed: {e}"))?;
    let mut r = conn
        .query(&format!(
            "MATCH ()-[r:TESTED_BY]->() WHERE {in_view} RETURN count(r)"
        ))
        .map_err(|e| anyhow::anyhow!("count TESTED_BY failed: {e}"))?;
    let count = r
        .next()
        .and_then(|row| row.first().map(|v| v.to_string()))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    Ok(count)
}

#[derive(Debug, Serialize)]
pub struct SymbolRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
}

/// Extended symbol info including file path (for snippet retrieval).
#[derive(Debug, Serialize)]
pub struct SymbolDetail {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Debug, Serialize)]
pub struct ImpactRow {
    pub id: String,
    pub name: String,
    pub file: String,
    pub kind: String,
}

#[derive(Debug, Serialize)]
pub struct ReferenceRow {
    pub caller_id: String,
    pub caller_name: String,
    pub file: String,
    pub line: u32,
    pub target_id: String,
}

#[derive(Debug, Serialize)]
pub struct ApiSymbol {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub visibility: String,
    pub docstring: String,
}

#[derive(Debug, Serialize)]
pub struct FileDeps {
    pub file: String,
    pub imports: Vec<String>,
    pub imported_by: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct HierarchyNode {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
}

#[derive(Debug, Serialize)]
pub struct TypeHierarchy {
    pub root_id: String,
    pub root_name: String,
    pub ancestors: Vec<HierarchyNode>,
    pub descendants: Vec<HierarchyNode>,
}

#[derive(Debug, Serialize)]
pub struct CoverageRow {
    pub symbol_id: String,
    pub symbol_name: String,
    pub kind: String,
    pub file: String,
    pub test_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TestCoverage {
    pub covered_count: usize,
    pub uncovered_count: usize,
    pub coverage_pct: usize,
    pub covered: Vec<CoverageRow>,
    pub uncovered: Vec<CoverageRow>,
}

#[derive(Debug, Serialize)]
pub struct BranchInfo {
    pub kind: String,
    pub condition: String,
    pub line: u32,
    pub depth: u32,
}

#[derive(Debug, Serialize)]
pub struct TestTarget {
    pub symbol_id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
    pub visibility: String,
    pub parameters: String,
    pub return_type: String,
    pub complexity: u32,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
    pub branches: Vec<BranchInfo>,
    pub priority_score: u32,
}

#[derive(Debug, Serialize)]
pub struct TestContext {
    pub framework: String,
    pub example_test: Option<ExampleTest>,
    pub targets: Vec<TestTarget>,
    pub templates: Vec<TestTemplate>,
}

#[derive(Debug, Serialize)]
pub struct ExampleTest {
    pub symbol_id: String,
    pub name: String,
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
}

// ── Phase-2 return types (backend-agnostic query results) ───────────

#[derive(Debug, Serialize)]
pub struct SymbolMeta {
    pub docstring: String,
    pub complexity: u32,
    pub parent_id: Option<String>,
    pub parent_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ComplexityRow {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub file: String,
    pub start_line: u32,
    pub complexity: u32,
}

#[derive(Debug, Serialize)]
pub struct DeadCodeRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
}

#[derive(Debug, Serialize)]
pub struct LanguageCount {
    pub language: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct KindCount {
    pub kind: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct FileHotspot {
    pub file: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct HubFunction {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub file: String,
    pub calls: u64,
}

#[derive(Debug, Serialize)]
pub struct ArchitectureStats {
    pub languages: Vec<LanguageCount>,
    pub kind_counts: Vec<KindCount>,
    pub hotspot_files: Vec<FileHotspot>,
    pub hub_functions: Vec<HubFunction>,
    pub entry_points: Vec<DeadCodeRow>,
}

#[derive(Debug, Serialize)]
pub struct SymbolWithDocstring {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub docstring: String,
}

// ── Shared skeleton data + formatter (used by both Kuzu GraphQuery and CozoStore) ──

pub struct SkeletonSymbol {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub start_line: String,
    /// Empty when the backend does not give one.
    pub end_line: String,
    pub complexity: u32,
    pub params: String,
    pub return_type: String,
    pub visibility: String,
    pub parent: String,
    pub fan_in: usize,
    pub stmt_count: usize,
    pub nesting: u32,
}

pub fn format_skeleton(file: &str, symbols: &[SkeletonSymbol]) -> String {
    if symbols.is_empty() {
        return format!("No symbols found in '{file}'. File may not be indexed.");
    }

    let mut out = format!("# {file}\n\n");
    let mut indent_stack: Vec<String> = Vec::new();

    for s in symbols {
        let indent = if !s.parent.is_empty() {
            while indent_stack.last().map(|v| v.as_str()) != Some(&s.parent)
                && !indent_stack.is_empty()
            {
                indent_stack.pop();
            }
            if indent_stack.is_empty() {
                indent_stack.push(s.parent.clone());
            }
            "  ".repeat(indent_stack.len())
        } else {
            indent_stack.clear();
            String::new()
        };

        let vis = match s.visibility.as_str() {
            "" | "public" => "",
            vis => vis,
        };
        let is_callable = matches!(s.kind.as_str(), "Function" | "Method" | "Test");
        // After the symbol, what the id does not say: a callable's parameters
        // and return type, and a visibility that is not public.
        let signature = if is_callable {
            let params = if s.params.is_empty() { "()" } else { &s.params };
            let returns = match s.return_type.as_str() {
                "" => String::new(),
                ty => format!(" -> {ty}"),
            };
            match vis {
                "" => format!("  {params}{returns}"),
                vis => format!("  {vis} {params}{returns}"),
            }
        } else {
            if matches!(
                s.kind.as_str(),
                "Class" | "Struct" | "Interface" | "Trait" | "Enum"
            ) {
                indent_stack.push(s.id.clone());
            }
            match vis {
                "" => String::new(),
                vis => format!("  {vis}"),
            }
        };

        let symbol = super::symbol_text::symbol_line(
            &s.kind,
            &s.id,
            s.start_line.parse().unwrap_or(0),
            s.end_line.parse().unwrap_or(0),
        );
        out.push_str(&format!("{indent}{symbol}{signature}\n"));

        if is_callable {
            out.push_str(&format!(
                "{indent}  # complexity: {} | nesting: {} | stmts: {} | fan-in: {}\n",
                s.complexity, s.nesting, s.stmt_count, s.fan_in
            ));
        }
    }

    out
}

#[cfg(test)]
mod skeleton_tests {
    use super::{format_skeleton, SkeletonSymbol};

    fn symbol(id: &str, kind: &str, lines: (&str, &str), parent: &str) -> SkeletonSymbol {
        SkeletonSymbol {
            id: id.into(),
            name: id.rsplit("::").next().unwrap().into(),
            kind: kind.into(),
            start_line: lines.0.into(),
            end_line: lines.1.into(),
            complexity: 1,
            params: String::new(),
            return_type: String::new(),
            visibility: "public".into(),
            parent: parent.into(),
            fan_in: 0,
            stmt_count: 0,
            nesting: 0,
        }
    }

    /// Every line names its symbol as kind, id, lines; a function's
    /// parameters and return type follow, and a member sits under its owner.
    #[test]
    fn a_skeleton_line_is_the_symbol_then_its_signature() {
        let mut run = symbol(
            "src/a.py::Base::run",
            "Method",
            ("3", "9"),
            "src/a.py::Base",
        );
        run.params = "(self, n: int)".into();
        run.return_type = "int".into();
        run.complexity = 4;
        run.nesting = 2;
        run.stmt_count = 5;
        run.fan_in = 3;
        let mut helper = symbol("src/a.py::_helper", "Function", ("22", "30"), "");
        helper.visibility = "private".into();
        let mut hidden = symbol("src/a.py::_Hidden", "Class", ("34", ""), "");
        hidden.visibility = "private".into();
        let symbols = [
            symbol("src/a.py::Base", "Class", ("1", "20"), ""),
            run,
            helper,
            symbol("src/a.py::LIMIT", "Variable", ("32", "32"), ""),
            hidden,
        ];
        assert_eq!(
            format_skeleton("src/a.py", &symbols),
            "# src/a.py\n\n\
             Class src/a.py::Base  L1-20\n  \
             Method src/a.py::Base::run  L3-9  (self, n: int) -> int\n    \
             # complexity: 4 | nesting: 2 | stmts: 5 | fan-in: 3\n\
             Function src/a.py::_helper  L22-30  private ()\n  \
             # complexity: 1 | nesting: 0 | stmts: 0 | fan-in: 0\n\
             Variable src/a.py::LIMIT  L32-32\n\
             Class src/a.py::_Hidden  L34  private\n"
        );
    }
}
