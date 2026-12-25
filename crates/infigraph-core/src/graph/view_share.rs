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

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};

use super::gated::GatedConnection;
use super::scope::Scope;
use super::store::GraphStore;
use super::store_util::{escape, has_control_whitespace, key_column, raw_string};
use super::view_map;
use crate::model::FileExtraction;

impl GraphStore {
    /// Whether more than one view is registered in the store, so that a row may be held
    /// by a view other than the one writing.
    ///
    /// The answer is kept until the set of views may have changed: a view registered or
    /// forgotten, a generation written (which makes a view's row when it has none), a
    /// transaction rolled back or a commit that failed. No other process writes a graph
    /// this handle has open (`shared`). A read that fails is an error, never "one view":
    /// the one-view writers delete rows by path, and on a store of several views those
    /// are other views' rows too. Only a graph from before the `View` table, which
    /// cannot hold a second view, answers without it.
    pub(crate) fn several_views(&self, conn: &GatedConnection<'_>) -> Result<bool> {
        use std::sync::atomic::Ordering;
        if let Some(several) = *self.several_views.lock().unwrap_or_else(|e| e.into_inner()) {
            return Ok(several);
        }
        // Not under the lock: the read goes through the gate, which a writer that is
        // dropping this answer may hold.
        let epoch = self.views_epoch.load(Ordering::SeqCst);
        let several = match count_views(conn) {
            Ok(views) => views > 1,
            Err(_) if super::views::counts_on_graph_meta(conn) => false,
            Err(e) => {
                return Err(e.context(
                    "cannot tell how many views this graph holds, so nothing is written to it",
                ))
            }
        };
        let mut known = self.several_views.lock().unwrap_or_else(|e| e.into_inner());
        if self.views_epoch.load(Ordering::SeqCst) == epoch {
            *known = Some(several);
        }
        Ok(several)
    }

    /// The set of views may have changed: the next writer asks again.
    pub(super) fn views_changed(&self) {
        let mut known = self.several_views.lock().unwrap_or_else(|e| e.into_inner());
        self.views_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *known = None;
    }
}

