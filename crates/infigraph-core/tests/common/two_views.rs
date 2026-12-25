//! One graph that holds three views of a project, for the tests that a statement stays in
//! its own view (`tests/scope_leak.rs` here and in `infigraph-mcp`).
//!
//! View A (bit 1) is a small project, indexed as any project is. The other two are copies
//! of it, written straight into the graph by reading the catalog, so a table added to the
//! schema later is copied too:
//!
//! - the **twin** (bit 2): every row and edge of A again with the same names and the same
//!   files, under another id. A statement that finds rows by a name or a file and forgets
//!   the view finds the twin's rows as well, and its answer changes.
//! - the **far** view (bit 4): the copy again with [`MARKER`] in every id, name and path.
//!   A statement that lists rows and forgets the view prints the marker.
//!
//! Some of A's rows are then shared: the rows of two files, and the edges between them,
//! get the twin's bit beside A's, as the rows of a file two worktrees have in common do.
//! A statement that tests `views = 1` where it means "has bit 1" loses them.
//!
//! And edges that cross, each carrying the other view's bit and never A's: from an A row
//! to a copy, from a copy to an A row, and between two A rows that A itself does not join.
//! The last kind is what an edge between two shared rows looks like when only another
//! worktree has it: both ends are in view A and the edge is not. Edges inside one file's
//! rows (`CONTAINS`, `DEFINES`, `HAS_STATEMENT`) get no such edge, since a file version's
//! rows always carry the same bits, and a folder only gets edges to another view's rows,
//! which is what a shared folder holding another worktree's file looks like.
//!
//! A test reads everything once with only view A in the graph, calls
//! [`TwoViews::add_foreign_views`], and reads everything again: the answers must be the
//! same, and none may hold the marker.

#![allow(dead_code)] // two test crates include this file, and each uses part of it

use std::path::{Path, PathBuf};

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{
    names, CallsServiceEdge, Concern, CrossServiceEdgeCandidate, GraphStore, ResolvesToEdge, Scope,
    TaintFlowEdge, SCOPED_NODE_TABLES,
};
use infigraph_core::CodeIndex;

/// In every id of the twin and the far view, and in every name and path of the far view.
pub const MARKER: &str = "zz_foreign";
/// The one symbol of view A that carries a SCIP moniker, and its file.
pub const ENRICHED_SYMBOL: &str = "app/helpers.py::double";
pub const ENRICHED_FILE: &str = "app/helpers.py";

/// The prefix of every id in the twin view.
pub const TWIN_ID: &str = "zz_foreign/twin/";
/// The prefix of every id and path in the far view.
pub const FAR_ID: &str = "zz_foreign/far/";
/// The prefix of every name in the far view.
pub const FAR_NAME: &str = "zz_foreign_";

/// Edge tables whose two ends are rows of one file version: they share their bits, so an
/// edge of another view between two of A's rows cannot exist.
const WITHIN_ONE_FILE: &[&str] = &["CONTAINS", "DEFINES", "HAS_STATEMENT"];

pub struct TwoViews {
    pub dir: tempfile::TempDir,
    /// The indexed project.
    pub a: Scope,
    /// The copy under other ids.
    pub twin: Scope,
    /// The copy with the marker everywhere.
    pub far: Scope,
}

/// What one table holds after [`TwoViews::add_foreign_views`]: `in_a` rows with view A's
/// bit, `foreign` rows with any other view's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCount {
    pub table: String,
    pub is_rel: bool,
    pub in_a: usize,
    pub foreign: usize,
}

impl TwoViews {
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn graph_path(&self) -> PathBuf {
        self.root().join(".infigraph").join(names::STEM)
    }

    /// Ids of view A's symbols, with the id each has in the twin and in the far view (ids
    /// that exist only once the foreign views are written, and never in view A).
    pub fn symbol_ids(&self) -> Vec<String> {
        with_copies(self.ids_of("Symbol"))
    }

    /// Paths of view A's files, with the path each has in the far view.
    pub fn files(&self) -> Vec<String> {
        let mut files = self.ids_of("File");
        let far: Vec<String> = files.iter().map(|f| format!("{FAR_ID}{f}")).collect();
        files.extend(far);
        files
    }

