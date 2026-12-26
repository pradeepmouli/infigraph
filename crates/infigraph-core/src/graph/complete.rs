//! Whether a file version is whole.
//!
//! A file version is written by several statements, and a bulk load commits each of its
//! tables on its own, `Module` first. A write that is cut off leaves a `Module` row that
//! names the file's content with some of the version's rows missing, and the next index
//! reads that row, sees the content it has on disk, and leaves the file alone.
//!
//! So a `Module` row says when its version was written to the end: `complete` is false
//! on a new row and set by the write's last transaction ([`mark_complete`]), after the
//! version's rows, the edges restored at them, the folders and the view's generation.
//! A version that does not say so is trusted by nobody. `get_file_hashes` lists it with
//! no content, so the next index extracts the file again, and the writer removes what is
//! there of it first ([`discard_incomplete`]).
//!
//! The same flag covers the files a write leaves short for a while: the edges into the
//! rewritten symbols from files outside the batch are read into memory, die with the
//! delete and are written back at the end. Where those are separate commits, the files
//! that own such edges are marked not whole with the delete ([`mark_incomplete`]) and
//! whole again with the batch, so a write that dies in between has them written again
//! too.
//!
//! Not covered: the calls of the written files are resolved by the caller after the
//! write returns. A process that dies between the two leaves whole versions whose calls
//! into other files were never resolved.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};

use super::gated::GatedConnection;
use super::schema::COMPLETE_SINCE_SCHEMA;
use super::scope::Scope;
use super::store::{GraphStore, WriteLock};
use super::store_util::{escape, raw_string};
use super::view_map;

/// Test hook: while the file this variable names holds the name of a point in a write,
/// the process aborts when a write reaches that point, as a crash there would end it.
/// With ` error` after the name, the write returns an error there instead and the
/// process goes on, as a refused statement would end it.
///
/// The points of a bulk load: `modules` (its first table is loaded), `nodes` (every node
/// table is), `loads` (every table is, and the write's last transaction has not run).
/// The point of a write of one file: `rows` (the version's rows are written, its edges
/// and statements are not).
pub const TEST_CUT_WRITE_ENV: &str = "INFIGRAPH_TEST_CUT_WRITE";

pub(super) fn cut_write_if_asked(point: &str) -> Result<()> {
    let Some(trigger) = std::env::var_os(TEST_CUT_WRITE_ENV) else {
        return Ok(());
    };
    let Ok(asked) = std::fs::read_to_string(&trigger) else {
        return Ok(());
    };
    match asked.trim().strip_prefix(point) {
        Some("") => std::process::abort(),
        Some(" error") => bail!("the write was cut off at `{point}` by {TEST_CUT_WRITE_ENV}"),
        _ => Ok(()),
    }
}

/// Files per statement where a statement names files, and keys per statement where it
/// names rows.
const PER_STATEMENT: usize = 500;

/// A version that does not say it is whole. A row from a writer that set nothing has the
/// column's default, false; a row with no value at all is trusted no more than that.
const NOT_WHOLE: &str = "(m.complete IS NULL OR m.complete = false)";

fn run(conn: &GatedConnection<'_>, cypher: &str) -> Result<()> {
    conn.query(cypher).map_err(|e| anyhow!("{cypher}: {e}"))?;
    Ok(())
}

fn quoted<S: AsRef<str>>(values: &[S]) -> String {
    values
        .iter()
        .map(|v| format!("'{}'", escape(v.as_ref())))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The versions of `files` that `scope` holds are whole. The last statement of a write:
/// whatever cut the write off before it leaves the versions untrusted.
///
/// A path no literal can spell is not found here and stays untrusted, so it is written
/// again by every index: slow for that one file, and never wrong.
pub(super) fn mark_complete<'a>(
    conn: &GatedConnection<'_>,
    files: impl IntoIterator<Item = &'a str>,
    scope: Scope,
) -> Result<()> {
    let files: Vec<&str> = files.into_iter().collect();
    let key = scope.key_col_for("Module");
    let in_view = scope.holds("m");
    for chunk in files.chunks(PER_STATEMENT) {
        let keys = chunk
            .iter()
            .map(|file| scope.key_lit_for("Module", file))
            .collect::<Vec<_>>()
            .join(", ");
        run(
            conn,
            &format!(
                "MATCH (m:Module) WHERE m.{key} IN [{keys}] AND {in_view} \
                 SET m.complete = true"
            ),
        )?;
    }
    Ok(())
}

