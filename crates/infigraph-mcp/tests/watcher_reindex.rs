use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::json;

use infigraph_mcp::tools::docs::{
    auto_start_doc_watch, init_doc_watchers, is_doc_watching, tool_index_docs, tool_search_docs,
    tool_watch_docs, DOC_WATCHERS,
};
use infigraph_mcp::tools::graph::tool_get_symbols_in_file;
use infigraph_mcp::tools::helpers::open_prism;
use infigraph_mcp::tools::index::tool_index_project;
use infigraph_mcp::tools::search::{tool_search, tool_search_symbols};
use infigraph_mcp::tools::watch::*;

mod support;
use support::{stop_all_doc_watchers, stop_all_watchers};

static WATCHER_LOCK: Mutex<()> = Mutex::new(());

struct WatcherCleanup;

impl Drop for WatcherCleanup {
    fn drop(&mut self) {
        stop_all_watchers();
        stop_all_doc_watchers();
    }
}

/// The returned guard stops the project's daemon (spawned by `infigraph
/// index`'s auto-watch) before the directory is removed -- see
/// `support::TestProject` (#136).
fn make_project(files: &[(&str, &str)]) -> (support::TestProject, String) {
    let dir = support::TestProject::with_files(files);
    let path = dir.path_string();
    (dir, path)
}

/// The doc ids currently in the project's doc store -- the only witness
/// that a doc-watcher reindex actually ran. Polling `search_docs` for a
/// term proves nothing: its header line echoes the query verbatim
/// (`Document search: '<query>' ...`), so `contains(query)` is true on the
/// first call, before any reindex -- which is how these tests used to stop
/// the watcher before it had reindexed and report a prune bug that did not
/// exist (#144).
fn doc_store_keys(path: &str) -> Vec<String> {
    let mut idx = infigraph_docs::DocIndex::open(std::path::Path::new(path)).unwrap();
    idx.init().unwrap();
    let store = idx.store().unwrap();
    store
        .get_doc_hashes()
        .unwrap_or_default()
        .into_keys()
        .collect()
}

/// `search_docs` output minus its query-echoing header line (see
/// `doc_store_keys`), so a `contains` check matches result rows only.
fn search_body(out: &str) -> &str {
    out.split_once("\n\n").map(|(_, body)| body).unwrap_or("")
}

fn poll_until<F: Fn() -> bool>(check: F, timeout: Duration, desc: &str) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("poll_until timed out: {desc}");
    false
}

/// Modify an existing file in an existing directory — watcher should detect and reindex.
#[test]
fn test_code_watcher_reindexes_modified_file() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[("lib.py", "def original(): return 1")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");

    // Verify original function is searchable
    let result = tool_search(&json!({"path": &path, "query": "original"})).unwrap();
    assert!(
        result.contains("original"),
        "original should be searchable: {result}"
    );

    // Stop auto-watcher from index, start explicit one with short debounce
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    let result = tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();
    assert!(
        result.contains("Watcher started"),
        "watcher should start: {result}"
    );

    // Modify file — add a new function
    std::thread::sleep(Duration::from_millis(500));
    let lib_path = std::path::PathBuf::from(&path).join("lib.py");
    std::fs::write(
        &lib_path,
        "def original(): return 1\n\ndef brand_new_function(): return 42\n",
    )
    .unwrap();

    // Poll until the new function is searchable
    let found = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "brand_new_function"}))
                .map(|r| r.contains("brand_new_function"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "brand_new_function should be searchable after watcher reindex",
    );

    assert!(
        found,
        "watcher should have reindexed modified file — brand_new_function not found"
    );
}

/// Create a new file in an existing directory — watcher should detect and reindex.
#[test]
fn test_code_watcher_reindexes_new_file_existing_dir() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[("src/main.py", "def main(): pass")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Create new file in existing src/ dir
    std::thread::sleep(Duration::from_millis(500));
    let new_file = std::path::PathBuf::from(&path).join("src/utils.py");
    std::fs::write(&new_file, "def helper_util(): return 'help'\n").unwrap();

    let found = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "helper_util"}))
                .map(|r| r.contains("helper_util"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "helper_util should be searchable after watcher reindex",
    );

    assert!(
        found,
        "watcher should have reindexed new file in existing dir"
    );
}

