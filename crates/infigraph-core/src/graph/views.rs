//! The views a store holds: the `View` table.
//!
//! A view is one worktree's picture of the graph. It has a number, whose bit its rows
//! carry in `views` ([`Scope`]); the root it was registered for; and its own generation
//! counters. The table is the store's own, as `GraphMeta` is: it has no `views` column and
//! no statement on it is scoped.
//!
//! A number is handed to one root at a time. Every caller that hands one out holds the
//! store's write lock, so two worktrees registering at once cannot both take the lowest
//! free number.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use super::gated::GatedConnection;
use super::schema::VIEW_TABLE_SINCE_SCHEMA;
use super::scope::{Scope, MAX_VIEWS};
use super::store::{GraphStore, WriteLock};
use super::store_util::escape;

/// The store's views by number, with the root each was registered for.
///
/// A view nothing registered a root for has the empty path: view 0 of a store that one
/// checkout opens directly, as every store was before views.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewRegistry {
    roots: BTreeMap<u8, PathBuf>,
    /// Whether the graph keys its rows by `vkey`, which a [`Scope`] has to know.
    keyed: bool,
}

impl ViewRegistry {
    /// The views as the graph has them now. A graph no writer of this schema has opened
    /// has no `View` table: it holds view 0, as it always did.
    pub fn load(conn: &GatedConnection<'_>) -> Result<Self> {
        let keyed = conn.store().has_keys();
        let rows = match conn.query("MATCH (v:View) RETURN v.number, v.root") {
            Ok(rows) => rows,
            Err(e) => {
                if stamped_before_the_table(conn) {
                    return Ok(ViewRegistry {
                        roots: BTreeMap::from([(0, PathBuf::new())]),
                        keyed,
                    });
                }
                return Err(anyhow!("failed to read the store's views: {e}"));
            }
        };
        let mut roots = BTreeMap::new();
        for row in rows {
            let number: u8 = row
                .first()
                .and_then(|v| v.to_string().parse().ok())
                .ok_or_else(|| anyhow!("a View row has no usable number"))?;
            let root = row.get(1).map(|v| v.to_string()).unwrap_or_default();
            roots.insert(number, PathBuf::from(root));
        }
        Ok(ViewRegistry { roots, keyed })
    }

    /// The scope of the view registered for `root`, under any spelling of it.
    pub fn scope_of(&self, root: &Path) -> Option<Scope> {
        let root = canonical(root);
        let number = self
            .roots
            .iter()
            .find(|(_, held)| **held == root)
            .map(|(number, _)| *number)?;
        self.scope(number)
    }

    fn scope(&self, number: u8) -> Option<Scope> {
        Scope::of_view(number)
            .ok()
            .map(|scope| scope.with_keys(self.keyed))
    }

    /// Every view, by number.
    pub fn roots(&self) -> Vec<(u8, PathBuf)> {
        self.roots
            .iter()
            .map(|(number, root)| (*number, root.clone()))
            .collect()
    }

    /// How many views the store holds.
    pub fn len(&self) -> usize {
        self.roots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    fn lowest_free(&self) -> Option<u8> {
        (0..MAX_VIEWS).find(|number| !self.roots.contains_key(number))
    }
}

impl GraphStore {
    /// The view of `root`, registering it when it has none.
    ///
    /// A store whose only view has no root yet gives that view the root: the first
    /// worktree to register keeps the rows the store already holds. Any other root takes
    /// the lowest free number, with nothing counted and no rows.
    pub fn register_view(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        root: &Path,
    ) -> Result<Scope> {
        let registry = ViewRegistry::load(conn)?;
        if let Some(scope) = registry.scope_of(root) {
            return Ok(scope);
        }
        let root = canonical(root);
        let literal = escape(&root.to_string_lossy());
        let sole_without_root = registry.len() == 1
            && registry
                .roots
                .get(&0)
                .is_some_and(|held| held.as_os_str().is_empty());
        let number = if sole_without_root {
            conn.query(&format!(
                "MATCH (v:View {{number: 0}}) SET v.root = '{literal}'"
            ))
            .map_err(|e| anyhow!("failed to give view 0 its root: {e}"))?;
            0
        } else {
            let number = registry.lowest_free().ok_or_else(|| {
                anyhow!(
                    "no view is free for {}: one graph holds at most {MAX_VIEWS} views, and \
                     this one holds {}. Remove a worktree that is gone \
                     (`infigraph worktree clean`) and try again",
                    root.display(),
                    registry.len()
                )
            })?;
            conn.query(&format!(
                "CREATE (:View {{number: {number}, root: '{literal}', \
                 ast_generation: 0, scip_generation: 0}})"
            ))
            .map_err(|e| anyhow!("failed to register view {number}: {e}"))?;
            number
        };
        registry
            .scope(number)
            .ok_or_else(|| anyhow!("view {number} is out of range"))
    }