    fn ids_of(&self, table: &str) -> Vec<String> {
        let store = GraphStore::open_read_only(&self.graph_path()).unwrap();
        let conn = store.connection().unwrap();
        run(
            &LocalExec::new(&conn),
            &format!("MATCH (n:{table}) WHERE (n.views & 1) <> 0 RETURN n.id ORDER BY n.id"),
        )
        .into_iter()
        .map(|mut row| row.remove(0))
        .collect()
    }

    /// Write the twin and the far view and the edges that cross. Fails when a table of the
    /// code graph ends up with no row or edge of another view: the fixture has to cover
    /// every table, or a leak from the one it misses goes unseen.
    pub fn add_foreign_views(&self) -> Vec<TableCount> {
        self.add_views(true)
    }

    /// The twin and the far view with no edge that crosses into view A: the state a
    /// write as view A can meet today. An edge of another view on one of A's rows means
    /// the row is shared, and removing a shared row is the writer of a later part.
    pub fn add_copies(&self) -> Vec<TableCount> {
        self.add_views(false)
    }

    fn add_views(&self, crossing: bool) -> Vec<TableCount> {
        let store = GraphStore::open(&self.graph_path()).unwrap();
        let conn = store.connection().unwrap();
        let exec = LocalExec::new(&conn);
        let catalog = Catalog::read(&exec);

        for (bit, id_prefix, rename) in [
            (self.twin.bit(), TWIN_ID, false),
            (self.far.bit(), FAR_ID, true),
        ] {
            for table in &catalog.nodes {
                copy_nodes(&exec, table, bit, id_prefix, rename);
            }
            for rel in &catalog.rels {
                copy_edges(&exec, rel, bit, id_prefix);
            }
            for table in &catalog.nodes {
                a_row_of_its_own(&exec, table, bit, id_prefix, rename);
            }
        }
        for rel in &catalog.rels {
            if crossing {
                crossing_edges(&exec, rel, self.twin.bit(), self.far.bit());
            } else {
                an_edge_of_its_own(&exec, rel, self.far.bit());
            }
        }
        if crossing {
            share_with_the_twin(&exec, &catalog, self.twin.bit());
        }

        let counts = catalog.counts(&exec);
        let uncovered: Vec<&str> = counts
            .iter()
            .filter(|c| c.foreign == 0)
            .map(|c| c.table.as_str())
            .collect();
        assert!(
            uncovered.is_empty(),
            "the fixture wrote no other view's row or edge into {uncovered:?}: teach \
             tests/common/two_views.rs about these tables"
        );
        counts
    }
}

fn with_copies(ids: Vec<String>) -> Vec<String> {
    let mut all = ids.clone();
    all.extend(ids.iter().map(|id| format!("{TWIN_ID}{id}")));
    all.extend(ids.iter().map(|id| format!("{FAR_ID}{id}")));
    all
}

/// The project of view A, indexed, with a row in as many tables as the indexer and the
/// whole-graph passes will write. Only view A is in the graph when this returns.
pub fn build_view_a() -> TwoViews {
    // The tools and commands under test open the project themselves: straight from the
    // graph file, with no daemon and no watcher left behind.
    std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
    std::env::set_var("INFIGRAPH_NO_WATCH", "1");

    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path());
    let registry = infigraph_languages::bundled_registry().unwrap();
    let mut index = CodeIndex::open(dir.path(), registry).unwrap();
    index.init_kuzu_in_view(Scope::SOLE).unwrap();
    index.index().unwrap();
    enrich(&index, dir.path());
    drop(index);
    mark_enriched(dir.path());

    TwoViews {
        dir,
        a: Scope::SOLE,
        twin: Scope::of_view(1).unwrap(),
        far: Scope::of_view(2).unwrap(),
    }
}

/// [`build_view_a`] with the foreign views already written.
pub fn build() -> TwoViews {
    let views = build_view_a();
    views.add_foreign_views();
    views
}

/// [`build_view_a`] with the copies written and no edge crossing into view A.
pub fn build_copies_only() -> TwoViews {
    let views = build_view_a();
    views.add_copies();
    views
}

