//! A read stays in its own view.
//!
//! The graph of `common::two_views` holds view A and two more views that copy it. Every
//! read of the graph is made twice as view A: once with only A in the graph, once with
//! the other views beside it. A read that forgets its view answers differently the second
//! time, or prints a row that carries the marker.
//!
//! [`READS`] is the inventory: every method of `GraphBackend` and every public method of
//! `GraphQuery` is in it, as a read with the calls that exercise it or with the reason it
//! is not one, and `the_inventory_names_every_method` fails by name when one is missing.

mod common;

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::Path;

use common::two_views::{self, TwoViews, MARKER};
use infigraph_core::graph::{
    GraphBackend, GraphQuery, GraphStore, KuzuBackend, Scope, SCOPED_NODE_TABLES,
};
use infigraph_core::CodeIndex;

/// What a read is called with: view A's symbols and files, and the ids and paths their
/// copies have in the other views (which no read as view A may find).
struct Inputs {
    symbols: Vec<String>,
    files: Vec<String>,
}

type Call = fn(&dyn GraphBackend, &Inputs) -> String;

enum Entry {
    /// Returns rows of the graph: must answer the same with other views in the graph.
    Read(Call),
    /// Not a read of a view's rows, and why.
    NotARead(#[allow(dead_code)] &'static str),
}
use Entry::{NotARead, Read};

const WRITE: Entry = NotARead("a write: see writes_under_view_a_leave_the_other_views_rows");

/// One line per element or field, sorted: two answers that hold the same rows in another
/// order are the same answer.
fn canon<T: Debug>(value: &T) -> String {
    let mut lines: Vec<String> = format!("{value:#?}")
        .lines()
        .map(|line| line.trim().trim_end_matches(',').to_string())
        .collect();
    lines.sort();
    lines.join(" | ")
}

fn per<T: Debug>(keys: &[String], call: impl Fn(&str) -> anyhow::Result<T>) -> String {
    keys.iter()
        .map(|key| {
            let value = call(key).unwrap_or_else(|e| panic!("{key}: {e:#}"));
            // What was asked is written without the marker, in the key and where the
            // answer repeats it: the marker has to come from a row, not from the question.
            let as_debug_prints_it = format!("{key:?}");
            let answer = canon(&value)
                .replace(as_debug_prints_it.trim_matches('"'), "(asked)")
                .replace(key, "(asked)");
            format!("{} => {answer}", key.replace(MARKER, "(other view)"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn all<T: Debug>(result: anyhow::Result<T>) -> String {
    canon(&result.unwrap_or_else(|e| panic!("{e:#}")))
}

const READS: &[(&str, Entry)] = &[
    ("scope", NotARead("the handle's own view")),
    ("stats", Read(|b, _| all(b.stats()))),
    ("get_file_hashes", Read(|b, _| all(b.get_file_hashes()))),
    ("get_all_symbols", Read(|b, _| all(b.get_all_symbols()))),
    (
        "symbols_in_file",
        Read(|b, i| per(&i.files, |f| b.symbols_in_file(f))),
    ),
    (
        "find_symbol_by_id",
        Read(|b, i| per(&i.symbols, |s| b.find_symbol_by_id(s))),
    ),
    (
        "symbols_in_range",
        Read(|b, i| per(&i.files, |f| b.symbols_in_range(f, 1, 100_000))),
    ),
    ("skeleton", Read(|b, i| per(&i.files, |f| b.skeleton(f)))),
    (
        "symbol_relationships",
        Read(|b, _| all(b.symbol_relationships())),
    ),
    (
        "callers_of",
        Read(|b, i| per(&i.symbols, |s| b.callers_of(s))),
    ),
    (
        "callees_of",
        Read(|b, i| per(&i.symbols, |s| b.callees_of(s))),
    ),
    (
        "callers_of_filtered",
        Read(|b, i| {
            per(&i.symbols, |s| {
                Ok((
                    b.callers_of_filtered(s, true)?,
                    b.callers_of_filtered(s, false)?,
                ))
            })
        }),
    ),
    (
        "callees_of_filtered",
        Read(|b, i| {
            per(&i.symbols, |s| {
                Ok((
                    b.callees_of_filtered(s, true)?,
                    b.callees_of_filtered(s, false)?,
                ))
            })
        }),
    ),
    (
        "branches_of",
        Read(|b, i| per(&i.symbols, |s| b.branches_of(s))),
    ),
    (
        "transitive_impact",
        Read(|b, i| per(&i.symbols, |s| b.transitive_impact(s, 6))),
    ),
    (
        "find_all_references",
        Read(|b, i| per(&i.symbols, |s| b.find_all_references(s))),
    ),
    (
        "cross_cutting_for",
        Read(|b, i| per(&i.symbols, |s| b.cross_cutting_for(s))),
    ),
    (
        "sibling_methods_of",
        Read(|b, i| per(&i.symbols, |s| b.sibling_methods_of(s))),
    ),
    ("get_api_surface", Read(|b, _| all(b.get_api_surface()))),
    (
        "get_api_surface_filtered",
        Read(|b, _| {
            all(b
                .get_api_surface_filtered(true)
                .and_then(|with| Ok((with, b.get_api_surface_filtered(false)?))))
        }),
    ),
    (
        "get_file_deps",
        Read(|b, i| per(&i.files, |f| b.get_file_deps(f))),
    ),
    (
        "get_type_hierarchy",
        Read(|b, i| per(&i.symbols, |s| b.get_type_hierarchy(s, 6))),
    ),
    ("get_test_coverage", Read(|b, _| all(b.get_test_coverage()))),
    (
        "generate_test_context",
        Read(|b, i| {
            let whole = all(b.generate_test_context(None, 100, None));
            let by_file = per(&i.files, |f| b.generate_test_context(Some(f), 100, None));
            format!("{whole}\n{by_file}")
        }),
    ),
    (
        "raw_query",
        NotARead("runs the text it is given; a caller's text goes through caller_query"),
    ),
    ("views_in_store", NotARead("a number of views, not rows")),
    (
        "caller_query",
        Read(|b, _| {
            SCOPED_NODE_TABLES
                .iter()
                .map(|table| {
                    let rows = b
                        .caller_query(&format!(
                            "MATCH (n:{table}) WHERE (n.views & $view_bit) <> 0 RETURN n.id"
                        ))
                        .unwrap_or_else(|e| panic!("{table}: {e:#}"));
                    format!("{table} => {}", canon(&rows))
                })
                .collect::<Vec<_>>()
                .join("\n")
        }),
    ),
    (
        "get_symbols_for_search",
        Read(|b, _| all(b.get_symbols_for_search())),
    ),
    (
        "symbol_metadata",
        Read(|b, i| per(&i.symbols, |s| b.symbol_metadata(s))),
    ),
    (
        "get_complexity_ranking",
        Read(|b, i| {
            let whole = all(b.get_complexity_ranking(None));
            let by_file = per(&i.files, |f| b.get_complexity_ranking(Some(f)));
            format!("{whole}\n{by_file}")
        }),
    ),
    (
        "list_indexed_files",
        Read(|b, _| all(b.list_indexed_files())),
    ),
    (
        "find_uncalled_symbols",
        Read(|b, _| all(b.find_uncalled_symbols())),
    ),
    (
        "get_architecture_stats",
        Read(|b, _| all(b.get_architecture_stats())),
    ),
    (
        "symbols_with_docstring",
        Read(|b, _| {
            all(b.symbols_with_docstring(None).and_then(|every| {
                Ok((
                    every,
                    b.symbols_with_docstring(Some(&["Function", "Method", "Class"]))?,
                ))
            }))
        }),
    ),
    ("upsert_similar_edge", WRITE),
    ("upsert_file", WRITE),
    ("upsert_files_bulk", WRITE),
    ("upsert_files_bulk_resolving", WRITE),
    ("remove_file", WRITE),
    ("derive_tested_by_edges", WRITE),
    ("clear_all_data", WRITE),
    (
        "current_ast_generation",
        NotARead("a counter of the store, one for all its views"),
    ),
    (
        "current_scip_generation",
        NotARead("a counter of the store, one for all its views"),
    ),
    (
        "distinct_languages",
        Read(|b, _| all(b.distinct_languages())),
    ),
    ("scip_inputs", Read(|b, _| all(b.scip_inputs()))),
    ("upsert_repo", WRITE),
    ("repo_filter", NotARead("the handle's own setting")),
    ("write_calls_service_edges", WRITE),
    ("replace_taint_flows", WRITE),
    ("replace_concerns", WRITE),
    ("replace_resolves_to", WRITE),
    ("write_cross_service_edges", WRITE),
    ("upsert_dependencies", WRITE),
    ("store_clusters", WRITE),
    ("store_config_bindings", WRITE),
    ("resolve_calls", WRITE),
    ("re_resolve_for_files", WRITE),
    ("import_scip_index", WRITE),
    ("import_scip_index_enriched_at", WRITE),
    ("ingest_structured_data", WRITE),
    ("ingest_structured_file", WRITE),
    ("ingest_structured_directory", WRITE),
];

/// `GraphQuery`'s public methods that are not reads by a `GraphBackend` name.
const QUERY_ONLY: &[(&str, &str)] = &[
    ("new", "a constructor"),
    ("new_with", "a constructor"),
    (
        "generation",
        "a counter of the store: see current_ast_generation",
    ),
    (
        "whole_enriched_files",
        "read by the bulk write alone: see the_bulk_write_finds_enriched_files_of_its_own_view_only",
    ),
];

fn inputs(views: &TwoViews) -> Inputs {
    Inputs {
        symbols: views.symbol_ids(),
        files: views.files(),
    }
}

/// Every read of [`READS`], made as `scope`.
fn read_everything(views: &TwoViews, scope: Scope, inputs: &Inputs) -> Vec<(&'static str, String)> {
    // By the store, not by its path: a handle opened by path is the store's one view,
    // and this store holds several.
    let backend = KuzuBackend::from_store(GraphStore::open_read_only(&views.graph_path()).unwrap())
        .in_view(scope);
    READS
        .iter()
        .filter_map(|(name, entry)| match entry {
            Read(call) => Some((*name, call(&backend, inputs))),
            NotARead(_) => None,
        })
        .collect()
}

/// The names in `after` whose answer is not the one in `before`, or carries the marker.
fn leaks(before: &[(&'static str, String)], after: &[(&'static str, String)]) -> Vec<String> {
    before
        .iter()
        .zip(after)
        .filter_map(|((name, alone), (_, beside))| {
            if beside.contains(MARKER) {
                let at = beside.find(MARKER).unwrap();
                let from = beside[..at].rfind('\n').map_or(0, |i| i + 1);
                let line = beside[from..].lines().next().unwrap_or("");
                Some(format!("{name}: returns a row of another view: {line}"))
            } else if alone != beside {
                let differs = alone
                    .lines()
                    .zip(beside.lines())
                    .find(|(a, b)| a != b)
                    .map(|(a, b)| format!("\n    alone:  {a}\n    beside: {b}"))
                    .unwrap_or_else(|| " (a different number of lines)".to_string());
                Some(format!(
                    "{name}: answers differently with other views in the graph{differs}"
                ))
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn a_read_as_view_a_answers_the_same_with_other_views_in_the_graph() {
    let views = two_views::build_view_a();
    let inputs = inputs(&views);
    let alone = read_everything(&views, views.a, &inputs);

    let counts = views.add_foreign_views();
    let beside = read_everything(&views, views.a, &inputs);

    let leaking = leaks(&alone, &beside);
    assert!(
        leaking.is_empty(),
        "{} of {} reads leak:\n{}\n\nthe graph held: {counts:?}",
        leaking.len(),
        alone.len(),
        leaking.join("\n")
    );

    // The reads are not vacuous: view A has callers, a hierarchy and symbols to find.
    let answer = |name: &str| &alone.iter().find(|(n, _)| *n == name).unwrap().1;
    assert!(
        answer("callers_of").contains("app/service.py::entry"),
        "{}",
        answer("callers_of")
    );
    assert!(
        answer("get_type_hierarchy").contains("Base"),
        "{}",
        answer("get_type_hierarchy")
    );
    assert!(answer("get_all_symbols").contains("app/helpers.py::double"));
}

/// A view added as a copy of view A answers every read as A does, and A goes on
/// answering as it did: what `worktree init` gives a new worktree before its first edit.
#[test]
fn a_copied_view_answers_every_read_as_its_source() {
    let views = two_views::build_view_a();
    let inputs = inputs(&views);
    let alone = read_everything(&views, views.a, &inputs);

    let copy = Scope::of_view(5).unwrap();
    {
        let store = GraphStore::open(&views.graph_path()).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        store.copy_view(&conn, &lock, views.a, copy).unwrap();
    }

    let differs = |what: &str, got: &[(&'static str, String)]| {
        let names: Vec<&str> = alone
            .iter()
            .zip(got)
            .filter(|((_, a), (_, b))| a != b)
            .map(|((name, _), _)| *name)
            .collect();
        assert!(names.is_empty(), "{what} answers differently: {names:?}");
    };
    differs(
        "view A, beside its copy,",
        &read_everything(&views, views.a, &inputs),
    );
    differs("the copy", &read_everything(&views, copy, &inputs));
}

/// The fixture itself has to be able to catch a leak: the same statement without its
/// view test answers differently, and prints the marker.
#[test]
fn the_fixture_catches_a_statement_that_forgets_its_view() {
    let views = two_views::build_view_a();
    let unscoped: Call = |b, _| {
        all(b.raw_query(
            "MATCH (a:Symbol)-[:CALLS]->(b:Symbol) RETURN a.id, b.id ORDER BY a.id, b.id",
        ))
    };
    let by_name: Call =
        |b, _| all(b.raw_query("MATCH (s:Symbol) WHERE s.name = 'double' RETURN count(s)"));
    let read = |call: Call| {
        let backend = KuzuBackend::open_read_only(&views.graph_path()).unwrap();
        call(&backend, &inputs(&views))
    };
    let alone = vec![("unscoped", read(unscoped)), ("by_name", read(by_name))];
    views.add_foreign_views();
    let beside = vec![("unscoped", read(unscoped)), ("by_name", read(by_name))];

    let leaking = leaks(&alone, &beside);
    assert_eq!(leaking.len(), 2, "{leaking:?}");
    assert!(
        leaking[0].contains("returns a row of another view"),
        "{leaking:?}"
    );
    assert!(
        leaking[1].contains("answers differently"),
        "the twin has a symbol of the same name: {leaking:?}"
    );
}

/// The other views read their own rows: the scope filters, it does not hide everything.
#[test]
fn each_view_reads_its_own_rows() {
    let views = two_views::build_copies_only();
    let symbols_of = |scope: Scope| {
        let backend = KuzuBackend::open_read_only(&views.graph_path())
            .unwrap()
            .in_view(scope);
        let mut ids: Vec<String> = backend
            .get_all_symbols()
            .unwrap()
            .into_iter()
            .map(|row| row.1)
            .collect();
        ids.sort();
        ids
    };
    let a = symbols_of(views.a);
    let twin = symbols_of(views.twin);
    let far = symbols_of(views.far);
    assert!(!a.is_empty());
    assert!(a.iter().all(|id| !id.contains(MARKER)), "{a:?}");
    assert_eq!(twin.len(), a.len());
    assert!(
        twin.iter().all(|id| id.starts_with(two_views::TWIN_ID)),
        "{twin:?}"
    );
    assert_eq!(far.len(), a.len());
    assert!(
        far.iter().all(|id| id.starts_with(two_views::FAR_ID)),
        "{far:?}"
    );
}

/// The bulk write leaves alone a file that is whole and carries SCIP data
/// (`GraphQuery::whole_enriched_files`). A view with no row of the file has to write it:
/// a look that forgets the view finds view A's rows and skips the write.
#[test]
fn the_bulk_write_finds_enriched_files_of_its_own_view_only() {
    let views = two_views::build_copies_only();
    let store = GraphStore::open_read_only(&views.graph_path()).unwrap();
    let conn = store.connection().unwrap();
    let files = views.files();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let found = |scope: Scope| {
        let mut found: Vec<String> = GraphQuery::new(&conn, scope)
            .whole_enriched_files(&files)
            .unwrap()
            .into_iter()
            .collect();
        found.sort();
        found
    };
    assert_eq!(found(views.a), [two_views::ENRICHED_FILE]);
    let empty_view = Scope::of_view(3).unwrap();
    assert_eq!(found(empty_view), Vec::<String>::new());
}

/// A write as view A removes and replaces view A's rows only. The twin has the same
/// files and the same names, so a delete by file or by name that forgets the view takes
/// the twin's rows with it.
#[test]
fn writes_under_view_a_leave_the_other_views_rows() {
    let views = two_views::build_copies_only();
    let graph = views.graph_path();
    let before = two_views::foreign_census(&graph);
    let census = |when: &str| {
        let now = two_views::foreign_census(&graph);
        let changed: Vec<String> = before
            .iter()
            .zip(&now)
            .filter(|(was, is)| was != is)
            .map(|(was, is)| format!("{was} -> {is}"))
            .collect();
        assert!(
            changed.is_empty(),
            "{when}, other views' rows changed: {changed:?}"
        );
    };

    let open = || {
        let registry = infigraph_languages::bundled_registry().unwrap();
        let mut index = CodeIndex::open(views.root(), registry).unwrap();
        index.init_kuzu_in_view(views.a).unwrap();
        index
    };

    // One file changes and one goes away: the per-file delete and rewrite.
    {
        let index = open();
        std::fs::write(
            views.root().join("app/helpers.py"),
            "def double(n):\n    return n + n\n",
        )
        .unwrap();
        std::fs::remove_file(views.root().join("tests/test_service.py")).unwrap();
        index.index().unwrap();
    }
    census("after an incremental index");

    // The passes that replace what they wrote before.
    {
        let index = open();
        let backend = index.backend().unwrap();
        backend.replace_concerns(&[]).unwrap();
        backend.replace_taint_flows(&[]).unwrap();
        backend.replace_resolves_to(&[]).unwrap();
        backend.store_config_bindings(&[]).unwrap();
        backend
            .store_clusters(&["app/helpers.py::double".to_string()], &[0], 0.1)
            .unwrap();
        backend.derive_tested_by_edges(None).unwrap();
        backend.remove_file("app/base.py").unwrap();
        infigraph_core::manifest::index_manifests(views.root(), backend).unwrap();
    }
    census("after the whole-graph passes and a removed file");

    // Every file of A removed.
    {
        let index = open();
        let backend = index.backend().unwrap();
        for file in ["app/service.py", "app/helpers.py"] {
            backend.remove_file(file).unwrap();
        }
    }
    census("after every file of view A was removed");
}

fn methods_of(source: &str, block_start: &str, prefix: &str) -> BTreeSet<String> {
    let start = source
        .find(block_start)
        .unwrap_or_else(|| panic!("no `{block_start}` in the source"));
    let block = &source[start..];
    let end = block.find("\n}\n").unwrap_or(block.len());
    block[..end]
        .lines()
        .filter_map(|line| line.strip_prefix(prefix))
        .filter_map(|rest| rest.split(['(', '<']).next())
        .map(|name| name.trim().to_string())
        .collect()
}

#[test]
fn the_inventory_names_every_method() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/graph");
    let backend = std::fs::read_to_string(src.join("backend.rs")).unwrap();
    let queries = std::fs::read_to_string(src.join("queries.rs")).unwrap();

    let of_backend = methods_of(&backend, "pub trait GraphBackend", "    fn ");
    assert!(of_backend.len() > 40, "{of_backend:?}");
    let listed: BTreeSet<String> = READS.iter().map(|(name, _)| name.to_string()).collect();
    assert_eq!(listed.len(), READS.len(), "a name is listed twice");

    let missing: Vec<&String> = of_backend.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "GraphBackend methods missing from READS in tests/scope_leak.rs: {missing:?}. Add \
         each as a Read with the calls that exercise it, or as NotARead with the reason."
    );
    let stale: Vec<&String> = listed.difference(&of_backend).collect();
    assert!(
        stale.is_empty(),
        "READS names methods GraphBackend no longer has: {stale:?}"
    );

    let of_query = methods_of(
        &queries,
        "impl<E: crate::graph::query_exec::QueryExec> GraphQuery<E>",
        "    pub fn ",
    );
    let constructors = methods_of(&queries, "impl<'a, 'db> GraphQuery<", "    pub fn ");
    assert!(of_query.len() > 25, "{of_query:?}");
    let known: BTreeSet<String> = listed
        .iter()
        .cloned()
        .chain(QUERY_ONLY.iter().map(|(name, _)| name.to_string()))
        .collect();
    let unknown: Vec<&String> = of_query
        .union(&constructors)
        .filter(|m| !known.contains(*m))
        .collect();
    assert!(
        unknown.is_empty(),
        "public GraphQuery methods that no entry of READS covers: {unknown:?}. A read that \
         is only on GraphQuery needs a GraphBackend method or an entry in QUERY_ONLY."
    );
}
