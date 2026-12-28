//! Callers that a graph once missed: a Rust call written through a path
//! (`crate::slot::f()`, `Widget::new()`, `f::<u8>()`), and a call to a
//! TypeScript arrow function exported by another file. SCIP
//! restores some of the first and none of the second, so these index without
//! it, through `CodeIndex::index` as a user's `infigraph index` does.

use std::collections::BTreeSet;

use infigraph_core::CodeIndex;
use infigraph_languages::bundled_registry;

struct Indexed {
    _dir: tempfile::TempDir,
    calls: BTreeSet<(String, String)>,
    index: CodeIndex,
}

impl Indexed {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut index = CodeIndex::open(dir.path(), bundled_registry().unwrap()).unwrap();
        index.init().unwrap();
        index.index().unwrap();
        let calls = index
            .backend()
            .unwrap()
            .raw_query("MATCH (a:Symbol)-[:CALLS]->(b:Symbol) RETURN a.id, b.id")
            .unwrap()
            .into_iter()
            .map(|row| (row[0].clone(), row[1].clone()))
            .collect();
        Self {
            _dir: dir,
            calls,
            index,
        }
    }

    fn callees(&self, caller: &str) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|(from, _)| from == caller)
            .map(|(_, to)| to.as_str())
            .collect()
    }

    fn kind(&self, id: &str) -> String {
        self.index
            .backend()
            .unwrap()
            .raw_query(&format!(
                "MATCH (s:Symbol) WHERE s.id = '{id}' RETURN s.kind"
            ))
            .unwrap()
            .into_iter()
            .map(|row| row[0].clone())
            .collect()
    }
}

/// Two crates that both have a `slot` module, one nested below the project
/// root as a workspace member is, so a path has to be matched against the
/// caller's own crate.
fn rust_workspace() -> Indexed {
    Indexed::new(&[
        (
            "rust/crates/core-kit/src/lib.rs",
            "pub mod slot;\npub mod view;\npub mod widget;\npub mod deep;\n",
        ),
        (
            "rust/crates/core-kit/src/slot.rs",
            "pub fn full_path() {}\npub fn mod_path() {}\npub fn from_sibling_crate() {}\n\
             pub fn turbo<T>() {}\n",
        ),
        (
            "rust/crates/core-kit/src/widget.rs",
            "pub struct Widget;\nimpl Widget {\n    pub fn new() -> Self { Widget }\n    \
             pub fn make() -> Self { Self::new() }\n    pub fn cast<T>(&self) {}\n}\n",
        ),
        (
            "rust/crates/core-kit/src/deep/mod.rs",
            "pub fn in_mod_file() {}\npub mod inner;\n",
        ),
        (
            "rust/crates/core-kit/src/deep/inner.rs",
            "pub fn call_super() { super::in_mod_file(); }\n",
        ),
        (
            "rust/crates/core-kit/src/view.rs",
            "use crate::slot;\nuse crate::widget::Widget;\n\
             pub fn call_full() { crate::slot::full_path(); }\n\
             pub fn call_mod() { slot::mod_path(); }\n\
             pub fn call_turbo() { slot::turbo::<u8>(); }\n\
             pub fn call_assoc() { Widget::new(); }\n\
             pub fn call_full_assoc() { crate::widget::Widget::make(); }\n\
             pub fn call_method_turbo(w: Widget) { w.cast::<u8>(); }\n\
             pub fn helper() {}\n\
             pub fn call_self_module() { self::helper(); }\n\
             mod tests {\n    fn call_super_inline() { super::helper(); }\n}\n",
        ),
        (
            "rust/crates/other/src/lib.rs",
            "pub mod slot;\npub fn call_other_crate() { core_kit::slot::from_sibling_crate(); }\n\
             pub fn call_own() { crate::slot::full_path(); }\n",
        ),
        ("rust/crates/other/src/slot.rs", "pub fn full_path() {}\n"),
        // Paths that leave the workspace must not land on a local namesake.
        (
            "rust/crates/other/src/outside.rs",
            "pub fn write() {}\n\
             pub fn call_std() { std::fs::write(\"a\", \"b\"); }\n\
             pub fn call_vec() { let _v: Vec<u8> = Vec::new(); }\n\
             pub fn call_foreign_module() { serde_json::slot::mod_path(); }\n",
        ),
        // Nor may a type another crate owns.
        (
            "rust/crates/other/src/foreign.rs",
            "use tokio::sync::Widget;\n\
             pub fn call_foreign_import() { Widget::new(); }\n\
             pub fn call_foreign_type_path() { tokio::sync::Widget::make(); }\n",
        ),
        (
            "rust/crates/other/src/sibling.rs",
            "use core_kit::widget::Widget;\n\
             pub fn call_sibling_import() { Widget::new(); }\n\
             pub fn call_sibling_type_path() { core_kit::widget::Widget::make(); }\n",
        ),
    ])
}

const KIT: &str = "rust/crates/core-kit/src";

