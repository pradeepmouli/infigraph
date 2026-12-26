/// Symbol-to-symbol dependency and type relationships shared by graph readers.
pub const SYMBOL_EDGE_TABLES: &[&str] = &[
    "CALLS",
    "INHERITS",
    "IMPLEMENTS",
    "TESTED_BY",
    "READS",
    "WRITES",
    "REFERENCES",
];

/// The edge tables a change to a symbol reaches: whoever calls, reads, writes,
/// subclasses or implements it, and whoever names it as a type or a constant
/// (`REFERENCES`, written only by the SCIP import). Readers that answer "what
/// depends on this" take their relationship list from here, so a new table is
/// added once. Callers, callees and dead-code checks stay on `CALLS`.
pub const DEPENDENCY_EDGE_TABLES: &[&str] = &[
    "CALLS",
    "INHERITS",
    "IMPLEMENTS",
    "READS",
    "WRITES",
    "REFERENCES",
];

/// The names among `wanted` that this graph holds, node or edge tables alike, in
/// `wanted`'s order. `run` executes one read query and returns its rows. It
/// never errors for a missing name; it returns fewer names.
///
/// A table no writer has created yet (`REFERENCES` or `IMPLEMENTS` on a graph
/// built before they existed) has no edges, so leaving it out is exact. The
/// schema DDL runs only on a writer's open, so a read-only open never creates
/// it; the graph's own catalog answers instead, one read per call.
pub fn present_tables<'a>(
    wanted: &[&'a str],
    run: impl FnOnce(&str) -> anyhow::Result<Vec<Vec<String>>>,
) -> anyhow::Result<Vec<&'a str>> {
    // `show_tables` rows are (id, name, type, database name, comment).
    let catalog = run("CALL show_tables() RETURN *")?;
    Ok(wanted
        .iter()
        .copied()
        .filter(|table| {
            catalog
                .iter()
                .any(|row| row.get(1).map(String::as_str) == Some(*table))
        })
        .collect())
}

/// The names among `wanted` that this graph holds ([`present_tables`]), joined
/// as a Cypher relationship-type pattern (`A|B`) for `MATCH ()-[:A|B]-()`.
/// Errors when none of them is present, since an empty pattern matches nothing
/// useful and says nothing about why.
pub fn present_edge_tables(
    wanted: &[&str],
    run: impl FnOnce(&str) -> anyhow::Result<Vec<Vec<String>>>,
) -> anyhow::Result<String> {
    let present = present_tables(wanted, run)?;
    anyhow::ensure!(
        !present.is_empty(),
        "none of the edge tables {wanted:?} exists in this graph"
    );
    Ok(present.join("|"))
}

/// `DEPENDENCY_EDGE_TABLES` as the graph holds them. See [`present_edge_tables`].
pub fn dependency_rel_types(
    run: impl FnOnce(&str) -> anyhow::Result<Vec<Vec<String>>>,
) -> anyhow::Result<String> {
    present_edge_tables(DEPENDENCY_EDGE_TABLES, run)
}

