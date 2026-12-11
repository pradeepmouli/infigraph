//! `group_add` with a `path` registers a repo by reading its graph's stats.
//! The same process can already hold that graph read-write (the in-process
//! watcher that `index_project` starts), and lbug refuses a second writer,
//! so the registration must not ask for one.

use infigraph_core::CodeIndex;
use infigraph_mcp::tools::groups::{tool_group_add, tool_group_create};
use serde_json::json;

mod support;

#[test]
fn group_add_registers_a_repo_whose_graph_this_process_holds() {
    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    let repo = support::TestProject::with_files(&[("app.py", "def main(): pass\n")]);

    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut held = CodeIndex::open(repo.path(), registry).unwrap();
    held.init().unwrap();

    tool_group_create(&json!({"name": "g"})).unwrap();
    let result = tool_group_add(&json!({
        "group_name": "g",
        "repo_name": "held",
        "path": repo.path_string(),
    }))
    .unwrap();
    assert!(result.contains("Added"), "{result}");
}
