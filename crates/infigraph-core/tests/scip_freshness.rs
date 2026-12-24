//! When is an indexer's enrichment still good? A digest of the files that
//! indexer reads, taken from the graph as its import left it, answers for each
//! indexer alone (`scip::freshness`). The daemon's staleness trigger and
//! `doctor` both ask it.

use std::collections::HashSet;
use std::path::Path;

use infigraph_core::graph::{GraphBackend, KuzuBackend};
use infigraph_core::model::{FileExtraction, Span, Symbol, SymbolKind};
use infigraph_core::scip::freshness::{self, ScipInput, Why};
use infigraph_core::scip::{self, scip_scratch_dir, scratch_file_name, write_snapshot};
use protobuf::Message;
use scip_types::{Document, Index, Occurrence, SymbolInformation, SymbolRole};

use ::scip::types as scip_types;

const RUST: &str = "rust-analyzer";
const TS: &str = "scip-tsrs";

fn input(file: &str, language: &str, hash: &str, enriched: usize) -> ScipInput {
    ScipInput {
        file: file.to_string(),
        language: language.to_string(),
        content_hash: hash.to_string(),
        enriched,
    }
}

fn two_languages() -> Vec<ScipInput> {
    vec![
        input("src/lib.rs", "rust", "r1", 2),
        input("web/app.ts", "typescript", "t1", 2),
    ]
}

fn record(root: &Path, inputs: &[ScipInput], labels: &[&str]) {
    let digests = freshness::input_digests(inputs);
    for label in labels {
        scip::record_scip_import_with_digest(
            &root.join(".infigraph"),
            label,
            42,
            7,
            digests.get(*label).map(String::as_str),
        );
    }
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
    dir
}

fn behind(root: &Path, inputs: &[ScipInput]) -> Vec<(String, Why)> {
    freshness::behind(root, inputs)
        .indexers
        .into_iter()
        .map(|b| (b.label.to_string(), b.why))
        .collect()
}

// ---- the digest ----

#[test]
fn a_digest_follows_content_and_not_the_order_the_graph_lists_files_in() {
    let before = freshness::input_digests(&two_languages());
    let mut reordered = two_languages();
    reordered.reverse();
    assert_eq!(before, freshness::input_digests(&reordered));

    let mut edited = two_languages();
    edited[0].content_hash = "r2".to_string();
    let after = freshness::input_digests(&edited);
    assert_ne!(before[RUST], after[RUST], "a changed .rs is a new input");
    assert_eq!(before[TS], after[TS], "a .rs is no input of the ts indexer");
}

#[test]
fn a_file_added_or_removed_changes_the_digest() {
    let one = freshness::input_digests(&two_languages());
    let mut more = two_languages();
    more.push(input("src/new.rs", "rust", "r9", 0));
    let two = freshness::input_digests(&more);
    assert_ne!(one[RUST], two[RUST]);
    assert_eq!(one[TS], two[TS]);
}

#[test]
fn a_file_no_indexer_reads_changes_no_digest() {
    let mut inputs = two_languages();
    inputs.push(input("README.md", "markdown", "m1", 0));
    assert_eq!(
        freshness::input_digests(&two_languages()),
        freshness::input_digests(&inputs)
    );
}

#[test]
fn the_build_file_an_indexer_reads_is_an_input_of_that_indexer_alone() {
    let mut inputs = two_languages();
    inputs.push(input("crates/a/Cargo.toml", "toml", "c1", 0));
    inputs.push(input("web/tsconfig.build.json", "json", "j1", 0));
    let before = freshness::input_digests(&inputs);
    inputs[2].content_hash = "c2".to_string();
    let cargo = freshness::input_digests(&inputs);
    assert_ne!(before[RUST], cargo[RUST]);
    assert_eq!(before[TS], cargo[TS]);
    inputs[3].content_hash = "j2".to_string();
    let tsconfig = freshness::input_digests(&inputs);
    assert_eq!(cargo[RUST], tsconfig[RUST]);
    assert_ne!(cargo[TS], tsconfig[TS]);
}

