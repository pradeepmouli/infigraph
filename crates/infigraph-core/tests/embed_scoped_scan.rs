//! An embeddings update told which files changed reads the text of those
//! files' symbols only, and still ends with exactly one vector per live
//! symbol: a file that was deleted, renamed or emptied loses its vectors
//! whether or not the caller named it, and a symbol with no vector gets one.

use infigraph_core::embed::{self, scan};
use infigraph_core::lang::{LanguagePack, LanguageRegistry};
use infigraph_core::CodeIndex;
use std::path::Path;

const PYTHON_ENTITIES: &str = r#"
(module
  (function_definition
    name: (identifier) @func.name
    body: (block
      (expression_statement
        (string) @func.docstring)?)) @func.def)
"#;

const PYTHON_RELATIONS: &str = r#"
(call
  function: (identifier) @call.func) @call.site
"#;

fn python_registry() -> LanguageRegistry {
    let grammar = tree_sitter_python::LANGUAGE.into();
    let mut reg = LanguageRegistry::new();
    reg.register(
        LanguagePack::new(
            "python",
            vec![".py"],
            grammar,
            PYTHON_ENTITIES,
            PYTHON_RELATIONS,
        )
        .unwrap(),
    );
    reg
}

const A: &str = "src/a.py";
const B: &str = "src/b.py";
const C: &str = "src/c.py";

fn write(root: &Path, file: &str, functions: &[(&str, &str)]) {
    let src: String = functions
        .iter()
        .map(|(name, doc)| format!("def {name}(x):\n    \"\"\"{doc}\"\"\"\n    return x\n\n"))
        .collect();
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, src).unwrap();
}

/// Three files of two functions, indexed and embedded.
fn setup() -> (tempfile::TempDir, CodeIndex) {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        A,
        &[("a1", "First of a."), ("a2", "Second of a.")],
    );
    write(
        dir.path(),
        B,
        &[("b1", "First of b."), ("b2", "Second of b.")],
    );
    write(
        dir.path(),
        C,
        &[("c1", "First of c."), ("c2", "Second of c.")],
    );
    let mut ig = CodeIndex::open(dir.path(), python_registry()).unwrap();
    ig.init().unwrap();
    ig.index().unwrap();
    assert_eq!(update(dir.path(), &ig, &[]), 6);
    (dir, ig)
}

/// An update in this process, scoped to `changed`.
fn update(root: &Path, ig: &CodeIndex, changed: &[&str]) -> usize {
    embed::update_embeddings(ig.backend().unwrap(), root, changed).unwrap()
}

/// `(name, input hash)` of every stored vector, sorted.
fn stored(root: &Path) -> Vec<(String, u64)> {
    let path = root.join(".infigraph").join("embeddings.bin");
    let mut all: Vec<(String, u64)> = embed::load_embedding_hashes(&path)
        .unwrap()
        .into_iter()
        .map(|(id, h)| (id.rsplit("::").next().unwrap().to_string(), h))
        .collect();
    all.sort();
    all
}

fn names(root: &Path) -> Vec<String> {
    stored(root).into_iter().map(|(n, _)| n).collect()
}

#[test]
fn a_deleted_file_named_in_the_change_list_loses_its_vectors() {
    let (dir, ig) = setup();
    std::fs::remove_file(dir.path().join(A)).unwrap();
    ig.index().unwrap();

    assert_eq!(update(dir.path(), &ig, &[A]), 4);
    assert_eq!(names(dir.path()), ["b1", "b2", "c1", "c2"]);
}

/// The daemon names the files it extracted, and a deleted directory names
/// none of the files that were under it.
#[test]
fn a_deleted_file_the_change_list_omits_still_loses_its_vectors() {
    let (dir, ig) = setup();
    std::fs::remove_file(dir.path().join(A)).unwrap();
    ig.index().unwrap();

    assert_eq!(update(dir.path(), &ig, &[C]), 4);
    assert_eq!(names(dir.path()), ["b1", "b2", "c1", "c2"]);
}

