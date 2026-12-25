//! SCIP data belongs to a symbol, not to its file. A write replaces every row
//! of a file; a symbol whose own text did not change keeps what the last
//! import put on it, and only a changed one loses it (`graph::scip_carry`).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use infigraph_core::extract::extract_file;
use infigraph_core::graph::scope::Scope;
use infigraph_core::graph::{names, GraphBackend, GraphStore, KuzuBackend};
use infigraph_core::model::{FileExtraction, Relation, RelationKind, Span, Symbol, SymbolKind};
use infigraph_core::scip::{freshness, import_scip_index, use_language_registry};

const FILE: &str = "src/a.rs";
const OTHER: &str = "src/b.rs";

fn symbol(file: &str, name: &str, hash: &str, lines: (u32, u32)) -> Symbol {
    Symbol {
        scip_id: None,
        id: format!("{file}::{name}"),
        name: name.rsplit("::").next().unwrap().to_string(),
        kind: SymbolKind::Function,
        span: Span {
            file: file.to_string(),
            start_line: lines.0,
            start_col: 0,
            end_line: lines.1,
            end_col: 1,
        },
        signature_hash: hash.to_string(),
        parent: None,
        language: "rust".to_string(),
        visibility: Some("public".to_string()),
        docstring: None,
        complexity: 1,
        parameters: None,
        return_type: None,
    }
}

fn extraction(file: &str, hash: &str, symbols: Vec<Symbol>) -> FileExtraction {
    FileExtraction {
        file: file.to_string(),
        language: "rust".to_string(),
        content_hash: hash.to_string(),
        symbols,
        relations: vec![],
        statements: vec![],
    }
}

/// `a.rs` as first written: `keep` on lines 1-3, `edit` on lines 5-9.
fn before() -> FileExtraction {
    extraction(
        FILE,
        "a1",
        vec![
            symbol(FILE, "keep", "k1", (1, 3)),
            symbol(FILE, "edit", "e1", (5, 9)),
        ],
    )
}

fn calls(source: &str, target: &str) -> Relation {
    Relation {
        source_id: format!("{FILE}::{source}"),
        target_id: format!("{FILE}::{target}"),
        kind: RelationKind::Calls,
        span: None,
        receiver: None,
    }
}

struct Graph {
    _dir: tempfile::TempDir,
    backend: KuzuBackend,
}

