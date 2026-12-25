//! Writes on a store that several views hold.
//!
//! A row keyed by a file version (`view_map`) is one row however many views hold that
//! version, and each of them has its bit in the row's `views`. So a view that stops
//! holding a version does not delete its rows: it takes its bit off them, and off the
//! edges at them, and a row goes only when no view is left on it. A view that comes to
//! hold a version another view already wrote does not write it again: it puts its bit on
//! the rows that are there.
//!
//! None of this runs on a store with one view. There every row is that view's, and the
//! writers delete and insert as they always have.

use std::collections::HashSet;

use anyhow::{anyhow, Result};

use super::gated::GatedConnection;
use super::scope::Scope;
use super::store::GraphStore;
use super::store_util::{escape, has_control_whitespace, raw_string};
use super::view_map;
use crate::model::FileExtraction;

impl GraphStore {
    /// Whether more than one view is registered in the store, so that a row may be held
    /// by a view other than the one writing.
    ///
    /// Asked once and kept: views are registered and forgotten through this handle only
    /// (`register_view`, `forget_view`), under the write lock, and both drop the answer.
    /// No other process writes a graph this handle has open.
    pub(crate) fn several_views(&self, conn: &GatedConnection<'_>) -> bool {
        let mut known = self.several_views.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(several) = *known {
            return several;
        }
        // A graph from before the `View` table has one view, and so has one whose table
        // cannot be read: the one-view writers are the ones every older build ran.
        let several = conn
            .query("MATCH (v:View) RETURN count(v)")
            .ok()
            .and_then(|mut rows| rows.next())
            .and_then(|row| match row.first() {
                Some(kuzu::Value::Int64(n)) => Some(*n > 1),
                _ => None,
            })
            .unwrap_or(false);
        *known = Some(several);
        several
    }