fn write_project(root: &Path) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "app/base.py",
        "class Base:\n    \"\"\"The base of every service.\"\"\"\n\n    def run(self, n):\n        if n > 1:\n            return n\n        return 0\n",
    );
    write(
        "app/service.py",
        "from app.base import Base\nfrom app import helpers\n\n\nclass Service(Base):\n    def run(self, n):\n        for i in range(n):\n            helpers.double(i)\n        return helpers.double(n)\n\n\ndef entry():\n    \"\"\"Run the service once.\"\"\"\n    return Service().run(3)\n\n\ndef handler():\n    \"\"\"@app.get('/double')\"\"\"\n    return entry()\n",
    );
    write(
        "app/helpers.py",
        "def double(n):\n    \"\"\"Twice n.\"\"\"\n    return n * 2\n\n\ndef unused():\n    return double(1)\n",
    );
    write(
        "tests/test_service.py",
        "from app.service import entry\n\n\ndef test_entry():\n    assert entry() == 6\n",
    );
    write(
        "package.json",
        "{\n  \"name\": \"p\",\n  \"dependencies\": {\"left-pad\": \"1.0.0\"},\n  \"devDependencies\": {\"vitest\": \"2.0.0\"}\n}\n",
    );
}

/// A SCIP moniker on one symbol of view A, as an import leaves one, so the reads that
/// count enriched symbols have one to count. The copies of the other views carry it too.
fn mark_enriched(root: &Path) {
    let graph = root.join(".infigraph").join(names::STEM);
    let store = GraphStore::open(&graph).unwrap();
    let conn = store.connection().unwrap();
    let exec = LocalExec::new(&conn);
    run(
        &exec,
        &format!(
            "MATCH (s:Symbol) WHERE s.id = '{ENRICHED_SYMBOL}' AND s.views = 1 \
             SET s.scip_id = 'scip-python python p 1.0 `app.helpers`/double().'"
        ),
    );
    assert_eq!(
        count(
            &exec,
            "MATCH (s:Symbol) WHERE s.scip_id <> '' AND s.views = 1 RETURN count(s)"
        ),
        1
    );
}

/// The passes that write over the whole graph, so view A has rows in their tables too.
pub fn enrich(index: &CodeIndex, root: &Path) {
    let backend = index.backend().unwrap();
    let double = "app/helpers.py::double".to_string();
    let entry = "app/service.py::entry".to_string();
    for id in [&double, &entry] {
        assert!(
            backend.find_symbol_by_id(id).unwrap().is_some(),
            "the fixture project should define {id}"
        );
    }
    backend
        .store_clusters(&[double.clone(), entry.clone()], &[0, 1], 0.5)
        .unwrap();
    backend
        .replace_concerns(&[Concern {
            symbol_id: double.clone(),
            kind: "logging".into(),
            detail: "d".into(),
        }])
        .unwrap();
    backend
        .store_config_bindings(&[infigraph_core::config::ConfigBindingWire {
            symbol_id: double.clone(),
            kind: "env".into(),
            key: "K".into(),
            value: "v".into(),
            profile: "".into(),
            source_file: "app/helpers.py".into(),
        }])
        .unwrap();
    backend
        .replace_taint_flows(&[TaintFlowEdge {
            symbol_id: double.clone(),
            source_kind: "http".into(),
            sink_kind: "sql".into(),
            path: "p".into(),
        }])
        .unwrap();
    backend
        .replace_resolves_to(&[ResolvesToEdge {
            caller_symbol: entry.clone(),
            target: double.clone(),
            mechanism: "reflection".into(),
            config_source: "".into(),
        }])
        .unwrap();
    backend
        .write_calls_service_edges(&[CallsServiceEdge {
            symbol_id: entry.clone(),
            target_id: double.clone(),
            method: "GET".into(),
            path: "/x".into(),
        }])
        .unwrap();
    backend
        .write_cross_service_edges(&[CrossServiceEdgeCandidate {
            target_id: "external::svc::GET /y".into(),
            target_name: "GET /y".into(),
            docstring: "".into(),
            caller_symbol_id: entry.clone(),
            method: "GET".into(),
            path: "/y".into(),
            target_service: "svc".into(),
            protocol: "http".into(),
        }])
        .unwrap();
    backend.upsert_similar_edge(&double, &entry, 0.95).unwrap();
    backend.derive_tested_by_edges(None).unwrap();
    infigraph_core::manifest::index_manifests(root, backend).unwrap();
}

