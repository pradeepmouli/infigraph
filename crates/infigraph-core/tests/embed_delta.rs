//! An embeddings update that changes few vectors writes them to
//! `embeddings.bin.delta` and leaves `embeddings.bin` and the HNSW index
//! alone; a delta that outgrows a twentieth of the base is folded back in.
//!
//! Driven through a real project: the index and the embeddings update run
//! wherever they run in production (under the default backend, in the
//! project's daemon), with `[embed] delta_min_vectors` lowered through its
//! environment variable so a project of sixty functions counts as large.
//! This file is its own test binary, so the variable reaches nothing else.

use infigraph_core::embed;
use infigraph_core::lang::{LanguagePack, LanguageRegistry};
use infigraph_core::CodeIndex;
use std::path::{Path, PathBuf};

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

const FUNCTIONS: usize = 60;
const FILE: &str = "src/many.py";
/// A second file that no test edits, with one function.
const OTHER_FILE: &str = "src/other.py";
/// Every embedded symbol: the sixty functions and the one in `OTHER_FILE`.
const SYMBOLS: usize = FUNCTIONS + 1;

/// Delta writes from one vector up, for this process and the daemons it
/// starts. Set before anything opens a project.
fn lower_delta_threshold() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("INFIGRAPH_EMBED_DELTA_MIN_VECTORS", "1"));
}

/// `src/many.py` with `FUNCTIONS` functions named `f0..`, minus `without`,
/// plus `extra`; `docs` overrides a function's docstring.
fn write_source(root: &Path, docs: &[(usize, &str)], without: &[usize], extra: &[&str]) {
    let mut src = String::new();
    for i in (0..FUNCTIONS).filter(|i| !without.contains(i)) {
        let doc = docs
            .iter()
            .find(|(n, _)| *n == i)
            .map_or_else(|| format!("Function number {i}."), |(_, d)| d.to_string());
        src.push_str(&format!(
            "def f{i}(x):\n    \"\"\"{doc}\"\"\"\n    return x\n\n"
        ));
    }
    for name in extra {
        src.push_str(&format!(
            "def {name}(x):\n    \"\"\"Added later.\"\"\"\n    return x\n\n"
        ));
    }
    std::fs::write(root.join(FILE), src).unwrap();
}

/// Index, then bring the embeddings up to date: the pairing every caller
/// makes. Under the daemon backend the index already did it, and the second
/// call finds nothing to do.
fn reindex(root: &Path, ig: &CodeIndex) -> usize {
    ig.index().unwrap();
    let backend = ig.backend().expect("backend available after init/index");
    embed::update_embeddings_routed(backend, root, &[]).unwrap()
}

/// A project of sixty embedded functions with an HNSW index over them. The
/// index is built here, at a threshold a small store reaches: production
/// builds one from `HNSW_THRESHOLD` vectors up.
fn setup() -> (tempfile::TempDir, CodeIndex) {
    lower_delta_threshold();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    write_source(dir.path(), &[], &[], &[]);
    std::fs::write(
        dir.path().join(OTHER_FILE),
        "def other(x):\n    \"\"\"Never edited.\"\"\"\n    return x\n",
    )
    .unwrap();
    let mut ig = CodeIndex::open(dir.path(), python_registry()).unwrap();
    ig.init().unwrap();
    assert_eq!(reindex(dir.path(), &ig), SYMBOLS);
    assert!(!delta_path(dir.path()).exists(), "the first write is whole");
    let vectors = embed::load_embeddings(&emb_path(dir.path())).unwrap();
    embed::sync_hnsw_index(&vectors, &index_path(dir.path()), &emb_path(dir.path()), 3);
    assert!(embed::hnsw_index_current(
        &index_path(dir.path()),
        &emb_path(dir.path())
    ));
    (dir, ig)
}

/// A file's size and a hash of its bytes: what "kept its bytes" compares.
/// (Comparing the bytes themselves prints all of them on a failure.)
fn fingerprint(path: PathBuf) -> (u64, u64) {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    (bytes.len() as u64, h.finish())
}

fn emb_path(root: &Path) -> PathBuf {
    root.join(".infigraph").join("embeddings.bin")
}

fn delta_path(root: &Path) -> PathBuf {
    root.join(".infigraph").join("embeddings.bin.delta")
}

fn index_path(root: &Path) -> PathBuf {
    root.join(".infigraph").join("hnsw_index.usearch")
}

fn entry(root: &Path, name: &str) -> Option<(Vec<f32>, u64)> {
    embed::load_embeddings_hashed(&emb_path(root))
        .unwrap()
        .into_iter()
        .find(|(id, _, _)| id.ends_with(&format!("::{name}")))
        .map(|(_, v, h)| (v, h))
}

/// The id the index search answers first for `name`'s own vector.
fn nearest_to(root: &Path, name: &str) -> String {
    let (vector, _) = entry(root, name).unwrap();
    embed::search_hnsw(&index_path(root), &emb_path(root), &vector, 1)
        .unwrap()
        .expect("the index is current")
        .into_iter()
        .next()
        .unwrap()
        .id
}

