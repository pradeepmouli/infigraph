//! The write side of `Document`, `Chunk` and `HAS_CHUNK` in the local
//! document store.
//!
//! lbug does not reclaim a deleted row while the rows stored beside it are
//! live, so a changed document is compared with what the store holds and only
//! the difference is written. Its `Document` row stays: deleting it would take
//! the edges of unchanged chunks and the links into it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use arrow::array::{ArrayRef, Int64Array, StringArray};
use arrow::record_batch::RecordBatch;
use infigraph_core::escape_str;
use infigraph_core::graph::rows::Rows;
use kuzu::Connection;

use crate::chunk::Chunk;
use crate::extract::ExtractedDoc;
use crate::row_diff::{diff_rows, StoredRow};
use crate::row_write::{copy_rows, delete_rows, literals, set_integers};
use crate::store::DocStore;

/// What tells whether a stored chunk is the one in the document now.
struct ChunkRow {
    id: String,
    /// Of the chunk's text; from an older build, of its whole document, which
    /// matches no chunk and so has the row written once more.
    content_hash: String,
    heading: String,
    page: usize,
    /// `idx`, `start_offset`, `end_offset`.
    position: [usize; 3],
}

impl ChunkRow {
    fn of(chunk: &Chunk) -> Self {
        Self {
            id: chunk.id.clone(),
            content_hash: chunk.content_hash.clone(),
            heading: chunk.heading.clone().unwrap_or_default(),
            page: chunk.page.unwrap_or(0),
            position: [chunk.index, chunk.start_offset, chunk.end_offset],
        }
    }
}

impl StoredRow for ChunkRow {
    fn id(&self) -> &str {
        &self.id
    }
    fn same_content(&self, other: &Self) -> bool {
        self.content_hash == other.content_hash
            && self.heading == other.heading
            && self.page == other.page
    }
    fn same_position(&self, other: &Self) -> bool {
        self.position == other.position
    }
}

/// The strings of a `Document` row that an edit seldom changes.
#[derive(PartialEq, Eq)]
struct DocumentText {
    title: String,
    file: String,
    format: String,
}

/// The rows of `cypher`, each cell as text (NULL as the empty string).
fn read(conn: &Connection<'_>, cypher: &str) -> Result<Vec<Vec<String>>> {
    Ok(conn
        .query(cypher)
        .map(Rows::from)
        .map_err(|e| anyhow::anyhow!("read stored documents: {e}"))?
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect())
}

fn stored_chunks(conn: &Connection<'_>, files: &str) -> Result<Vec<ChunkRow>> {
    read(
        conn,
        &format!(
            "MATCH (c:Chunk) WHERE c.doc_file IN [{files}] RETURN c.id, c.content_hash, \
             c.heading, c.page, c.idx, c.start_offset, c.end_offset"
        ),
    )?
    .into_iter()
    .map(|row| {
        let number = |cell: usize| row[cell].parse::<usize>().unwrap_or(0);
        Ok(ChunkRow {
            page: number(3),
            position: [number(4), number(5), number(6)],
            id: row[0].clone(),
            content_hash: row[1].clone(),
            heading: row[2].clone(),
        })
    })
    .collect()
}

fn stored_documents(conn: &Connection<'_>, files: &str) -> Result<HashMap<String, DocumentText>> {
    Ok(read(
        conn,
        &format!(
            "MATCH (d:Document) WHERE d.id IN [{files}] RETURN d.id, d.title, d.file, d.format"
        ),
    )?
    .into_iter()
    .filter_map(|row| {
        let [id, title, file, format]: [String; 4] = row.try_into().ok()?;
        Some((
            id,
            DocumentText {
                title,
                file,
                format,
            },
        ))
    })
    .collect())
}

fn text<'a, T: ?Sized>(rows: &[&'a T], cell: impl Fn(&'a T) -> &'a str) -> ArrayRef {
    Arc::new(StringArray::from_iter_values(rows.iter().map(|r| cell(r))))
}

fn number<T: ?Sized>(rows: &[&T], cell: impl Fn(&T) -> usize) -> ArrayRef {
    Arc::new(Int64Array::from_iter_values(
        rows.iter().map(|r| cell(r) as i64),
    ))
}

fn copy_chunks(conn: &Connection<'_>, chunks: &[&Chunk]) -> Result<()> {
    let headings: StringArray = chunks.iter().map(|c| c.heading.as_deref()).collect();
    let rows = RecordBatch::try_from_iter_with_nullable([
        ("id", text(chunks, |c| &c.id), false),
        ("doc_file", text(chunks, |c| &c.doc_file), false),
        ("idx", number(chunks, |c| c.index), false),
        ("heading", Arc::new(headings) as ArrayRef, true),
        ("text", text(chunks, |c| &c.text), false),
        ("start_offset", number(chunks, |c| c.start_offset), false),
        ("end_offset", number(chunks, |c| c.end_offset), false),
        ("page", number(chunks, |c| c.page.unwrap_or(0)), false),
        ("content_hash", text(chunks, |c| &c.content_hash), false),
    ])?;
    copy_rows(conn, "Chunk", &rows)
}

