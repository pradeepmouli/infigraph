//! A tool stays in its own view.
//!
//! The graph of `two_views` (shared with `infigraph-core`'s `scope_leak` test) holds the
//! project and two more views that copy it. Every tool that reads the code graph is
//! called twice through `dispatch_tool`: with only the project in the graph, and with the
//! other views beside it. A tool that forgets its view answers differently the second
//! time, or prints a row that carries the marker.
//!
//! [`TOOLS`] is the inventory: every name `dispatch_tool` matches is in it, with the
//! calls that exercise it or the reason it is not a read of the code graph, and
//! `the_inventory_names_every_tool` fails by name when one is missing.
//!
//! `SCOPE_LEAK_SHOW=1` prints every answer, and `SCOPE_LEAK_ONLY=<tool>[,<tool>]` asks only
//! the tools it names
//! (each call opens the project anew, which is where the minutes go).

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

mod support;
#[path = "../../infigraph-core/tests/common/two_views.rs"]
mod two_views;
use two_views::{TwoViews, MARKER};

const DOUBLE: &str = "app/helpers.py::double";
const ENTRY: &str = "app/service.py::entry";
const BASE: &str = "app/base.py::Base";
const GROUP: &str = "leak-group";

/// The arguments of each call to make, without `path`.
type Calls = fn() -> Vec<Value>;

