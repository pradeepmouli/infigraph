//! Degraded modes: the ways infigraph carries on with less than it should,
//! and the one place that names them (#75).
//!
//! A fallback nobody can see is a bug with extra steps. Before this module
//! each fallback wrote its own line to whatever stderr it had, which for the
//! daemon is `.infigraph/daemon.log`, and the wording lived at each site.
//! Here the set of modes is one enum with one wording each, and [`gather`]
//! answers "what is degraded for this project right now" for every surface:
//! `infigraph doctor`, the MCP `get_stats` tool and the tool footers.
//!
//! `gather` is ground truth, not memory (#78): it re-derives what it can from
//! files on disk each time it is asked. It never starts a daemon, never takes
//! a lease, never opens a store and never creates `.infigraph/`.
//!
//! A new fallback must be added here, or it is invisible.

use std::path::Path;

use serde::{Deserialize, Serialize};

pub const EMBEDDINGS_STALE: &str = "embeddings-stale";
pub const UNWATCHED_DIRECTORIES: &str = "unwatched-directories";
pub const CODE_WATCHER_DEAF: &str = "code-watcher-deaf";
pub const DOC_READS_UNAVAILABLE: &str = "doc-reads-unavailable";
pub const GRAPH_REOPEN_BACKOFF: &str = "graph-reopen-backoff";
pub const GRAPH_HELD_BY_WRITER: &str = "graph-held-by-writer";
/// The start of every `GraphHeldByWriter` message. A client that times out
/// on a write looks for it in the daemon's status to name the holder.
pub const HELD_BY_WRITER_PHRASE: &str = "the graph is held by ";
/// The graph could not be decided on just now (see `DegradedMode::OpenUndecided`).
pub const OPEN_UNDECIDED: &str = "open-undecided";
pub const REINDEX_WAITING_FOR_SLOT: &str = "reindex-waiting-for-slot";
/// See [`DegradedMode::JobWaitingForSlot`].
pub const JOB_WAITING_FOR_SLOT: &str = "job-waiting-for-slot";
pub const CLONE_BODIES_UNAVAILABLE: &str = "clone-bodies-unavailable";
pub const CLONE_BODIES_PARTIAL: &str = "clone-bodies-partial";
pub const DOC_LINKS_UNSCANNED: &str = "doc-links-unscanned";
pub const DOC_SYNC_UNKNOWN: &str = "doc-sync-unknown";
pub const IDS_OUTDATED: &str = "ids-outdated";
pub const SCIP_LITERAL_OWNERS_UNAVAILABLE: &str = "scip-literal-owners-unavailable";
pub const SESSIONS_UNREADABLE: &str = "sessions-unreadable";
pub const SCIP_UNKNOWN_LANGUAGE: &str = "scip-unknown-language";
pub const KEYLESS_DUPLICATE_EDGES: &str = "keyless-duplicate-edges";
pub const WATCHER_MISSING: &str = "watcher-missing";
pub const STALE_BUILD: &str = "stale-build";

/// One way infigraph is running degraded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DegradedMode {
    /// This process could not load the Model2Vec model, so it embeds with
    /// trigram hashing.
    TrigramEmbedder,
    /// `embeddings.bin` was built by the trigram embedder (its marker says
    /// so), whatever this process embeds with.
    EmbeddingsBuiltWithTrigram,
    /// `embeddings.bin` holds vectors from more than one embedder.
    EmbeddingsMixed,
    /// This process embeds queries with a different embedder than the one
    /// that built `embeddings.bin`, so it compares unrelated vectors.
    EmbedderMismatch { built: String, query: String },
    /// The graph exists but `embeddings.bin` does not, so code search embeds
    /// every symbol at query time.
    EmbeddingsMissing,
    /// `embeddings.bin` was last confirmed against the graph (its own time, or
    /// its generation marker's, whichever is newer) long before the graph's
    /// last write, judged by file times: the rule a process without the graph
    /// open can apply.
    EmbeddingsStale { minutes: u64 },
    /// `embeddings.bin` reflects an older graph generation than the live one.
    /// Only the process that holds the graph (the daemon) can say so, and
    /// its answer replaces the file-time guess.
    EmbeddingsBehindGraph { recorded: i64, current: i64 },
    /// The watcher could not watch some directories, so changes under them
    /// go unnoticed.
    UnwatchedDirectories { failed: usize, first: String },
    /// The code watcher did not see its own probe write (the canary), so it
    /// may be receiving no events at all; it rebuilds its subscription each
    /// time and this ends when a probe is seen again.
    CodeWatcherDeaf { misses: u32 },
    /// The daemon cannot open the document store, so it serves code only.
    DocReadsUnavailable { reason: String },
    /// The daemon cannot reopen the graph and is backing off; writes wait.
    GraphReopenBackoff { failures: u32, retry_secs: u64 },
    /// A full reindex is due but as many daemons as the machine allows are
    /// already running one, so this daemon waits its turn (#150). The graph
    /// stays readable and as it was.
    ReindexWaitingForSlot { limit: usize },
    /// Edits are ready to index (or their embeddings or a SCIP import to
    /// land), but as many heavy background jobs as the machine allows are
    /// already running for other projects.
    JobWaitingForSlot { limit: usize },
    /// The project is past the HNSW threshold but the index (or its `.meta`)
    /// is absent, so vector search is a linear scan.
    HnswMissing,
    /// The code graph is stored under the name the previous build gave it and
    /// has not been renamed: only a process that may write renames it.
    StoreMigrationPending,
    /// The project is a linked git worktree with no code store of its own:
    /// nothing is indexed here, and a read does not fall back to the checkout
    /// that holds it.
    WorktreeHasNoIndex,
    /// Documents are indexed but their embeddings are absent, so document
    /// search ranks by keywords only.
    DocEmbeddingsMissing,
    /// `docs_embeddings.bin` exists but lacks a vector for `chunks` chunks the
    /// document store holds (the embedder failed on them), so document search
    /// ranks those by keywords only.
    DocEmbeddingsPartial { chunks: usize },
    /// `clone-bodies.bin` is missing, so clone detection compares signature
    /// text, not function bodies.
    CloneBodiesUnavailable,
    /// `clone-bodies.bin` describes only some of the functions that have a
    /// body (`missing` have no entry; `sketch_only` have no embedding), so
    /// those are compared by a weaker signal.
    CloneBodiesPartial {
        missing: usize,
        sketch_only: usize,
        total: usize,
    },
    /// Some stored documents were never scanned for code links (a document
    /// store from before they existed), so a symbol's glossary entry and the
    /// mentions of it may be missing from its doc context.
    DocLinksUnscanned { unscanned: usize, total: usize },
    /// Git could not say when a documented symbol and its entry last
    /// changed, so no entry can be called stale or current.
    DocSyncUnknown { reason: String },
    /// The graph holds symbols whose ids were written by an older infigraph
    /// (`graph::id_scheme`). An incremental index cannot adopt it a file at a
    /// time, so the daemon rebuilds it whole.
    IdsOutdated,
    /// A probe of the graph was killed, could not start, ran past its time
    /// budget, or failed without a verdict on the image (`probe::Probe`), so
    /// nothing is known about the graph. The open was refused and
    /// the graph was left exactly as it was; the next open asks again.
    OpenUndecided,
    /// A SCIP import met object-literal members in a process that had no
    /// language registry to ask who owns them, so they got the indexer's
    /// counter-suffixed names (`semi0`) instead of `file::Const::semi`.
    ScipLiteralOwnersUnavailable,
    /// Session files that do not parse: every session list leaves them out.
    SessionsUnreadable { count: usize, first: String },
    /// `[scip] disable` names a language no SCIP indexer serves (a typo): it
    /// disables nothing, so the indexer the author meant still runs.
    ScipUnknownLanguage { names: String },
    /// Some keyless edge tables hold a pair more than once: a writer from
    /// before the idempotent writers appended it again. `tables` names the
    /// tables and how many extra rows each holds. Only `doctor` counts the
    /// rows, so this is reported there and not in footers.
    KeylessDuplicateEdges { extra_rows: u64, tables: String },
    /// The graph's writer lock is held by a live, identified infigraph
    /// process: the open waits for it instead of latching a fault. `summary`
    /// is the holder as `lockfile::holder_summary` words it (role, pid, how
    /// long it has held the lock).
    GraphHeldByWriter { pid: u32, summary: String },
    /// An indexed project has no process watching it and none left on
    /// purpose, so edits are not seen until one starts. Derived from
    /// `watch.lock` and the daemon's idle-exit note by [`watcher_missing`];
    /// not part of [`derived_from_disk`], since `doctor` judges a watcher on
    /// its own (it passes a project whose daemon went idle) and only a
    /// footer, after a call that never needed the daemon, has reason to say so.
    WatcherMissing { root: String },
    /// This process is an older build than the one installed: a long-lived
    /// MCP server keeps running what it was started from until its client
    /// reconnects it (measured: 18 of 19 servers on one machine, up to three
    /// days behind, with nothing saying so). `running` and `installed` are
    /// build hashes; see [`stale_build`].
    ///
    /// Why the server does not restart itself into the new build, which a
    /// supervisor could do (its worker respawns from the binary on disk): (1)
    /// the respawn runs whatever file is on disk, and during an install that
    /// can be half-written or unsigned, killed at start, until the crash-loop
    /// breaker ends the session's server; (2) every server on the machine
    /// would restart at once after each install, each with a daemon lease and
    /// start; (3) the client keeps the tool list it read at connect, so the
    /// model still sees the old parameters and descriptions and a reconnect
    /// is needed for the interface anyway; (4) the supervisor, the proxy
    /// between client and worker, stays the old binary; (5) the worker's
    /// in-memory state (watchers, session context) would be lost
    /// mid-session, the surprise an eager takeover caused before (#61).
    StaleBuild { running: String, installed: String },
}