impl Graph {
    /// `a.rs` and `b.rs` (`target`, `other`, `Type`), and on `a.rs` what an
    /// import leaves: a moniker and docs on both functions, a parameter of
    /// each that only SCIP knows, a file-level row, and edges.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend = KuzuBackend::open(&dir.path().join(names::STEM)).unwrap();
        let b = extraction(
            OTHER,
            "b1",
            vec![
                symbol(OTHER, "target", "t", (1, 1)),
                symbol(OTHER, "other", "o", (2, 2)),
                symbol(OTHER, "Type", "y", (3, 3)),
            ],
        );
        backend.upsert_files_bulk(&[before(), b], true).unwrap();
        let graph = Self { _dir: dir, backend };
        for name in ["keep", "edit"] {
            graph.run(&format!(
                "MATCH (s:Symbol) WHERE s.id = '{FILE}::{name}' \
                 SET s.scip_id = 'cargo demo {name}().', s.docstring = 'Docs of {name}.'"
            ));
        }
        for (id, name, line) in [
            ("keep::arg", "arg", 2),
            ("edit::arg", "arg", 6),
            ("<top>", "<top>", 1),
        ] {
            graph.run(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{FILE}::{id}', id: '{FILE}::{id}', name: '{name}', kind: 'Variable', \
                 file: '{FILE}', start_line: {line}, end_line: {line}, signature_hash: '', \
                 language: 'rust', visibility: 'private', parent: '{FILE}::keep', \
                 docstring: 'It\\'s an \\\\ arg.', complexity: 0, parameters: '', \
                 return_type: '', scip_id: 'cargo demo {id}'}})"
            ));
        }
        for source in ["keep", "edit"] {
            graph.edge("CALLS", source, &format!("{OTHER}::target"));
            graph.edge("CALLS", source, &format!("{OTHER}::other"));
            graph.edge("REFERENCES", source, &format!("{OTHER}::Type"));
            graph.edge("READS", source, &format!("{FILE}::{source}::arg"));
        }
        graph.run(&format!(
            "MATCH (a:Symbol) WHERE a.id = '{OTHER}::other' \
             MATCH (b:Symbol) WHERE b.id = '{FILE}::keep::arg' CREATE (a)-[:READS]->(b)"
        ));
        graph
    }

    fn run(&self, query: &str) {
        self.backend.raw_query(query).unwrap();
    }

    fn edge(&self, table: &str, source: &str, target: &str) {
        self.run(&format!(
            "MATCH (a:Symbol) WHERE a.id = '{FILE}::{source}' \
             MATCH (b:Symbol) WHERE b.id = '{target}' CREATE (a)-[:{table}]->(b)"
        ));
    }

    fn write(&self, extraction: FileExtraction) {
        self.backend
            .upsert_files_bulk(&[extraction], false)
            .unwrap();
    }

    /// The edges out of a symbol of `a.rs`, as `TABLE target`, sorted.
    fn out(&self, source: &str) -> Vec<String> {
        let mut found = Vec::new();
        for table in ["CALLS", "REFERENCES", "READS", "INHERITS", "IMPLEMENTS"] {
            for row in self
                .backend
                .raw_query(&format!(
                    "MATCH (a:Symbol)-[:{table}]->(b:Symbol) \
                     WHERE a.id = '{FILE}::{source}' RETURN b.id"
                ))
                .unwrap()
            {
                found.push(format!("{table} {}", row[0]));
            }
        }
        found.sort();
        found
    }

    /// `(scip_id, docstring)`, or none when the row is gone.
    fn scip(&self, name: &str) -> Option<(String, String)> {
        self.backend
            .raw_query(&format!(
                "MATCH (s:Symbol) WHERE s.id = '{FILE}::{name}' RETURN s.scip_id, s.docstring"
            ))
            .unwrap()
            .into_iter()
            .next()
            .map(|r| (r[0].clone(), r[1].clone()))
    }

    fn enriched(&self) -> usize {
        let inputs = self.backend.scip_inputs().unwrap();
        inputs.iter().find(|i| i.file == FILE).unwrap().enriched
    }
}

fn all_of(source: &str) -> Vec<String> {
    vec![
        format!("CALLS {OTHER}::other"),
        format!("CALLS {OTHER}::target"),
        format!("READS {FILE}::{source}::arg"),
        format!("REFERENCES {OTHER}::Type"),
    ]
}

/// `edit` changed and grew by one line; `keep` moved down by ten.
fn after(relations: Vec<Relation>) -> FileExtraction {
    let mut e = extraction(
        FILE,
        "a2",
        vec![
            symbol(FILE, "keep", "k1", (11, 13)),
            symbol(FILE, "edit", "e2", (15, 20)),
        ],
    );
    e.relations = relations;
    e
}

#[test]
fn a_symbol_whose_text_did_not_change_keeps_its_scip_data() {
    let g = Graph::new();
    g.write(after(vec![]));
    assert_eq!(
        g.scip("keep"),
        Some(("cargo demo keep().".into(), "Docs of keep.".into()))
    );
    assert_eq!(g.out("keep"), all_of("keep"));
}

/// What only SCIP knows of an unchanged function (a parameter, a local) stays
/// with it, on the line it moved to, with the edges into it.
#[test]
fn a_scip_only_symbol_stays_with_its_unchanged_owner() {
    let g = Graph::new();
    g.write(after(vec![]));
    let rows = g
        .backend
        .raw_query(&format!(
            "MATCH (s:Symbol) WHERE s.id = '{FILE}::keep::arg' RETURN s.name, s.kind, s.file, \
             s.start_line, s.end_line, s.language, s.visibility, s.parent, s.docstring, s.scip_id"
        ))
        .unwrap();
    let parent = format!("{FILE}::keep");
    assert_eq!(
        rows,
        [[
            "arg",
            "Variable",
            FILE,
            "12",
            "12",
            "rust",
            "private",
            &parent,
            "It's an \\ arg.",
            "cargo demo keep::arg"
        ]]
    );
    let readers = g
        .backend
        .raw_query(&format!(
            "MATCH (a:Symbol)-[:READS]->(b:Symbol) WHERE b.id = '{FILE}::keep::arg' \
             RETURN a.id ORDER BY a.id"
        ))
        .unwrap();
    assert_eq!(
        readers,
        [[format!("{FILE}::keep")], [format!("{OTHER}::other")]]
    );
}

