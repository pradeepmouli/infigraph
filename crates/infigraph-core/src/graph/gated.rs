//! The only connection type a [`GraphStore`] hands out. Every statement goes
//! through the store's [`FoldGate`](super::gate::FoldGate), so no lbug checkpoint
//! runs while another statement executes on that `Database`.
//!
//! The invariant lives here, once: no call site takes the gate itself, and the
//! raw `kuzu::Connection` is reachable only from `graph::` (the checkpoint, the
//! schema read at open). `tests/gate_guard.rs` fails on a raw `Connection::new`
//! on the code graph elsewhere.
//!
//! * a statement holds the gate **shared** (`query`, `prepare`). There is no
//!   `execute`: a prepared `COPY FROM` run that way would force its checkpoint
//!   outside the wrapper, and no production caller prepares anything but a read
//!   (`ensure_read_only`, then `query`);
//! * `CHECKPOINT` holds it **exclusive**;
//! * a `COPY ... FROM` forces a checkpoint at its commit, so outside a
//!   transaction it becomes `BEGIN`, the `COPY` (shared), then `COMMIT`
//!   (exclusive), with `ROLLBACK` on error. Inside a transaction it is
//!   refused: lbug aborts a manual transaction on any execution error, a
//!   second `BEGIN` is such an error, so the wrapper cannot ask lbug whether
//!   a transaction is open and never guesses about the caller's. Nothing in
//!   production does it (the bulk path is delete-transaction, autocommit
//!   `COPY`s, restore-transaction);
//! * `COPY (...) TO` reads: the database says so (`is_read_only`), not the text.

use super::rows::Rows;
use super::scope::Scope;
use super::store::GraphStore;
use kuzu::{Connection, Error, PreparedStatement, QueryResult};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct GatedConnection<'a> {
    conn: Connection<'a>,
    store: &'a GraphStore,
    /// Whether a `BEGIN` on this connection has not been answered by a
    /// `COMMIT`/`ROLLBACK`. An error inside the transaction leaves it set: lbug
    /// aborts on an execution error but not on every prepare error, so only the
    /// caller's `ROLLBACK` can clear it. A stale `true` only skips a fold.
    in_tx: AtomicBool,
    /// What this connection's open transaction changed in the views' key maps
    /// (`view_map`), until its `COMMIT` applies them to the store. Its own statements
    /// resolve through them at once; a reader on another connection keeps resolving to
    /// the rows it can still see.
    key_changes: std::sync::Mutex<KeyChanges>,
}

#[derive(Default)]
struct KeyChanges {
    /// `(view, path)` to the form of the path's hash its keys now carry; `None` for a
    /// path the view dropped.
    set: std::collections::HashMap<(u8, String), Option<String>>,
}

#[derive(PartialEq)]
enum Kind {
    Begin,
    Commit,
    Rollback,
    Checkpoint,
    Copy,
    Other,
}

fn kind_of(sql: &str) -> Kind {
    let word: String = sql
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    match word.as_str() {
        "BEGIN" => Kind::Begin,
        "COMMIT" => Kind::Commit,
        "ROLLBACK" => Kind::Rollback,
        "CHECKPOINT" => Kind::Checkpoint,
        "COPY" => Kind::Copy,
        _ => Kind::Other,
    }
}

impl<'a> GatedConnection<'a> {
    pub(super) fn new(store: &'a GraphStore, conn: Connection<'a>) -> Self {
        Self {
            conn,
            store,
            in_tx: AtomicBool::new(false),
            key_changes: std::sync::Mutex::default(),
        }
    }