pub const MIGRATIONS: &[&str] = &[
    "ALTER TABLE Symbol ADD parameters STRING DEFAULT ''",
    "ALTER TABLE Symbol ADD return_type STRING DEFAULT ''",
    "ALTER TABLE Symbol ADD category STRING DEFAULT 'impl'",
    "ALTER TABLE Symbol ADD scip_id STRING DEFAULT ''",
    "CREATE NODE TABLE IF NOT EXISTS Statement(id STRING, kind STRING, condition STRING, start_line INT32, end_line INT32, depth INT32, parent_symbol STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS HAS_STATEMENT(FROM Symbol TO Statement, views INT64 DEFAULT 1)",
    "CREATE NODE TABLE IF NOT EXISTS Concern(id STRING, kind STRING, detail STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS HAS_CONCERN(FROM Symbol TO Concern, views INT64 DEFAULT 1)",
    "CREATE NODE TABLE IF NOT EXISTS ConfigBinding(id STRING, kind STRING, key STRING, value STRING, `profile` STRING, source_file STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS HAS_CONFIG(FROM Symbol TO ConfigBinding, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS RESOLVES_TO(FROM Symbol TO Symbol, mechanism STRING, config_source STRING, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS TAINT_FLOW(FROM Symbol TO Symbol, source_kind STRING, sink_kind STRING, path STRING, views INT64 DEFAULT 1)",
    // AIF3X-331 #16: INJECTS_DEPENDENCY/REGISTERS_MIDDLEWARE start as
    // language-plugin custom edges (see python_pack's CustomEdgeDef) but
    // callers_of() now names them explicitly, so they must always exist — a
    // MATCH against an uncreated Kuzu rel table is a binder error, not an
    // empty result, so this can't be left to ensure_custom_edge_table's lazy
    // on-write creation. Named INJECTS_DEPENDENCY, not DEPENDS_ON, because
    // DEPENDS_ON already exists below as the unrelated Module->Dependency
    // package-manager-dependency table (a name collision on a Symbol->Symbol
    // table of the same name would clash with that existing table's schema).
    "CREATE REL TABLE IF NOT EXISTS INJECTS_DEPENDENCY(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS REGISTERS_MIDDLEWARE(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    // R3.3.4 (docs/DESIGN-hardening.md §3.3.4): split the single R3.3.3
    // `generation` counter into two, so SCIP-enrichment staleness relative
    // to AST-only watcher reindexes is a distinguishable, surfaceable gap
    // rather than folded into one number. Existing rows from the R3.3.3-only
    // schema (shipped one commit earlier on this branch) get these columns
    // via ALTER ADD; the old `generation` column is left as harmless,
    // unused deadweight rather than attempting a Kuzu column rename/drop.
    "ALTER TABLE GraphMeta ADD ast_generation INT64 DEFAULT 0",
    "ALTER TABLE GraphMeta ADD scip_generation INT64 DEFAULT 0",
    // R8.1 (#85): the schema version this database was last written by.
    // 0 = predates versioning. Stamped to SCHEMA_VERSION after every
    // successful open's DDL pass; a stored version NEWER than this
    // binary's is refused at open ("built by newer infigraph") before any
    // DDL runs.
    "ALTER TABLE GraphMeta ADD schema_version INT64 DEFAULT 0",
    // Which scheme the symbol ids were written under (graph::id_scheme). 0 =
    // predates it. Not a SCHEMA_VERSION bump: the tables are the same and an
    // older binary opens the graph as before.
    "ALTER TABLE GraphMeta ADD id_scheme INT64 DEFAULT 0",
    // A call whose receiver resolves to a real class/type name but that type
    // has no local Symbol (its source isn't indexed — a statically-linked
    // lib, a vendored dependency, an un-group-linked sibling repo) previously
    // vanished with zero trace at write time: not even counted as
    // "unresolved", since resolve_with_map's dangling-call bookkeeping only
    // tracks calls it *tried* to match against symbol_map, and a
    // receiver-qualified call with no symbol_map hit for target_name skips
    // straight past that path. ExternalRef is a lightweight node — never a
    // real Symbol, just a resolved qualifier+method string pair — so
    // `MATCH (a:Symbol)-[:EXTERNAL_CALL]->(e:ExternalRef) WHERE e.qualifier =
    // 'ITpsContext'` answers "what touches TPS" with zero cross-repo setup.
    // If the same repos later get group-linked and the real symbol becomes
    // resolvable, resolve_with_map's normal strategies take priority and this
    // fallback simply stops firing for that call site — the two coexist.
    "CREATE NODE TABLE IF NOT EXISTS ExternalRef(id STRING, qualifier STRING, method STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS EXTERNAL_CALL(FROM Symbol TO ExternalRef, views INT64 DEFAULT 1)",
    // Cross-repo namespace-qualified C++ linking (multi::namespace_link) needs
    // to distinguish its static-lib edges from the pre-existing HTTP/gRPC
    // CALLS_SERVICE edges (method/path/target_service columns above), and to
    // carry the matched namespace qualifier (e.g. "tps") for traceability.
    // CALLS_SERVICE is a fixed-column Kuzu rel table, not a dynamic-property
    // one, so both columns must be added via ALTER rather than assumed.
    "ALTER TABLE CALLS_SERVICE ADD protocol STRING DEFAULT ''",
    "ALTER TABLE CALLS_SERVICE ADD qualifier STRING DEFAULT ''",
    // The worktree scope (graph::scope): which views hold a row or an edge, a bit per
    // view. Every table gains the column except `GraphMeta`. A graph made before it gets
    // the column here, and every row it already holds reads 1, the only view such a graph
    // has. On a graph that already has it these fail and are ignored, like every `ALTER`
    // above. Edge tables that a language plugin created are not named here;
    // `add_views_where_missing` finds them in the catalog.
    "ALTER TABLE Statement ADD views INT64 DEFAULT 1",
    "ALTER TABLE HAS_STATEMENT ADD views INT64 DEFAULT 1",
    "ALTER TABLE Concern ADD views INT64 DEFAULT 1",
    "ALTER TABLE HAS_CONCERN ADD views INT64 DEFAULT 1",
    "ALTER TABLE ConfigBinding ADD views INT64 DEFAULT 1",
    "ALTER TABLE HAS_CONFIG ADD views INT64 DEFAULT 1",
    "ALTER TABLE RESOLVES_TO ADD views INT64 DEFAULT 1",
    "ALTER TABLE TAINT_FLOW ADD views INT64 DEFAULT 1",
    "ALTER TABLE INJECTS_DEPENDENCY ADD views INT64 DEFAULT 1",
    "ALTER TABLE REGISTERS_MIDDLEWARE ADD views INT64 DEFAULT 1",
    "ALTER TABLE ExternalRef ADD views INT64 DEFAULT 1",
    "ALTER TABLE EXTERNAL_CALL ADD views INT64 DEFAULT 1",
    "ALTER TABLE Symbol ADD views INT64 DEFAULT 1",
    "ALTER TABLE Module ADD views INT64 DEFAULT 1",
    "ALTER TABLE Cluster ADD views INT64 DEFAULT 1",
    "ALTER TABLE File ADD views INT64 DEFAULT 1",
    "ALTER TABLE Folder ADD views INT64 DEFAULT 1",
    "ALTER TABLE Dependency ADD views INT64 DEFAULT 1",
    "ALTER TABLE CALLS ADD views INT64 DEFAULT 1",
    "ALTER TABLE DEPENDS_ON ADD views INT64 DEFAULT 1",
    "ALTER TABLE IMPORTS ADD views INT64 DEFAULT 1",
    "ALTER TABLE CONTAINS ADD views INT64 DEFAULT 1",
    "ALTER TABLE INHERITS ADD views INT64 DEFAULT 1",
    "ALTER TABLE IMPLEMENTS ADD views INT64 DEFAULT 1",
    "ALTER TABLE TESTED_BY ADD views INT64 DEFAULT 1",
    "ALTER TABLE READS ADD views INT64 DEFAULT 1",
    "ALTER TABLE WRITES ADD views INT64 DEFAULT 1",
    "ALTER TABLE REFERENCES ADD views INT64 DEFAULT 1",
    "ALTER TABLE MEMBER_OF ADD views INT64 DEFAULT 1",
    "ALTER TABLE SIMILAR_TO ADD views INT64 DEFAULT 1",
    "ALTER TABLE BRIDGE_TO ADD views INT64 DEFAULT 1",
    "ALTER TABLE CONTAINS_FILE ADD views INT64 DEFAULT 1",
    "ALTER TABLE CONTAINS_FOLDER ADD views INT64 DEFAULT 1",
    "ALTER TABLE DEFINES ADD views INT64 DEFAULT 1",
    "ALTER TABLE CALLS_SERVICE ADD views INT64 DEFAULT 1",
    // Whether the file version was written to its end (`graph::complete`). False until
    // the write's last statement says otherwise, so a row from a writer that never says
    // it is written again and never trusted. The rows a graph held before the column
    // are counted as whole on the first open by a writer.
    "ALTER TABLE Module ADD complete BOOLEAN DEFAULT false",
];