impl DegradedMode {
    /// A stable identifier, for machine readers and for telling modes apart
    /// across builds.
    pub fn key(&self) -> &'static str {
        match self {
            DegradedMode::TrigramEmbedder => "trigram-embedder",
            DegradedMode::EmbeddingsBuiltWithTrigram => "embeddings-built-with-trigram",
            DegradedMode::EmbeddingsMixed => "embeddings-mixed",
            DegradedMode::EmbedderMismatch { .. } => "embedder-mismatch",
            DegradedMode::EmbeddingsMissing => "embeddings-missing",
            DegradedMode::EmbeddingsStale { .. } | DegradedMode::EmbeddingsBehindGraph { .. } => {
                EMBEDDINGS_STALE
            }
            DegradedMode::UnwatchedDirectories { .. } => UNWATCHED_DIRECTORIES,
            DegradedMode::CodeWatcherDeaf { .. } => CODE_WATCHER_DEAF,
            DegradedMode::DocReadsUnavailable { .. } => DOC_READS_UNAVAILABLE,
            DegradedMode::GraphReopenBackoff { .. } => GRAPH_REOPEN_BACKOFF,
            DegradedMode::ReindexWaitingForSlot { .. } => REINDEX_WAITING_FOR_SLOT,
            DegradedMode::JobWaitingForSlot { .. } => JOB_WAITING_FOR_SLOT,
            DegradedMode::HnswMissing => "hnsw-missing",
            DegradedMode::StoreMigrationPending => "store-migration-pending",
            DegradedMode::WorktreeHasNoIndex => "worktree-has-no-index",
            DegradedMode::DocEmbeddingsMissing => "doc-embeddings-missing",
            DegradedMode::DocEmbeddingsPartial { .. } => "doc-embeddings-partial",
            DegradedMode::CloneBodiesUnavailable => CLONE_BODIES_UNAVAILABLE,
            DegradedMode::CloneBodiesPartial { .. } => CLONE_BODIES_PARTIAL,
            DegradedMode::DocLinksUnscanned { .. } => DOC_LINKS_UNSCANNED,
            DegradedMode::DocSyncUnknown { .. } => DOC_SYNC_UNKNOWN,
            DegradedMode::IdsOutdated => IDS_OUTDATED,
            DegradedMode::OpenUndecided => OPEN_UNDECIDED,
            DegradedMode::ScipLiteralOwnersUnavailable => SCIP_LITERAL_OWNERS_UNAVAILABLE,
            DegradedMode::SessionsUnreadable { .. } => SESSIONS_UNREADABLE,
            DegradedMode::ScipUnknownLanguage { .. } => SCIP_UNKNOWN_LANGUAGE,
            DegradedMode::KeylessDuplicateEdges { .. } => KEYLESS_DUPLICATE_EDGES,
            DegradedMode::GraphHeldByWriter { .. } => GRAPH_HELD_BY_WRITER,
            DegradedMode::WatcherMissing { .. } => WATCHER_MISSING,
            DegradedMode::StaleBuild { .. } => STALE_BUILD,
        }
    }

    /// What is degraded, in one line. The only wording for this mode.
    pub fn message(&self) -> String {
        match self {
            DegradedMode::TrigramEmbedder => {
                "semantic search degraded: Model2Vec model unavailable, using trigram fallback"
                    .to_string()
            }
            DegradedMode::EmbeddingsBuiltWithTrigram => {
                "embeddings.bin was built with the trigram fallback, not the Model2Vec model: \
                 semantic ranking is degraded"
                    .to_string()
            }
            DegradedMode::EmbeddingsMixed => {
                "embeddings.bin holds vectors from more than one embedder: semantic ranking \
                 compares unrelated vectors"
                    .to_string()
            }
            DegradedMode::EmbedderMismatch { built, query } => format!(
                "queries are embedded with {query} but embeddings.bin was built with {built}: \
                 semantic ranking compares unrelated vectors"
            ),
            DegradedMode::EmbeddingsMissing => {
                "embeddings.bin is missing: code search embeds every symbol at query time"
                    .to_string()
            }
            DegradedMode::EmbeddingsStale { minutes } => format!(
                "embeddings.bin was last confirmed against the graph {minutes} minutes before the \
                 graph's last write: semantic ranking may be stale"
            ),
            DegradedMode::EmbeddingsBehindGraph { recorded, current } => format!(
                "embeddings.bin was built from graph generation {recorded}, but the graph is \
                 now at generation {current}: semantic ranking is stale"
            ),
            DegradedMode::UnwatchedDirectories { failed, first } => format!(
                "{failed} director(ies) could not be watched (first: {first}): changes under \
                 them will not be noticed"
            ),
            DegradedMode::CodeWatcherDeaf { misses } => format!(
                "the code watcher did not see its own probe write {misses} time(s) in a row: \
                 edits may go unnoticed until it recovers"
            ),
            DegradedMode::DocReadsUnavailable { reason } => {
                format!("document reads are unavailable, the daemon serves code only: {reason}")
            }
            DegradedMode::GraphReopenBackoff {
                failures,
                retry_secs,
            } => format!(
                "the daemon cannot reopen the graph ({failures} consecutive failures, next \
                 attempt in {retry_secs}s): writes are waiting"
            ),
            DegradedMode::ReindexWaitingForSlot { limit } => format!(
                "a full reindex is waiting for a machine-wide slot ({limit} may run at once): \
                 the graph is served as it was until the reindex runs"
            ),
            DegradedMode::JobWaitingForSlot { limit } => format!(
                "recent changes are waiting for a machine-wide background-job slot ({limit} may \
                 run at once): results do not show them yet"
            ),
            DegradedMode::StoreMigrationPending => "the code graph is stored under its old name \
                 and has not been renamed yet: reads of it wait for the first command that writes"
                .to_string(),
            DegradedMode::WorktreeHasNoIndex => "this linked worktree has no index of its own: \
                 nothing here is searchable, and it does not read the checkout's graph"
                .to_string(),
            DegradedMode::HnswMissing => {
                "HNSW index missing or stale — vector search is on a linear scan this project \
                 has outgrown"
                    .to_string()
            }
            DegradedMode::DocEmbeddingsMissing => {
                "document embeddings are missing: document search ranks by keywords only"
                    .to_string()
            }
            DegradedMode::DocEmbeddingsPartial { chunks } => format!(
                "{chunks} document chunk(s) have no embedding: document search ranks them by \
                 keywords only"
            ),
            DegradedMode::CloneBodiesUnavailable => {
                "clone-bodies.bin is missing: clone detection compares signature text, not \
                 function bodies"
                    .to_string()
            }
            DegradedMode::CloneBodiesPartial {
                missing,
                sketch_only,
                total,
            } => {
                let mut parts = Vec::new();
                if *missing > 0 {
                    parts.push(format!(
                        "{missing} of {total} functions have no entry in clone-bodies.bin"
                    ));
                }
                if *sketch_only > 0 {
                    parts.push(format!(
                        "{sketch_only} of {total} have a body sketch but no embedding"
                    ));
                }
                format!(
                    "{}: they are compared by a weaker signal, and each pair says which",
                    parts.join("; ")
                )
            }
            DegradedMode::DocLinksUnscanned { unscanned, total } => format!(
                "{unscanned} of {total} documents have not been scanned for code links: a \
                 symbol's glossary entry and mentions may be missing from its doc context"
            ),
            DegradedMode::DocSyncUnknown { reason } => format!(
                "git cannot say when documented code and its entry last changed ({reason}): \
                 no entry is judged stale or current"
            ),
            DegradedMode::IdsOutdated => "symbol ids in this graph were written by an older \
                 infigraph: a full rebuild is queued, and until it ends a saved id or a \
                 glossary key may name nothing"
                .to_string(),
            DegradedMode::OpenUndecided => "the graph could not be checked just now (its probe \
                 was killed, could not start, ran out of time, or failed for a reason that is \
                 not the graph's; its `[graph] probe of` log line says which), so this open was \
                 refused and nothing was changed"
                .to_string(),
            DegradedMode::ScipLiteralOwnersUnavailable => "a SCIP import named object-literal \
                 members without knowing their owners (no language registry in this process): \
                 they carry the indexer's counter, e.g. `semi0`, until the next import"
                .to_string(),
            DegradedMode::SessionsUnreadable { count, first } => format!(
                "{count} session file(s) cannot be read and are left out of every session \
                 list, e.g. {first}"
            ),
            DegradedMode::ScipUnknownLanguage { names } => format!(
                "`[scip] disable` names {names}, which is no language: it disables \
                 nothing, so the indexer you meant still runs"
            ),
            DegradedMode::KeylessDuplicateEdges { extra_rows, tables } => format!(
                "{extra_rows} duplicate edge rows ({tables}): some pairs are stored more than \
                 once, so edge counts are too high. Reported by `infigraph doctor` only, not in \
                 footers"
            ),
            DegradedMode::GraphHeldByWriter { summary, .. } => format!(
                "{HELD_BY_WRITER_PHRASE}{summary}: writes wait for it, and no fault is latched \
                 while it runs"
            ),
            DegradedMode::WatcherMissing { root } => format!(
                "No file watcher running for {root}: edits made now are not seen until one starts"
            ),
            DegradedMode::StaleBuild { running, installed } => format!(
                "This server is build {}; build {} is installed",
                short_build(running),
                short_build(installed)
            ),
        }
    }

    /// What to do about it.
    pub fn remedy(&self) -> &'static str {
        match self {
            DegradedMode::TrigramEmbedder => {
                "run `infigraph install` to install the model, or set INFIGRAPH_MODEL_DIR"
            }
            DegradedMode::EmbeddingsBuiltWithTrigram
            | DegradedMode::EmbeddingsMixed
            | DegradedMode::EmbedderMismatch { .. } => {
                "install the model (`infigraph install`), then run `infigraph index --full`"
            }
            DegradedMode::EmbeddingsMissing
            | DegradedMode::EmbeddingsStale { .. }
            | DegradedMode::EmbeddingsBehindGraph { .. }
            | DegradedMode::HnswMissing => "run `infigraph index` to rebuild them",
            DegradedMode::CloneBodiesUnavailable | DegradedMode::CloneBodiesPartial { .. } => {
                "run `infigraph index`"
            }
            DegradedMode::WorktreeHasNoIndex => "run `infigraph worktree init` in this worktree",
            DegradedMode::StoreMigrationPending => {
                "run `infigraph index`; if it reports the old name is held, run `infigraph \
                 daemon-stop --wait` first"
            }
            DegradedMode::UnwatchedDirectories { .. } => {
                "fix the cause (on Linux usually `fs.inotify.max_user_watches`), then run \
                 `infigraph daemon-restart`"
            }
            DegradedMode::CodeWatcherDeaf { .. } => {
                "run `infigraph daemon-restart` if it does not recover on its own; \
                 `.infigraph/daemon.log` has the timestamps"
            }
            DegradedMode::DocReadsUnavailable { .. } => {
                "run `infigraph reindex-docs`, then `infigraph daemon-restart`"
            }
            DegradedMode::GraphReopenBackoff { .. } => {
                "see .infigraph/daemon.log for the holder; `infigraph doctor` names it"
            }
            DegradedMode::ReindexWaitingForSlot { .. } => {
                "it starts when another project's reindex ends, or after 10 minutes; \
                 `[index] max_concurrent_reindexes` and `[index] max_background_jobs` in \
                 ~/.infigraph/config.toml set the caps"
            }
            DegradedMode::JobWaitingForSlot { .. } => {
                "they start when another project's work ends, or after a minute; `[index] \
                 max_background_jobs` in ~/.infigraph/config.toml sets the cap"
            }
            DegradedMode::DocEmbeddingsMissing => "run `infigraph index-docs` to rebuild them",
            DegradedMode::DocEmbeddingsPartial { .. } => {
                "the next `infigraph index-docs` run tries them again; if it persists, the \
                 embedder is failing: `infigraph doctor` reports it"
            }
            DegradedMode::DocLinksUnscanned { .. } => "run `infigraph index-docs`",
            DegradedMode::DocSyncUnknown { .. } => {
                "documents are compared with code through git history: use a git checkout where \
                 `git blame` works on the documented files"
            }
            DegradedMode::IdsOutdated => {
                "the rebuild starts by itself; `infigraph index --full` starts it now"
            }
            DegradedMode::OpenUndecided => {
                "retry the command; the graph is unchanged. If it keeps happening, check that \
                 the machine is not short of memory, then `infigraph rebuild`"
            }
            DegradedMode::ScipLiteralOwnersUnavailable => {
                "import through `infigraph scip-enrich` or the daemon, which load the language \
                 packs"
            }
            DegradedMode::SessionsUnreadable { .. } => {
                "fix the field the message names in `.infigraph/sessions/<file>.json`, or delete \
                 the file"
            }
            DegradedMode::ScipUnknownLanguage { .. } => {
                "correct the name in `[scip] disable` (`infigraph index` lists the known ones)"
            }
            DegradedMode::KeylessDuplicateEdges { .. } => {
                "run `infigraph rebuild`: a full rebuild writes each edge once. An index does not \
                 repair edges between files it does not touch"
            }
            DegradedMode::GraphHeldByWriter { .. } => {
                "it finishes on its own; `infigraph kill <pid>` if it is stuck (the pid is in \
                 the message)"
            }
            DegradedMode::WatcherMissing { .. } => {
                "the next search or index starts one, or run `infigraph watch`"
            }
            DegradedMode::StaleBuild { .. } => {
                "reconnect it (`/mcp` in Claude Code) or restart the client: it keeps the old \
                 behaviour and tool list until then"
            }
        }
    }

    /// The form that travels and is rendered.
    pub fn notice(&self) -> Notice {
        Notice {
            key: self.key().to_string(),
            message: self.message(),
            remedy: self.remedy().to_string(),
        }
    }
}

