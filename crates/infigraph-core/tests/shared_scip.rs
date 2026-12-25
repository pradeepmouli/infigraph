//! A SCIP import on a store that several views hold.
//!
//! What an import puts on a symbol is on the row, and the row is every view's that holds
//! that version of the file. So an import in one view changes rows under the others: their
//! generation has to move, since what was built from the old rows is stale. And a view
//! that imports the same index later finds the symbols only SCIP knows already there.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::view_dump::{differences, dump, held_by_no_view};
use infigraph_core::extract::extract_file;
use infigraph_core::graph::{names, GraphStore, Scope};
use infigraph_core::model::FileExtraction;
use infigraph_core::scip::{import_scip_index, use_language_registry};

type Dump = std::collections::BTreeMap<String, Vec<String>>;

const FIXTURE: &str = "scip_ts_method_signatures";
const FILES: [&str; 3] = ["a.ts", "b.tsx", "weird.ts"];

fn view(n: u8) -> Scope {
    Scope::of_view(n).unwrap()
}

fn fixture(file: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(FIXTURE)
        .join(file)
}

fn extracted(file: &str) -> FileExtraction {
    let source = std::fs::read(fixture(file)).unwrap();
    let registry = infigraph_languages::bundled_registry().unwrap();
    let ext = if file.ends_with(".tsx") {
        ".tsx"
    } else {
        ".ts"
    };
    extract_file(file, &source, registry.for_extension(ext).unwrap()).unwrap()
}

/// A project directory holding the fixture's sources, and a store beside them.
struct Project {
    dir: tempfile::TempDir,
    store: GraphStore,
}

impl Project {
    fn new() -> Self {
        use_language_registry(Arc::new(infigraph_languages::bundled_registry().unwrap()));
        let dir = tempfile::tempdir().unwrap();
        for file in FILES {
            std::fs::copy(fixture(file), dir.path().join(file)).unwrap();
        }
        let store = GraphStore::open(&dir.path().join(names::STEM)).unwrap();
        Project { dir, store }
    }

    /// Registers `n` roots, so the store holds views 0 to `n - 1`.
    fn with_views(n: u8) -> Self {
        let project = Self::new();
        {
            let lock = project.store.write_lock().unwrap();
            let conn = project.store.connection().unwrap();
            for number in 0..n {
                let root = project.dir.path().join(format!("root{number}"));
                std::fs::create_dir_all(&root).unwrap();
                let scope = project.store.register_view(&conn, &lock, &root).unwrap();
                assert_eq!(scope.view_number(), number);
            }
        }
        project
    }

    fn write(&self, scope: Scope, files: &[&str]) {
        for file in files {
            self.store.upsert_file(&extracted(file), scope).unwrap();
        }
    }

    fn import(&self, scope: Scope) {
        import_scip_index(
            &fixture("scip.bin"),
            &self.store,
            Some(self.dir.path()),
            scope,
        )
        .unwrap();
    }

    fn generations(&self, scope: Scope) -> (i64, i64) {
        (
            self.store.current_ast_generation_in(scope).unwrap(),
            self.store.current_scip_generation_in(scope).unwrap(),
        )
    }

    fn assert_sound(&self, views: &[u8]) {
        let conn = self.store.connection().unwrap();
        for n in views {
            assert_eq!(
                self.store.check_view_invariants(&conn, view(*n)).unwrap(),
                Vec::<String>::new(),
                "view {n}"
            );
        }
        drop(conn);
        assert_eq!(held_by_no_view(&self.store), Vec::<String>::new());
    }
}

fn assert_same(project: &Project, scope: Scope, want: &Dump, who: &str) {
    let diff = differences(want, &dump(&project.store, scope));
    assert!(diff.is_empty(), "{who} differs:\n  {}", diff.join("\n  "));
}

#[test]
fn a_scip_import_moves_the_generation_of_every_view_holding_an_enriched_row() {
    let project = Project::with_views(3);
    // Views 0 and 1 hold the same three files; view 2 holds none of them.
    project.write(view(0), &FILES);
    project.write(view(1), &FILES);
    let before: Vec<(i64, i64)> = (0..3).map(|n| project.generations(view(n))).collect();

    project.import(view(0));

    let after: Vec<(i64, i64)> = (0..3).map(|n| project.generations(view(n))).collect();
    assert!(
        after[1].0 > before[1].0,
        "view 1 holds rows the import changed, so what it built from them is stale: \
         its generation was {} and is {}",
        before[1].0,
        after[1].0
    );
    assert_eq!(
        after[1].1, before[1].1,
        "view 1 imported nothing: its own import is as old as it was"
    );
    assert_eq!(after[2], before[2], "view 2 holds none of the rows");
    assert!(after[0].1 > before[0].1, "view 0 imported");
    project.assert_sound(&[0, 1, 2]);
}