/// The whole versions of `files` that `scope` holds are short of something until the
/// write that says so ends: see the module's note on edges from outside a batch. Returns
/// the files it marked, which are the ones for that write's last transaction to mark
/// whole again: a version that was not whole before stays out of that list, and stays
/// untrusted.
///
/// Only on a store of one view. On a shared store the write is one transaction, and a
/// row another view holds is not this view's to mark.
pub(super) fn mark_incomplete(
    conn: &GatedConnection<'_>,
    files: &[String],
    scope: Scope,
) -> Result<Vec<String>> {
    let key = scope.key_col_for("Module");
    let in_view = scope.holds("m");
    let mut marked = Vec::new();
    for chunk in files.chunks(PER_STATEMENT) {
        let keys = chunk
            .iter()
            .map(|file| scope.key_lit_for("Module", file))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = conn
            .query(&format!(
                "MATCH (m:Module) WHERE m.{key} IN [{keys}] AND {in_view} AND m.complete = true \
                 SET m.complete = false RETURN m.file"
            ))
            .map_err(|e| anyhow!("marking the files whose edges a write holds: {e}"))?;
        marked.extend(rows.filter_map(|row| row.first().map(|file| raw_string(file).to_string())));
    }
    Ok(marked)
}

/// Which rows are a half-written version's, among the rows of its file.
enum Version {
    /// A keyed graph: the rows whose key ends in the version's hash.
    Ending(String),
    /// A keyed graph, a version with no content hash: its rows are keyed by the view.
    Beginning(String),
    /// A graph keyed by `id`: a file has one version, and the path names its rows.
    Only,
    /// A key this module cannot read: no row but the `Module` and `File` rows goes.
    Unknown,
}

impl Version {
    fn of(keyed: bool, file: &str, module_key: &str) -> Self {
        if !keyed {
            return Version::Only;
        }
        if let Some(hash) = view_map::hash_in_key(file, module_key) {
            return Version::Ending(format!("@{hash}"));
        }
        match module_key.strip_suffix(file) {
            Some(view) if view.starts_with('v') && view.ends_with(':') => {
                Version::Beginning(view.to_string())
            }
            _ => Version::Unknown,
        }
    }

    fn holds(&self, row_key: &str) -> bool {
        match self {
            Version::Ending(ending) => row_key.ends_with(ending.as_str()),
            Version::Beginning(view) => row_key.starts_with(view.as_str()),
            Version::Only => true,
            Version::Unknown => false,
        }
    }
}

/// Delete the rows of `table` with these keys, and every edge at them.
fn delete_by_key(
    conn: &GatedConnection<'_>,
    table: &str,
    key: &str,
    keys: &[String],
) -> Result<()> {
    for chunk in keys.chunks(PER_STATEMENT) {
        // Each key is looked up, not searched for: a list in a `WHERE` reads the table.
        let across_views = format!(
            "UNWIND [{}] AS k MATCH (n:{table}) WHERE n.{key} = k DETACH DELETE n",
            quoted(chunk)
        );
        run(conn, &across_views)?;
    }
    Ok(())
}

