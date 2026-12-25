//! What a view holds, table by table, for the tests that compare views with each other
//! and with a store of their own.

use std::collections::BTreeMap;

use infigraph_core::graph::query_exec::{LocalExec, QueryExec};
use infigraph_core::graph::{GraphStore, Scope, KEYED_NODE_TABLES};

pub fn rows(store: &GraphStore, cypher: &str) -> Vec<Vec<String>> {
    let conn = store.connection().unwrap();
    LocalExec::new(&conn)
        .query_rows(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"))
}

pub fn run(store: &GraphStore, cypher: &str) {
    rows(store, cypher);
}

/// The tables that carry `views`, with their columns but `views` and `vkey`: a row's key
/// is where it is kept, not what it says.
pub struct Catalog {
    pub nodes: Vec<(String, Vec<String>)>,
    /// `(name, properties, from, to)`.
    pub rels: Vec<(String, Vec<String>, String, String)>,
}

pub fn catalog(store: &GraphStore) -> Catalog {
    let mut nodes = Vec::new();
    let mut rels = Vec::new();
    for row in rows(store, "CALL show_tables() RETURN *") {
        let (name, kind) = (row[1].clone(), row[2].clone());
        let mut columns: Vec<String> = rows(store, &format!("CALL table_info('{name}') RETURN *"))
            .into_iter()
            .map(|r| r[1].clone())
            .collect();
        if !columns.iter().any(|c| c == "views") {
            continue;
        }
        columns.retain(|c| c != "views" && c != "vkey");
        if kind == "NODE" {
            nodes.push((name, columns));
        } else {
            for end in rows(store, &format!("CALL show_connection('{name}') RETURN *")) {
                rels.push((
                    name.clone(),
                    columns.clone(),
                    end[0].clone(),
                    end[1].clone(),
                ));
            }
        }
    }
    Catalog { nodes, rels }
}

/// Everything `scope` holds: each table's rows, sorted, without their keys and bits.
pub fn dump(store: &GraphStore, scope: Scope) -> BTreeMap<String, Vec<String>> {
    let bit = scope.bit();
    let catalog = catalog(store);
    let mut out = BTreeMap::new();
    for (table, columns) in &catalog.nodes {
        let cells: Vec<String> = columns.iter().map(|c| format!("n.`{c}`")).collect();
        let mut found: Vec<String> = rows(
            store,
            &format!(
                "MATCH (n:{table}) WHERE (n.views & {bit}) <> 0 RETURN {}",
                cells.join(", ")
            ),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(table.clone(), found);
    }
    for (rel, properties, from, to) in &catalog.rels {
        let mut cells = vec!["a.id".to_string(), "b.id".to_string()];
        cells.extend(properties.iter().map(|p| format!("r.`{p}`")));
        let mut found: Vec<String> = rows(
            store,
            &format!(
                "MATCH (a:{from})-[r:{rel}]->(b:{to}) WHERE (r.views & {bit}) <> 0 RETURN {}",
                cells.join(", ")
            ),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(format!("{from}-{rel}->{to}"), found);
    }
    out
}

/// Every row and edge with its bits: the whole graph, for "nothing changed at all".
pub fn everything(store: &GraphStore) -> BTreeMap<String, Vec<String>> {
    let catalog = catalog(store);
    let mut out = BTreeMap::new();
    for (table, _) in &catalog.nodes {
        let key = if KEYED_NODE_TABLES.contains(&table.as_str()) {
            "n.vkey"
        } else {
            "n.id"
        };
        let mut found: Vec<String> =
            rows(store, &format!("MATCH (n:{table}) RETURN {key}, n.views"))
                .into_iter()
                .map(|row| row.join(" | "))
                .collect();
        found.sort();
        out.insert(table.clone(), found);
    }
    for (rel, _, from, to) in &catalog.rels {
        let mut found: Vec<String> = rows(
            store,
            &format!("MATCH (a:{from})-[r:{rel}]->(b:{to}) RETURN a.id, b.id, r.views"),
        )
        .into_iter()
        .map(|row| row.join(" | "))
        .collect();
        found.sort();
        out.insert(format!("{from}-{rel}->{to}"), found);
    }
    out
}

/// Rows and edges no view holds, by table.
pub fn held_by_no_view(store: &GraphStore) -> Vec<String> {
    let catalog = catalog(store);
    let mut out = Vec::new();
    for (table, _) in &catalog.nodes {
        let n = &rows(
            store,
            &format!("MATCH (n:{table}) WHERE n.views = 0 RETURN count(n)"),
        )[0][0];
        if n != "0" {
            out.push(format!("{table}: {n}"));
        }
    }
    for (rel, _, from, to) in &catalog.rels {
        let n = &rows(
            store,
            &format!("MATCH (a:{from})-[r:{rel}]->(b:{to}) WHERE r.views = 0 RETURN count(r)"),
        )[0][0];
        if n != "0" {
            out.push(format!("{from}-{rel}->{to}: {n}"));
        }
    }
    out
}

/// The lines of `got` that `want` lacks and the other way round, by table.
pub fn differences(
    want: &BTreeMap<String, Vec<String>>,
    got: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (table, rows) in want {
        let other = got.get(table).cloned().unwrap_or_default();
        for row in rows.iter().filter(|row| !other.contains(row)) {
            out.push(format!("{table}: missing {row}"));
        }
        for row in other.iter().filter(|row| !rows.contains(row)) {
            out.push(format!("{table}: extra   {row}"));
        }
        if rows.len() != other.len() {
            out.push(format!(
                "{table}: {} rows, wanted {}",
                other.len(),
                rows.len()
            ));
        }
    }
    out
}