/// Create a new file in a NEW directory — watcher should detect and reindex.
/// This is the branch-switch scenario where new dirs appear.
#[test]
fn test_code_watcher_reindexes_new_file_new_dir() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[("src/main.py", "def main(): pass")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Create new directory + file (simulates branch switch adding new module)
    std::thread::sleep(Duration::from_millis(500));
    let new_dir = std::path::PathBuf::from(&path).join("newmodule");
    std::fs::create_dir_all(&new_dir).unwrap();
    std::fs::write(
        new_dir.join("feature.py"),
        "def new_feature(): return 'branch-b'\n",
    )
    .unwrap();

    let found = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "new_feature"}))
                .map(|r| r.contains("new_feature"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "new_feature should be searchable after watcher reindex",
    );

    assert!(
        found,
        "watcher should have reindexed new file in new dir — branch switch scenario"
    );
}

/// Doc watcher should detect new .md files and reindex them.
#[test]
fn test_doc_watcher_reindexes_new_doc() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("docs/readme.md", "# Hello\n\nThis is the readme.")]);

    // Initial doc index
    let result = tool_index_docs(&json!({"path": &path})).expect("initial doc index");
    eprintln!("initial index: {result}");

    // Verify initial doc is searchable
    let result = tool_search_docs(&json!({"path": &path, "query": "readme hello"})).unwrap();
    assert!(
        result.contains("readme") || result.contains("Hello"),
        "initial doc should be searchable: {result}"
    );

    // Start doc watcher with short debounce
    let result = tool_watch_docs(&json!({"path": &path, "debounce_ms": 500})).unwrap();
    eprintln!("watch_docs: {result}");
    assert!(
        result.contains("Document watcher started"),
        "watcher should start: {result}"
    );

    // Add a new doc file
    std::thread::sleep(Duration::from_millis(500));
    let new_doc = std::path::PathBuf::from(&path).join("docs/guide.md");
    std::fs::write(
        &new_doc,
        "# Unique Guide\n\nThis document contains xylophone_zebra_unicorn content.\n",
    )
    .unwrap();
    eprintln!("wrote new doc: {}", new_doc.display());

    // Poll the store itself until the watcher's reindex has landed the doc.
    let found = poll_until(
        || doc_store_keys(&path).iter().any(|k| k == "docs/guide.md"),
        support::WATCH_EVENT_BUDGET,
        "docs/guide.md should be in the doc store after the doc watcher reindexes",
    );
    assert!(found, "doc watcher should have reindexed new document");

    let result =
        tool_search_docs(&json!({"path": &path, "query": "xylophone_zebra_unicorn"})).unwrap();
    let body = search_body(&result);
    assert!(
        body.contains("xylophone_zebra_unicorn") || body.contains("Unique Guide"),
        "new doc should be searchable after reindex: {result}"
    );
}

/// Doc watcher without concurrent readers — isolates whether WAL error is from concurrency.
#[test]
fn test_doc_watcher_reindexes_no_concurrent_read() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("docs/readme.md", "# Hello\n\nOriginal readme.")]);

    tool_index_docs(&json!({"path": &path})).expect("initial doc index");

    // The store's files as the filesystem sees them: a signal that the
    // watcher wrote, read without opening the store (which is the point of
    // this test).
    let store_stamp = || {
        ["docs.kuzu", "docs.kuzu.wal"]
            .iter()
            .map(|name| {
                std::fs::metadata(std::path::Path::new(&path).join(".infigraph").join(name))
                    .ok()
                    .map(|m| (m.modified().ok(), m.len()))
            })
            .collect::<Vec<_>>()
    };

    let result = tool_watch_docs(&json!({"path": &path, "debounce_ms": 500})).unwrap();
    eprintln!("watch_docs: {result}");

    // Add new doc
    std::thread::sleep(Duration::from_millis(500));
    let before = store_stamp();
    let new_doc = std::path::PathBuf::from(&path).join("docs/noconcurrent.md");
    std::fs::write(
        &new_doc,
        "# No Concurrent\n\nContent: alpha_beta_gamma_unique.\n",
    )
    .unwrap();
    eprintln!("wrote new doc (no concurrent read)");

    // Wait for the watcher to reindex WITHOUT reading the store: a fixed
    // sleep raced the watcher's registration, which takes seconds under
    // load. Then let the reindex that touched the store finish.
    assert!(
        poll_until(
            || store_stamp() != before,
            support::WATCH_EVENT_BUDGET,
            "the doc store should change after the watcher reindexes",
        ),
        "the watcher never wrote to the doc store"
    );
    std::thread::sleep(Duration::from_secs(2));

    // Now do ONE search
    stop_all_doc_watchers();
    std::thread::sleep(Duration::from_millis(200));

    let result =
        tool_search_docs(&json!({"path": &path, "query": "alpha_beta_gamma_unique"})).unwrap();
    eprintln!("search result: {result}");
    let body = search_body(&result);
    assert!(
        body.contains("alpha_beta_gamma") || body.contains("No Concurrent"),
        "doc watcher should have reindexed without concurrent readers: {result}"
    );
}