/// The schema version THIS binary writes (R8.1, #85). Bump it whenever
/// `CREATE_SCHEMA`/`MIGRATIONS` change shape in a way an older binary
/// could misread; opening a database stamped with a NEWER version than
/// this refuses with a `Config`-style error instead of open-and-guess.
/// Older/unstamped databases are migrated forward by the unconditional
/// DDL pass exactly as before, then stamped.
///
/// 2: every table but `GraphMeta` carries `views`. A binary from before it names no
/// columns on some of its bulk loads, and such a load fails on a table that has a column
/// the file lacks (`tests/engine_scope_assumptions.rs`), so it must not write this graph.
///
/// 3: a graph built from nothing keys the rows of [`KEYED_NODE_TABLES`] by `vkey`, and
/// `id` is an ordinary column there (`graph::view_map`). A binary from before it creates
/// those rows without a key, which the engine refuses, so it must not write this graph.
///
/// 4: the graph has a `View` table, and each view's generation counters are on its row
/// there. A binary from before it counts on `GraphMeta`, so a write of its would move a
/// counter nothing reads any more, and it must not write this graph.
///
/// 5: `Module.complete` says a file version was written to its end, and an index trusts
/// only a version that says so. A binary from before it trusts every `Module` row, a
/// half-written one included, so it must not read which files this graph holds.
pub const SCHEMA_VERSION: i64 = 5;

