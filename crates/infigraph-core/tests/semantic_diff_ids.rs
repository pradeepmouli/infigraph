//! A semantic diff names each changed symbol by its id. Two methods called
//! `new` in one file are two symbols: a change to one is reported as that one,
//! and the other is left out.

use std::path::Path;
use std::process::Command;

use infigraph_languages::bundled_registry;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

const BEFORE: &str = "\
pub struct Walk;
impl Walk {
    pub fn new() -> Self {
        Walk
    }
}
pub struct Impact;
impl Impact {
    pub fn new() -> Self {
        Impact
    }
}
";

#[test]
fn a_change_to_one_of_two_methods_of_a_name_is_reported_as_that_one() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());

    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    git(root, &["init", "-q"]);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/trace.rs"), BEFORE).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "one"]);
    let after = BEFORE.replace("        Walk\n", "        let walk = Walk;\n        walk\n");
    assert_ne!(after, BEFORE);
    std::fs::write(root.join("src/trace.rs"), after).unwrap();
    git(root, &["commit", "-q", "-am", "two"]);

    let registry = bundled_registry().unwrap();
    let diff = infigraph_core::diff::semantic_diff(root, "HEAD~1", "HEAD", &registry).unwrap();
    let ids: Vec<&str> = diff.changes.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["src/trace.rs::Walk::new"], "{:?}", diff.changes);

    let text = infigraph_core::diff::format_diff(&diff);
    assert!(
        text.contains("Method src/trace.rs::Walk::new"),
        "the changed `new` is named by its id: {text}"
    );
    assert!(!text.contains("Impact::new"), "{text}");
}