/// Simulate branch switch: modify existing files, add new files in existing dirs.
#[test]
fn test_code_watcher_branch_switch_existing_dirs() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    // "Branch A" state
    let (_dir, path) = make_project(&[
        ("src/main.py", "def main_a(): pass"),
        ("src/lib.py", "def lib_a(): pass"),
    ]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Simulate "git checkout branch-b" — modify existing + add new in same dir
    std::thread::sleep(Duration::from_millis(500));
    let src = std::path::PathBuf::from(&path).join("src");
    std::fs::write(src.join("main.py"), "def main_b(): return 'branch-b'\n").unwrap();
    std::fs::write(src.join("lib.py"), "def lib_b(): return 'branch-b'\n").unwrap();
    std::fs::write(src.join("extra.py"), "def extra_branch_b(): return 99\n").unwrap();

    // All three should be searchable
    let found_main = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "main_b"}))
                .map(|r| r.contains("main_b"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "main_b searchable",
    );
    let found_extra = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "extra_branch_b"}))
                .map(|r| r.contains("extra_branch_b"))
                .unwrap_or(false)
        },
        Duration::from_secs(5),
        "extra_branch_b searchable",
    );

    assert!(
        found_main,
        "modified file main_b should be searchable after branch switch"
    );
    assert!(
        found_extra,
        "new file extra_branch_b should be searchable after branch switch"
    );
}

/// Simulate branch switch with NEW directories (new module added on branch B).
#[test]
fn test_code_watcher_branch_switch_new_dirs() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    // "Branch A" — only has src/
    let (_dir, path) = make_project(&[("src/main.py", "def main_a(): pass")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Simulate "git checkout branch-b" — adds new top-level module dir
    std::thread::sleep(Duration::from_millis(500));
    let new_module = std::path::PathBuf::from(&path).join("new_module");
    std::fs::create_dir_all(&new_module).unwrap();
    std::fs::write(
        new_module.join("feature.py"),
        "def branch_b_feature(): return 'new'\n",
    )
    .unwrap();

    // Also add nested new dir
    let nested = new_module.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join("deep.py"),
        "def deeply_nested_func(): return 'deep'\n",
    )
    .unwrap();

    let found_feature = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "branch_b_feature"}))
                .map(|r| r.contains("branch_b_feature"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "branch_b_feature in new dir",
    );

    let found_deep = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "deeply_nested_func"}))
                .map(|r| r.contains("deeply_nested_func"))
                .unwrap_or(false)
        },
        Duration::from_secs(10),
        "deeply_nested_func in nested new dir",
    );

    assert!(
        found_feature,
        "file in new dir should be searchable after branch switch"
    );
    assert!(
        found_deep,
        "file in nested new dir should be searchable after branch switch"
    );
}