/// The first [`SCHEMA_VERSION`] whose `Module` rows say whether they are whole. A graph
/// stamped below it has no such column until a writer opens it, and every version it
/// holds counts as whole.
pub const COMPLETE_SINCE_SCHEMA: i64 = 5;

/// The first [`SCHEMA_VERSION`] whose graphs count their generations on `View` rows. A
/// graph stamped below it counts on `GraphMeta` until a writer opens it.
pub const VIEW_TABLE_SINCE_SCHEMA: i64 = 4;

/// The first [`SCHEMA_VERSION`] whose tables all carry `views`. A graph stamped below it
/// has no such column until a writer opens it.
pub const VIEWS_SINCE_SCHEMA: i64 = 2;

/// The node tables whose primary key is `vkey` on a graph that has keys: the rows a file
/// version owns, keyed by the id and a form of the file's content hash, and the rows a
/// view computes, keyed by the view and the id. `Folder`, `GraphMeta` and the tables of
/// structured-data schemas keep `id`.
pub const KEYED_NODE_TABLES: &[&str] = &[
    "Symbol",
    "Module",
    "File",
    "Statement",
    "Cluster",
    "Dependency",
    "Concern",
    "ConfigBinding",
    "ExternalRef",
];

/// A statement of [`CREATE_SCHEMA`] or [`MIGRATIONS`] in the form this graph takes. The
/// lists spell every table keyed by `id`; where the graph has keys, the statement that
/// creates a table of [`KEYED_NODE_TABLES`] gains `vkey STRING` as its first column and
/// its primary key.
///
/// One list and a rewrite, not two lists: a graph an older build wrote keeps `id` as the
/// key of every table (a primary key cannot be changed where it stands), and a table it
/// lacks must be created to match the rest until the graph is rebuilt.
pub fn ddl_for(ddl: &str, keyed: bool) -> std::borrow::Cow<'_, str> {
    const CREATE: &str = "CREATE NODE TABLE IF NOT EXISTS ";
    if !keyed {
        return ddl.into();
    }
    let Some(rest) = ddl.trim_start().strip_prefix(CREATE) else {
        return ddl.into();
    };
    let Some((table, columns)) = rest.split_once('(') else {
        return ddl.into();
    };
    if !KEYED_NODE_TABLES.contains(&table.trim()) {
        return ddl.into();
    }
    format!(
        "{CREATE}{}(vkey STRING, {}",
        table.trim(),
        columns
            .trim_start()
            .replace("PRIMARY KEY(id)", "PRIMARY KEY(vkey)")
    )
    .into()
}