/// A degraded mode as every surface renders it, and as it crosses a process
/// boundary. Plain strings on purpose: a daemon from a newer build can report
/// a mode this build has no variant for, and it must still be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub key: String,
    pub message: String,
    pub remedy: String,
}

impl Notice {
    /// The notice on one line, remedy included: what the tool footers and
    /// the process's own log print.
    pub fn warning_line(&self) -> String {
        if self.remedy.is_empty() {
            format!("⚠ {}", self.message)
        } else {
            format!("⚠ {}; {}", self.message, self.remedy)
        }
    }
}

/// `notices` as a titled block, for output that reports on a project
/// (`get_stats`). Says so when there are none: someone asked.
pub fn render_section(notices: &[Notice]) -> String {
    if notices.is_empty() {
        return "Degraded modes: none".to_string();
    }
    let mut out = String::from("Degraded modes:");
    for notice in notices {
        out.push_str("\n  ");
        out.push_str(&notice.warning_line());
    }
    out
}

/// What this process knows about itself whatever the project: today, that it
/// embeds with the trigram fallback.
pub fn process_notices() -> Vec<Notice> {
    crate::embed::trigram_fallback_active()
        .then(|| DegradedMode::TrigramEmbedder.notice())
        .into_iter()
        .collect()
}

/// Every degraded mode in effect for the project at `root`, as seen from this
/// process. Empty for a project with no index, and in remote mode, where the
/// sidecars this reads do not exist.
///
/// Three sources, merged by key: what files on disk establish, what this
/// process knows about itself, and what the project's live daemon reports
/// over the status socket. Asking the daemon takes no lease and starts none;
/// with no daemon its part is simply absent.
pub fn gather(root: &Path) -> Vec<Notice> {
    gather_with(root, DaemonView::Fresh)
}

