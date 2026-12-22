//! What the worktree scope asks of the graph engine, pinned.
//!
//! Every row and edge of the code graph carries `views`, a bit per view that holds it, and
//! every statement keeps a row only when its view's bit is set. That design leans on five
//! things the engine does today. Each is a test here on a bare database, so that an engine
//! upgrade that changes one of them fails by name instead of as a leak or a failed load
//! somewhere far from the cause.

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
    rows(conn, cypher)
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect()
}

/// Two node tables' worth of schema without `views`: what a graph made before the scope
/// looks like.
fn old_schema(conn: &Connection<'_>) {
    run(conn, "CREATE NODE TABLE N(id STRING, PRIMARY KEY(id))");
    run(conn, "CREATE REL TABLE C(FROM N TO N)");
    run(conn, "CREATE REL TABLE D(FROM N TO N)");
}

#[test]
fn alter_adds_a_defaulted_column_to_node_and_rel_tables() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    old_schema(&conn);
    run(&conn, "CREATE (:N {id: 'a'}), (:N {id: 'b'})");
    run(
        &conn,
        "MATCH (a:N {id: 'a'}), (b:N {id: 'b'}) CREATE (a)-[:C]->(b)",
    );

    run(&conn, "ALTER TABLE N ADD views INT64 DEFAULT 1");
    run(&conn, "ALTER TABLE C ADD views INT64 DEFAULT 1");

    assert_eq!(
        column(&conn, "MATCH (n:N) RETURN n.views ORDER BY n.id"),
        ["1", "1"],
        "rows that existed before the column read its default"
    );
    assert_eq!(
        column(&conn, "MATCH (:N)-[r:C]->(:N) RETURN r.views"),
        ["1"],
        "edges that existed before the column read its default"
    );

    run(&conn, "CREATE (:N {id: 'c'})");
    assert_eq!(
        column(&conn, "MATCH (n:N {id: 'c'}) RETURN n.views"),
        ["1"],
        "a row created without naming the column takes the default"
    );
}

#[test]
fn bitwise_and_or_work_in_where_and_set() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    run(
        &conn,
        "CREATE NODE TABLE N(id STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    );
    run(
        &conn,
        "CREATE REL TABLE C(FROM N TO N, views INT64 DEFAULT 1)",
    );
    run(
        &conn,
        "CREATE (:N {id: 'one', views: 1}), (:N {id: 'two', views: 2}), (:N {id: 'both', views: 3})",
    );
    run(
        &conn,
        "MATCH (a:N {id: 'one'}), (b:N {id: 'both'}) CREATE (a)-[:C {views: 1}]->(b)",
    );
    run(
        &conn,
        "MATCH (a:N {id: 'two'}), (b:N {id: 'both'}) CREATE (a)-[:C {views: 2}]->(b)",
    );

    assert_eq!(
        column(
            &conn,
            "MATCH (n:N) WHERE (n.views & 2) <> 0 RETURN n.id ORDER BY n.id"
        ),
        ["both", "two"]
    );
    assert_eq!(
        column(
            &conn,
            "MATCH (a:N)-[r:C]->(:N) WHERE (r.views & 1) <> 0 RETURN a.id"
        ),
        ["one"]
    );
    assert_eq!(
        column(&conn, "MATCH (n:N {id: 'one'}) RETURN n.views | 2"),
        ["3"]
    );

    run(&conn, "MATCH (n:N {id: 'one'}) SET n.views = n.views | 2");
    run(
        &conn,
        "MATCH (:N {id: 'one'})-[r:C]->(:N) SET r.views = r.views | 2",
    );
    assert_eq!(
        column(&conn, "MATCH (n:N {id: 'one'}) RETURN n.views"),
        ["3"]
    );
    assert_eq!(
        column(&conn, "MATCH (:N {id: 'one'})-[r:C]->(:N) RETURN r.views"),
        ["3"]
    );

    run(&conn, "MATCH (n:N {id: 'both'}) SET n.views = n.views & 1");
    assert_eq!(
        column(&conn, "MATCH (n:N {id: 'both'}) RETURN n.views"),
        ["1"],
        "clearing a bit is an AND with the others"
    );
}

