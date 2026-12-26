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
use super::schema::{SCOPED_NODE_TABLES, VIEW_TABLE_SINCE_SCHEMA};
use super::scope::{Scope, MAX_VIEWS};
use super::store::{GraphStore, WriteLock};
use super::store_util::{escape, has_control_whitespace};

/// A store that holds more than one view, met by a caller that names none.
///
/// Such a caller reads and writes as "the store's view", and a store worktrees share has
/// no such thing. A rule, not a fault of the file: found anywhere in an error's chain by
/// [`is_several_views`], so no caller answers it with a retry or a recovery.
#[derive(Debug)]
pub struct SeveralViews {
    pub graph: String,
    pub views: usize,
}

impl std::fmt::Display for SeveralViews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} holds {} worktree views, so one checkout cannot open it by itself. Its \
             worktrees read and write it through the daemon, which is the default backend: \
             unset {}, or set it to `daemon`",
            self.graph,
            self.views,
            crate::BACKEND_ENV
        )
    }
}

impl std::error::Error for SeveralViews {}

/// A root whose view could not be read or registered on a store that is open: the lock
/// its registration takes was busy, or the list of views did not come back. It reads as
/// a refusal ([`is_view_refusal`]), not as a failed open: the file opened, and whoever
/// opens a graph must not take this for a file to set aside.
pub(super) fn view_unsettled(root: &Path, cause: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(ViewRefused(format!(
        "the view of {} in the graph its repository's worktrees share could not be settled \
         just now: {cause:#}",
        root.display()
    )))
}

/// Whether `err` is, or wraps, a [`SeveralViews`].
pub fn is_several_views(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<SeveralViews>().is_some())
}

/// The store's views by number, with the root each was registered for.
///
/// A view nothing registered a root for has the empty path: view 0 of a store that one
/// checkout opens directly, as every store was before views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewRegistry {
    roots: BTreeMap<u8, PathBuf>,
    /// View 0's scope as the store gives it: on a graph an older build wrote it tests no
    /// `views` column or finds rows by `id`, which only the store knows.
    sole: Scope,
}

