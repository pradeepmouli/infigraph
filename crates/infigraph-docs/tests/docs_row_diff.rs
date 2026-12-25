//! A document edit writes only the rows that changed, and the store still
//! reads as one that indexed the final text from scratch.

use std::collections::BTreeSet;
use std::path::Path;

use infigraph_docs::chunk::{chunk_document, Chunk, ChunkStrategy};
use infigraph_docs::code_links::{LinkKind, CODE_LINKS_VERSION};
use infigraph_docs::extract::{DocFormat, ExtractedDoc};
use infigraph_docs::store::DocStore;
use infigraph_docs::DocIndex;

const OTHER: &str = "# Other\n\nSee [the guide](guide.md).\n\n## `src/b.py::h`\n\nWhy h.\n";

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn index(root: &Path) {
    let mut idx = DocIndex::open(root).unwrap();
    idx.set_skip_file_embeddings(true);
    idx.init().unwrap();
    idx.index().unwrap();
}

fn open(root: &Path) -> DocStore {
    DocStore::open(&root.join(".infigraph/docs.kuzu")).unwrap()
}

/// Every row `cypher` returns, as text and in order, duplicates kept.
fn dump(store: &DocStore, cypher: &str) -> Vec<String> {
    let conn = store.connection().unwrap();
    let mut rows: Vec<String> = conn
        .query(cypher)
        .unwrap_or_else(|e| panic!("{cypher}: {e}"))
        .map(|row| {
            let cells: Vec<String> = row.unwrap().iter().map(|v| format!("{v:?}")).collect();
            cells.join(" | ")
        })
        .collect();
    rows.sort();
    rows
}

/// All a reader can see of the documents.
fn contents(root: &Path) -> Vec<(&'static str, Vec<String>)> {
    let store = open(root);
    [
        (
            "Document",
            "MATCH (d:Document) RETURN d.id, d.title, d.file, d.format, d.content_hash, \
             d.page_count, d.chunk_count",
        ),
        (
            "Chunk",
            "MATCH (c:Chunk) RETURN c.id, c.doc_file, c.idx, c.heading, c.text, \
             c.start_offset, c.end_offset, c.page, c.content_hash",
        ),
        (
            "HAS_CHUNK",
            "MATCH (d:Document)-[:HAS_CHUNK]->(c:Chunk) RETURN d.id, c.id",
        ),
        (
            "LINKS_TO",
            "MATCH (a:Document)-[r:LINKS_TO]->(b:Document) RETURN a.id, b.id, r.url",
        ),
        (
            "CodeLink",
            "MATCH (l:CodeLink) RETURN l.id, l.doc_file, l.kind, l.target, l.heading, \
             l.line_start, l.line_end, l.text",
        ),
        (
            "CodeLinkScan",
            "MATCH (s:CodeLinkScan) RETURN s.doc_file, s.version",
        ),
    ]
    .into_iter()
    .map(|(table, cypher)| (table, dump(&store, cypher)))
    .collect()
}

/// Indexes `versions` of a guide one after the other, and holds the store to
/// what one index of the last version writes.
fn assert_reads_as_fresh(versions: &[&str]) {
    let edited = tempfile::tempdir().unwrap();
    write(edited.path(), "docs/other.md", OTHER);
    for text in versions {
        write(edited.path(), "docs/guide.md", text);
        index(edited.path());
    }

    let fresh = tempfile::tempdir().unwrap();
    write(fresh.path(), "docs/other.md", OTHER);
    write(fresh.path(), "docs/guide.md", versions.last().unwrap());
    index(fresh.path());

    for (got, want) in contents(edited.path())
        .into_iter()
        .zip(contents(fresh.path()))
    {
        assert_eq!(got, want);
    }
}

const GUIDE: &str = "# Guide\n\nSee [other](other.md).\n\n## `src/a.py::f`\n\nWhy f, see `Engine.parse`.\n\n### body\n\nInside f, `Engine.run`.\n\n## `src/a.py::g`\n\nWhy g, see `Engine.parse`.\n\n### body\n\nInside g.\n";

#[test]
fn an_edited_entry() {
    assert_reads_as_fresh(&[GUIDE, &GUIDE.replace("Why f,", "Why f indeed,")]);
}