enum Kind {
    /// Reads the code graph.
    Read(Calls),
    /// Reads the code graph and then replaces what an earlier run of itself wrote. Asked
    /// on a graph whose other views share no edge with the project's rows: replacing a
    /// row that another view's edge still holds is a later part's writer.
    ReadAndWrite(Calls),
    /// Not a read of the code graph, and why.
    NotAGraphRead(#[allow(dead_code)] &'static str),
}
use Kind::{NotAGraphRead, Read, ReadAndWrite};

const A_WRITE: Kind = NotAGraphRead("a write: infigraph-core's scope_leak tests writes");
const WATCHER: Kind = NotAGraphRead("starts, stops or reports a watcher");
const DOCUMENTS: Kind = NotAGraphRead("the document index, which this part does not scope");
const SESSIONS: Kind = NotAGraphRead("the session store, one per project");
const REGISTRY: Kind = NotAGraphRead("the registry of projects and groups, not a graph");
const COMBINED: Kind =
    NotAGraphRead("a group's combined graph, a store of its own that this part does not scope");

fn no_arguments() -> Vec<Value> {
    vec![json!({})]
}

fn for_symbol(id: &str) -> Vec<Value> {
    vec![json!({"symbol_id": id, "depth": 6})]
}

/// The symbol, and then the id its copy has in the twin view: as the project's view, a
/// symbol that does not exist.
fn for_symbol_and_its_copy(id: &str) -> Vec<Value> {
    vec![
        json!({"symbol_id": id, "depth": 6}),
        json!({"symbol_id": format!("{}{id}", two_views::TWIN_ID), "depth": 6}),
    ]
}

const TOOLS: &[(&str, Kind)] = &[
    ("index_project", A_WRITE),
    (
        "search",
        Read(|| vec![json!({"query": "double", "limit": 50, "detail": "full"})]),
    ),
    (
        "search_symbols",
        Read(|| vec![json!({"query": "double", "limit": 50})]),
    ),
    (
        "query_graph",
        Read(|| {
            vec![json!({
                "cypher": "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) \
                           WHERE (a.views & $view_bit) <> 0 AND (r.views & $view_bit) <> 0 \
                           RETURN a.id, b.id ORDER BY a.id, b.id",
            })]
        }),
    ),
    (
        "get_symbols_in_file",
        Read(|| vec![json!({"file": "app/helpers.py"})]),
    ),
    ("get_stats", Read(no_arguments)),
    ("detect_dead_code", Read(no_arguments)),
    ("trace_callers", Read(|| for_symbol_and_its_copy(DOUBLE))),
    ("trace_callees", Read(|| for_symbol(ENTRY))),
    ("transitive_impact", Read(|| for_symbol(DOUBLE))),
    ("search_code", Read(|| vec![json!({"pattern": "double"})])),
    ("get_code_snippet", Read(|| for_symbol_and_its_copy(DOUBLE))),
    ("get_architecture", Read(|| vec![json!({"detail": "full"})])),
    ("detect_changes", Read(no_arguments)),
    ("list_projects", REGISTRY),
    ("delete_project", A_WRITE),
    (
        "list_languages",
        NotAGraphRead("the languages this build parses"),
    ),
    ("get_graph_schema", Read(no_arguments)),
    ("symbol_context", Read(|| for_symbol_and_its_copy(DOUBLE))),
    ("group_list", REGISTRY),
    ("group_create", REGISTRY),
    ("group_add", REGISTRY),
    (
        "group_query",
        Read(|| {
            vec![json!({
                "group_name": GROUP,
                "cypher": "MATCH (s:Symbol) WHERE (s.views & $view_bit) <> 0 RETURN s.id ORDER BY s.id",
            })]
        }),
    ),
    // Reads each repository's graph and stores what it found in the registry, where the
    // two tools after it read it: the three run in this order.
    ("group_sync", Read(|| vec![json!({"group_name": GROUP})])),
    (
        "group_contracts",
        Read(|| vec![json!({"group_name": GROUP})]),
    ),
    ("group_deps", Read(|| vec![json!({"group_name": GROUP})])),
    ("group_index", A_WRITE),
    ("group_link", A_WRITE),
    ("group_link_docs", DOCUMENTS),
    ("group_search", COMBINED),
    ("group_search_docs", DOCUMENTS),
    ("group_build", A_WRITE),
    ("detect_clusters", ReadAndWrite(no_arguments)),
    (
        "export_graph",
        Read(|| {
            vec![
                json!({"format": "json"}),
                json!({"format": "cypher"}),
                json!({"format": "graphml"}),
            ]
        }),
    ),
    ("visualize", Read(no_arguments)),
    ("visualize_symbol", Read(|| for_symbol(DOUBLE))),
    ("detect_routes", Read(no_arguments)),
    ("scip_import", A_WRITE),
    ("index_manifests", ReadAndWrite(no_arguments)),
    ("get_dependencies", Read(no_arguments)),
    ("find_all_references", Read(|| for_symbol(DOUBLE))),
    (
        "get_api_surface",
        Read(|| vec![json!({"include_tests": true})]),
    ),
    (
        "get_file_deps",
        Read(|| vec![json!({"file": "app/service.py"})]),
    ),
    ("get_type_hierarchy", Read(|| for_symbol(BASE))),
    ("get_test_coverage", Read(no_arguments)),
    ("get_complexity", Read(|| vec![json!({"threshold": 0})])),
    (
        "get_skeleton",
        Read(|| vec![json!({"file": "app/service.py"})]),
    ),
    ("detect_security_issues", Read(no_arguments)),
    ("detect_cross_cutting", ReadAndWrite(no_arguments)),
    ("detect_config_bindings", ReadAndWrite(no_arguments)),
    ("detect_reflection", ReadAndWrite(no_arguments)),
    ("detect_taint_flows", ReadAndWrite(no_arguments)),
    ("detect_interprocedural_taint", Read(no_arguments)),
    ("detect_dynamic_urls", Read(no_arguments)),
    ("detect_path_traversal", Read(no_arguments)),
    ("ingest_structured", A_WRITE),
    ("semantic_diff", Read(no_arguments)),
    ("watch_project", WATCHER),
    ("stop_watch", WATCHER),
    ("get_watch_status", WATCHER),
    ("enable_watch", WATCHER),
    ("disable_watch", WATCHER),
    ("restart_watch", WATCHER),
    ("detect_bridges", Read(no_arguments)),
    (
        "semantic_search",
        Read(|| vec![json!({"query": "double a number", "limit": 50})]),
    ),
    ("get_doc_context", Read(|| for_symbol(DOUBLE))),
    ("stale_docs", Read(no_arguments)),
    ("missing_docs", Read(|| vec![json!({"min_lines": 0})])),
    (
        "doc_entry",
        NotAGraphRead(
            "edits a document; it resolves its target through the same link check as \
             stale_docs and missing_docs",
        ),
    ),
    (
        "detect_clones",
        Read(|| vec![json!({"threshold": 0.1, "limit": 100})]),
    ),
    ("refactor", Read(no_arguments)),
    ("git_summary", Read(no_arguments)),
    ("list_files", Read(no_arguments)),
    ("generate_test_context", Read(no_arguments)),
    ("generate_sequence_diagram", Read(|| for_symbol(ENTRY))),
    ("save_session", SESSIONS),
    ("get_latest_session", SESSIONS),
    ("purge_sessions", SESSIONS),
    ("search_sessions", SESSIONS),
    ("review", Read(no_arguments)),
    (
        "doctor",
        NotAGraphRead(
            "a report of the machine (free disk, versions) that differs call to call; it reads \
             the code graph only through the document link check, which stale_docs and \
             missing_docs exercise here",
        ),
    ),
    ("index_docs", DOCUMENTS),
    ("search_docs", DOCUMENTS),
    ("clean_docs", DOCUMENTS),
    ("reindex_docs", DOCUMENTS),
    ("index_confluence", DOCUMENTS),
    ("index_confluence_pages", DOCUMENTS),
    ("watch_docs", WATCHER),
    ("stop_watch_docs", WATCHER),
    ("enable_watch_docs", WATCHER),
    ("disable_watch_docs", WATCHER),
    ("restart_watch_docs", WATCHER),
    ("pipeline_plugins", DOCUMENTS),
    ("pipeline_deps", DOCUMENTS),
    ("pipeline_impact", DOCUMENTS),
    ("pipeline_compliance", DOCUMENTS),
    ("pipeline_query", DOCUMENTS),
    (
        "memory_context",
        Read(|| vec![json!({"query": "double", "limit": 50})]),
    ),
    ("consolidate_memory", SESSIONS),
    ("compress", NotAGraphRead("rewrites the text it is given")),
    (
        "get_compression_stats",
        NotAGraphRead("this process's own counters"),
    ),
];

/// The project as a git repository with two commits and one uncommitted change: what the
/// tools that read history or a diff need.
fn with_history(views: &TwoViews) {
    let root = views.root();
    let helpers = |body: &str| {
        support::docs::write(
            root,
            "app/helpers.py",
            &format!(
                "def double(n):\n    \"\"\"Twice n.\"\"\"\n    return {body}\n\n\ndef unused():\n    return double(1)\n"
            ),
        );
    };
    let (day_one, day_two) = ("2026-01-01T00:00:00", "2026-01-02T00:00:00");
    support::docs::git(root, &["init", "-q"], day_one);
    helpers("n * 2 + 0");
    // A glossary beside the code, so the tools that link documents to symbols have
    // entries to resolve against the code graph.
    support::docs::write(
        root,
        "app/GLOSSARY.md",
        "# Glossary\n\n### `app/helpers.py::double`\n\nTwice its argument.\n\n\
         ### `app/base.py::Base`\n\nWhat every service extends.\n",
    );
    support::docs::git(root, &["add", "app", "tests", "package.json"], day_one);
    support::docs::git(root, &["commit", "-q", "-m", "one"], day_one);
    helpers("n * 2");
    support::docs::git(root, &["commit", "-q", "-am", "two"], day_two);
    helpers("n + n");
    support::docs::index_documents(root);
}

/// The project in a group of its own, for the tools that read a group.
fn in_a_group(views: &TwoViews) {
    for (tool, args) in [
        ("group_create", json!({"name": GROUP})),
        (
            "group_add",
            json!({"group_name": GROUP, "repo_name": "project", "path": views.root()}),
        ),
    ] {
        infigraph_mcp::dispatch_tool(tool, &args).unwrap_or_else(|e| panic!("{tool}: {e:#}"));
    }
}

/// A line of an answer with its list in one order: `callers: b, a` is `callers: a, b`,
/// and `2. x` in a numbered list is `x`. Rows come back from the graph in no promised
/// order, and the same rows in another order are the same answer.
fn in_one_order(line: &str) -> String {
    // A row of a list written as code ends in a comma unless it is the last.
    let line = line.trim().trim_end_matches(',');
    let unnumbered = line
        .split_once(". ")
        .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(line, |(_, rest)| rest);
    let (label, list) = unnumbered.split_once(": ").unwrap_or(("", unnumbered));
    let mut parts: Vec<&str> = list.split(", ").collect();
    parts.sort_unstable();
    format!("{label}: {}", parts.join(", "))
}

/// One tool's answers to its calls: sorted lines, so the same rows in another order are
/// the same answer. What a call asked for is written `(asked)` where the answer repeats
/// it: the marker has to come from a row, not from the question.
fn ask(root: &Path, tool: &str, calls: &[Value]) -> String {
    calls
        .iter()
        .map(|call| {
            let started = std::time::Instant::now();
            let mut args = call.clone();
            args["path"] = json!(root);
            // Asking about another view's id is meant to find nothing, and may say so
            // with an error. Any other call has to run: a tool that fails here answers
            // the same both times and would pass while leaking.
            let asks_for_a_copy = call.to_string().contains(MARKER);
            let answer = match infigraph_mcp::dispatch_tool(tool, &args) {
                Ok(text) => text,
                Err(e) if asks_for_a_copy => format!("ERROR: {e:#}"),
                Err(e) => panic!("{tool} {call} should run in this fixture: {e:#}"),
            };
            // A tool that writes its answer to a file answers with the file.
            let written: Vec<String> = answer
                .lines()
                .filter_map(|line| line.split_once("written to: "))
                .filter_map(|(_, file)| std::fs::read_to_string(file.trim()).ok())
                .collect();
            let answer = format!("{answer}\n{}", written.join("\n"));
            let mut answer = answer.replace(&root.display().to_string(), "(root)");
            for asked in call.as_object().into_iter().flat_map(|o| o.values()) {
                if let Some(asked) = asked.as_str().filter(|a| a.contains(MARKER)) {
                    answer = answer.replace(asked, "(asked)");
                }
            }
            let mut lines: Vec<String> = answer.lines().map(in_one_order).collect();
            lines.sort_unstable();
            let call = call.to_string().replace(MARKER, "(other view)");
            if std::env::var_os("SCOPE_LEAK_SHOW").is_some() {
                eprintln!(
                    "==== {tool} {call} ({} ms)\n{}",
                    started.elapsed().as_millis(),
                    lines.join("\n")
                );
            }
            format!("{call} => {}", lines.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ask_all(root: &Path, which: fn(&Kind) -> Option<Calls>) -> Vec<(&'static str, String)> {
    let only = std::env::var("SCOPE_LEAK_ONLY").ok();
    TOOLS
        .iter()
        .filter(|(tool, _)| {
            only.as_deref()
                .is_none_or(|only| only.split(',').any(|name| name == *tool))
        })
        .filter_map(|(tool, kind)| which(kind).map(|calls| (*tool, ask(root, tool, &calls()))))
        .collect()
}

/// The tools of `after` whose answer is not the one in `before`, or carries the marker.
fn leaks(before: &[(&'static str, String)], after: &[(&'static str, String)]) -> Vec<String> {
    before
        .iter()
        .zip(after)
        .filter_map(|((tool, alone), (_, beside))| {
            if let Some(at) = beside.find(MARKER) {
                let from = beside[..at].rfind('\n').map_or(0, |i| i + 1);
                let line = beside[from..].lines().next().unwrap_or("");
                Some(format!("{tool}: prints a row of another view: {line}"))
            } else if alone != beside {
                let differs = alone
                    .lines()
                    .zip(beside.lines())
                    .find(|(a, b)| a != b)
                    .map(|(a, b)| format!("\n    alone:  {a}\n    beside: {b}"))
                    .unwrap_or_else(|| {
                        format!(
                            " ({} lines alone, {} beside)",
                            alone.lines().count(),
                            beside.lines().count()
                        )
                    });
                Some(format!(
                    "{tool}: answers differently with other views in the graph{differs}"
                ))
            } else {
                None
            }
        })
        .collect()
}

/// `tool`'s answer, when it was asked (`SCOPE_LEAK_ONLY` can leave it out).
fn answer<'a>(answers: &'a [(&'static str, String)], tool: &str) -> Option<&'a str> {
    answers
        .iter()
        .find(|(t, _)| *t == tool)
        .map(|(_, text)| text.as_str())
}

#[test]
fn a_tool_answers_the_same_with_other_views_in_the_graph() {
    support::disable_background_watchers();
    let views = two_views::build_view_a();
    with_history(&views);
    in_a_group(&views);
    let reads = |kind: &Kind| match kind {
        Read(calls) => Some(*calls),
        _ => None,
    };

    let alone = ask_all(views.root(), reads);
    views.add_foreign_views();
    let beside = ask_all(views.root(), reads);

    let leaking = leaks(&alone, &beside);
    assert!(
        leaking.is_empty(),
        "{} of {} tools leak:\n{}",
        leaking.len(),
        alone.len(),
        leaking.join("\n")
    );

    // The answers are not vacuous: the tools found the project's rows.
    for (tool, expected) in [
        ("trace_callers", "app/service.py::Service::run"),
        ("get_type_hierarchy", "Service"),
        ("search", DOUBLE),
        ("query_graph", DOUBLE),
        ("group_query", DOUBLE),
        ("group_contracts", "/double"),
        ("visualize", DOUBLE),
        ("review", "double"),
        ("semantic_diff", "double"),
        ("get_dependencies", "left-pad"),
        ("get_doc_context", "Twice its argument"),
        ("export_graph", DOUBLE),
        ("list_files", "app/helpers.py"),
    ] {
        let Some(text) = answer(&alone, tool) else {
            continue;
        };
        assert!(
            text.contains(expected),
            "{tool} should answer with {expected}:\n{text}"
        );
    }
}

/// The tools that read the graph and then store what they found: the same answer with
/// the copies in the graph, and the copies left as they were.
#[test]
fn a_tool_that_stores_what_it_found_leaves_the_other_views_alone() {
    support::disable_background_watchers();
    let views = two_views::build_view_a();
    with_history(&views);
    let read_and_write = |kind: &Kind| match kind {
        ReadAndWrite(calls) => Some(*calls),
        _ => None,
    };

    let alone = ask_all(views.root(), read_and_write);
    views.add_copies();
    let census = two_views::foreign_census(&views.graph_path());
    let beside = ask_all(views.root(), read_and_write);

    let leaking = leaks(&alone, &beside);
    assert!(
        leaking.is_empty(),
        "{} of {} tools leak:\n{}",
        leaking.len(),
        alone.len(),
        leaking.join("\n")
    );
    for (tool, text) in &alone {
        assert!(!text.contains("ERROR:"), "{tool} should run:\n{text}");
    }
    let now = two_views::foreign_census(&views.graph_path());
    let changed: Vec<String> = census
        .iter()
        .zip(&now)
        .filter(|(was, is)| was != is)
        .map(|(was, is)| format!("{was} -> {is}"))
        .collect();
    assert!(
        changed.is_empty(),
        "the tools changed other views' rows: {changed:?}"
    );
}

#[test]
fn the_inventory_names_every_tool() {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs")).unwrap();
    let start = source
        .find("pub fn dispatch_tool(")
        .expect("dispatch_tool in src/lib.rs");
    let body = &source[start..];
    let body = &body[..body.find("\n}\n").unwrap()];
    let dispatched: BTreeSet<String> = body
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let name = line.strip_prefix('"')?;
            let (name, rest) = name.split_once('"')?;
            rest.trim_start()
                .starts_with("=>")
                .then(|| name.to_string())
        })
        .collect();
    assert!(dispatched.len() > 90, "{dispatched:?}");

    let listed: BTreeSet<String> = TOOLS.iter().map(|(tool, _)| tool.to_string()).collect();
    assert_eq!(listed.len(), TOOLS.len(), "a tool is listed twice");
    let missing: Vec<&String> = dispatched.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "tools missing from TOOLS in tests/scope_leak.rs: {missing:?}. Add each as a Read \
         with calls that exercise it, or with the reason it is not a read of the code graph."
    );
    let stale: Vec<&String> = listed.difference(&dispatched).collect();
    assert!(
        stale.is_empty(),
        "TOOLS names tools dispatch_tool no longer has: {stale:?}"
    );
}
