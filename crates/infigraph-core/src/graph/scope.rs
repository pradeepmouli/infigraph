//! The view a statement runs for.
//!
//! A graph can hold several views of one repository, one per linked worktree. Every row and
//! every edge of the code graph carries `views`, a bit per view that holds it, and a
//! statement keeps a row only when its own view's bit is set. [`Scope`] is that bit, and
//! the one place the predicate text comes from.
//!
//! Today a store has one view, [`Scope::SOLE`], and every row has `views = 1`, so a scoped
//! statement returns what the unscoped one did.
//!
//! # Where the predicate goes
//!
//! 1. A node found by scanning a label or by a property gets [`Scope::holds`].
//! 2. An edge that can join two files, or that ends on a row a view owns by itself, gets
//!    [`Scope::holds`] on the edge as well as on the node the statement starts from: every
//!    `Symbol`-to-`Symbol` table, `IMPORTS`, `DEPENDS_ON`, `MEMBER_OF`, `EXTERNAL_CALL`,
//!    `HAS_CONCERN`, `HAS_CONFIG` and the edge tables language plugins create. Name the
//!    edge variable where it had none.
//! 3. `CONTAINS`, `DEFINES` and `HAS_STATEMENT` need none when the end that belongs to one
//!    file version (the `Symbol`, `Module`, `File` or `Statement`) is scoped. An edge that
//!    leaves a `Folder` is scoped on its far end or on the edge: a folder outlives any one
//!    file version, so its own bit says nothing about what it holds in this view.
//! 4. A variable-length pattern gets [`Scope::each_hop`]. A filter on the end node alone
//!    lets a path pass through another view's edge.
//! 5. `OPTIONAL MATCH`, each `EXISTS` subquery and each branch of a `UNION` are scoped on
//!    their own.
//! 6. A delete or a `SET` is scoped like a read, and every `CREATE`, `MERGE` and bulk load
//!    stamps `views` with [`Scope::bit`].
//!
//! Two invariants make rules 2 and 3 enough, and every writer keeps them: an edge that has
//! a view's bit has both ends with that bit, and the rows of one file version that an
//! extraction names always have the same bits. (The symbols only a SCIP import knows are
//! rows of the version too, and a view that has not imported may not hold them yet.)
//!
//! # Cypher a caller wrote
//!
//! The query tools run text this crate did not build. [`prepare_caller_cypher`] puts the
//! view's bit where the text says [`VIEW_BIT_TOKEN`], and once a store holds a second view
//! it refuses text without the token rather than answer across views.
//!
//! # A graph from before `views`
//!
//! A graph opened read-only is not migrated, so one written by an older build has no
//! `views` column. It also has exactly one view, so its handles read with
//! [`Scope::UNSCOPED`]: see `GraphStore::sole_scope`.
//!
//! `tests/scope_leak.rs` holds a second view in the same graph and fails when any read
//! returns a row of it; `tests/scope_guard.rs` fails when a statement names a scoped table
//! without the predicate.

/// The most views one store can hold: `views` is an `INT64`, and bit 63 is its sign.
pub const MAX_VIEWS: u8 = 62;

/// The view a statement runs for. There is no default: a caller that has no scope cannot
/// build a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scope {
    bit: i64,
    /// False for a graph that has no `views` column: the predicates are then `true`.
    filters: bool,
    /// False for a graph whose rows are keyed by `id`: a row is then found by its id.
    keyed: bool,
}

impl Scope {
    /// The only view of a store that has one, on a graph this build made: its rows are
    /// keyed by `vkey`. Used wherever a second view cannot exist yet.
    ///
    /// A handle on a graph it did not make asks the graph (`GraphStore::sole_scope`,
    /// [`sole_scope_behind`]): one an older build wrote is keyed by `id` until it is
    /// rebuilt.
    pub const SOLE: Scope = Scope {
        bit: 1,
        filters: true,
        keyed: true,
    };

    /// [`SOLE`](Self::SOLE) on a graph whose rows are keyed by `id`. Also what a reader
    /// falls back to when it cannot ask the graph: a statement that finds a row by `id`
    /// is right on either kind of graph (on a keyed one it scans), where one that names
    /// a key fails on a graph without the column.
    pub const SOLE_BY_ID: Scope = Scope {
        bit: 1,
        filters: true,
        keyed: false,
    };