    /// The raw connection, for the checkpoint itself and the open path. Not
    /// `pub`: a statement on it skips the gate.
    pub(super) fn raw(&self) -> &Connection<'a> {
        &self.conn
    }

    fn set_tx(&self, open: bool) {
        if self.in_tx.swap(open, Ordering::SeqCst) != open {
            self.store.note_transaction(open);
        }
    }

    pub fn query(&self, sql: &str) -> Result<Rows<'a>, Error> {
        self.statement(sql).map(Rows::from)
    }

    /// The view now holds `path` at the version whose keys carry `h` (`view_map`). A
    /// writer says so before it writes that version's rows, so that the keys it names
    /// while writing them are the new ones.
    pub(crate) fn key_map_set(&self, scope: Scope, path: &str, h: &str) -> Result<(), Error> {
        let view = scope.view_number();
        self.change_keys(view, |changes| {
            changes
                .set
                .insert((view, path.to_string()), Some(h.to_string()));
        })
    }

    /// The view is about to hold `path` at the version whose content hash is
    /// `content_hash`: rows written for the path from here on are keyed by it. Call it
    /// after the old version's rows are gone (they are found by the old key) and before
    /// the new ones are written. A no-op on a graph without keys.
    ///
    /// A version with no content hash has nothing to be keyed by, so its rows are keyed
    /// by the view, like any row no file version owns.
    pub(crate) fn key_map_file(
        &self,
        scope: Scope,
        path: &str,
        content_hash: &str,
    ) -> anyhow::Result<()> {
        if !scope.keyed() {
            return Ok(());
        }
        let h = super::view_map::short_hash(content_hash);
        let changed = if h.is_empty() {
            self.key_map_remove(scope, path)
        } else {
            self.key_map_set(scope, path, h)
        };
        changed.map_err(|e| anyhow::anyhow!("reading the keys of the graph's files: {e}"))
    }

    /// The view no longer holds `path`.
    pub(crate) fn key_map_remove(&self, scope: Scope, path: &str) -> Result<(), Error> {
        let view = scope.view_number();
        self.change_keys(view, |changes| {
            changes.set.insert((view, path.to_string()), None);
        })
    }

    fn change_keys(&self, view: u8, change: impl FnOnce(&mut KeyChanges)) -> Result<(), Error> {
        // The store's map takes a change only once it is loaded, so load it first: a
        // change to a map that is not there would be lost, and the next load would read
        // the rows as they stand, before this write's own.
        self.load_key_map(view)?;
        let mut changes = self.key_changes.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut changes);
        drop(changes);
        // Outside a transaction every statement commits by itself, so there is nothing
        // to wait for.
        if !self.in_tx.load(Ordering::SeqCst) {
            self.publish_key_changes();
        }
        Ok(())
    }

    fn publish_key_changes(&self) {
        let changes =
            std::mem::take(&mut *self.key_changes.lock().unwrap_or_else(|e| e.into_inner()));
        self.store.apply_key_changes(&changes.set);
    }

    /// The open transaction did not commit: its changes never happened.
    fn drop_key_changes(&self) {
        *self.key_changes.lock().unwrap_or_else(|e| e.into_inner()) = KeyChanges::default();
    }

    /// The key of the row with this id in `scope`'s view, as a statement on this
    /// connection would resolve it: for a writer that puts keys in a file it bulk-loads,
    /// where no marker can stand.
    pub(crate) fn key_of(&self, scope: Scope, id: &str) -> Result<String, Error> {
        let view = scope.view_number();
        self.load_key_map(view)?;
        Ok(self.resolved_key(view, id))
    }

    fn resolved_key(&self, view: u8, id: &str) -> String {
        let path = super::view_map::path_of(id);
        let changes = self.key_changes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = changes.set.get(&(view, path.to_string())) {
            return match h {
                Some(h) => super::view_map::versioned_key(id, h),
                None => super::view_map::view_key(view, id),
            };
        }
        drop(changes);
        self.store
            .loaded_key_of(view, id)
            .unwrap_or_else(|| super::view_map::view_key(view, id))
    }

    /// Load the map of view number `view` from its `Module` rows, unless the store has
    /// it.
    ///
    /// The store's map is the committed graph's, so inside a transaction the rows are
    /// read on a connection of their own, which sees none of what this one has written
    /// and not committed. This connection's own changes are in `key_changes`, which
    /// `resolved_key` asks first.
    fn load_key_map(&self, view: u8) -> Result<(), Error> {
        if self.store.key_map_is_loaded(view) {
            return Ok(());
        }
        let fail = |e: anyhow::Error| Error::FailedQuery(format!("{e:#}"));
        let scope = Scope::of_view(view).map_err(fail)?;
        let in_view = scope.holds("m");
        let sql = format!("MATCH (m:Module) WHERE {in_view} RETURN m.id, m.vkey");
        for _ in 0..4 {
            let epoch = self.store.key_epoch();
            let rows: Vec<(String, String)> = {
                let _s = self.store.gate().shared();
                let pair = |row: Result<Vec<kuzu::Value>, _>| {
                    let mut cells = row.ok()?.into_iter();
                    let id = cells.next()?;
                    let vkey = cells.next()?;
                    Some((
                        super::store_util::raw_string(&id).to_string(),
                        super::store_util::raw_string(&vkey).to_string(),
                    ))
                };
                if self.in_tx.load(Ordering::SeqCst) {
                    let other = self.store.connection().map_err(fail)?;
                    let rows = other.conn.query(&sql)?;
                    rows.filter_map(pair).collect()
                } else {
                    self.conn.query(&sql)?.filter_map(pair).collect()
                }
            };
            let map = super::view_map::ViewMap::from_rows(rows);
            if self.store.publish_key_map(view, map, epoch) {
                return Ok(());
            }
        }
        Err(Error::FailedQuery(
            "the graph's file keys kept changing while they were read".to_string(),
        ))
    }

    /// `sql` with each key marker replaced by the key (`view_map::resolve`).
    fn with_keys(&self, sql: &str) -> Result<String, Error> {
        let fail = |e: anyhow::Error| Error::FailedQuery(format!("{e:#}"));
        for view in super::view_map::views_named(sql).map_err(fail)? {
            self.load_key_map(view)?;
        }
        super::view_map::resolve(sql, |view, id| self.resolved_key(view, id)).map_err(fail)
    }

    fn statement(&self, sql: &str) -> Result<QueryResult<'a>, Error> {
        let resolved;
        let sql = if super::view_map::has_marker(sql) {
            resolved = self.with_keys(sql)?;
            resolved.as_str()
        } else {
            sql
        };
        match kind_of(sql) {
            Kind::Begin => {
                let _s = self.store.gate().shared();
                let r = self.conn.query(sql);
                if r.is_ok() {
                    self.set_tx(true);
                }
                r
            }
            Kind::Commit | Kind::Rollback => {
                let _s = self.store.gate().shared();
                let r = self.conn.query(sql);
                // Of any outcome: lbug has no transaction left after either.
                self.set_tx(false);
                match (kind_of(sql), &r) {
                    (Kind::Commit, Ok(_)) => {
                        self.publish_key_changes();
                    }
                    (Kind::Commit, Err(_)) => {
                        // Whether the rows landed is not known: read them again.
                        self.drop_key_changes();
                        self.store.forget_key_maps();
                    }
                    _ => self.drop_key_changes(),
                }
                r
            }
            Kind::Checkpoint => {
                let _x = self.store.gate().exclusive();
                self.conn.query(sql)
            }
            Kind::Copy => match self.copy_is_a_write(sql) {
                true => self.copy_from(sql),
                false => self.run(sql),
            },
            Kind::Other => self.run(sql),
        }
    }

    /// One autocommit (or in-transaction) statement under the shared gate.
    fn run(&self, sql: &str) -> Result<QueryResult<'a>, Error> {
        let r = {
            let _s = self.store.gate().shared();
            self.conn.query(sql)
        };
        if r.is_ok() && !self.in_tx.load(Ordering::SeqCst) {
            self.store.fold_if_mid_write_wal_is_large();
        }
        r
    }

    /// Whether `sql` (a `COPY ...`) writes: the database's own answer. A statement
    /// that does not prepare is run as written, so its error is the one lbug gives.
    fn copy_is_a_write(&self, sql: &str) -> bool {
        let _s = self.store.gate().shared();
        self.conn
            .prepare(sql)
            .map(|p| !p.is_read_only())
            .unwrap_or(false)
    }

    fn copy_from(&self, sql: &str) -> Result<QueryResult<'a>, Error> {
        if self.in_tx.load(Ordering::SeqCst) {
            return Err(Error::FailedQuery(
                "COPY FROM inside a transaction is refused: its commit forces a checkpoint that \
                 must run under the graph gate, and a second BEGIN would abort the open transaction"
                    .to_string(),
            ));
        }
        // Fold the WAL first, so a COPY that fails finds its rows checkpointed (lbug
        // #1524/#1650). No COPY runs without that: the error is fixed text, never the
        // fold's own (see `CopyRefusal::message`).
        if let Err(refusal) = self.store.fold_before_copy() {
            return Err(Error::FailedQuery(refusal.message()));
        }
        // The one BEGIN path: the open-transaction count moves while the shared
        // gate is still held, so a fold that takes the gate exclusive reads a count
        // that already includes this transaction (a count raised after the guard was
        // dropped left a window for a fold to wait on this BEGIN's write transaction
        // while the COPY waited on the gate).
        self.statement("BEGIN TRANSACTION")?;
        let copied = {
            let _s = self.store.gate().shared();
            self.conn.query(sql)
        };
        match copied {
            Ok(result) => {
                let committed = {
                    let _wait = crate::phase_clock::SlowOp::start(|| {
                        "graph gate: waiting for running statements before a COPY commit"
                            .to_string()
                    });
                    let _x = self.store.gate().exclusive();
                    drop(_wait);
                    let _phase = crate::write_phase::enter(&"COPY FROM: COMMIT", 0);
                    self.conn.query("COMMIT")
                };
                self.set_tx(false);
                match &committed {
                    Ok(_) => self.publish_key_changes(),
                    Err(_) => {
                        self.drop_key_changes();
                        self.store.forget_key_maps();
                    }
                }
                committed.map(|_| result)
            }
            Err(e) => {
                let _s = self.store.gate().shared();
                // lbug already aborted the transaction on the error, so this
                // usually answers "No active transaction": expected.
                let _ = self.conn.query("ROLLBACK");
                self.set_tx(false);
                self.drop_key_changes();
                Err(e)
            }
        }
    }

    /// Prepare `sql` as [`query`](Self::query) would run it: with its key markers
    /// resolved. The daemon's read service prepares a client's statement to ask the
    /// engine whether it writes, and a client names rows by marker.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement, Error> {
        // Before the gate: resolving may read a view's map.
        let resolved;
        let sql = if super::view_map::has_marker(sql) {
            resolved = self.with_keys(sql)?;
            resolved.as_str()
        } else {
            sql
        };
        // Binding and planning read the catalog and statistics.
        let _s = self.store.gate().shared();
        self.conn.prepare(sql)
    }
}

