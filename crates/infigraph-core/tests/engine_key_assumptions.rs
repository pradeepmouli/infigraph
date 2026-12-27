//! What versioned keys ask of the graph engine, pinned.
//!
//! Rows that belong to a file are keyed by the file's content: the primary key is `vkey`
//! (today's id and a short form of the content hash) and `id` is an ordinary column, so
//! two versions of one file can sit in one store. Each thing that design leans on is a
//! test here on a bare database, beside `engine_scope_assumptions`.

use std::path::Path;

use kuzu::{Connection, Database, SystemConfig, Value};

fn open(dir: &Path) -> Database {
    Database::new(dir.join("g.kuzu"), SystemConfig::default()).expect("open a bare database")
}

fn run(conn: &Connection<'_>, cypher: &str) {
    conn.query(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"));
}

fn rows(conn: &Connection<'_>, cypher: &str) -> Vec<Vec<String>> {
    let result = conn
        .query(cypher)
        .unwrap_or_else(|e| panic!("{cypher}\n{e}"));
    result
        .map(|row| {
            row.unwrap_or_else(|e| panic!("{cypher}\n{e}"))
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect()
}

fn column(conn: &Connection<'_>, cypher: &str) -> Vec<String> {
    let mut all: Vec<String> = rows(conn, cypher)
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect();
    all.sort();
    all
}

fn keyed_schema(conn: &Connection<'_>) {
    run(
        conn,
        "CREATE NODE TABLE N(vkey STRING, id STRING, views INT64 DEFAULT 1, PRIMARY KEY(vkey))",
    );
    run(
        conn,
        "CREATE REL TABLE C(FROM N TO N, views INT64 DEFAULT 1)",
    );
}

fn plan(conn: &Connection<'_>, cypher: &str) -> String {
    rows(conn, &format!("EXPLAIN {cypher}"))
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The two operators that find a row by its primary key: one for a literal, one for a
/// key that arrives as a variable.
fn through_the_index(plan: &str) -> bool {
    plan.contains("PRIMARY_KEY_SCAN_NODE_TABLE") || plan.contains("QUERY_PRIMARY_KEY_LOOKUP")
}

fn two_versions(conn: &Connection<'_>) {
    keyed_schema(conn);
    run(
        conn,
        "CREATE (:N {vkey: 'a.py::f@1111', id: 'a.py::f'}), \
         (:N {vkey: 'a.py::f@2222', id: 'a.py::f', views: 2}), \
         (:N {vkey: 'b.py::g@3333', id: 'b.py::g'})",
    );
}

/// The reason for the key: one id, two contents, two rows. The key itself stays unique.
#[test]
fn two_versions_of_one_id_live_in_one_table() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    two_versions(&conn);
    assert_eq!(
        column(&conn, "MATCH (n:N) WHERE n.id = 'a.py::f' RETURN n.vkey"),
        ["a.py::f@1111", "a.py::f@2222"]
    );
    let again = conn
        .query("CREATE (:N {vkey: 'a.py::f@1111', id: 'other'})")
        .expect_err("a second row with a key the table holds");
    assert!(
        again.to_string().contains("duplicated primary key"),
        "{again}"
    );
}

/// Why every lookup by id goes through the key: the key is found through the hash index,
/// and `id`, now an ordinary column, is found by reading the whole table.
#[test]
fn a_lookup_by_key_uses_the_index_and_a_lookup_by_id_scans() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    two_versions(&conn);
    for by_key in [
        "MATCH (n:N) WHERE n.vkey = 'a.py::f@1111' RETURN n.id",
        "MATCH (n:N {vkey: 'a.py::f@1111'}) RETURN n.id",
        "UNWIND ['a.py::f@1111', 'b.py::g@3333'] AS k MATCH (n:N) WHERE n.vkey = k RETURN n.id",
    ] {
        let plan = plan(&conn, by_key);
        assert!(through_the_index(&plan), "{by_key}\n{plan}");
    }
    for scanned in [
        "MATCH (n:N) WHERE n.id = 'a.py::f' RETURN n.id",
        // A list of keys is a scan too, as a list of ids is today: lists go through UNWIND.
        "MATCH (n:N) WHERE n.vkey IN ['a.py::f@1111', 'b.py::g@3333'] RETURN n.id",
    ] {
        let plan = plan(&conn, scanned);
        assert!(!through_the_index(&plan), "{scanned}\n{plan}");
        assert!(plan.contains("SCAN_NODE_TABLE"), "{scanned}\n{plan}");
    }
}

/// Edges name their ends by key: in a pair write and in a bulk load.
#[test]
fn an_edge_write_and_a_rel_load_find_their_ends_by_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    two_versions(&conn);
    run(
        &conn,
        "UNWIND [{a: 'a.py::f@1111', b: 'b.py::g@3333'}] AS p \
         MATCH (a:N) WHERE a.vkey = p.a MATCH (b:N) WHERE b.vkey = p.b \
         CREATE (a)-[:C {views: 1}]->(b)",
    );
    let file = dir.path().join("rel.csv");
    std::fs::write(&file, "a.py::f@2222,b.py::g@3333,2\n").unwrap();
    run(
        &conn,
        &format!(
            "COPY C FROM '{}' (header=false)",
            file.display().to_string().replace('\\', "/")
        ),
    );
    assert_eq!(
        column(
            &conn,
            "MATCH (a:N)-[r:C]->(b:N) RETURN a.vkey + ' > ' + b.vkey + ' ' + CAST(r.views AS STRING)"
        ),
        ["a.py::f@1111 > b.py::g@3333 1", "a.py::f@2222 > b.py::g@3333 2"]
    );
}

/// Why this part rebuilds every graph once: a table's primary key cannot be changed where
/// it stands.
#[test]
fn a_tables_primary_key_cannot_be_changed_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    run(&conn, "CREATE NODE TABLE Old(id STRING, PRIMARY KEY(id))");
    assert!(conn
        .query("ALTER TABLE Old ADD vkey STRING PRIMARY KEY")
        .is_err());
    run(&conn, "ALTER TABLE Old ADD vkey STRING");
    run(
        &conn,
        "CREATE (:Old {id: 'a', vkey: 'k'}), (:Old {id: 'b', vkey: 'k'})",
    );
    assert_eq!(column(&conn, "MATCH (n:Old) RETURN n.vkey"), ["k", "k"]);
}
