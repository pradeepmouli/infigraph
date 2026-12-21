//! #196: a tool call is scoped to its project once, at dispatch. A
//! subdirectory `path` resolves to the project that owns it, an omitted one
//! means the server's own project, and nothing creates `.infigraph/` in a
//! directory just because a call named it.

use infigraph_mcp::tools::helpers::{
    fit_paths_to_project, log_activity, scope_to_project, startup_project,
};
use serde_json::json;
use std::path::PathBuf;

/// A git repo with a project store at its root, and a source subdirectory.
fn project_with_subdir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join(".infigraph")).unwrap();
    std::fs::write(
        root.join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
        b"",
    )
    .unwrap();
    let sub = root.join("packages").join("codegen").join("src");
    std::fs::create_dir_all(&sub).unwrap();
    (dir, root, sub)
}

fn path_of(args: &serde_json::Value) -> Option<&str> {
    args.get("path").and_then(|p| p.as_str())
}

#[test]
fn a_subdirectory_path_is_scoped_to_the_project_that_owns_it() {
    let (_dir, root, sub) = project_with_subdir();
    let args = scope_to_project("search", json!({"path": sub, "query": "x"}));
    assert_eq!(path_of(&args), Some(root.to_str().unwrap()));
    assert_eq!(args["query"], "x", "other arguments are untouched");
}

#[test]
fn an_omitted_path_means_the_servers_own_project() {
    let args = scope_to_project("search", json!({"query": "x"}));
    assert_eq!(path_of(&args), Some(startup_project().to_str().unwrap()));
    let dot = scope_to_project("search", json!({"path": ".", "query": "x"}));
    assert_eq!(path_of(&dot), path_of(&args), "`.` means the same project");
}

#[test]
fn a_tool_without_a_path_gets_none() {
    let args = scope_to_project("list_languages", json!({}));
    assert!(path_of(&args).is_none(), "{args}");
}

#[test]
fn delete_project_acts_on_exactly_the_store_it_names() {
    let (_dir, _root, sub) = project_with_subdir();
    let args = scope_to_project("delete_project", json!({"path": sub}));
    assert_eq!(path_of(&args), Some(sub.to_str().unwrap()));
}

#[test]
fn activity_is_recorded_in_the_project_store_never_in_a_new_one() {
    let (_dir, root, sub) = project_with_subdir();

    log_activity("search", &json!({"path": sub, "query": "raw"}));
    assert!(
        !sub.join(".infigraph").exists(),
        "a raw subdirectory path must not become a store"
    );

    log_activity(
        "search",
        &scope_to_project("search", json!({"path": sub, "query": "scoped"})),
    );
    assert!(root.join(".infigraph").join("sessions").is_dir());
    assert!(!sub.join(".infigraph").exists());
}

#[test]
fn path_is_optional_in_every_schema_but_delete_projects() {
    for tool in infigraph_mcp::build_tools_list() {
        let name = tool["name"].as_str().unwrap();
        let required: Vec<&str> = tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r.as_str())
            .collect();
        assert_eq!(
            required.contains(&"path"),
            name == "delete_project",
            "{name} requires {required:?}"
        );
    }
}

#[test]
fn a_watch_tool_keeps_its_omitted_path_omitted_and_resolves_a_given_one() {
    // `watcher_id` or "list every watcher" is what no `path` means for these.
    for tool in ["stop_watch", "stop_watch_docs", "get_watch_status"] {
        let args = scope_to_project(tool, json!({"watcher_id": "w1"}));
        assert!(path_of(&args).is_none(), "{tool}: {args}");
    }
    let (_dir, root, sub) = project_with_subdir();
    let args = scope_to_project("get_watch_status", json!({"path": sub}));
    assert_eq!(path_of(&args), Some(root.to_str().unwrap()));
}

/// What dispatch does with a call's `path`: scope it, then fit it.
fn scoped_and_fitted(tool: &str, raw: serde_json::Value) -> (serde_json::Value, Vec<String>) {
    let given = raw.get("path").and_then(|p| p.as_str()).map(str::to_string);
    let mut args = scope_to_project(tool, raw);
    let notes = fit_paths_to_project(tool, given.as_deref(), &mut args);
    (args, notes)
}

#[test]
fn a_subdirectory_path_holds_a_search_to_that_subdirectory() {
    let (_dir, root, sub) = project_with_subdir();
    let (args, notes) = scoped_and_fitted("search", json!({"path": sub, "query": "x"}));
    assert_eq!(path_of(&args), Some(root.to_str().unwrap()));
    assert_eq!(args["file_pattern"], "packages/codegen/src/**");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("`packages/codegen/src/**`"), "{notes:?}");
    assert!(notes[0].contains("a subdirectory"), "{notes:?}");
}

#[test]
fn a_file_path_holds_a_search_to_that_file() {
    let (_dir, root, sub) = project_with_subdir();
    let file = sub.join("emit.ts");
    std::fs::write(&file, "export const x = 1;\n").unwrap();
    let (args, notes) = scoped_and_fitted("search_code", json!({"path": file, "pattern": "x"}));
    assert_eq!(path_of(&args), Some(root.to_str().unwrap()));
    assert_eq!(args["file_pattern"], "packages/codegen/src/emit.ts");
    assert!(notes[0].contains("a file"), "{notes:?}");
}

#[test]
fn the_project_root_an_omitted_path_and_a_given_pattern_change_nothing() {
    let (_dir, root, sub) = project_with_subdir();

    let (args, notes) = scoped_and_fitted("search", json!({"path": root, "query": "x"}));
    assert!(args.get("file_pattern").is_none(), "{args}");
    assert!(notes.is_empty(), "{notes:?}");

    let (args, notes) = scoped_and_fitted("search", json!({"query": "x"}));
    assert!(args.get("file_pattern").is_none(), "{args}");
    assert!(notes.is_empty(), "{notes:?}");

    let raw = json!({"path": sub, "query": "x", "file_pattern": "*.rs"});
    let (args, notes) = scoped_and_fitted("search", raw);
    assert_eq!(args["file_pattern"], "*.rs", "the call's own pattern wins");
    assert!(notes.is_empty(), "{notes:?}");

    // A tool with no `file_pattern` is scoped to the project and nothing more.
    let (args, notes) = scoped_and_fitted("get_stats", json!({"path": sub}));
    assert!(args.get("file_pattern").is_none(), "{args}");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn an_absolute_file_is_made_relative_to_the_project() {
    let (_dir, root, sub) = project_with_subdir();
    let file = sub.join("emit.ts");
    let (args, notes) =
        scoped_and_fitted("get_symbols_in_file", json!({"path": root, "file": file}));
    assert_eq!(args["file"], "packages/codegen/src/emit.ts");
    assert!(notes.is_empty(), "{notes:?}");

    let relative = json!({"path": root, "file": "packages/codegen/src/emit.ts"});
    let (args, _) = scoped_and_fitted("get_symbols_in_file", relative);
    assert_eq!(args["file"], "packages/codegen/src/emit.ts");

    // A file outside the project is left as the call wrote it.
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("x.rs");
    let (args, _) = scoped_and_fitted(
        "get_symbols_in_file",
        json!({"path": root, "file": outside}),
    );
    assert_eq!(args["file"], outside.to_str().unwrap());
}