    /// The one view of a graph that has no `views` column: Neo4j, Cozo, and an embedded
    /// graph from before the column that was opened read-only and so not migrated. Its
    /// predicates are the literal `true` and its per-hop filter is empty, so a statement
    /// built for any backend stays valid there. Such a graph has one view by construction,
    /// which is why reading all of it leaks nothing.
    ///
    /// Not for a caller to pick: a handle gets it from the store it reads
    /// (`GraphStore::sole_scope`, [`sole_scope_behind`]) or is a backend without the column.
    #[doc(hidden)]
    pub const UNSCOPED: Scope = Scope {
        bit: 1,
        filters: false,
        keyed: false,
    };

    /// The scope of view `number`, from 0 to 61.
    pub fn of_view(number: u8) -> anyhow::Result<Scope> {
        anyhow::ensure!(
            number < MAX_VIEWS,
            "view {number} does not exist: one graph holds at most {MAX_VIEWS} views, \
             numbered 0 to {}",
            MAX_VIEWS - 1
        );
        Ok(Scope {
            bit: 1i64 << number,
            filters: true,
            keyed: true,
        })
    }

    /// This scope on a graph that does, or does not, key its rows by `vkey`. A handle
    /// gets it from the graph it reads, like [`UNSCOPED`](Self::UNSCOPED); a caller does
    /// not pick it.
    #[doc(hidden)]
    pub fn with_keys(self, keyed: bool) -> Scope {
        Scope { keyed, ..self }
    }

    /// Whether the graph keys its rows by `vkey` (`graph::view_map`).
    pub fn keyed(self) -> bool {
        self.keyed
    }

    /// The number of the view: 0 for bit 1, 1 for bit 2.
    pub fn view_number(self) -> u8 {
        self.bit.trailing_zeros() as u8
    }