/// A build file alone is no project of that language: a repository with a
/// `package.json` and no TypeScript has no input for the ts indexer.
#[test]
fn an_indexer_with_no_source_file_has_no_digest() {
    let inputs = vec![input("package.json", "json", "j", 0)];
    assert!(freshness::input_digests(&inputs).is_empty());
}

// ---- which indexers are behind ----

#[test]
fn nothing_is_behind_when_every_recorded_digest_still_holds() {
    let dir = project();
    record(dir.path(), &two_languages(), &[RUST, TS]);
    let found = freshness::behind(dir.path(), &two_languages());
    assert!(found.indexers.is_empty(), "{found:?}");
    assert!(found.languages.is_empty(), "{found:?}");
}

#[test]
fn only_the_indexer_whose_file_changed_is_behind() {
    let dir = project();
    record(dir.path(), &two_languages(), &[RUST, TS]);

    let mut rs = two_languages();
    rs[0].content_hash = "r2".to_string();
    assert_eq!(
        behind(dir.path(), &rs),
        [(RUST.to_string(), Why::FilesChanged)]
    );
    assert_eq!(freshness::behind(dir.path(), &rs).languages, ["rust"]);

    let mut ts = two_languages();
    ts[1].content_hash = "t2".to_string();
    assert_eq!(
        behind(dir.path(), &ts),
        [(TS.to_string(), Why::FilesChanged)]
    );
    assert_eq!(freshness::behind(dir.path(), &ts).languages, ["typescript"]);
}

/// A file whose rows were written again lost what SCIP added to them, even
/// when its content is what the last import saw (edited and put back, a branch
/// checked out and left again).
#[test]
fn a_file_that_lost_its_enrichment_is_behind_with_its_content_unchanged() {
    let dir = project();
    record(dir.path(), &two_languages(), &[RUST, TS]);
    let mut rewritten = two_languages();
    rewritten[0].enriched = 1;
    assert_eq!(
        behind(dir.path(), &rewritten),
        [(RUST.to_string(), Why::FilesChanged)]
    );
}

#[test]
fn an_indexer_with_nothing_recorded_is_retried() {
    let dir = project();
    assert_eq!(
        behind(dir.path(), &two_languages()),
        [
            (TS.to_string(), Why::NotRecorded),
            (RUST.to_string(), Why::NotRecorded)
        ],
        "no ledger: both"
    );
    record(dir.path(), &two_languages(), &[TS]);
    assert_eq!(
        behind(dir.path(), &two_languages()),
        [(RUST.to_string(), Why::NotRecorded)],
        "never run, or it failed: it left no record"
    );
}

/// An entry a build before this one wrote has no digest, and one written under
/// older import semantics no longer describes the graph.
#[test]
fn an_entry_without_a_digest_or_of_an_older_revision_vouches_for_nothing() {
    let dir = project();
    let ledger = dir.path().join(".infigraph/scip-imports.json");
    scip::record_scip_import(&dir.path().join(".infigraph"), RUST, 42, 7);
    record(dir.path(), &two_languages(), &[TS]);
    assert_eq!(
        behind(dir.path(), &two_languages()),
        [(RUST.to_string(), Why::NotRecorded)]
    );

    record(dir.path(), &two_languages(), &[RUST]);
    assert!(behind(dir.path(), &two_languages()).is_empty());
    let text = std::fs::read_to_string(&ledger).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
    json[RUST]["importer_revision"] = serde_json::json!(scip::SCIP_IMPORT_REVISION - 1);
    std::fs::write(&ledger, json.to_string()).unwrap();
    assert_eq!(
        behind(dir.path(), &two_languages()),
        [(RUST.to_string(), Why::NotRecorded)]
    );
}

#[test]
fn a_disabled_language_is_never_behind() {
    let dir = project();
    std::fs::write(
        dir.path().join(".infigraph/config.toml"),
        "[scip]\ndisable = [\"rust\"]\n",
    )
    .unwrap();
    assert_eq!(
        behind(dir.path(), &two_languages()),
        [(TS.to_string(), Why::NotRecorded)]
    );
}

