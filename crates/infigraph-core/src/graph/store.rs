use super::rows::Rows;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::gated::GatedConnection;
use anyhow::{Context, Result};
use kuzu::{Connection, Database, SystemConfig};

use super::schema::{CREATE_SCHEMA, MIGRATIONS};
use super::scope::Scope;
use super::store_util::escape;
use crate::lockfile::{self, LockFile};

/// RAII guard for exclusive write access to the graph store.
/// Holds an advisory file lock on `<db_path>.lock` with an identity
/// payload (see `crate::lockfile`).
#[derive(Debug)]
pub struct WriteLock {
    /// Which thread holds this lock, for the mid-write fold (see
    /// [`GraphStore::fold_if_mid_write_wal_is_large`]). Set by `GraphStore`'s
    /// lock methods; a lock the open path takes is not marked.
    ///
    /// DECLARED BEFORE `_guard` on purpose: fields drop in declaration order, so
    /// the mark is cleared while the file lock is still held. The other way
    /// round, the next writer could take the lock and mark itself in the gap, and
    /// this lock's `WriterMark::drop` would then wipe THAT writer's mark, so it
    /// never folds mid-write (and with lbug's own threshold off, nothing else
    /// would during a long import).
    _mark: Option<WriterMark>,
    _guard: LockFile,
}

impl Drop for WriteLock {
    /// Clear the mark first, whatever the field order: the file lock is released only
    /// after this body returns (fields drop afterwards), so no other writer can have
    /// marked itself yet and this can never wipe a successor's mark.
    fn drop(&mut self) {
        self._mark = None;
    }
}

/// Clears the store's "this thread holds the write lock" note when the lock goes.
#[derive(Debug)]
struct WriterMark(std::sync::Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>);

impl Drop for WriterMark {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Role string stamped into the graph write lock's identity payload.
const GRAPH_WRITE_ROLE: &str = "graph-write";

/// Default wait budget for the graph write lock. Individual write calls
/// are short; 30s of waiting means something is wedged — surface it.
const GRAPH_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait budget for `open_read_only_or_degrade`'s lock-then-recheck step
/// before quarantining a dead-holder graph. Shorter than
/// `GRAPH_WRITE_TIMEOUT`: this runs on read paths (MCP tool calls, CLI
/// reads) that callers expect to be responsive, and a concurrent rebuild
/// finishing within this window is the only case that changes the outcome
/// -- past it, quarantining under the original (pre-lock) evidence is
/// still correct, just delayed by however long the wait took.
const QUARANTINE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl WriteLock {
    fn acquire(lock_path: &Path) -> Result<Self> {
        Self::acquire_with_timeout(lock_path, GRAPH_WRITE_TIMEOUT)
    }

    fn acquire_with_timeout(lock_path: &Path, timeout: std::time::Duration) -> Result<Self> {
        let guard = lockfile::acquire(lock_path, GRAPH_WRITE_ROLE, timeout)?;
        Ok(Self {
            _mark: None,
            _guard: guard,
        })
    }

    fn try_acquire(lock_path: &Path) -> Result<Option<Self>> {
        Ok(
            lockfile::try_acquire(lock_path, GRAPH_WRITE_ROLE)?.map(|guard| Self {
                _guard: guard,
                _mark: None,
            }),
        )
    }
}

/// Marker error: the graph's on-disk state failed integrity recovery (e.g.
/// WAL replay). Downcast target for callers that route to quarantine
/// (DESIGN-hardening.md R3.1) instead of scanning damaged pages.
///
/// Exists because a tolerant read-only open used to serve a torn base image
/// over a corrupt WAL instead of erroring — the 2026-07-19 incident stayed
/// latent for a day until scans over the torn graph segfaulted.
#[derive(Debug)]
pub struct GraphCorruption {
    pub detail: String,
}

impl std::fmt::Display for GraphCorruption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "graph corruption detected: {}", self.detail)
    }
}

impl std::error::Error for GraphCorruption {}

/// The open was refused because the probe that decides a graph (after an
/// earlier opener died inside the open) could not decide: its child was
/// killed, could not start, or ran out of time. Nothing is known to be wrong
/// with the graph, and nothing was quarantined.
///
/// Not a fault, and not retried in place: the caller refuses this open and
/// leaves the death record for the next open to ask again. Built in one
/// place, and found anywhere in an error's chain by [`is_undecided_open`],
/// so context wrapped around it cannot hide it.
#[derive(Debug)]
pub struct UndecidedOpen {
    pub graph: String,
}

impl std::fmt::Display for UndecidedOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the graph {} could not be checked just now: the probe that decides it gave no \
             verdict (killed, could not start, ran past its time budget, or failed for a \
             reason that is not the graph's -- its `[graph] probe of` line says which), so \
             nothing was decided and it was NOT quarantined",
            self.graph
        )
    }
}

impl std::error::Error for UndecidedOpen {}

/// Whether `err` is, or wraps, an [`UndecidedOpen`].
pub fn is_undecided_open(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<UndecidedOpen>().is_some())
}

/// Reason a read was served from something other than the live graph.
#[derive(Debug, Clone)]
pub enum DegradeReason {
    /// The live graph had a dead-holder WAL and was quarantined; this read
    /// was served from the most recent cleanly-retired graph instead, while
    /// a rebuild has been signaled to the daemon coordinator in the
    /// background. Callers should surface a staleness banner naming
    /// `snapshot_path`'s age.
    PreCrashSnapshot {
        snapshot_path: PathBuf,
        dead_pid: u32,
    },
}

/// Minimum plausible size of a Kuzu database file. A freshly created
/// database is at least one page (4 KiB); anything smaller is a
/// truncated/corrupt file that Kuzu's own parser cannot be trusted with.
const MIN_DB_FILE_SIZE: u64 = 4096;

/// Preflight check before handing a path to `kuzu::Database::new`.
///
/// A truncated or corrupt database file can make Kuzu's parser read a bogus
/// size field and request a huge allocation, which aborts the whole process
/// on some platforms (observed on Linux) or segfaults later at read time
/// (observed on macOS) — before any `Result` exists to catch it. Rejecting
/// obviously-invalid files here turns that abort into a normal error that
/// callers' wipe-and-rebuild recovery (`CodeIndex::init`, `DocIndex::init`)
/// already handles.
///
/// A missing path (fresh create) and a directory (legacy on-disk layout)
/// are both fine.
pub fn validate_db_file(path: &Path) -> Result<()> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        // Doesn't exist yet — fresh create.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // Permission errors etc. are real problems — don't mask them as
        // "fresh create" or Kuzu will fail later with a worse message.
        Err(e) => {
            return Err(e)
                .with_context(|| format!("read database metadata for {}", path.display()));
        }
    };
    if meta.is_dir() {
        return Ok(()); // legacy directory layout — let Kuzu handle it
    }
    if meta.len() < MIN_DB_FILE_SIZE {
        // A verdict on the file itself, so typed as one: the probe calls a
        // graph corrupt only on `GraphCorruption` (`probe::exit_code_for`).
        return Err(anyhow::Error::new(GraphCorruption {
            detail: format!(
                "database file {} is truncated/corrupt ({} bytes, expected at least {})",
                path.display(),
                meta.len(),
                MIN_DB_FILE_SIZE
            ),
        }));
    }
    Ok(())
}

/// Every WAL-family sibling of the database at `db_path` that currently
/// exists: `<db>.wal` plus the `<db>.wal.*` family.
///
/// Kuzu's on-disk WAL filename APPENDS ".wal" to the full db filename
/// (e.g. "graph" -> "graph.wal", "docs.kuzu" -> "docs.kuzu.wal"). It does
/// NOT replace the extension the way `Path::with_extension` does --
/// `db_path.with_extension("wal")` on an extensioned path like "docs.kuzu"
/// silently computes "docs.wal", a file Kuzu never wrote. Verified
/// empirically (see the Task 5 report on `wipe_graph`) that the real
/// sibling is always `<full filename>.wal`.
pub fn wal_family_paths(db_path: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let wal = PathBuf::from(format!("{}.wal", db_path.display()));
    if wal.exists() {
        found.push(wal);
    }
    if let (Some(parent), Some(name)) = (db_path.parent(), db_path.file_name()) {
        let prefix = format!("{}.wal.", name.to_string_lossy());
        if let Ok(entries) = std::fs::read_dir(parent) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    found.push(e.path());
                }
            }
        }
    }
    found
}

/// Delete every WAL-family sibling of the database at `db_path`.
///
/// Kuzu leaves WAL-family temp siblings (e.g. `<db>.wal.checkpoint`)
/// carrying the OLD database's ID; a leftover one makes a freshly recreated
/// database at the same path *permanently unopenable* ("Database ID ... does
/// not match"). Anything that recreates a database at a path some other
/// database previously occupied must clear the whole family first, or that
/// path is wedged until a human deletes the leftovers by hand.
///
/// Best-effort by design: a sibling that can't be removed is not worth
/// failing the caller over, and the caller's own error handling covers the
/// resulting open failure.
pub fn remove_wal_family(db_path: &Path) {
    for path in wal_family_paths(db_path) {
        let _ = std::fs::remove_file(path);
    }
}

/// The advisory lock path for the database at `db_path`.
///
/// APPENDS ".lock" to the full db filename, the same convention used for
/// the WAL family above (see `wal_family_paths`'s doc comment) -- and for
/// the identical reason: `db_path.with_extension("lock")` *replaces* an
/// existing extension rather than appending, so on an extensioned path like
/// "docs.kuzu" it silently computes "docs.lock" (colliding with an
/// unrelated file) instead of "docs.kuzu.lock", and on a path like
/// "graph.rebuilding" it computes "graph.lock" -- the *same* lock path as
/// the live "graph" database, rather than a lock of its own. For
/// infigraph's extensionless production path (".infigraph/graph"),
/// `with_extension` and append coincide, so this only changes behavior for
/// extensioned db paths.
pub fn db_lock_path(db_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.lock", db_path.display()))
}

/// If `db_path`'s graph shows signs of an unclean shutdown that could make
/// Kuzu's WAL-replay-on-open crash the whole process (R3.1.3,
/// docs/DESIGN-hardening.md §3.1, github.com/pradeepmouli/infigraph#92),
/// returns the dead holder's PID. `None` means it's safe to proceed to
/// `Database::new` as normal.
///
/// Two signals together, deliberately not either alone:
/// - A WAL-family sibling exists (`wal_family_paths`) -- Kuzu did not
///   complete a clean checkpoint before this graph was last closed. This
///   alone is completely routine: a live writer mid-transaction, or a
///   replay that would succeed fine, both leave a WAL sibling in place.
/// - The write lock's recorded holder is confirmed dead (the OS reports no
///   such process running right now). This is what turns "needs replay"
///   (routine) into "the process that would have driven that
///   replay/checkpoint died before finishing it" (suspect) -- observed
///   directly (2026-08-20, three matching macOS crash reports) to crash
///   Kuzu's WAL replay with `SIGBUS` on exactly this on-disk state.
///
/// Requiring both keeps this from flagging the common, harmless case (a
/// live writer's WAL, or a replay that would just work) while still
/// catching the exact scenario that caused #92. A lock file that's absent,
/// empty (cleanly released), or unparseable reads as "can't confirm a dead
/// holder" via `lockfile::read_holder` returning `None`, and does not flag
/// -- conservative by design, since a false positive here means refusing
/// to open a perfectly good graph.
/// Decide whether a failed read-only open means the graph is *damaged* or
/// merely *busy*.
///
/// `open_read_only` refuses a dead-holder WAL before it ever reaches
/// `Database::new`, so a WAL-related failure past that point means the lock
/// holder is either absent or ALIVE. A live writer's uncheckpointed WAL
/// simply is not readable from outside -- a concurrency artifact, not damage.
///
/// This used to return `GraphCorruption` for *any* message mentioning a WAL,
/// while `is_transient_wal_open_race_error` tested essentially the same
/// condition and called it retryable: two predicates, one input, opposite
/// verdicts. Because `GraphCorruption` is the downcast target that routes to
/// quarantine, the corruption reading also meant `infigraph verify` told the
/// user to rebuild a perfectly healthy graph. Reproduced on sittir
/// 2026-09-02: an idle daemon holding a 690 KB WAL produced "Corrupted wal
/// file. Read out invalid WAL record type." on three consecutive runs;
/// stopping that daemon checkpointed the WAL away and the same untouched
/// file verified 4 PASS / 0 WARN / 0 FAIL.
///
/// The busy wording keeps the "failed to open kuzu db" prefix so
/// `is_transient_wal_open_race_error` still recognises it as retryable.
///
/// Whether the message mentions the WAL is [`mentions_wal`], never a bare
/// substring test: an open failure under `.../walprobe/` or `~/wallet-app/`
/// (a permission error, say) was a corruption verdict because the path
/// contained the letters.
fn classify_read_only_open_failure(msg: String, live_holder: Option<u32>) -> anyhow::Error {
    let lower = msg.to_lowercase();
    if !mentions_wal(&lower) {
        return anyhow::anyhow!(msg);
    }
    // A WAL that is *absent* is never damage -- it is the normal, fully
    // checkpointed state. Kuzu reports this when the file disappears between
    // the open deciding to read it and actually opening it: a checkpoint
    // completing underneath a concurrent reader.
    //
    // Caught in CI as `graph corruption detected: failed to open kuzu db
    // (read-only): IO exception: Cannot open file .../graph.wal: No such file
    // or directory`. Because `GraphCorruption` is the downcast target that
    // routes to quarantine, that verdict would wipe a healthy graph over a
    // file that was removed precisely because the data was safely folded in.
    // The live-holder arm below cannot catch it: a checkpoint that has just
    // finished may leave no live holder at all.
    if lower.contains("no such file or directory") {
        return anyhow::anyhow!(
            "{msg} -- the WAL was removed while this open was in flight (a checkpoint \
             completing under a concurrent reader). This is not corruption: retry."
        );
    }
    match live_holder {
        Some(pid) => anyhow::anyhow!(
            "{msg} -- the graph is held by a live writer (PID {pid}) whose WAL has not been \
             checkpointed yet, so it cannot be read from outside. This is not corruption: \
             retry once the writer is idle (`infigraph ps` / `infigraph watch-status`)."
        ),
        None => anyhow::Error::new(GraphCorruption { detail: msg }),
    }
}

/// Whether a lowercased open error names the WAL as a word: lbug's own
/// wording ("corrupted wal file", "invalid wal record type") or a WAL file
/// (`code.kuzu.wal`, `code.kuzu.wal.checkpoint`). Not the letters inside a
/// name (`walprobe`, `wallet-app`, `my_wal`), and not a path component that
/// starts with them (`/wal/`): a WAL file is always `<graph>.wal`.
fn mentions_wal(lower: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    lower.match_indices("wal").any(|(i, _)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + 3..].chars().next();
        !before.is_some_and(|c| is_word(c) || c == '/') && !after.is_some_and(is_word)
    })
}

/// How a dead WAL holder died, phrased for the refusal message (#146).
///
/// A deliberate hard exit mid-write manufactures exactly the dead-holder
/// state the R3.1.3 guard refuses, and the guard cannot tell it apart from an
/// unexplained death. The rebuild is required either way -- the WAL is still
/// unreplayable -- but "the daemon shut itself down mid-import" reads very
/// differently from "your graph may be corrupt". Empty when nothing was
/// recorded, or when the record names a different process.
fn hard_exit_explanation(db_path: &Path, pid: u32) -> String {
    let Some(exit) = db_path
        .parent()
        .and_then(|dir| crate::recovery::unclean_exit_for_pid(dir, pid))
    else {
        return String::new();
    };
    match exit.phase {
        Some(phase) => format!(
            " -- that process hard-exited on purpose ({}) while writing {phase}, so this is an \
             interrupted write rather than damage",
            exit.reason
        ),
        None => format!(
            " -- that process hard-exited on purpose ({}), so this is an interrupted write \
             rather than damage",
            exit.reason
        ),
    }
}

/// Buffer-pool budget for a read-only open.
///
/// `SystemConfig`'s default is 0, meaning "auto-detect" -- a fraction of
/// system RAM, sized for a long-lived database. Read handles here are the
/// opposite: short-lived and opened per read, because a held read-only
/// `Database` never observes another process's later commits and so cannot
/// be reused (see `DaemonKuzuBackend::open_read`; measured directly -- a
/// cached handle saw 2 distinct values of a symbol the writer renamed on
/// every iteration, where per-read reopening saw 104-121).
///
/// lbug treats `Database` instances as a bounded resource for exactly this
/// reason: its own test config lowers `max_db_size` with the note that it
/// "limits the number of databases which can be open in a single process".
/// Leaving every short-lived reader to claim an auto-sized pool is the same
/// resource class as the "Buffer manager exception: Mmap for size ... failed"
/// failures seen under parallel test runs, and as the buffer-pool exhaustion
/// that killed a daemon before the 0.20.2 bump.
///
/// 256MB is a budget, not a cap on graph size: the pool is a cache over the
/// file, so a larger graph still reads correctly, just with more I/O once
/// the working set exceeds it. The largest graphs on this machine are
/// ~160MB, so a realistic working set still fits entirely.
const READ_ONLY_BUFFER_POOL_BYTES: u64 = 256 * 1024 * 1024;

/// Buffer-pool budget for a WRITE open.
///
/// The write handle used to take `SystemConfig::default()`, and lbug reads a
/// `bufferPoolSize` of 0 as "auto-detect": `main/database.cpp` multiplies
/// physical memory by `BufferPoolConstants::DEFAULT_PHY_MEM_SIZE_RATIO_FOR_BM`,
/// which `common/constants.h` defines as **0.8**. That is a reasonable default
/// for a database process that owns its machine, and a bad one for a watch
/// daemon that shares it with an editor, a compiler and several other daemons.
///
/// It is also, precisely, the runaway: 0.8 x 48GB = 38.4GB on the machine where
/// two daemons were found at ~39GB, each preceded in the log by "buffer pool is
/// full and no memory could be freed". A restarted daemon was measured climbing
/// 160MB -> 4.78GB in 18 minutes on the way there, while two sibling daemons
/// with smaller working sets sat at ~0.3GB and never grew into the pool.
///
/// Like [`READ_ONLY_BUFFER_POOL_BYTES`] this is a budget, not a cap on graph
/// size -- the pool is a cache over the file, so a graph larger than the budget
/// still reads and writes correctly, just with more I/O once the working set
/// exceeds it. 2GB is deliberately roomier than the 256MB read budget, since a
/// write also carries COPY staging and index-build working set, and it is still
/// more than 12x the largest graph on this machine (~160MB).
///
/// Override with [`WRITE_BUFFER_POOL_ENV`] for a genuinely large repository on
/// a machine that can afford it.
const WRITE_BUFFER_POOL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Override for [`WRITE_BUFFER_POOL_BYTES`], in megabytes.
const WRITE_BUFFER_POOL_ENV: &str = "INFIGRAPH_WRITE_BUFFER_POOL_MB";

/// Parse [`WRITE_BUFFER_POOL_ENV`]. Pure so it is testable without racing
/// every other test that touches the process environment.
///
/// Anything unparseable or zero falls back to the default rather than reaching
/// lbug, because zero is exactly the value that means "auto-detect" -- a typo
/// in the override must not silently restore the 0.8-of-RAM behaviour this
/// constant exists to prevent.
fn parse_write_buffer_pool(raw: Option<&str>) -> u64 {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u64>() {
            Ok(mb) if mb > 0 => mb.saturating_mul(1024 * 1024),
            _ => WRITE_BUFFER_POOL_BYTES,
        },
        None => WRITE_BUFFER_POOL_BYTES,
    }
}

/// [`WRITE_BUFFER_POOL_BYTES`], with [`WRITE_BUFFER_POOL_ENV`] applied.
fn write_buffer_pool_bytes() -> u64 {
    parse_write_buffer_pool(std::env::var(WRITE_BUFFER_POOL_ENV).ok().as_deref())
}

/// How long a WAL must sit unwritten before the daemon folds it (#149);
/// 0 disables. See `GraphStore::checkpoint_if_idle`.
pub(crate) fn checkpoint_idle_secs(scope: crate::settings_file::ConfigScope<'_>) -> u64 {
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope)
        .checkpoint_idle_secs
}

/// Coordination lock for the checkpoint window (ladybug#666).
///
/// A file of its own, deliberately NOT `graph.lock`. The write lock is held
/// for a whole write operation, and the 2026-07-31 design rejected the
/// ordering fix precisely because a writer keeps its `Database` open for its
/// entire session -- readers waiting on that would wait forever. This lock is
/// held only across the two moments that actually collide: a reader's
/// `Database::new` (shared) and the writer's explicit `CHECKPOINT`
/// (exclusive).
fn checkpoint_lock_path(db_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.ckpt.lock", db_path.display()))
}

/// How long a reader waits for an in-progress checkpoint before opening
/// anyway. Checkpoints are short (the measured collision window is ~15 ms),
/// so this is generous; on expiry the read proceeds unguarded rather than
/// failing, because a wedged writer must not take reads down with it.
const CHECKPOINT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an optional fold waits for running statements before standing down.
const FOLD_GATE_WAIT: std::time::Duration = CHECKPOINT_WAIT;

/// WAL size above which the next write pauses to fold it into the base
/// image. With lbug's own threshold fold switched off
/// ([`CHECKPOINT_THRESHOLD_NEVER`]) this, the mid-write fold
/// ([`MID_WRITE_FOLD_WAL_BYTES`]) and the daemon's idle fold are what bound the
/// WAL: an unbounded WAL is the #100 runaway this codebase already has scars from.
const CHECKPOINT_WAL_BYTES: u64 = 1024 * 1024;

/// A WAL this large, left by a long write that holds the write lock across many
/// autocommit statements, is folded mid-write. lbug's own threshold was this size
/// (16 MiB, `database.h`) before it was raised out of reach.
const MID_WRITE_FOLD_WAL_BYTES: u64 = 16 * 1024 * 1024;

/// How long a mid-write fold waits for running statements before it stands down.
const MID_WRITE_FOLD_GATE_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Minimum gap between mid-write fold attempts, from the end of the last one.
const MID_WRITE_FOLD_RETRY_MS: u64 = 2_000;

