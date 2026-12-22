//! Every tool that names a symbol writes it the same way: kind, then the id,
//! then its lines (`Method src/shop.py::Basket::add  L4-5`), so a line of one
//! answer is the argument of the next call. The project here has two methods
//! called `add` in two classes: a name alone does not say which.

use serde_json::{json, Value};
use std::path::Path;

use infigraph_mcp::tools::analysis::{
    tool_detect_changes, tool_detect_dead_code, tool_get_architecture, tool_git_summary,
    tool_semantic_diff,
};
use infigraph_mcp::tools::docs::tool_review;
use infigraph_mcp::tools::graph::{
    tool_find_all_references, tool_generate_test_context, tool_get_api_surface,
    tool_get_code_snippet, tool_get_complexity, tool_get_doc_context, tool_get_skeleton,
    tool_get_symbols_in_file, tool_get_test_coverage, tool_get_type_hierarchy,
};
use infigraph_mcp::tools::memory_context::tool_memory_context;
use infigraph_mcp::tools::search::{tool_search, tool_search_symbols, tool_semantic_search};

mod support;
use support::docs::{code_project, git, reindex_code, write};

const SHOP: &str = "\
from app import compute_total


class Basket:
    def add(self, item):
        self.items.append(item)

    def total(self):
        return compute_total(self.items)


class GiftBasket(Basket):
    def wrap(self):
        return self.total()


def checkout(basket):
    return basket.total()
";

const SHOP_TEST: &str = "\
from shop import checkout


def test_checkout():
    assert checkout(None) is None
";

const DAY_ONE: &str = "2026-01-01T00:00:00";
const DAY_TWO: &str = "2026-01-02T00:00:00";

/// `src/app.py` (the shared fixture: `compute_total`, `Cart.add`), a second
/// module with its own `add`, and a test; committed, then `Basket.add`
/// changed in a second commit.
fn shop() -> tempfile::TempDir {
    let dir = code_project(
        &[("src/shop.py", SHOP), ("tests/test_shop.py", SHOP_TEST)],
        &[],
    );
    let root = dir.path();
    git(root, &["init", "-q"], DAY_ONE);
    git(root, &["add", "src", "tests"], DAY_ONE);
    git(root, &["commit", "-q", "-m", "one"], DAY_ONE);
    write(
        root,
        "src/shop.py",
        &SHOP.replace(
            "        self.items.append(item)\n",
            "        self.items.append(item)\n        return item\n",
        ),
    );
    git(root, &["commit", "-q", "-am", "two"], DAY_TWO);
    reindex_code(root);
    dir
}

fn args(root: &Path, extra: Value) -> Value {
    let mut all = json!({ "path": root });
    for (key, value) in extra.as_object().unwrap() {
        all[key] = value.clone();
    }
    all
}

/// The lines of `text` that name `needle`.
fn lines_with<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(needle)).collect()
}

#[track_caller]
fn assert_has(text: &str, expected: &str) {
    assert!(text.contains(expected), "expected {expected:?} in:\n{text}");
}

const ADD: &str = "src/shop.py::Basket::add";
const TOTAL: &str = "src/shop.py::Basket::total";

#[test]
fn a_files_symbols_are_listed_by_id() {
    let dir = shop();
    let out = tool_get_symbols_in_file(&args(dir.path(), json!({"file": "src/shop.py"}))).unwrap();
    assert_has(&out, "Class src/shop.py::Basket  L4-");
    assert_has(&out, "Method src/shop.py::Basket::add  L5-7\n");
    assert_has(&out, "Function src/shop.py::checkout  L");
    assert!(!out.contains("id="), "{out}");
}

#[test]
fn a_snippet_and_a_doc_context_are_headed_by_the_symbol() {
    let dir = shop();
    let snippet = tool_get_code_snippet(&args(dir.path(), json!({"symbol_id": ADD}))).unwrap();
    assert!(
        snippet.starts_with("// Method src/shop.py::Basket::add  L5-7\n"),
        "{snippet}"
    );

    let context = tool_get_doc_context(&args(dir.path(), json!({"symbol_id": TOTAL}))).unwrap();
    assert!(
        context.starts_with("=== Method src/shop.py::Basket::total  L9-10 ===\n"),
        "{context}"
    );
    assert!(!context.contains("\nFile: "), "{context}");
}

#[test]
fn a_skeleton_line_carries_the_id_under_the_file_heading() {
    let dir = shop();
    let out = tool_get_skeleton(&args(dir.path(), json!({"file": "src/shop.py"}))).unwrap();
    assert_has(&out, "# src/shop.py\n");
    assert_has(&out, "Class src/shop.py::Basket  L4-");
    assert_has(
        &out,
        "  Method src/shop.py::Basket::add  L5-7  (self, item)\n",
    );
}

#[test]
fn a_reference_names_the_symbol_around_it_by_id() {
    let dir = shop();
    let out = tool_find_all_references(&args(
        dir.path(),
        json!({"symbol_id": "src/app.py::compute_total"}),
    ))
    .unwrap();
    assert_has(&out, "References to 'src/app.py::compute_total' (");
    assert_has(&out, " \u{2014} in src/shop.py::Basket::total\n");
}