// ---- the graph side ----

fn symbol(file: &str, name: &str) -> Symbol {
    Symbol {
        scip_id: None,
        id: format!("{file}::{name}"),
        name: name.to_string(),
        kind: SymbolKind::Function,
        span: Span {
            file: file.to_string(),
            start_line: 1,
            start_col: 0,
            end_line: 1,
            end_col: 20,
        },
        signature_hash: format!("sig_{name}"),
        parent: None,
        language: "rust".to_string(),
        visibility: Some("public".to_string()),
        docstring: None,
        complexity: 1,
        parameters: None,
        return_type: None,
    }
}

fn extraction(file: &str, language: &str, hash: &str, names: &[&str]) -> FileExtraction {
    FileExtraction {
        file: file.to_string(),
        language: language.to_string(),
        content_hash: hash.to_string(),
        symbols: names.iter().map(|n| symbol(file, n)).collect(),
        relations: vec![],
        statements: vec![],
    }
}

/// `src/a.rs` (`f`) and `src/b.rs` (`g`), on disk and in the graph.
struct Fixture {
    dir: tempfile::TempDir,
    backend: KuzuBackend,
}

impl Fixture {
    fn new() -> Self {
        let dir = project();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "pub fn g() {}\n").unwrap();
        let backend = KuzuBackend::open(
            &dir.path()
                .join(".infigraph")
                .join(infigraph_core::graph::names::STEM),
        )
        .unwrap();
        backend
            .upsert_files_bulk(
                &[
                    extraction("src/a.rs", "rust", "a1", &["f"]),
                    extraction("src/b.rs", "rust", "b1", &["g"]),
                ],
                true,
            )
            .unwrap();
        Self { dir, backend }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// What rust-analyzer would have written for the two files: both
    /// definitions, and a reference from `f` to `g`.
    fn run_indexer(&self, run: &str) -> std::path::PathBuf {
        let scratch = scip_scratch_dir(self.root());
        std::fs::create_dir_all(&scratch).unwrap();
        let out = scratch.join(scratch_file_name(RUST, run));
        write_snapshot(self.root(), &out).unwrap();
        let moniker = |name: &str| format!("rust-analyzer cargo demo 0.1.0 {name}().");
        let occ = |name: &str, role: i32, col: i32| Occurrence {
            range: vec![0, col, col + 1],
            symbol: moniker(name),
            symbol_roles: role,
            ..Default::default()
        };
        let def = SymbolRole::Definition as i32;
        let doc = |file: &str, name: &str, occurrences: Vec<Occurrence>| Document {
            relative_path: file.to_string(),
            occurrences,
            symbols: vec![SymbolInformation {
                symbol: moniker(name),
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            documents: vec![
                doc("src/a.rs", "f", vec![occ("f", def, 7), occ("g", 0, 12)]),
                doc("src/b.rs", "g", vec![occ("g", def, 7)]),
            ],
            ..Default::default()
        };
        std::fs::write(&out, index.write_to_bytes().unwrap()).unwrap();
        out
    }

    fn import(&self, scip: &Path) -> scip::ImportStats {
        self.backend
            .import_scip_index(scip, Some(self.root()))
            .unwrap()
    }

    fn digest(&self) -> String {
        freshness::input_digests(&self.backend.scip_inputs().unwrap())[RUST].clone()
    }

    fn enriched(&self) -> HashSet<String> {
        self.backend
            .scip_inputs()
            .unwrap()
            .into_iter()
            .filter(|i| i.enriched > 0)
            .map(|i| i.file)
            .collect()
    }

    fn scip_edges(&self) -> usize {
        self.backend
            .raw_query("MATCH (a:Symbol)-[]->(b:Symbol) WHERE a.id = 'src/a.rs::f' AND b.id = 'src/b.rs::g' RETURN a.id")
            .unwrap()
            .len()
    }
}

fn both() -> HashSet<String> {
    ["src/a.rs", "src/b.rs"].map(str::to_string).into()
}

#[test]
fn an_import_reports_the_digest_of_the_inputs_it_enriched() {
    let fx = Fixture::new();
    let before = fx.digest();
    let stats = fx.import(&fx.run_indexer("1-1"));
    assert_eq!(fx.enriched(), both());
    assert_ne!(before, fx.digest(), "the import marked both files");
    assert_eq!(stats.input_digest, Some(fx.digest()));
}

#[test]
fn a_file_edited_while_the_indexer_ran_leaves_no_digest() {
    let fx = Fixture::new();
    let out = fx.run_indexer("1-1");
    std::fs::write(fx.root().join("src/b.rs"), "pub fn g() { /* later */ }\n").unwrap();
    assert_eq!(
        fx.import(&out).input_digest,
        None,
        "the output does not describe b.rs as it is now"
    );
}

/// No snapshot is no evidence that the files stood still, and a user's own
/// index has no indexer to answer for.
#[test]
fn an_import_that_cannot_vouch_for_its_inputs_says_so() {
    let fx = Fixture::new();
    let out = fx.run_indexer("1-1");
    std::fs::remove_file(scip::snapshot_path(&out)).unwrap();
    assert_eq!(fx.import(&out).input_digest, None);

    let out = fx.run_indexer("2-2");
    let own = fx.root().join("index.scip");
    std::fs::rename(&out, &own).unwrap();
    assert_eq!(fx.import(&own).input_digest, None);
}

/// The common no-op: a build or a checkout writes a file again with the bytes
/// it had. Its rows are left as they are, so what SCIP added stays, and no
/// indexer has a reason to run.
#[test]
fn writing_a_file_again_with_the_same_bytes_keeps_its_enrichment_and_its_digest() {
    let fx = Fixture::new();
    fx.import(&fx.run_indexer("1-1"));
    let digest = fx.digest();
    let edges = fx.scip_edges();
    assert!(edges > 0, "the fixture's index has a reference");
    let generation = fx.backend.current_ast_generation().unwrap();

    fx.backend
        .upsert_files_bulk(&[extraction("src/a.rs", "rust", "a1", &["f"])], false)
        .unwrap();

    assert_eq!(fx.enriched(), both());
    assert_eq!(fx.scip_edges(), edges, "the SCIP edge out of a.rs is gone");
    assert_eq!(fx.digest(), digest);
    assert_eq!(
        fx.backend.current_ast_generation().unwrap(),
        generation + 1,
        "one completed bulk write is still one generation"
    );
}

/// `src/a.rs` with another body for `f`.
fn edited_a() -> FileExtraction {
    let mut edited = extraction("src/a.rs", "rust", "a2", &["f"]);
    edited.symbols[0].signature_hash = "sig_f_edited".to_string();
    edited
}

/// The unchanged file is kept and the changed one beside it is written.
#[test]
fn a_batch_with_one_changed_file_writes_that_one() {
    let fx = Fixture::new();
    fx.import(&fx.run_indexer("1-1"));
    fx.backend
        .upsert_files_bulk(
            &[
                extraction("src/a.rs", "rust", "a1", &["f"]),
                extraction("src/b.rs", "rust", "b2", &["g", "h"]),
            ],
            false,
        )
        .unwrap();
    assert_eq!(fx.enriched(), both(), "b.rs::g itself did not change");
    let hashes = fx.backend.get_file_hashes().unwrap();
    assert_eq!(hashes["src/b.rs"], "b2");
    let names = fx
        .backend
        .raw_query("MATCH (s:Symbol) WHERE s.file = 'src/b.rs' RETURN s.name")
        .unwrap();
    assert_eq!(names.len(), 2);
    assert!(fx.scip_edges() > 0, "the edge into b.rs::g is carried over");
}

/// A file with nothing from SCIP, or with rows missing (a write that failed
/// half way), is written again as before: only a whole, enriched file has
/// something to lose.
#[test]
fn an_unchanged_file_that_is_not_whole_is_written_again() {
    let fx = Fixture::new();
    fx.import(&fx.run_indexer("1-1"));
    fx.backend
        .upsert_files_bulk(&[extraction("src/b.rs", "rust", "b2", &["g", "h"])], false)
        .unwrap();
    fx.import(&fx.run_indexer("2-2"));
    fx.backend
        .raw_query("MATCH (s:Symbol) WHERE s.id = 'src/b.rs::h' DETACH DELETE s")
        .unwrap();

    fx.backend
        .upsert_files_bulk(&[extraction("src/b.rs", "rust", "b2", &["g", "h"])], false)
        .unwrap();

    let names = fx
        .backend
        .raw_query("MATCH (s:Symbol) WHERE s.file = 'src/b.rs' RETURN s.name")
        .unwrap();
    assert_eq!(names.len(), 2, "the missing row came back: {names:?}");
}

/// A function edited and put back: the content is what the import saw, its
/// enrichment is gone, so the indexer is behind.
#[test]
fn a_file_edited_and_put_back_is_behind() {
    let fx = Fixture::new();
    let stats = fx.import(&fx.run_indexer("1-1"));
    scip::record_scip_import_with_digest(
        &fx.root().join(".infigraph"),
        RUST,
        42,
        1,
        stats.input_digest.as_deref(),
    );
    assert!(behind(fx.root(), &fx.backend.scip_inputs().unwrap()).is_empty());

    for written in [edited_a(), extraction("src/a.rs", "rust", "a1", &["f"])] {
        fx.backend.upsert_files_bulk(&[written], false).unwrap();
    }

    assert_eq!(fx.scip_edges(), 0, "precondition: the rewrite dropped it");
    assert_eq!(
        behind(fx.root(), &fx.backend.scip_inputs().unwrap()),
        [(RUST.to_string(), Why::FilesChanged)]
    );
}

/// An edit outside every symbol (a comment, a blank line), taken back: nothing
/// was lost, so no indexer has anything to do.
#[test]
fn an_edit_that_touched_no_symbol_and_was_put_back_leaves_nothing_behind() {
    let fx = Fixture::new();
    fx.import(&fx.run_indexer("1-1"));
    let digest = fx.digest();
    for hash in ["a2", "a1"] {
        fx.backend
            .upsert_files_bulk(&[extraction("src/a.rs", "rust", hash, &["f"])], false)
            .unwrap();
    }
    assert_eq!(fx.digest(), digest);
    assert!(fx.scip_edges() > 0);
}

/// The same bytes from the indexer are no reason to skip the import when the
/// graph lost what the last one put there.
#[test]
fn an_unchanged_output_is_imported_when_the_inputs_moved() {
    let dir = project();
    let ig = dir.path().join(".infigraph");
    scip::record_scip_import_with_digest(&ig, RUST, 42, 7, Some("d1"));
    assert!(scip::scip_import_should_skip(
        &ig,
        RUST,
        Some(42),
        7,
        Some("d1")
    ));
    assert!(!scip::scip_import_should_skip(
        &ig,
        RUST,
        Some(42),
        7,
        Some("d2")
    ));
    assert!(!scip::scip_import_should_skip(&ig, RUST, Some(42), 7, None));
    assert!(!scip::scip_import_should_skip(
        &ig,
        RUST,
        None,
        7,
        Some("d1")
    ));
}

/// A rebuilt graph holds no enrichment, whatever a ledger from before says.
#[test]
fn a_rebuilt_graph_is_behind_under_the_old_ledger() {
    let fx = Fixture::new();
    let stats = fx.import(&fx.run_indexer("1-1"));
    let rebuilt = Fixture::new();
    scip::record_scip_import_with_digest(
        &rebuilt.root().join(".infigraph"),
        RUST,
        42,
        1,
        stats.input_digest.as_deref(),
    );
    assert_eq!(
        behind(rebuilt.root(), &rebuilt.backend.scip_inputs().unwrap()),
        [(RUST.to_string(), Why::FilesChanged)]
    );
}