    /// Drops view `number`'s row: its root and its counters. The rows that carry its bit
    /// are not touched; [`GraphStore::clear_view`] is what removes them, first.
    pub fn forget_view(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        number: u8,
    ) -> Result<()> {
        conn.query(&format!("MATCH (v:View {{number: {number}}}) DELETE v"))
            .map_err(|e| anyhow!("failed to forget view {number}: {e}"))?;
        Ok(())
    }
}

/// The store's first view, made for a graph that has none: a new graph, or one from
/// before the table. The latter's view takes the counters the graph kept on `GraphMeta`,
/// so it goes on counting from where it was. A graph that has any view is left as it is:
/// one that gave view 0 up must not grow it back.
pub(super) fn ensure_first_view(conn: &GatedConnection<'_>) -> Result<()> {
    let any = conn
        .query("MATCH (v:View) RETURN count(*)")
        .map_err(|e| anyhow!("failed to count the store's views: {e}"))?
        .next()
        .and_then(|row| row.first().map(|v| v.to_string()))
        .is_some_and(|count| count != "0");
    if any {
        return Ok(());
    }
    let (ast, scip) = if stamped_before_the_table(conn) {
        (
            graph_meta_number(conn, "ast_generation").unwrap_or(0),
            graph_meta_number(conn, "scip_generation").unwrap_or(0),
        )
    } else {
        (0, 0)
    };
    conn.query(&format!(
        "CREATE (:View {{number: 0, root: '', ast_generation: {ast}, scip_generation: {scip}}})"
    ))
    .map_err(|e| anyhow!("failed to create the row of view 0: {e}"))?;
    Ok(())
}

/// Whether the graph's stamp is from a schema that had no `View` table. A graph with no
/// stamp at all is a new one, and was not.
fn stamped_before_the_table(conn: &GatedConnection<'_>) -> bool {
    graph_meta_number(conn, "schema_version").is_some_and(|v| v < VIEW_TABLE_SINCE_SCHEMA)
}

fn graph_meta_number(conn: &GatedConnection<'_>, field: &'static str) -> Option<i64> {
    conn.query(&format!(
        "MATCH (g:GraphMeta {{id: 'singleton'}}) RETURN g.{field}"
    ))
    .ok()?
    .next()?
    .first()?
    .to_string()
    .parse()
    .ok()
}

/// The form a root is stored and compared in. A root that is gone still resolves, through
/// its deepest ancestor that exists, so a removed worktree is found under the path it had.
fn canonical(root: &Path) -> PathBuf {
    crate::project::canonicalize_lenient(root)
}

/// The tables that carry `views`, as the engine's catalog has them now: the ones a
/// language plugin or a structured schema added are in it, which no fixed list names.
struct Catalog {
    nodes: Vec<NodeTable>,
    rels: Vec<RelTable>,
}

struct NodeTable {
    name: String,
    /// Every column but `views` and `vkey`.
    columns: Vec<String>,
    /// Whether rows are keyed by `vkey`: such a table can hold a view's own rows.
    keyed: bool,
}

struct RelTable {
    name: String,
    /// Every property but `views`.
    properties: Vec<String>,
    from: String,
    to: String,
}

impl Catalog {
    fn read(conn: &GatedConnection<'_>) -> Result<Self> {
        let mut nodes = Vec::new();
        let mut rels = Vec::new();
        // `show_tables` rows are (id, name, type, database name, comment).
        for row in strings(conn, "CALL show_tables() RETURN *")? {
            let (Some(name), Some(kind)) = (row.get(1).cloned(), row.get(2).cloned()) else {
                continue;
            };
            // `table_info` rows are (property id, name, type, default expression, ...).
            let mut columns: Vec<String> =
                strings(conn, &format!("CALL table_info('{name}') RETURN *"))?
                    .into_iter()
                    .filter_map(|r| r.get(1).cloned())
                    .collect();
            if !columns.iter().any(|c| c == "views") {
                continue;
            }
            let keyed = columns.iter().any(|c| c == "vkey");
            columns.retain(|c| c != "views" && c != "vkey");
            if kind == "NODE" {
                nodes.push(NodeTable {
                    name,
                    columns,
                    keyed,
                });
            } else {
                // `show_connection` rows start (source table, destination table, ...).
                for end in strings(conn, &format!("CALL show_connection('{name}') RETURN *"))? {
                    let (Some(from), Some(to)) = (end.first().cloned(), end.get(1).cloned()) else {
                        continue;
                    };
                    rels.push(RelTable {
                        name: name.clone(),
                        properties: columns.clone(),
                        from,
                        to,
                    });
                }
            }
        }
        Ok(Catalog { nodes, rels })
    }