#[test]
fn a_changed_symbol_loses_its_scip_data_and_keeps_the_calls_it_still_makes() {
    let g = Graph::new();
    g.write(after(vec![calls("edit", "target")]));
    assert_eq!(g.scip("edit"), Some((String::new(), String::new())));
    assert_eq!(
        g.scip("edit::arg"),
        None,
        "a parameter of a changed function may be gone"
    );
    assert_eq!(
        g.out("edit"),
        [format!("CALLS {OTHER}::target")],
        "the exact target of a call still made stays; a call no longer made goes"
    );
}

/// The id of a parameter names its function, not which overload of it. This one
/// sits in the second, which changed.
#[test]
fn a_scip_only_symbol_of_a_changed_overload_goes() {
    let g = Graph::new();
    let with_overload = |hash: &str, body: &str| {
        let mut e = before();
        e.content_hash = hash.into();
        e.symbols.push(symbol(FILE, "keep#2", body, (20, 25)));
        e
    };
    g.write(with_overload("a2", "o1"));
    g.run(&format!(
        "CREATE (:Symbol {{vkey: 'v0:{FILE}::keep::late', id: '{FILE}::keep::late', name: 'late', kind: 'Variable', \
         file: '{FILE}', start_line: 21, end_line: 21, scip_id: 'cargo demo late'}})"
    ));
    g.write(with_overload("a3", "o2"));
    assert_eq!(g.scip("keep::late"), None);
    assert!(g.scip("keep::arg").is_some(), "the first overload stands");
}

/// A row with no owner in the file has nothing to say whether it still exists.
#[test]
fn a_scip_only_symbol_without_an_owner_goes_with_the_write() {
    let g = Graph::new();
    g.write(after(vec![]));
    assert_eq!(g.scip("<top>"), None);
}

/// The hash covers a function's body alone, so its signature is compared too.
#[test]
fn a_changed_signature_is_a_change() {
    for change in [
        |s: &mut Symbol| s.parameters = Some("(x: Other)".into()),
        |s: &mut Symbol| s.return_type = Some("Other".into()),
        |s: &mut Symbol| s.kind = SymbolKind::Method,
        |s: &mut Symbol| s.span.end_line += 1,
    ] {
        let g = Graph::new();
        let mut e = before();
        e.content_hash = "a2".into();
        change(&mut e.symbols[0]);
        g.write(e);
        assert_eq!(g.scip("keep").unwrap().0, "", "{:?}", g.scip("keep"));
        assert_eq!(g.out("keep"), Vec::<String>::new());
        assert_eq!(g.out("edit"), all_of("edit"));
    }
}

/// Its text is not part of the hash either: an edited comment above a function
/// shows at once, and the moniker goes so the indexer is asked again.
#[test]
fn an_edited_doc_comment_replaces_the_docs_and_leaves_the_edges() {
    let with_doc = |doc: &str| {
        let g = Graph::new();
        let mut e = before();
        e.content_hash = "a2".into();
        e.symbols[0].docstring = Some(doc.into());
        g.write(e);
        assert_eq!(g.out("keep"), all_of("keep"));
        g.scip("keep").unwrap()
    };
    assert_eq!(with_doc("New words"), (String::new(), "New words".into()));
    assert_eq!(
        with_doc("/// Docs of\n/// keep."),
        ("cargo demo keep().".into(), "Docs of keep.".into()),
        "the same words in other markup are the docs SCIP has"
    );
}