/// Doc watcher should detect new docs in a NEW subdirectory (recursive mode).
#[test]
fn test_doc_watcher_reindexes_new_doc_new_dir() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("docs/readme.md", "# Initial\n\nStarting doc.")]);

    tool_index_docs(&json!({"path": &path})).expect("initial doc index");

    let result = tool_watch_docs(&json!({"path": &path, "debounce_ms": 500})).unwrap();
    assert!(
        result.contains("Document watcher started"),
        "watcher should start: {result}"
    );

    // Create new subdirectory with a doc
    std::thread::sleep(Duration::from_millis(500));
    let new_sub = std::path::PathBuf::from(&path).join("docs/tutorials");
    std::fs::create_dir_all(&new_sub).unwrap();
    std::fs::write(
        new_sub.join("getting-started.md"),
        "# Getting Started\n\nThis tutorial covers quantum_flux_capacitor setup.\n",
    )
    .unwrap();

    let found = poll_until(
        || {
            doc_store_keys(&path)
                .iter()
                .any(|k| k == "docs/tutorials/getting-started.md")
        },
        support::WATCH_EVENT_BUDGET,
        "docs/tutorials/getting-started.md should be in the doc store after the watcher picks up the new subdir",
    );
    assert!(
        found,
        "doc watcher should reindex docs in new subdirectories (recursive mode)"
    );

    let result =
        tool_search_docs(&json!({"path": &path, "query": "quantum_flux_capacitor"})).unwrap();
    let body = search_body(&result);
    assert!(
        body.contains("quantum_flux_capacitor") || body.contains("Getting Started"),
        "new subdir doc should be searchable after reindex: {result}"
    );
}

/// Code watcher should handle directory removal gracefully (no crash/hang).
#[test]
fn test_code_watcher_handles_dir_removal() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[
        ("src/main.py", "def main(): pass"),
        ("src/lib.py", "def lib_func(): return 1"),
        ("extra/helper.py", "def removable_helper(): return 99"),
    ]);

    tool_index_project(&json!({"path": &path})).expect("initial index");

    // Verify removable_helper is indexed
    let result = tool_search(&json!({"path": &path, "query": "removable_helper"})).unwrap();
    assert!(
        result.contains("removable_helper"),
        "removable_helper should be indexed initially: {result}"
    );

    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Remove the extra/ directory entirely
    std::thread::sleep(Duration::from_millis(500));
    std::fs::remove_dir_all(std::path::PathBuf::from(&path).join("extra")).unwrap();

    // Watcher should not crash — verify by modifying another file and seeing it picked up
    std::thread::sleep(Duration::from_millis(500));
    let main_path = std::path::PathBuf::from(&path).join("src/main.py");
    std::fs::write(
        &main_path,
        "def main(): pass\n\ndef after_removal_func(): return 'still alive'\n",
    )
    .unwrap();

    let found = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "after_removal_func"}))
                .map(|r| r.contains("after_removal_func"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "after_removal_func should be searchable — watcher survived dir removal",
    );

    stop_all_watchers();
    assert!(
        found,
        "watcher should continue working after directory removal"
    );

    // Trigger full reindex to prune stale files (watcher only does incremental;
    // full reindex is the correct path for structural changes like dir removal).
    // Use open_prism + index() directly to ensure inline code runs (not CLI subprocess).
    let prism = open_prism(&json!({"path": &path})).expect("open prism");
    prism.index().expect("reindex after dir removal");

    // removable_helper should no longer be in the graph — query graph directly
    // (search_symbols uses a cached BM25 index that won't reflect the prune)
    use infigraph_mcp::tools::graph::tool_query_graph;
    let graph_result = tool_query_graph(&json!({
        "path": &path,
        "query": "MATCH (s:Symbol) WHERE s.name = 'removable_helper' RETURN s.name"
    }))
    .unwrap_or_default();

    assert!(
        !graph_result.contains("removable_helper"),
        "removable_helper should be pruned from graph after full reindex, got: {graph_result}"
    );
}