impl ViewRegistry {
    /// The views as the graph has them now. A graph no writer of this schema has opened
    /// has no `View` table: it holds view 0, as it always did.
    pub fn load(conn: &GatedConnection<'_>) -> Result<Self> {
        let sole = conn.store().sole_scope();
        let rows = match conn.query("MATCH (v:View) RETURN v.number, v.root") {
            Ok(rows) => rows,
            Err(e) => {
                if counts_on_graph_meta(conn) {
                    return Ok(ViewRegistry {
                        roots: BTreeMap::from([(0, PathBuf::new())]),
                        sole,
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
        Ok(ViewRegistry { roots, sole })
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
        if number == 0 {
            return Some(self.sole);
        }
        Scope::of_view(number)
            .ok()
            .map(|scope| scope.with_keys(self.sole.keyed()))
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

/// A root the store holds no view for: nothing has indexed it into this graph.
#[derive(Debug)]
pub struct NoView {
    pub root: PathBuf,
    pub graph: String,
}

impl std::fmt::Display for NoView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} has no index yet: the graph its repository's worktrees share ({}) holds no \
             view of it. Run `infigraph index` there",
            self.root.display(),
            self.graph
        )
    }
}

impl std::error::Error for NoView {}

/// A root the store will not register as a view: no number is free, or its path is one
/// the store could not find again. A rule, not a fault of the file.
#[derive(Debug)]
pub struct ViewRefused(String);

impl std::fmt::Display for ViewRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ViewRefused {}

/// Whether `err` says a root has no view in a whole, readable store and gets none
/// from this open: [`NoView`] for a reader, [`ViewRefused`] for a writer. Nothing is
/// wrong with the file, so nothing retries, recovers or sets it aside.
pub fn is_view_refusal(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.is::<NoView>() || cause.is::<ViewRefused>())
}

impl GraphStore {
    /// The view of `root` in a store worktrees share, for a reader: a root nothing
    /// registered has no view, and reading does not make one ([`NoView`]).
    pub fn view_of(&self, root: &Path) -> Result<Scope> {
        let conn = self.connection()?;
        ViewRegistry::load(&conn)?.scope_of(root).ok_or_else(|| {
            anyhow::Error::new(NoView {
                root: root.to_path_buf(),
                graph: self.db_path().display().to_string(),
            })
        })
    }

    /// The view of `root` in a store worktrees share, for a writer: registered on its
    /// first use ([`GraphStore::register_view`]).
    pub fn view_for(&self, root: &Path) -> Result<Scope> {
        {
            let conn = self.connection()?;
            if let Some(scope) = ViewRegistry::load(&conn)?.scope_of(root) {
                return Ok(scope);
            }
        }
        let lock = self.write_lock()?;
        let conn = self.connection()?;
        self.register_view(&conn, &lock, root)
    }
}

impl GraphStore {
    /// The scope `root` reads this store in: its one view if it has one, and the view
    /// registered for `root` if worktrees share it.
    pub fn reader_scope(&self, root: &Path) -> Result<Scope> {
        match self.only_view() {
            Err(e) if e.is::<SeveralViews>() => self.view_of(root),
            only => only,
        }
    }

    /// The scope of the store's one view, whatever its number: what a caller that names
    /// no view reads and writes as. A store that holds several has no such view, and the
    /// answer is [`SeveralViews`].
    pub fn only_view(&self) -> Result<Scope> {
        let conn = self.connection()?;
        let registry = ViewRegistry::load(&conn)?;
        let mut numbers = registry.roots.keys();
        match (numbers.next(), numbers.next()) {
            (None, _) => Ok(self.sole_scope()),
            (Some(number), None) => registry
                .scope(*number)
                .ok_or_else(|| anyhow!("view {number} is out of range")),
            (Some(_), Some(_)) => Err(anyhow::Error::new(SeveralViews {
                graph: self.db_path().display().to_string(),
                views: registry.len(),
            })),
        }
    }

    /// The view of `root`, registering it when it has none.
    ///
    /// A store whose only view has no root yet gives that view the root: the first
    /// worktree to register keeps the rows the store already holds, so whoever moves a
    /// checkout's graph to a place worktrees share registers that checkout first. Any
    /// other root takes the lowest free number, with nothing counted and no rows.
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
        // The table holds text, and a root is found again by comparing it with that text.
        let text = root
            .to_str()
            .filter(|text| !has_control_whitespace(text))
            .ok_or_else(|| {
                anyhow::Error::new(ViewRefused(format!(
                    "{root:?} cannot be registered as a worktree: its path holds a tab, a \
                     line break or bytes that are not UTF-8, and the store could not find it \
                     again under that path"
                )))
            })?;
        let literal = escape(text);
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
                anyhow::Error::new(ViewRefused(format!(
                    "no view is free for {}: one graph holds at most {MAX_VIEWS} views, and \
                     this one holds {}. Remove a worktree that is gone \
                     (`infigraph worktree clean`) and try again",
                    root.display(),
                    registry.len()
                )))
            })?;
            conn.query(&format!(
                "CREATE (:View {{number: {number}, root: '{literal}', \
                 ast_generation: 0, scip_generation: 0}})"
            ))
            .map_err(|e| anyhow!("failed to register view {number}: {e}"))?;
            number
        };
        self.views_changed();
        registry
            .scope(number)
            .ok_or_else(|| anyhow!("view {number} is out of range"))
    }

    /// Drops view `number`'s row: its root and its counters, which frees the number for
    /// the next root. Refused while a row or an edge still carries the view's bit, since
    /// they would become that root's: [`GraphStore::clear_view`] removes them first.
    pub fn forget_view(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        number: u8,
    ) -> Result<()> {
        let bit = Scope::of_view(number)?.bit();
        let catalog = Catalog::read(conn)?;
        for table in &catalog.nodes {
            let held = count(
                conn,
                &format!(
                    "MATCH (n:{}) WHERE (n.views & {bit}) <> 0 RETURN count(n)",
                    table.name
                ),
            )?;
            anyhow::ensure!(
                held == 0,
                "view {number} still holds {held} rows of {}: clear it before forgetting it",
                table.name
            );
        }
        for rel in &catalog.rels {
            let held = count(
                conn,
                &format!(
                    "MATCH (a:{})-[r:{}]->(b:{}) WHERE (r.views & {bit}) <> 0 RETURN count(r)",
                    rel.from, rel.name, rel.to
                ),
            )?;
            anyhow::ensure!(
                held == 0,
                "view {number} still holds {held} {} edges: clear it before forgetting it",
                rel.name
            );
        }
        conn.query(&format!("MATCH (v:View {{number: {number}}}) DELETE v"))
            .map_err(|e| anyhow!("failed to forget view {number}: {e}"))?;
        self.views_changed();
        Ok(())
    }
}

/// The store's first view, made for a graph that has none: a new graph, or one from
/// before the table. A graph of this schema that has any view is left as it is: one that
/// gave view 0 up must not grow it back.
///
/// A graph stamped before the table counts on `GraphMeta`, and view 0 takes what it has
/// reached. That holds when the row is already there too: an open that made the row and
/// died before the stamp left a graph the older build opens and goes on counting in, and
/// a counter that went back to the row's value would name generations already used.
pub(super) fn ensure_first_view(conn: &GatedConnection<'_>) -> Result<()> {
    if !counts_on_graph_meta(conn) {
        let any = count(conn, "MATCH (v:View) RETURN count(*)")? > 0;
        if !any {
            run(
                conn,
                "CREATE (:View {number: 0, root: '', ast_generation: 0, scip_generation: 0})",
            )?;
        }
        return Ok(());
    }
    let ast = graph_meta_number(conn, "ast_generation").unwrap_or(0);
    let scip = graph_meta_number(conn, "scip_generation").unwrap_or(0);
    match view_counters(conn, 0)? {
        None => run(
            conn,
            &format!(
                "CREATE (:View {{number: 0, root: '', ast_generation: {ast}, \
                 scip_generation: {scip}}})"
            ),
        ),
        Some((held, _)) if held < ast => run(
            conn,
            &format!(
                "MATCH (v:View {{number: 0}}) \
                 SET v.ast_generation = {ast}, v.scip_generation = {scip}"
            ),
        ),
        Some(_) => Ok(()),
    }
}