fn run(exec: &dyn QueryExec, cypher: &str) -> Vec<Vec<String>> {
    exec.query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

fn count(exec: &dyn QueryExec, cypher: &str) -> usize {
    run(exec, cypher)[0][0]
        .parse()
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The tables of the code graph that carry `views`, read from the engine.
struct Catalog {
    nodes: Vec<NodeTable>,
    rels: Vec<RelTable>,
}

struct NodeTable {
    name: String,
    /// Every column but `views`.
    columns: Vec<String>,
}

struct RelTable {
    name: String,
    /// Every property but `views`.
    properties: Vec<String>,
    /// `(from, to)` node tables: a rel table can join more than one pair.
    ends: Vec<(String, String)>,
}

impl Catalog {
    fn read(exec: &dyn QueryExec) -> Self {
        let mut nodes = Vec::new();
        let mut rels = Vec::new();
        // `show_tables` rows are (id, name, type, database name, comment).
        for row in run(exec, "CALL show_tables() RETURN *") {
            let (name, kind) = (row[1].clone(), row[2].clone());
            // `table_info` rows are (property id, name, type, default expression, ...).
            let mut columns: Vec<String> =
                run(exec, &format!("CALL table_info('{name}') RETURN *"))
                    .into_iter()
                    .map(|r| r[1].clone())
                    .collect();
            let before = columns.len();
            columns.retain(|c| c != "views");
            if columns.len() == before {
                // No `views`: the store's own bookkeeping row, not part of any view.
                continue;
            }
            if kind == "NODE" {
                assert!(
                    columns.iter().any(|c| c == "id"),
                    "{name} has no `id` column for the fixture to copy under"
                );
                nodes.push(NodeTable { name, columns });
            } else {
                // `show_connection` rows start (source table, destination table, ...).
                let ends = run(exec, &format!("CALL show_connection('{name}') RETURN *"))
                    .into_iter()
                    .map(|r| (r[0].clone(), r[1].clone()))
                    .collect();
                rels.push(RelTable {
                    name,
                    properties: columns,
                    ends,
                });
            }
        }
        for table in SCOPED_NODE_TABLES {
            assert!(
                nodes.iter().any(|n| n.name == *table),
                "{table} is a scoped table and the graph has no such table with `views`"
            );
        }
        Catalog { nodes, rels }
    }

    fn counts(&self, exec: &dyn QueryExec) -> Vec<TableCount> {
        let nodes = self.nodes.iter().map(|t| {
            let name = &t.name;
            TableCount {
                table: name.clone(),
                is_rel: false,
                in_a: count(
                    exec,
                    &format!("MATCH (n:{name}) WHERE (n.views & 1) <> 0 RETURN count(n)"),
                ),
                foreign: count(
                    exec,
                    &format!("MATCH (n:{name}) WHERE n.views <> 1 RETURN count(n)"),
                ),
            }
        });
        let rels = self.rels.iter().map(|t| {
            let name = &t.name;
            TableCount {
                table: name.clone(),
                is_rel: true,
                in_a: count(
                    exec,
                    &format!("MATCH ()-[r:{name}]->() WHERE (r.views & 1) <> 0 RETURN count(r)"),
                ),
                foreign: count(
                    exec,
                    &format!("MATCH ()-[r:{name}]->() WHERE r.views <> 1 RETURN count(r)"),
                ),
            }
        });
        nodes.chain(rels).collect()
    }
}

/// Every row of view A again, under `id_prefix` and with `bit`. With `rename`, its name
/// and its paths carry the marker too.
fn copy_nodes(exec: &dyn QueryExec, table: &NodeTable, bit: i64, id_prefix: &str, rename: bool) {
    let name = &table.name;
    let assigns: Vec<String> = table
        .columns
        .iter()
        .map(|column| {
            let prefix = match column.as_str() {
                // The key carries the marker as the id does: a copy is another row.
                "id" | "vkey" => Some(id_prefix),
                "file" | "path" if rename => Some(id_prefix),
                "name" if rename => Some(FAR_NAME),
                _ => None,
            };
            match prefix {
                Some(prefix) if column == "id" || column == "vkey" => {
                    format!("{column}: '{prefix}' + n.{column}")
                }
                // Backticks: a column may be named like a keyword (`profile`).
                Some(prefix) => format!(
                    "`{column}`: CASE WHEN n.`{column}` IS NULL THEN n.`{column}` \
                     ELSE '{prefix}' + n.`{column}` END"
                ),
                None => format!("`{column}`: n.`{column}`"),
            }
        })
        .collect();
    let rows = run(
        exec,
        &format!("MATCH (n:{name}) WHERE n.views = 1 RETURN n.id"),
    )
    .len();
    run(
        exec,
        &format!(
            "MATCH (n:{name}) WHERE n.views = 1 CREATE (:{name} {{{}, views: {bit}}})",
            assigns.join(", ")
        ),
    );
    assert_eq!(
        count(
            exec,
            &format!("MATCH (n:{name}) WHERE n.views = {bit} RETURN count(n)")
        ),
        rows,
        "copies of {name} for bit {bit}"
    );
}

/// Every edge of view A again, between the copies of its two ends.
fn copy_edges(exec: &dyn QueryExec, rel: &RelTable, bit: i64, id_prefix: &str) {
    let name = &rel.name;
    let properties: String = rel
        .properties
        .iter()
        .map(|p| format!("`{p}`: r.`{p}`, "))
        .collect();
    for (from, to) in &rel.ends {
        run(
            exec,
            &format!(
                "MATCH (a:{from})-[r:{name}]->(b:{to}) WHERE r.views = 1 \
                 MATCH (a2:{from}), (b2:{to}) \
                 WHERE a2.id = '{id_prefix}' + a.id AND b2.id = '{id_prefix}' + b.id \
                 CREATE (a2)-[:{name} {{{properties}views: {bit}}}]->(b2)"
            ),
        );
    }
}

/// A row no view but this one has, in a table view A left empty: there was nothing to
/// copy, and a read of the table still has to be tested.
fn a_row_of_its_own(
    exec: &dyn QueryExec,
    table: &NodeTable,
    bit: i64,
    id_prefix: &str,
    rename: bool,
) {
    let name = &table.name;
    if count(
        exec,
        &format!("MATCH (n:{name}) WHERE n.views = {bit} RETURN count(n)"),
    ) > 0
    {
        return;
    }
    let mut assigns = vec![format!("id: '{id_prefix}only'")];
    if table.columns.iter().any(|c| c == "vkey") {
        assigns.push(format!("vkey: '{id_prefix}only'"));
    }
    if table.columns.iter().any(|c| c == "name") {
        let shown = if rename { FAR_NAME } else { "" };
        assigns.push(format!("name: '{shown}only'"));
    }
    run(
        exec,
        &format!("CREATE (:{name} {{{}, views: {bit}}})", assigns.join(", ")),
    );
}

/// Edges of another view that touch view A's rows.
fn crossing_edges(exec: &dyn QueryExec, rel: &RelTable, twin_bit: i64, far_bit: i64) {
    let name = &rel.name;
    let within_one_file = WITHIN_ONE_FILE.contains(&name.as_str());
    for (from, to) in &rel.ends {
        let from_a_folder = from == "Folder";
        let mut created = 0;
        if !within_one_file {
            for bit in [twin_bit, far_bit] {
                // From a row of A to a row of the other view.
                created += link_first(
                    exec,
                    rel,
                    (from, to),
                    &format!("a.views = 1 AND b.views = {bit}"),
                    bit,
                );
                if !from_a_folder {
                    // From a row of the other view to a row of A.
                    created += link_first(
                        exec,
                        rel,
                        (from, to),
                        &format!("a.views = {bit} AND b.views = 1"),
                        bit,
                    );
                }
            }
            if !from_a_folder {
                // Between two rows of A that A does not join: only the edge is foreign.
                created += link_first(
                    exec,
                    rel,
                    (from, to),
                    &format!(
                        "a.views = 1 AND b.views = 1 AND a.id <> b.id \
                         AND NOT EXISTS {{ MATCH (a)-[:{name}]->(b) }}"
                    ),
                    twin_bit,
                );
            }
        }
        let foreign = count(
            exec,
            &format!("MATCH (:{from})-[r:{name}]->(:{to}) WHERE r.views <> 1 RETURN count(r)"),
        );
        if created == 0 && foreign == 0 {
            // Nothing of A to copy and nothing of A to cross: an edge inside the far view.
            link_first(
                exec,
                rel,
                (from, to),
                &format!("a.views = {far_bit} AND b.views = {far_bit}"),
                far_bit,
            );
        }
    }
}

/// Files of view A whose rows the twin view holds too, as two worktrees hold the rows of
/// a file neither has changed.
const SHARED_FILES: &[&str] = &["app/base.py", "app/service.py"];

/// Give the twin's bit to the rows of [`SHARED_FILES`] and to the edges between them, so
/// that view A holds rows whose `views` is not exactly its own bit. A statement that
/// tests `views = 1` where it means "has bit 1" loses these rows, and answers differently.
fn share_with_the_twin(exec: &dyn QueryExec, catalog: &Catalog, twin_bit: i64) {
    let files = SHARED_FILES
        .iter()
        .map(|f| quoted(f))
        .collect::<Vec<_>>()
        .join(", ");
    let both = 1 | twin_bit;
    let mut shared = 0;
    for table in &catalog.nodes {
        let name = &table.name;
        for column in ["file", "path"] {
            if table.columns.iter().any(|c| c == column) {
                run(
                    exec,
                    &format!(
                        "MATCH (n:{name}) WHERE n.views = 1 AND n.{column} IN [{files}] \
                         SET n.views = {both}"
                    ),
                );
            }
        }
        shared += count(
            exec,
            &format!("MATCH (n:{name}) WHERE n.views = {both} RETURN count(n)"),
        );
    }
    assert!(shared > 0, "no row of view A was shared with the twin");
    for rel in &catalog.rels {
        let name = &rel.name;
        for (from, to) in &rel.ends {
            run(
                exec,
                &format!(
                    "MATCH (a:{from})-[r:{name}]->(b:{to}) \
                     WHERE r.views = 1 AND a.views = {both} AND b.views = {both} \
                     SET r.views = {both}"
                ),
            );
        }
    }
}

/// An edge inside the far view, in a table that has none of any other view.
fn an_edge_of_its_own(exec: &dyn QueryExec, rel: &RelTable, far_bit: i64) {
    let name = &rel.name;
    for (from, to) in &rel.ends {
        let foreign = count(
            exec,
            &format!("MATCH (:{from})-[r:{name}]->(:{to}) WHERE r.views <> 1 RETURN count(r)"),
        );
        if foreign == 0 {
            link_first(
                exec,
                rel,
                (from, to),
                &format!("a.views = {far_bit} AND b.views = {far_bit}"),
                far_bit,
            );
        }
    }
}

/// One edge of `rel` with `bit`, between the first pair of rows that `pair_where` holds
/// for. Returns how many it made: none when no such pair exists.
fn link_first(
    exec: &dyn QueryExec,
    rel: &RelTable,
    (from, to): (&String, &String),
    pair_where: &str,
    bit: i64,
) -> usize {
    let name = &rel.name;
    let pair = run(
        exec,
        &format!(
            "MATCH (a:{from}), (b:{to}) WHERE {pair_where} \
             RETURN a.id, b.id ORDER BY a.id, b.id LIMIT 1"
        ),
    );
    let Some(pair) = pair.first() else {
        return 0;
    };
    run(
        exec,
        &format!(
            "MATCH (a:{from} {{id: {}}}), (b:{to} {{id: {}}}) \
             CREATE (a)-[:{name} {{views: {bit}}}]->(b)",
            quoted(&pair[0]),
            quoted(&pair[1])
        ),
    );
    1
}

/// How many rows and edges of other views each table holds, as `table=count` lines: what
/// a write under view A must leave as it found it. An edge counts only when both its ends
/// are another view's rows, since an edge goes with a row of A that a write removes.
pub fn foreign_census(graph: &Path) -> Vec<String> {
    let store = GraphStore::open_read_only(graph).unwrap();
    let conn = store.connection().unwrap();
    let exec = LocalExec::new(&conn);
    let catalog = Catalog::read(&exec);
    let mut lines = Vec::new();
    for table in &catalog.nodes {
        let name = &table.name;
        lines.push(format!(
            "{name}={}",
            count(
                &exec,
                &format!("MATCH (n:{name}) WHERE n.views <> 1 RETURN count(n)")
            )
        ));
    }
    for rel in &catalog.rels {
        let name = &rel.name;
        lines.push(format!(
            "{name}={}",
            count(
                &exec,
                &format!(
                    "MATCH (a)-[r:{name}]->(b) \
                     WHERE r.views <> 1 AND a.views <> 1 AND b.views <> 1 RETURN count(r)"
                )
            )
        ));
    }
    lines
}