/// lbug's auto-checkpoint threshold for this store's writer `Database`: 1 TiB,
/// i.e. never. A checkpoint lbug starts inside a commit cannot take the gate, so
/// the only folds are ours (`checkpoint_now`, and a `COPY FROM`'s forced one, which
/// `GatedConnection` runs under the exclusive gate).
const CHECKPOINT_THRESHOLD_NEVER: i64 = 1 << 40;

/// PID currently holding `lock_path`, if that process is still running.
///
/// The complement of the dead-holder case `unclean_shutdown_wal_holder`
/// reports: used to tell "a writer is mid-transaction" apart from "the graph
/// is damaged" when a read-only open fails.
pub fn live_lock_holder(lock_path: &Path) -> Option<u32> {
    let holder = lockfile::read_holder(lock_path)?;
    lockfile::holder_is_alive(&holder).then_some(holder.pid)
}

/// Pick a live writer from the two signals available, preferring the lock
/// payload and falling back to whoever actually has the database file open.
///
/// Pure so the decision is testable without a live writer to arrange.
/// `file_holders` must already exclude this process and non-infigraph pids --
/// see [`live_graph_writer`].
fn live_graph_writer_from(payload_holder: Option<u32>, file_holders: &[u32]) -> Option<u32> {
    payload_holder.or_else(|| file_holders.first().copied())
}

/// PID of a live writer of `db_path`, if there is one.
///
/// The lock payload is the precise signal, but it is not the only state a
/// live writer can be in. A daemon keeps the database open across its whole
/// session while taking `graph.lock` only around write transactions, and the
/// lockfile blanks the payload on release -- so between transactions the file
/// is open, the WAL is uncheckpointed, and the payload is empty.
///
/// That third state used to read as "no live holder", which
/// [`classify_read_only_open_failure`] turns into `GraphCorruption`: a
/// healthy, actively-served graph reported as damaged. It is the same
/// symptom d6a742f fixed for the payload-names-a-pid case, recurring through
/// the one door that fix left open -- observed live on 2026-09-04, where
/// `lsof` showed the daemon holding a 135MB graph with a 1.2MB uncheckpointed
/// WAL while `graph.lock` was zero bytes.
///
/// `pids_holding_file` is best-effort and returns empty for "unknown" as well
/// as "nobody" (it has no implementation outside Linux/macOS), so this can
/// only ever add confidence that a writer exists -- never prove one absent.
/// Where it cannot tell, behaviour is exactly as before.
fn live_graph_writer(db_path: &Path, lock_path: &Path) -> Option<u32> {
    let payload_holder = live_lock_holder(lock_path);
    if payload_holder.is_some() {
        return payload_holder;
    }
    let me = std::process::id();
    let holders: Vec<u32> = crate::ps::pids_holding_file(db_path)
        .into_iter()
        .filter(|&pid| pid != me && crate::ps::is_infigraph_process(pid))
        .collect();
    live_graph_writer_from(payload_holder, &holders)
}

/// PID of a live process other than this one that holds the graph at
/// `db_path`: its lock payload names it, or it has the file open.
///
/// Unlike [`live_graph_writer`], a payload naming THIS process does not
/// count: the read path stamps its own identity into the lock before it asks
/// whether a dead writer's WAL may be set aside, and must not find itself in
/// the way. Setting a WAL aside under a live writer would discard its
/// committed work, so recovery asks this first.
pub fn other_live_graph_holder(db_path: &Path) -> Option<u32> {
    let me = std::process::id();
    let payload_holder = live_lock_holder(&db_lock_path(db_path)).filter(|&pid| pid != me);
    let holders: Vec<u32> = crate::ps::pids_holding_file(db_path)
        .into_iter()
        .chain(lbug_checkpoint_lock_holders(db_path))
        .filter(|&pid| pid != me && crate::ps::is_infigraph_process(pid))
        .collect();
    live_graph_writer_from(payload_holder, &holders)
}

/// lbug's own checkpoint lock files beside the database at `db_path`. A live
/// process holding either makes every read-only open fail with "checkpoint
/// is in progress" (measured with lbug 0.20: an empty leftover file does
/// not, a held lock on either does), so who has them open is what that error
/// is about. Not infigraph's `ckpt.lock` ([`checkpoint_lock_path`]).
pub fn lbug_checkpoint_lock_paths(db_path: &Path) -> [PathBuf; 2] {
    let db = db_path.display();
    [
        PathBuf::from(format!("{db}.checkpoint.intent.lock")),
        PathBuf::from(format!("{db}.checkpoint.apply.lock")),
    ]
}

/// PIDs (any process, this one included) with one of
/// [`lbug_checkpoint_lock_paths`] open. Best effort, like
/// `ps::pids_holding_file`: empty means "none seen", never proof of none.
pub fn lbug_checkpoint_lock_holders(db_path: &Path) -> Vec<u32> {
    let mut pids: Vec<u32> = lbug_checkpoint_lock_paths(db_path)
        .iter()
        .filter(|p| p.exists())
        .flat_map(|p| crate::ps::pids_holding_file(p))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

pub fn unclean_shutdown_wal_holder(db_path: &Path, lock_path: &Path) -> Option<u32> {
    if wal_family_paths(db_path).is_empty() {
        return None;
    }
    let holder = lockfile::read_holder(lock_path)?;
    if lockfile::holder_is_alive(&holder) {
        return None; // holder is alive -- not our call to intervene
    }
    Some(holder.pid)
}

/// Reads the schema version stamped in `db`'s GraphMeta singleton. 0 =
/// pre-versioning database (missing table/row/column all read as 0).
fn read_stored_schema_version(db: &Database) -> i64 {
    let Ok(conn) = Connection::new(db) else {
        return 0;
    };
    let Ok(result) = conn.query("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version")
    else {
        return 0;
    };
    Rows::from(result)
        .next()
        .and_then(|row| row.first().and_then(|v| v.to_string().parse::<i64>().ok()))
        .unwrap_or(0)
}

/// R8.1 (#85): refuse to touch a database written by a NEWER schema than
/// this binary understands -- "open-and-guess" against a future layout is
/// how silent corruption starts. Runs BEFORE any DDL, so the refusal is
/// side-effect-free. Older/unstamped versions return Ok: the unconditional
/// CREATE/MIGRATIONS pass migrates them forward, exactly as before.
fn refuse_newer_schema(db: &Database, db_path: &Path) -> Result<()> {
    refuse_schema_newer_than(db, db_path, super::schema::SCHEMA_VERSION)
}

/// [`refuse_newer_schema`] for a binary that understands schemas up to `understands`.
fn refuse_schema_newer_than(db: &Database, db_path: &Path, understands: i64) -> Result<()> {
    let stored = read_stored_schema_version(db);
    if stored > understands {
        anyhow::bail!(
            "graph {} {NEWER_SCHEMA_REFUSAL} (schema v{stored}; this binary \
             understands up to v{understands}) -- upgrade infigraph rather than opening it \
             with this version",
            db_path.display(),
        );
    }
    Ok(())
}

// ---- Open-failure classification (R3.1.1) ----
//
// `Database::new` collapses every failure into one stringified error before
// it reaches any caller, so the only way to tell "not corruption -- leave the
// file alone" from "durably unopenable" is the text. These are the classes
// every wipe-on-open-failure path (`CodeIndex::init`, `DocIndex::init`,
// `open_combined_graph`, the combined-docs generation) must recognise BEFORE
// taking a destructive branch. They live here, next to the open itself,
// precisely so that each of those paths does not grow its own partial list
// (#143 found two that had none at all).

/// Kuzu's IO-layer error for "another process holds this database's lock"
/// (see docs.ladybugdb.com/concurrency) is lock contention, not corruption.
/// This was previously indistinguishable from genuine corruption, so a
/// second `infigraph` process opening a graph while a watcher already had
/// it open would trigger `wipe_graph`, destroying the watcher's live data.
pub fn is_lock_contention_error(err: &anyhow::Error) -> bool {
    says_the_graph_is_held(&err.to_string())
}

fn says_the_graph_is_held(text: &str) -> bool {
    text.contains(LOCK_CONTENTION_MESSAGE) || text.contains(ALREADY_OPEN_HERE_MESSAGE)
}

/// The kuzu text of a lock-contention failure, the one copy of it.
pub const LOCK_CONTENTION_MESSAGE: &str = "Could not set lock on file";

/// lbug's refusal of a second read-write `Database` on a file this process
/// already has open: the same contention, with this process as the holder.
const ALREADY_OPEN_HERE_MESSAGE: &str = "it is already open in this process";

/// `is_lock_contention_error` over the whole chain. `CodeIndex::init` wraps
/// the lock error in context, which `to_string()` does not show, so the
/// daemon's open path asks this one.
pub fn lock_contention_in_chain(err: &anyhow::Error) -> bool {
    says_the_graph_is_held(&format!("{err:#}"))
}

/// A `Database::new` open failure (`"failed to open kuzu db"` /
/// `"failed to open kuzu db (read-only)"`, `GraphStore::open`/`open_read_only`'s
/// own wrapping) that mentions the WAL. Distinct from `unclean_shutdown_wal_holder`'s
/// deliberately different-worded dead-holder bail ("...unreplayed WAL from
/// process {pid}, which is no longer running...", raised *before* `Database::new`
/// is ever called) -- that one is genuine, already-diagnosed corruption and must
/// not retry.
///
/// A live writer actively checkpointing/rotating the WAL can make a
/// concurrent read-only open transiently fail this way (observed: "Runtime
/// exception: Corrupted wal file. Read out invalid WAL record type." against
/// a graph `doctor` calls healthy moments later, with a live write-lock
/// holder) -- retrying briefly lets that resolve instead of hard-failing
/// (or, on the write path, escalating straight to a wipe-and-rebuild) on
/// what may just be a race.
pub fn is_transient_wal_open_race_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("failed to open kuzu db") && mentions_wal(&msg.to_lowercase())
}

/// lbug's `DatabaseHeader` refusal for a data file stamped with a storage
/// version this build cannot read ("Trying to read a database file with a
/// different version. Database file version: N, Current build storage
/// version: M"). `Database::new` raises it on any non-empty file (via
/// `Checkpointer::readCheckpoint`), so it arrives through the same "failed
/// to open ... kuzu db" wrapping as every other open failure. It is neither
/// transient nor corruption: the database was written by an `infigraph` on
/// a different lbug version (typically a stale binary still on the old one,
/// or a file left behind by a newer install) and this process simply cannot
/// read it. Wiping it would destroy a perfectly good database and serve an
/// empty one back as healthy (#140).
pub fn is_storage_version_mismatch_error(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains("Trying to read a database file with a different version")
}

/// Every open failure that must never trigger a wipe or quarantine: the
/// file is either busy, mid-race with a live writer, or written on a lbug
/// version this build cannot read. The single guard for callers whose only
/// choices are "refuse" or "destroy and rebuild" (`DocIndex::init`,
/// `open_combined_graph`); `CodeIndex::init` distinguishes the classes
/// itself because it retries the transient one.
pub fn open_failure_is_not_corruption(err: &anyhow::Error) -> bool {
    open_failure_is_not_a_fault(err)
        || is_storage_version_mismatch_error(err)
        || is_refused_open(err)
}

/// An open this build turns away by rule, with the file whole and readable: a graph a
/// newer build wrote ([`refuse_newer_schema`]), or a store of several views met by a
/// caller that names none (`views::SeveralViews`), or a root that has no view in a
/// graph worktrees share and gets none from this open (`views::is_view_refusal`).
/// Or a graph this process still has open on a handle that is being let go
/// (`shared::HeldRetired`): the answer does change, but only once other threads of this
/// process have acted, so the caller comes back to it and nothing waits here.
/// Never retried, since the answer cannot change, and never recovered from, since
/// nothing is wrong with the file.
pub fn is_refused_open(err: &anyhow::Error) -> bool {
    super::views::is_several_views(err)
        || super::views::is_view_refusal(err)
        || super::shared::is_held_retired(err)
        || err
            .chain()
            .any(|e| e.to_string().contains(NEWER_SCHEMA_REFUSAL))
}

/// The words [`refuse_schema_newer_than`] refuses with, which [`is_refused_open`] finds.
const NEWER_SCHEMA_REFUSAL: &str = "was written by a newer infigraph";

/// An open failure that is not a fault. Two lists, and they point at each
/// other: [`is_transient_open_error`] is retried in place, and
/// [`is_undecided_open`] is not retried at all (its probe is the expensive
/// part, and asking again in the same call decides nothing). Every "is this a
/// fault?" and "is this corruption?" decision goes through this one function.
pub fn open_failure_is_not_a_fault(err: &anyhow::Error) -> bool {
    is_transient_open_error(err) || is_undecided_open(err)
}

/// lbug refuses a read-only open while a writer's checkpoint is running
/// ("Cannot open database in read-only mode while checkpoint is in
/// progress. Please retry later.") -- its own retry-later signal. Seen on
/// sittir (2026-09-02) right after the daemon accepted a write: every
/// post-write read-only open in `infigraph index` failed on it, including
/// the registration step.
pub fn is_checkpoint_in_progress_error(err: &anyhow::Error) -> bool {
    let text = err.to_string();
    // lbug 0.23 says "recovery is pending" where 0.20 said "is in progress".
    text.contains("checkpoint recovery is pending") || text.contains("checkpoint is in progress")
}

/// The one list of open failures worth retrying in place: another process
/// holds the file lock, a live writer is mid-checkpoint, or the WAL is being
/// rotated under a concurrent open. Every retry loop consults this, never its
/// parts. The other list is [`is_undecided_open`], which is deliberately not
/// retried in place; [`open_failure_is_not_a_fault`] is both together.
pub fn is_transient_open_error(err: &anyhow::Error) -> bool {
    is_lock_contention_error(err)
        || is_checkpoint_in_progress_error(err)
        || is_transient_wal_open_race_error(err)
}

/// Context line for a lock-contention open failure, naming the holder
/// when the OS can tell us (see `lock_probe::describe_lock_holder`).
pub fn lock_contention_context(db_path: &Path) -> String {
    format!(
        "{} is locked by another infigraph process ({}) -- not corrupted, so it was left \
         untouched. Run `infigraph ps` / `infigraph watch-status` or try again in a moment.",
        db_path.display(),
        super::lock_probe::describe_lock_holder(db_path, super::lock_probe::ProbeFor::Write)
    )
}

/// Context line for an open refused by contention, saying whose handle it is.
pub fn open_contention_context(err: &anyhow::Error, db_path: &Path) -> String {
    if err.to_string().contains(ALREADY_OPEN_HERE_MESSAGE) {
        format!(
            "{} is already open in this process -- not corrupted, so it was left untouched",
            db_path.display()
        )
    } else {
        lock_contention_context(db_path)
    }
}

/// Context line for a storage-version refusal. lbug's own message (kept as
/// the cause) already names both versions; this adds which build is
/// speaking, that nothing was touched, and the two ways out.
pub fn storage_version_mismatch_context(db_path: &Path) -> String {
    format!(
        "{} was written on a different lbug storage version than this build (v{}) can read \
         -- not corrupted, so it was left untouched. Every process touching this project must \
         run the same installed infigraph build (`infigraph doctor` / `infigraph ps` show mixed \
         builds); to rebuild on this build's version instead, run `infigraph rebuild`.",
        db_path.display(),
        kuzu::get_storage_version()
    )
}

/// Context line for any [`open_failure_is_not_corruption`] failure, so a
/// caller that refuses instead of wiping explains *why* the file was left
/// alone in the same words `CodeIndex::init` uses.
pub fn non_corruption_open_context(err: &anyhow::Error, db_path: &Path) -> String {
    if is_lock_contention_error(err) {
        open_contention_context(err, db_path)
    } else if is_checkpoint_in_progress_error(err) {
        format!(
            "{} is being checkpointed by a live writer -- not corrupted, so it was left \
             untouched; retry in a moment.",
            db_path.display()
        )
    } else if is_storage_version_mismatch_error(err) {
        storage_version_mismatch_context(db_path)
    } else {
        format!(
            "{} failed to open on what looks like a transient WAL race with a live writer -- \
             not corrupted, so it was left untouched; try again in a moment",
            db_path.display()
        )
    }
}

/// Read-write `Database`s this process holds on each graph file, for [`rw_database_stats`]. A
/// process holds exactly one per file (#149): a second handle cannot see the first's uncommitted
/// WAL, and a checkpoint one makes is invisible to the other, whose next scan can read a torn
/// view of the file (a watcher with two of them died in `optimisticRead`). The counts are the
/// invariant made observable, for the tests that guard it.
static RW_DATABASES: std::sync::Mutex<Option<HashMap<PathBuf, RwDatabaseStats>>> =
    std::sync::Mutex::new(None);

/// What this process has done with read-write `Database`s on one graph file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RwDatabaseStats {
    /// Open now.
    pub open_now: usize,
    /// The most that were open at once.
    pub most_at_once: usize,
    /// Opened in all, closed ones included.
    pub opened: usize,
}

fn rw_database_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// This process's read-write `Database` counts for the graph file at `path`; all zero for a file
/// it never opened for writing.
pub fn rw_database_stats(path: &Path) -> RwDatabaseStats {
    let guard = RW_DATABASES.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|m| m.get(&rw_database_key(path)).copied())
        .unwrap_or_default()
}

fn note_rw_database_opened(path: &Path) -> PathBuf {
    let key = rw_database_key(path);
    let mut guard = RW_DATABASES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard
        .get_or_insert_with(HashMap::new)
        .entry(key.clone())
        .or_default();
    entry.open_now += 1;
    entry.opened += 1;
    entry.most_at_once = entry.most_at_once.max(entry.open_now);
    key
}

/// One read-write `Database` counted in [`rw_database_stats`] for as long as it lives. It is a
/// FIELD of [`GraphStore`], declared right after `db`, because fields drop in declaration order:
/// the count falls only after the `Database` has closed, close-time checkpoint included, which is
/// the window the invariant is about. A `Drop` impl on the store itself would run before any
/// field.
struct RwDatabaseGuard(PathBuf);

impl RwDatabaseGuard {
    fn new(path: &Path) -> Self {
        Self(note_rw_database_opened(path))
    }
}

impl Drop for RwDatabaseGuard {
    fn drop(&mut self) {
        let mut guard = RW_DATABASES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.as_mut().and_then(|m| m.get_mut(&self.0)) {
            entry.open_now = entry.open_now.saturating_sub(1);
        }
    }
}

/// Persistent graph store backed by Kuzu.
pub struct GraphStore {
    db: Database,
    /// Counts this store in [`rw_database_stats`] while its `Database` is open; `None` for a
    /// read-only one. Must stay directly after `db` (see [`RwDatabaseGuard`]).
    _rw_guard: Option<RwDatabaseGuard>,
    lock_path: PathBuf,
    /// This store's own database file. NOT derivable from `lock_path`:
    /// `db_lock_path("graph.rebuilding")` deliberately resolves to the same
    /// `graph.lock` as `graph` does, so a full reindex building at the side
    /// path shares the canonical lock. Growth checks must measure *this*
    /// file rather than the canonical `graph` name (#156) -- otherwise a
    /// rebuild is measured against the bloated graph it is about to
    /// discard, and the documented remedy for a latched breaker cannot run.
    db_path: PathBuf,
    /// Why a `CHECKPOINT` on this `Database` failed, once one has (#166).
    /// Latched for the handle's lifetime: see [`FoldError::Disabled`].
    fold_failure: std::sync::OnceLock<String>,
    /// Set by a holder that found this handle must not be used again, for
    /// the others that hold it: see [`GraphStore::retire`].
    retired: std::sync::atomic::AtomicBool,
    /// No checkpoint runs while another statement executes on this `Database`
    /// (see [`super::gate`]); every connection this store hands out goes through it.
    gate: super::gate::FoldGate,
    /// Manual transactions open on this store's connections (a `BEGIN` not yet
    /// answered by `COMMIT`/`ROLLBACK`/drop). Nonzero means a fold would make
    /// lbug wait for a write transaction while holding the gate exclusive, and
    /// a writer's next statement is blocked on the gate: the fold stands down.
    open_txs: std::sync::atomic::AtomicUsize,
    /// The thread holding this store's `WriteLock`, if any: only that thread's
    /// statements may start a mid-write fold, since any other thread may hold a
    /// transaction this fold would wait on.
    writer_thread: std::sync::Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
    /// Whether this graph's tables had the `views` column when it was opened: always for a
    /// writer, which migrates on open, and for a reader only when a writer of this schema
    /// has opened the graph before. See [`GraphStore::sole_scope`].
    has_views: bool,
    /// Whether this graph keys its file rows by `vkey` (`graph::view_map`): set like
    /// `has_views`, from the schema the graph was stamped with.
    has_keys: bool,
    /// Each view's paths and the form of their hashes that their keys carry, for views
    /// some statement has named a key in. A view is loaded from its `Module` rows the
    /// first time, and after that changed by the writes that commit on this store.
    key_maps: std::sync::RwLock<std::collections::HashMap<u8, super::view_map::ViewMap>>,
    /// Counts the changes made to `key_maps`, so that a load that read the rows before a
    /// change and would publish after it is thrown away.
    key_epoch: std::sync::atomic::AtomicU64,
    /// Whether the store holds several views, once asked (`view_share`).
    pub(super) several_views: std::sync::Mutex<Option<bool>>,
    /// Moves whenever that answer is dropped, so one read before the drop is not kept.
    pub(super) views_epoch: std::sync::atomic::AtomicU64,
    /// When a mid-write fold was last attempted (unix ms), to rate-limit retries.
    last_mid_fold_ms: std::sync::atomic::AtomicU64,
    /// WAL size at which a long write folds mid-write; [`MID_WRITE_FOLD_WAL_BYTES`]
    /// except in tests.
    mid_write_fold_bytes: std::sync::atomic::AtomicU64,
    /// Mid-write fold attempts made (tests assert a refused one is not retried at once).
    mid_fold_attempts: std::sync::atomic::AtomicU64,
}

/// How long a fold waits for running statements to finish.
pub(super) enum FoldWait {
    /// Up to this long, then [`FoldError::Busy`]: an optional fold stands down.
    Bounded(std::time::Duration),
    /// As long as it takes: a fold a `COPY FROM` needs first (its own `COMMIT`
    /// waits the same way). Not `Duration::MAX`, which overflows `Instant + Duration`.
    Mandatory,
}