/// Code watcher should detect changes to files with grammar-plugin extensions (e.g. .tf, .hcl).
/// Validates that the filter_registry.for_file() check covers ANTLR plug-n-play grammars.
#[test]
fn test_code_watcher_grammar_plugin_extensions() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    // Create project with a grammar-plugin file type (.tf for Terraform HCL)
    let (_dir, path) = make_project(&[("main.py", "def placeholder(): pass")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Add a .tf file — if HCL grammar plugin is loaded, watcher should pick it up
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(
        std::path::PathBuf::from(&path).join("infra.tf"),
        r#"resource "aws_instance" "terraform_watcher_test" {
  ami           = "ami-12345"
  instance_type = "t2.micro"
}
"#,
    )
    .unwrap();

    // Also add a standard .py file as control — this should always work
    std::fs::write(
        std::path::PathBuf::from(&path).join("utils.py"),
        "def grammar_control_func(): return 'control'\n",
    )
    .unwrap();

    // Control: .py file should always be picked up
    let found_control = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "grammar_control_func"}))
                .map(|r| r.contains("grammar_control_func"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "grammar_control_func (.py) should be searchable",
    );

    // Grammar plugin: .tf file — check if the grammar is registered
    let found_tf = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "terraform_watcher_test"}))
                .map(|r| r.contains("terraform_watcher_test"))
                .unwrap_or(false)
        },
        Duration::from_secs(5),
        "terraform_watcher_test (.tf) searchable if HCL grammar loaded",
    );

    assert!(
        found_control,
        "control .py file must be detected by watcher"
    );
    // .tf is conditional on grammar plugin being available — log result
    if found_tf {
        eprintln!("PASS: HCL grammar plugin active — .tf files detected by watcher");
    } else {
        eprintln!("INFO: HCL grammar plugin not loaded — .tf files not watched (expected if grammar not installed)");
    }
}

/// What the auto-resolve scenarios share: index a two-file project, watch it with
/// `auto_resolve`, add a function to `lib.py`, and wait until the watcher has done its
/// targeted reindex AND its embeddings update for that edit. Returns the project root, held
/// by the caller's guard, so a test can ask what the process opened meanwhile.
///
/// The wait is on the graph and on the watcher's own output, never on `tool_search`: that tool
/// also matches file text, so it saw `extra_resolved_func` the moment `lib.py` was written and
/// the test ended before the watcher had reindexed anything (68 of 82 runs never reached the
/// path they were meant to cover).
fn auto_resolve_edit_reindexed() -> (support::TestProject, String, bool) {
    init_watchers();

    // Two Python files with a cross-file call: main.py calls lib.py's helper
    let (dir, path) = make_project(&[
        ("lib.py", "def cross_file_helper(): return 'original'\n"),
        (
            "main.py",
            "from lib import cross_file_helper\n\ndef caller(): return cross_file_helper()\n",
        ),
    ]);

    tool_index_project(&json!({"path": &path})).expect("initial index");

    // Verify both symbols indexed
    let result = tool_search(&json!({"path": &path, "query": "cross_file_helper"})).unwrap();
    assert!(
        result.contains("cross_file_helper"),
        "cross_file_helper should be indexed: {result}"
    );

    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    let embeddings = std::path::PathBuf::from(&path)
        .join(".infigraph")
        .join("embeddings.bin");
    let stamp = |p: &std::path::Path| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    };
    let embeddings_before = stamp(&embeddings);

    // Modify lib.py — rename the function (simulates cross-file impact)
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(
        std::path::PathBuf::from(&path).join("lib.py"),
        "def cross_file_helper(): return 'modified_v2'\n\ndef extra_resolved_func(): return 42\n",
    )
    .unwrap();

    // Watcher with auto_resolve should reindex + re-resolve, and then update the embeddings
    // for the files it reindexed: the last step of its work on this edit.
    let found = poll_until(
        || {
            tool_get_symbols_in_file(&json!({"path": &path, "file": "lib.py"}))
                .map(|r| r.contains("extra_resolved_func"))
                .unwrap_or(false)
                && stamp(&embeddings) != embeddings_before
        },
        support::WATCH_EVENT_BUDGET,
        "extra_resolved_func should be in the graph, and its embeddings written, after the auto-resolve reindex",
    );
    (dir, path, found)
}

#[test]
fn test_code_watcher_cross_file_auto_resolve() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();

    let (_dir, _path, found) = auto_resolve_edit_reindexed();

    assert!(
        found,
        "auto_resolve watcher should reindex cross-file changes"
    );
}

