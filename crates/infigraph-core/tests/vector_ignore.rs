//! `[ignore] vector`: a matching file is indexed into the graph and found by
//! name, but its symbols get no vector -- not stored, and not computed at
//! query time either.

use infigraph_core::lang::{LanguagePack, LanguageRegistry};
use infigraph_core::CodeIndex;

const PYTHON_ENTITIES: &str = r#"
(module
  (function_definition
    name: (identifier) @func.name
    body: (block
      (expression_statement
        (string) @func.docstring)?)) @func.def)

(module
  (decorated_definition
    (decorator) @func.decorator
    definition: (function_definition
      name: (identifier) @func.name
      body: (block
        (expression_statement
          (string) @func.docstring)?)) @func.def))

(class_definition
  name: (identifier) @class.name
  body: (block
    (expression_statement
      (string) @class.docstring)?)) @class.def

(class_definition
  body: (block
    (function_definition
      name: (identifier) @method.name
      body: (block
        (expression_statement
          (string) @method.docstring)?)) @method.def))

(class_definition
  body: (block
    (decorated_definition
      (decorator) @method.decorator
      definition: (function_definition
        name: (identifier) @method.name
        body: (block
          (expression_statement
            (string) @method.docstring)?)) @method.def)))

(module
  (function_definition
    name: (identifier) @test.name
    (#match? @test.name "^test_")
    body: (block
      (expression_statement
        (string) @test.docstring)?)) @test.def)

(module
  (expression_statement
    (assignment
      left: (identifier) @var.name)) @var.def)
"#;

const PYTHON_RELATIONS: &str = r#"
(call
  function: (identifier) @call.func) @call.site

(call
  function: (attribute
    object: (_) @call.receiver
    attribute: (identifier) @call.func)) @call.site

(import_statement
  name: (dotted_name) @import.module)

(import_from_statement
  module_name: (dotted_name) @import.module)

(class_definition
  name: (identifier) @inherit.child
  superclasses: (argument_list
    (identifier) @inherit.parent))
"#;

fn python_pack() -> LanguagePack {
    let grammar = tree_sitter_python::LANGUAGE.into();
    LanguagePack::new(
        "python",
        vec![".py"],
        grammar,
        PYTHON_ENTITIES,
        PYTHON_RELATIONS,
    )
    .unwrap()
}

fn python_registry() -> LanguageRegistry {
    let mut reg = LanguageRegistry::new();
    reg.register(python_pack());
    reg
}

const KEPT: &str = "src/kept.py";
const SKIPPED: &str = "gen/generated.py";

fn project() -> (tempfile::TempDir, CodeIndex) {
    let dir = tempfile::tempdir().unwrap();
    for (file, name) in [(KEPT, "kept"), (SKIPPED, "generated")] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("def {name}():\n    return 1\n")).unwrap();
    }
    let mut ig = CodeIndex::open(dir.path(), python_registry()).unwrap();
    ig.init().unwrap();
    ig.index().unwrap();
    (dir, ig)
}

fn ignore_gen(root: &std::path::Path) {
    std::fs::write(
        root.join(".infigraph").join("config.toml"),
        "[ignore]\nvector = [\"gen/\"]\n",
    )
    .unwrap();
}

/// The files that have at least one stored vector.
fn embed(root: &std::path::Path, ig: &CodeIndex) -> Vec<String> {
    infigraph_core::embed::update_embeddings(ig.backend().unwrap(), root, &[]).unwrap();
    let path = root.join(".infigraph").join("embeddings.bin");
    files_of(infigraph_core::embed::load_embeddings(&path).unwrap())
}

fn files_of(vectors: Vec<(String, Vec<f32>)>) -> Vec<String> {
    let mut files: Vec<String> = vectors
        .into_iter()
        .map(|(id, _)| id.split("::").next().unwrap().to_string())
        .collect();
    files.sort();
    files.dedup();
    files
}

fn symbol_rows(ig: &CodeIndex) -> Vec<Vec<String>> {
    ig.backend()
        .unwrap()
        .raw_query("MATCH (s:Symbol) RETURN s.id, s.name, s.kind, s.file, s.docstring")
        .unwrap()
}

#[test]
fn an_ignored_file_is_in_the_graph_but_has_no_vector() {
    let (dir, ig) = project();
    ignore_gen(dir.path());

    assert_eq!(embed(dir.path(), &ig), [KEPT]);
    assert!(
        symbol_rows(&ig).iter().any(|r| r[3] == SKIPPED),
        "the ignore is for vectors only"
    );
}

#[test]
fn adding_the_setting_drops_the_vectors_already_stored() {
    let (dir, ig) = project();
    assert_eq!(embed(dir.path(), &ig), [SKIPPED, KEPT]);

    ignore_gen(dir.path());

    assert_eq!(embed(dir.path(), &ig), [KEPT]);
}

/// Search fills in a vector for a symbol that has none stored; for an ignored
/// file that would compute at query time everything the setting left out.
#[test]
fn search_does_not_compute_vectors_for_an_ignored_file() {
    let (dir, ig) = project();
    ignore_gen(dir.path());
    embed(dir.path(), &ig);

    let (rows, vectors) =
        infigraph_core::search::service::data_from_rows(dir.path(), symbol_rows(&ig), None)
            .unwrap();

    assert!(
        rows.iter().any(|r| r[3] == SKIPPED),
        "still searchable by text"
    );
    assert_eq!(files_of(vectors), [KEPT]);
}

/// A `!` entry re-includes a file an earlier pattern skipped, and only that
/// file: its siblings and everything below its package stay skipped.
#[test]
fn a_negated_pattern_keeps_one_file_of_a_skipped_package() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
    std::fs::write(
        dir.path().join(".infigraph").join("config.toml"),
        "[ignore]\nvector = [\"packages/python/*\", \"!packages/*/grammar.sittir.ts\"]\n",
    )
    .unwrap();

    let skip = infigraph_core::ignore_rules::VectorIgnore::load(dir.path());

    assert!(!skip.skips("packages/python/grammar.sittir.ts"));
    assert!(skip.skips("packages/python/base.ts"));
    assert!(skip.skips("packages/python/src/portable/map.ts"));
    assert!(!skip.skips("packages/cli/main.ts"), "other packages stay");
}