/// [`gather`] for a caller on a hot path (the MCP footer runs after every
/// tool call): the daemon's part is asked for at most once per
/// [`DAEMON_VIEW_TTL`] and with a short deadline, so a busy or wedged daemon
/// costs one bounded wait per period. Everything else is re-derived each
/// time. `doctor` and `get_stats` use [`gather`]: someone asked.
pub fn gather_cached(root: &Path) -> Vec<Notice> {
    gather_with(root, DaemonView::Cached)
}

enum DaemonView {
    Fresh,
    Cached,
}

fn gather_with(root: &Path, daemon: DaemonView) -> Vec<Notice> {
    let mut local = process_notices();
    local.extend(
        embedder_modes(root, crate::embed::process_embedder())
            .iter()
            .chain(&derived_from_disk(root))
            .map(DegradedMode::notice),
    );
    local = merge(local, live::for_root(root));

    // The daemon's own process already has its list in `live`.
    let from_daemon = if crate::daemon::lease::is_self_daemon(root) {
        None
    } else {
        match daemon {
            DaemonView::Fresh => fetch_daemon_view(root, crate::daemon::control::STATUS_DEADLINE),
            DaemonView::Cached => cached_daemon_view(root, std::time::Instant::now(), || {
                fetch_daemon_view(root, CACHED_VIEW_DEADLINE)
            }),
        }
    };
    merge_with_daemon(local, from_daemon)
}

/// What a daemon said about its own degraded modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromDaemon {
    pub notices: Vec<Notice>,
    /// The keys it has an informed answer for ([`live::judged`]).
    pub judged: Vec<String>,
}

fn fetch_daemon_view(root: &Path, deadline: std::time::Duration) -> Option<FromDaemon> {
    crate::daemon::control::query_status_within(root, deadline)
        .ok()
        .map(|report| FromDaemon {
            notices: report.degraded,
            judged: report.judged,
        })
}

/// How long [`gather_cached`] reuses one answer (or one failure to answer)
/// from the daemon.
pub const DAEMON_VIEW_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`gather_cached`] waits for the daemon. A healthy daemon answers
/// a status query in about a millisecond; one that has not answered by now
/// is busy or wedged, and a tool call does not wait on it.
const CACHED_VIEW_DEADLINE: std::time::Duration = std::time::Duration::from_millis(100);

type CachedView = (std::time::Instant, Option<FromDaemon>);
static DAEMON_VIEWS: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, CachedView>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The daemon's view of `root` as of at most [`DAEMON_VIEW_TTL`] before
/// `now`, calling `fetch` only when there is none that recent. `None` (no
/// daemon answered) is cached like any answer.
fn cached_daemon_view(
    root: &Path,
    now: std::time::Instant,
    fetch: impl FnOnce() -> Option<FromDaemon>,
) -> Option<FromDaemon> {
    let key = crate::project::canonicalize_lenient(root);
    let cached = DAEMON_VIEWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|(at, _)| now.saturating_duration_since(*at) < DAEMON_VIEW_TTL)
        .map(|(_, view)| view.clone());
    if let Some(view) = cached {
        return view;
    }
    // Fetched outside the lock: a slow daemon for one project must not hold
    // up a tool call on another.
    let view = fetch();
    DAEMON_VIEWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (now, view.clone()));
    view
}

/// `local` with the daemon's answer folded in by key. For a key the daemon
/// has judged its word is final either way: its notice replaces the local
/// one, and its silence removes it. A key it has not judged keeps the local
/// notice. `None` is "no daemon answered", and the local list stands.
pub fn merge_with_daemon(local: Vec<Notice>, from_daemon: Option<FromDaemon>) -> Vec<Notice> {
    let Some(from_daemon) = from_daemon else {
        return local;
    };
    let local = local
        .into_iter()
        .filter(|n| !from_daemon.judged.contains(&n.key))
        .collect();
    merge(local, from_daemon.notices)
}

/// Reports that the graph under `infigraph_dir` could not be decided on: a
/// probe of it was killed, could not start, or ran out of time. The one helper
/// every refusal on an undecided probe goes through, so the three sites name
/// the same mode.
pub fn report_open_undecided(infigraph_dir: &std::path::Path) {
    if let Some(root) = root_of_store_dir(infigraph_dir) {
        live::set(root, DegradedMode::OpenUndecided);
    }
}

/// The root a notice about the store in `infigraph_dir` is filed under: the
/// checkout, or the main worktree for a graph worktrees share (the one root
/// the store's directory names).
fn root_of_store_dir(infigraph_dir: &std::path::Path) -> Option<&std::path::Path> {
    crate::place::config_root_of_store(infigraph_dir).or_else(|| infigraph_dir.parent())
}

/// Clears [`report_open_undecided`]: the graph under `infigraph_dir` was
/// decided on by the open that just ran.
pub fn clear_open_undecided(infigraph_dir: &std::path::Path) {
    if let Some(root) = root_of_store_dir(infigraph_dir) {
        live::clear(root, OPEN_UNDECIDED);
    }
}

/// `base` with `over` folded in by key: a notice in `over` replaces the one
/// with its key in `base` (in place), and the rest of `over` follows.
pub fn merge(mut base: Vec<Notice>, over: Vec<Notice>) -> Vec<Notice> {
    for notice in over {
        match base.iter_mut().find(|n| n.key == notice.key) {
            Some(slot) => *slot = notice,
            None => base.push(notice),
        }
    }
    base
}

/// What a live process reports about itself: modes that exist only while it
/// runs and that no file records (its watcher's failed registrations, a
/// store it could not open, a reopen it is backing off from). The daemon's
/// list travels in `StatusReport::degraded`. Nothing here outlives the
/// process, by design: a restart re-registers, reopens and recomputes, so
/// there is no stale entry to trust.
pub mod live {
    use super::{DegradedMode, Notice, EMBEDDINGS_STALE};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static LIVE: Mutex<BTreeMap<(PathBuf, String), Notice>> = Mutex::new(BTreeMap::new());
    /// (root, mode key) pairs this process has an informed answer for.
    static JUDGED: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

    fn judged_lock() -> std::sync::MutexGuard<'static, BTreeSet<(PathBuf, String)>> {
        JUDGED.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The mode keys this process has judged, for every root: for these, not
    /// reporting the mode means it checked. Travels in
    /// `StatusReport::judged`.
    pub fn judged() -> Vec<String> {
        judged_lock().iter().map(|(_, k)| k.clone()).collect()
    }

    pub fn judged_for(root: &Path) -> Vec<String> {
        let root = key(root);
        judged_lock()
            .iter()
            .filter(|(r, _)| *r == root)
            .map(|(_, k)| k.clone())
            .collect()
    }

    /// The graph's generation moved, so the last comparison with the
    /// embeddings says nothing about now. Called by the store on every bump;
    /// the next embedding attempt compares again. Until then this process
    /// neither reports staleness nor claims to have ruled it out.
    pub fn embeddings_generation_moved(root: &Path) {
        judged_lock().remove(&(key(root), EMBEDDINGS_STALE.to_string()));
        clear(root, EMBEDDINGS_STALE);
    }

    fn key(root: &Path) -> PathBuf {
        crate::project::canonicalize_lenient(root)
    }