/// A view's `(ast_generation, scip_generation)`, or `None` for a view with no row.
fn view_counters(conn: &GatedConnection<'_>, number: u8) -> Result<Option<(i64, i64)>> {
    let rows = strings(
        conn,
        &format!("MATCH (v:View {{number: {number}}}) RETURN v.ast_generation, v.scip_generation"),
    )?;
    Ok(rows.first().map(|row| {
        let cell = |i: usize| row.get(i).and_then(|v| v.parse().ok()).unwrap_or(0);
        (cell(0), cell(1))
    }))
}

/// Whether the graph counts its generations on `GraphMeta`: its stamp is from a schema
/// that had no `View` table, or it has no stamp at all (a new graph, whose `GraphMeta`
/// has nothing to give, or one from before the stamp).
pub(super) fn counts_on_graph_meta(conn: &GatedConnection<'_>) -> bool {
    graph_meta_number(conn, "schema_version").is_none_or(|v| v < VIEW_TABLE_SINCE_SCHEMA)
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

/// The tables whose rows belong to views, as the engine's catalog has them now: the node
/// tables of [`SCOPED_NODE_TABLES`], and every edge table that carries `views`, the ones
/// a language plugin or a structured schema added included, which no fixed list names.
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
                // Only the tables the scope knows. A structured schema's table can have
                // a column of this name too, and there it is the user's number.
                if !SCOPED_NODE_TABLES.contains(&name.as_str()) {
                    continue;
                }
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
    /// `to`'s key with the edges that touch them. A `to` with no past takes `from`'s
    /// generations, so what was derived from `from` at those generations describes `to`
    /// as well; one that has counted past them moves on by one.
    ///
    /// `to` must hold nothing, and `from` must be one of the store's views. Returns how
    /// many nodes `to` holds afterwards. The statements commit one table at a time: a
    /// copy that fails half way leaves `to` holding part of `from`, and
    /// [`Self::clear_view`] is what makes it empty again.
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
        let (from_ast, from_scip) = view_counters(conn, f)?.ok_or_else(|| {
            anyhow!("view {f} is not one of this store's views, so there is nothing to copy")
        })?;
        let (from_bit, to_bit) = (from.bit(), to.bit());
        let catalog = Catalog::read(conn)?;
        // The target is one of the store's views from before its first row is: a writer
        // that asks whether the store holds several must hear yes while the copy runs,
        // and after one that failed half way. Zero counters are "no past" below.
        run(
            conn,
            &format!(
                "MERGE (t:View {{number: {t}}}) \
                 ON CREATE SET t.root = '', t.ast_generation = 0, t.scip_generation = 0"
            ),
        )?;
        self.views_changed();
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

        // A view with no past takes the source's counters as they are. One that has
        // counted that far already (it was used, cleared, and is filled again) moves on
        // by one instead: a number it has used names what it held then.
        let past = view_counters(conn, t)?.map_or(0, |(ast, _)| ast);
        let ast = if past < from_ast || past == 0 {
            from_ast
        } else {
            past + 1
        };
        // Enriched or not as the source is: `scip_generation` says "enriched" by
        // equalling `ast_generation`, and anything lower says the graph moved on since.
        let scip = if ast == from_ast {
            from_scip
        } else if from_scip == from_ast {
            ast
        } else {
            from_scip.min(ast - 1)
        };
        run(
            conn,
            &format!(
                "MERGE (t:View {{number: {t}}}) \
                 ON CREATE SET t.root = '', t.ast_generation = {ast}, \
                     t.scip_generation = {scip} \
                 ON MATCH SET t.ast_generation = {ast}, t.scip_generation = {scip}"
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
    /// view's row in `View` stays, with a new generation, since what it holds changed,
    /// and as never enriched.
    ///
    /// Returns how many rows and edges carried the bit. Clearing again is harmless, and
    /// finishes a clear that failed half way: what no view holds is deleted every time.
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
            if n > 0 {
                touched += n;
                run(conn, &format!("{held} SET r.views = r.views - {bit}"))?;
            }
            // Always: a clear that stopped between the two statements left edges no view
            // holds, and this is the only statement that ever finds them again.
            run(conn, &format!("MATCH {pattern} WHERE r.views = 0 DELETE r"))?;
        }
        for table in &catalog.nodes {
            let name = &table.name;
            let held = format!("MATCH (n:{name}) WHERE (n.views & {bit}) <> 0");
            let n = count(conn, &format!("{held} RETURN count(n)"))?;
            if n > 0 {
                touched += n;
                run(conn, &format!("{held} SET n.views = n.views - {bit}"))?;
            }
            run(
                conn,
                &format!("MATCH (n:{name}) WHERE n.views = 0 DETACH DELETE n"),
            )?;
        }
        let number = view.view_number();
        run(
            conn,
            &format!(
                "MATCH (v:View {{number: {number}}}) \
                 SET v.ast_generation = v.ast_generation + 1, v.scip_generation = 0"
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