/// An indexer that reports no docs leaves none to compare: tree-sitter's stand
/// and the moniker stays.
#[test]
fn a_symbol_the_indexer_gave_no_docs_keeps_its_moniker() {
    let g = Graph::new();
    g.run(&format!(
        "MATCH (s:Symbol) WHERE s.id = '{FILE}::keep' SET s.docstring = ''"
    ));
    let mut e = before();
    e.content_hash = "a2".into();
    e.symbols[0].docstring = Some("Words".into());
    g.write(e);
    assert_eq!(
        g.scip("keep"),
        Some(("cargo demo keep().".into(), "Words".into()))
    );
}

#[test]
fn an_edge_to_a_symbol_that_is_gone_is_dropped() {
    let g = Graph::new();
    g.edge("CALLS", "keep", &format!("{FILE}::edit"));
    let mut e = after(vec![]);
    e.symbols.pop();
    g.write(e);
    assert_eq!(g.out("keep"), all_of("keep"));
}

/// Both files in one write: an edge between two unchanged symbols is one both
/// `IncomingEdges` and the resolver skip.
#[test]
fn edges_inside_one_batch_survive_it() {
    let g = Graph::new();
    let mut b = extraction(
        OTHER,
        "b2",
        vec![
            symbol(OTHER, "target", "t", (4, 4)),
            symbol(OTHER, "other", "o", (5, 5)),
            symbol(OTHER, "Type", "y", (6, 6)),
        ],
    );
    b.relations = vec![];
    g.backend
        .upsert_files_bulk(&[after(vec![]), b], false)
        .unwrap();
    assert_eq!(g.out("keep"), all_of("keep"));
}

/// The bulk COPY path (more than 100 files) keeps the same things, once each.
#[test]
fn a_large_batch_keeps_the_same_data() {
    let g = Graph::new();
    let mut batch = vec![after(vec![calls("edit", "target")])];
    batch.extend((0..100).map(|n| {
        let file = format!("src/n{n}.rs");
        extraction(&file, "n", vec![symbol(&file, "f", "f", (1, 1))])
    }));
    g.backend.upsert_files_bulk(&batch, false).unwrap();
    assert_eq!(g.out("keep"), all_of("keep"));
    assert_eq!(g.scip("keep").unwrap().0, "cargo demo keep().");
    assert_eq!(g.scip("keep::arg").unwrap().0, "cargo demo keep::arg");
    assert_eq!(g.out("edit"), [format!("CALLS {OTHER}::target")]);
}

#[test]
fn the_single_file_write_keeps_it_too() {
    let g = Graph::new();
    g.backend.upsert_file(&after(vec![])).unwrap();
    assert_eq!(g.out("keep"), all_of("keep"));
    assert_eq!(g.scip("keep").unwrap().0, "cargo demo keep().");
    assert_eq!(g.scip("edit").unwrap().0, "");
}

/// One function edited and put back leaves the file with SCIP data on it, just
/// less of it. The digest counts, so the indexer is still behind.
#[test]
fn one_symbol_edited_and_put_back_changes_the_digest() {
    let g = Graph::new();
    let digest = || freshness::input_digests(&g.backend.scip_inputs().unwrap());
    let (counted, digest_before) = (g.enriched(), digest());
    g.write(after(vec![]));
    g.write(before());
    assert!(g.enriched() > 0 && g.enriched() < counted);
    assert_ne!(digest(), digest_before);
}

// ---- a real indexer's output over real sources ----