/// Whether the graph's `Symbol` table is keyed by `vkey`; `None` when there is no such
/// table yet (a graph being created). A graph that cannot be asked is an error: taken
/// for a new one, it would be given the wrong shape for good.
pub fn tables_have_keys(conn: &GatedConnection<'_>) -> anyhow::Result<Option<bool>> {
    keys_of_symbol_table(|q| {
        let rows = conn
            .query(q)
            .map_err(|e| anyhow::anyhow!("reading the graph's tables: {e}"))?;
        Ok(rows
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect())
    })
}

/// [`tables_have_keys`] over whatever runs a statement and returns its rows.
fn keys_of_symbol_table(
    run: impl Fn(&str) -> anyhow::Result<Vec<Vec<String>>>,
) -> anyhow::Result<Option<bool>> {
    let named = |rows: Vec<Vec<String>>| -> Vec<String> {
        rows.into_iter()
            .filter_map(|row| row.get(1).map(|name| name.trim_matches('"').to_string()))
            .collect()
    };
    // `show_tables` rows are (id, name, type, database name, comment).
    let tables = named(run("CALL show_tables() RETURN *")?);
    if !tables.iter().any(|name| name == "Symbol") {
        return Ok(None);
    }
    // `table_info` rows are (property id, name, type, default expression, ...).
    let columns = named(run("CALL table_info('Symbol') RETURN *")?);
    Ok(Some(columns.iter().any(|name| name == "vkey")))
}