/// Why a `COPY FROM` was not run: the WAL could not be folded first. A node COPY that
/// fails or rolls back over rows that are not checkpointed loses keys and corrupts
/// the heap (lbug #1524/#1650), so a COPY with no fold behind it does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyRefusal {
    Busy,
    Guarded,
    Disabled,
    Failed,
}

impl CopyRefusal {
    /// The error text: FIXED, never built from the fold's own error. A latched handle
    /// keeps lbug's "post-commit checkpoint failed" message, and
    /// `is_committed_but_fold_failed` matches that text: embedded here, a COPY that never
    /// ran would be reported as durable and neither retried nor sent to a fallback.
    pub(crate) fn message(self) -> String {
        let category = match self {
            Self::Busy => "busy",
            Self::Guarded => "guarded",
            Self::Disabled => "disabled",
            Self::Failed => "failed",
        };
        format!("COPY not run: the pending WAL could not be folded first ({category}); nothing was written")
    }
}

/// Why [`GraphStore::checkpoint_now`] did not fold.
#[derive(Debug)]
pub(crate) enum FoldError {
    /// Another process holds the checkpoint window. Transient.
    Busy(anyhow::Error),
    /// Folding now would do harm: the graph is already refusing growth, or
    /// the volume lacks the headroom a fold needs. A fold writes WAL pages
    /// into the base image, and the one that hit ENOSPC mid-write on sittir
    /// left a WAL the next open called corrupt, quarantining the graph.
    Guarded(String),
    /// A `CHECKPOINT` on this handle already failed, so it will not issue
    /// another. Doing so is how the process dies: ladybug#924's post-cap
    /// `CHECKPOINT` segfaulted mid-fold and left the file unopenable, and
    /// an explicit `CHECKPOINT` after a failed automatic one SIGBUS'd in a
    /// local reproduction. Only a fresh `Database` recovers.
    Disabled(String),
    /// The `CHECKPOINT` itself failed; this handle is now `Disabled`.
    Failed(String),
}

impl std::fmt::Display for FoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(e) => write!(f, "checkpoint window busy: {e}"),
            Self::Guarded(why) => write!(f, "fold skipped: {why}"),
            Self::Disabled(why) => write!(
                f,
                "fold disabled on this handle after an earlier failure ({why}); \
                 reopen the graph to fold again"
            ),
            Self::Failed(e) => write!(f, "checkpoint failed: {e}"),
        }
    }
}

/// Whether a failed `CHECKPOINT` only found the database busy.
///
/// lbug waits for active transactions to leave before folding and gives up
/// with "Timeout waiting for active write transactions to leave the system
/// before checkpointing" (or "read transactions"): a writer mid-transaction,
/// not a damaged handle. Latching that as a failure would reopen a healthy
/// graph just because a write was in progress. Matched on lbug's text
/// because it raises no distinct error kind -- the same approach as
/// `is_storage_version_mismatch_error`.
fn is_transient_checkpoint_failure(message: &str) -> bool {
    message.contains("Timeout waiting for active")
}

/// Whether a failed statement was in fact committed, and only lbug's
/// post-commit auto-checkpoint failed: "Transaction committed successfully,
/// but the post-commit checkpoint failed. The committed data is durable
/// ...". lbug raises it after publishing the commit. Matched on text for the
/// same reason as [`is_transient_checkpoint_failure`].
fn is_committed_but_fold_failed(message: &str) -> bool {
    message.contains("post-commit checkpoint failed")
}

/// What [`GraphStore::checkpoint_if_idle`] did.
#[derive(Debug)]
pub(crate) enum IdleFold {
    /// No WAL, a still-busy one, or idle folding is disabled.
    NotDue,
    Folded,
    NotFolded(FoldError),
}

