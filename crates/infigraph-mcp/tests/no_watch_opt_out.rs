//! `INFIGRAPH_NO_WATCH` (and the CI detectors beside it) stops every
//! automatic watcher, on either backend. The daemon start always checked it;
//! the in-process path did not, so a process that asked for no watchers got
//! one from a search or an index call, and its graph could be dropped while
//! the process was exiting.
//!
//! A binary of its own: the variable is process-global.

mod support;

#[test]
fn no_watch_stops_the_in_process_auto_start() {
    support::disable_background_watchers();
    std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    let project = support::TestProject::with_files(&[("a.py", "def a():\n    pass\n")]);
    std::fs::create_dir_all(project.path().join(".infigraph")).unwrap();
    let root = project.path().canonicalize().unwrap();
    let path = root.to_string_lossy().replace('\\', "/");

    use infigraph_mcp::tools::watch::{
        auto_start_watch, auto_start_watch_opportunistic, is_watching,
    };
    assert_eq!(auto_start_watch(&path), None);
    // What `search` and `index_project` call: it ignores the `--no-watch`
    // flag, but not this opt-out.
    assert_eq!(auto_start_watch_opportunistic(&path), None);
    assert!(!is_watching(&path));
}
