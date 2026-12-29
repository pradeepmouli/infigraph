use std::path::Path;
use std::sync::OnceLock;

use serde_json::json;

use infigraph_mcp::tools::analysis::call_graph::{
    tool_detect_dead_code, tool_trace_callees, tool_trace_callers, tool_transitive_impact,
};
use infigraph_mcp::tools::analysis::clones::tool_detect_clones;
use infigraph_mcp::tools::graph::*;
use infigraph_mcp::tools::helpers::log_activity;
use infigraph_mcp::tools::index::tool_index_project;
use infigraph_mcp::tools::search::tool_search;

mod support;

static PROJECT: OnceLock<SharedProject> = OnceLock::new();

struct SharedProject {
    _dir: tempfile::TempDir,
    path: String,
}

unsafe impl Sync for SharedProject {}

fn shared_project() -> &'static SharedProject {
    PROJECT.get_or_init(|| {
        support::disable_background_watchers();
        let dir = tempfile::TempDir::new().expect("tmpdir");
        support::remove_at_exit(dir.path()); // a static is never dropped
        let files: &[(&str, &str)] = &[
            (
                "src/main.py",
                "\
from src.lib import process

def main():
    result = process(\"hello\")
    return result

def unused_helper():
    pass

if __name__ == \"__main__\":
    main()
",
            ),
            (
                "src/lib.py",
                "\
def process(data):
    validated = validate(data)
    return transform(validated)

def validate(data):
    if not data:
        raise ValueError(\"empty\")
    return data.strip()

def transform(data):
    return data.upper()
",
            ),
            (
                "src/models.py",
                "\
class BaseModel:
    def save(self):
        pass

    def delete(self):
        pass

class UserModel(BaseModel):
    def __init__(self, name):
        self.name = name

    def greet(self):
        return f\"Hello {self.name}\"
",
            ),
            (
                "tests/test_lib.py",
                "\
from src.lib import process

def test_process():
    assert process(\"hello\") == \"HELLO\"

def test_validate():
    from src.lib import validate
    assert validate(\"  hi  \") == \"hi\"
",
            ),
        ];
        for (name, content) in files {
            let p = dir.path().join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, content).unwrap();
        }
        let path = dir.path().to_string_lossy().to_string();
        let args = json!({"path": &path});
        tool_index_project(&args).expect("index should succeed");
        SharedProject { _dir: dir, path }
    })
}

fn a(extra: serde_json::Value) -> serde_json::Value {
    let proj = shared_project();
    let mut map = extra.as_object().cloned().unwrap_or_default();
    map.insert("path".into(), json!(&proj.path));
    serde_json::Value::Object(map)
}

// Kuzu doesn't support concurrent connections to the same DB.
// All graph tool tests run sequentially in one test to avoid mmap errors.
#[test]
fn test_graph_tools() {
    // --- get_stats ---
    let result = tool_get_stats(&a(json!({}))).unwrap();
    assert!(
        result.contains("Symbol"),
        "get_stats: missing Symbol count: {result}"
    );
    assert!(
        result.contains("alls") || result.contains("edges"),
        "get_stats: missing edge info: {result}"
    );

    // --- get_symbols_in_file ---
    let result = tool_get_symbols_in_file(&a(json!({"file": "src/lib.py"}))).unwrap();
    assert!(
        result.contains("process"),
        "symbols_in_file: missing process: {result}"
    );
    assert!(
        result.contains("validate"),
        "symbols_in_file: missing validate: {result}"
    );
    assert!(
        result.contains("transform"),
        "symbols_in_file: missing transform: {result}"
    );

    // --- get_graph_schema ---
    let result = tool_get_graph_schema(&a(json!({}))).unwrap();
    assert!(
        result.contains("Symbol"),
        "schema: missing Symbol: {result}"
    );
    assert!(result.contains("CALLS"), "schema: missing CALLS: {result}");

    // --- get_code_snippet (existing) ---
    let result = tool_get_code_snippet(&a(json!({"symbol_id": "src/lib.py::process"}))).unwrap();
    assert!(
        result.contains("process"),
        "snippet: missing function name: {result}"
    );

    // --- get_code_snippet (missing) ---
    let result = tool_get_code_snippet(&a(json!({"symbol_id": "nonexistent::foo"})));
    assert!(result.is_err(), "snippet: missing symbol should error");

    // --- symbol_context ---
    let result = tool_symbol_context(&a(json!({"symbol_id": "src/lib.py::process"}))).unwrap();
    assert!(
        result.contains("process"),
        "symbol_context: missing name: {result}"
    );

    // --- get_complexity ---
    let result = tool_get_complexity(&a(json!({}))).unwrap();
    assert!(
        result.to_lowercase().contains("complexity"),
        "complexity: missing info: {result}"
    );

    // --- find_all_references ---
    let result =
        tool_find_all_references(&a(json!({"symbol_id": "src/lib.py::validate"}))).unwrap();
    assert!(
        result.contains("src/lib.py"),
        "refs: missing defining file: {result}"
    );

    // --- get_api_surface (AIF3X-331 #20) ---
    // Python has no visibility keywords; extract_visibility returns None and the
    // symbols were previously stored with visibility='' and excluded by
    // get_api_surface's WHERE s.visibility = 'public'. default_visibility now
    // marks non-underscore Python symbols public, so they must surface here.
    let result = tool_get_api_surface(&a(json!({}))).unwrap();
    assert!(!result.is_empty(), "api_surface: empty response: {result}");
    assert!(
        result.contains("process"),
        "api_surface: public Python function 'process' must appear (visibility \
         default regressed?): {result}"
    );
    assert!(
        result.contains("BaseModel"),
        "api_surface: public Python class 'BaseModel' must appear: {result}"
    );

    // --- get_file_deps (AIF3X-331 #20b) ---
    // src/main.py has `from src.lib import process`. Import targets are captured
    // as bare module names ("src.lib"), which previously never resolved to a
    // Module file id, so IMPORTS edges were never created and this returned no
    // dependencies. The import-resolution fix in upsert_all_bulk resolves the
    // module name to src/lib.py, so it must now appear as a dependency.
    let result = tool_get_file_deps(&a(json!({"file": "src/main.py"}))).unwrap();
    assert!(
        result.contains("src/main.py") || result.contains("dependencies"),
        "file_deps: missing file name: {result}"
    );
    assert!(
        result.contains("src/lib.py"),
        "file_deps: src/main.py imports src/lib.py — the resolved IMPORTS edge \
         must appear (import module-name→file resolution regressed?): {result}"
    );

    // --- get_type_hierarchy ---
    let result =
        tool_get_type_hierarchy(&a(json!({"symbol_id": "src/models.py::UserModel"}))).unwrap();
    assert!(
        result.contains("BaseModel") || result.contains("UserModel"),
        "type_hierarchy: missing class: {result}"
    );

    // --- get_test_coverage ---
    let result = tool_get_test_coverage(&a(json!({}))).unwrap();
    let lower = result.to_lowercase();
    assert!(
        lower.contains("coverage") || lower.contains("%"),
        "test_coverage: missing info: {result}"
    );

    // --- generate_test_context ---
    let result = tool_generate_test_context(&a(json!({}))).unwrap();
    assert!(
        result.contains("Test Generation Context"),
        "test_ctx: missing header: {result}"
    );
    assert!(
        result.contains("Framework") || result.contains("framework"),
        "test_ctx: missing framework: {result}"
    );

    // --- generate_test_context with file filter ---
    let result = tool_generate_test_context(&a(json!({"file": "src/models.py"}))).unwrap();
    assert!(
        result.contains("Test Generation Context"),
        "test_ctx(file): missing header: {result}"
    );

    // --- generate_test_context with limit ---
    let result = tool_generate_test_context(&a(json!({"limit": 2}))).unwrap();
    assert!(
        result.contains("Test Generation Context"),
        "test_ctx(limit): missing header: {result}"
    );

    // --- list_files ---
    let result = tool_list_files(&a(json!({}))).unwrap();
    assert!(
        result.contains("main.py"),
        "list_files: missing main.py: {result}"
    );
    assert!(
        result.contains("lib.py"),
        "list_files: missing lib.py: {result}"
    );

    // --- list_files with glob ---
    let result = tool_list_files(&a(json!({"glob": "**/*.py"}))).unwrap();
    assert!(
        result.contains(".py"),
        "list_files(glob): missing .py: {result}"
    );

    // --- list_files with a glob nothing matches ---
    // Said, not left empty: the search-fallback hook reads this line.
    let result = tool_list_files(&a(json!({"glob": "**/*.zig"}))).unwrap();
    assert_eq!(result, "No files match '**/*.zig'.");

    // --- query_graph ---
    let result = tool_query_graph(&a(json!({
        "cypher": "MATCH (s:Symbol) WHERE s.kind = 'Function' RETURN s.name LIMIT 5"
    })))
    .unwrap();
    assert!(!result.is_empty(), "query_graph: empty result");

    // --- get_doc_context ---
    let result = tool_get_doc_context(&a(json!({"symbol_id": "src/lib.py::process"}))).unwrap();
    assert!(
        result.contains("process"),
        "doc_context: missing name: {result}"
    );

    // --- search by name ---
    let result = tool_search(&a(json!({"query": "process"}))).unwrap();
    assert!(
        result.contains("process"),
        "search(name): missing: {result}"
    );

    // --- search by kind ---
    let result = tool_search(&a(json!({"query": "model", "kind": "Class"}))).unwrap();
    assert!(
        result.contains("Model") || result.contains("Class"),
        "search(kind): missing: {result}"
    );

    // --- list_projects ---
    let proj = shared_project();
    let result = tool_list_projects(&json!({})).unwrap();
    assert!(
        result.contains(&proj.path) || result.contains("project"),
        "list_projects: missing: {result}"
    );

    // --- log_activity ---
    let args = a(json!({"query": "test"}));
    log_activity("search", &args);
    log_activity("search", &args);
    log_activity("get_latest_session", &args);

    // --- trace_callers include_tests (AIF3X-331 #18) ---
    // src/lib.py::process is called by src/main.py::main (non-test) AND
    // tests/test_lib.py::test_process (a Test-kind symbol). Default includes the
    // test caller; include_tests=false must drop it while keeping main.
    let callers_all = tool_trace_callers(&a(json!({"symbol_id": "src/lib.py::process"}))).unwrap();
    assert!(
        callers_all.contains("test_process"),
        "trace_callers (default) should include the test caller: {callers_all}"
    );
    assert!(
        callers_all.contains("::main"),
        "trace_callers (default) should include the non-test caller main: {callers_all}"
    );

    let callers_no_tests = tool_trace_callers(&a(
        json!({"symbol_id": "src/lib.py::process", "include_tests": false}),
    ))
    .unwrap();
    assert!(
        !callers_no_tests.contains("test_process"),
        "trace_callers(include_tests=false) must exclude the test caller: {callers_no_tests}"
    );
    assert!(
        callers_no_tests.contains("::main"),
        "trace_callers(include_tests=false) must keep the non-test caller main: {callers_no_tests}"
    );

    // --- trace_callees include_tests (AIF3X-331 #18) ---
    // tests/test_lib.py::test_process calls src/lib.py::process. Callees of a
    // non-test symbol here are all non-test, so the filter must not drop them.
    let callees_all = tool_trace_callees(&a(json!({"symbol_id": "src/main.py::main"}))).unwrap();
    let callees_no_tests = tool_trace_callees(&a(
        json!({"symbol_id": "src/main.py::main", "include_tests": false}),
    ))
    .unwrap();
    assert!(
        callees_all.contains("process") && callees_no_tests.contains("process"),
        "trace_callees should keep the non-test callee process in both modes: \
         all={callees_all} / no_tests={callees_no_tests}"
    );

    // --- depth and symbol ids ---
    // main -> process -> validate, so validate's indirect caller is main.
    let direct = tool_trace_callers(&a(json!({"symbol_id": "src/lib.py::validate"}))).unwrap();
    assert!(
        !direct.contains("src/main.py::main") && !direct.contains("hop"),
        "depth 1 is direct callers, one id per line: {direct}"
    );
    let two =
        tool_trace_callers(&a(json!({"symbol_id": "src/lib.py::validate", "depth": 2}))).unwrap();
    assert!(
        two.contains("src/lib.py::process  (hop 1)") && two.contains("src/main.py::main  (hop 2)"),
        "trace_callers depth=2: {two}"
    );
    let down =
        tool_trace_callees(&a(json!({"symbol_id": "src/main.py::main", "depth": 2}))).unwrap();
    assert!(
        down.contains("src/lib.py::process  (hop 1)")
            && down.contains("src/lib.py::validate  (hop 2)"),
        "trace_callees depth=2: {down}"
    );
    let impact = tool_transitive_impact(&a(json!({"symbol_id": "src/lib.py::validate"}))).unwrap();
    assert!(
        impact.contains("src/lib.py::process  (Function, hop 1)")
            && impact.contains("src/main.py::main  (Function, hop 2)"),
        "transitive_impact names each symbol by id with its distance: {impact}"
    );

    // --- error cases ---
    let result = tool_get_stats(&json!({}));
    assert!(result.is_err(), "missing path should error");

    let result = tool_symbol_context(&a(json!({})));
    assert!(result.is_err(), "missing symbol_id should error");

    // --- list_languages (no DB needed) ---
    let result = tool_list_languages(&json!({})).unwrap();
    assert!(result.contains("python"), "should list python");
    assert!(result.contains("rust"), "should list rust");
    assert!(result.contains("typescript"), "should list typescript");

    // --- detect_dead_code: path_prefix limits the report to one subtree (#30) ---
    let all_dead = tool_detect_dead_code(&a(json!({}))).unwrap();
    assert!(
        all_dead.contains("unused_helper") && all_dead.contains("src/main.py"),
        "unscoped report lists the orphan: {all_dead}"
    );
    assert!(!all_dead.contains("Scope:"), "{all_dead}");
    let tests_only = tool_detect_dead_code(&a(json!({"path_prefix": "tests"}))).unwrap();
    assert_eq!(
        tests_only, "No dead code found under tests.",
        "the orphan lives under src/, not tests/"
    );
    let src_only = tool_detect_dead_code(&a(json!({"path_prefix": "./src/"}))).unwrap();
    assert!(
        src_only.contains("Scope: src") && src_only.contains("unused_helper"),
        "src/ (however spelled) keeps its orphan and names the scope: {src_only}"
    );
    let one_file_dead = tool_detect_dead_code(&a(json!({"path_prefix": "src/lib.py"}))).unwrap();
    assert!(
        !one_file_dead.contains("unused_helper"),
        "a file scope reports only that file: {one_file_dead}"
    );
    let none = tool_detect_dead_code(&a(json!({"path_prefix": "no/such/dir"}))).unwrap();
    assert_eq!(none, "No dead code found under no/such/dir.");

    // --- detect_clones: only the scope's symbols are compared ---
    // This project's functions are a few tokens long, under the default
    // `[clones] min_tokens`; what is tested here is scope and threshold, so
    // the minimum is lifted (by the settings group's environment name).
    std::env::set_var("INFIGRAPH_CLONES_MIN_TOKENS", "1");
    // The report says how many symbols it compared, whether or not it found
    // a pair: "across N symbols" with none, "symbols=N," with some.
    let compared = |out: &str| -> usize {
        let tail = out
            .split("across ")
            .nth(1)
            .or_else(|| out.split("symbols=").nth(1))
            .unwrap_or_else(|| panic!("no symbol count in: {out}"));
        tail.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap_or_else(|_| panic!("no symbol count in: {out}"))
    };
    let unscoped = tool_detect_clones(&a(json!({"store_edges": false}))).unwrap();
    let one_file = tool_detect_clones(&a(json!({
        "path_prefix": "src/models.py", "store_edges": false
    })))
    .unwrap();
    let (all, scoped) = (compared(&unscoped), compared(&one_file));
    assert!(
        scoped >= 2 && scoped < all,
        "src/models.py's symbols are a strict subset of the project's: {scoped} of {all}"
    );
    assert!(
        one_file.contains("Scope: src/models.py") || one_file.contains("under src/models.py"),
        "the report names its scope: {one_file}"
    );
    // A scope holding one file must still compare the pairs inside it: with
    // every symbol in the same file, skipping same-file pairs finds nothing.
    // Threshold -1.0 admits any pair, so this tests the comparison, not the
    // embedder.
    let within_file = tool_detect_clones(&a(json!({
        "path_prefix": "src/models.py", "threshold": -1.0, "store_edges": false
    })))
    .unwrap();
    let same_file_pair = within_file.lines().any(|line| {
        line.split_once(" <-> ").is_some_and(|(left, right)| {
            left.trim().starts_with("src/models.py::") && right.starts_with("src/models.py::")
        })
    });
    assert!(
        within_file.contains("pairs found") && same_file_pair,
        "the single file's own symbols are compared: {within_file}"
    );

    // --- delete_project (uses separate project, must run last) ---
    support::disable_background_watchers();
    let del_dir = tempfile::TempDir::new().expect("tmpdir");
    let dp = del_dir.path().join("hello.py");
    std::fs::write(&dp, "def hello(): pass").unwrap();
    let del_path = del_dir.path().to_string_lossy().to_string();
    tool_index_project(&json!({"path": &del_path})).expect("index");

    let result = tool_delete_project(&json!({"path": &del_path})).unwrap();
    assert!(
        result.contains("Deleted") || result.contains("deleted") || result.contains("Removed"),
        "should confirm deletion: {result}"
    );
    let dot_tg = Path::new(&del_path).join(".infigraph");
    assert!(
        !dot_tg.join(infigraph_core::graph::names::STEM).exists(),
        ".infigraph/graph should be removed"
    );

    // A watcher still running when the project is removed at exit would drop
    // its lbug `Database` during process teardown, which aborts.
    support::stop_all_watchers();
}

#[test]
fn index_project_schema_exposes_full_param() {
    let tools = infigraph_mcp::build_tools_list();
    let index_project = tools
        .iter()
        .find(|t| t["name"] == "index_project")
        .expect("index_project tool must be registered");
    let props = &index_project["inputSchema"]["properties"];
    assert!(
        props.get("full").is_some(),
        "index_project schema must expose `full` so MCP clients can request a full reindex: {index_project}"
    );
    assert_eq!(
        props["full"]["type"], "boolean",
        "full must be typed as boolean"
    );
}

#[test]
fn test_doctor_tool_project_scope() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().to_str().unwrap();

    let result = infigraph_mcp::dispatch_tool("doctor", &serde_json::json!({ "path": path }));
    assert!(
        result.is_ok(),
        "doctor tool should not error: {:?}",
        result.err()
    );
    let output = result.unwrap();
    assert!(output.contains("PASS") || output.contains("WARN") || output.contains("FAIL"));
}

#[test]
fn test_doctor_tool_defaults_to_current_dir_when_path_omitted() {
    let result = infigraph_mcp::dispatch_tool("doctor", &serde_json::json!({}));
    assert!(
        result.is_ok(),
        "doctor tool must work with no path argument: {:?}",
        result.err()
    );
}