#[test]
fn a_view_that_imports_what_another_already_imported_answers_as_a_store_of_its_own() {
    let alone = Project::new();
    alone.write(Scope::SOLE, &FILES);
    alone.import(Scope::SOLE);
    let want = dump(&alone.store, Scope::SOLE);
    assert!(
        want["Symbol"].len() > extracted("a.ts").symbols.len(),
        "the fixture's import should add symbols"
    );

    let project = Project::with_views(2);
    project.write(view(0), &FILES);
    project.write(view(1), &FILES);
    project.import(view(0));
    assert_eq!(
        dump(&project.store, view(0)),
        want,
        "the view that imported"
    );
    project.assert_sound(&[0, 1]);

    // The symbols only SCIP knows are in the store already, under the keys this import
    // would give them.
    project.import(view(1));

    assert_eq!(
        dump(&project.store, view(1)),
        want,
        "the view that imported second"
    );
    assert_eq!(
        dump(&project.store, view(0)),
        want,
        "the view that imported first"
    );
    project.assert_sound(&[0, 1]);
}

/// `a.ts` with the same symbols under another content hash: an edit that touched no
/// symbol's own text, so everything SCIP put on them is carried over the rewrite.
fn a_ts_edited() -> FileExtraction {
    let mut edited = extracted("a.ts");
    edited.content_hash = "e".repeat(64);
    edited
}

/// A view edits a file and then puts it back while another view still holds the first
/// version, with what its import put there. The view comes back to rows that exist: it
/// takes the version as it stands, which is what the view that stayed holds. (A store of
/// its own would hold a little less: the rewrite cannot carry a SCIP row that has no
/// owner in the file, and here that row was never lost.)
#[test]
fn a_view_that_returns_to_a_version_another_view_enriched_holds_it_as_it_stands() {
    let project = Project::with_views(2);
    project.write(view(0), &FILES);
    project.write(view(1), &FILES);
    project.import(view(0));
    project.import(view(1));
    let stayed = dump(&project.store, view(0));
    assert_same(&project, view(1), &stayed, "both views, before the edit");

    project.store.upsert_file(&a_ts_edited(), view(1)).unwrap();
    assert_same(
        &project,
        view(0),
        &stayed,
        "the view that stayed, after the edit",
    );
    project.assert_sound(&[0, 1]);

    project
        .store
        .upsert_file(&extracted("a.ts"), view(1))
        .unwrap();
    assert_same(
        &project,
        view(1),
        &stayed,
        "the view that left and came back",
    );
    assert_same(&project, view(0), &stayed, "the view that stayed");
    project.assert_sound(&[0, 1]);
}

/// The same edit in a store of one view and in a view that shares nothing changed by it:
/// what a rewrite carries of the SCIP data is the same in both.
#[test]
fn an_edit_carries_the_same_scip_data_as_in_a_store_of_one_view() {
    let alone = Project::new();
    alone.write(Scope::SOLE, &FILES);
    alone.import(Scope::SOLE);
    alone
        .store
        .upsert_file(&a_ts_edited(), Scope::SOLE)
        .unwrap();
    let want = dump(&alone.store, Scope::SOLE);

    let project = Project::with_views(2);
    project.write(view(0), &FILES);
    project.write(view(1), &FILES);
    project.import(view(0));
    project.import(view(1));
    project.store.upsert_file(&a_ts_edited(), view(1)).unwrap();

    assert_same(&project, view(1), &want, "the view that edited");
    project.assert_sound(&[0, 1]);
}

/// A second view is registered after the first has already written through the same
/// handle. The next write has to know: it asks how many views there are, not what the
/// answer was before.
#[test]
fn a_view_registered_after_the_first_write_is_shared_with_from_then_on() {
    let project = Project::with_views(1);
    project.write(view(0), &FILES);
    {
        let lock = project.store.write_lock().unwrap();
        let conn = project.store.connection().unwrap();
        let root = project.dir.path().join("late");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            project
                .store
                .register_view(&conn, &lock, &root)
                .unwrap()
                .view_number(),
            1
        );
    }
    // The same files: view 1 takes the rows that are there.
    project.write(view(1), &FILES);
    let both = dump(&project.store, view(1));
    assert_same(
        &project,
        view(0),
        &both,
        "view 0, once view 1 holds the same files",
    );

    // And view 0, which wrote first, lets go of a file instead of deleting it.
    project.store.upsert_file(&a_ts_edited(), view(0)).unwrap();
    assert_same(
        &project,
        view(1),
        &both,
        "view 1, after view 0 edited a file",
    );
    project.assert_sound(&[0, 1]);
}

/// A graph whose views cannot be counted takes no write: the writer for a store of one
/// view deletes rows by path, and those may be another view's.
#[test]
fn a_graph_whose_views_cannot_be_read_takes_no_write() {
    let project = Project::new();
    project.write(Scope::SOLE, &FILES);
    let before = dump(&project.store, Scope::SOLE);
    {
        let conn = project.store.connection().unwrap();
        conn.query("DROP TABLE View").unwrap();
    }

    let refused = project.store.upsert_file(&a_ts_edited(), Scope::SOLE);

    let message = format!("{:#}", refused.expect_err("the write should be refused"));
    assert!(
        message.contains("how many views"),
        "the refusal should say why: {message}"
    );
    assert_eq!(
        dump(&project.store, Scope::SOLE),
        before,
        "nothing was written"
    );
}