/// `a -> b -> c` exists for view 1. `a -> x -> c` exists only for view 2. A walk for view 1
/// must not reach anything through `x`, even though both of its ends are view 1's.
#[test]
fn a_variable_length_pattern_filters_every_hop() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    run(
        &conn,
        "CREATE NODE TABLE N(id STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    );
    run(
        &conn,
        "CREATE REL TABLE C(FROM N TO N, views INT64 DEFAULT 1)",
    );
    run(
        &conn,
        "CREATE REL TABLE D(FROM N TO N, views INT64 DEFAULT 1)",
    );
    run(
        &conn,
        "CREATE (:N {id: 'a', views: 3}), (:N {id: 'b', views: 1}), (:N {id: 'c', views: 3}), \
         (:N {id: 'x', views: 2}), (:N {id: 'far', views: 3})",
    );
    for (table, from, to, views) in [
        ("C", "a", "b", 1),
        ("D", "b", "c", 1),
        ("C", "a", "x", 2),
        ("C", "x", "far", 2),
    ] {
        run(
            &conn,
            &format!(
                "MATCH (f:N {{id: '{from}'}}), (t:N {{id: '{to}'}}) \
                 CREATE (f)-[:{table} {{views: {views}}}]->(t)"
            ),
        );
    }

    assert_eq!(
        column(
            &conn,
            "MATCH (s:N {id: 'a'})-[e:C|D* 1..3]->(t:N) RETURN DISTINCT t.id ORDER BY t.id"
        ),
        ["b", "c", "far", "x"],
        "unfiltered, the walk reaches everything"
    );
    assert_eq!(
        column(
            &conn,
            "MATCH (s:N {id: 'a'})-[e:C|D* 1..3]->(t:N) WHERE (t.views & 1) <> 0 \
             RETURN DISTINCT t.id ORDER BY t.id"
        ),
        ["b", "c", "far"],
        "a filter on the end alone lets a path through the other view's edges: `far` is \
         reached only through `x`"
    );
    assert_eq!(
        column(
            &conn,
            "MATCH (s:N {id: 'a'})-[e:C|D* 1..3 (r, n | WHERE (r.views & 1) <> 0)]->(t:N) \
             RETURN DISTINCT t.id ORDER BY t.id"
        ),
        ["b", "c"],
        "the per-hop filter follows only edges that hold the bit"
    );
    // The same filter after a bare `*`, with no range: the blast radius of a review
    // walks callers this way, backwards, and reads an engine error as "nobody calls it".
    assert_eq!(
        column(
            &conn,
            "MATCH (s:N {id: 'a'})-[e:C|D* (r, n | WHERE (r.views & 1) <> 0)]->(t:N) \
             RETURN DISTINCT t.id ORDER BY t.id"
        ),
        ["b", "c"],
        "the per-hop filter is accepted on an unbounded walk"
    );
    assert_eq!(
        column(
            &conn,
            "MATCH (s:N {id: 'c'})<-[e:C|D* (r, n | WHERE (r.views & 1) <> 0)]-(t:N) \
             RETURN DISTINCT t.id ORDER BY t.id"
        ),
        ["a", "b"],
        "and backwards"
    );
}

fn write_lines(path: &Path, lines: &[&str]) -> String {
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
    path.to_str().unwrap().replace('\\', "/")
}