#[test]
fn a_type_hierarchy_names_types_by_id() {
    let dir = shop();
    let out = tool_get_type_hierarchy(&args(
        dir.path(),
        json!({"symbol_id": "src/shop.py::Basket"}),
    ))
    .unwrap();
    assert_has(&out, "Type hierarchy for 'src/shop.py::Basket':");
    assert_has(&out, "  \u{2193} Class src/shop.py::GiftBasket\n");
}

#[test]
fn complexity_the_api_surface_and_coverage_name_symbols_by_id() {
    let dir = shop();
    let root = dir.path();

    let complexity = tool_get_complexity(&args(root, json!({"file": "src/shop.py"}))).unwrap();
    assert_has(
        &complexity,
        "  Method src/shop.py::Basket::add  L5  (complexity 1)\n",
    );

    let surface = tool_get_api_surface(&args(root, json!({"file": "src/shop.py"}))).unwrap();
    assert_has(&surface, "## src/shop.py\n");
    assert_has(&surface, "  Function src/shop.py::checkout  L");

    let coverage = tool_get_test_coverage(&args(root, json!({"file": "src/"}))).unwrap();
    let adds = lines_with(&coverage, "::add");
    assert!(
        adds.contains(&"  \u{2717} Method src/app.py::Cart::add")
            && adds.contains(&"  \u{2717} Method src/shop.py::Basket::add"),
        "both `add` are told apart: {coverage}"
    );
}

#[test]
fn dead_code_names_each_symbol_by_id() {
    let dir = shop();
    let receipt = tool_detect_dead_code(&args(dir.path(), json!({}))).unwrap();
    // The answer is a receipt with the first lines; the whole list is saved.
    let saved = receipt
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Saved to "))
        .unwrap_or_else(|| panic!("{receipt}"));
    let out = std::fs::read_to_string(saved).unwrap();
    assert_has(&out, "Potentially dead code (");
    let adds = lines_with(&out, "::add");
    assert!(
        adds.contains(&"  Method src/app.py::Cart::add")
            && adds.contains(&"  Method src/shop.py::Basket::add"),
        "both `add` are told apart: {out}"
    );
}

#[test]
fn a_change_is_reported_as_the_symbol_it_changed() {
    let dir = shop();
    let root = dir.path();

    let changes = tool_detect_changes(&args(root, json!({"base": "HEAD~1"}))).unwrap();
    assert_has(&changes, "  Method src/shop.py::Basket::add  L5-7\n");

    let diff = tool_semantic_diff(&args(root, json!({}))).unwrap();
    assert_has(&diff, "BODY_CHANGED  Method src/shop.py::Basket::add\n");
    assert!(!diff.contains("Cart::add"), "{diff}");

    let summary = tool_git_summary(&args(root, json!({"n_commits": 1}))).unwrap();
    assert_has(&summary, "     + Method src/shop.py::Basket::add  L5-7\n");

    let review = tool_review(&args(root, json!({}))).unwrap();
    // The class around the method changed with it.
    assert_has(
        &review,
        "  Method src/shop.py::Basket::add -- BODY_CHANGED\n",
    );
    assert_has(&review, "  Class src/shop.py::Basket -- BODY_CHANGED\n");
}

#[test]
fn test_targets_and_hub_functions_are_named_by_id() {
    let dir = shop();
    let root = dir.path();

    let targets = tool_generate_test_context(&args(root, json!({"file": "src/shop.py"}))).unwrap();
    assert!(
        targets
            .lines()
            .any(|l| l.contains(". Method src/shop.py::Basket::") && l.contains("  (priority ")),
        "{targets}"
    );

    let architecture = tool_get_architecture(&args(root, json!({}))).unwrap();
    assert_has(
        &architecture,
        ". Function src/app.py::compute_total  (1 callers)\n",
    );
    assert_has(&architecture, "\n  Method src/shop.py::Basket::total\n");
}

#[test]
fn a_search_hit_is_the_symbol_then_its_score() {
    let dir = shop();
    let root = dir.path();
    for (name, out) in [
        (
            "search",
            tool_search(&args(root, json!({"query": "checkout"}))),
        ),
        (
            "search_symbols",
            tool_search_symbols(&args(root, json!({"query": "checkout"}))),
        ),
        (
            "semantic_search",
            tool_semantic_search(&args(root, json!({"query": "checkout"}))),
        ),
    ] {
        let out = out.unwrap();
        let hit = lines_with(&out, "src/shop.py::checkout");
        assert!(
            hit.iter()
                .any(|l| l.starts_with("Function src/shop.py::checkout  L18-19  (score ")),
            "{name}: {out}"
        );
        assert!(!out.contains("id="), "{name}: {out}");
    }
}

/// `memory_context` heads each symbol with its id as the graph has it, not
/// with the file and the bare name put together: a method's id has its owner.
#[test]
fn memory_context_heads_a_method_with_its_real_id() {
    let dir = shop();
    let out = tool_memory_context(&args(
        dir.path(),
        json!({"query": "basket add item", "file": "src/shop.py", "sources": "code"}),
    ))
    .unwrap();
    assert_has(&out, "#### src/shop.py::Basket::add (");
    assert!(!out.contains("#### src/shop.py::add ("), "{out}");
}