#[test]
fn a_rust_call_through_a_path_reaches_the_function_it_names() {
    let graph = rust_workspace();
    let mut wrong = Vec::new();
    for (caller, callee) in [
        ("view.rs::call_full", "slot.rs::full_path"),
        ("view.rs::call_mod", "slot.rs::mod_path"),
        ("view.rs::call_turbo", "slot.rs::turbo"),
        ("view.rs::call_assoc", "widget.rs::Widget::new"),
        ("view.rs::call_full_assoc", "widget.rs::Widget::make"),
        ("view.rs::call_method_turbo", "widget.rs::Widget::cast"),
        ("widget.rs::Widget::make", "widget.rs::Widget::new"),
        ("view.rs::call_self_module", "view.rs::helper"),
        ("view.rs::call_super_inline", "view.rs::helper"),
        ("deep/inner.rs::call_super", "deep/mod.rs::in_mod_file"),
    ] {
        let (caller, callee) = (format!("{KIT}/{caller}"), format!("{KIT}/{callee}"));
        let found = graph.callees(&caller);
        if found != [callee.as_str()] {
            wrong.push(format!("{caller}: wanted {callee}, got {found:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_path_names_the_crate_it_reaches() {
    let graph = rust_workspace();
    assert_eq!(
        graph.callees("rust/crates/other/src/lib.rs::call_other_crate"),
        ["rust/crates/core-kit/src/slot.rs::from_sibling_crate"]
    );
    assert_eq!(
        graph.callees("rust/crates/other/src/lib.rs::call_own"),
        ["rust/crates/other/src/slot.rs::full_path"]
    );
    for (caller, callee) in [
        ("call_sibling_import", "new"),
        ("call_sibling_type_path", "make"),
    ] {
        assert_eq!(
            graph.callees(&format!("rust/crates/other/src/sibling.rs::{caller}")),
            [format!("{KIT}/widget.rs::Widget::{callee}").as_str()],
            "{caller}"
        );
    }
}

#[test]
fn a_path_that_leaves_the_project_links_to_nothing() {
    let graph = rust_workspace();
    for caller in [
        "outside.rs::call_std",
        "outside.rs::call_vec",
        "outside.rs::call_foreign_module",
        "foreign.rs::call_foreign_import",
        "foreign.rs::call_foreign_type_path",
    ] {
        let caller = format!("rust/crates/other/src/{caller}");
        assert_eq!(graph.callees(&caller), [""; 0], "{caller}");
    }
}

#[test]
fn a_call_to_an_arrow_function_of_another_file_reaches_it() {
    for ext in ["ts", "tsx", "js", "jsx"] {
        let lib = format!("src/lib.{ext}");
        let lib_text = "export const arrow = (x) => x;\n\
                        export const expr = function (x) { return x; };\n\
                        export const value = 1;\n";
        let user = format!("src/user.{ext}");
        let user_text = "import { arrow, expr } from './lib';\n\
                         export function useArrow() { return arrow(1); }\n\
                         export function useExpr() { return expr(1); }\n";
        let graph = Indexed::new(&[(&lib, lib_text), (&user, user_text)]);
        for (caller, callee) in [("useArrow", "arrow"), ("useExpr", "expr")] {
            assert_eq!(
                graph.callees(&format!("{user}::{caller}")),
                [format!("{lib}::{callee}").as_str()],
                "{ext} {caller}"
            );
        }
        assert_eq!(graph.kind(&format!("{lib}::arrow")), "Function", "{ext}");
        assert_eq!(graph.kind(&format!("{lib}::value")), "Variable", "{ext}");
    }
}

/// JavaScript once captured a binding on two different nodes, so an arrow
/// function was two symbols, `f#1` and `f#2`.
#[test]
fn a_bound_function_is_one_symbol() {
    for ext in ["js", "jsx", "ts", "tsx"] {
        let file = format!("src/a.{ext}");
        let graph = Indexed::new(&[(
            &file,
            "export const first = () => 1, second = 2;\n\
             export function outer() { const local = () => 1; return local(); }\n",
        )]);
        let ids: Vec<(String, String)> = graph
            .index
            .backend()
            .unwrap()
            .raw_query(
                "MATCH (s:Symbol) WHERE s.name IN ['first', 'second', 'local'] \
                 RETURN s.id, s.kind ORDER BY s.id",
            )
            .unwrap()
            .into_iter()
            .map(|row| (row[0].clone(), row[1].clone()))
            .collect();
        let want = [
            (format!("{file}::first"), "Function".to_string()),
            (format!("{file}::local"), "Variable".to_string()),
            (format!("{file}::second"), "Variable".to_string()),
        ];
        assert_eq!(ids, want, "{ext}");
    }
}

#[test]
fn a_local_arrow_function_is_no_target_for_another_file() {
    let graph = Indexed::new(&[
        (
            "src/a.ts",
            "export function outer() { const hidden = () => 1; return hidden(); }\n",
        ),
        ("src/b.ts", "export function other() { return hidden(); }\n"),
    ]);
    assert_eq!(graph.callees("src/b.ts::other"), [""; 0]);
    assert_eq!(graph.callees("src/a.ts::outer"), ["src/a.ts::hidden"]);
}

/// `pick` is an arrow constant in one file and a function in another.
fn two_picks(user: &str) -> Indexed {
    Indexed::new(&[
        ("src/a.ts", "export const pick = () => 1;\n"),
        (
            "src/lib/near.ts",
            "export function pick() { return 2; }\nexport function other() {}\n",
        ),
        ("src/user.ts", user),
    ])
}

#[test]
fn an_import_picks_between_two_functions_of_one_name() {
    for user in [
        "import { pick } from './lib/near';\nexport function use() { return pick(); }\n",
        "import { other, pick } from './lib/near.ts';\nexport function use() { return pick(); }\n",
        "import * as near from './lib/near.js';\nexport function use() { return near.pick(); }\n",
    ] {
        assert_eq!(
            two_picks(user).callees("src/user.ts::use"),
            ["src/lib/near.ts::pick"],
            "{user}"
        );
    }
}

/// Importing something else from a file says nothing about `pick`.
#[test]
fn an_import_of_another_name_picks_nothing() {
    let graph = two_picks(
        "import { pick } from 'pkg';\nimport { other } from './lib/near';\n\
         export function use() { other(); return pick(); }\n",
    );
    assert_eq!(
        graph.callees("src/user.ts::use"),
        ["src/lib/near.ts::other"]
    );
}
