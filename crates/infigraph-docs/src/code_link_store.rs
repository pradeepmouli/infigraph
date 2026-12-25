//! The write side of `CodeLink`/`CodeLinkScan` in the local document store.
//!
//! A document's links are brought up to date as a unit: its `CodeLinkScan` row
//! is deleted, the rows that differ from the stored ones are written
//! ([`crate::row_diff`]), and the scan row is written again LAST. A reader (and the
//! next index run) treats a document without a scan row at the current
//! version as not scanned, so a run that dies halfway leaves a document that
//! is scanned again, never one that looks complete and is not.

use std::sync::Arc;

use anyhow::Result;
use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use infigraph_core::escape_str;
use kuzu::Connection;

use crate::code_links::{CodeLinkRow, CODE_LINKS_VERSION};
use crate::query::DocQuery;
use crate::row_diff::{diff_rows, StoredRow};
use crate::row_write::{copy_rows, delete_rows, literals, set_integers};
use crate::store::DocStore;

pub(crate) const CODE_LINK_DDL: [&str; 2] = [
    "CREATE NODE TABLE IF NOT EXISTS CodeLink(
        id STRING,
        doc_file STRING,
        kind STRING,
        target STRING,
        heading STRING,
        line_start INT64,
        line_end INT64,
        text STRING,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS CodeLinkScan(
        doc_file STRING,
        version INT64,
        PRIMARY KEY(doc_file)
    )",
];

impl StoredRow for CodeLinkRow {
    fn id(&self) -> &str {
        &self.id
    }
    fn same_content(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.target == other.target
            && self.heading == other.heading
            && self.text == other.text
    }
    fn same_position(&self, other: &Self) -> bool {
        (self.line_start, self.line_end) == (other.line_start, other.line_end)
    }
}

/// Deletes the scan rows of the documents in `files` (a list of literals), so
/// that they count as not scanned until their links are written.
pub(crate) fn forget_scans(conn: &Connection<'_>, files: &str) -> Result<()> {
    conn.query(&format!(
        "MATCH (s:CodeLinkScan) WHERE s.doc_file IN [{files}] DELETE s"
    ))
    .map_err(|e| anyhow::anyhow!("delete code link scans: {e}"))?;
    Ok(())
}

/// Deletes every link row and scan row of `doc_ids`. Called by every path that
/// removes a document, so a document's links never outlive it.
pub(crate) fn delete_links(conn: &Connection<'_>, doc_ids: &[&str]) -> Result<()> {
    if doc_ids.is_empty() {
        return Ok(());
    }
    let files = literals(doc_ids.iter().copied());
    forget_scans(conn, &files)?;
    conn.query(&format!(
        "MATCH (l:CodeLink) WHERE l.doc_file IN [{files}] DELETE l"
    ))
    .map_err(|e| anyhow::anyhow!("delete code links: {e}"))?;
    Ok(())
}

fn copy_links(conn: &Connection<'_>, rows: &[&CodeLinkRow]) -> Result<()> {
    let text = |cell: fn(&CodeLinkRow) -> &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(rows.iter().map(|r| cell(r))))
    };
    let number = |cell: fn(&CodeLinkRow) -> usize| -> ArrayRef {
        Arc::new(Int64Array::from_iter_values(
            rows.iter().map(|r| cell(r) as i64),
        ))
    };
    let batch = RecordBatch::try_from_iter([
        ("id", text(|r| &r.id)),
        ("doc_file", text(|r| &r.doc_file)),
        ("kind", text(|r| r.kind.as_str())),
        ("target", text(|r| &r.target)),
        ("heading", text(|r| &r.heading)),
        ("line_start", number(|r| r.line_start)),
        ("line_end", number(|r| r.line_end)),
        ("text", text(|r| &r.text)),
    ])?;
    copy_rows(conn, "CodeLink", &batch)
}

impl DocStore {
    /// Makes `rows` the links of `doc_file` and records that it was scanned
    /// under [`CODE_LINKS_VERSION`]. The caller holds the exclusive docs lock.
    pub fn replace_code_links(&self, doc_file: &str, rows: &[CodeLinkRow]) -> Result<()> {
        let _phase =
            infigraph_core::write_phase::enter(&"docs: replace code links", rows.len() as u64);
        let conn = self.connection()?;
        let (stored, unreadable) = DocQuery::new(&conn).code_links_of(doc_file)?;
        let mut diff = diff_rows(&stored, rows)?;
        // A kind this build does not know is of no text it could compare.
        diff.delete.extend(unreadable.iter().map(String::as_str));

        forget_scans(&conn, &literals([doc_file]))?;
        delete_rows(&conn, "CodeLink", &diff.delete)?;
        copy_links(&conn, &diff.insert)?;
        let moved: Vec<(&str, [usize; 2])> = diff
            .moved
            .iter()
            .map(|r| (r.id.as_str(), [r.line_start, r.line_end]))
            .collect();
        set_integers(&conn, "CodeLink", ["line_start", "line_end"], &moved)?;
        conn.query(&format!(
            "CREATE (:CodeLinkScan {{doc_file: '{}', version: {}}})",
            escape_str(doc_file),
            CODE_LINKS_VERSION
        ))
        .map_err(|e| anyhow::anyhow!("record code link scan: {e}"))?;
        Ok(())
    }
}