fn count_views(conn: &GatedConnection<'_>) -> Result<i64> {
    let row = conn
        .query("MATCH (v:View) RETURN count(v)")
        .map_err(|e| anyhow!("reading the graph's views: {e}"))?
        .next();
    match row.as_ref().and_then(|row| row.first()) {
        Some(kuzu::Value::Int64(views)) => Ok(*views),
        other => Err(anyhow!(
            "reading the graph's views: the count came back as {other:?}"
        )),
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

/// A list of keys as quoted literals. Call it only with keys a literal can spell
/// (`has_control_whitespace` is false): `escape` folds the others.
fn key_list<S: AsRef<str>>(keys: &[S]) -> String {
    keys.iter()
        .map(|k| format!("'{}'", escape(k.as_ref())))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keys per statement in [`leave_files`] and [`reach_versions`].
const KEYS_PER_STATEMENT: usize = 500;

/// `scope` stops holding whatever versions of `files` it holds.
///
/// Table by table, innermost first. A row only this view holds is deleted with its edges,
/// as the one-view delete does. A row another view holds too stays: the view's bit comes
/// off it and off every edge at it, and an edge no view is left on is deleted. What stays
/// is each other view's row with that view's edges, since an edge carries the bits of the
/// views it is true in. Rows are found by the file's path and never by this view's keys,
/// as in the one-view delete, so rows the view's map has lost are left too.
///
/// A bit comes off with a mask, not a subtraction, so a row or an edge a statement meets
/// twice loses it once. A leave that was cut off has taken the bit off some rows and not
/// off others; the next leave of the same files finds the rest. A row left at no view at
/// all is deleted whenever a leave of its file meets it.
pub(crate) fn leave_files(conn: &GatedConnection<'_>, files: &[&str], scope: Scope) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let bit = scope.bit();
    let others = !bit;
    let list = file_list(files);
    // `Statement` first: its rows are found through their symbols, which must still be
    // there. `Module` last: the view's map is read from it. Each entry is the pattern
    // that finds the table's rows as `n`, and what says they are of these files.
    let tables = [
        (
            "Statement",
            "(s:Symbol)-[:HAS_STATEMENT]->(n:Statement)",
            format!("s.file IN [{list}]"),
        ),
        ("Symbol", "(n:Symbol)", format!("n.file IN [{list}]")),
        ("File", "(n:File)", format!("n.id IN [{list}]")),
        ("Module", "(n:Module)", format!("n.file IN [{list}]")),
    ];
    for (table, rows, of_files) in &tables {
        let held = format!("{of_files} AND (n.views & {bit}) <> 0");
        let shared: Vec<String> = conn
            .query(&format!(
                "MATCH {rows} WHERE {held} AND n.views <> {bit} RETURN n.vkey"
            ))
            .map_err(|e| anyhow!("reading the {table} rows other views hold: {e}"))?
            .filter_map(|row| row.first().map(|v| raw_string(v).to_string()))
            .collect();
        run(
            conn,
            &format!(
                "MATCH {rows} WHERE {of_files} AND (n.views = {bit} OR n.views = 0) \
                 DETACH DELETE n"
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
                .chunks(KEYS_PER_STATEMENT)
                .map(|keys| {
                    (
                        format!("(n:{table})"),
                        format!("n.vkey IN [{}]", key_list(keys)),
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
                        "MATCH {rows}{out}{back}(x) WHERE {these} \
                         RETURN DISTINCT label(r), label(x)"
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
                    let edge = format!("{rows}{out}:{rel}{back}(x:{other})");
                    run(
                        conn,
                        &format!(
                            "MATCH {edge} WHERE {these} AND (r.views & {bit}) <> 0 \
                             SET r.views = r.views & {others}"
                        ),
                    )?;
                    run(
                        conn,
                        &format!("MATCH {edge} WHERE {these} AND r.views = 0 DELETE r"),
                    )?;
                }
            }
            run(
                conn,
                &format!("MATCH {rows} WHERE {these} SET n.views = n.views & {others}"),
            )?;
        }
    }
    Ok(())
}

/// The files of `extractions` whose version the store already holds, written by any
/// view. `scope` now holds each of those versions too: its bit is on the version's rows
/// and on the edges that tie them together, and the caller inserts none of them.
///
/// Call it after the view's map names every version (`key_map_file`). The edges from a
/// version's symbols to other rows are not taken here: what they point at is for each
/// view to say, and the caller writes them as it does for a version it inserted
/// ([`adopt_edges`] finds the ones that are already there).
///
/// Everything is found by key, except one read per chunk of files for the symbols of a
/// version that the extraction does not name (the ones only a SCIP import knows): those
/// come with the version, as whatever else an import put on its rows does. So the cost
/// follows the batch, not the size of the graph times the batch.
pub(crate) fn reach_versions(
    conn: &GatedConnection<'_>,
    extractions: &[FileExtraction],
    scope: Scope,
) -> Result<HashSet<String>> {
    let mut reached = HashSet::new();
    if !scope.keyed() {
        return Ok(reached);
    }
    // A version with no content hash is keyed by the view, not by its content: nobody
    // else's row.
    let versions: Vec<(&FileExtraction, &str)> = extractions
        .iter()
        .map(|e| (e, view_map::short_hash(&e.content_hash)))
        .filter(|(_, h)| !h.is_empty())
        .collect();
    for chunk in versions.chunks(KEYS_PER_STATEMENT) {
        let files: Vec<&str> = chunk.iter().map(|(e, _)| e.file.as_str()).collect();
        let Some(module_keys) = key_column(conn, scope, "Module", &files)? else {
            return Ok(reached);
        };
        // A path no literal can spell is looked up alone, by the statement that names
        // it through the view's map.
        let spelled: Vec<&String> = module_keys
            .iter()
            .filter(|k| !has_control_whitespace(k))
            .collect();
        let mut there: HashSet<String> = HashSet::new();
        if !spelled.is_empty() {
            there.extend(
                conn.query(&format!(
                    "MATCH (m:Module) WHERE m.vkey IN [{}] RETURN m.file",
                    key_list(&spelled)
                ))
                .map_err(|e| anyhow!("looking for the versions other views wrote: {e}"))?
                .filter_map(|row| row.first().map(|v| raw_string(v).to_string())),
            );
        }
        for ((e, _), key) in chunk.iter().zip(&module_keys) {
            if has_control_whitespace(key) {
                let module_is = scope.id_is_for("Module", "m", &e.file);
                let found = conn
                    .query(&format!("MATCH (m:Module) WHERE {module_is} RETURN m.file"))
                    .map_err(|err| anyhow!("looking for the version of {}: {err}", e.file))?
                    .next()
                    .is_some();
                if found {
                    there.insert(e.file.clone());
                }
            }
        }
        if there.is_empty() {
            continue;
        }
        let here: Vec<&(&FileExtraction, &str)> = chunk
            .iter()
            .filter(|(e, _)| there.contains(&e.file))
            .collect();
        // By key where every key of the file can be spelled; by path otherwise.
        let mut by_key: Vec<&(&FileExtraction, &str)> = Vec::new();
        for version in here {
            let (e, h) = version;
            let odd = has_control_whitespace(&e.file)
                || e.symbols.iter().any(|s| has_control_whitespace(&s.id));
            if odd {
                reach_by_path(conn, e, h, scope)?;
            } else {
                by_key.push(version);
            }
        }
        if !by_key.is_empty() {
            reach_by_key(conn, &by_key, scope)?;
        }
        reached.extend(there);
    }
    Ok(reached)
}

/// [`reach_versions`] for files whose keys are all plain: a handful of statements for
/// the whole lot.
fn reach_by_key(
    conn: &GatedConnection<'_>,
    versions: &[&(&FileExtraction, &str)],
    scope: Scope,
) -> Result<()> {
    let bit = scope.bit();
    let files: Vec<&str> = versions.iter().map(|(e, _)| e.file.as_str()).collect();
    let suffix_of: HashMap<&str, String> = versions
        .iter()
        .map(|(e, h)| (e.file.as_str(), format!("@{h}")))
        .collect();
    let module_keys = key_column(conn, scope, "Module", &files)?.unwrap_or_default();
    let file_keys = key_column(conn, scope, "File", &files)?.unwrap_or_default();
    let (modules, file_rows) = (key_list(&module_keys), key_list(&file_keys));
    run(
        conn,
        &format!("MATCH (m:Module) WHERE m.vkey IN [{modules}] SET m.views = m.views | {bit}"),
    )?;
    run(
        conn,
        &format!("MATCH (f:File) WHERE f.vkey IN [{file_rows}] SET f.views = f.views | {bit}"),
    )?;
    // The symbols the extraction names, by key.
    let ids: Vec<&str> = versions
        .iter()
        .flat_map(|(e, _)| e.symbols.iter().map(|s| s.id.as_str()))
        .collect();
    let mut symbol_keys = key_column(conn, scope, "Symbol", &ids)?.unwrap_or_default();
    // The symbols of these versions it does not name: read once for all the files, as
    // rows of them the view does not hold yet, and told from other versions' rows by
    // the key's ending.
    let named: HashSet<&str> = symbol_keys.iter().map(String::as_str).collect();
    let mut by_path: Vec<&(&FileExtraction, &str)> = Vec::new();
    let mut unnamed: Vec<String> = Vec::new();
    for row in conn
        .query(&format!(
            "MATCH (s:Symbol) WHERE s.file IN [{}] AND (s.views & {bit}) = 0 \
             RETURN s.vkey, s.file",
            file_list(&files)
        ))
        .map_err(|e| anyhow!("reading the symbols of the versions other views wrote: {e}"))?
        .filter(|row| row.len() >= 2)
    {
        let (key, file) = (raw_string(&row[0]), raw_string(&row[1]));
        let Some(suffix) = suffix_of.get(file) else {
            continue;
        };
        if !key.ends_with(suffix.as_str()) || named.contains(key) {
            continue;
        }
        if has_control_whitespace(key) {
            if let Some(version) = versions.iter().find(|(e, _)| e.file == file) {
                if !by_path.iter().any(|(e, _)| e.file == file) {
                    by_path.push(version);
                }
            }
        } else {
            unnamed.push(key.to_string());
        }
    }
    drop(named);
    symbol_keys.extend(unnamed);
    for keys in symbol_keys.chunks(KEYS_PER_STATEMENT) {
        let keys = key_list(keys);
        run(
            conn,
            &format!("MATCH (s:Symbol) WHERE s.vkey IN [{keys}] SET s.views = s.views | {bit}"),
        )?;
        run(
            conn,
            &format!(
                "MATCH (s:Symbol)-[r:HAS_STATEMENT]->(st:Statement) WHERE s.vkey IN [{keys}] \
                 SET st.views = st.views | {bit}, r.views = r.views | {bit}"
            ),
        )?;
    }
    run(
        conn,
        &format!(
            "MATCH (m:Module)-[r:CONTAINS]->(s:Symbol) WHERE m.vkey IN [{modules}] \
             SET r.views = r.views | {bit}"
        ),
    )?;
    run(
        conn,
        &format!(
            "MATCH (f:File)-[r:DEFINES]->(s:Symbol) WHERE f.vkey IN [{file_rows}] \
             SET r.views = r.views | {bit}"
        ),
    )?;
    for (e, h) in by_path {
        reach_by_path(conn, e, h, scope)?;
    }
    Ok(())
}

/// [`reach_versions`] for one file, with its rows found by the file's path: for a file
/// or a symbol whose key no literal can spell. Each statement reads the symbol table.
fn reach_by_path(
    conn: &GatedConnection<'_>,
    extraction: &FileExtraction,
    h: &str,
    scope: Scope,
) -> Result<()> {
    let bit = scope.bit();
    let module_is = scope.id_is_for("Module", "m", &extraction.file);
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
    Ok(())
}

/// Pairs per statement in [`adopt_edges`].
const PAIRS_PER_ADOPTION: usize = 2000;

/// Edge tables no view takes from another: each view computes these edges over its whole
/// graph and replaces them all at once (`derive_tested_by_edges`), with a plain `CREATE`
/// per edge.
const KEPT_PER_VIEW: &[&str] = &["TESTED_BY"];

/// `scope` takes as its own every `table` edge of `pairs` that another view wrote between
/// the same two rows, and says which pairs it took, as the stored `(source id, target id)`.
///
/// Call it with the pairs `scope` holds no edge for. Both ends are rows `scope` holds,
/// named by its keys, so the edge another view wrote is the edge this view would write:
/// same table, same two versions. What an edge carries besides its ends stays as the
/// view that wrote it left it.
///
/// An edge is taken only where it is the one edge of the table between the two rows.
/// Where two views each wrote their own (a writer that does not come through here, or a
/// key no literal can spell), taking "the" edge would take both and the view would read
/// the edge twice; it writes its own instead, as on a store where nobody shares.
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
                 WITH a, b, count(r) AS edges WHERE edges = 1 \
                 MATCH (a)-[q:{table}]->(b) WHERE (q.views & {bit}) = 0 \
                 SET q.views = q.views | {bit} RETURN a.id, b.id"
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

/// `scope` stops holding the edges `r` that `matched` names: a `MATCH ... WHERE ...`
/// that binds `r` and does not itself say the view holds it.
///
/// On a store of one view that is a delete. On a store of several, the view's bit comes
/// off each edge, and an edge is deleted when no view is left on it: another view that
/// holds the edge keeps it.
pub(crate) fn drop_edges(conn: &GatedConnection<'_>, matched: &str, scope: Scope) -> Result<()> {
    let held = scope.holds("r");
    if !conn.store().several_views(conn)? {
        return run(conn, &format!("{matched} AND {held} DELETE r"));
    }
    let others = !scope.bit();
    run(
        conn,
        &format!("{matched} AND {held} SET r.views = r.views & {others}"),
    )?;
    run(conn, &format!("{matched} AND r.views = 0 DELETE r"))
}

/// Before `scope` writes an edge of its own between two rows with `MERGE`: the edges `r`
/// that `matched` names (a `MATCH ... WHERE ...`) and that it holds together with
/// another view stop being its own. A `MERGE` matches an edge by its whole `views`, so
/// it would not find such an edge and would write a second one beside it; and a value
/// set on it would change what the other view reads. Nothing to do on a store of one
/// view.
pub(crate) fn part_from_shared_edges(
    conn: &GatedConnection<'_>,
    matched: &str,
    scope: Scope,
) -> Result<()> {
    if !conn.store().several_views(conn)? {
        return Ok(());
    }
    let bit = scope.bit();
    let others = !bit;
    run(
        conn,
        &format!(
            "{matched} AND (r.views & {bit}) <> 0 AND r.views <> {bit} \
             SET r.views = r.views & {others}"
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

/// `scope` takes the rows of `label` with these ids that are in the store under the keys
/// `scope` gives them, whoever wrote them, and says which ids those were. For rows a file version owns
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
                "MATCH (n:{label}) WHERE n.vkey IN [{}] \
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
    /// views but `by` gets a new generation, as after a write of its own. Only a view
    /// the store has registered: a bit no view owns names nobody to tell.
    pub(crate) fn rows_changed_under(
        &self,
        conn: &GatedConnection<'_>,
        witness: &super::store::WriteLock,
        views: i64,
        by: Scope,
    ) -> Result<()> {
        let others = views & !by.bit();
        if others == 0 {
            return Ok(());
        }
        let registered: HashSet<i64> = conn
            .query("MATCH (v:View) RETURN v.number")
            .map_err(|e| anyhow!("reading the graph's views: {e}"))?
            .filter_map(|row| match row.first() {
                Some(kuzu::Value::Int64(number)) => Some(*number),
                _ => None,
            })
            .collect();
        for number in 0..super::scope::MAX_VIEWS {
            if others & (1i64 << number) == 0 || !registered.contains(&i64::from(number)) {
                continue;
            }
            self.bump_ast_generation_conn(conn, witness, Scope::of_view(number)?)?;
        }
        Ok(())
    }
}
