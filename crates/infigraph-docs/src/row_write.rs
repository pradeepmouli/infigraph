//! The statements that write a [`RowDiff`](crate::row_diff::RowDiff) to a
//! table of the local document store.

use anyhow::{Context, Result};
use arrow::record_batch::RecordBatch;
use infigraph_core::escape_str;
use kuzu::Connection;
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;

/// Rows one statement names, to keep its text and its plan small.
const ROWS_PER_STATEMENT: usize = 500;

/// `ids` as the inside of a Cypher list.
pub(crate) fn literals<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    ids.into_iter()
        .map(|id| format!("'{}'", escape_str(id)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Deletes the rows of `table` with these ids, and their edges.
pub(crate) fn delete_rows(conn: &Connection<'_>, table: &str, ids: &[&str]) -> Result<()> {
    for ids in ids.chunks(ROWS_PER_STATEMENT) {
        conn.query(&format!(
            "MATCH (n:{table}) WHERE n.id IN [{}] DETACH DELETE n",
            literals(ids.iter().copied())
        ))
        .map_err(|e| anyhow::anyhow!("delete {table} rows: {e}"))?;
    }
    Ok(())
}

/// Sets the integer `columns` of the rows of `table` in place, which leaves
/// nothing behind in the file (`tests/docs_store_growth.rs`). Not for strings:
/// a string that is set leaves the old one.
pub(crate) fn set_integers<const N: usize>(
    conn: &Connection<'_>,
    table: &str,
    columns: [&str; N],
    rows: &[(&str, [usize; N])],
) -> Result<()> {
    let assignments = columns.map(|c| format!("n.{c} = r.{c}")).join(", ");
    for rows in rows.chunks(ROWS_PER_STATEMENT) {
        let rows: Vec<String> = rows
            .iter()
            .map(|(id, values)| {
                let values: String = columns
                    .iter()
                    .zip(values)
                    .map(|(column, value)| format!(", {column}: {value}"))
                    .collect();
                format!("{{id: '{}'{values}}}", escape_str(id))
            })
            .collect();
        conn.query(&format!(
            "UNWIND [{}] AS r MATCH (n:{table}) WHERE n.id = r.id SET {assignments}",
            rows.join(", ")
        ))
        .map_err(|e| anyhow::anyhow!("move {table} rows: {e}"))?;
    }
    Ok(())
}

/// Copies `rows` into `table`. No id may be stored already or be there twice:
/// a copy that fails part way can corrupt the store.
pub(crate) fn copy_rows(conn: &Connection<'_>, table: &str, rows: &RecordBatch) -> Result<()> {
    if rows.num_rows() == 0 {
        return Ok(());
    }
    let dir = tempfile::tempdir().context("create temp dir")?;
    let path = dir.path().join(format!("{table}.parquet"));
    let mut writer = ArrowWriter::try_new(
        std::fs::File::create(&path)?,
        rows.schema(),
        Some(WriterProperties::builder().build()),
    )?;
    writer.write(rows)?;
    writer.close()?;
    conn.query(&format!(
        "COPY {table} FROM '{}'",
        path.to_string_lossy().replace('\\', "/")
    ))
    .map_err(|e| anyhow::anyhow!("COPY {table}: {e}"))?;
    Ok(())
}
