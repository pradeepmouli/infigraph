//! Whether a file version is whole.
//!
//! A file version is written by several statements, and a bulk load commits each of its
//! tables on its own, `Module` first. A write that is cut off leaves a `Module` row that
//! names the file's content with some of the version's rows missing, and the next index
//! reads that row, sees the content it has on disk, and leaves the file alone.

/// Test hook: while the file this variable names holds the name of a point in the bulk
/// load (`modules`: the first table is loaded; `nodes`: every node table is; `loads`:
/// every table is, and the write's last transaction has not run), the process aborts
/// when the load reaches that point, as a crash there would end it.
pub const TEST_DIE_IN_BULK_LOAD_ENV: &str = "INFIGRAPH_TEST_DIE_IN_BULK_LOAD";

pub(super) fn die_in_bulk_load_if_asked(point: &str) {
    let Some(trigger) = std::env::var_os(TEST_DIE_IN_BULK_LOAD_ENV) else {
        return;
    };
    if std::fs::read_to_string(&trigger).is_ok_and(|asked| asked.trim() == point) {
        std::process::abort();
    }
}

use anyhow::{anyhow, Result};

use super::gated::GatedConnection;
use super::schema::COMPLETE_SINCE_SCHEMA;
use super::scope::Scope;
use super::store::{GraphStore, WriteLock};
use super::store_util::{escape, raw_string};
use super::view_map;

/// Files per statement in [`mark_complete`] and [`discard_incomplete`].
const FILES_PER_STATEMENT: usize = 500;

fn run(conn: &GatedConnection<'_>, cypher: &str) -> Result<()> {
    conn.query(cypher).map_err(|e| anyhow!("{cypher}: {e}"))?;
    Ok(())
}

/// The versions of `files` that `scope` has just written are whole. The last statement
/// of a write: whatever cut the write off before it leaves the versions untrusted.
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
    for chunk in files.chunks(FILES_PER_STATEMENT) {
        let keys = chunk
            .iter()
            .map(|file| scope.key_lit_for("Module", file))
            .collect::<Vec<_>>()
            .join(", ");
        run(
            conn,
            &format!(
                "MATCH (m:Module) WHERE m.{key} IN [{keys}] AND {in_view} SET m.complete = true"
            ),
        )?;
    }
    Ok(())
}

/// Remove every version of `files` that was not written to its end, whichever view
/// holds it. Called before a write or a removal touches the files.
///
/// The rows are found by the file's path and the version's place in their keys, never
/// through an edge: a load that was cut off wrote node rows whose edges never came, and
/// the ordinary delete reaches a file's statements through `HAS_STATEMENT`. Every holder
/// loses the rows. None of them trusted the version (`get_file_hashes` gives no content
/// for it), so each writes it, or takes the whole one, at its next index; a holder other
/// than `scope` gets a new generation for the rows it lost.
pub(super) fn discard_incomplete(
    store: &GraphStore,
    conn: &GatedConnection<'_>,
    witness: &WriteLock,
    files: &[&str],
    scope: Scope,
) -> Result<()> {
    let keyed = scope.keyed();
    let key = scope.key_col_for("Module");
    let mut halves: Vec<(String, String, i64)> = Vec::new();
    for chunk in files.chunks(FILES_PER_STATEMENT) {
        let list = chunk
            .iter()
            .map(|file| format!("'{}'", escape(file)))
            .collect::<Vec<_>>()
            .join(", ");
        let any_view = format!(
            "MATCH (m:Module) WHERE m.file IN [{list}] AND m.complete = false \
             RETURN m.file, m.{key}, m.views"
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
            halves.push((
                raw_string(file).to_string(),
                raw_string(key).to_string(),
                *views,
            ));
        }
    }
    if halves.is_empty() {
        return Ok(());
    }
    let mut holders = 0i64;
    for (file, key_of_module, views) in &halves {
        holders |= views;
        let path = escape(file);
        // On a keyed graph a version's rows end in its hash; where `id` is the key the
        // file has one version, and the path alone names its rows.
        let version = keyed
            .then(|| view_map::hash_in_key(file, key_of_module))
            .flatten()
            .map(|h| format!("@{}", escape(h)));
        let of_version = |row: &str| match &version {
            Some(ending) => format!(" AND {row}.vkey ENDS WITH '{ending}'"),
            None => String::new(),
        };
        let key_lit = escape(key_of_module);
        for statement in [
            format!(
                "MATCH (st:Statement) WHERE st.parent_symbol STARTS WITH '{path}::'{} \
                 DETACH DELETE st",
                of_version("st")
            ),
            format!(
                "MATCH (s:Symbol) WHERE s.file = '{path}'{} DETACH DELETE s",
                of_version("s")
            ),
            format!("MATCH (f:File) WHERE f.{key} = '{key_lit}' DETACH DELETE f"),
            format!("MATCH (m:Module) WHERE m.{key} = '{key_lit}' DETACH DELETE m"),
        ] {
            run(conn, &statement)?;
        }
    }
    if holders & !scope.bit() != 0 {
        // Another view's map still names the versions that went.
        store.forget_key_maps();
        store.rows_changed_under(conn, witness, holders, scope)?;
    }
    Ok(())
}

/// Count every version the graph held before `Module.complete` as whole: they are what
/// the graph trusted until now. Run by a writer's open, before it stamps the graph.
pub(super) fn count_held_versions_whole(conn: &GatedConnection<'_>) -> Result<()> {
    if !from_before_the_flag(conn) {
        return Ok(());
    }
    run(conn, "MATCH (m:Module) SET m.complete = true")
}

/// Whether the graph's stamp is from a schema whose `Module` rows did not say whether
/// they are whole, or it has no stamp at all.
pub(super) fn from_before_the_flag(conn: &GatedConnection<'_>) -> bool {
    super::views::graph_meta_number(conn, "schema_version")
        .is_none_or(|v| v < COMPLETE_SINCE_SCHEMA)
}