impl Drop for GatedConnection<'_> {
    fn drop(&mut self) {
        // lbug rolls a connection's open transaction back when it is dropped.
        self.set_tx(false);
        self.drop_key_changes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::store::{FoldWait, GraphStore};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::time::{Duration, Instant};

    fn store() -> (tempfile::TempDir, GraphStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        let conn = store.connection().unwrap();
        for id in ["a", "b", "c"] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: '{id}', kind: 'Function', file: 'f.rs'}})"
            ))
            .unwrap();
        }
        drop(conn);
        (dir, store)
    }

    fn csv(dir: &tempfile::TempDir, name: &str, rows: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, rows).unwrap();
        path.to_string_lossy().replace('\\', "/")
    }

    fn calls(conn: &GatedConnection<'_>) -> i64 {
        let mut r = conn
            .query("MATCH ()-[r:CALLS]->() RETURN count(r)")
            .unwrap();
        r.next().unwrap()[0].to_string().parse().unwrap()
    }

    fn until(cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "condition never held"
            );
            std::thread::yield_now();
        }
    }

    /// A statement already running holds off the COPY's commit (the fold lbug forces
    /// there must not overlap it); the COPY completes once the statement is done.
    #[test]
    fn a_read_in_flight_holds_off_a_copy_commit() {
        let (dir, store) = store();
        let file = csv(&dir, "e.csv", "v0:a,v0:b\nv0:b,v0:c\n");
        let in_flight = store.gate().shared(); // a read mid-statement
        let finished = AtomicBool::new(false);
        std::thread::scope(|s| {
            let copy = s.spawn(|| {
                let conn = store.connection().unwrap();
                conn.query(&format!("COPY CALLS () FROM '{file}'")).unwrap();
                finished.store(true, SeqCst);
            });
            // The COPY has run and is now waiting to commit.
            until(|| store.gate().waiting_exclusive() == 1);
            assert!(
                !finished.load(SeqCst),
                "the COPY committed beside a running statement"
            );
            drop(in_flight);
            copy.join().unwrap();
        });
        assert_eq!(calls(&store.connection().unwrap()), 2);
        assert_eq!(store.open_transactions(), 0);
    }

    /// Every kind of statement waits while a checkpoint holds the gate, and runs when it lets go.
    #[test]
    fn every_statement_kind_waits_for_a_running_checkpoint() {
        let (_dir, store) = store();
        let conn = store.connection().unwrap();
        let ran = std::sync::atomic::AtomicUsize::new(0);
        let fold = store.gate().exclusive();
        std::thread::scope(|s| {
            s.spawn(|| {
                conn.query("RETURN 1").unwrap();
                ran.fetch_add(1, SeqCst);
            });
            s.spawn(|| {
                conn.prepare("RETURN 2").unwrap();
                ran.fetch_add(1, SeqCst);
            });
            until(|| store.gate().blocked_shared() == 2);
            assert_eq!(ran.load(SeqCst), 0, "a statement ran beside the checkpoint");
            drop(fold);
        });
        assert_eq!(ran.load(SeqCst), 2);
    }

    /// While a COPY commit waits, a new statement waits behind it (no starvation of
    /// the commit by a stream of reads), and runs once the commit is done.
    #[test]
    fn a_pending_copy_commit_holds_off_new_reads() {
        let (dir, store) = store();
        let file = csv(&dir, "e.csv", "v0:a,v0:b\n");
        let in_flight = store.gate().shared();
        let read_ran = AtomicBool::new(false);
        std::thread::scope(|s| {
            let copy = s.spawn(|| {
                store
                    .connection()
                    .unwrap()
                    .query(&format!("COPY CALLS () FROM '{file}'"))
                    .unwrap();
            });
            until(|| store.gate().waiting_exclusive() == 1);
            let reader = s.spawn(|| {
                store.connection().unwrap().query("RETURN 1").unwrap();
                read_ran.store(true, SeqCst);
            });
            until(|| store.gate().blocked_shared() == 1);
            assert!(!read_ran.load(SeqCst), "a read overtook the waiting commit");
            drop(in_flight);
            copy.join().unwrap();
            reader.join().unwrap();
        });
        assert!(read_ran.load(SeqCst));
    }

    /// An optional fold does not wait for ever: it answers Busy within its bound,
    /// and leaves nothing that keeps statements out.
    #[test]
    fn an_optional_fold_returns_busy_within_its_bound() {
        let (dir, store) = store();
        let db = dir.path().join(crate::graph::names::STEM);
        let in_flight = store.gate().shared();
        let started = Instant::now();
        let r = store.checkpoint_now_waiting(&db, FoldWait::Bounded(Duration::from_millis(100)));
        assert!(
            matches!(r, Err(crate::graph::store::FoldError::Busy(_))),
            "{r:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(store.gate().waiting_exclusive(), 0);
        drop(in_flight);
        assert!(store
            .checkpoint_now_waiting(&db, FoldWait::Bounded(Duration::from_secs(5)))
            .is_ok());
    }

    /// The exclusive gate is never held while lbug waits for a write transaction: a
    /// transaction open on ANY connection makes the fold stand down at once, before it
    /// takes the gate, so the writer's next statement is never blocked behind a fold
    /// that is waiting for that writer.
    #[test]
    fn a_fold_stands_down_while_a_transaction_is_open_on_any_connection() {
        let (dir, store) = store();
        let db = dir.path().join(crate::graph::names::STEM);
        let writer = store.connection().unwrap();
        writer.query("BEGIN TRANSACTION").unwrap();
        assert_eq!(store.open_transactions(), 1);
        let started = Instant::now();
        let r = store.checkpoint_now_waiting(&db, FoldWait::Bounded(Duration::from_secs(30)));
        assert!(
            matches!(r, Err(crate::graph::store::FoldError::Busy(_))),
            "{r:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the fold waited ({:?}) instead of standing down",
            started.elapsed()
        );
        // and it took no gate: the writer carries on.
        assert!(store.gate().try_shared().is_some());
        writer
            .query("CREATE (:Symbol {vkey: 'v0:d', id: 'd', name: 'd', kind: 'Function', file: 'f.rs'})")
            .unwrap();
        writer.query("COMMIT").unwrap();
        assert_eq!(store.open_transactions(), 0);
        assert!(store
            .checkpoint_now_waiting(&db, FoldWait::Bounded(Duration::from_secs(5)))
            .is_ok());
    }

    /// A connection dropped inside a transaction (lbug rolls it back) leaves no
    /// phantom open transaction behind.
    #[test]
    fn a_connection_dropped_in_a_transaction_closes_it_in_the_count() {
        let (_dir, store) = store();
        {
            let c = store.connection().unwrap();
            c.query("BEGIN TRANSACTION").unwrap();
            assert_eq!(store.open_transactions(), 1);
        }
        assert_eq!(store.open_transactions(), 0);
    }

    /// COPY FROM inside a transaction is refused, and the refusal leaves the
    /// transaction alone: a second BEGIN would have aborted it.
    #[test]
    fn a_copy_inside_a_transaction_is_refused_and_the_transaction_survives() {
        let (dir, store) = store();
        let file = csv(&dir, "e.csv", "v0:a,v0:b\n");
        let conn = store.connection().unwrap();
        conn.query("BEGIN TRANSACTION").unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:d', id: 'd', name: 'd', kind: 'Function', file: 'f.rs'})",
        )
        .unwrap();
        let err = conn
            .query(&format!("COPY CALLS () FROM '{file}'"))
            .map(|_| ())
            .expect_err("refused");
        assert!(err.to_string().contains("refused"), "{err}");
        conn.query("COMMIT").unwrap();
        let mut r = conn
            .query("MATCH (s:Symbol {id: 'd'}) RETURN count(s)")
            .unwrap();
        assert_eq!(
            r.next().unwrap()[0].to_string(),
            "1",
            "the caller's work was lost"
        );
        assert_eq!(calls(&conn), 0, "a refused COPY wrote");
    }

    /// A COPY that fails on a bad record reports lbug's own error, leaves the
    /// connection usable and outside any transaction, holds no gate, and a retry on a
    /// fresh connection (what `copy_edges_with_bad_record_retry` does) succeeds.
    #[test]
    fn a_bad_copy_rolls_back_and_the_connection_and_retry_work() {
        let (dir, store) = store();
        let bad = csv(&dir, "bad.csv", "v0:a,v0:b\nv0:b,__nope__\n");
        let good = csv(&dir, "good.csv", "v0:a,v0:b\nv0:b,v0:c\n");
        let conn = store.connection().unwrap();
        let err = conn
            .query(&format!("COPY CALLS () FROM '{bad}'"))
            .map(|_| ())
            .expect_err("a bad record fails");
        // The text the retry loop matches on (`MISSING_PK_MARKER`) is lbug's, untouched.
        assert!(
            err.to_string().contains("Unable to find primary key value"),
            "{err}"
        );
        assert_eq!(store.open_transactions(), 0);
        assert!(
            store.gate().try_exclusive_for(Duration::ZERO).is_some(),
            "the gate leaked"
        );
        assert_eq!(calls(&conn), 0, "a failed COPY left edges behind");
        // the same connection is usable, and a COPY on it still works
        conn.query(&format!("COPY CALLS () FROM '{good}'")).unwrap();
        assert_eq!(calls(&conn), 2);
    }

    /// `COPY (...) TO` reads: it must not be wrapped in a write transaction or wait
    /// for the exclusive gate. lbug says so (`is_read_only`), not the text.
    #[test]
    fn copy_to_is_a_read_and_takes_no_exclusive_gate() {
        let (dir, store) = store();
        let out = dir
            .path()
            .join("o.csv")
            .to_string_lossy()
            .replace('\\', "/");
        let _in_flight = store.gate().shared();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let conn = store.connection().unwrap();
                let r = conn.query(&format!("COPY (MATCH (s:Symbol) RETURN s.id) TO '{out}'"));
                tx.send((r.is_ok(), store.open_transactions())).unwrap();
            });
            // A wrapped COPY would sit waiting for the exclusive gate behind the
            // statement held above; a read finishes at once.
            let (ok, txs) = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("COPY TO waited for the exclusive gate");
            assert!(ok);
            assert_eq!(txs, 0, "COPY TO was wrapped in a transaction");
        });
    }

    /// A long write that holds the write lock across many autocommit statements folds
    /// the WAL itself once it is large, since lbug's own threshold is out of reach.
    #[test]
    fn a_long_write_under_the_write_lock_folds_a_large_wal_mid_write() {
        let (dir, store) = store();
        let db = dir.path().join(crate::graph::names::STEM);
        store.set_mid_write_fold_bytes_for_test(64 * 1024);
        let _lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        let mut folded = false;
        let mut peak = 0;
        for i in 0..4000 {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:s{i}', id: 's{i}', name: 'n{i}', kind: 'Function', file: 'f.rs'}})"
            ))
            .unwrap();
            let wal = crate::graph::store_util::graph_wal_bytes(&db);
            peak = peak.max(wal);
            if wal < peak / 2 {
                folded = true;
                break;
            }
        }
        assert!(
            folded,
            "the WAL grew to {peak} bytes with no mid-write fold"
        );
        assert!(peak < 1024 * 1024, "the fold came too late: {peak}");
    }

    /// The same statements fold nothing from a thread that does not hold the write
    /// lock, with a transaction open, or with the write lock moved to another thread:
    /// each could be waiting on, or be, the transaction the fold would wait for.
    #[test]
    fn a_mid_write_fold_needs_the_lock_holders_thread_and_no_open_transaction() {
        let (dir, store) = store();
        let db = dir.path().join(crate::graph::names::STEM);
        store.set_mid_write_fold_bytes_for_test(64 * 1024);
        let grow = |conn: &GatedConnection<'_>, n: usize, tag: &str| {
            for i in 0..n {
                conn.query(&format!(
                    "CREATE (:Symbol {{vkey: 'v0:{tag}{i}', id: '{tag}{i}', name: 'n', kind: 'Function', file: 'f.rs'}})"
                ))
                .unwrap();
            }
        };
        let wal = || crate::graph::store_util::graph_wal_bytes(&db);

        // no write lock held at all
        let conn = store.connection().unwrap();
        grow(&conn, 600, "free");
        assert!(
            wal() > 64 * 1024,
            "the test never made the WAL large: {}",
            wal()
        );

        // lock held on this thread, but a manual transaction is open
        let lock = store.write_lock().unwrap(); // folds the 1 MiB-class WAL first if large
        let before = wal();
        conn.query("BEGIN TRANSACTION").unwrap();
        grow(&conn, 10, "tx");
        assert!(wal() >= before, "a fold ran inside a transaction");
        conn.query("COMMIT").unwrap();

        // the lock moved to another thread: that thread is not the one that took it,
        // so its statements are not the owner's and fold nothing
        let size = wal();
        std::thread::scope(|s| {
            let moved = lock;
            let (store, grow) = (&store, &grow);
            s.spawn(move || {
                let _held = moved;
                grow(&store.connection().unwrap(), 400, "other");
            })
            .join()
            .unwrap();
        });
        assert!(wal() >= size, "a thread that did not take the lock folded");
    }

    /// A writer waiting for the write lock holds no gate: the fold that used to run
    /// before the lock is taken now runs after it, so a blocked writer cannot sit on
    /// the exclusive gate while the holder, with a transaction open, waits on a statement.
    #[test]
    fn a_writer_blocked_on_the_write_lock_holds_no_gate() {
        let (_dir, store) = store();
        let holder = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        conn.query("BEGIN TRANSACTION").unwrap();
        let entered = AtomicBool::new(false);
        let started = AtomicBool::new(false);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                started.store(true, SeqCst);
                let _lock = store.write_lock().unwrap();
                entered.store(true, SeqCst);
            });
            // The waiter is stuck on the lock; the holder's transaction proceeds and
            // nothing exclusive is held or pending, however often it is looked at.
            until(|| started.load(SeqCst));
            for _ in 0..2000 {
                assert!(!entered.load(SeqCst));
                assert_eq!(store.gate().waiting_exclusive(), 0);
                std::thread::yield_now();
            }
            conn.query("CREATE (:Symbol {vkey: 'v0:z', id: 'z', name: 'z', kind: 'Function', file: 'f.rs'})")
                .unwrap();
            conn.query("COMMIT").unwrap();
            drop(holder);
            waiter.join().unwrap();
        });
        assert!(entered.load(SeqCst));
    }

    /// A writer that takes the lock the instant the previous holder lets go must
    /// still find ITSELF recorded as the holder afterwards. Dropping the file lock
    /// before the mark let this writer mark itself in the gap and then have its mark
    /// wiped by the previous lock's drop, so it never folded mid-write. The handover
    /// cannot be paused from a test, so one thread hands the lock over thousands of
    /// times while another spins on `try_write_lock` and checks its mark after each
    /// win. Probabilistic: it cannot raise a false alarm, but a clean run is evidence,
    /// not proof; `WriteLock`'s explicit `Drop` is what makes the order independent of
    /// field order. Both sides try rather than wait: a waiting writer sleeps up to half
    /// a second between tries, so against a spinner that has the lock nearly all the
    /// time it needed most of two hours for its handovers on a Linux runner.
    #[test]
    fn a_new_write_lock_holder_is_never_unmarked_by_the_previous_one_dropping() {
        let (_dir, store) = store();
        let done = AtomicBool::new(false);
        let wins = std::sync::atomic::AtomicUsize::new(0);
        let wrong = std::sync::atomic::AtomicUsize::new(0);
        /// Sets the flag on every exit from the handover thread, a panic included: the spinner loops until it
        /// is set, so a handover thread that died on its `unwrap` once left the test hung for good.
        struct SetOnDrop<'a>(&'a AtomicBool);
        impl Drop for SetOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        std::thread::scope(|s| {
            s.spawn(|| {
                let _done = SetOnDrop(&done);
                let mut handovers = 0;
                while handovers < 20_000 {
                    match store.try_write_lock().unwrap() {
                        Some(lock) => {
                            drop(lock);
                            handovers += 1;
                        }
                        None => std::thread::yield_now(),
                    }
                }
            });
            s.spawn(|| {
                while !done.load(SeqCst) {
                    if let Some(lock) = store.try_write_lock().unwrap() {
                        wins.fetch_add(1, SeqCst);
                        // Give a previous holder's drop every chance to run late.
                        for _ in 0..50 {
                            std::thread::yield_now();
                        }
                        if !store.writer_thread_is_me() {
                            wrong.fetch_add(1, SeqCst);
                        }
                        drop(lock);
                    }
                }
            });
        });
        assert!(wins.load(SeqCst) > 0, "the spinner never won the lock");
        assert_eq!(
            wrong.load(SeqCst),
            0,
            "a writer held the lock without being marked"
        );
    }

    /// A mid-write fold that is turned away by a running read is not retried by the
    /// next statement: each retry would wait for the gate and the turnstile would hold
    /// new reads back for all of it.
    #[test]
    fn a_refused_mid_write_fold_is_not_retried_by_the_next_statement() {
        let (_dir, store) = store();
        store.set_mid_write_fold_bytes_for_test(8 * 1024);
        let _lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        // Enough WAL, no hold yet: the statements below would fold at once, so first
        // pause the fold with a statement-in-flight stand-in that outlasts its wait.
        let in_flight = store.gate().shared();
        let t = Instant::now();
        for i in 0..200 {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:r{i}', id: 'r{i}', name: 'n', kind: 'Function', file: 'f.rs'}})"
            ))
            .unwrap();
            if store.mid_fold_attempts() >= 1 {
                break;
            }
        }
        assert_eq!(
            store.mid_fold_attempts(),
            1,
            "the large WAL never triggered an attempt"
        );
        let first = t.elapsed();
        // two more statements while it is still being held: no second attempt
        for i in 0..2 {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:q{i}', id: 'q{i}', name: 'n', kind: 'Function', file: 'f.rs'}})"
            ))
            .unwrap();
        }
        assert_eq!(
            store.mid_fold_attempts(),
            1,
            "a refused fold was retried at once"
        );
        assert!(
            first < Duration::from_secs(5),
            "the attempt waited as long as an optional fold ({first:?})"
        );
        drop(in_flight);
    }

    /// `COPY Folder` failing because a folder already exists is the normal
    /// incremental path (`upsert_folders_bulk_conn` falls back to UNWIND on the same
    /// connection): after the wrapper's rollback that connection is outside a
    /// transaction, and the rest of the fallback writes the right rows.
    #[test]
    fn a_folder_copy_that_fails_falls_back_to_unwind_on_the_same_connection() {
        let (_dir, store) = store();
        store
            .upsert_folders_bulk(&["src/a/x.rs", "src/b/y.rs"], crate::graph::Scope::SOLE)
            .unwrap();
        // second pass: the folders exist, COPY Folder fails, the UNWIND path runs
        store
            .upsert_folders_bulk(
                &["src/a/x.rs", "src/b/y.rs", "src/c/z.rs"],
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        assert_eq!(store.open_transactions(), 0);
        let conn = store.connection().unwrap();
        let mut folders = conn.query("MATCH (f:Folder) RETURN count(f)").unwrap();
        assert_eq!(
            folders.next().unwrap()[0].to_string(),
            "4",
            "src, src/a, src/b, src/c"
        );
        let mut edges = conn
            .query("MATCH (:Folder)-[r:CONTAINS_FOLDER]->(:Folder) RETURN count(r)")
            .unwrap();
        assert_eq!(edges.next().unwrap()[0].to_string(), "3");
    }

    /// lbug #1524/#1650: a node COPY that fails or rolls back while the table holds rows
    /// not yet checkpointed loses keys, leaves rolled-back rows behind and corrupts the
    /// heap. `upsert_folders_bulk_conn` fails a `COPY Folder` on purpose on every
    /// incremental pass (the folders exist) and falls back to UNWIND MERGE, which leaves
    /// new Folder rows in the WAL: the NEXT pass's failing COPY then runs over rows that
    /// are not checkpointed. Three passes, each adding a directory, no fold between.
    #[test]
    fn a_failed_folder_copy_over_unfolded_rows_loses_and_leaves_nothing() {
        let (_dir, store) = store();
        store
            .upsert_folders_bulk(&["d1/f.rs"], crate::graph::Scope::SOLE)
            .unwrap(); // COPY succeeds (table empty), commit folds
        store
            .upsert_folders_bulk(&["d1/f.rs", "d2/f.rs"], crate::graph::Scope::SOLE)
            .unwrap(); // COPY fails; MERGE adds d2 (unfolded)
        store
            .upsert_folders_bulk(
                &["d1/f.rs", "d2/f.rs", "d3/f.rs"],
                crate::graph::Scope::SOLE,
            )
            .unwrap(); // COPY fails over the unfolded d2
        let conn = store.connection().unwrap();
        for id in ["d1", "d2", "d3"] {
            let mut r = conn
                .query(&format!("MATCH (f:Folder {{id: '{id}'}}) RETURN count(f)"))
                .unwrap();
            assert_eq!(
                r.next().unwrap()[0].to_string(),
                "1",
                "Folder {id} lost or duplicated"
            );
        }
        let mut all = conn
            .query("MATCH (f:Folder) RETURN f.id ORDER BY f.id")
            .unwrap();
        let ids: Vec<String> = all.by_ref().map(|row| row[0].to_string()).collect();
        assert_eq!(ids, ["d1", "d2", "d3"], "rows left behind or missing");
    }

    /// The same failure, through the wrapper's own protection (rows written by UNWIND,
    /// then a `COPY` repeating one key): the wrapper folds first, so the failed COPY
    /// finds its rows checkpointed. Several rounds, each with a new unfolded row, and
    /// the listing is checked after every one. Without the fold-first this loses keys
    /// (the Folder written by the previous round's MERGE).
    #[test]
    fn a_copy_that_repeats_a_key_leaves_unfolded_rows_intact() {
        let (dir, store) = store();
        let conn = store.connection().unwrap();
        let mut expected: Vec<String> = Vec::new();
        for round in 0..6 {
            let id = format!("r{round}");
            conn.query(&format!(
                "MERGE (d:Folder {{id: '{id}'}}) ON CREATE SET d.name = '{id}', d.path = '{id}'"
            ))
            .unwrap();
            expected.push(id.clone());
            // repeats the first folder, and brings one new one that must not survive
            let file = csv(
                &dir,
                &format!("f{round}.csv"),
                &format!("r0,r0,r0\nnew{round},new{round},new{round}\n"),
            );
            let err = conn
                .query(&format!("COPY Folder (id, name, path) FROM '{file}'"))
                .map(|_| ())
                .expect_err("a repeated key fails the COPY");
            assert!(
                err.to_string().contains("duplicated primary key")
                    || err.to_string().contains("Copy exception"),
                "{err}"
            );
            let mut all = conn
                .query("MATCH (f:Folder) RETURN f.id ORDER BY f.id")
                .unwrap();
            let ids: Vec<String> = all.by_ref().map(|row| row[0].to_string()).collect();
            let mut want = expected.clone();
            want.sort();
            assert_eq!(ids, want, "round {round}: rows lost or left behind");
        }
    }

    /// A latched handle refuses every COPY FROM, whatever the WAL holds (an empty WAL
    /// included: the COPY's commit would force the very checkpoint the latch prevents),
    /// and the refusal never reads as "committed": its text must not match lbug's
    /// post-commit marker, or a COPY that never ran would be reported durable and its
    /// rows neither retried nor sent to the UNWIND fallback.
    #[test]
    fn a_latched_handle_refuses_a_copy_and_the_refusal_is_not_a_committed_write() {
        let (dir, store) = store();
        let db = dir.path().join(crate::graph::names::STEM);
        store
            .checkpoint_now_waiting(&db, FoldWait::Bounded(Duration::from_secs(5)))
            .unwrap(); // the WAL is now empty
        store.stop_if_committed_but_fold_failed(
            "Transaction committed successfully, but the post-commit checkpoint failed. \
             The committed data is durable and will be recovered on restart",
        );
        let file = csv(&dir, "e.csv", "v0:a,v0:b\n");
        let conn = store.connection().unwrap();
        let err = conn
            .query(&format!("COPY CALLS () FROM '{file}'"))
            .map(|_| ())
            .expect_err("a latched handle refuses");
        let text = err.to_string();
        assert!(text.contains("COPY not run"), "{text}");
        assert!(
            store.stop_if_committed_but_fold_failed(&text).is_none(),
            "the refusal matched the committed-but-fold-failed marker: {text}"
        );
        assert_eq!(calls(&conn), 0);
        assert_eq!(
            store.open_transactions(),
            0,
            "the refused COPY left a transaction open"
        );
    }

    /// The commit error of a COPY whose forced fold fails is lbug's, passed through
    /// untouched, so the callers that classify it by text still can.
    #[test]
    fn a_commit_error_reaches_the_caller_unchanged_for_classification() {
        let (_dir, store) = store();
        let conn = store.connection().unwrap();
        let err = conn
            .query("COMMIT")
            .map(|_| ())
            .expect_err("nothing to commit");
        assert_eq!(
            err.to_string(),
            "Query execution failed: No active transaction for COMMIT."
        );
        let stop = store.stop_if_committed_but_fold_failed(
            "Transaction committed successfully, but the post-commit checkpoint failed. \
             The committed data is durable and will be recovered on restart",
        );
        assert!(stop.is_some());
    }
}
