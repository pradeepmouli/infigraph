//! Ingested rows across a rebuild from source.
//!
//! `infigraph ingest` writes rows no source file can bring back, into the same
//! graph a rebuild replaces. The rows of every schema this project can see are
//! written to [`CARRY_FILE`] before the old graph goes ([`save`]) and put into
//! the new one once its symbols are there ([`restore`]). The file is removed
//! only after that, so a rebuild that dies in between is finished by the next
//! `infigraph index` or daemon rebuild.
//!
//! Both are best effort and never fail the rebuild: the graph being replaced
//! may be the one that cannot be read. What could not be carried is named on
//! stderr; the graph it was in is still in the restore pools.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::schema::{discover_schemas, escape, SchemaMeta};
use crate::graph::gated::GatedConnection;
use crate::graph::GraphStore;

/// The rows on their way from one graph to the next, in `.infigraph/`.
pub const CARRY_FILE: &str = "structured-carry.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Carried {
    tables: Vec<Table>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Table {
    node_table: String,
    ddl: Vec<String>,
    columns: Vec<(String, String)>,
    /// `id`, then one value per column.
    rows: Vec<Vec<Json>>,
    edges: Vec<Edges>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Edges {
    name: String,
    from_table: String,
    to_table: String,
    properties: Vec<(String, String)>,
    rows: Vec<EdgeRow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct EdgeRow {
    from: String,
    to: String,
    /// For an edge to a `Symbol`: its name and file. A rebuild can give the
    /// symbol another id, which is why it runs.
    symbol: Option<(String, String)>,
    properties: Vec<Json>,
}

/// What [`restore`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CarryOutcome {
    pub nodes: usize,
    pub edges: usize,
    /// Edges whose other end is not in the new graph.
    pub edges_dropped: usize,
}

/// Write the ingested rows of the graph at `graph` to [`CARRY_FILE`]. `held` is
/// the store when this process already has that graph open. Rows an interrupted
/// rebuild left in the file stay unless this graph has rows of the same table.
pub fn save(infigraph_dir: &Path, graph: &Path, held: Option<&GraphStore>) {
    if let Err(e) = try_save(infigraph_dir, graph, held) {
        eprintln!(
            "warning: rows from `infigraph ingest` could not be read from the graph being \
             replaced and are not in the new one ({e:#}). `infigraph restore` lists the graph \
             they are in; ingest them again to have them back."
        );
    }
}

fn try_save(infigraph_dir: &Path, graph: &Path, held: Option<&GraphStore>) -> Result<()> {
    let root = infigraph_dir.parent().unwrap_or(infigraph_dir);
    let schemas = discover_schemas(root)?;
    if schemas.is_empty() || !graph.exists() {
        return Ok(());
    }
    let opened;
    let store = match held {
        Some(store) => store,
        None => {
            opened = GraphStore::open_read_only(graph)?;
            &opened
        }
    };
    let conn = store.connection()?;
    let present: HashSet<String> = conn
        .query("CALL show_tables() RETURN *")?
        .filter_map(|row| row.get(1).map(ToString::to_string))
        .collect();

    let path = infigraph_dir.join(CARRY_FILE);
    let mut carried = read(&path)?.unwrap_or_default();
    let mut seen = HashSet::new();
    for (_, schema) in &schemas {
        let schema = &schema.schema;
        if !present.contains(&schema.node_table) || !seen.insert(schema.node_table.clone()) {
            continue;
        }
        let table = export(&conn, schema, &present)
            .with_context(|| format!("reading table {}", schema.node_table))?;
        if !table.rows.is_empty() {
            carried.tables.retain(|t| t.node_table != table.node_table);
            carried.tables.push(table);
        }
    }
    if !carried.tables.is_empty() {
        crate::daemon_protocol::write_atomic(&path, &serde_json::to_string(&carried)?)?;
    }
    Ok(())
}

fn read(path: &Path) -> Result<Option<Carried>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("reading {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn export(
    conn: &GatedConnection<'_>,
    schema: &SchemaMeta,
    present: &HashSet<String>,
) -> Result<Table> {
    let pairs = |columns: &[super::schema::ColumnDef]| -> Vec<(String, String)> {
        columns
            .iter()
            .map(|c| (c.name.clone(), c.col_type.clone()))
            .collect()
    };
    let columns = pairs(&schema.columns);
    let wanted: String = columns.iter().map(|(c, _)| format!(", n.{c}")).collect();
    let rows = conn
        .query(&format!(
            "MATCH (n:{}) RETURN n.id{wanted}",
            schema.node_table
        ))?
        .map(|row| row.iter().map(to_json).collect())
        .collect();

    let mut edges = Vec::new();
    for edge in schema.edges.iter().filter(|e| present.contains(&e.name)) {
        let properties = pairs(&edge.properties);
        let symbol = edge.to_table == "Symbol";
        let mut wanted = if symbol { ", b.name, b.file" } else { "" }.to_string();
        wanted.extend(properties.iter().map(|(p, _)| format!(", e.{p}")));
        let skip = if symbol { 4 } else { 2 };
        let rows = conn
            .query(&format!(
                "MATCH (a:{})-[e:{}]->(b:{}) RETURN a.id, b.id{wanted}",
                edge.from_table, edge.name, edge.to_table
            ))?
            .map(|row| EdgeRow {
                from: row[0].to_string(),
                to: row[1].to_string(),
                symbol: symbol.then(|| (row[2].to_string(), row[3].to_string())),
                properties: row[skip..].iter().map(to_json).collect(),
            })
            .collect();
        edges.push(Edges {
            name: edge.name.clone(),
            from_table: edge.from_table.clone(),
            to_table: edge.to_table.clone(),
            properties,
            rows,
        });
    }
    Ok(Table {
        node_table: schema.node_table.clone(),
        ddl: schema.generate_ddl(),
        columns,
        rows,
        edges,
    })
}

/// Put the rows [`save`] wrote into `store`, whose symbols are already there,
/// and remove the file. `None` when nothing was waiting.
pub fn restore(infigraph_dir: &Path, store: &GraphStore) -> Option<CarryOutcome> {
    let path = infigraph_dir.join(CARRY_FILE);
    let outcome = read(&path).and_then(|carried| {
        carried
            .map(|carried| {
                let outcome = import(store, &carried)?;
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
                Ok(outcome)
            })
            .transpose()
    });
    match outcome {
        Ok(Some(done)) => {
            eprintln!(
                "Kept {} ingested row(s) and {} edge(s) across the rebuild{}",
                done.nodes,
                done.edges,
                match done.edges_dropped {
                    0 => String::new(),
                    n => format!("; {n} edge(s) dropped, their other end is not in the new graph"),
                }
            );
            Some(done)
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!(
                "warning: ingested rows were not put back after the rebuild ({e:#}); they are \
                 still in {} and the next full rebuild tries again",
                path.display()
            );
            None
        }
    }
}

fn import(store: &GraphStore, carried: &Carried) -> Result<CarryOutcome> {
    let _lock = store.write_lock()?;
    let conn = store.connection()?;
    // A graph just built from source holds one view.
    let scope = store.sole_scope();
    let mut done = CarryOutcome::default();
    // Every node before any edge: an edge may point at another schema's table,
    // and a relationship table cannot be made before both its ends.
    for table in &carried.tables {
        if let Some(node_ddl) = table.ddl.first() {
            conn.query(node_ddl)?;
        }
        for row in &table.rows {
            let id = row.first().and_then(Json::as_str).unwrap_or_default();
            let values = assignments("n", &table.columns, &row[1..]);
            conn.query(&format!(
                "MERGE (n:{} {{id: '{}'}}){}",
                table.node_table,
                escape(id),
                values.map(|v| format!(" SET {v}")).unwrap_or_default()
            ))
            .with_context(|| format!("row {id} of {}", table.node_table))?;
            done.nodes += 1;
        }
    }
    for table in &carried.tables {
        for ddl in table.ddl.iter().skip(1) {
            conn.query(ddl)?;
        }
        for edges in &table.edges {
            for row in &edges.rows {
                match put_edge(&conn, edges, row, scope)? {
                    true => done.edges += 1,
                    false => done.edges_dropped += 1,
                }
            }
        }
    }
    Ok(done)
}

fn put_edge(
    conn: &GatedConnection<'_>,
    edges: &Edges,
    row: &EdgeRow,
    scope: crate::graph::Scope,
) -> Result<bool> {
    let count = |cypher: &str| -> Result<Vec<String>> {
        Ok(conn
            .query(cypher)?
            .filter_map(|r| r.first().map(ToString::to_string))
            .collect())
    };
    let mut to = row.to.clone();
    let there = |table: &str, id: &str| {
        count(&format!(
            "MATCH (x:{table} {{{}}}) RETURN x.id",
            scope.id_prop_for(table, id)
        ))
    };
    if there(&edges.from_table, &row.from)?.is_empty() {
        return Ok(false);
    }
    if there(&edges.to_table, &to)?.is_empty() {
        // The same symbol under its new id, when there is exactly one.
        let Some((name, file)) = &row.symbol else {
            return Ok(false);
        };
        let in_view = scope.holds("s");
        let found = count(&format!(
            "MATCH (s:Symbol) WHERE s.name = '{}' AND s.file = '{}' AND {in_view} RETURN s.id",
            escape(name),
            escape(file)
        ))?;
        match found.as_slice() {
            [only] => to = only.clone(),
            _ => return Ok(false),
        }
    }
    let values = assignments("e", &edges.properties, &row.properties);
    conn.query(&format!(
        "MATCH (a:{} {{{}}}), (b:{} {{{}}}) MERGE (a)-[e:{}]->(b){}",
        edges.from_table,
        scope.id_prop_for(&edges.from_table, &row.from),
        edges.to_table,
        scope.id_prop_for(&edges.to_table, &to),
        edges.name,
        values.map(|v| format!(" SET {v}")).unwrap_or_default()
    ))
    .with_context(|| format!("edge {} from {} to {to}", edges.name, row.from))?;
    Ok(true)
}

/// `var.col = literal, ...` for every value that is not null.
fn assignments(var: &str, columns: &[(String, String)], values: &[Json]) -> Option<String> {
    let set: Vec<String> = columns
        .iter()
        .zip(values)
        .filter(|(_, v)| !v.is_null())
        .map(|((name, col_type), v)| format!("{var}.{name} = {}", literal(col_type, v)))
        .collect();
    (!set.is_empty()).then(|| set.join(", "))
}

fn literal(col_type: &str, value: &Json) -> String {
    match value {
        Json::String(s) => format!("'{}'", escape(s)),
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(|i| literal("STRING", i)).collect();
            format!("CAST([{}] AS {col_type})", items.join(", "))
        }
        Json::Number(n) if col_type == "DOUBLE" => format!("CAST({n} AS DOUBLE)"),
        other => other.to_string(),
    }
}