#[test]
fn copy_without_a_column_list_fails_on_a_table_with_an_extra_column() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    old_schema(&conn);
    run(&conn, "ALTER TABLE N ADD views INT64 DEFAULT 1");
    run(&conn, "ALTER TABLE C ADD views INT64 DEFAULT 1");

    let nodes = write_lines(&dir.path().join("nodes.csv"), &["a", "b"]);
    let Err(err) = conn.query(&format!("COPY N FROM '{nodes}' (HEADER=false)")) else {
        panic!(
            "a load that names no columns must fail once the table has a column the file \
             lacks. If this now succeeds the engine fills defaults by itself, and the \
             column lists on every COPY are no longer needed for that"
        );
    };
    assert!(
        err.to_string().contains("expected 2 values per row"),
        "the failure should be the column count, got: {err}"
    );
    assert!(
        column(&conn, "MATCH (n:N) RETURN n.id").is_empty(),
        "a failed load leaves no rows"
    );

    run(&conn, "CREATE (:N {id: 'a'}), (:N {id: 'b'})");
    let rels = write_lines(&dir.path().join("rels.csv"), &["a,b"]);
    let Err(err) = conn.query(&format!("COPY C FROM '{rels}' (HEADER=false)")) else {
        panic!("the same holds for a rel table");
    };
    assert!(
        err.to_string().contains("values per row"),
        "the failure should be the column count, got: {err}"
    );
}

#[test]
fn copy_with_a_column_list_fills_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    old_schema(&conn);
    run(&conn, "ALTER TABLE N ADD views INT64 DEFAULT 1");
    run(&conn, "ALTER TABLE C ADD views INT64 DEFAULT 1");

    let nodes = write_lines(&dir.path().join("nodes.csv"), &["a", "b"]);
    run(&conn, &format!("COPY N (id) FROM '{nodes}' (HEADER=false)"));
    assert_eq!(
        rows(&conn, "MATCH (n:N) RETURN n.id, n.views ORDER BY n.id"),
        [["a", "1"], ["b", "1"]]
    );

    let with_views = write_lines(&dir.path().join("nodes2.csv"), &["c,2"]);
    run(
        &conn,
        &format!("COPY N (id, views) FROM '{with_views}' (HEADER=false)"),
    );
    assert_eq!(
        column(&conn, "MATCH (n:N {id: 'c'}) RETURN n.views"),
        ["2"],
        "a load that carries the column writes what the file says"
    );
}

/// A rel table's load takes its two ends first, then the properties the statement names, in
/// that order. An empty list means the file holds the ends alone.
#[test]
fn a_rel_load_names_its_properties_after_the_two_ends() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let conn = Connection::new(&db).unwrap();
    old_schema(&conn);
    run(&conn, "CREATE REL TABLE P(FROM N TO N, w STRING)");
    run(&conn, "ALTER TABLE C ADD views INT64 DEFAULT 1");
    run(&conn, "ALTER TABLE P ADD views INT64 DEFAULT 1");
    run(
        &conn,
        "CREATE (:N {id: 'a'}), (:N {id: 'b'}), (:N {id: 'c'})",
    );

    let ends = write_lines(&dir.path().join("ends.csv"), &["a,b"]);
    run(&conn, &format!("COPY C () FROM '{ends}' (HEADER=false)"));
    let with_views = write_lines(&dir.path().join("views.csv"), &["b,c,2"]);
    run(
        &conn,
        &format!("COPY C (views) FROM '{with_views}' (HEADER=false)"),
    );
    assert_eq!(
        rows(
            &conn,
            "MATCH (a:N)-[r:C]->(b:N) RETURN a.id, b.id, r.views ORDER BY a.id"
        ),
        [["a", "b", "1"], ["b", "c", "2"]]
    );

    let one = write_lines(&dir.path().join("one.csv"), &["a,b,x"]);
    run(&conn, &format!("COPY P (w) FROM '{one}' (HEADER=false)"));
    let both = write_lines(&dir.path().join("both.csv"), &["b,c,y,2"]);
    run(
        &conn,
        &format!("COPY P (w, views) FROM '{both}' (HEADER=false)"),
    );
    assert_eq!(
        rows(
            &conn,
            "MATCH (a:N)-[r:P]->(b:N) RETURN a.id, r.w, r.views ORDER BY a.id"
        ),
        [["a", "x", "1"], ["b", "y", "2"]]
    );
}