    fn lock() -> std::sync::MutexGuard<'static, BTreeMap<(PathBuf, String), Notice>> {
        LIVE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record `mode` for `root`, replacing an earlier report of the same key.
    ///
    /// The first report of a key is also written to this process's stderr
    /// (the daemon's is `.infigraph/daemon.log`), once per episode and in the
    /// same words every other surface shows.
    pub fn set(root: &Path, mode: DegradedMode) {
        let notice = mode.notice();
        let line = notice.warning_line();
        let earlier = lock().insert((key(root), mode.key().to_string()), notice);
        if earlier.is_none() {
            eprintln!("[degraded] {}: {line}", root.display());
        }
    }

    /// This process no longer serves `root`: nothing it reported or ruled
    /// out for it stands. The module's premise is that nothing here outlives
    /// the process that judged it; a daemon that hosts several worktrees
    /// outlives its serving of one, and may serve it again, when it
    /// re-registers, reopens and recomputes as a fresh process would.
    pub fn root_left(root: &Path) {
        let root = key(root);
        lock().retain(|(of, _), _| *of != root);
        judged_lock().retain(|(of, _)| *of != root);
    }

    /// The mode with `mode_key` no longer holds for `root`.
    pub fn clear(root: &Path, mode_key: &str) {
        lock().remove(&(key(root), mode_key.to_string()));
    }

    pub fn for_root(root: &Path) -> Vec<Notice> {
        let root = key(root);
        lock()
            .iter()
            .filter(|((r, _), _)| *r == root)
            .map(|(_, n)| n.clone())
            .collect()
    }

    /// Everything this process reports, for every root. A daemon serves one
    /// project, so for it this is that project's list.
    pub fn all() -> Vec<Notice> {
        lock().values().cloned().collect()
    }

    /// Set or clear "document embeddings are missing" for `root`, from the
    /// number of chunks the document store holds. Called by the document
    /// indexer, which has the store open: with no chunks there is nothing to
    /// embed, and a missing file is then not a degradation.
    pub fn note_doc_embeddings(root: &Path, chunks_in_store: usize) {
        let present = root.join(".infigraph").join("docs_embeddings.bin").exists();
        if chunks_in_store > 0 && !present {
            set(root, DegradedMode::DocEmbeddingsMissing);
        } else {
            clear(root, DegradedMode::DocEmbeddingsMissing.key());
        }
    }

    /// Compare the generation `embeddings.bin` was built from with the graph's
    /// `current` one, and set or clear the staleness mode. Called by whoever
    /// holds the graph, after it tried to update the embeddings. With no
    /// marker, or a graph that has no generation yet, it cannot be judged:
    /// nothing is reported and nothing is claimed.
    pub fn note_embeddings_generation(root: &Path, current: i64) {
        let sidecar = root.join(".infigraph").join("embeddings.bin");
        let Some(recorded) = crate::embed::read_generation_marker(&sidecar).filter(|_| current > 0)
        else {
            embeddings_generation_moved(root);
            return;
        };
        if recorded < current {
            set(
                root,
                DegradedMode::EmbeddingsBehindGraph { recorded, current },
            );
        } else {
            clear(root, EMBEDDINGS_STALE);
        }
        judged_lock().insert((key(root), EMBEDDINGS_STALE.to_string()));
    }
}

/// What the embedder marker beside `embeddings.bin` establishes, given the
/// embedder this process queries with (`None` if it has built none yet). An
/// absent marker is unknown and reports nothing.
pub fn embedder_modes(root: &Path, process_embedder: Option<&str>) -> Vec<DegradedMode> {
    let mut modes = Vec::new();
    let sidecar = root.join(".infigraph").join("embeddings.bin");
    if crate::daemon::lifecycle::is_remote_backend() || !sidecar.exists() {
        return modes;
    }
    let Some(built) = crate::embed::read_embedder_marker(&sidecar) else {
        return modes;
    };
    if built == crate::embed::MIXED_EMBEDDERS {
        modes.push(DegradedMode::EmbeddingsMixed);
        return modes;
    }
    if built == crate::embed::TRIGRAM_EMBEDDER {
        modes.push(DegradedMode::EmbeddingsBuiltWithTrigram);
    }
    if let Some(query) = process_embedder {
        if query != built {
            modes.push(DegradedMode::EmbedderMismatch {
                built,
                query: query.to_string(),
            });
        }
    }
    modes
}