    /// The column a row is found by: `vkey`, or `id` on a graph without keys.
    pub fn key_col(self) -> &'static str {
        if self.keyed {
            "vkey"
        } else {
            "id"
        }
    }

    /// The value of [`key_col`](Self::key_col) for the row with this id, as it stands in
    /// a statement: for a `Symbol`, `Module`, `File` or `Statement`. On a keyed graph it
    /// is a marker that the store turns into the key (`view_map::marker`), so it can
    /// stand wherever a literal can: a comparison, a list, a pair literal.
    pub fn key_lit(self, id: &str) -> String {
        if self.keyed {
            super::view_map::marker(self.view_number(), id)
        } else {
            format!("'{}'", super::store_util::escape(id))
        }
    }

    /// `s.vkey = KEY_OF(0, 'a.py::f')`: the row of a `Symbol`, `Module`, `File` or
    /// `Statement` with this id. It finds the row through the index; `s.id = '...'` would
    /// read the table.
    pub fn id_is(self, var: &str, id: &str) -> String {
        format!("{var}.{} = {}", self.key_col(), self.key_lit(id))
    }

    /// [`id_is`](Self::id_is) inside a pattern: `(s:Symbol {vkey: KEY_OF(0, 'a.py::f')})`.
    pub fn id_prop(self, id: &str) -> String {
        format!("{}: {}", self.key_col(), self.key_lit(id))
    }

    /// [`key_lit`](Self::key_lit) for a row that no file version owns and a view computes
    /// for itself: a `Cluster`, `Dependency`, `Concern`, `ConfigBinding` or `ExternalRef`.
    /// Its key is the view and the id, so it needs no map.
    pub fn view_key_lit(self, id: &str) -> String {
        let key = if self.keyed {
            super::view_map::view_key(self.view_number(), id)
        } else {
            id.to_string()
        };
        format!("'{}'", super::store_util::escape(&key))
    }

    /// [`id_is`](Self::id_is) for a row a view computes for itself.
    pub fn view_id_is(self, var: &str, id: &str) -> String {
        format!("{var}.{} = {}", self.key_col(), self.view_key_lit(id))
    }

    /// [`id_prop`](Self::id_prop) for a row a view computes for itself.
    pub fn view_id_prop(self, id: &str) -> String {
        format!("{}: {}", self.key_col(), self.view_key_lit(id))
    }

    /// The column rows of `label` are found by: `vkey` on a keyed graph for the labels
    /// that have one, `id` for every other (a `Folder`, a plugin's own table).
    pub fn key_col_for(self, label: &str) -> &'static str {
        match KeyKind::of(label) {
            KeyKind::Id => "id",
            KeyKind::Version | KeyKind::View => self.key_col(),
        }
    }

    /// The value of [`key_col_for`](Self::key_col_for) for the row of `label` with this
    /// id: [`key_lit`](Self::key_lit), [`view_key_lit`](Self::view_key_lit) or the quoted
    /// id, by what keys the label.
    pub fn key_lit_for(self, label: &str, id: &str) -> String {
        match KeyKind::of(label) {
            KeyKind::Version => self.key_lit(id),
            KeyKind::View => self.view_key_lit(id),
            KeyKind::Id => format!("'{}'", super::store_util::escape(id)),
        }
    }

    /// `s.vkey = ...` for the row of `label` with this id.
    pub fn id_is_for(self, label: &str, var: &str, id: &str) -> String {
        format!(
            "{var}.{} = {}",
            self.key_col_for(label),
            self.key_lit_for(label, id)
        )
    }

    /// What a new row of `label` says about its key, before its `id`: `vkey: ..., ` on a
    /// keyed graph, nothing where `id` is the key. For a row literal and for a `CREATE`.
    pub fn key_field_for(self, label: &str, id: &str) -> String {
        match (self.keyed, KeyKind::of(label)) {
            (false, _) | (_, KeyKind::Id) => String::new(),
            (true, _) => format!("vkey: {}, ", self.key_lit_for(label, id)),
        }
    }

    /// [`key_field_for`](Self::key_field_for) in a `CREATE` that takes its values from a
    /// row variable: `vkey: s.vkey, `.
    pub fn key_from(self, row: &str) -> String {
        if self.keyed {
            format!("vkey: {row}.vkey, ")
        } else {
            String::new()
        }
    }

    /// The pattern property that finds the row of `label` with this id by its key:
    /// `vkey: KEY_OF(..)`, or `id: '..'` where `id` is the key. For a `MERGE`, which
    /// must name the key; pair it with [`id_set_for`](Self::id_set_for).
    pub fn id_prop_for(self, label: &str, id: &str) -> String {
        format!(
            "{}: {}",
            self.key_col_for(label),
            self.key_lit_for(label, id)
        )
    }

    /// What a `MERGE` by key sets on the row it creates so that the row has its id:
    /// `{var}.id = {id_expr}, `, or nothing where the `MERGE` already names the id.
    pub fn id_set_for(self, label: &str, var: &str, id_expr: &str) -> String {
        match (self.keyed, KeyKind::of(label)) {
            (false, _) | (_, KeyKind::Id) => String::new(),
            (true, _) => format!("{var}.id = {id_expr}, "),
        }
    }

    /// The key column in a bulk load's column list, ahead of `id`: `vkey, ` where `label`
    /// is keyed by it, nothing where `id` is the key.
    pub fn key_column_for(self, label: &str) -> &'static str {
        match (self.keyed, KeyKind::of(label)) {
            (false, _) | (_, KeyKind::Id) => "",
            (true, _) => "vkey, ",
        }
    }

    /// The value of `views` on a row only this view holds, and the mask that tests for it.
    pub fn bit(self) -> i64 {
        self.bit
    }

    /// `(s.views & 4) <> 0` for one node or edge variable.
    pub fn holds(self, var: &str) -> String {
        if !self.filters {
            return "true".to_string();
        }
        format!("({var}.views & {}) <> 0", self.bit)
    }

    /// [`holds`](Self::holds) for each variable, joined with ` AND `.
    pub fn holds_all(self, vars: &[&str]) -> String {
        vars.iter()
            .map(|var| self.holds(var))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The per-hop filter of a variable-length pattern, to follow the range (or the `*`
    /// of an unbounded one): `-[e:CALLS* 1..3 (r, n | WHERE (r.views & 4) <> 0)]->`.
    /// It binds `r` and `n` for the hop, so a statement that uses it names nothing else so.
    pub fn each_hop(self) -> String {
        if !self.filters {
            return String::new();
        }
        format!("(r, n | WHERE {})", self.holds("r"))
    }
}

/// What keys the rows of a label on a keyed graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// The id and the content of the file the row belongs to: `a.py::f@0123456789abcdef`.
    Version,
    /// The id and the view that computed the row: `v0:cluster_3`.
    View,
    /// The id alone: a `Folder`, which outlives any one file version, and every table
    /// this crate does not key (`GraphMeta`, a structured-data schema's own).
    Id,
}

