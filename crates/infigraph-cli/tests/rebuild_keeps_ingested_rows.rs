//! `infigraph ingest` puts rows in the code graph that no source file can bring
//! back. A rebuild from source replaces that graph, and an upgrade that names
//! symbols differently (`graph::id_scheme`) rebuilds without being asked, so
//! every rebuild path carries them (`structured::carry`).

mod support;

use std::path::{Path, PathBuf};

use infigraph_core::graph::{names, GraphStore};
use infigraph_core::{DAEMON_BACKEND, LOCAL_BACKEND};

const SCHEMA: &str = "[schema]\nschema_id = \"note\"\nname = \"Note\"\nnode_table = \"Note\"\n\n\
                      [[schema.columns]]\nname = \"text\"\ncol_type = \"STRING\"\n\n\
                      [[schema.edges]]\nname = \"ABOUT\"\nfrom_table = \"Note\"\n\
                      to_table = \"Symbol\"\nsource_field = \"about\"\n";
const DATA: &str = r#"[{"id": "n1", "text": "only in the graph", "about": ["hello"]}]"#;
const ROWS: &str = "MATCH (n:Note)-[:ABOUT]->(s:Symbol) RETURN n.id, n.text, s.name";

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Project {
    fn with_an_ingested_row() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (root, home) = (dir.path().join("project"), dir.path().join("home"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(root.join("hello.py"), "def hello():\n    pass\n").unwrap();
        let project = Project {
            _dir: dir,
            root,
            home,
        };
        project.ok(LOCAL_BACKEND, &["index", "--no-embed"]);
        let schemas = project.ig().join("structured-schemas");
        std::fs::create_dir_all(&schemas).unwrap();
        std::fs::write(schemas.join("note.toml"), SCHEMA).unwrap();
        let data = project.home.join("notes.json");
        std::fs::write(&data, DATA).unwrap();
        let data = data.to_str().unwrap();
        project.ok(
            LOCAL_BACKEND,
            &["ingest", "--schema", "note", "--data-file", data],
        );
        assert_eq!(project.row(), "only in the graph");
        project
    }

    fn ig(&self) -> PathBuf {
        self.root.join(".infigraph")
    }

    fn ok(&self, backend: &str, args: &[&str]) -> String {
        let out = support::run(&self.root, &self.home, backend, args);
        support::assert_ok(&out, &args.join(" "));
        support::stdout(&out)
    }

    /// The ingested row's text, if the row is still linked to its symbol.
    fn row(&self) -> &'static str {
        let out = self.ok(LOCAL_BACKEND, &["query", ROWS]);
        match out.contains("only in the graph") && out.contains("hello") {
            true => "only in the graph",
            false => panic!("the ingested row is gone: {out:?}"),
        }
    }
}

fn mark_ids_as_an_older_scheme(ig: &Path) {
    let store = GraphStore::open(&names::live(ig)).unwrap();
    store
        .connection()
        .unwrap()
        .query("MATCH (g:GraphMeta) SET g.id_scheme = 0")
        .unwrap();
}

#[test]
fn an_index_that_rebuilds_an_older_graph_keeps_the_ingested_rows_and_their_schema() {
    let project = Project::with_an_ingested_row();
    mark_ids_as_an_older_scheme(&project.ig());
    let said = project.ok(LOCAL_BACKEND, &["index", "--no-embed"]);
    assert!(said.contains("rebuilding it in full"), "{said}");
    project.row();
    assert!(project.ig().join("structured-schemas/note.toml").exists());
}

#[test]
fn a_rebuild_on_request_keeps_the_ingested_rows() {
    let project = Project::with_an_ingested_row();
    project.ok(LOCAL_BACKEND, &["rebuild", "--no-embed"]);
    project.row();
}

#[test]
fn a_rebuild_by_the_daemon_keeps_the_ingested_rows() {
    let project = Project::with_an_ingested_row();
    let daemon = support::spawn_daemon(&project.root, &project.home);
    let said = project.ok(DAEMON_BACKEND, &["rebuild", "--no-embed"]);
    assert!(said.contains("full reindex"), "{said}");
    drop(daemon);
    project.row();
}