/// The column types a schema may declare (`VALID_COL_TYPES`), and null.
fn to_json(value: &kuzu::Value) -> Json {
    match value {
        kuzu::Value::Null(_) => Json::Null,
        kuzu::Value::Bool(b) => Json::from(*b),
        kuzu::Value::Int64(i) => Json::from(*i),
        kuzu::Value::Double(d) => Json::from(*d),
        kuzu::Value::List(_, items) => Json::Array(items.iter().map(to_json).collect()),
        other => Json::String(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"
[schema]
schema_id = "notes"
name = "Notes"
node_table = "Note"

[[schema.columns]]
name = "text"
col_type = "STRING"
[[schema.columns]]
name = "rank"
col_type = "INT64"
[[schema.columns]]
name = "score"
col_type = "DOUBLE"
[[schema.columns]]
name = "done"
col_type = "BOOL"
[[schema.columns]]
name = "tags"
col_type = "STRING[]"

[[schema.edges]]
name = "ABOUT"
from_table = "Note"
to_table = "Symbol"
source_field = "about"
[[schema.edges.properties]]
name = "text"
col_type = "STRING"
"#;

    const ALL: &str = "MATCH (n:Note) RETURN n.id, n.text, n.rank, n.score, n.done, n.tags \
                       ORDER BY n.id";
    const LINKS: &str = "MATCH (n:Note)-[e:ABOUT]->(s:Symbol) RETURN n.id, s.id, e.text \
                         ORDER BY n.id, s.id";

    fn rows(store: &GraphStore, cypher: &str) -> Vec<String> {
        store
            .connection()
            .unwrap()
            .query(cypher)
            .unwrap()
            .map(|r| format!("{r:?}"))
            .collect()
    }

    fn symbol(store: &GraphStore, id: &str, name: &str) {
        store
            .connection()
            .unwrap()
            .query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: '{name}', kind: 'function', file: 'a.ts', \
                 start_line: 1, end_line: 1, signature_hash: '', language: 'typescript', \
                 visibility: '', parent: '', docstring: '', complexity: 0, parameters: '', \
                 return_type: ''}})"
            ))
            .unwrap();
    }

    /// A project whose graph holds three notes on symbols `kept`, `moved`, `gone`.
    fn project() -> (tempfile::TempDir, std::path::PathBuf, GraphStore) {
        let root = tempfile::tempdir().unwrap();
        let ig = root.path().join(".infigraph");
        std::fs::create_dir_all(ig.join("structured-schemas")).unwrap();
        std::fs::write(ig.join("structured-schemas/notes.toml"), SCHEMA).unwrap();
        let store = GraphStore::open(&ig.join("old.kuzu")).unwrap();
        for (id, name) in [
            ("a.ts::kept", "kept"),
            ("a.ts::moved#1", "moved"),
            ("a.ts::gone", "gone"),
        ] {
            symbol(&store, id, name);
        }
        let schema: super::super::StructuredSchema = toml::from_str(SCHEMA).unwrap();
        let data = [
            serde_json::json!({"id": "n1", "text": "it's a \\ path", "rank": 3, "score": 2.0,
                "done": true, "tags": ["x", "it's"], "about": ["kept", "moved"]}),
            serde_json::json!({"id": "n2", "about": ["gone"]}),
            serde_json::json!({"id": "n3", "text": "alone", "rank": -1, "score": 0.25}),
        ];
        super::super::ingest_data(
            &store.connection().unwrap(),
            &schema.schema,
            &data,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        (root, ig, store)
    }

    fn rebuilt(ig: &Path) -> GraphStore {
        let store = GraphStore::open(&ig.join("new.kuzu")).unwrap();
        symbol(&store, "a.ts::kept", "kept");
        symbol(&store, "a.ts::Owner::moved", "moved");
        store
    }

    #[test]
    fn every_column_type_and_the_edges_come_across() {
        let (_root, ig, old) = project();
        let before = rows(&old, ALL);
        assert_eq!(before.len(), 3);
        save(&ig, &ig.join("old.kuzu"), Some(&old));
        let new = rebuilt(&ig);
        assert_eq!(
            restore(&ig, &new),
            Some(CarryOutcome {
                nodes: 3,
                edges: 2,
                edges_dropped: 1
            })
        );
        assert_eq!(rows(&new, ALL), before);
        let links = rows(&new, LINKS).join("\n");
        assert!(links.contains("a.ts::kept"), "{links}");
        assert!(
            links.contains("a.ts::Owner::moved"),
            "follows its symbol to its new id: {links}"
        );
        assert!(!ig.join(CARRY_FILE).exists());
        assert_eq!(restore(&ig, &new), None, "nothing left to do");
    }

    #[test]
    fn a_rebuild_that_died_before_the_restore_is_finished_by_the_next_one() {
        let (_root, ig, old) = project();
        let before = rows(&old, ALL);
        save(&ig, &ig.join("old.kuzu"), Some(&old));
        // The next rebuild starts from a graph that has lost the rows.
        let new = rebuilt(&ig);
        save(&ig, &ig.join("new.kuzu"), Some(&new));
        restore(&ig, &new).unwrap();
        assert_eq!(rows(&new, ALL), before);
    }

    #[test]
    fn restoring_over_rows_that_are_already_there_adds_none() {
        let (_root, ig, old) = project();
        let (nodes, links) = (rows(&old, ALL), rows(&old, LINKS));
        save(&ig, &ig.join("old.kuzu"), Some(&old));
        restore(&ig, &old).unwrap();
        assert_eq!((rows(&old, ALL), rows(&old, LINKS)), (nodes, links));
    }

    #[test]
    fn a_project_with_no_schema_or_no_ingested_row_writes_no_file() {
        let root = tempfile::tempdir().unwrap();
        let ig = root.path().join(".infigraph");
        std::fs::create_dir_all(ig.join("structured-schemas")).unwrap();
        let store = GraphStore::open(&ig.join("old.kuzu")).unwrap();
        save(&ig, &ig.join("old.kuzu"), Some(&store));
        std::fs::write(ig.join("structured-schemas/notes.toml"), SCHEMA).unwrap();
        save(&ig, &ig.join("old.kuzu"), Some(&store));
        assert!(!ig.join(CARRY_FILE).exists());
        assert_eq!(restore(&ig, &store), None);
    }
}