#[test]
fn a_renamed_file_moves_its_vectors_to_the_new_ids() {
    let (dir, ig) = setup();
    std::fs::rename(dir.path().join(A), dir.path().join("src/moved.py")).unwrap();
    ig.index().unwrap();

    // Only the new path is named: the old one is found by its absence.
    assert_eq!(update(dir.path(), &ig, &["src/moved.py"]), 6);
    let path = dir.path().join(".infigraph").join("embeddings.bin");
    let ids: Vec<String> = embed::load_embedding_hashes(&path)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert!(!ids.iter().any(|id| id.starts_with(A)), "{ids:?}");
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with("src/moved.py"))
            .count(),
        2
    );
}

#[test]
fn an_emptied_file_loses_its_vectors() {
    let (dir, ig) = setup();
    std::fs::write(dir.path().join(A), "# nothing left\n").unwrap();
    ig.index().unwrap();

    assert_eq!(update(dir.path(), &ig, &[A]), 4);
    assert_eq!(names(dir.path()), ["b1", "b2", "c1", "c2"]);
}

#[test]
fn a_new_symbol_in_a_file_the_change_list_omits_gets_a_vector() {
    let (dir, ig) = setup();
    write(
        dir.path(),
        B,
        &[
            ("b1", "First of b."),
            ("b2", "Second of b."),
            ("b3", "Added."),
        ],
    );
    ig.index().unwrap();

    assert_eq!(update(dir.path(), &ig, &[C]), 7);
    assert!(names(dir.path()).contains(&"b3".to_string()));
}

#[test]
fn an_edit_in_a_named_file_is_embedded_and_nothing_else_moves() {
    let (dir, ig) = setup();
    let before = stored(dir.path());
    write(
        dir.path(),
        A,
        &[("a1", "Rewritten."), ("a2", "Second of a.")],
    );
    ig.index().unwrap();

    assert_eq!(update(dir.path(), &ig, &[A]), 6);
    let moved: Vec<String> = stored(dir.path())
        .into_iter()
        .zip(before)
        .filter(|(after, before)| after != before)
        .map(|((name, _), _)| name)
        .collect();
    assert_eq!(moved, ["a1"]);
}

#[test]
fn a_quote_in_a_file_name_is_a_name_and_not_cypher() {
    let (dir, ig) = setup();
    let odd = "src/it's.py";
    write(dir.path(), odd, &[("q1", "Quoted.")]);
    ig.index().unwrap();
    assert_eq!(update(dir.path(), &ig, &[odd]), 7);

    write(dir.path(), odd, &[("q1", "Quoted, and changed.")]);
    ig.index().unwrap();
    let before = stored(dir.path());
    assert_eq!(update(dir.path(), &ig, &[odd]), 7);
    assert_ne!(stored(dir.path()), before, "the edit reached its vector");
}

/// What the update is for: the text of every symbol is what a scan spends
/// its time on, and a scoped one reads it for the changed file alone.
#[test]
fn a_scoped_scan_reads_the_text_of_the_changed_files_symbols_only() {
    let (dir, ig) = setup();
    let known = |id: &str| !id.ends_with("::c2");
    let scan = |changed: &[&str]| {
        let found = scan::symbols(ig.backend().unwrap(), dir.path(), changed, &known).unwrap();
        let mut texts: Vec<String> = found.texts.iter().map(|row| row[1].clone()).collect();
        texts.sort();
        (found.live.len(), texts)
    };

    let (live, texts) = scan(&[A]);
    assert_eq!(
        live, 6,
        "every live id is known, which is what a prune needs"
    );
    assert_eq!(
        texts,
        ["a1", "a2", "c2"],
        "a's symbols, and the one with no vector"
    );

    let (live, texts) = scan(&[]);
    assert_eq!(
        (live, texts.len()),
        (6, 6),
        "no change list means everything"
    );
}