impl KeyKind {
    pub fn of(label: &str) -> KeyKind {
        match label {
            "Symbol" | "Module" | "File" | "Statement" => KeyKind::Version,
            "Cluster" | "Dependency" | "Concern" | "ConfigBinding" | "ExternalRef" => KeyKind::View,
            _ => KeyKind::Id,
        }
    }
}

/// The scope of a handle on the graph behind `exec`, while a store has one view, for a
/// handle that is not told which store it reads: [`Scope::SOLE`], or [`Scope::UNSCOPED`]
/// when the graph was written before `views` and nothing has migrated it. `None` when the
/// graph could not be asked.
///
/// A handle that opened the store itself asks the store (`GraphStore::sole_scope`). One
/// that reads through the daemon cannot: the daemon may be of the build before `views`,
/// kept running across an upgrade, serving a graph on which no scoped statement binds.
pub fn sole_scope_behind(exec: &dyn super::query_exec::QueryExec) -> Option<Scope> {
    let version = exec.query_rows("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version");
    match version {
        Ok(rows) => {
            let stamped = rows
                .first()
                .and_then(|row| row.first())
                .and_then(|v| v.trim_matches('"').parse::<i64>().ok())
                .unwrap_or(0);
            Some(if stamped >= super::schema::VIEWS_SINCE_SCHEMA {
                // Keyed only when the graph says so. Not knowing reads as keyed by `id`.
                let keyed = super::id_scheme::stored(exec)
                    .is_some_and(|scheme| scheme >= super::id_scheme::KEYS_SINCE_SCHEME);
                Scope::SOLE.with_keys(keyed)
            } else {
                Scope::UNSCOPED
            })
        }
        // No such table or column: a graph from before the schema was stamped at all.
        Err(e) if format!("{e:#}").contains("Binder exception") => Some(Scope::UNSCOPED),
        Err(_) => None,
    }
}

/// The scope of `root`'s reads of the graph behind `exec`: [`sole_scope_behind`] for a
/// graph of one view, and for a graph worktrees share, the view registered for `root`.
///
/// A handle behind a daemon cannot ask the store which view is its root's, so it asks
/// the graph, through the daemon that serves that root. `Ok(None)` when the graph could
/// not be asked, which includes a list of views that could not be read: only a graph
/// that says it has no such table is taken to hold one view. An error
/// ([`super::views::NoView`]) when it holds several views and none of them is `root`'s:
/// nothing has indexed that worktree, and reading it in another worktree's view would
/// answer with that worktree's rows. See [`scope_when_unasked`] for what a caller reads
/// with on `Ok(None)`.
pub fn view_scope_behind(
    exec: &dyn super::query_exec::QueryExec,
    root: &std::path::Path,
) -> anyhow::Result<Option<Scope>> {
    let Some(sole) = sole_scope_behind(exec) else {
        return Ok(None);
    };
    if sole == Scope::UNSCOPED {
        return Ok(Some(sole));
    }
    let rows = match exec.query_rows("MATCH (v:View) RETURN v.number, v.root") {
        Ok(rows) => rows,
        // A graph no writer of the schema with `View` has opened holds one view.
        Err(e) if format!("{e:#}").contains("Binder exception") => return Ok(Some(sole)),
        // Anything else says nothing about the views: the daemon was between two
        // handles, the socket dropped. Taking that for "one view" would read view 0,
        // which in a graph worktrees share is some other worktree.
        Err(_) => return Ok(None),
    };
    let mut views: Vec<(u8, String)> = Vec::with_capacity(rows.len());
    for row in &rows {
        // A row that cannot be read is a view not counted, and a graph of two views
        // must not pass for a graph of one.
        let (Some(number), Some(held)) = (
            row.first().and_then(|n| n.trim_matches('"').parse().ok()),
            row.get(1),
        ) else {
            return Ok(None);
        };
        views.push((number, held.clone()));
    }
    let numbered = |number: u8| {
        if number == 0 {
            Some(sole)
        } else {
            Scope::of_view(number)
                .ok()
                .map(|scope| scope.with_keys(sole.keyed()))
        }
    };
    Ok(match views.as_slice() {
        [] => Some(sole),
        // One view is the graph's own, whatever its number and whoever registered it.
        [(number, _)] => numbered(*number),
        several => {
            let canonical = crate::project::canonicalize_lenient(root);
            let mine = several
                .iter()
                .find(|(_, held)| std::path::Path::new(held) == canonical)
                .ok_or_else(|| {
                    anyhow::Error::new(super::views::NoView {
                        root: root.to_path_buf(),
                        graph: "the graph its daemon serves".to_string(),
                    })
                })?;
            numbered(mine.0)
        }
    })
}