/// Kuzu schema DDL for the infigraph graph.
pub const CREATE_SCHEMA: &[&str] = &[
    // Node tables
    "CREATE NODE TABLE IF NOT EXISTS Symbol(
        id STRING,
        name STRING,
        kind STRING,
        file STRING,
        start_line INT32,
        end_line INT32,
        signature_hash STRING,
        language STRING,
        visibility STRING,
        parent STRING,
        docstring STRING,
        complexity INT32,
        parameters STRING,
        return_type STRING,
        category STRING,
        scip_id STRING,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Module(
        id STRING,
        name STRING,
        file STRING,
        language STRING,
        content_hash STRING,
        summary STRING,
        views INT64 DEFAULT 1,
        complete BOOLEAN DEFAULT false,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Cluster(
        id STRING,
        name STRING,
        description STRING,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS File(
        id STRING,
        name STRING,
        path STRING,
        language STRING,
        symbol_count INT32,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Folder(
        id STRING,
        name STRING,
        path STRING,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Dependency(
        id STRING,
        name STRING,
        version STRING,
        ecosystem STRING,
        is_dev BOOLEAN,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Statement(
        id STRING,
        kind STRING,
        condition STRING,
        start_line INT32,
        end_line INT32,
        depth INT32,
        parent_symbol STRING,
        views INT64 DEFAULT 1,
        PRIMARY KEY(id)
    )",
    // Relationship tables
    "CREATE REL TABLE IF NOT EXISTS CALLS(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS DEPENDS_ON(FROM Module TO Dependency, is_dev BOOLEAN, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS IMPORTS(FROM Module TO Module, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS CONTAINS(FROM Module TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS INHERITS(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS IMPLEMENTS(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS TESTED_BY(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS READS(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS WRITES(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS REFERENCES(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS MEMBER_OF(FROM Symbol TO Cluster, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS SIMILAR_TO(FROM Symbol TO Symbol, score FLOAT, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS BRIDGE_TO(FROM Symbol TO Symbol, bridge_kind STRING, detail STRING, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS CONTAINS_FILE(FROM Folder TO File, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS CONTAINS_FOLDER(FROM Folder TO Folder, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS DEFINES(FROM File TO Symbol, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS CALLS_SERVICE(FROM Symbol TO Symbol, method STRING, path STRING, target_service STRING, protocol STRING DEFAULT '', qualifier STRING DEFAULT '', views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS HAS_STATEMENT(FROM Symbol TO Statement, views INT64 DEFAULT 1)",
    "CREATE NODE TABLE IF NOT EXISTS Concern(id STRING, kind STRING, detail STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS HAS_CONCERN(FROM Symbol TO Concern, views INT64 DEFAULT 1)",
    "CREATE NODE TABLE IF NOT EXISTS ConfigBinding(id STRING, kind STRING, key STRING, value STRING, `profile` STRING, source_file STRING, views INT64 DEFAULT 1, PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS HAS_CONFIG(FROM Symbol TO ConfigBinding, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS RESOLVES_TO(FROM Symbol TO Symbol, mechanism STRING, config_source STRING, views INT64 DEFAULT 1)",
    "CREATE REL TABLE IF NOT EXISTS TAINT_FLOW(FROM Symbol TO Symbol, source_kind STRING, sink_kind STRING, path STRING, views INT64 DEFAULT 1)",
    // R3.3.3/R3.3.4 (docs/DESIGN-hardening.md §3.3.3-4): a single-row table
    // holding two monotonically incremented generation counters.
    // `ast_generation` is bumped once per completed write to the graph
    // (every reindex, including watcher batches) -- sidecars (embeddings.bin
    // etc.) record the generation they were built from, so a sidecar from a
    // stale generation is detectable rather than silently served.
    // `scip_generation` is bumped only by an explicit SCIP-enrichment run,
    // which the watcher's AST-only incremental reindex never triggers on its
    // own -- comparing the two surfaces that drift (R3.3.4) instead of
    // leaving INHERITS edges and other compiler-verified data silently out
    // of sync with a live-watched codebase.
    "CREATE NODE TABLE IF NOT EXISTS GraphMeta(id STRING, ast_generation INT64, scip_generation INT64, schema_version INT64, PRIMARY KEY(id))",
    // The views this store holds: a worktree root registered with it, under a number
    // whose bit its rows carry in `views`. The table is the store's own, as `GraphMeta`
    // is, and has no `views` column. A view's generation counters are on its row, so a
    // write in one worktree does not move what another worktree's caches key by.
    "CREATE NODE TABLE IF NOT EXISTS View(number INT64, root STRING, ast_generation INT64, scip_generation INT64, PRIMARY KEY(number))",
];

use super::gated::GatedConnection;

pub fn ensure_custom_edge_table(conn: &GatedConnection<'_>, edge_name: &str) -> anyhow::Result<()> {
    let ddl = format!(
        "CREATE REL TABLE IF NOT EXISTS {}(FROM Symbol TO Symbol, views INT64 DEFAULT 1)",
        edge_name
    );
    match conn.query(&ddl) {
        Ok(_) => Ok(()),
        Err(e) => {
            let msg = format!("{e}");
            if msg.contains("already exists") {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "failed to create custom edge table '{}': {}",
                    edge_name,
                    e
                ))
            }
        }
    }
}

/// The node tables whose rows belong to a view. `GraphMeta` is the store's own.
pub const SCOPED_NODE_TABLES: &[&str] = &[
    "Symbol",
    "Module",
    "File",
    "Folder",
    "Statement",
    "Concern",
    "ConfigBinding",
    "Cluster",
    "Dependency",
    "ExternalRef",
];

/// Add `views` to every table of the code graph that lacks it: every edge table the
/// catalog holds (the ones language plugins and structured schemas made included, which
/// no fixed list names) and every table of [`SCOPED_NODE_TABLES`]. Returns how many it
/// altered.
///
/// Runs before the schema version is stamped, and its failure fails the open: a graph
/// stamped with this version has the column on every table a scoped statement names.
/// The fixed `ALTER`s in [`MIGRATIONS`] add it to the node tables first, but a failed
/// migration is ignored there (it cannot tell "already there" from "could not"), so this
/// pass is what makes the stamp true.
pub fn add_views_where_missing(conn: &GatedConnection<'_>) -> anyhow::Result<usize> {
    let read = |cypher: &str| -> anyhow::Result<Vec<Vec<String>>> {
        let result = conn
            .query(cypher)
            .map_err(|e| anyhow::anyhow!("{cypher}: {e}"))?;
        Ok(result
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect())
    };
    // `show_tables` rows are (id, name, type, database name, comment).
    let tables: Vec<String> = read("CALL show_tables() RETURN *")?
        .into_iter()
        .filter(|row| {
            row.get(2).map(String::as_str) == Some("REL")
                || row
                    .get(1)
                    .is_some_and(|name| SCOPED_NODE_TABLES.contains(&name.as_str()))
        })
        .filter_map(|row| row.into_iter().nth(1))
        .collect();
    let mut altered = 0;
    for table in tables {
        // `table_info` rows are (property id, name, type, default expression, ...).
        let has_views = read(&format!("CALL table_info('{table}') RETURN *"))?
            .iter()
            .any(|row| row.get(1).map(String::as_str) == Some("views"));
        if has_views {
            continue;
        }
        conn.query(&format!("ALTER TABLE {table} ADD views INT64 DEFAULT 1"))
            .map_err(|e| anyhow::anyhow!("failed to add views to table '{table}': {e}"))?;
        altered += 1;
    }
    Ok(altered)
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    fn tables(names: &[&str]) -> Vec<Vec<String>> {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| vec![i.to_string(), name.to_string(), "NODE".to_string()])
            .collect()
    }

    fn columns(names: &[&str]) -> Vec<Vec<String>> {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| vec![i.to_string(), name.to_string(), "STRING".to_string()])
            .collect()
    }

    #[test]
    fn a_graph_with_no_symbol_table_has_no_shape_yet() {
        let shape = keys_of_symbol_table(|q| match q {
            q if q.contains("show_tables") => Ok(tables(&["GraphMeta"])),
            other => panic!("asked for the columns of a table that is not there: {other}"),
        });
        assert_eq!(shape.unwrap(), None);
    }

    #[test]
    fn a_symbol_table_says_whether_it_is_keyed() {
        let shape = |cols: &'static [&'static str]| {
            keys_of_symbol_table(move |q| {
                Ok(if q.contains("show_tables") {
                    tables(&["Symbol", "Module"])
                } else {
                    columns(cols)
                })
            })
            .unwrap()
        };
        assert_eq!(shape(&["vkey", "id", "name"]), Some(true));
        assert_eq!(shape(&["id", "name"]), Some(false));
    }

    /// A graph that could not be asked is not a new graph. Read as one, a graph keyed by
    /// `id` would get a handle that names every row by a key it does not have, and an
    /// empty one would be stamped as having keys and never rebuilt.
    #[test]
    fn a_graph_that_cannot_be_asked_is_an_error_not_a_new_graph() {
        let no_catalog =
            keys_of_symbol_table(|_| Err(anyhow::anyhow!("the catalog could not be read")));
        assert!(no_catalog.is_err());

        let no_columns = keys_of_symbol_table(|q| {
            if q.contains("show_tables") {
                Ok(tables(&["Symbol"]))
            } else {
                Err(anyhow::anyhow!("the table could not be read"))
            }
        });
        assert!(no_columns.is_err());
    }
}