#[test]
fn an_entry_inserted_above_others() {
    let inserted = GUIDE.replace(
        "## `src/a.py::g`",
        "## `src/a.py::new`\n\nWhy new, see `Engine.stop`.\n\n## `src/a.py::g`",
    );
    assert_reads_as_fresh(&[GUIDE, &inserted]);
}

#[test]
fn an_entry_removed_and_put_back() {
    let removed = GUIDE.replace("### body\n\nInside f, `Engine.run`.\n\n", "");
    assert_reads_as_fresh(&[GUIDE, &removed]);
    assert_reads_as_fresh(&[GUIDE, &removed, GUIDE]);
}

#[test]
fn a_renamed_title() {
    assert_reads_as_fresh(&[GUIDE, &GUIDE.replace("# Guide", "# The guide")]);
}

#[test]
fn a_document_that_loses_and_gains_its_headings() {
    let plain = "First paragraph.\n\nSecond paragraph.\n";
    assert_reads_as_fresh(&[GUIDE, plain]);
    assert_reads_as_fresh(&[plain, "First, changed.\n\nSecond paragraph.\n"]);
    assert_reads_as_fresh(&[plain, GUIDE]);
}

/// The links out of a document are of its text: the last one goes with it.
#[test]
fn a_document_that_loses_its_only_link() {
    assert_reads_as_fresh(&[GUIDE, &GUIDE.replace("[other](other.md)", "other")]);
}

/// Everything whose id has to be made distinct, before and after an edit.
#[test]
fn repeated_headings_split_sections_and_quotes() {
    let long = "word ".repeat(1_200);
    let text = format!(
        "Before any heading, `Engine.a`.\n\n# It's \"quoted\" \\ here\n\n## body\n\n{long}\n\n\
         ## body\n\n{long}\n\n## body\n\nShort `Engine.a` and `Engine.a`.\n\n\
         ## `src/a.py::f`\n\nOne.\n\n## `src/a.py::f`\n\nTwo.\n\n# Other\n\n## body\n\nSee `Engine.a`.\n\n\
         ## `src/x.py::odd key`\n\n~~~\n## `src/a.py::fenced`\n~~~\n\n```\nnever closed\n"
    );
    assert_reads_as_fresh(&[&text]);
    let edited = text
        .replace("One.", "One, two.")
        .replace("Short", "Still short");
    assert_reads_as_fresh(&[&text, &edited]);
    assert_reads_as_fresh(&[&edited, &format!("New first line.\n\n{text}")]);
}

fn document(file: &str, text: &str, version: usize) -> (ExtractedDoc, Vec<Chunk>) {
    let doc = ExtractedDoc {
        file: file.to_string(),
        title: None,
        content_hash: format!("hash-{version}"),
        format: DocFormat::Markdown,
        text: text.to_string(),
        page_count: None,
    };
    let chunks = chunk_document(&doc, file, ChunkStrategy::HeadingBounded);
    (doc, chunks)
}

fn upsert(store: &DocStore, (doc, chunks): &(ExtractedDoc, Vec<Chunk>)) -> anyhow::Result<()> {
    store.upsert_all_parquet(&[doc], &chunks.iter().collect::<Vec<_>>())
}

/// The internal ids of a document's chunks: a row that was deleted and copied
/// back has another one.
fn stored_at(store: &DocStore) -> BTreeSet<String> {
    dump(store, "MATCH (c:Chunk) RETURN c.id, id(c)")
        .into_iter()
        .collect()
}

#[test]
fn a_row_that_did_not_change_is_not_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    upsert(&store, &document("g.md", GUIDE, 1)).unwrap();
    let before = stored_at(&store);

    let edited = GUIDE.replace("Why f,", "Why f indeed,");
    upsert(&store, &document("g.md", &edited, 2)).unwrap();

    let kept = before.intersection(&stored_at(&store)).count();
    assert_eq!(kept, before.len() - 1, "only the edited section is new");
}