fn copy_documents(
    conn: &Connection<'_>,
    docs: &[&ExtractedDoc],
    chunk_counts: &HashMap<&str, usize>,
) -> Result<()> {
    let count = |d: &ExtractedDoc| chunk_counts.get(d.file.as_str()).copied().unwrap_or(0);
    let titles: StringArray = docs.iter().map(|d| d.title.as_deref()).collect();
    let rows = RecordBatch::try_from_iter_with_nullable([
        ("id", text(docs, |d| &d.file), false),
        ("title", Arc::new(titles) as ArrayRef, true),
        ("file", text(docs, |d| &d.file), false),
        ("format", text(docs, |d| d.format.as_str()), false),
        ("content_hash", text(docs, |d| &d.content_hash), false),
        (
            "page_count",
            number(docs, |d| d.page_count.unwrap_or(0)),
            false,
        ),
        ("chunk_count", number(docs, count), false),
    ])?;
    copy_rows(conn, "Document", &rows)
}

/// Brings a stored `Document` row up to date. Its hash is what makes the next
/// run pass the document over, so this comes after its chunks and edges.
fn update_document(
    conn: &Connection<'_>,
    doc: &ExtractedDoc,
    chunk_count: usize,
    held: &DocumentText,
) -> Result<()> {
    let id = escape_str(&doc.file);
    let mut set = format!(
        "d.content_hash = '{}', d.page_count = {}, d.chunk_count = {chunk_count}",
        escape_str(&doc.content_hash),
        doc.page_count.unwrap_or(0),
    );
    if held.title != doc.title.as_deref().unwrap_or_default() {
        match &doc.title {
            Some(title) => set.push_str(&format!(", d.title = '{}'", escape_str(title))),
            None => set.push_str(", d.title = NULL"),
        }
    }
    if held.file != doc.file {
        set.push_str(&format!(", d.file = '{id}'"));
    }
    if held.format != doc.format.as_str() {
        set.push_str(&format!(", d.format = '{}'", doc.format.as_str()));
    }
    conn.query(&format!("MATCH (d:Document) WHERE d.id = '{id}' SET {set}"))
        .map_err(|e| anyhow::anyhow!("update Document: {e}"))?;
    Ok(())
}

impl DocStore {
    /// Makes `docs` and their `chunks` what the store holds for those files.
    /// The caller records their code links after this; until it has, they
    /// count as not scanned.
    pub fn upsert_all_parquet(&self, docs: &[&ExtractedDoc], chunks: &[&Chunk]) -> Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        let conn = self.connection()?;
        let files = literals(docs.iter().map(|d| d.file.as_str()));

        let fresh: Vec<ChunkRow> = chunks.iter().map(|c| ChunkRow::of(c)).collect();
        let stored = stored_chunks(&conn, &files)?;
        let held_docs = stored_documents(&conn, &files)?;
        let diff = diff_rows(&stored, &fresh)?;

        crate::code_link_store::forget_scans(&conn, &files)?;
        // The links out of a document are of its text, and whoever finds none
        // in the new text deletes none.
        conn.query(&format!(
            "MATCH (d:Document)-[r:LINKS_TO]->() WHERE d.id IN [{files}] DELETE r"
        ))
        .map_err(|e| anyhow::anyhow!("delete old links: {e}"))?;

        delete_rows(&conn, "Chunk", &diff.delete)?;
        let inserted: HashSet<&str> = diff.insert.iter().map(|row| row.id()).collect();
        let new_chunks: Vec<&Chunk> = chunks
            .iter()
            .copied()
            .filter(|c| inserted.contains(c.id.as_str()))
            .collect();
        copy_chunks(&conn, &new_chunks)?;
        let moved: Vec<(&str, [usize; 3])> =
            diff.moved.iter().map(|r| (r.id(), r.position)).collect();
        set_integers(
            &conn,
            "Chunk",
            ["idx", "start_offset", "end_offset"],
            &moved,
        )?;

        let mut chunk_counts: HashMap<&str, usize> = HashMap::new();
        for chunk in chunks {
            *chunk_counts.entry(chunk.doc_file.as_str()).or_default() += 1;
        }
        let new_docs: Vec<&ExtractedDoc> = docs
            .iter()
            .copied()
            .filter(|d| !held_docs.contains_key(&d.file))
            .collect();
        copy_documents(&conn, &new_docs, &chunk_counts)?;

        // Read, not derived from the diff: a run that died after the chunks
        // left some without an edge.
        let linked: HashSet<String> = read(
            &conn,
            &format!(
                "MATCH (d:Document)-[:HAS_CHUNK]->(c:Chunk) WHERE d.id IN [{files}] RETURN c.id"
            ),
        )?
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .collect();
        let unlinked: Vec<&Chunk> = chunks
            .iter()
            .copied()
            .filter(|c| !linked.contains(&c.id))
            .collect();
        let edges = RecordBatch::try_from_iter([
            ("from", text(&unlinked, |c| &c.doc_file)),
            ("to", text(&unlinked, |c| &c.id)),
        ])?;
        copy_rows(&conn, "HAS_CHUNK", &edges)?;

        for doc in docs {
            if let Some(held) = held_docs.get(&doc.file) {
                let count = chunk_counts.get(doc.file.as_str()).copied().unwrap_or(0);
                update_document(&conn, doc, count, held)?;
            }
        }
        Ok(())
    }
}
