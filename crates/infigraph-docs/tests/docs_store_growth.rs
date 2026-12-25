//! A document edit must not leave the store larger by the document it edited.
//!
//! lbug does not reclaim a deleted row while the rows stored beside it are
//! still live, so deleting and copying back every row of a changed document
//! grows `docs.kuzu` by that document each time. It only shows with several
//! documents in the store: with one, deleting every row reclaims the space.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use infigraph_docs::store::DocStore;
use infigraph_docs::DocIndex;

const ENTRIES: usize = 400;
const EDITS: usize = 10;

/// A glossary of `ENTRIES` entries, each with a mention, plus `extra` entries
/// after the first and `edited` words on the first entry's line.
fn glossary(extra: usize, edited: usize) -> String {
    let mut text = String::from("# Glossary\n");
    let mut entry = |name: &str, more: &str| {
        write!(
            text,
            "\n### `src/app.py::{name}`\n\nWhy {name} is here, see `Engine.{name}`.{more}\n"
        )
        .unwrap();
    };
    entry("first", &" word".repeat(edited));
    for n in 0..extra {
        entry(&format!("extra_{n}"), "");
    }
    for n in 0..ENTRIES {
        entry(&format!("symbol_{n}"), "");
    }
    text
}

fn write_doc(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A project with the glossary and five smaller documents, indexed once.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_doc(dir.path(), "docs/glossary.md", &glossary(0, 0));
    for n in 0..5 {
        let mut text = format!("# Guide {n}\n");
        for section in 0..60 {
            write!(
                text,
                "\n## Part {section}\n\nGuide {n} on `Guide{n}.part_{section}`.\n"
            )
            .unwrap();
        }
        write_doc(dir.path(), &format!("docs/guide_{n}.md"), &text);
    }
    index(dir.path());
    dir
}

/// One index run in its own store handle, closed after, as the watcher does.
fn index(root: &Path) {
    let mut idx = DocIndex::open(root).unwrap();
    idx.set_skip_file_embeddings(true);
    idx.init().unwrap();
    idx.index().unwrap();
}

fn store_path(root: &Path) -> PathBuf {
    root.join(".infigraph/docs.kuzu")
}

fn number(store: &DocStore, cypher: &str) -> u64 {
    let conn = store.connection().unwrap();
    let mut rows = conn
        .query(cypher)
        .unwrap_or_else(|e| panic!("{cypher}: {e}"));
    let row = rows.next().unwrap().unwrap();
    row[0].to_string().parse().unwrap()
}

#[derive(Debug, Clone, Copy)]
struct Rows {
    live: u64,
    stored: u64,
}

fn rows(store: &DocStore, table: &str) -> Rows {
    Rows {
        live: number(store, &format!("MATCH (n:{table}) RETURN count(n)")),
        // Cast because the binding cannot convert the sum of an unsigned column.
        stored: number(
            store,
            &format!(
                "CALL storage_info('{table}') WHERE column_name = 'id' \
                 RETURN CAST(sum(num_values) AS INT64)"
            ),
        ),
    }
}

/// `[Chunk, CodeLink]` and the size of the file with nothing left in its WAL.
fn measure(root: &Path) -> ([Rows; 2], u64) {
    let store = DocStore::open(&store_path(root)).unwrap();
    store
        .connection()
        .unwrap()
        .query("CHECKPOINT")
        .expect("checkpoint");
    let tables = [rows(&store, "Chunk"), rows(&store, "CodeLink")];
    drop(store);
    (tables, std::fs::metadata(store_path(root)).unwrap().len())
}

/// Runs `edit` for each of `EDITS` index runs and holds the store to rows that
/// an edit of one entry can account for.
fn assert_bounded(edit: impl Fn(&Path, usize)) {
    let dir = project();
    let (first, first_bytes) = measure(dir.path());
    for table in first {
        assert_eq!(
            table.stored, table.live,
            "a first index has no dead rows, or the measure is wrong: {first:?}"
        );
    }

    for n in 1..=EDITS {
        edit(dir.path(), n);
        index(dir.path());
    }

    let (last, last_bytes) = measure(dir.path());
    for (name, table) in ["Chunk", "CodeLink"].iter().zip(last) {
        // An edit rewrites its entry's chunk, or its entry and its mention.
        let dead = table.stored.saturating_sub(table.live);
        assert!(
            dead <= 4 * EDITS as u64,
            "{name}: {dead} dead rows after {EDITS} edits; first {first:?}, last {last:?}"
        );
    }
    assert!(
        last_bytes <= first_bytes + first_bytes / 4,
        "{first_bytes} bytes became {last_bytes}"
    );
}

/// The assumption the row diff rests on: a row that only moved gets its
/// integer columns set in place, and that must leave nothing behind. If this
/// fails, positions cannot be kept accurate by updating them.
#[test]
fn setting_positions_in_place_leaves_no_dead_rows() {
    let dir = project();
    let (first, first_bytes) = measure(dir.path());

    for _ in 0..EDITS {
        let store = DocStore::open(&store_path(dir.path())).unwrap();
        let conn = store.connection().unwrap();
        for set in [
            "MATCH (c:Chunk) WHERE c.doc_file = 'docs/glossary.md' \
             SET c.idx = c.idx + 1, c.start_offset = c.start_offset + 5, \
             c.end_offset = c.end_offset + 5",
            "MATCH (l:CodeLink) WHERE l.doc_file = 'docs/glossary.md' \
             SET l.line_start = l.line_start + 1, l.line_end = l.line_end + 1",
        ] {
            conn.query(set).unwrap();
        }
    }

    let (last, last_bytes) = measure(dir.path());
    for (before, after) in first.iter().zip(last) {
        assert_eq!(after.live, before.live);
        assert_eq!(
            after.stored, before.stored,
            "first {first:?}, last {last:?}"
        );
    }
    assert!(
        last_bytes <= first_bytes + first_bytes / 4,
        "{first_bytes} bytes became {last_bytes}"
    );
}

#[test]
fn editing_one_entry_again_and_again_does_not_grow_the_store() {
    assert_bounded(|root, n| write_doc(root, "docs/glossary.md", &glossary(0, n)));
}

#[test]
fn inserting_entries_near_the_top_does_not_grow_the_store() {
    assert_bounded(|root, n| write_doc(root, "docs/glossary.md", &glossary(n, 0)));
}
