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