/// Remove every version of `files` that was not written to its end, whichever view
/// holds it. Called before a write or a removal touches the files.
///
/// The rows are found by the file's path and the version's place in their keys, never
/// through an edge: a load that was cut off wrote node rows whose edges never came, and
/// the ordinary delete reaches a file's statements through `HAS_STATEMENT`. Every holder
/// loses the rows, with the edges at them. None of the holders trusted the version, so
/// each writes it, or takes the whole one, at its next index; a holder other than
/// `scope` gets a new generation for the rows it lost.
///
/// When nothing is half written, which is nearly always, this is one read of `Module`
/// per 500 files. When something is, it reads `Symbol` once per 500 such files and
/// `Statement` once.
pub(super) fn discard_incomplete(
    store: &GraphStore,
    conn: &GatedConnection<'_>,
    witness: &WriteLock,
    files: &[&str],
    scope: Scope,
) -> Result<()> {
    let keyed = scope.keyed();
    let module_key = scope.key_col_for("Module");
    let mut versions: HashMap<String, Vec<Version>> = HashMap::new();
    let mut module_keys: Vec<String> = Vec::new();
    let mut holders = 0i64;
    for chunk in files.chunks(PER_STATEMENT) {
        let any_view = format!(
            "MATCH (m:Module) WHERE m.file IN [{}] AND {NOT_WHOLE} \
             RETURN m.file, m.{module_key}, m.views",
            quoted(chunk)
        );
        for row in conn
            .query(&any_view)
            .map_err(|e| anyhow!("looking for half-written file versions: {e}"))?
        {
            let (Some(file), Some(key), Some(kuzu::Value::Int64(views))) =
                (row.first(), row.get(1), row.get(2))
            else {
                continue;
            };
            let (file, key) = (raw_string(file), raw_string(key));
            versions
                .entry(file.to_string())
                .or_default()
                .push(Version::of(keyed, file, key));
            module_keys.push(key.to_string());
            holders |= views;
        }
    }
    if module_keys.is_empty() {
        return Ok(());
    }

    let half_files: Vec<&str> = versions.keys().map(String::as_str).collect();
    let symbol_key = scope.key_col_for("Symbol");
    let mut symbol_keys: Vec<String> = Vec::new();
    let mut symbol_ids: HashSet<(String, String)> = HashSet::new();
    for chunk in half_files.chunks(PER_STATEMENT) {
        let any_view = format!(
            "MATCH (s:Symbol) WHERE s.file IN [{}] RETURN s.{symbol_key}, s.file, s.id",
            quoted(chunk)
        );
        for row in conn
            .query(&any_view)
            .map_err(|e| anyhow!("reading the symbols of half-written file versions: {e}"))?
            .filter(|row| row.len() >= 3)
        {
            let (key, file, id) = (
                raw_string(&row[0]),
                raw_string(&row[1]),
                raw_string(&row[2]),
            );
            let Some(of_file) = versions.get(file) else {
                continue;
            };
            if of_file.iter().any(|version| version.holds(key)) {
                symbol_keys.push(key.to_string());
                symbol_ids.insert((file.to_string(), id.to_string()));
            }
        }
    }

    // A statement names its symbol and not its file. Its file is the one its symbol's
    // id starts with, or the one a symbol found above belongs to.
    let file_of: HashMap<&str, &str> = symbol_ids
        .iter()
        .map(|(file, id)| (id.as_str(), file.as_str()))
        .collect();
    let statement_key = scope.key_col_for("Statement");
    let mut statement_keys: Vec<String> = Vec::new();
    let any_view = format!("MATCH (st:Statement) RETURN st.{statement_key}, st.parent_symbol");
    for row in conn
        .query(&any_view)
        .map_err(|e| anyhow!("reading the statements of half-written file versions: {e}"))?
        .filter(|row| row.len() >= 2)
    {
        let (key, parent) = (raw_string(&row[0]), raw_string(&row[1]));
        let file = file_of
            .get(parent)
            .copied()
            .unwrap_or_else(|| view_map::path_of(parent));
        let Some(of_file) = versions.get(file) else {
            continue;
        };
        if of_file.iter().any(|version| version.holds(key)) {
            statement_keys.push(key.to_string());
        }
    }

    delete_by_key(conn, "Statement", statement_key, &statement_keys)?;
    delete_by_key(conn, "Symbol", symbol_key, &symbol_keys)?;
    // A file's `File` row has the key its `Module` row has: both are the path's.
    delete_by_key(conn, "File", scope.key_col_for("File"), &module_keys)?;
    // `Module` last: until it goes, the version is still found as half written.
    delete_by_key(conn, "Module", module_key, &module_keys)?;

    if holders & !scope.bit() != 0 {
        // Another view's map still names the versions that went.
        store.forget_key_maps();
        store.rows_changed_under(conn, witness, holders, scope)?;
    }
    Ok(())
}

/// The graph's schema stamp: `None` for a graph that has none (a new one, or one from
/// before the stamp). A stamp that cannot be read is an error, not "none".
fn schema_stamp(conn: &GatedConnection<'_>) -> Result<Option<i64>> {
    let row = conn
        .query("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version")
        .map_err(|e| anyhow!("reading the graph's schema stamp: {e}"))?
        .next();
    match row.as_ref().and_then(|row| row.first()) {
        None | Some(kuzu::Value::Null(_)) => Ok(None),
        Some(kuzu::Value::Int64(stamp)) => Ok(Some(*stamp)),
        Some(other) => bail!("the graph's schema stamp came back as {other:?}"),
    }
}

/// Trust every version the graph held before `Module.complete`: they are what it trusted
/// until now. Run by a writer's open, after the column is there and before the stamp.
///
/// Only for a graph stamped below the schema that brought the column, or not stamped at
/// all. A graph this build stamped keeps its untrusted versions untrusted, and a stamp
/// that cannot be read fails the open: guessing "old" would trust every half.
pub(super) fn trust_versions_from_before(conn: &GatedConnection<'_>) -> Result<()> {
    if schema_stamp(conn)?.is_some_and(|stamp| stamp >= COMPLETE_SINCE_SCHEMA) {
        return Ok(());
    }
    run(conn, "MATCH (m:Module) SET m.complete = true")
}