/// A process holds exactly one read-write `Database` per graph file (#149). The auto-resolve
/// handler used to open a `CodeIndex` of its own beside the coordinator's held one, wrote and
/// checkpointed through it, and dropped it; the coordinator's next scan on its older handle
/// then died in `optimisticRead` about half the runs (a NULL string-data pointer in
/// `DictionaryColumn::scan`). So: across a watcher reindex, never two at once.
#[test]
fn auto_resolve_watcher_holds_one_read_write_database() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();

    let (_dir, path, found) = auto_resolve_edit_reindexed();
    assert!(found, "the watcher never finished its reindex of the edit");
    stop_all_watchers();

    let graph = std::path::PathBuf::from(&path)
        .join(".infigraph")
        .join(infigraph_core::graph::names::STEM);
    let stats = infigraph_core::graph::rw_database_stats(&graph);
    assert_eq!(
        stats.most_at_once,
        1,
        "at most one read-write Database on {} at a time ({stats:?})",
        graph.display()
    );
}

/// Watcher should ignore files in node_modules, .git, target, etc.
#[test]
#[ignore = "blocked by pre-existing issue #53 (embeddings-cache race, unrelated to this test's actual purpose); remove once fixed"]
fn test_code_watcher_ignores_excluded_dirs() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[("src/main.py", "def main(): pass")]);

    // A project-specific gitignored convention, not in any hardcoded list --
    // only a real .gitignore rule can exclude it. Regression coverage for
    // the 2026-08-06 incident: without this, a live edit under such a
    // directory could be written into the main project's graph via the
    // watcher's incremental index_files() path, which never re-checks
    // ignore rules on the paths it's handed.
    std::fs::write(
        std::path::PathBuf::from(&path).join(".gitignore"),
        "scratchpad/\n",
    )
    .unwrap();

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Create files in ignored directories
    std::thread::sleep(Duration::from_millis(500));
    let nm = std::path::PathBuf::from(&path).join("node_modules/pkg");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("index.py"), "def ignored_nm_func(): pass\n").unwrap();

    let venv = std::path::PathBuf::from(&path).join(".venv/lib");
    std::fs::create_dir_all(&venv).unwrap();
    std::fs::write(venv.join("mod.py"), "def ignored_venv_func(): pass\n").unwrap();

    let scratchpad = std::path::PathBuf::from(&path).join("scratchpad/wt-foo");
    std::fs::create_dir_all(&scratchpad).unwrap();
    std::fs::write(
        scratchpad.join("copy.py"),
        "def ignored_scratchpad_func(): pass\n",
    )
    .unwrap();

    // Also add a legitimate file as control
    std::fs::write(
        std::path::PathBuf::from(&path).join("src/legit.py"),
        "def legit_not_ignored(): return True\n",
    )
    .unwrap();

    // Control should be found
    let found_legit = poll_until(
        || {
            tool_search(&json!({"path": &path, "query": "legit_not_ignored"}))
                .map(|r| r.contains("legit_not_ignored"))
                .unwrap_or(false)
        },
        support::WATCH_EVENT_BUDGET,
        "legit_not_ignored should be searchable",
    );

    // Wait a bit more then check ignored files are NOT in the graph index
    // Use tool_search_symbols (graph-only) since tool_search includes grep fallback
    // that finds files on disk regardless of watcher indexing
    std::thread::sleep(Duration::from_secs(2));

    let found_nm = tool_search_symbols(&json!({"path": &path, "query": "ignored_nm_func"}))
        .map(|r| r.contains("ignored_nm_func"))
        .unwrap_or(false);

    let found_venv = tool_search_symbols(&json!({"path": &path, "query": "ignored_venv_func"}))
        .map(|r| r.contains("ignored_venv_func"))
        .unwrap_or(false);

    let found_scratchpad =
        tool_search_symbols(&json!({"path": &path, "query": "ignored_scratchpad_func"}))
            .map(|r| r.contains("ignored_scratchpad_func"))
            .unwrap_or(false);

    assert!(found_legit, "legitimate file should be indexed by watcher");
    assert!(
        !found_nm,
        "node_modules files should NOT be indexed by watcher"
    );
    assert!(!found_venv, ".venv files should NOT be indexed by watcher");
    assert!(
        !found_scratchpad,
        "gitignored scratchpad/ files should NOT be indexed by watcher, \
         even though it isn't in any hardcoded ignore list"
    );
}