impl GraphStore {
    /// Open or create a Kuzu database at the given path.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_lock_timeout(path, GRAPH_WRITE_TIMEOUT)
    }

    /// Open with a caller-chosen wait budget for the schema-init write lock.
    pub fn open_with_lock_timeout(path: &Path, timeout: std::time::Duration) -> Result<Self> {
        Self::open_with_recovery(
            path,
            timeout,
            &crate::quarantine::try_recover_by_setting_wal_aside,
        )
    }

    /// [`Self::open_with_lock_timeout`] with the recovery after an opener's
    /// death injected: the real one probes in a child process, which a test
    /// binary must never spawn (see `probe::PROBE_CAPABLE`).
    #[doc(hidden)]
    pub fn open_with_recovery(
        path: &Path,
        timeout: std::time::Duration,
        recover: &dyn Fn(&Path, &str) -> crate::quarantine::WalRecovery,
    ) -> Result<Self> {
        Self::open_shaped(path, timeout, recover, true)
    }

    /// Open a graph whose tables, where this open creates them, are keyed by `id`: a
    /// combined graph. Its rows are copies made in one pass from the graphs of a group,
    /// under ids that carry the repository's name; no worktree shares it and no file
    /// version is written into it twice, so it has nothing to key by.
    pub fn open_keyed_by_id(path: &Path) -> Result<Self> {
        Self::open_shaped(
            path,
            GRAPH_WRITE_TIMEOUT,
            &crate::quarantine::try_recover_by_setting_wal_aside,
            false,
        )
    }

    fn open_shaped(
        path: &Path,
        timeout: std::time::Duration,
        recover: &dyn Fn(&Path, &str) -> crate::quarantine::WalRecovery,
        keyed_when_new: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A graph stored under the previous name is renamed before anything
        // else looks at the path: this open must never create a second one.
        super::migrate::before_open(path)?;
        validate_db_file(path)?;
        let lock_path = db_lock_path(path);
        if let Some(pid) = unclean_shutdown_wal_holder(path, &lock_path) {
            let explanation = hard_exit_explanation(path, pid);
            anyhow::bail!(
                "graph {} has an unreplayed WAL from process {pid}, which is no longer \
                 running (unclean shutdown){explanation} -- refusing to open it directly since \
                 WAL replay in this state has crashed the whole process before (see \
                 github.com/pradeepmouli/infigraph#92); run `infigraph rebuild` to rebuild",
                path.display()
            );
        }
        // A probe child is the one asked whether this file opens: it must
        // neither be judged by, nor leave, the record of earlier deaths.
        let window = match path.parent() {
            Some(dir) if std::env::var_os(crate::probe::PROBE_ENV).is_none() => {
                crate::recovery::settle_open_deaths(
                    dir,
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                    recover,
                )?;
                Some(crate::recovery::OpenWindow::enter(dir))
            }
            _ => None,
        };
        let db = {
            // Opening replays the WAL and may checkpoint -- transaction-
            // manager code with no Rust frame above it to catch anything.
            let _phase = crate::write_phase::enter(&"open graph (WAL replay)", 0);
            Database::new(
                path,
                // The buffer-pool budget keeps a shared machine's daemon out
                // of lbug's 0.8-of-physical-RAM auto-detect (two daemons were
                // found at ~39GB); `buffer pool is full and no memory could
                // be freed` showed up again in the 2026-09-09 incident, so
                // dropping it would re-open that runaway.
                //
                // Automatic checkpointing stays ON, deliberately, and this is
                // a correction to ca6cfde. That branch disabled it so every
                // fold would happen inside `checkpoint_now`'s exclusive
                // window, closing the ladybug#666 race where a reader's
                // `Database::new` racing a fold segfaults (measured at 13-15
                // ms across three runs). But with it off, the ONLY folds are
                // `checkpoint_if_wal_large` (next write, and only past 1MB)
                // and the daemon's idle fold -- so a short-lived non-daemon
                // writer that commits under 1MB and exits leaves its data in
                // an unfolded WAL, invisible to every new read-only open.
                // `full_reindex_replies_with_an_error_and_leaves_the_old_
                // graph_untouched_when_the_registry_build_fails` catches
                // exactly that: it fails with `auto_checkpoint(false)` and
                // passes with it on. Folding on `Drop` is not the way out --
                // a `TransactionManagerException` reaching `std::terminate`
                // from a destructor is precisely #132's abort class.
                //
                // So the ladybug#666 race stays open (it is pre-existing, and
                // tracked separately); losing committed data from readers
                // would not be.
                //
                // What is off is lbug's own THRESHOLD fold: `checkpoint_threshold`
                // is 1 TiB (`CHECKPOINT_THRESHOLD_NEVER`), because a checkpoint
                // lbug starts inside a commit cannot take the read/checkpoint gate
                // (`graph::gate`) and a reader scanning a column while one runs
                // dies in `optimisticRead`. A write that holds the lock across many
                // statements folds itself (`fold_if_mid_write_wal_is_large`), a
                // write path folds a 1 MiB WAL when it takes the lock, the daemon
                // folds an idle one, and a `COPY FROM`'s forced fold runs under the
                // exclusive gate (`GatedConnection`).
                crate::pools::lbug_config(
                    SystemConfig::default()
                        .buffer_pool_size(write_buffer_pool_bytes())
                        .auto_checkpoint(true)
                        .checkpoint_threshold(CHECKPOINT_THRESHOLD_NEVER),
                ),
            )
            .map_err(|e| anyhow::anyhow!("failed to open kuzu db: {e}"))?
        };
        if let Some(window) = window {
            window.opened();
        }
        refuse_newer_schema(&db, path)?;
        let store = Self {
            db,
            _rw_guard: Some(RwDatabaseGuard::new(path)),
            lock_path,
            db_path: path.to_path_buf(),
            has_views: true,
            fold_failure: std::sync::OnceLock::new(),
            retired: std::sync::atomic::AtomicBool::new(false),
            gate: super::gate::FoldGate::new(),
            open_txs: std::sync::atomic::AtomicUsize::new(0),
            writer_thread: std::sync::Arc::default(),
            has_keys: false,
            key_maps: std::sync::RwLock::default(),
            key_epoch: std::sync::atomic::AtomicU64::new(0),
            several_views: std::sync::Mutex::default(),
            views_epoch: std::sync::atomic::AtomicU64::new(0),
            last_mid_fold_ms: std::sync::atomic::AtomicU64::new(0),
            mid_write_fold_bytes: std::sync::atomic::AtomicU64::new(MID_WRITE_FOLD_WAL_BYTES),
            mid_fold_attempts: std::sync::atomic::AtomicU64::new(0),
        };
        let mut store = store;
        let lock = WriteLock::acquire_with_timeout(&store.lock_path, timeout)?;
        store.has_keys = store.init_schema(&lock, keyed_when_new)?;
        // #146: a hard-exit marker only ever explains a dead-holder WAL, and
        // this function refuses one above -- so reaching here proves the state
        // the marker described is over. Drop it rather than let it outlive
        // what it explains and mislabel some later, unrelated death.
        if let Some(dir) = path.parent() {
            crate::recovery::clear_unclean_exit(dir);
        }
        drop(lock);
        Ok(store)
    }

    /// Mark this handle as one to let go of.
    ///
    /// For a store several write coordinators of one process hold, each for
    /// its own worktree. One of them can find the handle unfit to write
    /// through again (a write failed half way, a checkpoint may not be
    /// repeated), and dropping its own clone closes nothing while the others
    /// keep theirs. Each holder asks [`GraphStore::is_retired`] between its
    /// writes and drops its clone too; the file closes with the last, and
    /// the next open is a fresh `Database`. A retired store is not handed to
    /// a new opener either ([`super::shared`]).
    pub fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a holder called [`GraphStore::retire`].
    pub fn is_retired(&self) -> bool {
        self.retired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The scope of a handle on this store while a store has one view.
    ///
    /// [`Scope::SOLE`], except on a graph an older build wrote that this process opened
    /// read-only: a read does not migrate, so that graph has no `views` column and every
    /// scoped statement would fail to bind. It has one view by construction, so its
    /// handles read all of it with [`Scope::UNSCOPED`] until a writer migrates it.
    pub fn sole_scope(&self) -> Scope {
        if self.has_views {
            Scope::SOLE.with_keys(self.has_keys)
        } else {
            Scope::UNSCOPED
        }
    }

    /// Whether this graph keys its file rows by `vkey`: whether its tables were made by
    /// a build that does. A graph an older build wrote keeps its rows keyed by `id`
    /// until it is rebuilt, because a table's primary key cannot be changed where it
    /// stands.
    pub fn has_keys(&self) -> bool {
        self.has_keys
    }

    fn reads_keys(&self) -> bool {
        self.connection()
            .ok()
            .and_then(|conn| super::schema::tables_have_keys(&conn).ok().flatten())
            .unwrap_or(false)
    }

    /// The key of the row with this id in view number `view`, when that view's map is
    /// loaded. `GatedConnection` loads it and layers a write's own changes over it.
    pub(super) fn loaded_key_of(&self, view: u8, id: &str) -> Option<String> {
        let maps = self.key_maps.read().unwrap_or_else(|e| e.into_inner());
        maps.get(&view).map(|map| map.key_of(view, id))
    }

    pub(super) fn key_map_is_loaded(&self, view: u8) -> bool {
        let maps = self.key_maps.read().unwrap_or_else(|e| e.into_inner());
        maps.contains_key(&view)
    }

    pub(super) fn key_epoch(&self) -> u64 {
        self.key_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Publish a view's map as loaded from its rows, unless a write changed the maps since
    /// `epoch` was read: the rows were then read before that write and say less than it.
    pub(super) fn publish_key_map(
        &self,
        view: u8,
        map: super::view_map::ViewMap,
        epoch: u64,
    ) -> bool {
        let mut maps = self.key_maps.write().unwrap_or_else(|e| e.into_inner());
        if maps.contains_key(&view) {
            // Another load got here first, and every commit since has changed that map
            // where it stands: it is the newer of the two.
            return true;
        }
        if self.key_epoch() != epoch {
            return false;
        }
        maps.insert(view, map);
        true
    }

    /// Apply what a committed write changed. `None` for a hash means the view dropped the
    /// path. A view whose map is not loaded takes no change: its rows say it all.
    pub(super) fn apply_key_changes(
        &self,
        changes: &std::collections::HashMap<(u8, String), Option<String>>,
    ) {
        if changes.is_empty() {
            return;
        }
        let mut maps = self.key_maps.write().unwrap_or_else(|e| e.into_inner());
        self.key_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for ((view, path), h) in changes {
            if let Some(map) = maps.get_mut(view) {
                match h {
                    Some(h) => map.set(path, h),
                    None => map.remove(path),
                }
            }
        }
    }

    /// Drop every loaded map: after a failure that leaves the rows and the maps unsure of
    /// each other. Each is loaded again from its rows when next asked.
    pub(super) fn forget_key_maps(&self) {
        self.views_changed();
        let mut maps = self.key_maps.write().unwrap_or_else(|e| e.into_inner());
        self.key_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        maps.clear();
    }

    /// Directory containing the graph database files. Used for disk-space
    /// preflight checks before a large write (see `store_util::check_disk_headroom`)
    /// -- Kuzu aborts the whole process with an uncaught C++ exception on
    /// ENOSPC mid-transaction rather than surfacing a Rust `Result`, so
    /// callers doing a large bulk write must check headroom themselves
    /// first (observed on sittir: SCIP enrichment ran the volume out of
    /// space mid-COPY and crashed the process).
    pub fn db_dir(&self) -> Option<&Path> {
        self.lock_path.parent()
    }

    /// The database file this store actually opened. Use this, never
    /// `db_dir().join("graph")`, whenever measuring the store's own size --
    /// see the field's own comment and #156.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Open an existing Kuzu database in read-only mode.
    /// Safe for concurrent access while a watcher is writing.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        validate_db_file(path)?;
        // `validate_db_file` treats a missing file as fine ("fresh create"),
        // which is correct for the write path (`open`) but not here: a
        // read-only Kuzu connection can never create a database, so letting
        // this fall through to `Database::new` below produces Kuzu's own
        // confusing "Cannot create an empty database under READ ONLY mode"
        // instead of a clear, actionable message.
        if let Some(dir) = path.parent().filter(|d| super::migrate::pending(d)) {
            anyhow::bail!(
                "the code graph in {} is stored under its old name and has not been renamed yet \
                 (a read never renames it): any command that writes, e.g. `infigraph index`, does",
                dir.display()
            );
        }
        if !path.exists() {
            anyhow::bail!(
                "no graph exists yet at {} -- run `infigraph index` first",
                path.display()
            );
        }
        let lock_path = db_lock_path(path);
        if let Some(pid) = unclean_shutdown_wal_holder(path, &lock_path) {
            // #146: if that death was a deliberate hard exit we recorded, say
            // so. The rebuild is required either way -- the WAL is still
            // unreplayable -- but "the daemon shut itself down mid-import" is
            // a very different thing to read than "your graph may be corrupt".
            let explanation = hard_exit_explanation(path, pid);
            return Err(anyhow::Error::new(GraphCorruption {
                detail: format!(
                    "graph has an unreplayed WAL from process {pid}, which is no longer \
                     running (unclean shutdown){explanation} -- refusing to open it directly \
                     since WAL replay in this state has crashed the whole process before (see \
                     github.com/pradeepmouli/infigraph#92); run `infigraph rebuild` to \
                     rebuild"
                ),
            }));
        }
        // `throw_on_wal_replay_failure` defaults to true (unset here): a WAL
        // replay failure now surfaces as an error instead of being silently
        // tolerated and served as a torn base image.
        let config = crate::pools::lbug_config(
            SystemConfig::default()
                .read_only(true)
                .buffer_pool_size(READ_ONLY_BUFFER_POOL_BYTES),
        );
        // Shared for the duration of the open only -- not the queries after
        // it. This excludes an in-progress checkpoint and nothing else:
        // other readers hold it concurrently, and a writer that is merely
        // writing (not checkpointing) never takes it.
        let _ckpt = match lockfile::acquire_shared(&checkpoint_lock_path(path), CHECKPOINT_WAIT) {
            Ok(guard) => Some(guard),
            Err(e) => {
                // Never fail a read on this. The guard is an improvement on
                // an unguarded open, not a precondition for one.
                eprintln!(
                    "warn: proceeding with an unguarded read open -- checkpoint lock unavailable: {e}"
                );
                None
            }
        };
        let db = Database::new(path, config).map_err(|e| {
            classify_read_only_open_failure(
                format!("failed to open kuzu db (read-only): {e}"),
                live_graph_writer(path, &lock_path),
            )
        })?;
        refuse_newer_schema(&db, path)?;
        let has_views = read_stored_schema_version(&db) >= super::schema::VIEWS_SINCE_SCHEMA;
        let mut store = Self {
            db,
            _rw_guard: None,
            lock_path,
            db_path: path.to_path_buf(),
            has_views,
            fold_failure: std::sync::OnceLock::new(),
            retired: std::sync::atomic::AtomicBool::new(false),
            gate: super::gate::FoldGate::new(),
            open_txs: std::sync::atomic::AtomicUsize::new(0),
            writer_thread: std::sync::Arc::default(),
            has_keys: false,
            key_maps: std::sync::RwLock::default(),
            key_epoch: std::sync::atomic::AtomicU64::new(0),
            several_views: std::sync::Mutex::default(),
            views_epoch: std::sync::atomic::AtomicU64::new(0),
            last_mid_fold_ms: std::sync::atomic::AtomicU64::new(0),
            mid_write_fold_bytes: std::sync::atomic::AtomicU64::new(MID_WRITE_FOLD_WAL_BYTES),
            mid_fold_attempts: std::sync::atomic::AtomicU64::new(0),
        };
        store.has_keys = store.reads_keys();
        Ok(store)
    }

    /// Like [`open_read_only`](Self::open_read_only), but on a dead-holder
    /// WAL, quarantines immediately and degrades to the most recent
    /// `graph.previous.<ts>` entry (read-only) instead of failing outright
    /// -- see R3.1.4b. Never triggers a write itself; it only quarantines (a
    /// data-safety move, not a write to the live graph) and leaves a
    /// sentinel for the daemon coordinator (`recovery::recovery_rebuild_wanted`)
    /// to act on asynchronously.
    ///
    /// Internal/test call sites that want the strict, non-degrading
    /// behavior keep calling `open_read_only` directly -- it is unchanged.
    pub fn open_read_only_or_degrade(path: &Path) -> Result<(Self, Option<DegradeReason>)> {
        Self::open_read_only_or_degrade_with(path, crate::probe::graph_opens)
    }

    /// [`open_read_only_or_degrade`](Self::open_read_only_or_degrade) with the
    /// health probe injected, so tests can exercise the quarantine decision.
    ///
    /// A test binary must never reach the real probe: `current_exe()` there is
    /// libtest's harness, which re-runs the whole suite instead of probing
    /// (see [`crate::probe`]). The real probe is also inert until
    /// `mark_probe_capable` runs, so without this seam every test would take
    /// the "probe says no" branch and the interesting one would be unreachable.
    pub(crate) fn open_read_only_or_degrade_with(
        path: &Path,
        probe: impl Fn(&Path) -> crate::probe::Probe,
    ) -> Result<(Self, Option<DegradeReason>)> {
        let infigraph_dir = path.parent().ok_or_else(|| {
            anyhow::anyhow!("graph path {} has no parent directory", path.display())
        })?;
        let graph_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("graph path {} has no file name", path.display()))?
            .to_string_lossy()
            .into_owned();

        // A tripped crash-loop breaker takes precedence over everything
        // else -- a distinct, unambiguous refusal rather than another
        // quarantine attempt or degrade lookup.
        if let Some(attempts) = crate::recovery::crash_loop_detected(infigraph_dir) {
            anyhow::bail!(crate::recovery::crash_loop_refusal(attempts.len()));
        }

        if path.exists() {
            let lock_path = db_lock_path(path);
            if let Some(pid) = unclean_shutdown_wal_holder(path, &lock_path) {
                // `quarantine_graph` requires the caller already hold
                // `graph.lock` (same path as `lock_path` -- see
                // `db_lock_path`'s doc comment): without it, a concurrent
                // writer could replace this dead-holder graph with a
                // healthy rebuild between the peek above and the
                // quarantine call below, and this reader would then rename
                // that healthy rebuild aside as corrupt (adversarial
                // review finding on R3.1.4).
                let graph_lock = crate::lockfile::acquire(
                    &lock_path,
                    "read-triggered-quarantine",
                    QUARANTINE_LOCK_TIMEOUT,
                )?;
                // Acquiring the lock stamps our own identity into its
                // payload, so the *holder* it now names is us -- re-check
                // the on-disk condition directly instead. With the lock
                // held, no other writer can be mid-rebuild, so a WAL
                // sibling still present means the state genuinely wasn't
                // fixed while this reader waited.
                let still_dead = !wal_family_paths(path).is_empty();
                if !still_dead {
                    drop(graph_lock);
                    return Self::open_read_only(path).map(|s| (s, None));
                }
                // Same last chance as the write path -- but ALL THREE of its
                // answers matter here. Only one of them permits a quarantine.
                let verdict = crate::quarantine::try_recover_by_setting_wal_aside_with(
                    infigraph_dir,
                    &graph_name,
                    &probe,
                );
                if verdict.is_usable() {
                    // Open while the lock is STILL HELD. `lockfile::acquire`
                    // stamped our identity into the payload, so the holder it
                    // names is this live process and `open_read_only`'s
                    // dead-holder guard stays quiet -- which matters for
                    // `AlreadyHealthy`, where the WAL is legitimately still
                    // there. Dropping the lock first would put the graph back
                    // into the exact shape that sent us down this branch.
                    crate::degraded::clear_open_undecided(infigraph_dir);
                    let store = Self::open_read_only(path)?;
                    drop(graph_lock);
                    return Ok((store, None));
                }
                if verdict == crate::quarantine::WalRecovery::Indeterminate {
                    // Nothing was decided and the WAL is back in place: refuse
                    // this read, leave the graph alone, and let the caller retry.
                    crate::degraded::report_open_undecided(infigraph_dir);
                    drop(graph_lock);
                    return Err(anyhow::Error::new(UndecidedOpen {
                        graph: path.display().to_string(),
                    }));
                }
                debug_assert!(verdict.permits_quarantine());
                crate::degraded::clear_open_undecided(infigraph_dir);
                crate::quarantine::quarantine_graph(infigraph_dir, &graph_name)?;
                crate::recovery::mark_recovery_needed(infigraph_dir, pid, path)?;
                drop(graph_lock);
                return Self::degrade_or_refuse(infigraph_dir, &graph_name, pid);
            }
            return Self::open_read_only(path).map(|s| (s, None));
        }

        // Missing path: either genuinely never indexed, or quarantined by
        // an earlier call (this reader or another one) and not yet rebuilt.
        if crate::recovery::pending_recovery(infigraph_dir) {
            // dead_pid isn't recoverable here (the sentinel only round-trips
            // it internally) -- 0 is an acceptable placeholder in the
            // returned reason since callers only use it for banner wording,
            // not logic.
            return Self::degrade_or_refuse(infigraph_dir, &graph_name, 0);
        }

        anyhow::bail!(
            "no graph exists yet at {} -- run `infigraph index` first",
            path.display()
        );
    }

    fn degrade_or_refuse(
        infigraph_dir: &Path,
        graph_name: &str,
        dead_pid: u32,
    ) -> Result<(Self, Option<DegradeReason>)> {
        if let Some(previous) =
            crate::recovery::find_most_recent_previous(infigraph_dir, graph_name)
        {
            let store = Self::open_read_only(&previous)?;
            return Ok((
                store,
                Some(DegradeReason::PreCrashSnapshot {
                    snapshot_path: previous,
                    dead_pid,
                }),
            ));
        }
        anyhow::bail!(
            "graph for {graph_name} is being automatically rebuilt after a detected crash -- \
             retry shortly"
        );
    }

    /// Classify a failed write statement (#177): `Some` with the error the
    /// caller must stop with when lbug committed the statement and only its
    /// post-commit checkpoint failed, `None` for any other failure.
    ///
    /// Such a statement's rows are durable, so retrying it -- or falling back
    /// to an UNWIND of the same rows -- applies them a second time, which on a
    /// keyless edge table is a duplicate batch. And the fold that failed
    /// leaves the handle in the state `checkpoint_now` latches on (ladybug#924):
    /// this latches it the same way, so the daemon's next fold probe reopens
    /// the graph instead of folding on it again.
    pub(crate) fn stop_if_committed_but_fold_failed(&self, message: &str) -> Option<anyhow::Error> {
        if !is_committed_but_fold_failed(message) {
            return None;
        }
        let _ = self.fold_failure.set(message.to_string());
        Some(anyhow::anyhow!(
            "{message} -- the write is durable, so it is not retried, and this graph handle \
             will not fold again until it is reopened (#177)"
        ))
    }

    /// Fold the WAL into the base image, holding the checkpoint lock
    /// exclusively for exactly that window.
    ///
    /// Every write path reaches this through `write_lock`, which is the point:
    /// hooking each write entry point individually is how a guard ends up
    /// covering three of four call sites, which has happened four times in
    /// this codebase already.
    ///
    /// Refuses rather than folds when folding is known to do harm -- see
    /// [`FoldError`] -- so both callers get the same guards (#166).
    fn checkpoint_now(&self, db_path: &Path) -> std::result::Result<(), FoldError> {
        self.checkpoint_now_waiting(db_path, FoldWait::Bounded(FOLD_GATE_WAIT))
    }

    /// Fold pending WAL rows into the base image before a node/rel `COPY FROM`.
    ///
    /// A COPY that fails or rolls back while the table holds rows not yet
    /// checkpointed loses keys and leaves rolled-back rows behind, and the heap is
    /// corrupted (lbug #1524/#1650; fixed on lbug main, not in 0.20.4). Folding first
    /// means a failed COPY finds its rows checkpointed. The one helper for every COPY:
    /// `GatedConnection::copy_from`, and `upsert_files_bulk`'s preflight (before it
    /// deletes anything, so a refusal does not land after a committed delete).
    ///
    /// A latched handle refuses EVERY `COPY FROM` first, whatever the WAL holds: the
    /// COPY's commit would force the checkpoint the latch exists to prevent (#166).
    pub(crate) fn fold_before_copy(&self) -> std::result::Result<(), CopyRefusal> {
        if self.fold_failure.get().is_some() {
            eprintln!("warn: COPY refused: this graph handle's fold failed earlier and is latched");
            return Err(CopyRefusal::Disabled);
        }
        if self.db_dir().is_none() {
            return Ok(()); // in-memory store: no WAL
        }
        let db_path = self.db_path().to_path_buf();
        // Any WAL bytes at all: measured on lbug 0.20.4, the WAL is 0 bytes after a
        // CHECKPOINT, after a COPY commit and after a failed COPY, and 314 after a one-row
        // MERGE. Erring toward an extra fold is the safe side.
        if super::store_util::graph_wal_bytes(&db_path) == 0 {
            return Ok(());
        }
        match self.checkpoint_now_waiting(&db_path, FoldWait::Mandatory) {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("warn: COPY refused, the WAL could not be folded first: {e}");
                Err(match e {
                    FoldError::Busy(_) => CopyRefusal::Busy,
                    FoldError::Guarded(_) => CopyRefusal::Guarded,
                    FoldError::Disabled(_) => CopyRefusal::Disabled,
                    FoldError::Failed(_) => CopyRefusal::Failed,
                })
            }
        }
    }

    /// [`checkpoint_now`](Self::checkpoint_now) with the bound on how long it waits
    /// for running statements.
    pub(super) fn checkpoint_now_waiting(
        &self,
        db_path: &Path,
        gate_wait: FoldWait,
    ) -> std::result::Result<(), FoldError> {
        if let Some(why) = self.fold_failure.get() {
            return Err(FoldError::Disabled(why.clone()));
        }
        if let Some(dir) = self.db_dir() {
            // Growth past the ceiling or ratio is refused on the write paths;
            // the fold must honour the same verdict, or it is the one path
            // left that grows a graph already judged runaway.
            super::store_util::check_graph_growth_ratio(dir, db_path)
                .map_err(FoldError::Guarded)?;
            let wal = super::store_util::graph_wal_bytes(db_path);
            super::store_util::check_disk_headroom(dir, wal).map_err(FoldError::Guarded)?;
        }
        let _exclusive = lockfile::acquire(
            &checkpoint_lock_path(db_path),
            "graph-checkpoint",
            CHECKPOINT_WAIT,
        )
        .map_err(FoldError::Busy)?;
        let _phase = crate::write_phase::enter(&"checkpoint", 0);
        let conn = self.connection().map_err(FoldError::Busy)?;
        // A transaction open on this store means lbug would wait for it (up to 5s)
        // while a writer's next statement waits on the gate we are about to hold.
        if self.open_transactions() > 0 {
            return Err(FoldError::Busy(anyhow::anyhow!(
                "a transaction is open on this graph"
            )));
        }
        // Optional folds wait for running statements only briefly, then stand down.
        let stamps_baseline = matches!(gate_wait, FoldWait::Bounded(_));
        let _exclusive_gate = match gate_wait {
            FoldWait::Bounded(wait) => {
                let Some(held) = self.gate.try_exclusive_for(wait) else {
                    return Err(FoldError::Busy(anyhow::anyhow!(
                        "statements were still running on this graph after {wait:?}"
                    )));
                };
                held
            }
            // The fold a COPY needs first: the COPY's own COMMIT waits for running
            // statements without a bound, so this does too.
            FoldWait::Mandatory => self.gate.exclusive(),
        };
        // Authoritative: with the gate held no statement can start, so a
        // transaction counted now is one that opened while this waited.
        if self.open_transactions() > 0 {
            return Err(FoldError::Busy(anyhow::anyhow!(
                "a transaction opened on this graph while the fold waited"
            )));
        }
        if let Err(e) = conn.raw().query("CHECKPOINT") {
            let why = e.to_string();
            if is_transient_checkpoint_failure(&why) {
                return Err(FoldError::Busy(anyhow::anyhow!(why)));
            }
            let _ = self.fold_failure.set(why.clone());
            return Err(FoldError::Failed(why));
        }
        // The one moment the growth baseline can honestly be taken: the WAL
        // has just been folded in, so the base image reflects real data.
        // `stamp_healthy_graph_size`'s own doc asks for exactly this ("only
        // after a *verified* healthy checkpoint"); before explicit
        // checkpoints existed there was no such moment to hook.
        // Only an optional fold stamps. The mandatory one a COPY asks for is, on a new
        // project, the FIRST fold, run over an empty schema of a few KB: stamping it
        // would measure the 10x ratio from there and refuse the first real index ("44x
        // its recorded healthy size"). The stamp after the bulk write records the real
        // size.
        if let Some(dir) = self.db_dir().filter(|_| stamps_baseline) {
            super::store_util::stamp_healthy_graph_size_if_unset(dir, db_path);
        }
        Ok(())
    }

    /// Checkpoint if the WAL has grown past `CHECKPOINT_WAL_BYTES`.
    ///
    /// Called right after the write lock is taken and before it is handed out:
    /// this thread holds the lock, so no other writer is mid-operation (a fold
    /// waits for write transactions), and a failure can still be reported.
    fn checkpoint_if_wal_large(&self) {
        if self.db_dir().is_none() {
            return; // in-memory store: nothing to fold
        }
        // This store's OWN file, never `db_dir().join("graph")` (#156): a
        // full reindex builds at `graph.rebuilding` and shares `graph.lock`,
        // so deriving the canonical name here would fold the wrong file.
        let db_path = self.db_path().to_path_buf();
        if super::store_util::graph_wal_bytes(&db_path) < CHECKPOINT_WAL_BYTES {
            return;
        }
        // Best-effort: a failed checkpoint must not fail the write. It
        // leaves the WAL large, which the #100 growth breaker still guards.
        match self.checkpoint_now(&db_path) {
            // Already reported when the handle was disabled; saying so on
            // every write would bury the one line that matters.
            Ok(()) | Err(FoldError::Disabled(_)) => {}
            Err(e) => eprintln!("warn: {e}"),
        }
    }

    /// Fold an idle WAL into the base image (#149).
    ///
    /// [`checkpoint_if_wal_large`] rides `write_lock`, so it only ever fires
    /// on the NEXT WRITE -- which an idle daemon, by definition, never
    /// performs. That is the "hook location wrong" of ca6cfde, and it is the
    /// whole of #149: a daemon that has gone quiet keeps an uncheckpointed
    /// WAL indefinitely, and while it does, every *new* external read-only
    /// open is refused (`Corrupted wal file` / "held by a live writer"),
    /// recoverable only by restarting the daemon. Readers that already hold
    /// the graph are unaffected, so it presents as "some tools work, new
    /// ones fail". Observed on sittir with a 6.6MB WAL over ~45 minutes, and
    /// three more times on 2026-09-09.
    ///
    /// Idleness is read from the WAL's own mtime rather than tracked state:
    /// it needs no bookkeeping, and it is true of *any* writer's WAL, not
    /// just one this process happens to know about.
    ///
    /// Never fails its caller: a WAL that cannot be stat'd is `NotDue`, and
    /// every reason a fold did not happen comes back as `NotFolded` for the
    /// caller to act on -- the daemon backs off, and reopens the graph after
    /// a `Failed` fold (#166), rather than probing again in 2 seconds, which
    /// is how sittir logged ~1,600 failing folds.
    pub(crate) fn checkpoint_if_idle(&self, idle_after: std::time::Duration) -> IdleFold {
        let scope = crate::settings_file::ConfigScope::of_infigraph_dir(self.db_dir());
        if idle_after.is_zero() && checkpoint_idle_secs(scope) == 0 {
            // 0 in settings disables the behaviour entirely; a zero argument
            // from a test still means "fold now", hence both conditions.
            return IdleFold::NotDue;
        }
        if self.db_dir().is_none() {
            return IdleFold::NotDue; // in-memory store
        }
        let db_path = self.db_path().to_path_buf();
        let wal_paths = wal_family_paths(&db_path);

        let mut wal_bytes = 0u64;
        let mut newest_write: Option<std::time::SystemTime> = None;
        for p in &wal_paths {
            let Ok(meta) = std::fs::metadata(p) else {
                continue;
            };
            wal_bytes += meta.len();
            if let Ok(m) = meta.modified() {
                newest_write = Some(newest_write.map_or(m, |cur| cur.max(m)));
            }
        }
        if wal_bytes == 0 {
            return IdleFold::NotDue; // nothing to fold
        }
        let Some(newest_write) = newest_write else {
            return IdleFold::NotDue; // no usable mtime -- do not guess at idleness
        };
        let idle_for = newest_write.elapsed().unwrap_or_default();
        if idle_for < idle_after {
            return IdleFold::NotDue; // still being written
        }

        // Fold only while no write is in flight. The WAL's mtime says nothing
        // about a write that has opened a transaction and has not flushed yet:
        // CHECKPOINT then waits for that transaction to end, which took 16+
        // minutes on sittir (18137). Every write path takes this lock, and it is
        // held for the whole fold, so no writer can open a transaction meanwhile:
        // it waits on the lock instead. A write in flight is NotDue, and the
        // daemon's next coarse probe asks again.
        let _writer = match self.try_write_lock() {
            Ok(Some(lock)) => lock,
            Ok(None) => return IdleFold::NotDue,
            Err(e) => return IdleFold::NotFolded(FoldError::Busy(e)),
        };
        match self.checkpoint_now(&db_path) {
            Ok(()) => IdleFold::Folded,
            Err(e) => IdleFold::NotFolded(e),
        }
    }

    /// Acquire exclusive write lock. Waits up to 30s, returning `Busy` if
    /// still held at expiry.
    pub fn write_lock(&self) -> Result<WriteLock> {
        // The lock first, then the fold: a fold holds the gate exclusive and lbug
        // waits (up to 5s) for any write transaction, so it must not run while
        // another writer, which this lock keeps out, could have one open.
        let lock = self.mark_writer(WriteLock::acquire(&self.lock_path)?);
        self.checkpoint_if_wal_large();
        Ok(lock)
    }

    /// Acquire the write lock with a caller-chosen wait budget.
    pub fn write_lock_with_timeout(&self, timeout: std::time::Duration) -> Result<WriteLock> {
        Ok(self.mark_writer(WriteLock::acquire_with_timeout(&self.lock_path, timeout)?))
    }

    /// Try to acquire write lock without blocking. Returns None if already held.
    pub fn try_write_lock(&self) -> Result<Option<WriteLock>> {
        Ok(WriteLock::try_acquire(&self.lock_path)?.map(|lock| self.mark_writer(lock)))
    }

    fn mark_writer(&self, mut lock: WriteLock) -> WriteLock {
        *self.writer_thread.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(std::thread::current().id());
        lock._mark = Some(WriterMark(self.writer_thread.clone()));
        lock
    }

    /// The gate every connection of this store goes through.
    pub(super) fn gate(&self) -> &super::gate::FoldGate {
        &self.gate
    }

    /// A manual transaction opened (`true`) or closed (`false`) on one of this
    /// store's connections.
    pub(super) fn note_transaction(&self, opened: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        if opened {
            self.open_txs.fetch_add(1, SeqCst);
        } else {
            self.open_txs.fetch_sub(1, SeqCst);
        }
    }

    #[cfg(test)]
    pub(super) fn set_mid_write_fold_bytes_for_test(&self, bytes: u64) {
        self.mid_write_fold_bytes
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
        self.last_mid_fold_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn mid_fold_attempts(&self) -> u64 {
        self.mid_fold_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the write-lock owner recorded for this store is the calling thread.
    #[cfg(test)]
    pub(super) fn writer_thread_is_me(&self) -> bool {
        *self.writer_thread.lock().unwrap() == Some(std::thread::current().id())
    }

    /// Manual transactions open on this store's connections right now.
    pub(crate) fn open_transactions(&self) -> usize {
        self.open_txs.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Fold a WAL that a long write has grown past [`MID_WRITE_FOLD_WAL_BYTES`].
    ///
    /// lbug folds at its own threshold inside a commit, which can run beside a
    /// reader, so this store raises that threshold out of reach (see
    /// [`CHECKPOINT_THRESHOLD_NEVER`]) and a fold is always ours, under the gate.
    /// `checkpoint_if_wal_large` only runs when a write path takes the lock, and a
    /// scip import takes it once and then runs thousands of autocommit
    /// statements, so the gated connection asks this after each of them.
    ///
    /// Only the thread holding the write lock may fold, and only with no manual
    /// transaction open anywhere on this store: any other thread may hold a write
    /// transaction the fold would wait on while its next statement waits on the
    /// gate. A write lock moved to another thread simply never folds here.
    pub(super) fn fold_if_mid_write_wal_is_large(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.db_dir().is_none() {
            return;
        }
        let me = std::thread::current().id();
        if *self.writer_thread.lock().unwrap_or_else(|e| e.into_inner()) != Some(me)
            || self.open_transactions() > 0
        {
            return;
        }
        let db_path = self.db_path().to_path_buf();
        if super::store_util::graph_wal_bytes(&db_path) < self.mid_write_fold_bytes.load(Relaxed) {
            return;
        }
        // A fold that cannot run (busy, guarded, disabled) is retried at most
        // every few seconds, not after every statement. The gap is measured from
        // the END of the last attempt: an attempt can itself wait for the gate, and
        // a stamp taken before it would already be old when it returned Busy.
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        };
        if now_ms().saturating_sub(self.last_mid_fold_ms.load(Relaxed)) < MID_WRITE_FOLD_RETRY_MS {
            return;
        }
        // Its own short wait: a running read that outlasts it turns the fold away
        // instead of making every following statement wait (the turnstile holds
        // new reads back while a fold waits).
        self.mid_fold_attempts.fetch_add(1, Relaxed);
        let outcome =
            self.checkpoint_now_waiting(&db_path, FoldWait::Bounded(MID_WRITE_FOLD_GATE_WAIT));
        self.last_mid_fold_ms.store(now_ms(), Relaxed);
        match outcome {
            Ok(()) | Err(FoldError::Disabled(_)) => {}
            Err(e) => eprintln!("warn: {e}"),
        }
    }

    /// Create what the graph lacks and stamp it. Returns whether its tables are keyed by
    /// `vkey`: as they stand where the graph has them, else `keyed_when_new`.
    fn init_schema(&self, _witness: &WriteLock, keyed_when_new: bool) -> Result<bool> {
        let conn = self.connection()?;
        let keyed = super::schema::tables_have_keys(&conn)?.unwrap_or(keyed_when_new);
        for ddl in CREATE_SCHEMA {
            let ddl = super::schema::ddl_for(ddl, keyed);
            conn.query(&ddl)
                .map_err(|e| anyhow::anyhow!("schema error: {e}\n  DDL: {ddl}"))?;
        }
        for migration in MIGRATIONS {
            let _ = conn.query(&super::schema::ddl_for(migration, keyed));
        }
        // Before the stamp: a graph stamped with this version has `views` on every
        // table of the code graph, plugin edge tables included, or this open fails.
        super::schema::add_views_where_missing(&conn)?;
        // Before the stamp as well: a graph stamped with this version counts its
        // generations on `View` rows, and the first view of a graph from before them
        // takes the counters `GraphMeta` had. The stamp is what says the graph was.
        super::views::ensure_first_view(&conn)?;
        // And before the stamp: the versions a graph held before `Module.complete` are
        // the ones it trusted, so they count as whole.
        super::complete::trust_versions_from_before(&conn)?;
        // R8.1 (#85): stamp the schema version this binary just ensured.
        // ON CREATE initializes BOTH generation counters explicitly --
        // Kuzu's NULL+1=NULL arithmetic on a never-initialized column bit
        // the R3.3.4 bump helper before shipping (same lesson applied).
        conn.query(&format!(
            "MERGE (g:GraphMeta {{id: 'singleton'}}) \
             ON CREATE SET g.ast_generation = 0, g.scip_generation = 0, \
                           g.schema_version = {v} \
             ON MATCH SET g.schema_version = {v}",
            v = super::schema::SCHEMA_VERSION
        ))
        .map_err(|e| anyhow::anyhow!("failed to stamp schema version: {e}"))?;
        // Only a graph with nothing in it is stamped with the id scheme: one
        // that holds symbols keeps the scheme they were written under.
        super::id_scheme::stamp_if_empty(&conn, keyed)?;
        Ok(keyed)
    }

    /// Bump the graph's AST generation counter (R3.3.3/docs/DESIGN-hardening.md
    /// §3.3.3) by 1, creating it at 1 on the very first write, and return
    /// the new value. Every real AST write path calls this once its write
    /// succeeds (full reindex, incremental, and watcher batches alike), so a
    /// sidecar that records the generation it was built from can detect
    /// drift against the live graph.
    ///
    /// Takes an already-open `conn` and the caller's `WriteLock` witness --
    /// mirrors the `_conn` convention used by `upsert_file_conn` etc., since
    /// every call site already holds both by the time its write completes.
    pub fn bump_ast_generation_conn(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        scope: Scope,
    ) -> Result<i64> {
        let generation = bump_ast_generation(conn, scope)?;
        // #75: whatever was last concluded about the embeddings was about
        // the generation before this one. Only for the project's own graph:
        // a rebuild at `graph.rebuilding` counts from 1 in a file that is
        // not live yet.
        if self
            .db_path
            .file_name()
            .is_some_and(|n| n == crate::graph::names::STEM)
        {
            if let Some(root) = self.root_written_as(conn, scope) {
                crate::degraded::live::embeddings_generation_moved(&root);
            }
        }
        Ok(generation)
    }

    /// The checkout a write as `scope` is a write of: the directory that holds
    /// `.infigraph` for a graph of its own, the root registered for the view in
    /// a graph worktrees share. `None` for a graph that is neither.
    fn root_written_as(&self, conn: &GatedConnection<'_>, scope: Scope) -> Option<PathBuf> {
        let dir = self.db_path.parent()?;
        if dir.file_name() == Some(std::ffi::OsStr::new(".infigraph")) {
            return dir.parent().map(Path::to_path_buf);
        }
        if dir.file_name() != Some(std::ffi::OsStr::new(crate::place::SHARED_DIR)) {
            return None;
        }
        super::views::ViewRegistry::load(conn)
            .ok()?
            .roots()
            .into_iter()
            .find(|(number, root)| *number == scope.view_number() && !root.as_os_str().is_empty())
            .map(|(_, root)| root)
    }

    /// Stamp the graph's SCIP-enrichment generation
    /// (R3.3.4/docs/DESIGN-hardening.md §3.3.4) to the *current*
    /// `ast_generation` and return it. Only `scip::import_scip_index` calls
    /// this -- the watcher's incremental reindex never does -- so
    /// `ast_generation - scip_generation` is "AST writes since the last
    /// enrichment", which is what doctor reports and what the daemon's
    /// R3.3.4a auto-re-enrichment compares against its threshold.
    ///
    /// A stamp, not a `+1` bump: an import counter can never catch up with
    /// the AST counter (an enrichment after 700 writes would still read as
    /// 699 behind), so the gap would be meaningless and the daemon would
    /// re-enrich after every write burst. Caught on this repo's own graph
    /// the first time R3.3.4a fired for real.
    ///
    /// `enriched_ast_generation` is the generation the enrichment *started*
    /// from, when the caller knows it (the daemon captures it before it
    /// launches the indexers): the indexers run unlocked for minutes, and
    /// every drain that lands meanwhile is not in the `.scip` data, so
    /// stamping "now" would hide exactly that drift. `None` (the CLI and
    /// MCP import paths, which run the indexers right after their own scan
    /// with no concurrent writer) stamps the current generation. The value
    /// is capped at the current `ast_generation` (a full reindex can reset
    /// the counters underneath a captured value) and never moves backwards.
    ///
    /// Lands at 1 (never 0) on a graph with no AST writes yet:
    /// `scip_generation == 0` is the "SCIP never ran" sentinel everywhere.
    pub fn stamp_scip_generation_conn(
        &self,
        conn: &GatedConnection<'_>,
        _witness: &WriteLock,
        scope: Scope,
        enriched_ast_generation: Option<i64>,
    ) -> Result<i64> {
        stamp_scip_generation(conn, scope, enriched_ast_generation)
    }

    /// Read the graph's current AST generation without bumping it. Returns 0
    /// for a graph that has never had a write bump the counter (e.g. a
    /// freshly opened, never-indexed database) -- callers comparing a
    /// sidecar's recorded generation against this should treat 0 as "no
    /// generation recorded yet", not a real generation value.
    pub fn current_ast_generation(&self) -> Result<i64> {
        self.current_ast_generation_in(self.sole_scope())
    }

    /// [`Self::current_ast_generation`] of one view. Each view counts its own writes: a
    /// view with no row yet reads 0.
    pub fn current_ast_generation_in(&self, scope: Scope) -> Result<i64> {
        read_generation_field(self, scope, "ast_generation")
    }

    /// Read the graph's current SCIP-enrichment generation without bumping
    /// it. Returns 0 both for "never indexed at all" and for "indexed, but
    /// SCIP enrichment has never run" (e.g. no applicable SCIP indexer for
    /// the project's languages) -- callers must not treat a bare 0 as
    /// staleness on its own; see `doctor::check_scip_staleness` for the
    /// actual "meaningfully behind" comparison.
    pub fn current_scip_generation(&self) -> Result<i64> {
        self.current_scip_generation_in(self.sole_scope())
    }

    /// [`Self::current_scip_generation`] of one view.
    pub fn current_scip_generation_in(&self, scope: Scope) -> Result<i64> {
        read_generation_field(self, scope, "scip_generation")
    }

    /// The only route to a connection on the code graph: every statement on it goes
    /// through this store's gate (see [`super::gate`]).
    pub fn connection(&self) -> Result<GatedConnection<'_>> {
        let raw = Connection::new(&self.db)
            .map_err(|e| anyhow::anyhow!("failed to create connection: {e}"))?;
        Ok(GatedConnection::new(self, raw))
    }

    /// Run `f` inside a real transaction: opens one connection, issues
    /// `BEGIN TRANSACTION`, runs `f` against that connection, commits on
    /// `Ok`, rolls back on `Err`.
    ///
    /// Use this for any write that must be atomic across more than one
    /// statement. `KuzuBackend::raw_query`'s `BEGIN`/`COMMIT`/`ROLLBACK`
    /// handling is deliberately a no-op (each call opens a fresh connection,
    /// so transaction-control statements issued through it can never span
    /// more than the one statement they're attached to) -- passing those
    /// strings to `raw_query` does not get you a transaction. This method is
    /// the real thing.
    pub fn transaction<T>(&self, f: impl FnOnce(&GatedConnection<'_>) -> Result<T>) -> Result<T> {
        let conn = self.connection()?;
        conn.query("BEGIN TRANSACTION")
            .map_err(|e| anyhow::anyhow!("failed to begin transaction: {e}"))?;
        match f(&conn) {
            Ok(value) => {
                // COMMIT is where lbug runs its forced/auto checkpoint --
                // the step most worth naming if the process aborts (#132).
                let _phase = crate::write_phase::enter(&"transaction: COMMIT", 0);
                conn.query("COMMIT")
                    .map_err(|e| anyhow::anyhow!("failed to commit transaction: {e}"))?;
                Ok(value)
            }
            Err(e) => {
                let _phase = crate::write_phase::enter(&"transaction: ROLLBACK", 0);
                let _ = conn.query("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Remove all graph data for a deleted file.
    pub fn remove_file(&self, file: &str, scope: Scope) -> Result<()> {
        let lock = self.write_lock()?;
        let conn = self.connection()?;
        if self.several_views(&conn)? {
            // All or nothing, as for a write (`upsert_file`).
            drop(conn);
            return self.transaction(|conn| self.remove_file_conn(conn, file, &lock, scope));
        }
        self.remove_file_conn(&conn, file, &lock, scope)
    }

    pub fn remove_file_conn(
        &self,
        conn: &GatedConnection<'_>,
        file: &str,
        witness: &WriteLock,
        scope: Scope,
    ) -> Result<()> {
        let _phase = crate::write_phase::enter(&"remove-file", 1);
        // A half-written version of the file goes whole, with the rows no edge reaches.
        super::complete::discard_incomplete(self, conn, witness, &[file], scope)?;
        if self.several_views(conn)? {
            super::view_share::leave_files(conn, &[file], scope)?;
            return conn
                .key_map_remove(scope, file)
                .map_err(|e| anyhow::anyhow!("reading the keys of the graph's files: {e}"));
        }
        let in_view_f = scope.holds("f");
        let in_view_s = scope.holds("s");
        let in_view_m = scope.holds("m");
        // Every row is found by the file's path, never by a key: a removal that was cut
        // off leaves rows the view's map no longer knows, and the next one must still
        // reach them. `Module` goes last, since the map is read from it: until the last
        // statement ran, a new handle still knows the path. `File` has a row per file.
        let file_lit = escape(file);
        let _ = conn.query(&format!(
            "MATCH (s:Symbol)-[:HAS_STATEMENT]->(st:Statement) WHERE s.file = '{file_lit}' AND {in_view_s} DETACH DELETE st"
        ));
        let _ = conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.file = '{file_lit}' AND {in_view_s} DETACH DELETE s"
        ));
        let _ = conn.query(&format!(
            "MATCH (f:File) WHERE f.id = '{file_lit}' AND {in_view_f} DETACH DELETE f"
        ));
        let _ = conn.query(&format!(
            "MATCH (m:Module) WHERE m.file = '{file_lit}' AND {in_view_m} DETACH DELETE m"
        ));
        // The view holds no version of the file from here on.
        if scope.keyed() {
            conn.key_map_remove(scope, file)
                .map_err(|e| anyhow::anyhow!("reading the keys of the graph's files: {e}"))?;
        }
        Ok(())
    }

    /// Remove all files whose path starts with the given prefix (handles directory removal).
    pub fn remove_files_by_prefix(&self, prefix: &str, scope: Scope) -> Result<usize> {
        let lock = self.write_lock()?;
        let conn = self.connection()?;
        let escaped = escape(prefix);
        let in_view = scope.holds("f");
        let result = conn
            .query(&format!(
                "MATCH (f:File) WHERE f.id STARTS WITH '{escaped}' AND {in_view} RETURN f.id"
            ))
            .map_err(|e| anyhow::anyhow!("query files by prefix: {e}"))?;
        let mut files = Vec::new();
        for row in result {
            if let Some(val) = row.first() {
                files.push(val.to_string());
            }
        }
        if self.several_views(&conn)? {
            // All or nothing, as for one file (`remove_file`).
            drop(conn);
            self.transaction(|conn| {
                for f in &files {
                    self.remove_file_conn(conn, f, &lock, scope)?;
                }
                Ok(())
            })?;
            return Ok(files.len());
        }
        for f in &files {
            self.remove_file_conn(&conn, f, &lock, scope)?;
        }
        Ok(files.len())
    }

    /// Return map of file path -> content_hash for all indexed modules.
    /// Used by incremental indexing to skip unchanged files.
    pub fn get_file_hashes(&self, scope: Scope) -> Result<HashMap<String, String>> {
        let conn = self.connection()?;
        super::GraphQuery::new(&conn, scope).get_file_hashes()
    }

    /// Return all symbols as (name, id, file, kind) tuples -- used by resolve_calls.
    pub fn get_all_symbols(&self, scope: Scope) -> Result<Vec<(String, String, String, String)>> {
        let conn = self.connection()?;
        super::GraphQuery::new(&conn, scope).get_all_symbols()
    }

    /// Get total counts for stats.
    pub fn derive_tested_by_edges(&self, scope: Scope) -> Result<usize> {
        let _lock = self.write_lock()?;
        let conn = self.connection()?;
        // A free function, not a GraphQuery method: GraphQuery now runs on a
        // read-only executor, and this path holds the write lock precisely
        // because it writes.
        super::queries::derive_tested_by_edges(&conn, scope)
    }

    pub fn stats(&self, scope: Scope) -> Result<GraphStats> {
        let conn = self.connection()?;
        super::GraphQuery::new(&conn, scope).stats()
    }
}

#[derive(Debug)]
pub struct GraphStats {
    pub symbols: u64,
    pub modules: u64,
    pub files: u64,
    pub folders: u64,
    pub calls: u64,
    pub inherits: u64,
    pub contains: u64,
}

impl std::fmt::Display for GraphStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Graph Statistics:")?;
        writeln!(f, "  Symbols:      {}", self.symbols)?;
        writeln!(f, "  Modules:      {}", self.modules)?;
        writeln!(f, "  Files:        {}", self.files)?;
        writeln!(f, "  Folders:      {}", self.folders)?;
        writeln!(f, "  Calls edges:  {}", self.calls)?;
        writeln!(f, "  Inherits:     {}", self.inherits)?;
        writeln!(f, "  Contains:     {}", self.contains)
    }
}

/// Implementation behind `bump_ast_generation_conn`: the view's
/// `ast_generation + 1`, creating its `View` row at 1 if it doesn't exist yet.
///
/// `ON CREATE` must initialize *both* counters: the row is shared with
/// `scip_generation`, so if it doesn't exist yet this could
/// be the first write of either one. Setting only one field would leave
/// the other NULL, and a later `+1` on it would compute `NULL + 1` = NULL
/// (caught by the predecessor of
/// `scip_generation_starts_at_zero_and_stamps_to_the_ast_generation_it_enriched`
/// before this shipped: two ast bumps created the row with only
/// ast_generation set, then the scip write found scip_generation NULL).
/// `stamp_scip_generation` below initializes both for the same reason.
fn bump_ast_generation(conn: &GatedConnection, scope: Scope) -> Result<i64> {
    write_generation_field(
        conn,
        scope,
        "ast_generation",
        "ON CREATE SET v.root = '', v.ast_generation = 1, v.scip_generation = 0 \
         ON MATCH SET v.ast_generation = v.ast_generation + 1",
    )
}

/// Implementation behind `stamp_scip_generation_conn` -- see its doc
/// comment for the semantics. Computed here rather than in Cypher so the
/// three clamps (cap at `ast_generation`, never backwards, floor 1) read
/// as one expression.
fn stamp_scip_generation(
    conn: &GatedConnection,
    scope: Scope,
    enriched_ast_generation: Option<i64>,
) -> Result<i64> {
    let ast = read_generation_field_conn(conn, scope, "ast_generation")?;
    let scip = read_generation_field_conn(conn, scope, "scip_generation")?;
    let target = enriched_ast_generation
        .unwrap_or(ast)
        .min(ast)
        .max(scip)
        .max(1);
    write_generation_field(
        conn,
        scope,
        "scip_generation",
        &format!(
            "ON CREATE SET v.root = '', v.ast_generation = 0, v.scip_generation = {target} \
             ON MATCH SET v.scip_generation = {target}"
        ),
    )
}

/// Runs `MERGE (v:View {number: <the scope's>}) <set_clauses>` and reads
/// back `v.<field>`. `field` is always a literal from the two callers
/// above, never external input, so interpolating it is safe.
fn write_generation_field(
    conn: &GatedConnection,
    scope: Scope,
    field: &'static str,
    set_clauses: &str,
) -> Result<i64> {
    let view = scope.view_number();
    conn.query(&format!("MERGE (v:View {{number: {view}}}) {set_clauses}"))
        .map_err(|e| anyhow::anyhow!("failed to write graph {field}: {e}"))?;
    // The `MERGE` makes the view's row when it has none: the store may hold one more.
    conn.store().views_changed();
    let mut result = conn
        .query(&format!(
            "MATCH (v:View {{number: {view}}}) RETURN v.{field}"
        ))
        .map_err(|e| anyhow::anyhow!("failed to read graph {field} after write: {e}"))?;
    let row = result
        .next()
        .context("the view's row is missing immediately after MERGE")?;
    let val = row
        .first()
        .with_context(|| format!("graph {field} query returned an empty row"))?;
    val.to_string()
        .parse()
        .with_context(|| format!("graph {field} value is not a valid integer"))
}

/// Shared implementation behind `current_ast_generation`/
/// `current_scip_generation`: read the view's `<field>` without bumping it.
/// Returns 0 (see both callers' doc comments for what 0 means for each
/// field) when the view has no row yet or the field can't be parsed.
fn read_generation_field(store: &GraphStore, scope: Scope, field: &'static str) -> Result<i64> {
    let conn = store.connection()?;
    read_generation_field_conn(&conn, scope, field)
}

/// `read_generation_field` on an already-open connection (the stamp path
/// reads both counters on the write connection it is about to write with).
fn read_generation_field_conn(
    conn: &GatedConnection,
    scope: Scope,
    field: &'static str,
) -> Result<i64> {
    Ok(super::queries::GraphQuery::new(conn, scope).generation(field))
}

#[cfg(test)]
mod tests {
    use crate::graph::compaction::{scalar_u64, ACCOUNTED_TABLES};

    /// Live pages: `num_pages` per entry in `tables`, positionally -- the space
    /// the graph actually holds data in, as opposed to the space it has claimed
    /// from the filesystem.
    ///
    /// Returned per-table rather than summed because the sum answered the wrong
    /// question. Forty byte-identical rounds grew live pages 3.96x, which rules
    /// out "the engine just isn't giving pages back" but says nothing about
    /// *which* table is growing -- and that is what names the write path at
    /// fault.
    ///
    /// Read through `GraphStore::connection` rather than a second `Database`,
    /// because there is exactly one `Database` per graph file per process: a
    /// second handle cannot see the first's uncommitted WAL and silently
    /// serves stale or empty rows (#149). Here that would read as "pages never
    /// grew" and falsely confirm the hypothesis under test.
    ///
    /// Panics rather than degrading to 0. A measurement whose failure mode
    /// mimics its hoped-for result is worse than no measurement at all.
    fn live_pages(store: &super::GraphStore, tables: &[&str]) -> Vec<u64> {
        let conn = store
            .connection()
            .expect("page accounting needs a connection on the already-open store");
        tables
            .iter()
            .map(|t| {
                scalar_u64(
                    &conn,
                    &format!("CALL storage_info('{t}') RETURN CAST(sum(num_pages) AS INT64)"),
                )
                .unwrap_or_else(|e| panic!("storage_info('{t}') RETURN sum(num_pages) failed: {e}"))
            })
            .collect()
    }

    /// Free pages still held inside the file, straight from the free-space
    /// manager. This is #183's quantity measured rather than inferred: lbug
    /// frees pages into the FSM but returns them to the filesystem only by
    /// truncating a *trailing* free range, so climbing bytes alongside a
    /// climbing free-page count is retained slack, not data the graph holds.
    ///
    /// `None` (rendered "n/a") when the engine has no `fsm_info`; it appears in
    /// lbug's own FSM tests but may postdate our pinned v0.20.4. Deliberately
    /// not 0 -- "zero pages are being retained" and "this engine cannot tell
    /// me" are opposite conclusions, and conflating them is exactly the bug
    /// this instrument already made once.
    fn free_pages(store: &super::GraphStore) -> Option<u64> {
        let conn = store.connection().ok()?;
        scalar_u64(
            &conn,
            "CALL fsm_info() RETURN CAST(sum(num_pages) AS INT64)",
        )
        .ok()
    }

    /// Live `Symbol` rows. This separates the two explanations for Symbol's
    /// page growth that a page count alone cannot distinguish, and which imply
    /// opposite fixes: genuinely duplicated rows (ours -- a write path
    /// re-appending data, the #176/#178 class) versus rows deleted each round
    /// whose node-group pages stay attributed to the table (the engine's, a
    /// per-table reclamation question). Re-upserting identical content must
    /// leave this flat at `symbols`; if it does, the pages are tombstoned
    /// space, not duplicate data.
    fn symbol_rows(store: &super::GraphStore) -> u64 {
        let conn = store
            .connection()
            .expect("row count needs a connection on the already-open store");
        scalar_u64(&conn, "MATCH (s:Symbol) RETURN CAST(count(*) AS INT64)")
            .unwrap_or_else(|e| panic!("Symbol row count failed: {e}"))
    }

    /// Measurement instrument, not an assertion (#182 / #179).
    ///
    /// The open question behind the whole growth run: when a file's symbols
    /// are deleted and re-created -- what sittir's watcher does every time a
    /// generated file is regenerated -- does lbug reuse the freed pages, or
    /// does the graph file only ever grow? Five fixes (#175-#179) removed
    /// every *error* symptom (no bad-PK retries, no post-commit checkpoint
    /// failures, no growth jumps, WAL 0), and sittir still went 77MB -> 438MB
    /// across rounds that all reported clean, ~35-60MB per round. Shallow
    /// indexing (#182) is a real fix only if the answer here is "reused". If
    /// it is "never reclaimed", #182 buys a smaller constant on a leak that
    /// still runs forever, and the fix belongs at the storage layer instead.
    ///
    /// Each round re-upserts the SAME extraction: `upsert_file` DETACH
    /// DELETEs that file's Symbol/Module/File nodes and re-creates them, so
    /// every round after the first leaves the graph's logical content
    /// identical. Each round is then folded via `checkpoint_if_idle(ZERO)`,
    /// so the printed figure is a settled base image rather than an unfolded
    /// WAL. Flat after the first round or two => pages are reused. A linear
    /// climb => monotonic growth, and the fork is answered.
    ///
    /// Print-only and `#[ignore]`d deliberately. The CI invariant this is
    /// groundwork for -- "a round that changes nothing adds ~nothing", the
    /// assertion whose absence let #175-#179 each ship -- needs a *measured*
    /// bound; inventing one before the first run would just be a coin flip.
    ///
    /// Two variants share one body. `identical` re-upserts byte-identical
    /// content: the most reuse-friendly case that exists, and therefore an
    /// optimistic bound. `changing` gives every round fresh symbol ids and a
    /// fresh content hash, which is what sittir actually does when a
    /// generated file is regenerated -- the same symbol count, entirely new
    /// identities. If `changing` leaks faster than `identical`, then identity
    /// churn rather than volume alone is the driver, and #182's volume
    /// reduction is treating a symptom.
    ///
    /// Run: `cargo test -p infigraph-core --lib -- --ignored --nocapture
    /// page_reuse`
    /// Returns `(round 0 bytes, final bytes)` so the invariant test below can
    /// assert on the same run the measurements print, rather than carrying a
    /// second copy of this loop.
    fn measure_churn(label: &str, rounds: usize, symbols: usize, vary: bool) -> (u64, u64) {
        // Both of `upsert_file`'s guards resolve project-scoped settings.
        let _env = super::super::store_util::MAX_BYTES_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        const FILE: &str = "src/generated/transport.rs";

        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);

        // The growth-ratio preflight reads `<db_dir>/graph.health.json`, and
        // `stamp_healthy_graph_size_if_unset` would otherwise anchor the
        // baseline to round 0's size -- at 10x, that refuses a write partway
        // through and truncates the curve being measured. A huge pre-written
        // baseline keeps the guard asleep without touching env vars.
        // (`max_bytes` defaults to 8GiB, far beyond fixture scale, so the
        // absolute ceiling needs no handling.)
        std::fs::write(
            dir.path().join(crate::graph::names::HEALTH),
            r#"{"healthy_size_bytes": 999999999}"#,
        )
        .unwrap();

        let store = super::GraphStore::open(&graph).unwrap();

        let mut round_zero = 0u64;
        let mut prev = 0u64;
        let mut page_zero: Vec<u64> = Vec::new();
        let mut prev_pages: Vec<u64> = Vec::new();
        let mut prev_free: Option<u64> = None;
        let mut deltas: Vec<i64> = Vec::new();
        for round in 0..rounds {
            let tag = if vary {
                format!("r{round}_")
            } else {
                String::new()
            };
            let syms: Vec<crate::model::Symbol> = (0..symbols)
                .map(|i| crate::model::Symbol {
                    id: format!("{FILE}::{tag}sym{i}"),
                    name: format!("{tag}sym{i}"),
                    kind: crate::model::SymbolKind::Function,
                    span: crate::model::Span {
                        file: FILE.to_string(),
                        start_line: i as u32,
                        start_col: 0,
                        end_line: i as u32 + 1,
                        end_col: 0,
                    },
                    signature_hash: format!("{tag}h{i}"),
                    parent: None,
                    language: "rust".to_string(),
                    visibility: Some("public".to_string()),
                    docstring: None,
                    complexity: 1,
                    parameters: None,
                    return_type: None,
                    scip_id: None,
                })
                .collect();
            let extraction = crate::model::FileExtraction {
                file: FILE.to_string(),
                language: "rust".to_string(),
                content_hash: format!("{tag}fixed"),
                symbols: syms,
                relations: Vec::new(),
                statements: Vec::new(),
            };

            store
                .upsert_file(&extraction, crate::graph::Scope::SOLE)
                .unwrap_or_else(|e| panic!("[{label}] round {round} upsert failed: {e}"));
            store.checkpoint_if_idle(std::time::Duration::ZERO);

            let total = super::super::store_util::graph_family_bytes(&graph);
            let wal = super::super::store_util::graph_wal_bytes(&graph);
            let base = total.saturating_sub(wal);
            let per_table = live_pages(&store, ACCOUNTED_TABLES);
            let pages: u64 = per_table.iter().sum();
            let free = free_pages(&store);
            let rows = symbol_rows(&store);
            // Identical rounds re-upsert the same ids, so a correct upsert
            // leaves exactly `symbols` rows. This is the assertion that
            // separates the two explanations for page growth -- rows we
            // duplicated (ours) versus dead versions retained in pages the
            // table owns (the engine's) -- which produce the same curve and
            // need opposite fixes. #183 spent an entire investigation on that
            // distinction; this keeps it from having to be repeated.
            if !vary {
                assert_eq!(
                    rows as usize, symbols,
                    "[{label}] round {round}: re-upserting identical content must leave \
                     exactly {symbols} Symbol rows, found {rows} -- a write path is \
                     duplicating rows rather than replacing them"
                );
            }
            let free_s = free.map_or_else(|| "n/a".to_string(), |f| f.to_string());
            if round == 0 {
                round_zero = total;
                page_zero = per_table.clone();
            } else {
                deltas.push(total as i64 - prev as i64);
            }
            prev = total;
            prev_pages = per_table;
            prev_free = free;
            // Per-table, because the sum cannot say which table is growing.
            let breakdown = ACCOUNTED_TABLES
                .iter()
                .zip(&prev_pages)
                .map(|(t, n)| format!("{t} {n}"))
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "[{label}] round {round:>2}: base {base:>10}  wal {wal:>9}  \
                 total {total:>10}  rows {rows:>6}  live_pages {pages:>7}  free_pages {free_s:>7}  \
                 ({:.2}x round 0)  [{breakdown}]",
                total as f64 / round_zero.max(1) as f64
            );
        }

        // The plateau-vs-leak question in one line: a tail average near zero
        // means the residual is asymptotic; one that holds steady means the
        // graph grows without bound under churn, just slowly.
        let tail: Vec<i64> = deltas.iter().rev().take(10).copied().collect();
        let tail_avg = if tail.is_empty() {
            0.0
        } else {
            tail.iter().sum::<i64>() as f64 / tail.len() as f64
        };
        println!(
            "[{label}] SUMMARY: {} -> {} bytes ({:.2}x) over {rounds} rounds; \
             last {} rounds averaged {:+.0} bytes/round",
            round_zero,
            prev,
            prev as f64 / round_zero.max(1) as f64,
            tail.len(),
            tail_avg
        );
        // #183's question, put directly rather than inferred from file size.
        // Measured answer, which refuted the guess this instrument was built to
        // confirm: live pages do NOT stay flat (3.96x over 40 byte-identical
        // rounds) and free pages do NOT accumulate (they oscillate in a band),
        // so the curve is mostly real data pages, not retained slack. That puts
        // it in the #176/#178 class -- a write path re-appending data the graph
        // already holds -- rather than anything about engine reclamation.
        let first_pages: u64 = page_zero.iter().sum();
        let last_pages: u64 = prev_pages.iter().sum();
        println!(
            "[{label}] SUMMARY: {first_pages} -> {last_pages} live pages ({:.2}x), \
             {} free pages at the end, while bytes grew {:.2}x over the same {rounds} rounds",
            last_pages as f64 / first_pages.max(1) as f64,
            prev_free.map_or_else(|| "n/a".to_string(), |f| f.to_string()),
            prev as f64 / round_zero.max(1) as f64
        );
        // The attribution: one table at ~4x with the rest flat names the write
        // path to audit.
        for ((table, first), last) in ACCOUNTED_TABLES.iter().zip(&page_zero).zip(&prev_pages) {
            println!(
                "[{label}] SUMMARY: {table:<10} {first:>7} -> {last:>7} pages ({:.2}x)",
                *last as f64 / (*first).max(1) as f64
            );
        }

        (round_zero, prev)
    }

    #[test]
    #[ignore = "measurement: prints a growth curve, asserts only the row invariant"]
    fn identical_content_churn_page_reuse() {
        measure_churn("identical", 40, 2_000, false);
    }

    #[test]
    #[ignore = "measurement: prints a growth curve, asserts nothing"]
    fn changing_content_churn_page_reuse() {
        measure_churn("changing", 40, 2_000, true);
    }

    /// The invariant whose absence let #175-#179 each ship one at a time
    /// (#183). The growth breaker (#100) is a *ratio tripwire consulted
    /// between operations*, so it cannot express "this round changed nothing
    /// and should therefore have cost ~nothing" -- which is how sittir
    /// reported four consecutive clean rounds while going 77MB -> 388MB.
    ///
    /// The bound is measured, not guessed: 40 rounds of re-upserting
    /// byte-identical content settle at 5.98x round 0 on lbug today (see
    /// `identical_content_churn_page_reuse` for the full curve). 10x leaves
    /// real headroom above that while still catching the regression class
    /// that matters -- #153 carried one graph 21MB -> 18486MB inside a single
    /// call, about 880x.
    ///
    /// Deliberately NOT a no-growth assertion. #183's measurements settled why,
    /// after this comment twice asserted a wrong cause -- both retractions are
    /// kept here, because the distinction they turn on is easy to re-lose.
    ///
    /// Four series over 40 byte-identical rounds: the `Symbol` row count holds
    /// at exactly 2000, `Symbol`'s `num_pages` grows 4.05x, `fsm_info`'s free
    /// list oscillates with no trend, and file bytes grow 5.98x. Rows flat means
    /// `upsert_file` is logically correct and duplicates nothing. So the page
    /// growth is *deleted row versions still occupying pages the table itself
    /// owns* -- they never reach the free-space manager, which is exactly why
    /// the free list stays flat while Symbol's pages quadruple, and nothing
    /// compacts them. That is neither the "lbug reclaims freed pages only
    /// partially" story this comment told first, nor the "a write path
    /// re-appends data (the #176/#178 class)" story it told second.
    ///
    /// Hence *some* growth under identical churn is expected, and what must not
    /// regress is its order of magnitude. Tighten this bound only if the engine
    /// gains a compaction path: v0.20.4 has none, which
    /// `does_the_engine_accept_a_compaction_statement` pins, leaving
    /// rebuild-and-swap (`infigraph rebuild`) as the only reclamation route.
    ///
    /// `#[ignore]`d because 40 rounds costs ~26s; the pre-commit hook runs it
    /// explicitly, alongside the other perf gates.
    #[test]
    #[ignore = "perf gate: ~26s, run by the pre-commit hook"]
    fn unchanged_content_churn_stays_within_its_measured_bound() {
        let (first, last) = measure_churn("bound", 40, 2_000, false);
        let ratio = last as f64 / first.max(1) as f64;
        assert!(
            ratio < 10.0,
            "40 rounds of re-upserting identical content grew the graph {first} -> {last} \
             bytes ({ratio:.2}x round 0), past the 10x bound. Measured at 5.98x when #183 \
             was filed. `measure_churn` asserts the row count separately, so this is about \
             space rather than correctness: expect either more dead space retained per round \
             in the `Symbol` table, or fresh allocation overhead on top of it. The per-table \
             page and free-page lines in the output say which."
        );
    }

    /// #149: an idle daemon used to sit indefinitely on an uncheckpointed
    /// WAL, and while it did, every NEW external read-only open was refused
    /// -- observed on sittir with a 6.6MB WAL held for ~45 minutes, and
    /// again three times on 2026-09-09. Readers already holding the graph
    /// were unaffected, so it presented as "some tools work, new ones fail".
    /// Only a `daemon-restart` cleared it, because idleness is precisely
    /// what fails to trigger a fold.
    ///
    /// The cherry-picked checkpoint window only folded on the NEXT WRITE
    /// (`checkpoint_if_wal_large` via `write_lock`), which an idle daemon by
    /// definition never performs -- the "hook location wrong" of ca6cfde.
    #[test]
    fn an_idle_wal_is_folded_into_the_base_image() {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        {
            let conn = store.connection().unwrap();
            for i in 0..200 {
                conn.query(&format!(
                    "CREATE (:File {{vkey: 'v0:f{i}.rs', id: 'f{i}.rs', name: 'f{i}.rs', path: 'f{i}.rs', \
                     language: 'rust', symbol_count: 0}})"
                ))
                .unwrap();
            }
        }

        let wal_before: u64 = super::wal_family_paths(&graph)
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        assert!(
            wal_before > 0,
            "precondition: 200 writes must outrun lbug's own fold schedule. \
             auto_checkpoint is ON (see Database::new) -- this races it rather \
             than relying on it being disabled, which ca6cfde's revert undid"
        );

        // Zero threshold: the WAL is idle the instant nothing is writing.
        store.checkpoint_if_idle(std::time::Duration::ZERO);

        let wal_after: u64 = super::wal_family_paths(&graph)
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        assert!(
            wal_after < wal_before,
            "an idle WAL must be folded into the base image, leaving new readers \
             able to open it (was {wal_before} bytes, now {wal_after})"
        );
    }

    /// A still-busy WAL must be left alone: folding under an active writer is
    /// what the checkpoint window exists to serialize, not something to do
    /// opportunistically.
    #[test]
    fn a_recently_written_wal_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        {
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();
        }
        let before: u64 = super::wal_family_paths(&graph)
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        // An hour of required idleness: this WAL was written milliseconds ago.
        store.checkpoint_if_idle(std::time::Duration::from_secs(3600));

        let after: u64 = super::wal_family_paths(&graph)
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        assert_eq!(before, after, "a WAL written just now must not be folded");
    }

    /// #166: once a `CHECKPOINT` on a handle has failed, that handle never
    /// issues another -- the one after a failure is what crashed (ladybug#924
    /// segfaulted mid-fold; a local reproduction SIGBUS'd) -- and both fold
    /// paths honour it, leaving the WAL for a fresh handle to fold.
    #[test]
    fn a_handle_whose_fold_failed_never_folds_again() {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        store
            .connection()
            .unwrap()
            .query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();
        let wal_before = super::super::store_util::graph_wal_bytes(&graph);
        assert!(wal_before > 0, "test setup: the write must leave a WAL");

        let _ = store
            .fold_failure
            .set("Buffer manager exception: the buffer pool is full".into());

        match store.checkpoint_if_idle(std::time::Duration::ZERO) {
            super::IdleFold::NotFolded(super::FoldError::Disabled(why)) => {
                assert!(why.contains("buffer pool is full"), "{why}")
            }
            other => panic!("a failed handle must refuse to fold, got {other:?}"),
        }
        assert_eq!(
            super::super::store_util::graph_wal_bytes(&graph),
            wal_before,
            "a disabled handle must leave the WAL untouched"
        );
    }

    /// #177: lbug's "committed, but the post-commit checkpoint failed" means
    /// the rows are durable -- the one COPY failure that must be neither
    /// retried nor replayed through a fallback -- and nothing else does.
    #[test]
    fn only_a_post_commit_checkpoint_failure_counts_as_committed() {
        assert!(super::is_committed_but_fold_failed(
            "Query execution failed: Transaction committed successfully, but the post-commit \
             checkpoint failed. The committed data is durable and will be recovered on restart: \
             Buffer manager exception: Unable to allocate memory! The buffer pool is full and no \
             memory could be freed!"
        ));
        for other in [
            "Timeout waiting for active write transactions to leave the system before checkpointing.",
            "Copy exception: Found duplicated primary key value abc, which violates the uniqueness \
             constraint of the primary key column.",
            "IO exception: Cannot read from file: graph fileDescriptor: 6",
            "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no \
             memory could be freed!",
        ] {
            assert!(!super::is_committed_but_fold_failed(other), "{other}");
        }
    }

    /// #177: stopping on a committed write whose fold failed latches the
    /// handle exactly as a failed `CHECKPOINT` does, so the daemon reopens it
    /// instead of folding on it again; any other failure leaves it alone.
    #[test]
    fn a_committed_write_whose_fold_failed_stops_and_latches_the_handle() {
        let dir = tempfile::tempdir().unwrap();
        let store = super::GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        store
            .connection()
            .unwrap()
            .query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();

        assert!(store
            .stop_if_committed_but_fold_failed("Copy exception: duplicated primary key value")
            .is_none());
        assert!(
            store.fold_failure.get().is_none(),
            "an ordinary COPY failure must not latch"
        );

        let stop = store
            .stop_if_committed_but_fold_failed(
                "Transaction committed successfully, but the post-commit checkpoint failed. \
                 The committed data is durable and will be recovered on restart",
            )
            .expect("a committed write must stop its caller");
        assert!(stop.to_string().contains("not retried"), "{stop}");
        match store.checkpoint_if_idle(std::time::Duration::ZERO) {
            super::IdleFold::NotFolded(super::FoldError::Disabled(why)) => {
                assert!(why.contains("post-commit checkpoint failed"), "{why}")
            }
            other => panic!("the latched handle must refuse to fold, got {other:?}"),
        }
    }

    /// A `CHECKPOINT` that times out behind an open write transaction only
    /// found the database busy. It must not latch the handle, or the daemon
    /// reopens a healthy graph whenever a fold races a write.
    #[test]
    fn a_fold_blocked_by_an_open_transaction_is_busy_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        let writer = store.connection().unwrap();
        writer.query("BEGIN TRANSACTION").unwrap();
        writer
            .query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();

        let blocked = store.checkpoint_now(&graph);
        writer.query("ROLLBACK").unwrap();

        assert!(
            matches!(blocked, Err(super::FoldError::Busy(_))),
            "an open transaction must read as busy: {blocked:?}"
        );
        assert!(store.fold_failure.get().is_none(), "busy must not latch");
        assert!(
            store.checkpoint_now(&graph).is_ok(),
            "once the transaction is gone the same handle must fold"
        );
    }

    /// A write in flight holds the writer lock and has an open transaction. The
    /// fold must not start: CHECKPOINT would wait for that transaction, which
    /// is what hung sittir's daemon for 16+ minutes. The answer is `NotDue` (the
    /// daemon asks again), and once the write is over the same handle folds.
    #[test]
    fn a_fold_is_not_due_while_a_write_is_in_flight_and_folds_after() {
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        let writer_lock = store.write_lock().unwrap();
        let writer = store.connection().unwrap();
        writer.query("BEGIN TRANSACTION").unwrap();
        writer
            .query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();
        assert!(
            super::super::store_util::graph_wal_bytes(&graph) > 0,
            "the test needs a WAL to fold, or NotDue would prove nothing"
        );

        let in_flight = store.checkpoint_if_idle(std::time::Duration::ZERO);
        assert!(
            matches!(in_flight, super::IdleFold::NotDue),
            "a fold during a write must not run CHECKPOINT: {in_flight:?}"
        );

        writer.query("ROLLBACK").unwrap();
        drop(writer_lock);
        assert!(
            matches!(
                store.checkpoint_if_idle(std::time::Duration::ZERO),
                super::IdleFold::Folded
            ),
            "the same handle must fold once the write is over"
        );
    }

    /// The classifier, on lbug's real messages: the busy timeout observed
    /// above, and the two failures from sittir's daemon log that preceded a
    /// corrupt WAL.
    #[test]
    fn only_a_transaction_timeout_is_a_transient_checkpoint_failure() {
        assert!(super::is_transient_checkpoint_failure(
            "Query execution failed: Timeout waiting for active write transactions to leave \
             the system before checkpointing. If you have an open write transaction, please \
             close it and try again."
        ));
        for fatal in [
            "Query execution failed: Buffer manager exception: Unable to allocate memory! The \
             buffer pool is full and no memory could be freed!",
            "Query execution failed: IO exception: Cannot read from file: graph \
             fileDescriptor: 5 numBytesRead: 0",
        ] {
            assert!(!super::is_transient_checkpoint_failure(fatal), "{fatal}");
        }
    }

    /// A graph already past its absolute ceiling is refused growth on every
    /// write path; the fold must honour the same verdict rather than be the
    /// one path left writing into it (#166). A refusal is a guard, not a
    /// failure: the handle stays usable once the graph is back in bounds.
    #[test]
    fn a_fold_past_the_absolute_ceiling_is_guarded_not_attempted() {
        let _env = super::super::store_util::MAX_BYTES_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The project layer (#160) applies only to a store inside a real
        // `.infigraph`; one byte is a ceiling any graph exceeds.
        let root = tempfile::tempdir().unwrap();
        let graph = root
            .path()
            .join(".infigraph")
            .join(crate::graph::names::STEM);
        let store = super::GraphStore::open(&graph).unwrap();
        store
            .connection()
            .unwrap()
            .query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();
        std::fs::write(
            crate::settings_file::project_config_path(root.path()),
            "[graph]\nmax_bytes = 1\n",
        )
        .unwrap();

        let fold = store.checkpoint_if_idle(std::time::Duration::ZERO);

        match fold {
            super::IdleFold::NotFolded(super::FoldError::Guarded(why)) => {
                assert!(why.contains("absolute ceiling"), "{why}")
            }
            other => panic!("expected a guarded fold, got {other:?}"),
        }
        assert!(store.fold_failure.get().is_none(), "a guard must not latch");
    }

    /// Pins ladybug#924, fixed in lbug 0.20.3 (#166). Every `CHECKPOINT`
    /// orphaned its shadow-file handle, and the frame groups each handle
    /// allocates were never reclaimed, so a long-lived writer that folds
    /// often -- the daemon's idle fold runs after every quiet write -- leaked
    /// until the buffer manager refused. Issuing `CHECKPOINT` on a handle in
    /// that state then crashed mid-fold and left the file unopenable. Sittir
    /// logged ~1,600 failing folds with "the buffer pool is full" before its
    /// WAL was found corrupt.
    ///
    /// The shape is upstream's own test: 50 write + `CHECKPOINT` cycles under
    /// a 64 MiB `max_db_size`, which 0.20.2 exhausts on the 7th fold. It runs
    /// against the raw `Database` so it pins the dependency, not our wrapper:
    /// an lbug bump that regresses this fails here, not on a user's daemon.
    /// #183 research probe: does the ENGINE accept a compaction statement,
    /// even though lbug 0.20.4's Rust bindings expose none?
    ///
    /// The bindings' whole public surface is query/prepare/execute/arrow +
    /// `SystemConfig`'s seven knobs -- no vacuum, compact or reclaim. But
    /// `Connection::query` passes arbitrary statements through (this repo
    /// already issues `CHECKPOINT` that way), and lbug's extensions are
    /// dynamically-loaded C++ libraries rather than typed Rust, so any such
    /// capability would arrive as a *statement*. That is what this checks.
    ///
    /// Interpretation rule, fixed before running so the output cannot be read
    /// selectively: a **parser** error means the statement does not exist; a
    /// **semantic** error (unknown table, wrong arity) means it DOES exist and
    /// was called wrongly. Those are opposite conclusions, so full error text
    /// is printed rather than a pass/fail.
    ///
    /// `CALL storage_info` is the one worth hoping for: if it reports page
    /// counts, #183's central question stops being an inference from file size
    /// and becomes a direct measurement of whether freed pages get reused.
    ///
    /// Run: `cargo test -p infigraph-core --lib -- --ignored --nocapture
    /// does_the_engine_accept_a_compaction_statement`
    #[test]
    #[ignore = "research probe for #183: prints engine capabilities, asserts only the controls"]
    fn does_the_engine_accept_a_compaction_statement() {
        use crate::graph::rows::Rows;
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join(crate::graph::names::STEM);
        let db = Database::new(&graph, SystemConfig::default()).unwrap();
        let conn = Connection::new(&db).unwrap();

        conn.query("CREATE NODE TABLE Node(id STRING, payload STRING, PRIMARY KEY(id))")
            .unwrap();

        // Churn first, so a statement that does exist can be measured for
        // whether it actually reclaims -- not merely whether it parses.
        let payload = "x".repeat(2_000);
        for i in 0..2_000 {
            conn.query(&format!(
                "CREATE (:Node {{id: 'n{i}', payload: '{payload}'}})"
            ))
            .unwrap();
        }
        conn.query("MATCH (n:Node) DELETE n").unwrap();
        conn.query("CHECKPOINT").unwrap();
        let after_churn = std::fs::metadata(&graph).map(|m| m.len()).unwrap_or(0);
        println!("[#183] size after insert+delete+checkpoint: {after_churn}");

        // Controls first: if these fail, the harness is wrong and nothing
        // below can be trusted.
        // Table functions need a RETURN: a bare `CALL db_version()` fails with
        // "Only standalone table functions can be called without return
        // statement", which is a *binder* error proving the function exists.
        for control in ["CHECKPOINT", "CALL db_version() RETURN *"] {
            let r = conn.query(control);
            println!(
                "[#183] CONTROL {control:<28} => {}",
                match &r {
                    Ok(_) => "OK".to_string(),
                    Err(e) => format!("ERR: {e}"),
                }
            );
            assert!(
                r.is_ok(),
                "control statement {control} must succeed, else the probe proves nothing"
            );
        }

        for candidate in [
            "VACUUM",
            "COMPACT",
            "OPTIMIZE",
            "CALL vacuum() RETURN *",
            "CALL compact() RETURN *",
            "CALL force_checkpoint() RETURN *",
            "CALL storage_info('Node') RETURN *",
            "CALL show_tables() RETURN *",
            "CALL show_functions() RETURN *",
        ] {
            match conn.query(candidate) {
                Ok(res) => {
                    // The result *is* an Iterator (see `LocalExec::query_rows`
                    // and `existing_ids`), so it is consumed directly.
                    let rows: Vec<String> = Rows::from(res)
                        .map(|row| {
                            row.iter()
                                .map(|v| v.to_string())
                                .collect::<Vec<_>>()
                                .join(" | ")
                        })
                        .take(8)
                        .collect();
                    let size = std::fs::metadata(&graph).map(|m| m.len()).unwrap_or(0);
                    println!(
                        "[#183] ACCEPTED {candidate:<28} => size {size} (was {after_churn}); rows: {rows:?}"
                    );
                }
                Err(e) => println!("[#183] rejected {candidate:<28} => {e}"),
            }
        }
    }

    #[test]
    fn repeated_checkpoints_do_not_exhaust_the_database_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(
            dir.path().join(crate::graph::names::STEM),
            SystemConfig::default()
                .buffer_pool_size(32 * 1024 * 1024)
                .max_db_size(64 * 1024 * 1024),
        )
        .unwrap();
        let conn = Connection::new(&db).unwrap();
        conn.query("CREATE NODE TABLE Node(id STRING, payload STRING, PRIMARY KEY(id))")
            .unwrap();
        let payload = "x".repeat(200);
        for cycle in 0..50 {
            conn.query(&format!(
                "MERGE (n:Node {{id: 'node-{}'}}) SET n.payload = '{payload}'",
                cycle % 5
            ))
            .unwrap_or_else(|e| panic!("write {cycle} failed: {e}"));
            conn.query("CHECKPOINT")
                .unwrap_or_else(|e| panic!("checkpoint {cycle} failed: {e}"));
        }
    }
    use super::*;

    fn write_holder_lock(lock_path: &Path, pid: u32) {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let info = lockfile::LockInfo {
            pid,
            role: "test".to_string(),
            build_hash: "test".to_string(),
            acquired_at: 0,
            last_heartbeat: 0,
            holder_started_at: 0,
        };
        std::fs::write(lock_path, serde_json::to_string(&info).unwrap()).unwrap();
    }

    /// A PID essentially guaranteed not to be a running process, standing
    /// in for "the write lock's recorded holder is dead" across these tests.
    const DEAD_PID: u32 = 999_999;

    #[test]
    fn unclean_shutdown_wal_holder_flags_wal_plus_dead_holder() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        let lock_path = db_lock_path(&db_path);
        write_holder_lock(&lock_path, DEAD_PID);

        assert_eq!(
            unclean_shutdown_wal_holder(&db_path, &lock_path),
            Some(DEAD_PID)
        );
    }

    #[test]
    fn unclean_shutdown_wal_holder_ignores_a_live_holder() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        let lock_path = db_lock_path(&db_path);
        write_holder_lock(&lock_path, std::process::id());

        assert_eq!(
            unclean_shutdown_wal_holder(&db_path, &lock_path),
            None,
            "a live writer's WAL is routine, not a signal to refuse opening"
        );
    }

    #[test]
    fn unclean_shutdown_wal_holder_ignores_no_wal_even_with_a_dead_holder() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        let lock_path = db_lock_path(&db_path);
        write_holder_lock(&lock_path, DEAD_PID);

        assert_eq!(
            unclean_shutdown_wal_holder(&db_path, &lock_path),
            None,
            "a dead holder alone (no WAL) means nothing was left mid-replay"
        );
    }

    #[test]
    fn unclean_shutdown_wal_holder_ignores_a_wal_with_no_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        let lock_path = db_lock_path(&db_path);

        assert_eq!(
            unclean_shutdown_wal_holder(&db_path, &lock_path),
            None,
            "can't confirm a dead holder without a lock payload to read -- conservative by design"
        );
    }

    /// Regression test for github.com/pradeepmouli/infigraph#92: a stale WAL
    /// from a dead process used to be handed straight to `kuzu::Database::new`,
    /// which crashed the whole process with SIGBUS deep inside WAL replay --
    /// before any `Result` existed to catch it. Both `open` and
    /// `open_read_only` must refuse up front instead.
    #[test]
    fn open_refuses_a_graph_with_an_unreplayed_wal_from_a_dead_process() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        // Large enough to pass `validate_db_file`'s truncation check -- this
        // test is about the WAL-replay guard, not that one.
        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);

        let err = GraphStore::open(&db_path)
            .map(|_| ())
            .expect_err("must refuse rather than attempt Database::new");
        assert!(err.to_string().contains("unreplayed WAL"), "{err}");
        assert!(err.to_string().contains(&DEAD_PID.to_string()), "{err}");

        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .expect_err("read-only open must refuse too");
        assert!(err.to_string().contains("unreplayed WAL"), "{err}");
        assert!(
            err.downcast_ref::<GraphCorruption>().is_some(),
            "read-only path's error must downcast to GraphCorruption so callers that route to \
             quarantine (R3.1.2) can catch it: {err}"
        );
    }

    #[test]
    fn open_read_only_or_degrade_falls_back_to_the_previous_pool() {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path();
        let db_path = infigraph_dir.join(crate::graph::names::STEM);

        // Seed a real, openable "previous" graph a full reindex would have
        // retired -- open+init it via the normal write path, then rename it
        // aside exactly as `quarantine::retire_previous_graph` would.
        GraphStore::open(&db_path).unwrap();
        let previous_path = infigraph_dir.join(crate::graph::names::sibling(".previous.111"));
        std::fs::rename(&db_path, &previous_path).unwrap();

        // Recreate the live path as a dead-holder-WAL scenario.
        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            infigraph_dir.join(crate::graph::names::sibling(".wal")),
            b"stub wal",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);

        let (store, reason) = GraphStore::open_read_only_or_degrade(&db_path).unwrap();
        drop(store);

        match reason {
            Some(DegradeReason::PreCrashSnapshot { snapshot_path, .. }) => {
                assert_eq!(snapshot_path, previous_path);
            }
            other => panic!("expected PreCrashSnapshot degrade, got {other:?}"),
        }
        assert!(
            crate::recovery::pending_recovery(infigraph_dir),
            "sentinel must be left for the daemon coordinator to pick up"
        );
        assert!(
            !db_path.exists(),
            "the dead-holder graph must have been quarantined"
        );
    }

    #[test]
    fn open_read_only_or_degrade_refuses_with_rebuild_in_progress_wording_when_no_fallback_exists()
    {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path();
        let db_path = infigraph_dir.join(crate::graph::names::STEM);

        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            infigraph_dir.join(crate::graph::names::sibling(".wal")),
            b"stub wal",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);

        let err = GraphStore::open_read_only_or_degrade(&db_path)
            .map(|_| ())
            .expect_err("no .previous. pool entry exists -- must refuse");
        assert!(
            err.to_string().contains("automatically rebuilt"),
            "must say a rebuild is already in progress, not tell the human to run --full: {err}"
        );
    }

    #[test]
    fn open_read_only_or_degrade_refuses_distinctly_once_the_crash_loop_breaker_has_tripped() {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path();
        std::fs::create_dir_all(infigraph_dir).unwrap();
        crate::recovery::write_crash_loop_marker(infigraph_dir, &[1, 2]).unwrap();

        let db_path = infigraph_dir.join(crate::graph::names::STEM); // doesn't need to exist for this path
        let err = GraphStore::open_read_only_or_degrade(&db_path)
            .map(|_| ())
            .expect_err("crash-loop marker must short-circuit to a refusal");
        assert!(
            err.to_string().contains("crash-loop"),
            "must be the distinct crash-loop wording, not the generic quarantine message: {err}"
        );
    }

    /// A WAL that no longer exists is not corruption.
    ///
    /// CI produced `graph corruption detected: failed to open kuzu db
    /// (read-only): IO exception: Cannot open file .../graph.wal: No such
    /// file or directory` -- a verdict that routes to quarantine, over a file
    /// that was removed *because* its contents were safely checkpointed in.
    /// The live-holder arm cannot cover it: a checkpoint that just finished
    /// may leave no holder at all, which is exactly the `None` case here.
    #[test]
    fn a_wal_that_vanished_mid_open_is_retryable_not_corruption() {
        let err = classify_read_only_open_failure(
            "failed to open kuzu db (read-only): IO exception: Cannot open file \
             /tmp/x/.infigraph/graph.wal: No such file or directory"
                .to_string(),
            None,
        );
        assert!(
            err.downcast_ref::<GraphCorruption>().is_none(),
            "a missing WAL must not be classified as corruption: {err}"
        );
        assert!(
            is_transient_wal_open_race_error(&err),
            "and it must stay recognisable as retryable: {err}"
        );
    }

    /// Regression test (adversarial review of R3.1.4): `open_read_only_or_degrade`
    /// used to call `quarantine_graph` without holding `graph.lock`, despite
    /// `quarantine_graph`'s explicit caller-holds-the-lock contract. A reader
    /// that peeked a dead-holder WAL could still be racing a concurrent writer
    /// that legitimately rebuilds the graph in the meantime -- destroying a
    /// completed rebuild by quarantining it as if it were still corrupt.
    #[test]
    fn open_read_only_or_degrade_does_not_quarantine_a_graph_a_concurrent_writer_just_healed() {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path();
        let db_path = infigraph_dir.join(crate::graph::names::STEM);

        // Seed the dead-holder-WAL scenario the initial (pre-lock) peek must see.
        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            infigraph_dir.join(crate::graph::names::sibling(".wal")),
            b"stub wal",
        )
        .unwrap();
        let lock_path = db_lock_path(&db_path);
        write_holder_lock(&lock_path, DEAD_PID);

        // Hold the raw OS flock ourselves -- deliberately bypassing
        // `lockfile::acquire`'s identity stamp, which would overwrite the
        // dead-pid payload the pre-lock peek below needs to still see.
        // This forces the reader to block on acquisition exactly like a
        // real concurrent writer would.
        let held_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&held_file).unwrap();

        let infigraph_dir_owned = infigraph_dir.to_path_buf();
        let db_path_for_writer = db_path.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            // Simulate a completed concurrent rebuild while still holding
            // the raw flock, exactly as a real writer holds `graph.lock`
            // for its whole rebuild: replace the stub with a real,
            // cleanly-closed graph (no WAL sibling left behind), all
            // before releasing. Using `GraphStore::open` here would
            // self-deadlock -- it acquires this same lock internally.
            std::fs::remove_file(&db_path_for_writer).unwrap();
            std::fs::remove_file(infigraph_dir_owned.join(crate::graph::names::sibling(".wal")))
                .unwrap();
            Database::new(&db_path_for_writer, SystemConfig::default()).unwrap();
            fs2::FileExt::unlock(&held_file).unwrap();
        });

        let (store, reason) = GraphStore::open_read_only_or_degrade(&db_path).unwrap();
        writer.join().unwrap();
        drop(store);

        assert!(
            reason.is_none(),
            "graph was healed by the time the lock was acquired -- must open it normally, not degrade: {reason:?}"
        );
        assert!(
            db_path.exists(),
            "the concurrently-rebuilt graph must not have been quarantined"
        );
        assert!(
            !crate::recovery::pending_recovery(infigraph_dir),
            "no recovery sentinel should be left behind for a graph that was never actually quarantined"
        );
    }

    /// Probes IN PROCESS. The real probe re-invokes `current_exe()`, which in
    /// a test binary is libtest -- it would re-run this whole suite per call.
    /// Same open path the real probe child takes, so the dead-holder guard
    /// behaves identically.
    fn in_process_probe(graph: &Path) -> crate::probe::Probe {
        if GraphStore::open_read_only(graph).is_ok() {
            crate::probe::Probe::Opens
        } else {
            crate::probe::Probe::DoesNotOpen
        }
    }

    /// Every file in `dir` with its bytes, sorted, leaving out `skip` (the
    /// graph's lock file: recovery rewrites its payload, and it holds no graph
    /// data).
    fn dir_snapshot(dir: &Path, skip: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut out: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p != skip)
            .map(|p| {
                let bytes = std::fs::read(&p).unwrap_or_default();
                (p, bytes)
            })
            .collect();
        out.sort();
        out
    }

    /// A dead-holder graph with a WAL, as an earlier crash leaves it: the state
    /// that sends the read path to its probe. Returns the project root (the
    /// parent of `.infigraph`), the graph path and the lock path.
    fn dead_holder_graph() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let project = tempfile::tempdir().unwrap();
        let infigraph_dir = project.path().join(".infigraph");
        std::fs::create_dir_all(&infigraph_dir).unwrap();
        let db_path = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&db_path, vec![0u8; 37]).unwrap();
        std::fs::write(
            infigraph_dir.join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        let lock_path = db_lock_path(&db_path);
        write_holder_lock(&lock_path, DEAD_PID);
        (project, db_path, lock_path)
    }

    /// An undecided probe (killed, could not start, out of time) refuses the
    /// read, moves nothing, and reports `open-undecided` for the project. The
    /// graph's files are byte-identical afterwards.
    #[test]
    fn open_read_only_or_degrade_refuses_an_undecided_probe_and_leaves_the_graph_unchanged() {
        use crate::probe::Probe;
        let (project, db_path, lock_path) = dead_holder_graph();
        let infigraph_dir = db_path.parent().unwrap().to_path_buf();
        let before = dir_snapshot(&infigraph_dir, &lock_path);

        let err = GraphStore::open_read_only_or_degrade_with(&db_path, |_| Probe::Indeterminate)
            .err()
            .expect("an undecided probe must refuse the read");

        assert!(is_undecided_open(&err), "the typed error: {err:#}");
        assert!(format!("{err:#}").contains("NOT quarantined"), "{err:#}");
        assert_eq!(
            dir_snapshot(&infigraph_dir, &lock_path),
            before,
            "an undecided probe must not move, write or create a graph file"
        );
        let modes = crate::degraded::live::for_root(project.path());
        assert!(
            modes.iter().any(|n| n.key == "open-undecided"),
            "the refusal must say so through degraded mode: {modes:?}"
        );
        crate::degraded::clear_open_undecided(&infigraph_dir);
    }

    /// The classes an undecided open falls in. `verify` shows an open that is
    /// not a fault as a WARN, and its arm asks [`open_failure_is_not_a_fault`],
    /// so the decision is pinned here: not a fault, not retried in place, not
    /// corruption. `verify`'s own open never probes, so this is the only place
    /// that refusal's classification is checked end to end.
    #[test]
    fn an_undecided_open_is_not_a_fault_and_not_retried_in_place() {
        let err = anyhow::Error::new(UndecidedOpen {
            graph: "code.kuzu".to_string(),
        });
        assert!(open_failure_is_not_a_fault(&err));
        assert!(!is_transient_open_error(&err));
        assert!(is_undecided_open(&err));
        assert!(open_failure_is_not_corruption(&err));
    }

    /// A process that cannot probe at all (`Unavailable`) decides exactly as it
    /// did before probes could be undecided: the graph is quarantined, as with a
    /// probe that says "does not open". No undecided mode is reported.
    #[test]
    fn open_read_only_or_degrade_treats_an_unavailable_probe_as_does_not_open() {
        use crate::probe::Probe;
        let (project, db_path, _lock_path) = dead_holder_graph();

        let result = GraphStore::open_read_only_or_degrade_with(&db_path, |_| Probe::Unavailable);

        assert!(
            !db_path.exists(),
            "an unavailable probe quarantines, as a does-not-open verdict does"
        );
        let shown = format!("{:?}", result.err());
        assert!(
            !shown.contains("could not be checked"),
            "an unavailable probe is not an undecided one: {shown}"
        );
        let modes = crate::degraded::live::for_root(project.path());
        assert!(
            !modes.iter().any(|n| n.key == "open-undecided"),
            "{modes:?}"
        );
    }

    /// A graph the probe opens AS IT STANDS must never be quarantined, even
    /// though the pre-lock peek saw a dead holder.
    ///
    /// The reason this arises at all is `lockfile::acquire`: it stamps THIS
    /// process's identity into `graph.lock` before the recovery attempt runs,
    /// so by the time the probe opens the image the holder it reads is alive
    /// and `open_read_only`'s dead-holder guard no longer fires. Verified
    /// against the installed binary on one healthy graph + WAL: probing it
    /// with a dead pid in the lock is refused, with a live pid it opens.
    ///
    /// `try_recover_by_setting_wal_aside` therefore answers "already healthy"
    /// here -- which used to be the same `false` it returns for "not
    /// recoverable", and this call site quarantined a perfectly good index on
    /// the strength of it. `CodeIndex::init` never showed the bug because it
    /// re-probed itself afterwards; this path had no such backstop.
    #[test]
    fn open_read_only_or_degrade_keeps_a_healthy_graph_whose_dead_holder_was_stale() {
        let dir = tempfile::tempdir().unwrap();
        let infigraph_dir = dir.path();
        let db_path = infigraph_dir.join(crate::graph::names::STEM);

        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            conn.query(
                "CREATE (:File {vkey: 'v0:a.rs', id: 'a.rs', name: 'a.rs', path: 'a.rs', \
                 language: 'rust', symbol_count: 0})",
            )
            .unwrap();
        }
        // The two signals `unclean_shutdown_wal_holder` requires: a WAL
        // sibling that is present but perfectly readable, and a lock naming a
        // holder that is gone.
        std::fs::write(
            infigraph_dir.join(crate::graph::names::sibling(".wal")),
            b"",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);

        let (store, _) = GraphStore::open_read_only_or_degrade_with(&db_path, in_process_probe)
            .expect("a graph the probe opens must not be quarantined");
        drop(store);

        let names: Vec<String> = std::fs::read_dir(infigraph_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|n| n.contains("corrupt")),
            "a graph that opens must not be quarantined, got: {names:?}"
        );
        assert!(db_path.exists(), "the graph itself must still be there");
        assert!(
            !crate::recovery::pending_recovery(infigraph_dir),
            "no recovery sentinel should be left for a graph that was never corrupt"
        );
    }

    /// Regression test: a truncated graph file used to be handed straight to
    /// `kuzu::Database::new`, which parses a bogus size field from the header
    /// and either aborts the process (Linux) or segfaults later at read time
    /// (macOS, `BufferManager::optimisticRead`). The preflight must turn this
    /// into a normal `Err` so `CodeIndex::init`'s wipe-and-rebuild path runs.
    #[test]
    fn open_truncated_db_file_returns_err_instead_of_aborting() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(&db_path, b"garbage, way below one page").unwrap();

        let err = GraphStore::open(&db_path)
            .map(|_| ())
            .expect_err("truncated file must be rejected");
        assert!(
            err.to_string().contains("truncated/corrupt"),
            "unexpected error: {err}"
        );

        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .expect_err("truncated file must be rejected in read-only mode too");
        assert!(err.to_string().contains("truncated/corrupt"));
    }

    #[test]
    fn validate_db_file_accepts_missing_path_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        // Missing → fresh create, fine.
        assert!(validate_db_file(&dir.path().join("does-not-exist")).is_ok());
        // Directory (legacy layout) → fine.
        assert!(validate_db_file(dir.path()).is_ok());
    }

    #[test]
    fn schema_version_is_stamped_on_open_and_a_newer_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);

        // Fresh open stamps the current version; reopen proceeds fine.
        drop(GraphStore::open(&db_path).unwrap());
        let store = GraphStore::open(&db_path).unwrap();
        let conn = store.connection().unwrap();
        let mut result = conn
            .query("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version")
            .unwrap();
        let stamped: i64 = result
            .next()
            .and_then(|row| row.first().and_then(|v| v.to_string().parse().ok()))
            .unwrap();
        assert_eq!(stamped, super::super::schema::SCHEMA_VERSION);

        // Simulate a database written by a FUTURE binary.
        conn.query(&format!(
            "MATCH (g:GraphMeta {{id: 'singleton'}}) SET g.schema_version = {}",
            super::super::schema::SCHEMA_VERSION + 1
        ))
        .unwrap();
        drop(result);
        drop(conn);
        drop(store);

        let err = GraphStore::open(&db_path)
            .map(|_| ())
            .expect_err("a newer schema must be refused, not open-and-guessed");
        assert!(err.to_string().contains("newer infigraph"), "{err}");
        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .expect_err("read-only must refuse a newer schema too");
        assert!(err.to_string().contains("newer infigraph"), "{err}");
    }

    /// Schema 2 added `views` to every table. A binary that knows only schema 1 names no
    /// columns on some bulk loads, which fail on such a table, so it has to refuse the
    /// graph before it writes anything. This is the check that binary runs, with its own
    /// version in place of this build's.
    #[test]
    fn a_binary_that_knows_schema_one_refuses_schema_two() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());

        let db = Database::new(&db_path, SystemConfig::default()).unwrap();
        let this = super::super::schema::SCHEMA_VERSION;
        assert_eq!(read_stored_schema_version(&db), this);
        let err = refuse_schema_newer_than(&db, &db_path, 1)
            .expect_err("a binary of schema 1 must refuse a graph of a later schema");
        let text = err.to_string();
        assert!(text.contains("newer infigraph"), "{text}");
        assert!(text.contains(&format!("schema v{this}")), "{text}");
        assert!(text.contains("up to v1"), "{text}");
        refuse_schema_newer_than(&db, &db_path, this).expect("this build opens it");
    }

    /// Schema 3 keys the file rows by `vkey`. A binary that knows schema 2 creates those
    /// rows without a key, which the engine refuses one statement at a time and half way
    /// through a write, so it has to refuse the graph before it writes anything.
    #[test]
    fn a_binary_that_knows_schema_two_refuses_schema_three() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());

        let db = Database::new(&db_path, SystemConfig::default()).unwrap();
        let err = refuse_schema_newer_than(&db, &db_path, 2)
            .expect_err("a binary of schema 2 must refuse a graph of a later schema");
        let text = err.to_string();
        let this = super::super::schema::SCHEMA_VERSION;
        assert!(text.contains(&format!("schema v{this}")), "{text}");
        assert!(text.contains("up to v2"), "{text}");
    }

    /// Schema 4 moved the generation counters to `View` rows. A binary that knows only
    /// schema 3 would count its writes on `GraphMeta`, where nothing reads them any more,
    /// and every cache keyed by a generation would look current after its write.
    #[test]
    fn a_binary_that_knows_schema_three_refuses_schema_four() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());

        let db = Database::new(&db_path, SystemConfig::default()).unwrap();
        let err = refuse_schema_newer_than(&db, &db_path, 3)
            .expect_err("a binary of schema 3 must refuse a graph of schema 4");
        let text = err.to_string();
        let this = super::super::schema::SCHEMA_VERSION;
        assert!(text.contains(&format!("schema v{this}")), "{text}");
        assert!(text.contains("up to v3"), "{text}");
    }

    /// Schema 5 has `Module` rows say whether their file version was written to its end.
    /// A binary that knows only schema 4 trusts every `Module` row, so it would take a
    /// half-written version for an indexed file.
    #[test]
    fn a_binary_that_knows_schema_four_refuses_schema_five() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());

        let db = Database::new(&db_path, SystemConfig::default()).unwrap();
        assert!(read_stored_schema_version(&db) >= 5);
        let err = refuse_schema_newer_than(&db, &db_path, 4)
            .expect_err("a binary of schema 4 must refuse a graph of schema 5");
        let text = err.to_string();
        assert!(text.contains("newer infigraph"), "{text}");
        assert!(text.contains("up to v4"), "{text}");
    }

    /// The epoch check on a view's map: rows read before a commit say less than the
    /// commit, so a map made from them is not taken; but once a view has a map, a late
    /// load has nothing to add and is not a failure.
    #[test]
    fn a_map_read_before_a_commit_is_not_taken_and_a_late_one_is_not_a_failure() {
        use crate::graph::view_map::ViewMap;
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        let rows = |hash: &str| {
            ViewMap::from_rows(vec![("src/a.rs".to_string(), format!("src/a.rs@{hash}"))])
        };

        // A load reads the rows, then a commit lands before the load publishes.
        let before_commit = store.key_epoch();
        let mut commit = std::collections::HashMap::new();
        commit.insert((0u8, "src/a.rs".to_string()), Some("2222".to_string()));
        store.apply_key_changes(&commit);
        assert!(
            !store.publish_key_map(0, rows("1111"), before_commit),
            "rows read before the commit must be read again"
        );
        assert!(!store.key_map_is_loaded(0));

        // Read again, after the commit: taken.
        assert!(store.publish_key_map(0, rows("2222"), store.key_epoch()));
        assert_eq!(
            store.loaded_key_of(0, "src/a.rs::f").as_deref(),
            Some("src/a.rs::f@2222")
        );

        // A second load that raced the first and another commit: the view has its map,
        // which that commit changed where it stands. Nothing to read again.
        let stale = store.key_epoch();
        commit.insert((0u8, "src/a.rs".to_string()), Some("3333".to_string()));
        store.apply_key_changes(&commit);
        assert!(
            store.publish_key_map(0, rows("2222"), stale),
            "a view that already has its map is loaded"
        );
        assert_eq!(
            store.loaded_key_of(0, "src/a.rs::f").as_deref(),
            Some("src/a.rs::f@3333"),
            "and the late load does not put older rows over it"
        );
    }

    #[test]
    fn unstamped_or_older_schema_is_migrated_forward_and_restamped() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        {
            let store = GraphStore::open(&db_path).unwrap();
            let conn = store.connection().unwrap();
            // Roll the stamp back to "pre-versioning" (0).
            conn.query("MATCH (g:GraphMeta {id: 'singleton'}) SET g.schema_version = 0")
                .unwrap();
        }
        let store = GraphStore::open(&db_path).expect("older/unstamped must open and migrate");
        let conn = store.connection().unwrap();
        let mut result = conn
            .query("MATCH (g:GraphMeta {id: 'singleton'}) RETURN g.schema_version")
            .unwrap();
        let stamped: i64 = result
            .next()
            .and_then(|row| row.first().and_then(|v| v.to_string().parse().ok()))
            .unwrap();
        assert_eq!(
            stamped,
            super::super::schema::SCHEMA_VERSION,
            "open must re-stamp after migrating forward"
        );
    }

    #[test]
    fn wal_family_covers_the_appended_wal_and_its_temp_siblings() {
        let dir = tempfile::tempdir().unwrap();
        // An extensioned db name is the case `with_extension("wal")` gets
        // wrong ("docs.wal" instead of "docs.kuzu.wal"), so use it here.
        let db_path = dir.path().join("docs.kuzu");
        std::fs::write(&db_path, b"base image").unwrap();
        std::fs::write(dir.path().join("docs.kuzu.wal"), b"wal").unwrap();
        std::fs::write(dir.path().join("docs.kuzu.wal.checkpoint"), b"ckpt").unwrap();
        // Neither a different db's family nor the base image itself.
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"other db",
        )
        .unwrap();

        let mut found: Vec<String> = wal_family_paths(&db_path)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, vec!["docs.kuzu.wal", "docs.kuzu.wal.checkpoint"]);

        remove_wal_family(&db_path);
        assert!(!dir.path().join("docs.kuzu.wal").exists());
        assert!(!dir.path().join("docs.kuzu.wal.checkpoint").exists());
        assert!(db_path.exists(), "the base image must be left alone");
        assert!(
            dir.path()
                .join(crate::graph::names::sibling(".wal"))
                .exists(),
            "another database's WAL must be left alone"
        );
    }

    /// #137: the five `write_lock*.rs` tests computed their expected lock
    /// path with `db_path.with_extension("lock")`, which REPLACES an
    /// extension -- so on their "x.db" fixtures they watched "x.lock" while
    /// the store locked "x.db.lock" and never saw the lock as held. Pin the
    /// append-not-replace rule so the two can't drift apart again.
    #[test]
    fn db_lock_path_appends_rather_than_replacing_the_extension() {
        assert_eq!(
            db_lock_path(Path::new("/p/.infigraph/graph")),
            PathBuf::from("/p/.infigraph/graph.lock")
        );
        assert_eq!(
            db_lock_path(Path::new("/p/.infigraph/docs.kuzu")),
            PathBuf::from("/p/.infigraph/docs.kuzu.lock")
        );
        assert_eq!(
            db_lock_path(Path::new("/p/cross_thread.db")),
            PathBuf::from("/p/cross_thread.db.lock")
        );
        assert_ne!(
            db_lock_path(Path::new("/p/graph.rebuilding")),
            db_lock_path(Path::new("/p/graph")),
            "a rebuild scratch graph must not share the live graph's lock"
        );
    }

    #[test]
    fn wal_family_of_a_db_that_never_existed_is_empty_and_removal_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::REBUILDING);
        assert!(wal_family_paths(&db_path).is_empty());
        remove_wal_family(&db_path);
    }

    #[test]
    fn open_fresh_then_reopen_still_works_with_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        // Fresh create.
        drop(GraphStore::open(&db_path).expect("fresh create must succeed"));
        // Reopen of a valid db must pass the preflight.
        drop(GraphStore::open(&db_path).expect("reopen of valid db must succeed"));
    }

    #[test]
    fn ast_generation_starts_at_zero_and_bumps_monotonically() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        let store = GraphStore::open(&db_path).unwrap();

        assert_eq!(
            store.current_ast_generation().unwrap(),
            0,
            "a never-bumped graph reports ast_generation 0"
        );

        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();

        let first = store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        assert_eq!(first, 1, "the first bump creates the counter at 1");
        assert_eq!(store.current_ast_generation().unwrap(), 1);

        let second = store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        assert_eq!(second, 2, "each subsequent bump increments by 1");
        assert_eq!(store.current_ast_generation().unwrap(), 2);
    }

    #[test]
    fn scip_generation_starts_at_zero_and_stamps_to_the_ast_generation_it_enriched() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        let store = GraphStore::open(&db_path).unwrap();

        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();

        // AST-only writes (watcher batches, ordinary reindexes) must never
        // move scip_generation -- that's the entire point of R3.3.4's split.
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        assert_eq!(store.current_ast_generation().unwrap(), 2);
        assert_eq!(
            store.current_scip_generation().unwrap(),
            0,
            "ast bumps must not advance scip_generation"
        );

        // A SCIP import records WHICH ast generation it enriched, so
        // `ast_generation - scip_generation` is "writes since the last
        // enrichment" (what doctor and the daemon's R3.3.4a trigger compare)
        // -- not a running count of imports, which could never catch up.
        let stamped = store
            .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
            .unwrap();
        assert_eq!(stamped, 2);
        assert_eq!(store.current_scip_generation().unwrap(), 2);
        // And the reverse: a SCIP stamp must not advance ast_generation.
        assert_eq!(store.current_ast_generation().unwrap(), 2);

        // Two more AST writes: 2 behind. Re-enrich: caught up again.
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        store
            .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
            .unwrap();
        assert_eq!(store.current_scip_generation().unwrap(), 2);
        assert_eq!(
            store
                .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
                .unwrap(),
            4
        );
    }

    #[test]
    fn scip_stamp_records_the_generation_enrichment_started_from_not_import_time() {
        // The indexers run unlocked for minutes; drains that land meanwhile
        // are NOT in the .scip data. The import therefore stamps the
        // generation the enrichment started from (captured by the daemon),
        // capped at the current ast_generation and never moving backwards.
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        for _ in 0..5 {
            store
                .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
                .unwrap();
        }

        // Started at 3, five writes exist now: 2 of them are still stale.
        assert_eq!(
            store
                .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, Some(3))
                .unwrap(),
            3
        );
        // A captured value ahead of the graph (a full reindex reset the
        // counters underneath) is capped at what the graph actually has.
        assert_eq!(
            store
                .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, Some(10))
                .unwrap(),
            5
        );
        // Never backwards: a late-landing older import must not un-enrich.
        assert_eq!(
            store
                .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, Some(2))
                .unwrap(),
            5
        );
        // And the sentinel floor still holds for a captured 0.
        let fresh = GraphStore::open(&dir.path().join("graph2")).unwrap();
        let fresh_lock = fresh.write_lock().unwrap();
        let fresh_conn = fresh.connection().unwrap();
        assert_eq!(
            fresh
                .stamp_scip_generation_conn(&fresh_conn, &fresh_lock, Scope::SOLE, Some(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn scip_stamp_on_a_graph_with_no_ast_writes_still_reads_as_enriched() {
        // scip_generation == 0 is the "SCIP never ran" sentinel everywhere
        // (doctor, the daemon's staleness trigger). A stamp taken before any
        // AST write must therefore land at 1, not copy ast_generation's 0.
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        let lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();

        assert_eq!(
            store
                .stamp_scip_generation_conn(&conn, &lock, Scope::SOLE, None)
                .unwrap(),
            1
        );
        assert_eq!(store.current_scip_generation().unwrap(), 1);
        assert_eq!(store.current_ast_generation().unwrap(), 0);
    }

    /// Regression test: `open_read_only` on a nonexistent graph must fail
    /// with a clear, actionable error rather than falling through to Kuzu's
    /// own confusing "Cannot create an empty database under READ ONLY mode"
    /// (read-only mode can never create a database).
    /// The exact message lbug produced on sittir 2026-09-02 while an idle
    /// daemon held an uncheckpointed WAL. `infigraph verify` called it
    /// corruption three runs running and advised `index --full`; stopping
    /// that daemon checkpointed the WAL away and the same untouched file
    /// verified 4 PASS / 0 WARN / 0 FAIL. The graph was never damaged.
    const LIVE_WRITER_WAL_ERROR: &str =
        "failed to open kuzu db (read-only): Runtime exception: Corrupted wal file. \
         Read out invalid WAL record type.";

    #[test]
    fn a_live_writers_unreadable_wal_is_busy_not_corruption() {
        let err = classify_read_only_open_failure(LIVE_WRITER_WAL_ERROR.to_string(), Some(4242));

        assert!(
            err.downcast_ref::<GraphCorruption>().is_none(),
            "must not downcast to GraphCorruption -- that is the quarantine/rotate \
             signal, and this graph is merely busy: {err}"
        );
        assert!(
            is_transient_open_error(&err),
            "must stay retryable so open_kuzu_with_retry and verify treat it as a race: {err}"
        );
        assert!(
            err.to_string().contains("4242"),
            "must name the holder: {err}"
        );
        assert!(
            err.to_string().contains("not corruption"),
            "must say so in as many words, since the raw lbug text says 'Corrupted': {err}"
        );
    }

    /// The gap d6a742f left open, seen live on 2026-09-04.
    ///
    /// A daemon keeps the database open for its whole session but takes
    /// `graph.lock` only around write transactions, and the lockfile blanks
    /// the payload on release. Between transactions the file is open, the WAL
    /// is uncheckpointed, and the payload is empty -- so the payload alone
    /// reports "no live holder" and a healthy graph gets classified as
    /// corrupt. `lsof` showed exactly this: the daemon holding a 135MB graph
    /// with a 1.2MB WAL while `graph.lock` was zero bytes.
    #[test]
    fn an_open_file_stands_in_for_an_empty_lock_payload() {
        assert_eq!(
            live_graph_writer_from(None, &[10642]),
            Some(10642),
            "an empty payload must not outrank a process demonstrably holding the graph open"
        );
    }

    /// The payload is the precise signal, so it wins when it has one --
    /// the file probe only ever fills the gap where it does not.
    #[test]
    fn the_lock_payload_outranks_the_file_probe() {
        assert_eq!(live_graph_writer_from(Some(4242), &[10642]), Some(4242));
    }

    /// `pids_holding_file` returns empty for "unknown" (no implementation
    /// outside Linux/macOS) as well as for "nobody", so an empty list must
    /// leave the verdict exactly where it was -- this probe can add
    /// confidence that a writer exists, never prove one absent.
    #[test]
    fn no_holders_at_all_changes_nothing() {
        assert_eq!(live_graph_writer_from(None, &[]), None);
    }

    #[test]
    fn a_wal_in_the_project_path_is_not_a_wal_failure() {
        // Found by replaying the sittir evidence under `.../walprobe/`: a
        // permission error became a corruption verdict through the path.
        for dir in ["walprobe", "wallet-app", "my_wal", "pre-wal", "wal"] {
            let err = classify_read_only_open_failure(
                format!(
                    "failed to open kuzu db (read-only): IO exception: Cannot open file \
                     /tmp/{dir}/.infigraph/code.kuzu: Permission denied"
                ),
                None,
            );
            assert!(
                err.downcast_ref::<GraphCorruption>().is_none(),
                "{dir}: a path is not a WAL: {err}"
            );
        }
        for msg in [
            "Corrupted wal file. Read out invalid WAL record type.",
            "IO exception: Cannot read file /tmp/walprobe/.infigraph/code.kuzu.wal",
            "IO exception: bad header in /tmp/x/.infigraph/code.kuzu.wal.checkpoint",
        ] {
            let err = classify_read_only_open_failure(msg.to_string(), None);
            assert!(
                err.downcast_ref::<GraphCorruption>().is_some(),
                "{msg}: a real WAL failure stays corruption"
            );
        }
    }

    #[test]
    fn the_same_wal_failure_with_no_live_holder_is_still_corruption() {
        let err = classify_read_only_open_failure(LIVE_WRITER_WAL_ERROR.to_string(), None);
        assert!(
            err.downcast_ref::<GraphCorruption>().is_some(),
            "with nobody holding the graph there is no race to blame -- real damage must \
             still reach the quarantine path: {err}"
        );
    }

    #[test]
    fn a_non_wal_open_failure_is_never_corruption_either_way() {
        for holder in [Some(4242), None] {
            let err = classify_read_only_open_failure(
                "failed to open kuzu db (read-only): Permission denied".to_string(),
                holder,
            );
            assert!(
                err.downcast_ref::<GraphCorruption>().is_none(),
                "an unrelated open failure must not be dressed up as corruption: {err}"
            );
        }
    }

    /// #146: a deliberate hard exit mid-write manufactures exactly the
    /// dead-holder state the R3.1.3 guard refuses, and the guard cannot tell
    /// it apart from an unexplained death -- so the user is told their graph
    /// may be corrupt when in fact the daemon shut itself down. The rebuild
    /// is still required (the WAL is still unreplayable), but the refusal
    /// must say which happened.
    #[test]
    fn a_recorded_hard_exit_explains_itself_in_the_dead_holder_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);

        // Without a marker: the bare refusal, as before.
        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("unreplayed WAL"), "{err}");
        assert!(
            !err.to_string().contains("on purpose"),
            "nothing recorded, so nothing to explain: {err}"
        );

        // With a marker naming that pid: the refusal says what happened.
        let payload = serde_json::json!({
            "pid": DEAD_PID,
            "reason": "daemon graceful shutdown exceeded its budget",
            "phase": "scip-import (x113000)",
            "at": 1_788_400_000u64,
        });
        std::fs::write(
            crate::recovery::unclean_exit_marker_path(dir.path()),
            serde_json::to_string(&payload).unwrap(),
        )
        .unwrap();

        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("hard-exited on purpose"), "{msg}");
        assert!(
            msg.contains("graceful shutdown exceeded its budget"),
            "{msg}"
        );
        assert!(
            msg.contains("scip-import"),
            "must name the write in flight: {msg}"
        );
        assert!(
            msg.contains("rather than damage"),
            "must not leave the reader thinking the graph is corrupt: {msg}"
        );
        assert!(
            msg.contains("infigraph rebuild"),
            "the rebuild is still required either way: {msg}"
        );
        assert!(
            err.downcast_ref::<GraphCorruption>().is_some(),
            "still routes to quarantine -- the WAL really is unreplayable"
        );
    }

    /// A marker from some *other* process must not explain away this death.
    #[test]
    fn a_hard_exit_marker_for_a_different_pid_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        std::fs::write(&db_path, vec![0u8; MIN_DB_FILE_SIZE as usize]).unwrap();
        std::fs::write(
            dir.path().join(crate::graph::names::sibling(".wal")),
            b"wal",
        )
        .unwrap();
        write_holder_lock(&db_lock_path(&db_path), DEAD_PID);
        std::fs::write(
            crate::recovery::unclean_exit_marker_path(dir.path()),
            serde_json::json!({
                "pid": DEAD_PID + 1,
                "reason": "someone else's exit",
                "phase": serde_json::Value::Null,
                "at": 1u64,
            })
            .to_string(),
        )
        .unwrap();

        let err = GraphStore::open_read_only(&db_path)
            .map(|_| ())
            .unwrap_err();
        assert!(
            !err.to_string().contains("on purpose"),
            "a marker for another pid must not be used to explain this one: {err}"
        );
    }

    /// The marker is inert once the WAL is gone, so it must not survive to
    /// mislabel a later death.
    #[test]
    fn a_stale_hard_exit_marker_is_cleared_by_an_open_with_no_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());
        let marker = crate::recovery::unclean_exit_marker_path(dir.path());
        std::fs::write(&marker, serde_json::json!({"pid": DEAD_PID}).to_string()).unwrap();

        drop(GraphStore::open(&db_path).unwrap());
        assert!(!marker.exists(), "a WAL-free open must clear it");
    }

    #[test]
    fn open_read_only_on_missing_graph_gives_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);

        let err = match GraphStore::open_read_only(&db_path) {
            Ok(_) => panic!("expected an error opening a nonexistent graph read-only"),
            Err(e) => e,
        };

        assert!(
            err.to_string().contains("run `infigraph index` first"),
            "expected the actionable no-graph-yet message, got: {err}"
        );
    }

    #[test]
    fn open_read_only_succeeds_once_the_graph_has_been_created() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::graph::names::STEM);
        drop(GraphStore::open(&db_path).unwrap());

        GraphStore::open_read_only(&db_path).unwrap();
    }

    /// The write pool must never be left at lbug's auto-detected size.
    ///
    /// A `bufferPoolSize` of 0 makes lbug take 0.8 x physical memory
    /// (`DEFAULT_PHY_MEM_SIZE_RATIO_FOR_BM` in `common/constants.h`). On the
    /// 48GB machine where this was found that is 38.4GB, and two daemons were
    /// caught at ~39GB. So zero is not merely a small value here -- it is the
    /// one value that restores the bug.
    #[test]
    fn a_write_pool_override_never_resolves_to_lbugs_auto_detect() {
        // Absent, empty and whitespace: the default, not 0.
        for raw in [None, Some(""), Some("   ")] {
            assert_eq!(parse_write_buffer_pool(raw), WRITE_BUFFER_POOL_BYTES);
        }
        // Unparseable or explicitly zero must fall back, NOT pass 0 through:
        // a typo in the override must not silently re-enable 0.8-of-RAM.
        for raw in ["0", "nonsense", "-1", "2.5", "512MB"] {
            assert_eq!(
                parse_write_buffer_pool(Some(raw)),
                WRITE_BUFFER_POOL_BYTES,
                "{raw:?} must fall back to the default"
            );
        }
        assert_ne!(
            WRITE_BUFFER_POOL_BYTES, 0,
            "the default itself must never be lbug's auto-detect sentinel"
        );
    }

    /// A valid override is honoured, in megabytes, without overflowing.
    #[test]
    fn a_valid_write_pool_override_is_honoured_in_megabytes() {
        assert_eq!(parse_write_buffer_pool(Some("512")), 512 * 1024 * 1024);
        assert_eq!(parse_write_buffer_pool(Some(" 64 ")), 64 * 1024 * 1024);
        // Absurd input saturates rather than wrapping to something small --
        // wrapping could land back near zero and re-enable auto-detect.
        assert!(parse_write_buffer_pool(Some(&u64::MAX.to_string())) > WRITE_BUFFER_POOL_BYTES);
    }
}