/// The scope a reader behind a daemon reads with when [`view_scope_behind`] could not ask
/// the graph (`Ok(None)`) and it holds no earlier answer.
///
/// For a checkout whose graph is its own: by `id` in the one view, which every graph
/// with `views` answers, as before there were views to tell apart. The read that
/// follows usually fails for the reason the question did. Where the repository's
/// worktrees are set to share a graph, that same read would be answered with view 0's
/// rows, another worktree's as likely as not, so there it is an error and the next read
/// asks again.
pub fn scope_when_unasked(root: &std::path::Path) -> anyhow::Result<Scope> {
    if crate::place::sharing_may_apply(root) {
        anyhow::bail!(
            "the graph that serves {} could not be asked which of its views is this \
             worktree's, and it may hold other worktrees too; try again",
            root.display()
        );
    }
    Ok(Scope::SOLE_BY_ID)
}

/// What a caller writes where the view's bit goes: `WHERE (s.views & $view_bit) <> 0`.
pub const VIEW_BIT_TOKEN: &str = "$view_bit";

/// [`Scope::holds_all`] with [`VIEW_BIT_TOKEN`] for the bit, for text that runs on several
/// graphs through [`prepare_caller_cypher`], each with its own scope.
pub fn holds_by_token(vars: &[&str]) -> String {
    vars.iter()
        .map(|var| format!("({var}.views & {VIEW_BIT_TOKEN}) <> 0"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Cypher a caller wrote, ready to run for `scope` on a store that holds `views_in_store`
/// views.
///
/// Every [`VIEW_BIT_TOKEN`] becomes the scope's bit. On a graph with no `views` column the
/// whole test `(x.views & $view_bit) <> 0` becomes `true` instead, since the column it
/// names does not exist there. With one view any text is accepted, as it always was. With
/// more than one, text without the token is refused: this crate cannot tell which rows it
/// meant, and answering across views is the failure the scope exists to prevent.
pub fn prepare_caller_cypher(
    cypher: &str,
    scope: Scope,
    views_in_store: usize,
) -> anyhow::Result<String> {
    if !cypher.contains(VIEW_BIT_TOKEN) {
        anyhow::ensure!(
            views_in_store <= 1,
            "this graph holds {views_in_store} worktree views, so a query has to say which \
             rows it reads: test every node and edge it names against {VIEW_BIT_TOKEN}, for \
             example `MATCH (s:Symbol) WHERE (s.views & {VIEW_BIT_TOKEN}) <> 0 RETURN s.name`"
        );
        return Ok(cypher.to_string());
    }
    if scope.filters {
        return Ok(cypher.replace(VIEW_BIT_TOKEN, &scope.bit.to_string()));
    }
    Ok(without_view_tests(cypher))
}

/// `cypher` with each `(x.views & $view_bit) <> 0` replaced by `true`. A token used any
/// other way is replaced by the bit, and the engine reports the missing column.
fn without_view_tests(cypher: &str) -> String {
    let tail = format!(".views & {VIEW_BIT_TOKEN}) <> 0");
    let mut out = String::with_capacity(cypher.len());
    let mut rest = cypher;
    while let Some(at) = rest.find(&tail) {
        let head = &rest[..at];
        let var_start = head
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        if var_start > 0 && head[..var_start].ends_with('(') && var_start < head.len() {
            out.push_str(&head[..var_start - 1]);
            out.push_str("true");
        } else {
            out.push_str(head);
            out.push_str(&tail.replace(VIEW_BIT_TOKEN, "1"));
        }
        rest = &rest[at + tail.len()..];
    }
    out.push_str(rest);
    out.replace(VIEW_BIT_TOKEN, "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph with a view for each of `roots`, read as a client of a daemon reads it:
    /// through an executor, which is all it has.
    fn asked_of(
        roots: &[&std::path::Path],
        ask: impl FnOnce(&dyn crate::graph::query_exec::QueryExec),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join("graph");
        let handles: Vec<_> = roots
            .iter()
            .map(|root| crate::graph::KuzuBackend::open_for_root(&graph, root).unwrap())
            .collect();
        let conn = handles[0].inner().connection().unwrap();
        ask(&crate::graph::query_exec::LocalExec::new(&conn));
    }

    /// A graph of this build that answers the list of its views with `views`.
    struct Answers(fn() -> anyhow::Result<Vec<Vec<String>>>);

    impl crate::graph::query_exec::QueryExec for Answers {
        fn query_rows(&self, cypher: &str) -> anyhow::Result<Vec<Vec<String>>> {
            if cypher.contains("(v:View)") {
                (self.0)()
            } else if cypher.contains("schema_version") {
                Ok(vec![vec![
                    crate::graph::schema::VIEWS_SINCE_SCHEMA.to_string()
                ]])
            } else {
                Ok(Vec::new())
            }
        }
    }

    /// The daemon was between two handles, or the socket dropped. Reading that as "one
    /// view" answered a linked worktree with the main worktree's rows.
    #[test]
    fn a_list_of_views_that_could_not_be_read_is_not_a_graph_of_one_view() {
        let root = std::path::Path::new("/somewhere");
        let unread = Answers(|| anyhow::bail!("the daemon's graph is not ready"));
        assert_eq!(view_scope_behind(&unread, root).unwrap(), None);
        let garbled = Answers(|| Ok(vec![vec!["?".into(), "/somewhere".into()]]));
        assert_eq!(view_scope_behind(&garbled, root).unwrap(), None);
        let short = Answers(|| Ok(vec![vec!["0".into()]]));
        assert_eq!(view_scope_behind(&short, root).unwrap(), None);
    }

    #[test]
    fn a_graph_with_no_table_of_views_is_a_graph_of_one_view() {
        let root = std::path::Path::new("/somewhere");
        let older = Answers(|| anyhow::bail!("Binder exception: Table View does not exist."));
        let scope = view_scope_behind(&older, root).unwrap().unwrap();
        assert_eq!(scope.bit(), 1);
    }

    #[test]
    fn a_checkout_that_shares_nothing_is_read_by_id_when_its_graph_cannot_be_asked() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(scope_when_unasked(dir.path()).unwrap(), Scope::SOLE_BY_ID);
    }

    #[test]
    fn a_client_reads_a_shared_graph_in_the_view_registered_for_its_root() {
        let dirs = tempfile::tempdir().unwrap();
        let (first, second) = (dirs.path().join("first"), dirs.path().join("second"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        asked_of(&[&first, &second], |exec| {
            let of_first = view_scope_behind(exec, &first).unwrap().unwrap();
            let of_second = view_scope_behind(exec, &second).unwrap().unwrap();
            assert_ne!(of_first.bit(), of_second.bit());
            assert_eq!(of_first.bit(), 1, "the first to register keeps view 0");
            assert!(of_second.keyed(), "a new graph keys its rows");
        });
    }

    #[test]
    fn a_client_whose_root_has_no_view_in_a_shared_graph_is_refused() {
        let dirs = tempfile::tempdir().unwrap();
        let (first, second) = (dirs.path().join("first"), dirs.path().join("second"));
        let stranger = dirs.path().join("stranger");
        for dir in [&first, &second, &stranger] {
            std::fs::create_dir_all(dir).unwrap();
        }
        asked_of(&[&first, &second], |exec| {
            let err = view_scope_behind(exec, &stranger)
                .expect_err("another worktree's rows are not this root's");
            assert!(crate::graph::views::is_view_refusal(&err), "{err:#}");
        });
    }

    #[test]
    fn a_client_reads_a_graph_of_one_view_in_that_view_whoever_registered_it() {
        let dirs = tempfile::tempdir().unwrap();
        let (first, elsewhere) = (dirs.path().join("first"), dirs.path().join("elsewhere"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        asked_of(&[&first], |exec| {
            assert_eq!(
                view_scope_behind(exec, &elsewhere).unwrap(),
                sole_scope_behind(exec),
                "a checkout that moved still reads its one view"
            );
        });
    }

    #[test]
    fn of_view_accepts_zero_to_sixty_one_and_refuses_sixty_two() {
        assert_eq!(Scope::of_view(0).unwrap().bit(), 1);
        assert_eq!(Scope::of_view(61).unwrap().bit(), 1i64 << 61);
        let err = Scope::of_view(62).expect_err("bit 62 is past the last view");
        assert!(err.to_string().contains("at most 62 views"), "{err}");
        assert!(Scope::of_view(63).is_err(), "bit 63 is the sign");
        assert!(Scope::of_view(255).is_err());
    }

    #[test]
    fn every_view_has_its_own_bit() {
        let mut seen = 0i64;
        for number in 0..MAX_VIEWS {
            let bit = Scope::of_view(number).unwrap().bit();
            assert!(bit > 0, "view {number}");
            assert_eq!(seen & bit, 0, "view {number} shares a bit");
            seen |= bit;
        }
    }

    #[test]
    fn the_sole_view_is_view_zero() {
        assert_eq!(Scope::SOLE.bit(), 1);
        assert_eq!(Scope::SOLE, Scope::of_view(0).unwrap());
    }

    #[test]
    fn holds_is_the_bit_test_on_one_variable() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(view_two.holds("s"), "(s.views & 4) <> 0");
        assert_eq!(Scope::SOLE.holds("r"), "(r.views & 1) <> 0");
    }

    #[test]
    fn holds_all_joins_with_and() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(
            view_two.holds_all(&["a", "r"]),
            "(a.views & 4) <> 0 AND (r.views & 4) <> 0"
        );
        assert_eq!(view_two.holds_all(&["a"]), view_two.holds("a"));
    }

    #[test]
    fn a_backend_without_the_column_gets_predicates_that_filter_nothing() {
        assert_eq!(Scope::UNSCOPED.holds("s"), "true");
        assert_eq!(Scope::UNSCOPED.holds_all(&["a", "r"]), "true AND true");
        assert_eq!(Scope::UNSCOPED.each_hop(), "");
        assert_ne!(Scope::UNSCOPED, Scope::SOLE);
    }

    #[test]
    fn each_hop_filters_the_edge_of_every_hop() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(view_two.each_hop(), "(r, n | WHERE (r.views & 4) <> 0)");
    }

    #[test]
    fn a_caller_query_without_the_token_runs_as_written_at_one_view() {
        let cypher = "MATCH (s:Symbol) RETURN s.name";
        assert_eq!(
            prepare_caller_cypher(cypher, Scope::SOLE, 1).unwrap(),
            cypher
        );
        assert_eq!(
            prepare_caller_cypher(cypher, Scope::SOLE, 0).unwrap(),
            cypher
        );
    }

    #[test]
    fn a_caller_query_gets_the_bit_where_it_wrote_the_token() {
        let view_two = Scope::of_view(2).unwrap();
        let cypher = "MATCH (a:Symbol)-[r:CALLS]->(b) \
                      WHERE (a.views & $view_bit) <> 0 AND (r.views & $view_bit) <> 0 RETURN b.id";
        assert_eq!(
            prepare_caller_cypher(cypher, view_two, 3).unwrap(),
            "MATCH (a:Symbol)-[r:CALLS]->(b) \
             WHERE (a.views & 4) <> 0 AND (r.views & 4) <> 0 RETURN b.id"
        );
    }

    #[test]
    fn a_caller_query_without_the_token_is_refused_at_two_views() {
        let err = prepare_caller_cypher("MATCH (s:Symbol) RETURN s.name", Scope::SOLE, 2)
            .expect_err("two views and no token");
        let message = err.to_string();
        assert!(message.contains("$view_bit"), "{message}");
        assert!(message.contains("2 worktree views"), "{message}");
        assert!(
            message.contains("MATCH (s:Symbol) WHERE (s.views & $view_bit) <> 0"),
            "the message shows an example: {message}"
        );
    }

    #[test]
    fn holds_by_token_is_what_prepare_turns_into_holds_all() {
        let view_two = Scope::of_view(2).unwrap();
        let text = format!("MATCH (t)<-[r]-(s) WHERE {}", holds_by_token(&["t", "r"]));
        assert_eq!(
            prepare_caller_cypher(&text, view_two, 2).unwrap(),
            format!(
                "MATCH (t)<-[r]-(s) WHERE {}",
                view_two.holds_all(&["t", "r"])
            )
        );
    }

    #[test]
    fn on_a_graph_without_the_column_a_token_test_becomes_true() {
        let text = format!(
            "MATCH (t)<-[r]-(s) WHERE t.name = 'x' AND {} RETURN s.id",
            holds_by_token(&["t", "r"])
        );
        assert_eq!(
            prepare_caller_cypher(&text, Scope::UNSCOPED, 1).unwrap(),
            "MATCH (t)<-[r]-(s) WHERE t.name = 'x' AND true AND true RETURN s.id"
        );
        // A token used some other way still gets a number, never a dangling `$view_bit`.
        assert_eq!(
            prepare_caller_cypher("RETURN $view_bit", Scope::UNSCOPED, 1).unwrap(),
            "RETURN 1"
        );
    }
    #[test]
    fn on_a_graph_keyed_by_id_a_row_is_found_by_its_id() {
        for scope in [Scope::UNSCOPED, Scope::SOLE.with_keys(false)] {
            assert!(!scope.keyed());
            assert_eq!(scope.key_col(), "id");
            assert_eq!(scope.key_lit("a.py::it's"), "'a.py::it\\'s'");
            assert_eq!(scope.id_is("s", "a.py::f"), "s.id = 'a.py::f'");
            assert_eq!(scope.id_prop("a.py::f"), "id: 'a.py::f'");
            assert_eq!(scope.view_key_lit("cluster_3"), "'cluster_3'");
            assert_eq!(scope.view_id_is("c", "cluster_3"), "c.id = 'cluster_3'");
            assert_eq!(scope.view_id_prop("cluster_3"), "id: 'cluster_3'");
        }
    }

    #[test]
    fn on_a_keyed_graph_a_row_is_found_by_the_key_its_marker_stands_for() {
        let scope = Scope::of_view(2).unwrap().with_keys(true);
        assert!(scope.keyed());
        assert_eq!(scope.view_number(), 2);
        assert_eq!(scope.key_col(), "vkey");
        assert_eq!(scope.key_lit("a.py::f"), "KEY_OF(2, 'a.py::f')");
        assert_eq!(scope.id_is("s", "a.py::f"), "s.vkey = KEY_OF(2, 'a.py::f')");
        assert_eq!(
            scope.id_prop("a.py::it's"),
            "vkey: KEY_OF(2, 'a.py::it\\'s')"
        );
        // A row a view computes for itself needs no map: its key is the view and the id.
        assert_eq!(scope.view_key_lit("cluster_3"), "'v2:cluster_3'");
        assert_eq!(
            scope.view_id_is("c", "cluster_3"),
            "c.vkey = 'v2:cluster_3'"
        );
        assert_eq!(scope.view_id_prop("npm:it's"), "vkey: 'v2:npm:it\\'s'");
        assert_eq!(Scope::SOLE.view_number(), 0);
    }

    #[test]
    fn a_label_says_what_keys_its_rows() {
        let keyed = Scope::SOLE.with_keys(true);
        assert_eq!(keyed.key_col_for("Symbol"), "vkey");
        assert_eq!(keyed.key_col_for("Cluster"), "vkey");
        assert_eq!(keyed.key_col_for("Folder"), "id");
        assert_eq!(keyed.key_lit_for("File", "a.py"), "KEY_OF(0, 'a.py')");
        assert_eq!(keyed.key_lit_for("Concern", "c1"), "'v0:c1'");
        assert_eq!(keyed.key_lit_for("Folder", "src"), "'src'");
        assert_eq!(keyed.key_lit_for("PluginTable", "x"), "'x'");
        assert_eq!(
            keyed.id_is_for("Module", "m", "a.py"),
            "m.vkey = KEY_OF(0, 'a.py')"
        );
        assert_eq!(keyed.id_is_for("Folder", "d", "src"), "d.id = 'src'");
        assert_eq!(
            keyed.key_field_for("Symbol", "a.py::f"),
            "vkey: KEY_OF(0, 'a.py::f'), "
        );
        assert_eq!(
            keyed.key_field_for("Dependency", "npm:x"),
            "vkey: 'v0:npm:x', "
        );
        assert_eq!(keyed.key_field_for("Folder", "src"), "");
        assert_eq!(keyed.key_from("s"), "vkey: s.vkey, ");

        let unkeyed = Scope::SOLE.with_keys(false);
        for label in ["Symbol", "Cluster", "Folder"] {
            assert_eq!(unkeyed.key_col_for(label), "id");
            assert_eq!(unkeyed.key_lit_for(label, "x"), "'x'");
            assert_eq!(unkeyed.key_field_for(label, "x"), "");
        }
        assert_eq!(unkeyed.key_from("s"), "");
    }
}