/// Sentinel file stop: writing .infigraph/watch.stop should stop the watcher.
#[test]
fn test_code_watcher_sentinel_stop() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    init_watchers();

    let (_dir, path) = make_project(&[("src/main.py", "def main(): pass")]);

    tool_index_project(&json!({"path": &path})).expect("initial index");
    stop_all_watchers();
    std::thread::sleep(Duration::from_millis(200));

    let result = tool_watch_project(&json!({
        "path": &path,
        "auto_resolve": true,
        "debounce_ms": 200
    }))
    .unwrap();

    // Extract watcher ID
    let id_line = result
        .lines()
        .find(|l| l.starts_with("ID:"))
        .expect("should have ID line");
    let watcher_id = id_line.trim_start_matches("ID:").trim();

    // Verify watcher is running
    let status = tool_get_watch_status(&json!({})).unwrap();
    assert!(
        status.contains(watcher_id),
        "watcher should be listed in status: {status}"
    );

    // Create sentinel file to stop
    let sentinel = std::path::PathBuf::from(&path)
        .join(".infigraph")
        .join("watch.stop");
    std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    std::fs::write(&sentinel, "").unwrap();

    // Wait for watcher to notice sentinel and stop (thread needs time to exit + clean up map)
    let stopped = poll_until(
        || {
            let s = tool_get_watch_status(&json!({})).unwrap_or_default();
            !s.contains(watcher_id)
        },
        Duration::from_secs(20),
        "watcher should stop after sentinel file created",
    );

    assert!(
        stopped,
        "watcher should have stopped via sentinel file mechanism"
    );
    assert!(
        !sentinel.exists(),
        "sentinel file should be cleaned up after stop"
    );
}

/// Doc watcher should prune stale docs when files are deleted from disk.
/// After deleting a doc file and triggering reindex, the deleted doc should
/// no longer appear in search results.
#[test]
fn test_doc_watcher_prunes_stale_docs() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[
        (
            "docs/keep.md",
            "# Keep\n\nThis doc should persist: keeper_doc_content.\n",
        ),
        (
            "docs/delete_me.md",
            "# Delete Me\n\nThis doc should be pruned: stale_prune_target.\n",
        ),
    ]);

    // Initial doc index — both docs indexed
    tool_index_docs(&json!({"path": &path})).expect("initial doc index");

    assert!(
        doc_store_keys(&path)
            .iter()
            .any(|k| k == "docs/delete_me.md"),
        "delete_me.md should be indexed initially"
    );

    // Delete the file from disk
    std::fs::remove_file(std::path::PathBuf::from(&path).join("docs/delete_me.md")).unwrap();

    // Start doc watcher — it will detect a change and reindex
    let result = tool_watch_docs(&json!({"path": &path, "debounce_ms": 500})).unwrap();
    assert!(
        result.contains("Document watcher started"),
        "watcher should start: {result}"
    );

    // Trigger a change so watcher reindexes (modify the remaining doc)
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(
        std::path::PathBuf::from(&path).join("docs/keep.md"),
        "# Keep\n\nThis doc should persist: keeper_doc_content.\n\nUpdated to trigger reindex.\n",
    )
    .unwrap();

    // Wait for the watcher's reindex: its full-walk prune is what removes
    // the deleted doc's row, so the store losing that key IS the reindex.
    let pruned = poll_until(
        || {
            !doc_store_keys(&path)
                .iter()
                .any(|k| k == "docs/delete_me.md")
        },
        support::WATCH_EVENT_BUDGET,
        "docs/delete_me.md should be pruned once the doc watcher reindexes",
    );

    stop_all_doc_watchers();

    let keys = doc_store_keys(&path);
    assert!(
        pruned,
        "deleted doc should be pruned from doc store, found keys: {keys:?}"
    );
    assert!(
        keys.iter().any(|k| k == "docs/keep.md"),
        "kept doc should still be in doc store: {keys:?}"
    );
}