/// Every symbol row and every edge between symbols, as text. A line break in a
/// doc reads as the space an import's own update stores for it: only the row a
/// first import adds by COPY holds the break itself.
fn everything(store: &GraphStore) -> (BTreeSet<String>, BTreeSet<String>) {
    let conn = store.connection().unwrap();
    let read = |query: &str| -> Vec<String> {
        conn.query(query)
            .unwrap()
            .map(|row| {
                let cells: Vec<String> = row.iter().map(|v| v.to_string()).collect();
                cells.join(" | ").replace(['\n', '\r', '\t'], " ")
            })
            .collect()
    };
    let rows = read(
        "MATCH (s:Symbol) RETURN s.id, s.scip_id, s.docstring, s.kind, s.file, s.start_line, \
         s.end_line, s.language, s.visibility, s.parent, s.parameters, s.return_type, s.name",
    );
    let mut edges = Vec::new();
    for table in [
        "CALLS",
        "INHERITS",
        "IMPLEMENTS",
        "READS",
        "WRITES",
        "REFERENCES",
    ] {
        edges.extend(
            read(&format!(
                "MATCH (a:Symbol)-[:{table}]->(b:Symbol) RETURN a.id, b.id"
            ))
            .into_iter()
            .map(|pair| format!("{table} {pair}")),
        );
    }
    let (count_rows, count_edges) = (rows.len(), edges.len());
    let (rows, edges) = (BTreeSet::from_iter(rows), BTreeSet::from_iter(edges));
    assert_eq!(
        (rows.len(), edges.len()),
        (count_rows, count_edges),
        "twice"
    );
    (rows, edges)
}

/// scip-typescript's output for a checked-in fixture. Lines added above every
/// symbol change none: all that goes is the file-level row and what else no
/// symbol of the file owns. With the source back and the same output imported
/// again, the graph is the one the first import left: no row or edge too many.
#[test]
fn a_moved_file_keeps_its_scip_data_and_a_replay_finds_nothing_extra() {
    use_language_registry(Arc::new(infigraph_languages::bundled_registry().unwrap()));
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut kept_only_scip = 0;
    for (fixture, sources) in [
        (
            "scip_ts_method_signatures",
            &["a.ts", "b.tsx", "weird.ts"][..],
        ),
        ("scip_ts_properties", &["a.ts"]),
        ("scip_ts_namespaces", &["a.ts"]),
        ("scip_ts_wrapped_literals", &["a.ts", "b.tsx"]),
    ] {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
        let write = |above: &str| {
            for file in sources {
                let text = std::fs::read_to_string(from.join(file)).unwrap();
                let text = format!("{above}{text}");
                std::fs::write(dir.path().join(file), &text).unwrap();
                let extension = &file[file.rfind('.').unwrap()..];
                let pack = registry.for_extension(extension).unwrap();
                let extracted = extract_file(file, text.as_bytes(), pack).unwrap();
                store.upsert_file(&extracted, Scope::SOLE).unwrap();
            }
        };
        let import = || {
            import_scip_index(
                &from.join("scip.bin"),
                &store,
                Some(dir.path()),
                Scope::SOLE,
            )
            .unwrap();
            everything(&store)
        };
        write("");
        let written = everything(&store).0;
        let id = |row: &String| row.split(" | ").next().unwrap().to_string();
        let tree_sitter: BTreeSet<String> = written.iter().map(id).collect();
        let first = import();

        write("// one\n// two\n");
        let moved = everything(&store);
        // `(id, moniker, docs)`: what an import adds to a row.
        let added = |rows: &BTreeSet<String>| -> BTreeSet<String> {
            rows.iter()
                .map(|r| r.splitn(4, " | ").take(3).collect::<Vec<_>>().join(" | "))
                .collect()
        };
        let lost: BTreeSet<String> = added(&first.0)
            .difference(&added(&moved.0))
            .map(id)
            .collect();
        for gone in &lost {
            assert!(!tree_sitter.contains(gone), "{fixture}: {gone} lost data");
            let owned = tree_sitter
                .iter()
                .any(|o| gone.starts_with(&format!("{o}::")));
            assert!(!owned, "{fixture}: {gone} was not kept with its owner");
        }
        for edge in first.1.difference(&moved.1) {
            assert!(
                lost.iter().any(|gone| edge.contains(gone.as_str())),
                "{fixture}: {edge} is gone and both its ends are there"
            );
        }
        kept_only_scip += moved
            .0
            .iter()
            .filter(|row| !tree_sitter.contains(&id(row)))
            .count();

        write("");
        assert_eq!(import(), first, "{fixture}");
    }
    assert!(kept_only_scip > 0, "the fixtures hold SCIP-only symbols");
}