    fn keyed(&self, table: &str) -> bool {
        self.nodes.iter().any(|n| n.name == table && n.keyed)
    }

    /// Whether `table` carries `views`. An edge can end on a table that does not (a
    /// structured schema's rows belong to no view), and such an end is in every view.
    fn scoped(&self, table: &str) -> bool {
        self.nodes.iter().any(|n| n.name == table)
    }
}

fn strings(conn: &GatedConnection<'_>, cypher: &str) -> Result<Vec<Vec<String>>> {
    Ok(conn
        .query(cypher)
        .map_err(|e| anyhow!("{cypher}: {e}"))?
        .map(|row| row.iter().map(|v| v.to_string()).collect())
        .collect())
}

fn run(conn: &GatedConnection<'_>, cypher: &str) -> Result<()> {
    conn.query(cypher).map_err(|e| anyhow!("{cypher}: {e}"))?;
    Ok(())
}

fn count(conn: &GatedConnection<'_>, cypher: &str) -> Result<u64> {
    strings(conn, cypher)?
        .first()
        .and_then(|row| row.first())
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| anyhow!("{cypher}: no count came back"))
}

// Column names go in backticks wherever a statement spells one from the catalog: a
// column may be called what the parser reads as a keyword (`profile` is one).

/// `x` is a row view number `view` computed for itself: its key names the view, where a
/// file version's row is keyed by the file's content (`view_map`).
fn own(x: &str, view: u8) -> String {
    format!("{x}.vkey = concat('v{view}:', {x}.id)")
}