#[test]
fn a_one_symbol_change_writes_the_delta_and_not_the_base() {
    let (dir, ig) = setup();
    let root = dir.path();
    let base_before = fingerprint(emb_path(root));
    let index_before = fingerprint(index_path(root));
    let (_, hash_before) = entry(root, "f7").unwrap();
    let untouched_before = entry(root, "f8").unwrap();

    write_source(
        root,
        &[(7, "A completely different description.")],
        &[],
        &[],
    );
    assert_eq!(reindex(root, &ig), SYMBOLS);

    assert_eq!(
        fingerprint(emb_path(root)),
        base_before,
        "embeddings.bin keeps its bytes"
    );
    assert_eq!(
        fingerprint(index_path(root)),
        index_before,
        "so does the index"
    );
    assert!(delta_path(root).exists());
    assert!(
        embed::hnsw_index_current(&index_path(root), &emb_path(root)),
        "and the index is still the current one"
    );
    let (_, hash_after) = entry(root, "f7").unwrap();
    assert_ne!(hash_before, hash_after, "readers see the new vector");
    assert_eq!(entry(root, "f8").unwrap(), untouched_before);
    assert_eq!(embed::embedding_count(root), SYMBOLS);
    assert!(
        nearest_to(root, "f7").ends_with("::f7"),
        "the index search answers from the delta"
    );

    // An update with nothing to do writes nothing.
    let delta_before = fingerprint(delta_path(root));
    assert_eq!(reindex(root, &ig), SYMBOLS);
    assert_eq!(fingerprint(delta_path(root)), delta_before);
}

#[test]
fn a_removed_and_an_added_symbol_go_through_the_delta() {
    let (dir, ig) = setup();
    let root = dir.path();
    let base_before = fingerprint(emb_path(root));
    let (f3_vector, _) = entry(root, "f3").unwrap();

    write_source(root, &[], &[3], &["brand_new"]);
    assert_eq!(reindex(root, &ig), SYMBOLS, "one out, one in");

    assert_eq!(fingerprint(emb_path(root)), base_before);
    assert!(delta_path(root).exists());
    assert!(entry(root, "f3").is_none(), "the removed symbol is gone");
    assert!(entry(root, "brand_new").is_some(), "the new one is there");
    assert!(nearest_to(root, "brand_new").ends_with("::brand_new"));
    let hits = embed::search_hnsw(&index_path(root), &emb_path(root), &f3_vector, 60)
        .unwrap()
        .unwrap();
    assert!(!hits.is_empty());
    assert!(
        hits.iter().all(|r| !r.id.ends_with("::f3")),
        "the index search never answers a removed id"
    );
}

#[test]
fn a_delta_that_outgrows_a_twentieth_is_folded_into_the_base() {
    let (dir, ig) = setup();
    let root = dir.path();
    let base_before = fingerprint(emb_path(root));

    // Sixty-one vectors allow a delta of three. Three edits, one at a time.
    let mut docs: Vec<(usize, &str)> = Vec::new();
    for (i, doc) in [
        (10, "First rewrite."),
        (20, "Second rewrite."),
        (30, "Third rewrite."),
    ] {
        docs.push((i, doc));
        write_source(root, &docs, &[], &[]);
        reindex(root, &ig);
        assert!(delta_path(root).exists(), "the edit of f{i} fits the delta");
        assert_eq!(fingerprint(emb_path(root)), base_before);
    }
    let hashes_in_delta: Vec<u64> = ["f10", "f20", "f30"]
        .iter()
        .map(|name| entry(root, name).unwrap().1)
        .collect();

    // The fourth does not fit: everything is written as a new base.
    docs.push((40, "Fourth rewrite."));
    write_source(root, &docs, &[], &[]);
    assert_eq!(reindex(root, &ig), SYMBOLS);

    assert!(!delta_path(root).exists(), "the delta is folded in");
    assert_ne!(fingerprint(emb_path(root)), base_before);
    assert_eq!(embed::embedding_count(root), SYMBOLS);
    let hashes_in_base: Vec<u64> = ["f10", "f20", "f30"]
        .iter()
        .map(|name| entry(root, name).unwrap().1)
        .collect();
    assert_eq!(
        hashes_in_base, hashes_in_delta,
        "what the delta held is in the new base"
    );
    assert!(entry(root, "f40").is_some());
    assert!(
        embed::load_embeddings_hashed(&emb_path(root))
            .unwrap()
            .iter()
            .all(|(_, _, h)| *h != 0),
        "and the base is still the hashed format"
    );
}

/// A delta no reader will apply (here: unreadable) has lost whatever it
/// held, and an update scoped to some other file would never look at the
/// symbols it covered. The update that finds one compares every symbol.
#[test]
fn an_unusable_delta_is_dropped_and_what_it_held_is_embedded_again() {
    let (dir, ig) = setup();
    let root = dir.path();
    let (_, hash_in_base) = entry(root, "f7").unwrap();

    write_source(
        root,
        &[(7, "A completely different description.")],
        &[],
        &[],
    );
    reindex(root, &ig);
    let (_, hash_in_delta) = entry(root, "f7").unwrap();
    assert_ne!(hash_in_base, hash_in_delta);

    std::fs::write(delta_path(root), b"IGD1\x01 torn by a crash").unwrap();
    assert_eq!(
        entry(root, "f7").unwrap().1,
        hash_in_base,
        "readers fall back to the base"
    );

    // Scoped to a file that did not change: without the wider compare, f7
    // keeps the vector of its old docstring for good.
    let backend = ig.backend().unwrap();
    assert_eq!(
        embed::update_embeddings(backend, root, &[OTHER_FILE]).unwrap(),
        SYMBOLS
    );

    assert_eq!(
        entry(root, "f7").unwrap().1,
        hash_in_delta,
        "f7 is embedded again from its current text"
    );
    assert!(
        embed::delta::current_delta(&emb_path(root)).is_some(),
        "and the one change is back in a readable delta"
    );
}