/// What a store from before heading ids holds: positional ids, and the
/// document's hash on every chunk.
#[test]
fn a_store_with_positional_ids_is_converted_file_by_file() {
    let dir = tempfile::tempdir().unwrap();
    let (doc, chunks) = document("g.md", GUIDE, 1);
    let old: Vec<Chunk> = chunks
        .iter()
        .map(|c| Chunk {
            id: format!("g.md::chunk_{}", c.index),
            content_hash: doc.content_hash.clone(),
            ..c.clone()
        })
        .collect();
    let store = open(dir.path());
    upsert(&store, &(doc, old)).unwrap();

    upsert(&store, &document("g.md", GUIDE, 2)).unwrap();

    let want: BTreeSet<String> = chunks.iter().map(|c| c.id.clone()).collect();
    let got: BTreeSet<String> = store.get_chunk_ids().unwrap().into_iter().collect();
    assert_eq!(got, want);
    let edges = dump(
        &store,
        "MATCH (d:Document)-[:HAS_CHUNK]->(c:Chunk) RETURN d.id, c.id",
    );
    assert_eq!(edges.len(), chunks.len());
}

/// A failed copy over rows not yet folded can corrupt the store, so two rows
/// with one id must be found before the first write.
#[test]
fn two_chunks_with_one_id_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    upsert(&store, &document("g.md", GUIDE, 1)).unwrap();
    let before = stored_at(&store);

    let (doc, mut chunks) = document("g.md", GUIDE, 2);
    chunks[1].id = chunks[0].id.clone();
    let refused = upsert(&store, &(doc, chunks)).unwrap_err().to_string();

    assert!(refused.contains("chunk_"), "{refused}");
    assert_eq!(stored_at(&store), before);
    assert_eq!(store.get_doc_hashes().unwrap()["g.md"], "hash-1");
}

/// A run that dies between the chunks and the links must leave the document
/// to be scanned again, though its links are still there.
#[test]
fn a_document_whose_links_were_not_yet_written_counts_as_unscanned() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "docs/g.md", GUIDE);
    index(dir.path());
    let store = open(dir.path());
    assert_eq!(
        store_scan(&store),
        [format!(
            "String(\"docs/g.md\") | Int64({CODE_LINKS_VERSION})"
        )]
    );

    upsert(&store, &document("docs/g.md", GUIDE, 2)).unwrap();

    assert_eq!(store_scan(&store), Vec::<String>::new());
}

fn store_scan(store: &DocStore) -> Vec<String> {
    dump(store, "MATCH (s:CodeLinkScan) RETURN s.doc_file, s.version")
}

/// An edge missing after a run that died is put back by the next write of
/// the document, though its chunk is as stored.
#[test]
fn a_chunk_that_lost_its_edge_gets_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    upsert(&store, &document("g.md", GUIDE, 1)).unwrap();
    let edges = "MATCH (d:Document)-[:HAS_CHUNK]->(c:Chunk) RETURN d.id, c.id";
    let before = dump(&store, edges);
    store
        .connection()
        .unwrap()
        .query("MATCH (:Document)-[r:HAS_CHUNK]->(c:Chunk) WHERE c.idx < 3 DELETE r")
        .unwrap();
    assert_ne!(dump(&store, edges), before);

    upsert(&store, &document("g.md", GUIDE, 2)).unwrap();

    assert_eq!(dump(&store, edges), before);
}

#[test]
fn a_document_linked_to_its_source_twice_has_one_edge() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    store.upsert_source("s", "confluence", "", "K").unwrap();
    for version in 1..=2 {
        upsert(&store, &document("g.md", GUIDE, version)).unwrap();
        store.link_doc_to_source("g.md", "s").unwrap();
    }
    assert_eq!(store.get_docs_by_source("s").unwrap(), ["g.md"]);
}

#[test]
fn links_are_found_where_the_edit_moved_them() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "docs/g.md", GUIDE);
    index(dir.path());
    write(dir.path(), "docs/g.md", &format!("New line.\n\n{GUIDE}"));
    index(dir.path());

    let mut idx = DocIndex::open(dir.path()).unwrap();
    idx.init().unwrap();
    let g = idx
        .store()
        .unwrap()
        .code_links_for(LinkKind::Documents, &["src/a.py::g".to_string()])
        .unwrap();
    let line = GUIDE.lines().position(|l| l == "## `src/a.py::g`").unwrap() + 1;
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].line_start, line + 2);
}