impl GraphStore {
    /// Makes `to` a copy of `from`: every row and edge `from` holds gains `to`'s bit,
    /// nodes first, and the rows `from` computed for itself are written again under
    /// `to`'s key with the edges that touch them. `to` takes `from`'s generations, so
    /// what was derived from `from` at those generations describes `to` as well.
    ///
    /// `to` must hold nothing. Returns how many nodes it holds afterwards. The statements
    /// commit one table at a time: a copy that fails half way leaves `to` holding part of
    /// `from`, and [`Self::clear_view`] is what makes it empty again.
    pub fn copy_view(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        from: Scope,
        to: Scope,
    ) -> Result<u64> {
        let (f, t) = (from.view_number(), to.view_number());
        anyhow::ensure!(f != t, "view {f} cannot be made a copy of itself");
        anyhow::ensure!(
            self.has_keys(),
            "this graph keys its rows by id, so it can hold one view only; \
             rebuild it (`infigraph index --full`) before another worktree shares it"
        );
        let (from_bit, to_bit) = (from.bit(), to.bit());
        let catalog = Catalog::read(conn)?;
        for table in &catalog.nodes {
            let held = count(
                conn,
                &format!(
                    "MATCH (n:{}) WHERE (n.views & {to_bit}) <> 0 RETURN count(n)",
                    table.name
                ),
            )?;
            anyhow::ensure!(
                held == 0,
                "view {t} already holds {held} rows of {}: clear it before copying into it",
                table.name
            );
        }

        for table in &catalog.nodes {
            let name = &table.name;
            let shared = if table.keyed {
                format!(" AND NOT {}", own("n", f))
            } else {
                String::new()
            };
            run(
                conn,
                &format!(
                    "MATCH (n:{name}) WHERE (n.views & {from_bit}) <> 0{shared} \
                     SET n.views = n.views | {to_bit}"
                ),
            )?;
            if table.keyed {
                let cells: String = table
                    .columns
                    .iter()
                    .map(|c| format!("`{c}`: n.`{c}`, "))
                    .collect();
                run(
                    conn,
                    &format!(
                        "MATCH (n:{name}) WHERE (n.views & {from_bit}) <> 0 AND {} \
                         CREATE (:{name} {{vkey: concat('v{t}:', n.id), {cells}views: {to_bit}}})",
                        own("n", f)
                    ),
                )?;
            }
        }

        for rel in &catalog.rels {
            let name = &rel.name;
            let (a_keyed, b_keyed) = (catalog.keyed(&rel.from), catalog.keyed(&rel.to));
            let pattern = format!("(a:{})-[r:{name}]->(b:{})", rel.from, rel.to);
            let held = format!("(r.views & {from_bit}) <> 0");
            let cells: String = rel
                .properties
                .iter()
                .map(|p| format!("`{p}`: r.`{p}`, "))
                .collect();
            // An end that is a view's own row has a copy under the new view's key, and
            // the new view's edge joins the copy. Four cases by which ends are such rows;
            // a table that cannot hold one has only the cases where its end is not.
            for (a_own, b_own) in [(false, false), (true, false), (false, true), (true, true)] {
                if (a_own && !a_keyed) || (b_own && !b_keyed) {
                    continue;
                }
                let mut wheres = vec![held.clone()];
                if a_keyed {
                    wheres.push(format!(
                        "{}({})",
                        if a_own { "" } else { "NOT " },
                        own("a", f)
                    ));
                }
                if b_keyed {
                    wheres.push(format!(
                        "{}({})",
                        if b_own { "" } else { "NOT " },
                        own("b", f)
                    ));
                }
                let wheres = wheres.join(" AND ");
                if !a_own && !b_own {
                    run(
                        conn,
                        &format!("MATCH {pattern} WHERE {wheres} SET r.views = r.views | {to_bit}"),
                    )?;
                    continue;
                }
                let (a_new, a_match) = if a_own {
                    (
                        "a2",
                        format!(
                            " MATCH (a2:{}) WHERE a2.vkey = concat('v{t}:', a.id) \
                             AND a2.views = {to_bit}",
                            rel.from
                        ),
                    )
                } else {
                    ("a", String::new())
                };
                let (b_new, b_match) = if b_own {
                    (
                        "b2",
                        format!(
                            " MATCH (b2:{}) WHERE b2.vkey = concat('v{t}:', b.id) \
                             AND b2.views = {to_bit}",
                            rel.to
                        ),
                    )
                } else {
                    ("b", String::new())
                };
                run(
                    conn,
                    &format!(
                        "MATCH {pattern} WHERE {wheres}{a_match}{b_match} \
                         CREATE ({a_new})-[:{name} {{{cells}views: {to_bit}}}]->({b_new})"
                    ),
                )?;
            }
        }

        run(
            conn,
            &format!(
                "MATCH (f:View {{number: {f}}}) MERGE (t:View {{number: {t}}}) \
                 ON CREATE SET t.root = '', t.ast_generation = f.ast_generation, \
                     t.scip_generation = f.scip_generation \
                 ON MATCH SET t.ast_generation = f.ast_generation, \
                     t.scip_generation = f.scip_generation"
            ),
        )?;
        // The new view's keys are its `Module` rows', which it has only now.
        self.forget_key_maps();

        let mut nodes = 0;
        for table in &catalog.nodes {
            nodes += count(
                conn,
                &format!(
                    "MATCH (n:{}) WHERE (n.views & {to_bit}) <> 0 RETURN count(n)",
                    table.name
                ),
            )?;
        }
        Ok(nodes)
    }