/// How a build hash is shown: its first twelve characters.
fn short_build(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// [`DegradedMode::StaleBuild`] when `own` is not the `installed` build. An
/// `installed` that could not be determined (`daemon::installed_build_hash`)
/// is `None` and never a mismatch. The one rule, for the footer and for
/// `infigraph ps`.
pub fn stale_build(own: &str, installed: Option<&str>) -> Option<DegradedMode> {
    let installed = installed.filter(|h| !h.is_empty())?;
    (own != installed).then(|| DegradedMode::StaleBuild {
        running: own.to_string(),
        installed: installed.to_string(),
    })
}

/// [`DegradedMode::WatcherMissing`] for `root`, or `None`. A project is
/// watched when a live process holds `watch.lock` (the daemon, a CLI watch or
/// an MCP worker's own); one whose daemon left after sitting idle left on
/// purpose and its next use starts another (`daemon::idle_exit`), and a
/// project with no index, a linked worktree included, has nothing to watch
/// (`worktree-has-no-index` already says so). A live daemon holds the lock, so
/// its answer and this one cannot differ. Probes only: opens no store, starts
/// no daemon, creates nothing.
pub fn watcher_missing(root: &Path) -> Option<DegradedMode> {
    let ig = root.join(".infigraph");
    if crate::daemon::lifecycle::is_remote_backend() || !crate::place::code_store_present(root) {
        return None;
    }
    // A process that opens a graph worktrees share itself has no watcher to
    // start beside it: not a thing to report as missing, with a remedy that
    // fails. One that routes through the repository's daemon has.
    if crate::place::StorePlace::of(root).is_shared() && !crate::daemon_backend_selected() {
        return None;
    }
    if crate::lockfile::is_held(&ig.join("watch.lock")) {
        return None;
    }
    if crate::daemon::idle_exit::note(root).is_some() {
        return None;
    }
    Some(DegradedMode::WatcherMissing {
        root: root.display().to_string(),
    })
}

/// The modes that files on disk alone establish. No process state, no store.
pub fn derived_from_disk(root: &Path) -> Vec<DegradedMode> {
    let mut modes = Vec::new();
    // A config file establishes it, whether or not the project is indexed.
    let unknown = crate::scip_switch::unknown_languages(root);
    if !unknown.is_empty() {
        modes.push(DegradedMode::ScipUnknownLanguage {
            names: unknown
                .iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", "),
        });
    }
    let ig = root.join(".infigraph");
    if crate::project::is_linked_worktree_root(root) && !crate::place::code_store_present(root) {
        modes.push(DegradedMode::WorktreeHasNoIndex);
        return modes;
    }
    if crate::graph::migrate::pending(&ig) {
        modes.push(DegradedMode::StoreMigrationPending);
        return modes;
    }
    // A file establishes it, so every process that looks reports it, not just
    // the one whose run found the shortfall.
    let unembedded = crate::embed::read_unembedded_count(&ig.join("docs_embeddings.bin"));
    if unembedded > 0 {
        modes.push(DegradedMode::DocEmbeddingsPartial { chunks: unembedded });
    }
    if crate::daemon::lifecycle::is_remote_backend() || !crate::place::graph_of(root).exists() {
        return modes;
    }

    if !ig.join("embeddings.bin").exists() {
        modes.push(DegradedMode::EmbeddingsMissing);
    } else if let Some(lag) = crate::doctor::sidecar_lag(root, "embeddings.bin") {
        if lag.as_secs() > crate::doctor::SIDECAR_STALE_SECS {
            modes.push(DegradedMode::EmbeddingsStale {
                minutes: lag.as_secs() / 60,
            });
        }
    }
    if crate::embed::hnsw_expected_but_unusable(root) {
        modes.push(DegradedMode::HnswMissing);
    }
    if !ig.join(crate::clone_detect::bodies::BODIES_FILE).exists() {
        modes.push(DegradedMode::CloneBodiesUnavailable);
    }
    // Not here: missing document embeddings. An empty document index has no
    // `docs_embeddings.bin` either (measured), and telling the two apart
    // needs the chunk count, which only the indexer has. It reports the mode
    // through `live::note_doc_embeddings`.
    modes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_file::test_support::{PinnedHome, ENV_LOCK};
    use std::time::{Duration, SystemTime};

    #[test]
    fn the_partial_clone_message_names_each_count_it_has() {
        let said = |missing, sketch_only| {
            DegradedMode::CloneBodiesPartial {
                missing,
                sketch_only,
                total: 10,
            }
            .message()
        };
        assert!(said(2, 0).starts_with("2 of 10 functions have no entry in clone-bodies.bin:"));
        assert!(said(0, 3).starts_with("3 of 10 have a body sketch but no embedding:"));
        assert!(said(2, 3).contains("no entry in clone-bodies.bin; 3 of 10 have a body sketch"));
    }

    /// A project with a graph file, and `HOME` and the docs switch pinned so a
    /// developer's own config cannot turn documents on.
    struct Project {
        dir: tempfile::TempDir,
        _home: PinnedHome,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Project {
        fn new() -> Self {
            let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::remove_var("INFIGRAPH_DOCS_ENABLED");
            let home = PinnedHome::empty();
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
            let project = Self {
                dir,
                _home: home,
                _guard: guard,
            };
            project.write(crate::graph::names::STEM, b"graph");
            project
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.root().join(".infigraph").join(name), bytes).unwrap();
        }

        /// An `embeddings.bin` whose header claims `count` vectors, and the
        /// clone bodies sidecar that is built beside it.
        fn embeddings(&self, count: u32) {
            self.write("embeddings.bin", &count.to_le_bytes());
            self.write(crate::clone_detect::bodies::BODIES_FILE, b"bodies");
        }

        fn embeddings_mtime_secs(&self) -> u64 {
            std::fs::metadata(self.root().join(".infigraph").join("embeddings.bin"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }

        fn age(&self, name: &str, by: Duration) {
            let file = std::fs::File::options()
                .write(true)
                .open(self.root().join(".infigraph").join(name))
                .unwrap();
            file.set_modified(SystemTime::now() - by).unwrap();
        }

        fn enable_docs(&self) {
            self.write("config.toml", b"[docs]\nenabled = true\n");
            self.write("docs.kuzu", b"docs");
        }
    }

    #[test]
    fn a_project_with_fresh_sidecars_is_not_degraded() {
        let p = Project::new();
        p.embeddings(10);
        assert_eq!(derived_from_disk(p.root()), vec![]);
    }

    #[test]
    fn a_directory_with_no_index_reports_nothing_and_gets_nothing_created() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(derived_from_disk(dir.path()), vec![]);
        assert!(gather(dir.path())
            .iter()
            .all(|n| n.key == DegradedMode::TrigramEmbedder.key()));
        assert!(
            !dir.path().join(".infigraph").exists(),
            "asking what is degraded created .infigraph/"
        );
    }

    #[test]
    fn a_graph_without_embeddings_is_reported() {
        let p = Project::new();
        assert_eq!(
            derived_from_disk(p.root()),
            vec![
                DegradedMode::EmbeddingsMissing,
                DegradedMode::CloneBodiesUnavailable
            ]
        );
    }

    #[test]
    fn a_graph_without_clone_bodies_is_reported_on_its_own() {
        let p = Project::new();
        p.embeddings(10);
        std::fs::remove_file(
            p.root()
                .join(".infigraph")
                .join(crate::clone_detect::bodies::BODIES_FILE),
        )
        .unwrap();
        let modes = derived_from_disk(p.root());
        assert_eq!(modes, vec![DegradedMode::CloneBodiesUnavailable]);
        let notice = modes[0].notice();
        assert_eq!(notice.key, "clone-bodies-unavailable");
        assert!(notice.remedy.contains("infigraph index"), "{notice:?}");
    }

    #[test]
    fn embeddings_older_than_the_graph_are_reported_as_stale() {
        let p = Project::new();
        p.embeddings(10);
        p.age("embeddings.bin", Duration::from_secs(3 * 60 * 60));
        // The graph was written a moment before the sidecar was aged, so
        // the lag is just under three hours.
        match derived_from_disk(p.root()).as_slice() {
            [DegradedMode::EmbeddingsStale { minutes }] => {
                assert!((179..=180).contains(minutes), "{minutes}")
            }
            other => panic!("expected one stale mode, got {other:?}"),
        }
        // A little behind is not stale.
        p.age("embeddings.bin", Duration::from_secs(10 * 60));
        assert_eq!(derived_from_disk(p.root()), vec![]);
    }

    /// A reconcile that finds nothing to embed leaves `embeddings.bin` alone
    /// and rewrites only its generation marker: that is a confirmation, and
    /// the footer must not call the file stale because of its own mtime.
    #[test]
    fn a_marker_newer_than_the_graph_confirms_old_embeddings() {
        let p = Project::new();
        p.embeddings(10);
        p.age("embeddings.bin", Duration::from_secs(3 * 60 * 60));
        let bin = p.root().join(".infigraph").join("embeddings.bin");
        crate::embed::write_generation_marker(&bin, 7).unwrap();
        assert_eq!(derived_from_disk(p.root()), vec![]);
        // doctor judges the same file by the same rule.
        assert_eq!(crate::doctor::sidecar_lag(p.root(), "embeddings.bin"), None);
    }

    /// A failed update moves neither file, so both are old and it still warns.
    #[test]
    fn an_old_marker_does_not_hide_stale_embeddings() {
        let p = Project::new();
        p.embeddings(10);
        let bin = p.root().join(".infigraph").join("embeddings.bin");
        crate::embed::write_generation_marker(&bin, 7).unwrap();
        p.age("embeddings.bin", Duration::from_secs(3 * 60 * 60));
        p.age(
            "embeddings.bin.generation",
            Duration::from_secs(2 * 60 * 60),
        );
        match derived_from_disk(p.root()).as_slice() {
            [DegradedMode::EmbeddingsStale { minutes }] => {
                assert!((119..=120).contains(minutes), "{minutes}")
            }
            other => panic!("expected one stale mode, got {other:?}"),
        }
    }

    #[test]
    fn an_indexed_project_with_nobody_holding_watch_lock_is_missing_a_watcher() {
        let p = Project::new();
        match watcher_missing(p.root()) {
            Some(DegradedMode::WatcherMissing { root }) => {
                assert_eq!(root, p.root().display().to_string());
            }
            other => panic!("expected the watcher mode, got {other:?}"),
        }
        let notice = watcher_missing(p.root()).unwrap().notice();
        assert!(
            notice.message.starts_with("No file watcher running for "),
            "{notice:?}"
        );
        assert!(notice.message.contains(&p.root().display().to_string()));
    }

    #[test]
    fn a_held_watch_lock_means_a_watcher_is_running() {
        use fs2::FileExt;
        let p = Project::new();
        p.write("watch.lock", b"");
        let held = std::fs::File::options()
            .write(true)
            .open(p.root().join(".infigraph/watch.lock"))
            .unwrap();
        held.try_lock_exclusive().unwrap();
        assert_eq!(watcher_missing(p.root()), None);
        drop(held);
        // Released: the file is still there and nobody holds it.
        assert!(watcher_missing(p.root()).is_some());
    }

    #[test]
    fn a_daemon_that_left_on_purpose_is_not_a_missing_watcher() {
        let p = Project::new();
        crate::daemon::idle_exit::record(p.root(), 1800);
        assert_eq!(watcher_missing(p.root()), None);
    }

    #[test]
    fn a_project_with_no_index_has_no_watcher_to_miss() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        assert_eq!(watcher_missing(dir.path()), None);
        // Probing created nothing.
        assert!(!dir.path().join(".infigraph/watch.lock").exists());
    }

    /// A linked worktree whose store is gone shows `worktree-has-no-index`
    /// and nothing about a watcher.
    #[test]
    fn a_linked_worktree_without_a_store_is_not_a_missing_watcher() {
        let _p = Project::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "gitdir: /x/.git/worktrees/w\n").unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        assert_eq!(watcher_missing(dir.path()), None);
    }

    #[test]
    fn a_build_that_is_not_the_installed_one_is_stale() {
        let mode = stale_build("8849a37256a9ffff", Some("1832f837227cffff")).unwrap();
        let notice = mode.notice();
        assert_eq!(notice.key, "stale-build");
        // Both hashes, twelve characters each, and the remedy in the client's terms.
        assert!(notice.message.contains("build 8849a37256a9;"), "{notice:?}");
        assert!(notice.message.contains("build 1832f837227c is installed"));
        assert!(notice.remedy.contains("/mcp"), "{notice:?}");
        assert_eq!(stale_build("same", Some("same")), None);
        // Could not check: never a mismatch.
        assert_eq!(stale_build("a", None), None);
        assert_eq!(stale_build("a", Some("")), None);
    }

    #[test]
    fn a_missing_hnsw_index_is_reported_only_past_the_threshold() {
        let p = Project::new();
        p.embeddings(1_000);
        assert_eq!(derived_from_disk(p.root()), vec![]);

        p.embeddings(crate::embed::HNSW_THRESHOLD as u32);
        assert_eq!(derived_from_disk(p.root()), vec![DegradedMode::HnswMissing]);

        // The index without its `.meta` is as unusable as no index:
        // `search_hnsw` answers `None` for either.
        p.write("hnsw_index.usearch", b"stub");
        assert_eq!(derived_from_disk(p.root()), vec![DegradedMode::HnswMissing]);

        // A `.meta` naming another `embeddings.bin` is a stale index.
        p.write("hnsw_index.meta", &meta_header(1));
        assert_eq!(derived_from_disk(p.root()), vec![DegradedMode::HnswMissing]);

        p.write("hnsw_index.meta", &meta_header(p.embeddings_mtime_secs()));
        assert_eq!(derived_from_disk(p.root()), vec![]);
    }

    /// The binary sidecar header: [version][count][dim][emb_mtime_secs].
    fn meta_header(emb_mtime_secs: u64) -> Vec<u8> {
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&emb_mtime_secs.to_le_bytes());
        bytes
    }

    /// An empty document index has no `docs_embeddings.bin` either, so files
    /// alone cannot say the embeddings are missing: the indexer reports it,
    /// with the chunk count it has.
    #[test]
    fn missing_document_embeddings_are_reported_only_when_there_are_chunks() {
        let p = Project::new();
        p.embeddings(10);
        p.enable_docs();
        assert_eq!(derived_from_disk(p.root()), vec![], "files cannot tell");

        live::note_doc_embeddings(p.root(), 0);
        assert_eq!(
            live::for_root(p.root()),
            vec![],
            "an empty index is healthy"
        );

        live::note_doc_embeddings(p.root(), 12);
        let notices = live::for_root(p.root());
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].key, DegradedMode::DocEmbeddingsMissing.key());

        p.write("docs_embeddings.bin", &1u32.to_le_bytes());
        live::note_doc_embeddings(p.root(), 12);
        assert_eq!(live::for_root(p.root()), vec![]);
    }

    #[test]
    fn every_mode_has_its_own_key_and_wording() {
        let modes = [
            DegradedMode::EmbeddingsBuiltWithTrigram,
            DegradedMode::EmbeddingsMixed,
            DegradedMode::EmbedderMismatch {
                built: "model2vec".to_string(),
                query: "trigram".to_string(),
            },
            DegradedMode::TrigramEmbedder,
            DegradedMode::UnwatchedDirectories {
                failed: 2,
                first: "x".to_string(),
            },
            DegradedMode::CodeWatcherDeaf { misses: 2 },
            DegradedMode::DocReadsUnavailable {
                reason: "r".to_string(),
            },
            DegradedMode::GraphReopenBackoff {
                failures: 3,
                retry_secs: 20,
            },
            DegradedMode::ReindexWaitingForSlot { limit: 2 },
            DegradedMode::JobWaitingForSlot { limit: 3 },
            DegradedMode::EmbeddingsMissing,
            DegradedMode::EmbeddingsStale { minutes: 90 },
            DegradedMode::HnswMissing,
            DegradedMode::DocEmbeddingsMissing,
            DegradedMode::DocEmbeddingsPartial { chunks: 4 },
            DegradedMode::DocLinksUnscanned {
                unscanned: 3,
                total: 10,
            },
            DegradedMode::DocSyncUnknown {
                reason: "not a git repository".to_string(),
            },
            DegradedMode::IdsOutdated,
            DegradedMode::ScipLiteralOwnersUnavailable,
            DegradedMode::SessionsUnreadable {
                count: 1,
                first: "session_x.json: expected a string".to_string(),
            },
            DegradedMode::ScipUnknownLanguage {
                names: "`pyton`".to_string(),
            },
            DegradedMode::GraphHeldByWriter {
                pid: 4242,
                summary: "scip-enrich (PID 4242), held 3s".to_string(),
            },
            DegradedMode::WatcherMissing {
                root: "/p".to_string(),
            },
            DegradedMode::StaleBuild {
                running: "aaaaaaaaaaaa".to_string(),
                installed: "bbbbbbbbbbbb".to_string(),
            },
        ];
        let keys: std::collections::HashSet<_> = modes.iter().map(|m| m.key()).collect();
        let messages: std::collections::HashSet<_> = modes.iter().map(|m| m.message()).collect();
        assert_eq!(keys.len(), modes.len());
        assert_eq!(messages.len(), modes.len());
        for mode in &modes {
            let notice = mode.notice();
            assert_eq!(notice.key, mode.key());
            assert!(!notice.message.is_empty() && !notice.remedy.is_empty());
        }
    }

    fn marker(p: &Project, name: &str) {
        crate::embed::write_embedder_marker(&p.root().join(".infigraph/embeddings.bin"), name)
            .unwrap();
    }

    /// Read from disk alone: this is what a fresh process sees after the
    /// daemon that indexed with the fallback has gone.
    #[test]
    fn embeddings_built_with_the_trigram_embedder_are_reported_from_the_marker() {
        let p = Project::new();
        p.embeddings(10);
        marker(&p, "trigram");
        assert_eq!(
            embedder_modes(p.root(), None),
            vec![DegradedMode::EmbeddingsBuiltWithTrigram]
        );
    }

    #[test]
    fn an_absent_marker_or_a_model2vec_one_reports_nothing() {
        let p = Project::new();
        p.embeddings(10);
        assert_eq!(embedder_modes(p.root(), None), vec![]);
        assert_eq!(embedder_modes(p.root(), Some("trigram")), vec![]);
        marker(&p, "model2vec");
        assert_eq!(embedder_modes(p.root(), None), vec![]);
        assert_eq!(embedder_modes(p.root(), Some("model2vec")), vec![]);
    }

    #[test]
    fn a_query_embedder_that_differs_from_the_one_that_built_the_index_is_reported() {
        let p = Project::new();
        p.embeddings(10);
        marker(&p, "model2vec");
        assert_eq!(
            embedder_modes(p.root(), Some("trigram")),
            vec![DegradedMode::EmbedderMismatch {
                built: "model2vec".to_string(),
                query: "trigram".to_string(),
            }]
        );
        marker(&p, "trigram");
        assert_eq!(
            embedder_modes(p.root(), Some("model2vec")),
            vec![
                DegradedMode::EmbeddingsBuiltWithTrigram,
                DegradedMode::EmbedderMismatch {
                    built: "trigram".to_string(),
                    query: "model2vec".to_string(),
                }
            ]
        );
    }

    #[test]
    fn embeddings_from_two_embedders_are_reported_as_mixed() {
        let p = Project::new();
        p.embeddings(10);
        marker(&p, "mixed");
        assert_eq!(
            embedder_modes(p.root(), Some("model2vec")),
            vec![DegradedMode::EmbeddingsMixed]
        );
    }

    // --- what a live process reports about itself ---

    #[test]
    fn a_live_mode_is_set_replaced_and_cleared_by_key_per_root() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        live::set(
            a.path(),
            DegradedMode::UnwatchedDirectories {
                failed: 2,
                first: "x: denied".to_string(),
            },
        );
        live::set(
            a.path(),
            DegradedMode::UnwatchedDirectories {
                failed: 5,
                first: "y: denied".to_string(),
            },
        );
        let for_a = live::for_root(a.path());
        assert_eq!(for_a.len(), 1, "the same key replaces: {for_a:?}");
        assert!(for_a[0].message.contains('5'), "{}", for_a[0].message);
        assert_eq!(live::for_root(b.path()), vec![]);

        live::clear(a.path(), UNWATCHED_DIRECTORIES);
        assert_eq!(live::for_root(a.path()), vec![]);
    }

    #[test]
    fn the_embeddings_generation_check_sets_and_clears_the_live_mode() {
        let p = Project::new();
        p.embeddings(10);
        let sidecar = p.root().join(".infigraph/embeddings.bin");
        crate::embed::write_generation_marker(&sidecar, 3).unwrap();

        live::note_embeddings_generation(p.root(), 7);
        let notices = live::for_root(p.root());
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].key, EMBEDDINGS_STALE);
        assert!(notices[0].message.contains('3') && notices[0].message.contains('7'));

        crate::embed::write_generation_marker(&sidecar, 7).unwrap();
        live::note_embeddings_generation(p.root(), 7);
        assert_eq!(live::for_root(p.root()), vec![]);

        // No marker: cannot judge, so it is not reported.
        std::fs::remove_file(p.root().join(".infigraph/embeddings.bin.generation")).unwrap();
        live::note_embeddings_generation(p.root(), 9);
        assert_eq!(live::for_root(p.root()), vec![]);
    }

    /// The daemon's answer for a key replaces what this process derived for
    /// it: the daemon compares generations exactly, where the local rule for
    /// staleness is a file-time heuristic.
    #[test]
    fn the_daemons_notice_for_a_key_replaces_the_local_one() {
        let local = vec![
            DegradedMode::EmbeddingsStale { minutes: 90 }.notice(),
            DegradedMode::HnswMissing.notice(),
        ];
        let from_daemon = vec![
            DegradedMode::EmbeddingsBehindGraph {
                recorded: 3,
                current: 7,
            }
            .notice(),
            DegradedMode::DocReadsUnavailable {
                reason: "will not open".to_string(),
            }
            .notice(),
        ];
        let merged = merge(local, from_daemon.clone());
        let keys: Vec<&str> = merged.iter().map(|n| n.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![EMBEDDINGS_STALE, "hnsw-missing", "doc-reads-unavailable"]
        );
        assert_eq!(merged[0], from_daemon[0], "the daemon's wording wins");
    }

    /// A daemon that has compared the generations and reports no staleness
    /// overrules the local file-time guess. One that has not compared them
    /// (it just started, or the graph moved since) says nothing about it, and
    /// its silence must not erase a true local notice.
    #[test]
    fn a_daemon_overrules_the_local_staleness_guess_only_once_it_has_judged() {
        let local = vec![
            DegradedMode::EmbeddingsStale { minutes: 90 }.notice(),
            DegradedMode::HnswMissing.notice(),
        ];
        let judged = FromDaemon {
            notices: vec![],
            judged: vec![EMBEDDINGS_STALE.to_string()],
        };
        let keys: Vec<String> = merge_with_daemon(local.clone(), Some(judged))
            .into_iter()
            .map(|n| n.key)
            .collect();
        assert_eq!(keys, vec!["hnsw-missing"]);

        let not_judged = FromDaemon {
            notices: vec![],
            judged: vec![],
        };
        assert_eq!(merge_with_daemon(local.clone(), Some(not_judged)), local);
        // No daemon: the local rule stands.
        assert_eq!(merge_with_daemon(local.clone(), None), local);
    }

    /// The process that holds the graph has judged staleness once it has
    /// compared the marker with the graph's generation, and stops having
    /// judged it the moment the generation moves again.
    #[test]
    fn a_generation_comparison_is_a_judgment_until_the_graph_moves() {
        let p = Project::new();
        p.embeddings(10);
        let sidecar = p.root().join(".infigraph/embeddings.bin");
        let judged = || live::judged_for(p.root()).contains(&EMBEDDINGS_STALE.to_string());
        assert!(!judged(), "nothing compared yet");

        // No marker: cannot judge.
        live::note_embeddings_generation(p.root(), 7);
        assert!(!judged());

        crate::embed::write_generation_marker(&sidecar, 3).unwrap();
        live::note_embeddings_generation(p.root(), 7);
        assert!(judged());
        assert_eq!(live::for_root(p.root()).len(), 1);

        live::embeddings_generation_moved(p.root());
        assert!(!judged(), "the graph moved: the comparison is out of date");
        assert_eq!(live::for_root(p.root()), vec![]);
    }

    /// The footer's view of the daemon is fetched at most once per
    /// time-to-live, whatever the answer was: a wedged daemon costs one
    /// deadline per period, not one per tool call.
    #[test]
    fn the_cached_daemon_view_is_fetched_once_per_time_to_live() {
        let root = tempfile::tempdir().unwrap();
        let calls = std::cell::Cell::new(0u32);
        let fetch = || {
            calls.set(calls.get() + 1);
            None
        };
        let t0 = std::time::Instant::now();
        assert_eq!(cached_daemon_view(root.path(), t0, fetch), None);
        assert_eq!(
            cached_daemon_view(root.path(), t0 + DAEMON_VIEW_TTL / 2, fetch),
            None
        );
        assert_eq!(calls.get(), 1, "a failed lookup is cached too");
        cached_daemon_view(root.path(), t0 + DAEMON_VIEW_TTL, fetch);
        assert_eq!(calls.get(), 2, "and refetched once the period is over");
    }

    /// One rendering for every surface: the footer and the daemon's log use
    /// the line, `get_stats` the section.
    #[test]
    fn a_notice_renders_as_one_warning_line_and_a_section_lists_them() {
        let missing = DegradedMode::EmbeddingsMissing.notice();
        let line = missing.warning_line();
        assert!(line.starts_with("⚠ embeddings.bin is missing"), "{line}");
        assert!(
            line.ends_with("run `infigraph index` to rebuild them"),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1);

        assert_eq!(render_section(&[]), "Degraded modes: none");
        let section = render_section(&[missing.clone(), DegradedMode::HnswMissing.notice()]);
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(lines[0], "Degraded modes:");
        assert_eq!(lines.len(), 3, "{section}");
        assert_eq!(lines[1].trim(), line);
    }

    /// A notice from a newer build, with a key this build has no variant for,
    /// still deserializes: it is strings, not the enum.
    #[test]
    fn a_notice_with_an_unknown_key_still_reads() {
        let json = r#"{"key":"some-future-mode","message":"m","remedy":"r"}"#;
        let notice: Notice = serde_json::from_str(json).unwrap();
        assert_eq!(notice.key, "some-future-mode");
    }

    #[test]
    fn a_misspelled_disabled_language_is_a_mode_a_config_file_establishes() {
        let p = Project::new();
        let key = |notices: Vec<Notice>| notices.iter().any(|n| n.key == SCIP_UNKNOWN_LANGUAGE);
        assert!(!key(gather(p.root())));

        crate::settings_file::set_project_setting(p.root(), "scip", "disable", {
            let mut names = toml_edit::Array::new();
            names.push("pyton");
            toml_edit::value(names)
        })
        .unwrap();

        let notices = gather(p.root());
        let notice = notices
            .iter()
            .find(|n| n.key == SCIP_UNKNOWN_LANGUAGE)
            .unwrap_or_else(|| panic!("no notice: {notices:?}"));
        assert!(notice.message.contains("`pyton`"), "{notice:?}");
    }

    /// A daemon that hosts several worktrees lets one go and may serve it
    /// again: what it reported and ruled out for it does not carry over.
    #[test]
    fn a_root_this_process_no_longer_serves_keeps_no_notice() {
        let left = Project::new();
        left.embeddings(10);
        let sidecar = left.root().join(".infigraph/embeddings.bin");
        crate::embed::write_generation_marker(&sidecar, 3).unwrap();
        live::note_embeddings_generation(left.root(), 7);
        let stays = tempfile::tempdir().unwrap();
        for root in [left.root(), stays.path()] {
            live::set(
                root,
                DegradedMode::DocReadsUnavailable {
                    reason: "r".to_string(),
                },
            );
        }
        assert_eq!(live::for_root(left.root()).len(), 2);
        assert!(!live::judged_for(left.root()).is_empty());

        live::root_left(left.root());

        assert_eq!(live::for_root(left.root()), vec![], "a notice outlived it");
        assert!(
            live::judged_for(left.root()).is_empty(),
            "a judgement outlived it"
        );
        assert_eq!(
            live::for_root(stays.path()).len(),
            1,
            "another root lost its notice"
        );
        live::root_left(stays.path());
    }
}