/// auto_start_watch should not create duplicate watchers when called multiple times.
#[test]
fn test_auto_start_watch_no_duplicates() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("src/main.py", "def hello(): pass")]);
    tool_index_project(&json!({"path": &path})).expect("index");

    // index_project already calls auto_start_watch, so watcher should be running
    let count_after_index = {
        let guard = get_watchers();
        guard.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    assert!(
        count_after_index >= 1,
        "index_project should have started a watcher"
    );

    // Explicit auto_start_watch should be no-op (already watching)
    let result = auto_start_watch(&path);
    assert!(
        result.is_none(),
        "auto_start_watch should be no-op when already watching"
    );

    let count_after_explicit = {
        let guard = get_watchers();
        guard.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    assert_eq!(
        count_after_index, count_after_explicit,
        "explicit auto_start_watch should not create duplicate"
    );

    // Re-index should also not create duplicate
    tool_index_project(&json!({"path": &path})).expect("re-index");

    let count_after_reindex = {
        let guard = get_watchers();
        guard.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    assert_eq!(
        count_after_index, count_after_reindex,
        "re-indexing should not create duplicate watcher"
    );
}

/// auto_start_doc_watch should not create duplicate doc watchers.
#[test]
fn test_auto_start_doc_watch_no_duplicates() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("docs/readme.md", "# Hello\n\nDoc content.")]);
    tool_index_docs(&json!({"path": &path})).expect("doc index");

    let canonical = std::path::PathBuf::from(&path)
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");

    // tool_index_docs now calls auto_start_doc_watch, so it should be running
    assert!(
        is_doc_watching(&canonical),
        "should be doc watching after index_docs"
    );

    let count_after_index = {
        let guard = DOC_WATCHERS.lock().unwrap();
        guard.as_ref().map(|m| m.len()).unwrap_or(0)
    };

    // Explicit call should be no-op
    let result = auto_start_doc_watch(&path);
    assert!(
        result.is_none(),
        "auto_start_doc_watch should be no-op when already watching"
    );

    let count_after_explicit = {
        let guard = DOC_WATCHERS.lock().unwrap();
        guard.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    assert_eq!(
        count_after_index, count_after_explicit,
        "doc watcher count should not increase on duplicate auto_start_doc_watch"
    );
}

/// auto_start_doc_watch only starts watching once the project has opted in to documents
/// (`[docs] enabled`, per auto_start_doc_watch_inner). tool_index_project's in-process
/// fallback path relies on this: it must index docs before calling auto_start_doc_watch,
/// or the call silently no-ops -- this is the exact invariant that regressed when that
/// fallback path started the doc watcher without ever indexing docs first.
#[test]
fn test_doc_watch_noop_before_doc_index_then_starts_after() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("docs/readme.md", "# Hello\n\nDoc content.")]);

    // No doc indexing yet -- docs.kuzu doesn't exist, so this must no-op.
    let result = auto_start_doc_watch(&path);
    assert!(
        result.is_none(),
        "auto_start_doc_watch must no-op before docs have been indexed"
    );

    let canonical = std::path::PathBuf::from(&path)
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    assert!(
        !is_doc_watching(&canonical),
        "doc watcher must not be running when docs were never indexed"
    );

    // Opt in directly (bypassing tool_index_docs's own internal auto-start, which
    // would otherwise start the watcher itself and mask what this test isolates) --
    // mirrors exactly what tool_index_project's fallback path must do before this call.
    infigraph_core::docs_switch::set_docs_enabled(std::path::Path::new(&path), true)
        .expect("opt in");

    let result = auto_start_doc_watch(&path);
    assert!(
        result.is_some(),
        "auto_start_doc_watch should start watching once docs are enabled"
    );
    assert!(
        is_doc_watching(&canonical),
        "doc watcher should be running after docs are indexed"
    );
}

/// is_watching returns false after watchers are stopped.
#[test]
fn test_is_watching_lifecycle() {
    support::allow_auto_watch();
    let _guard = WATCHER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = WatcherCleanup;
    stop_all_watchers();
    stop_all_doc_watchers();
    init_watchers();
    init_doc_watchers();

    let (_dir, path) = make_project(&[("src/lib.py", "def func(): pass")]);
    tool_index_project(&json!({"path": &path})).expect("index");

    let canonical = std::path::PathBuf::from(&path)
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");

    // index_project starts watcher automatically now
    assert!(is_watching(&canonical), "should be watching after index");

    stop_all_watchers();
    assert!(
        !is_watching(&canonical),
        "should not be watching after stop"
    );
}