    /// Takes `view`'s bit off every edge and then every row, and deletes what no view
    /// holds any more: the view's own rows among them, which only it ever held. The
    /// view's row in `View` stays, with a new generation, since what it holds changed.
    ///
    /// Returns how many rows and edges carried the bit. Clearing again is harmless, and
    /// finishes a clear that failed half way.
    pub fn clear_view(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        view: Scope,
    ) -> Result<u64> {
        let bit = view.bit();
        let catalog = Catalog::read(conn)?;
        let mut touched = 0;
        for rel in &catalog.rels {
            let pattern = format!("(a:{})-[r:{}]->(b:{})", rel.from, rel.name, rel.to);
            let held = format!("MATCH {pattern} WHERE (r.views & {bit}) <> 0");
            let n = count(conn, &format!("{held} RETURN count(r)"))?;
            if n == 0 {
                continue;
            }
            touched += n;
            run(conn, &format!("{held} SET r.views = r.views - {bit}"))?;
            run(conn, &format!("MATCH {pattern} WHERE r.views = 0 DELETE r"))?;
        }
        for table in &catalog.nodes {
            let name = &table.name;
            let held = format!("MATCH (n:{name}) WHERE (n.views & {bit}) <> 0");
            let n = count(conn, &format!("{held} RETURN count(n)"))?;
            if n == 0 {
                continue;
            }
            touched += n;
            run(conn, &format!("{held} SET n.views = n.views - {bit}"))?;
            run(
                conn,
                &format!("MATCH (n:{name}) WHERE n.views = 0 DETACH DELETE n"),
            )?;
        }
        let number = view.view_number();
        run(
            conn,
            &format!(
                "MATCH (v:View {{number: {number}}}) SET v.ast_generation = v.ast_generation + 1"
            ),
        )?;
        self.forget_key_maps();
        Ok(touched)
    }

    /// What is wrong with `view`, as sentences; empty when nothing is.
    ///
    /// Two things every write has to keep true. An edge a view holds joins two rows the
    /// view holds: an end that is not in the view is a row the view's reads never
    /// return, so the edge points nowhere. And a view holds one row per id: two versions
    /// of a file in one view answer every lookup twice.
    pub fn check_view_invariants(
        &self,
        conn: &GatedConnection<'_>,
        view: Scope,
    ) -> Result<Vec<String>> {
        let bit = view.bit();
        let number = view.view_number();
        let catalog = Catalog::read(conn)?;
        let mut found = Vec::new();
        for rel in &catalog.rels {
            let mut outside = Vec::new();
            if catalog.scoped(&rel.from) {
                outside.push(format!("(a.views & {bit}) = 0"));
            }
            if catalog.scoped(&rel.to) {
                outside.push(format!("(b.views & {bit}) = 0"));
            }
            if outside.is_empty() {
                continue;
            }
            let n = count(
                conn,
                &format!(
                    "MATCH (a:{})-[r:{}]->(b:{}) WHERE (r.views & {bit}) <> 0 AND ({}) \
                     RETURN count(r)",
                    rel.from,
                    rel.name,
                    rel.to,
                    outside.join(" OR ")
                ),
            )?;
            if n > 0 {
                found.push(format!(
                    "{n} {} edges from {} to {} are in view {number} with an end that is not",
                    rel.name, rel.from, rel.to
                ));
            }
        }
        for table in catalog.nodes.iter().filter(|table| table.keyed) {
            let twice = strings(
                conn,
                &format!(
                    "MATCH (n:{}) WHERE (n.views & {bit}) <> 0 \
                     WITH n.id AS id, count(*) AS versions WHERE versions > 1 \
                     RETURN id ORDER BY id LIMIT 3",
                    table.name
                ),
            )?;
            if !twice.is_empty() {
                let ids: Vec<&str> = twice
                    .iter()
                    .filter_map(|row| row.first().map(String::as_str))
                    .collect();
                found.push(format!(
                    "view {number} holds more than one {} row for an id, such as {}",
                    table.name,
                    ids.join(", ")
                ));
            }
        }
        Ok(found)
    }
}