    /// The set of views changed: the next writer asks again.
    pub(super) fn views_changed(&self) {
        *self.several_views.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn run(conn: &GatedConnection<'_>, cypher: &str) -> Result<()> {
    conn.query(cypher).map_err(|e| anyhow!("{cypher}: {e}"))?;
    Ok(())
}

fn file_list(files: &[&str]) -> String {
    files
        .iter()
        .map(|f| format!("'{}'", escape(f)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keys per statement in [`leave_files`].
const KEYS_PER_LEAVE: usize = 500;

/// `scope` stops holding whatever versions of `files` it holds.
///
/// Table by table, innermost first. A row only this view holds is deleted with its edges,
/// as the one-view delete does. A row another view holds too stays: the view's bit comes
/// off it and off every edge at it, and an edge no view is left on is deleted. What stays
/// is each other view's row with that view's edges, since an edge carries the bits of the
/// views it is true in. Rows are found by the file's path and never by this view's keys,
/// as in the one-view delete, so rows the view's map has lost are left too.
///
/// A leave that was cut off has taken the bit off some rows and not off others; the next
/// leave of the same files finds the rest. A row left at no view at all is deleted
/// whenever a leave of its file meets it.
pub(crate) fn leave_files(conn: &GatedConnection<'_>, files: &[&str], scope: Scope) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let bit = scope.bit();
    let list = file_list(files);
    // `Statement` first: its rows are found through their symbols, which must still be
    // there. `Module` last: the view's map is read from it.
    let tables = [
        (
            "Statement",
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(n:Statement)",
            format!("s.file IN [{list}]"),
        ),
        ("Symbol", "MATCH (n:Symbol)", format!("n.file IN [{list}]")),
        ("File", "MATCH (n:File)", format!("n.id IN [{list}]")),
        ("Module", "MATCH (n:Module)", format!("n.file IN [{list}]")),
    ];
    for (table, rows, of_files) in &tables {
        let held = format!("{of_files} AND (n.views & {bit}) <> 0");
        let shared: Vec<String> = conn
            .query(&format!(
                "{rows} WHERE {held} AND n.views <> {bit} RETURN n.vkey"
            ))
            .map_err(|e| anyhow!("reading the {table} rows other views hold: {e}"))?
            .filter_map(|row| row.first().map(|v| raw_string(v).to_string()))
            .collect();
        run(
            conn,
            &format!(
                "{rows} WHERE {of_files} AND (n.views = {bit} OR n.views = 0) DETACH DELETE n"
            ),
        )?;
        if shared.is_empty() {
            continue;
        }
        // The rows that stay, by key: a key lookup costs the same on a graph of any size.
        // A key no literal can spell (`escape` folds control whitespace) sends the table
        // back to the path, which finds exactly these rows now that the others are gone.
        let selections: Vec<(String, String)> = if shared.iter().any(|k| has_control_whitespace(k))
        {
            vec![((*rows).to_string(), held.clone())]
        } else {
            shared
                .chunks(KEYS_PER_LEAVE)
                .map(|keys| {
                    let keys: Vec<String> =
                        keys.iter().map(|k| format!("'{}'", escape(k))).collect();
                    (
                        format!("MATCH (n:{table})"),
                        format!("n.vkey IN [{}]", keys.join(", ")),
                    )
                })
                .collect()
        };
        for (rows, these) in &selections {
            // Each edge table by name, each way. The engine deletes no edge matched
            // without a direction, and a statement that changes edges of every table at
            // once takes it down, so the tables are read first and then named.
            for (out, back) in [("-[r", "]->"), ("<-[r", "]-")] {
                let ends: Vec<(String, String)> = conn
                    .query(&format!(
                        "{rows}{out}{back}(x) WHERE {these} RETURN DISTINCT label(r), label(x)"
                    ))
                    .map_err(|e| anyhow!("reading the edge tables at the {table} rows: {e}"))?
                    .filter(|row| row.len() >= 2)
                    .map(|row| {
                        (
                            raw_string(&row[0]).to_string(),
                            raw_string(&row[1]).to_string(),
                        )
                    })
                    .collect();
                for (rel, other) in ends {
                    let edge = format!("{rows}{out}:{rel}{back}(x:{other}) WHERE {these}");
                    run(
                        conn,
                        &format!("{edge} AND (r.views & {bit}) <> 0 SET r.views = r.views - {bit}"),
                    )?;
                    run(conn, &format!("{edge} AND r.views = 0 DELETE r"))?;
                }
            }
            run(
                conn,
                &format!("{rows} WHERE {these} SET n.views = n.views - {bit}"),
            )?;
        }
    }
    Ok(())
}

/// Whether the store already holds the version of the file that `extraction` is, written
/// by any view. If it does, `scope` now holds it too: its bit is on the version's rows
/// and on the edges that tie them together, and the caller inserts none of them.
///
/// Call it after the view's map names the version (`key_map_file`). The edges from the
/// version's symbols to other rows are not taken here: what they point at is for each
/// view to say, and the caller writes them as it does for a version it inserted
/// ([`adopt_edges`] finds the ones that are already there).
pub(crate) fn reach_version(
    conn: &GatedConnection<'_>,
    extraction: &FileExtraction,
    scope: Scope,
) -> Result<bool> {
    let h = view_map::short_hash(&extraction.content_hash);
    if h.is_empty() || !scope.keyed() {
        // Keyed by the view, not by its content: nobody else's row.
        return Ok(false);
    }
    let bit = scope.bit();
    let module_is = scope.id_is_for("Module", "m", &extraction.file);
    let there = conn
        .query(&format!(
            "MATCH (m:Module) WHERE {module_is} RETURN m.views"
        ))
        .map_err(|e| anyhow!("looking for the version of {}: {e}", extraction.file))?
        .next()
        .is_some();
    if !there {
        return Ok(false);
    }
    let file_is = scope.id_is_for("File", "f", &extraction.file);
    let of_version = format!(
        "s.file = '{}' AND s.vkey ENDS WITH '@{}'",
        escape(&extraction.file),
        escape(h)
    );
    for statement in [
        format!("MATCH (m:Module) WHERE {module_is} SET m.views = m.views | {bit}"),
        format!("MATCH (f:File) WHERE {file_is} SET f.views = f.views | {bit}"),
        format!("MATCH (s:Symbol) WHERE {of_version} SET s.views = s.views | {bit}"),
        format!(
            "MATCH (s:Symbol)-[r:HAS_STATEMENT]->(st:Statement) WHERE {of_version} \
             SET st.views = st.views | {bit}, r.views = r.views | {bit}"
        ),
        format!(
            "MATCH (m:Module)-[r:CONTAINS]->(s:Symbol) WHERE {module_is} AND {of_version} \
             SET r.views = r.views | {bit}"
        ),
        format!(
            "MATCH (f:File)-[r:DEFINES]->(s:Symbol) WHERE {file_is} AND {of_version} \
             SET r.views = r.views | {bit}"
        ),
    ] {
        run(conn, &statement)?;
    }
    Ok(true)
}

/// Pairs per statement in [`adopt_edges`].
const PAIRS_PER_ADOPTION: usize = 2000;

/// Edge tables no view takes from another: each view computes these edges over its whole
/// graph and replaces them all at once (`derive_tested_by_edges`), with a plain `CREATE`
/// per edge. Two views may therefore each hold an edge of their own between the same two
/// rows, and a third that took "the" edge would take both.
const KEPT_PER_VIEW: &[&str] = &["TESTED_BY"];

/// `scope` takes as its own every `table` edge of `pairs` that another view wrote between
/// the same two rows, and says which pairs it took, as the stored `(source id, target id)`.
///
/// Call it with the pairs `scope` holds no edge for. Both ends are rows `scope` holds,
/// named by its keys, so the edge another view wrote is the edge this view would write:
/// same table, same two versions. What an edge carries besides its ends stays as the
/// view that wrote it left it.
pub(crate) fn adopt_edges(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    pairs: &[(String, String)],
    scope: Scope,
) -> Result<HashSet<(String, String)>> {
    let mut taken = HashSet::new();
    if KEPT_PER_VIEW.contains(&table) {
        return Ok(taken);
    }
    let bit = scope.bit();
    let (key_a, key_b) = (scope.key_col_for(src_label), scope.key_col_for(dst_label));
    for chunk in pairs.chunks(PAIRS_PER_ADOPTION) {
        let literal = super::store_util::pair_literals(src_label, dst_label, chunk, scope);
        let rows = conn
            .query(&format!(
                "UNWIND [{literal}] AS p MATCH (a:{src_label}) WHERE a.{key_a} = p.a AND (a.views & {bit}) <> 0 \
                 MATCH (a)-[r:{table}]->(b:{dst_label}) WHERE b.{key_b} = p.b AND (b.views & {bit}) <> 0 \
                 AND (r.views & {bit}) = 0 SET r.views = r.views | {bit} RETURN a.id, b.id"
            ))
            .map_err(|e| anyhow!("taking the {table} edges another view wrote: {e}"))?;
        for row in rows.filter(|row| row.len() >= 2) {
            taken.insert((
                raw_string(&row[0]).to_string(),
                raw_string(&row[1]).to_string(),
            ));
        }
    }
    Ok(taken)
}

/// `scope` stops holding the edges `r` that `pattern WHERE these` names.
///
/// On a store of one view that is a delete. On a store of several, the view's bit comes
/// off each edge, and an edge is deleted when no view is left on it: another view that
/// holds the edge keeps it.
pub(crate) fn drop_edges(
    conn: &GatedConnection<'_>,
    pattern: &str,
    these: &str,
    scope: Scope,
) -> Result<()> {
    let held = scope.holds("r");
    if !conn.store().several_views(conn) {
        return run(
            conn,
            &format!("{pattern} WHERE {these} AND {held} DELETE r"),
        );
    }
    let bit = scope.bit();
    run(
        conn,
        &format!("{pattern} WHERE {these} AND {held} SET r.views = r.views - {bit}"),
    )?;
    run(
        conn,
        &format!("{pattern} WHERE {these} AND r.views = 0 DELETE r"),
    )
}

/// Before `scope` writes an edge of its own between two rows with `MERGE`: the edges
/// `pattern WHERE these` names that it holds together with another view stop being its
/// own. A `MERGE` matches an edge by its whole `views`, so it would not find such an
/// edge and would write a second one beside it; and a value set on it would change what
/// the other view reads. Nothing to do on a store of one view.
pub(crate) fn part_from_shared_edges(
    conn: &GatedConnection<'_>,
    pattern: &str,
    these: &str,
    scope: Scope,
) -> Result<()> {
    if !conn.store().several_views(conn) {
        return Ok(());
    }
    let bit = scope.bit();
    run(
        conn,
        &format!(
            "{pattern} WHERE {these} AND (r.views & {bit}) <> 0 AND r.views <> {bit} \
             SET r.views = r.views - {bit}"
        ),
    )
}

/// The `IMPORTS` edges among the files of one batch, as the bulk load writes them
/// (`upsert_all_parquet_conn`): an import names a module, and the edge goes to the file of
/// the batch that the name resolves to. The per-file writer cannot write them, since it
/// sees one file. Keep the two in step.
pub(crate) fn write_batch_imports(
    conn: &GatedConnection<'_>,
    extractions: &[FileExtraction],
    scope: Scope,
) -> Result<()> {
    use crate::model::RelationKind;
    use std::collections::HashMap;

    let modules: HashSet<&str> = extractions.iter().map(|e| e.file.as_str()).collect();
    let mut by_stem: HashMap<String, Vec<&str>> = HashMap::new();
    for e in extractions {
        by_stem
            .entry(super::store_util::file_stem(&e.file))
            .or_default()
            .push(e.file.as_str());
    }
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for e in extractions {
        for rel in &e.relations {
            if !matches!(rel.kind, RelationKind::Imports | RelationKind::ImportedBy) {
                continue;
            }
            let name = rel.target_id.rsplit("::").next().unwrap_or(&rel.target_id);
            let Some(candidates) = by_stem.get(&super::store_util::import_stem(name)) else {
                continue;
            };
            let Some(target) = super::store_util::resolve_import_candidate(name, candidates) else {
                continue;
            };
            let source = rel.source_id.as_str();
            if modules.contains(source) && target != source && seen.insert((source, target)) {
                pairs.push((source, target));
            }
        }
    }
    super::store_util::write_absent_edges(conn, "Module", "Module", "IMPORTS", &pairs, scope)
}

/// Keys per statement in [`take_rows`].
const KEYS_PER_TAKE: usize = 500;

/// `scope` takes the rows of `label` with these ids that another view wrote under the
/// keys `scope` gives them, and says which ids those were. For rows a file version owns
/// that the per-file writer does not write: the symbols only a SCIP import knows.
pub(crate) fn take_rows(
    conn: &GatedConnection<'_>,
    label: &str,
    ids: &[&str],
    scope: Scope,
) -> Result<HashSet<String>> {
    let mut taken = HashSet::new();
    let Some(keys) = super::store_util::key_column(conn, scope, label, ids)? else {
        return Ok(taken);
    };
    let bit = scope.bit();
    // A key no literal can spell is left to the caller's load, as on a store of one view.
    let keys: Vec<String> = keys
        .iter()
        .filter(|k| !has_control_whitespace(k))
        .map(|k| format!("'{}'", escape(k)))
        .collect();
    for chunk in keys.chunks(KEYS_PER_TAKE) {
        let rows = conn
            .query(&format!(
                "MATCH (n:{label}) WHERE n.vkey IN [{}] AND (n.views & {bit}) = 0 \
                 SET n.views = n.views | {bit} RETURN n.id",
                chunk.join(", ")
            ))
            .map_err(|e| anyhow!("taking the {label} rows another view wrote: {e}"))?;
        taken.extend(rows.filter_map(|row| row.first().map(|v| raw_string(v).to_string())));
    }
    Ok(taken)
}

/// Every `views` value `query` returns in its first column, as one set of bits.
pub(crate) fn views_of(conn: &GatedConnection<'_>, query: &str) -> Result<i64> {
    Ok(conn
        .query(query)
        .map_err(|e| anyhow!("{query}: {e}"))?
        .filter_map(|row| match row.first() {
            Some(kuzu::Value::Int64(views)) => Some(*views),
            _ => None,
        })
        .fold(0, |all, views| all | views))
}

impl GraphStore {
    /// Rows the views of `views` hold were changed by a write of `by`: each of those
    /// views but `by` gets a new generation, as after a write of its own.
    pub(crate) fn rows_changed_under(
        &self,
        conn: &GatedConnection<'_>,
        witness: &super::store::WriteLock,
        views: i64,
        by: Scope,
    ) -> Result<()> {
        for number in 0..super::scope::MAX_VIEWS {
            if views & (1i64 << number) == 0 || number == by.view_number() {
                continue;
            }
            self.bump_ast_generation_conn(conn, witness, Scope::of_view(number)?)?;
        }
        Ok(())
    }
}
