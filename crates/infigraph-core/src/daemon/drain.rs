use crate::daemon::queue::{DrainedQueue, IndexWorkQueue, PendingIndexItem, WaiterKind};
use crate::daemon_protocol::WriteResult;
use crate::model::FileExtraction;
use crate::resolve::ResolveStats;
use crate::watch::sink::{PathIndexer, PathOutcome};
use crate::CodeIndex;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// What the unified drain actually did, for the batch-flush path's
/// existing downstream steps (embedding updates, cross-file-call event
/// emission) to consume -- mirrors the subset of `IndexResult` those steps
/// already use.
#[allow(dead_code)]
pub(crate) struct DrainOutcome {
    /// The files this drain wrote, reduced to what resolution reads (see
    /// [`FileExtraction::reduce_to_resolution_inputs`]).
    pub extractions: Vec<FileExtraction>,
    /// Files queued only in case they had changed, whose content the graph
    /// already held: neither written nor resolved.
    pub unchanged: Vec<String>,
    pub resolve_stats: ResolveStats,
    /// Whether resolution failed after the write (logged and recorded).
    pub resolve_failed: bool,
    /// Every path this drain removed, for `RemoveFiles` waiters' counts.
    pub removals: Vec<String>,
    /// Dirty marks a whole-project scan in this drain proved reconciled (see
    /// `ScanResult::settled_marks`). Empty for any other drain.
    pub settled_marks: Vec<String>,
}

/// The execute side of the sink contract: the same drain, asked for by path.
/// Each call builds the queue a watcher would have filled and runs it through
/// [`execute_drain`], so the contract test exercises the real code path and
/// there is no second way to index a set of paths.
impl PathIndexer for CodeIndex {
    /// Indexes the paths whose content differs from what the graph holds. A
    /// path that is no longer on disk is a deletion.
    fn index_paths(&self, paths: &[PathBuf]) -> Result<PathOutcome> {
        let backend = self
            .backend()
            .ok_or_else(|| anyhow::anyhow!("graph not initialized"))?;
        let stored = backend.get_file_hashes()?;
        let mut queue = IndexWorkQueue::new();
        let mut present = Vec::new();
        for path in paths {
            let rel = self.relative(path);
            if self.root().join(&rel).exists() {
                present.push(rel);
            } else {
                queue.add_watch_removal(rel);
            }
        }
        for extraction in self.extract_paths(&present) {
            if stored.get(&extraction.file) != Some(&extraction.content_hash) {
                queue.add_structured(extraction);
            }
        }
        self.run_queue(queue)
    }

    /// Removes the files at, or under, each path, and nothing beside them.
    fn delete_paths(&self, paths: &[PathBuf]) -> Result<PathOutcome> {
        let backend = self
            .backend()
            .ok_or_else(|| anyhow::anyhow!("graph not initialized"))?;
        let stored = backend.get_file_hashes()?;
        let mut queue = IndexWorkQueue::new();
        for path in paths {
            let rel = self.relative(path);
            let below = format!("{rel}/");
            if stored.keys().any(|f| *f == rel || f.starts_with(&below)) {
                queue.add_watch_removal(rel);
            }
        }
        self.run_queue(queue)
    }

    fn index_all(&self) -> Result<PathOutcome> {
        let mut queue = IndexWorkQueue::new();
        queue.mark_whole_project();
        self.run_queue(queue)
    }
}

impl CodeIndex {
    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(self.root())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn run_queue(&self, mut queue: IndexWorkQueue) -> Result<PathOutcome> {
        if queue.is_empty() {
            return Ok(PathOutcome::default());
        }
        let outcome = execute_drain(self, queue.drain())?;
        Ok(PathOutcome {
            files: outcome.extractions.len() + outcome.removals.len(),
        })
    }
}

/// Runs one combined pass -- extract, upsert, remove, resolve -- against
/// everything a `DrainedQueue` accumulated, and replies to every waiter
/// folded into it. This is the fix for the coalescing bug: there is
/// exactly one execution here, computed fresh against the drained
/// snapshot, so no operation plans against information another operation
/// has since made stale.
#[allow(dead_code)]
pub(crate) fn execute_drain(infigraph: &CodeIndex, drained: DrainedQueue) -> Result<DrainOutcome> {
    // The run owner for the `index` last-run record (#209): the write paths
    // below note what they lose (edges a COPY dropped, a removal that failed,
    // call resolution that failed) and this takes it when the drain ends.
    let run = crate::last_run::begin(crate::last_run::Kind::Index);
    let _slow = crate::phase_clock::SlowOp::start(|| "drain".to_string());
    let outcome = answer_waiters(infigraph, drained);
    record_drain_run(infigraph.root(), run, &outcome);
    outcome
}

/// [`execute_drain`]'s work: run the drain and answer every waiter folded
/// into it.
fn answer_waiters(infigraph: &CodeIndex, mut drained: DrainedQueue) -> Result<DrainOutcome> {
    let waiters = std::mem::take(&mut drained.waiters);
    let use_learned = waiters
        .iter()
        .any(|w| w.kind == WaiterKind::ResolveCalls && w.use_learned);
    match run_drain(infigraph, drained, use_learned) {
        Ok(outcome) => {
            for waiter in waiters {
                let result = reply_for(&waiter, &outcome);
                waiter.reply.send(result);
            }
            Ok(outcome)
        }
        // Answered here, with the real cause: `Drop` would only say the
        // write was dropped.
        Err(e) => {
            let message = format!("daemon drain failed: {e}");
            for waiter in waiters {
                waiter.reply.send(WriteResult::Err {
                    message: message.clone(),
                });
            }
            Err(e)
        }
    }
}

/// Record a finished drain under `root` (see `last_run`). A drain that
/// changed nothing and lost nothing writes nothing: the watcher drains every
/// few seconds and an empty one is not news.
fn record_drain_run(root: &Path, run: crate::last_run::Run<'_>, result: &Result<DrainOutcome>) {
    let tally = run.end();
    let (ok, summary) = match result {
        Ok(outcome) => {
            if outcome.extractions.is_empty()
                && outcome.removals.is_empty()
                && tally.losses.is_empty()
            {
                return;
            }
            (
                true,
                format!(
                    "indexed {} file(s), removed {}",
                    outcome.extractions.len(),
                    outcome.removals.len()
                ),
            )
        }
        Err(e) => (false, format!("drain failed: {e:#}")),
    };
    crate::last_run::record(
        &root.join(".infigraph"),
        crate::last_run::Kind::Index,
        crate::last_run::RunRecord::new(ok, summary, tally),
    );
}

/// Files a client had already parsed when it sent them.
#[derive(Debug, Clone, Copy, Default)]
struct Received {
    to_write: usize,
    /// Written by an earlier drain; only their calls are resolved.
    to_resolve: usize,
}

/// The breakdown logged beside a slow drain's `drain took` line (same 5 s
/// threshold, `phase_clock::is_slow`): which phase held `index.lock`, and
/// whether the drain was a whole-project pass over many files or a few. A
/// drain under the threshold has no line. `received` counts the files a client
/// parsed and sent: without it the drains of a large `infigraph index` read as
/// "scanned 0, extracted 0", a minute of work on nothing.
fn phases_line(
    stamp: &str,
    whole_project: bool,
    scanned: usize,
    extracted: usize,
    received: Received,
    took: std::time::Duration,
    report: &str,
) -> Option<String> {
    crate::phase_clock::is_slow(took).then(|| {
        format!(
            "[daemon] {stamp} drain phases: whole-project {}, scanned {scanned} file(s), \
             extracted {extracted} file(s), received {} to write and {} to resolve: {}",
            if whole_project { "yes" } else { "no" },
            received.to_write,
            received.to_resolve,
            report
        )
    })
}

/// One combined pass -- extract, upsert, remove, resolve -- over everything
/// `drained` accumulated. Its waiters were taken out first, by
/// `execute_drain`, which answers them.
fn run_drain(
    infigraph: &CodeIndex,
    drained: DrainedQueue,
    use_learned: bool,
) -> Result<DrainOutcome> {
    let backend = infigraph
        .backend()
        .ok_or_else(|| anyhow::anyhow!("graph not initialized"))?;

    let mut clock = crate::phase_clock::PhaseClock::start();
    let mut scanned = 0usize;
    let mut to_extract: Vec<String> = Vec::new();
    let mut pre_parsed: Vec<FileExtraction> = Vec::new();
    let mut resolve_only: Vec<FileExtraction> = Vec::new();

    for (path, item) in drained.items {
        match item {
            PendingIndexItem::Raw => to_extract.push(path),
            PendingIndexItem::Structured(extraction) => pre_parsed.push(extraction),
            PendingIndexItem::ResolveOnly(extraction) => resolve_only.push(extraction),
        }
    }

    let received = Received {
        to_write: pre_parsed.len(),
        to_resolve: resolve_only.len(),
    };
    let drained_whole_project = drained.whole_project;
    let mut whole_project_stale: Vec<String> = Vec::new();
    let mut settled_marks: Vec<String> = Vec::new();
    if drained.whole_project {
        let scan = infigraph.scan_changed_files(backend)?;
        eprintln!(
            "[watch] {} whole-project scan: {} changed file(s), {} gone",
            crate::watch::log_stamp(),
            scan.extractions.len(),
            scan.stale_files.len()
        );
        scanned = scan.extractions.len();
        for extraction in scan.extractions {
            // A whole-project scan finding a change for a path that ALSO
            // has an explicit pending item takes a back seat to that
            // explicit item (it's more specific/recent); only add what
            // isn't already covered. `scan_changed_files` already parsed
            // this file -- keep that parse (push into `pre_parsed`) instead
            // of discarding it down to just `.file` and re-parsing it from
            // disk via `extract_paths` below.
            if !pre_parsed.iter().any(|e| e.file == extraction.file)
                && !to_extract.contains(&extraction.file)
            {
                pre_parsed.push(extraction);
            }
        }
        whole_project_stale = scan.stale_files;
        settled_marks = scan.settled_marks;
    }

    clock.lap("scan");

    let freshly_extracted: Vec<FileExtraction> = if to_extract.is_empty() {
        Vec::new()
    } else {
        infigraph.extract_paths(&to_extract)
    };
    let extracted = freshly_extracted.len();
    clock.lap("extract");

    let mut extractions = freshly_extracted;
    extractions.extend(pre_parsed);

    let mut removals: Vec<String> = drained.removals.into_iter().collect();
    removals.extend(whole_project_stale);
    for path in &removals {
        // A removal that fails leaves the file's symbols in the graph.
        if let Err(e) = backend.remove_file(path) {
            eprintln!("warning: could not remove {path} from the graph: {e:#}");
            crate::last_run::note("file removals failed", 1, &format!("{path}: {e:#}"));
        }
    }
    // A removal that came from a real filesystem event, where whether the
    // now-gone path was a file or a directory can no longer be determined --
    // also scan for and remove anything still in the graph under it as a
    // directory prefix. A no-op query for a path that was actually a file.
    for prefix in &drained.removal_prefixes {
        if let Err(e) = infigraph.remove_files_by_prefix(Path::new(prefix)) {
            eprintln!("warning: could not remove files under {prefix} from the graph: {e:#}");
            crate::last_run::note("file removals failed", 1, &format!("{prefix}/: {e:#}"));
        }
    }

    clock.lap("removals");

    // Read after the removals: one that took a directory took the rows of a
    // file queued below it.
    let mut unchanged: Vec<String> = Vec::new();
    if !extractions.is_empty() {
        let held = backend.get_file_hashes().unwrap_or_default();
        // The same edit reaches the graph from two sides (the watcher, and an
        // `infigraph index` that scanned before the watcher's drain landed),
        // and a generator rewrites files with the text they had. Writing such
        // a file again deletes and re-creates every row and edge it has.
        extractions.retain(|e| {
            let skip =
                drained.if_changed.contains(&e.file) && held.get(&e.file) == Some(&e.content_hash);
            if skip {
                unchanged.push(e.file.clone());
            }
            !skip
        });
        if !unchanged.is_empty() {
            eprintln!(
                "[watch] {} skipped {} file(s) whose content the graph already holds",
                crate::watch::log_stamp(),
                unchanged.len()
            );
        }
        if !extractions.is_empty() {
            backend.upsert_files_bulk(&extractions, held.is_empty())?;
        }
    }
    let extractions_count = extractions.len();
    // As the full rebuild does (#150): the graph has everything now, and
    // resolution reads a small part of it.
    for extraction in extractions.iter_mut().chain(&mut resolve_only) {
        extraction.reduce_to_resolution_inputs();
    }

    clock.lap("upsert");

    let learned = if use_learned {
        Some(crate::learned::LearnedStore::load(infigraph.root()))
    } else {
        None
    };
    // Moved into the resolve set (rather than cloned) to avoid a full deep
    // copy of every symbol/relation/statement in the batch -- the
    // upsert-only view (returned in `DrainOutcome`, and used for the
    // Index/UpsertFilesBulk waiter replies below) is restored afterward by
    // truncating off the `resolve_only` tail, since nothing else needs
    // those elements once `resolve_calls` has run.
    extractions.extend(resolve_only);
    let mut resolve_failed = false;
    let resolve_stats = backend
        .resolve_calls(&extractions, learned.as_ref())
        .unwrap_or_else(|e| {
            eprintln!("warning: call resolution failed: {e}");
            crate::last_run::note("call resolution failed", 1, &format!("{e:#}"));
            resolve_failed = true;
            ResolveStats {
                total_calls: 0,
                resolved: 0,
                unresolved: 0,
                learned_resolved: 0,
                inherits_resolved: 0,
            }
        });
    extractions.truncate(extractions_count);
    clock.lap("resolve");
    if let Some(line) = phases_line(
        &crate::watch::log_stamp(),
        drained_whole_project,
        scanned,
        extracted,
        received,
        clock.elapsed(),
        &clock.report(),
    ) {
        eprintln!("{line}");
    }

    Ok(DrainOutcome {
        extractions,
        unchanged,
        resolve_stats,
        resolve_failed,
        removals,
        settled_marks,
    })
}

/// What one waiter is told about a drain it was folded into.
fn reply_for(waiter: &crate::daemon::queue::Waiter, outcome: &DrainOutcome) -> WriteResult {
    // Scoped to the waiter's own requested paths when it named any --
    // otherwise a targeted request (e.g. a single-file `Index`) would
    // report a count that includes unrelated concurrent work folded
    // into the same drain. `paths: None` means the waiter is inherently
    // whole-batch scoped (whole-project `Index`), for which the
    // batch-wide count below is the correct answer.
    match waiter.kind {
        WaiterKind::Index | WaiterKind::UpsertFilesBulk | WaiterKind::UpsertAndResolve => {
            let count = match &waiter.paths {
                Some(paths) => outcome
                    .extractions
                    .iter()
                    .filter(|&e| paths.contains(&e.file))
                    .count(),
                None => outcome.extractions.len(),
            };
            if waiter.kind == WaiterKind::UpsertAndResolve {
                return WriteResult::Upserted {
                    total_files: waiter.paths.as_ref().map_or(count, Vec::len),
                    indexed_files: count,
                    resolve: (!outcome.resolve_failed).then(|| outcome.resolve_stats.clone()),
                };
            }
            WriteResult::Ok {
                total_files: count,
                indexed_files: count,
            }
        }
        WaiterKind::RemoveFiles => {
            let count = match &waiter.paths {
                Some(paths) => outcome
                    .removals
                    .iter()
                    .filter(|&r| paths.contains(r))
                    .count(),
                None => outcome.removals.len(),
            };
            WriteResult::Ok {
                total_files: count,
                indexed_files: count,
            }
        }
        WaiterKind::ResolveCalls => WriteResult::ResolveOk(outcome.resolve_stats.clone()),
    }
}

#[cfg(test)]
mod tests {
    //! Regression coverage for the daemon index-work-queue coalescing fix,
    //! driving IndexWorkQueue + execute_drain directly -- no real daemon
    //! process needed to prove the coalescing logic itself is correct. See
    //! docs/superpowers/specs/2026-08-03-daemon-index-work-queue-design.md.
    use super::*;
    use crate::daemon::coordinator_port::WriteReply;
    use crate::daemon::queue::{IndexWorkQueue, Waiter};
    use crate::lang::{LanguagePack, LanguageRegistry};
    use std::fs;

    // `LanguageRegistry::new()` starts empty -- no language packs are
    // registered by default. Same minimal Python pack pattern used by
    // `tests/index_perf.rs`/`combined_graph.rs`/`extract_pipeline.rs`.
    const PYTHON_ENTITIES: &str = r#"
(module
  (function_definition
    name: (identifier) @func.name) @func.def)

(class_definition
  name: (identifier) @class.name) @class.def
"#;

    const PYTHON_RELATIONS: &str = r#"
(call
  function: (identifier) @call.func) @call.site
"#;

    fn python_pack() -> LanguagePack {
        let grammar = tree_sitter_python::LANGUAGE.into();
        LanguagePack::new(
            "python",
            vec![".py"],
            grammar,
            PYTHON_ENTITIES,
            PYTHON_RELATIONS,
        )
        .unwrap()
    }

    fn python_registry() -> LanguageRegistry {
        let mut reg = LanguageRegistry::new();
        reg.register(python_pack());
        reg
    }

    fn open_project(root: &std::path::Path) -> CodeIndex {
        let mut prism = CodeIndex::open(root, python_registry()).unwrap();
        prism.init().unwrap();
        prism
    }

    /// Drives a `FullReindex` request synchronously (no real daemon loop
    /// needed), against a real temp-dir project: `try_start_full_reindex`
    /// (loop-thread gating + spawning the background build) followed by
    /// `finish_full_reindex` (loop-thread swap), exactly like a real
    /// `run_write_coordinator` tick's reap block, minus the loop
    /// itself. Replaces the old direct call to `serve_full_reindex_request`,
    /// which ran everything inline on one thread and no longer exists now
    /// that the build runs on `drain_rt`.
    fn drive_full_reindex_sync<MR>(
        root: &std::path::Path,
        queue: &std::sync::Arc<std::sync::Mutex<crate::daemon::queue::IndexWorkQueue>>,
        make_registry: &MR,
        held: &mut crate::daemon::HeldPrism,
    ) -> WriteResult
    where
        MR: Fn() -> Result<crate::lang::LanguageRegistry>,
    {
        let (reply, rx) = WriteReply::channel();
        let drain_rt = tokio::runtime::Runtime::new().unwrap();
        // Fresh, unparented token: none of this file's tests exercise
        // cancellation, so there's no daemon-lifetime token to thread
        // through this synchronous test helper.
        let daemon_token = tokio_util::sync::CancellationToken::new();
        if let Ok(Some(in_flight)) = crate::daemon::try_start_full_reindex(
            root,
            reply,
            queue,
            make_registry,
            false,
            &drain_rt,
            &daemon_token,
            &mut crate::daemon::reindex_gate::ReindexGate::with(None),
        ) {
            let registry = std::sync::Arc::new(make_registry().unwrap());
            let (guard, _) = crate::daemon::finish_full_reindex(
                root,
                in_flight.replies,
                &registry,
                held,
                drain_rt.block_on(in_flight.task.join()),
            );
            drop(guard);
        }
        rx.recv().expect("every outcome answers the reply")
    }

    // ---- #209 item 11: a drain leaves a record of what it lost ----

    use crate::last_run::{self, Kind};

    fn index_record(root: &std::path::Path) -> last_run::KindRecord {
        last_run::read(&root.join(".infigraph"), Kind::Index).unwrap_or_default()
    }

    fn no_outcome() -> DrainOutcome {
        DrainOutcome {
            extractions: Vec::new(),
            unchanged: Vec::new(),
            resolve_failed: false,
            resolve_stats: ResolveStats {
                total_calls: 0,
                resolved: 0,
                unresolved: 0,
                learned_resolved: 0,
                inherits_resolved: 0,
            },
            removals: Vec::new(),
            settled_marks: Vec::new(),
        }
    }

    #[test]
    fn the_phase_breakdown_is_logged_for_a_slow_drain_and_not_for_a_fast_one() {
        use std::time::Duration;
        let report = "scan 0.1s, total 5.0s";
        let none = Received::default();
        assert_eq!(
            phases_line("T", true, 9, 0, none, Duration::from_millis(4_999), report),
            None
        );
        let line = phases_line("T", true, 9, 2, none, Duration::from_secs(5), report).unwrap();
        assert_eq!(
            line,
            "[daemon] T drain phases: whole-project yes, scanned 9 file(s), \
             extracted 2 file(s), received 0 to write and 0 to resolve: scan 0.1s, total 5.0s"
        );
        // A client's batch: nothing read here, and not nothing to do.
        let sent = Received {
            to_write: 40,
            to_resolve: 3,
        };
        let one = phases_line("T", false, 0, 0, sent, Duration::from_secs(9), report).unwrap();
        assert!(one.contains("extracted 0 file(s), received 40 to write and 3 to resolve"));
    }

    #[test]
    fn a_drain_that_indexed_a_file_leaves_an_index_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("existing.py"), "def existing():\n    pass\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();
        fs::write(root.join("fourth.py"), "def fourth():\n    pass\n").unwrap();
        let mut queue = IndexWorkQueue::new();
        queue.add_raw("fourth.py".to_string());

        execute_drain(&prism, queue.drain()).unwrap();

        let last = index_record(root).last.expect("a drain left no record");
        assert!(last.ok, "{last:?}");
        assert!(last.summary.contains("1 file"), "{last:?}");
    }

    #[test]
    fn a_drain_with_nothing_to_do_leaves_no_record() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = open_project(tmp.path());

        execute_drain(&prism, IndexWorkQueue::new().drain()).unwrap();

        assert_eq!(index_record(tmp.path()).last, None);
    }

    #[test]
    fn a_drain_that_fails_is_recorded_as_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        // Opened and never initialised: the graph is not there to write to.
        let prism = CodeIndex::open(root, python_registry()).unwrap();
        let mut queue = IndexWorkQueue::new();
        queue.add_raw("a.py".to_string());

        assert!(execute_drain(&prism, queue.drain()).is_err());

        let problem = index_record(root)
            .last_problem
            .expect("a failed drain left no record");
        assert!(!problem.ok, "{problem:?}");
        assert!(problem.summary.contains("drain failed"), "{problem:?}");
    }

    #[test]
    fn a_loss_noted_during_a_drain_reaches_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();

        let run = last_run::begin(Kind::Index);
        last_run::note("CALLS edges dropped: missing endpoint", 3, "no such node");
        record_drain_run(root, run, &Ok(no_outcome()));

        let problem = index_record(root)
            .last_problem
            .expect("the loss was not recorded");
        assert_eq!(problem.losses[0].count, 3, "{problem:?}");
    }

    #[test]
    fn a_raw_entry_and_an_index_waiter_for_the_same_new_file_coalesce_into_one_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("existing.py"), "def existing():\n    pass\n").unwrap();

        let prism = open_project(root);
        // Bootstrap: one file already indexed, matching the live repro's setup
        // (a project that already has SOME content before the race file appears).
        prism.index().unwrap();

        // The exact scenario from the live repro: a new file appears, and
        // BEFORE the watcher's own debounce would have settled, an ad-hoc
        // Index request also targets it -- both land in the SAME queue before
        // any execution happens.
        fs::write(root.join("fourth.py"), "def fourth():\n    pass\n").unwrap();

        let mut queue = IndexWorkQueue::new();
        queue.add_raw("fourth.py".to_string());

        let (reply, reply_rx) = WriteReply::channel();
        queue.add_waiter(Waiter {
            kind: WaiterKind::Index,
            use_learned: false,
            reply,
            paths: None,
        });

        let drained = queue.drain();
        let outcome = execute_drain(&prism, drained).unwrap();

        // Exactly one extraction/upsert occurred for fourth.py -- the whole
        // point of this test. Before the fix, this scenario (a Raw entry
        // already queued, plus a second, independent decision to index the
        // same file) produced TWO separate index_files calls and a duplicate
        // primary key error.
        assert_eq!(outcome.extractions.len(), 1);
        assert_eq!(outcome.extractions[0].file, "fourth.py");

        // The waiter's reply reflects the real combined execution.
        let reply = reply_rx.recv().unwrap();
        match reply {
            WriteResult::Ok { indexed_files, .. } => {
                assert_eq!(indexed_files, 1);
            }
            other => panic!("expected WriteResult::Ok, got {other:?}"),
        }
    }

    #[test]
    fn resolve_only_extractions_do_not_trigger_a_redundant_upsert() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();

        let backend = prism.backend().unwrap();
        let existing_hash_count_before = backend.get_file_hashes().unwrap().len();

        let mut queue = IndexWorkQueue::new();
        let extraction = FileExtraction {
            file: "a.py".to_string(),
            language: "python".to_string(),
            content_hash: "whatever".to_string(),
            symbols: Vec::new(),
            relations: Vec::new(),
            statements: Vec::new(),
        };
        queue.add_resolve_only(extraction);
        let drained = queue.drain();
        let outcome = execute_drain(&prism, drained).unwrap();

        // resolve_only contributes to the resolve pass, not the upsert pass --
        // outcome.extractions (the upsert set) must be empty, even though the
        // resolve step ran against a.py.
        assert!(
            outcome.extractions.is_empty(),
            "ResolveOnly items must not appear in the upsert extraction set"
        );
        assert_eq!(
            backend.get_file_hashes().unwrap().len(),
            existing_hash_count_before,
            "a redundant upsert would not change the hash count here, but IS a real wasted write -- \
             this assertion documents the guarantee this test exists to protect"
        );
    }

    /// `(source, target)` of every CALLS edge, sorted.
    fn calls(prism: &CodeIndex) -> Vec<Vec<String>> {
        let mut rows = prism
            .backend()
            .unwrap()
            .raw_query("MATCH (a:Symbol)-[:CALLS]->(b:Symbol) RETURN a.id, b.id")
            .unwrap();
        rows.sort();
        rows
    }

    fn generation(prism: &CodeIndex) -> i64 {
        prism.backend().unwrap().current_ast_generation().unwrap()
    }

    /// `main.py` calling `helper` in `lib.py`, indexed.
    fn two_file_project(root: &std::path::Path) -> CodeIndex {
        fs::write(root.join("lib.py"), "def helper():\n    pass\n").unwrap();
        fs::write(root.join("main.py"), "def run():\n    helper()\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();
        assert_eq!(
            calls(&prism),
            [["main.py::run".to_string(), "lib.py::helper".to_string()]]
        );
        prism
    }

    /// Queues what a client's `UpsertFilesBulk` with `resolve_too` does.
    fn drain_sent(
        prism: &CodeIndex,
        files: &[&str],
        only_changed: bool,
    ) -> (DrainOutcome, WriteResult) {
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        let mut queue = IndexWorkQueue::new();
        for extraction in prism.extract_paths(&files) {
            if only_changed {
                queue.add_structured_if_changed(extraction);
            } else {
                queue.add_structured(extraction);
            }
        }
        let (reply, reply_rx) = WriteReply::channel();
        queue.add_waiter(Waiter {
            kind: WaiterKind::UpsertAndResolve,
            use_learned: false,
            reply,
            paths: Some(files),
        });
        let outcome = execute_drain(prism, queue.drain()).unwrap();
        (outcome, reply_rx.recv().unwrap())
    }

    /// `infigraph index` scans while the watcher's own drain of the same edit
    /// is running, then sends what it parsed: on a 547,200-symbol graph those
    /// 600 files were deleted, written and resolved a second time (40 s).
    #[test]
    fn a_sent_file_the_graph_has_caught_up_with_is_not_written_again() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        let before = generation(&prism);

        let (outcome, reply) = drain_sent(&prism, &["main.py", "lib.py"], true);

        assert!(outcome.extractions.is_empty());
        let mut unchanged = outcome.unchanged;
        unchanged.sort();
        assert_eq!(unchanged, ["lib.py", "main.py"]);
        assert_eq!(generation(&prism), before, "the graph must be untouched");
        assert_eq!(
            reply,
            WriteResult::Upserted {
                total_files: 2,
                indexed_files: 0,
                resolve: Some(ResolveStats::default()),
            }
        );
    }

    #[test]
    fn a_sent_file_that_did_change_is_written_and_its_calls_resolved_in_one_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        fs::write(
            tmp.path().join("main.py"),
            "def go():\n    helper()\n\ndef lost():\n    nowhere()\n",
        )
        .unwrap();

        let (outcome, reply) = drain_sent(&prism, &["main.py", "lib.py"], true);

        assert_eq!(outcome.extractions.len(), 1);
        assert_eq!(outcome.unchanged, ["lib.py"]);
        assert_eq!(
            calls(&prism),
            [["main.py::go".to_string(), "lib.py::helper".to_string()]]
        );
        let WriteResult::Upserted {
            total_files: 2,
            indexed_files: 1,
            resolve: Some(stats),
        } = reply
        else {
            panic!("unexpected reply {reply:?}");
        };
        assert_eq!((stats.resolved, stats.unresolved), (1, 1), "{stats:?}");

        // What the client used to ask for next finds nothing to add.
        let backend = prism.backend().unwrap();
        let again = prism.extract_paths(&["main.py".to_string()]);
        assert_eq!(backend.resolve_calls(&again, None).unwrap(), stats);
        assert_eq!(calls(&prism).len(), 1);
    }

    /// `index_files` names unchanged dependents to have them redone.
    #[test]
    fn a_sent_file_is_rewritten_unchanged_when_the_client_insists() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        let (outcome, _) = drain_sent(&prism, &["main.py"], false);
        assert_eq!(outcome.extractions.len(), 1);
        assert!(outcome.unchanged.is_empty());
        assert_eq!(calls(&prism).len(), 1);
    }

    /// A watch event for a file a generator rewrote with the text it had.
    #[test]
    fn a_touched_file_is_read_and_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        let before = generation(&prism);
        let mut queue = IndexWorkQueue::new();
        queue.add_raw_if_changed("lib.py".to_string());
        let outcome = execute_drain(&prism, queue.drain()).unwrap();
        assert!(outcome.extractions.is_empty());
        // Named, so the coordinator clears its dirty mark.
        assert_eq!(outcome.unchanged, ["lib.py"]);
        assert_eq!(generation(&prism), before);
    }

    /// A checkout can replace a directory: its removal takes the rows of the
    /// files below it, so one that is back with the same content is missing.
    #[test]
    fn a_file_whose_rows_the_same_drain_removed_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/a.py"), "def a():\n    pass\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();
        let mut queue = IndexWorkQueue::new();
        queue.add_watch_removal("pkg".to_string());
        queue.add_raw_if_changed("pkg/a.py".to_string());
        let outcome = execute_drain(&prism, queue.drain()).unwrap();
        assert_eq!(outcome.extractions.len(), 1);
        let held = prism.backend().unwrap().get_file_hashes().unwrap();
        assert!(held.contains_key("pkg/a.py"), "{held:?}");
    }

    /// Marks no write will ever name: a file the graph already holds, a
    /// directory, a file no language claims, and a path that is gone. A daemon
    /// that stopped before draining leaves these behind.
    fn leave_marks_nothing_will_write(root: &std::path::Path) -> Vec<String> {
        fs::create_dir(root.join("pkg")).unwrap();
        fs::write(root.join("notes.txt"), "notes").unwrap();
        let marks: Vec<String> = ["lib.py", "pkg", "notes.txt", "gone.py"]
            .map(String::from)
            .to_vec();
        crate::dirty::mark_dirty(&root.join(".infigraph"), &marks).unwrap();
        marks
    }

    fn pending(root: &std::path::Path) -> Vec<String> {
        let mut paths: Vec<String> = crate::dirty::pending_dirty(&root.join(".infigraph"))
            .unwrap()
            .into_iter()
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn an_index_run_settles_marks_on_paths_it_had_nothing_to_write_for() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        leave_marks_nothing_will_write(tmp.path());
        prism.index().unwrap();
        assert!(pending(tmp.path()).is_empty(), "{:?}", pending(tmp.path()));
    }

    #[test]
    fn a_whole_project_drain_names_every_earlier_mark_as_settled() {
        let tmp = tempfile::tempdir().unwrap();
        let prism = two_file_project(tmp.path());
        let mut marks = leave_marks_nothing_will_write(tmp.path());
        let mut queue = IndexWorkQueue::new();
        queue.mark_whole_project();
        let mut settled = execute_drain(&prism, queue.drain()).unwrap().settled_marks;
        marks.sort();
        settled.sort();
        assert_eq!(settled, marks);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_scan_could_not_read_stays_marked() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let prism = two_file_project(root);
        crate::dirty::mark_dirty(&root.join(".infigraph"), &["lib.py".to_string()]).unwrap();
        fs::set_permissions(root.join("lib.py"), fs::Permissions::from_mode(0o000)).unwrap();
        prism.index().unwrap();
        assert_eq!(pending(root), ["lib.py"]);
    }

    #[test]
    fn a_full_reindex_settles_the_marks_that_preceded_it() {
        let tmp = tempfile::tempdir().unwrap();
        full_reindex_after_old_py_moves_to_new_py(tmp.path(), |root| {
            crate::dirty::mark_dirty(&root.join(".infigraph"), &["pkg".to_string()]).unwrap();
        });
        assert!(pending(tmp.path()).is_empty(), "{:?}", pending(tmp.path()));
    }

    /// Index `old.py`, replace it with `new.py` -- the "the codebase moved on"
    /// case a full reindex exists for -- and drive a full reindex through the
    /// coordinator's path. `before_reindex` runs on the project root just
    /// before the request is submitted.
    fn full_reindex_after_old_py_moves_to_new_py(
        root: &std::path::Path,
        before_reindex: impl FnOnce(&std::path::Path),
    ) -> crate::daemon_protocol::WriteResult {
        fs::write(root.join("old.py"), "def old_symbol():\n    pass\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();
        assert!(root
            .join(".infigraph")
            .join(crate::graph::names::STEM)
            .exists());

        fs::remove_file(root.join("old.py")).unwrap();
        fs::write(root.join("new.py"), "def new_symbol():\n    pass\n").unwrap();
        before_reindex(root);
        // The coordinator opens its own handle, and a daemon never has a
        // second one on its graph; lbug refuses the open if this one lives.
        drop(prism);

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Ok(python_registry());

        drive_full_reindex_sync(root, &queue, &make_registry, &mut held)
    }

    /// A handle this process still holds on the live path makes lbug refuse
    /// the post-swap reopen. That says nothing about the swapped-in image, so
    /// it must stay live and nothing may be filed as corrupt.
    #[test]
    fn full_reindex_does_not_quarantine_a_graph_this_process_still_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();
        let holder = open_project(root);
        holder.index().unwrap();

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Ok(python_registry());
        let reply = drive_full_reindex_sync(root, &queue, &make_registry, &mut held);

        let crate::daemon_protocol::WriteResult::Err { message } = reply else {
            panic!("a refused reopen must be reported, got {reply:?}");
        };
        assert!(!message.contains("quarantined as corruption"), "{message}");
        assert!(
            !set_aside_names(root)
                .iter()
                .any(|n| n.starts_with(crate::graph::names::CORRUPT_PREFIX)),
            "the swapped-in graph was quarantined: {message}"
        );
        assert!(root
            .join(".infigraph")
            .join(crate::graph::names::STEM)
            .exists());
        drop(holder);
    }

    /// Names in `.infigraph/` set aside into the retirement or corruption pool.
    fn set_aside_names(root: &std::path::Path) -> Vec<String> {
        fs::read_dir(root.join(".infigraph"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with(crate::graph::names::PREVIOUS_PREFIX)
                    || n.starts_with(crate::graph::names::CORRUPT_PREFIX)
            })
            .collect()
    }

    /// #175: a superseded graph that was past its growth guard is kept aside
    /// only until the swap is verified, then discarded -- as a restore point it
    /// is the bloat the rebuild removed, at full size.
    #[test]
    fn full_reindex_discards_a_superseded_graph_that_was_past_its_growth_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let reply = full_reindex_after_old_py_moves_to_new_py(root, |root| {
            // The sittir shape: a live graph far past a realistic baseline,
            // while the rebuild itself lands well under it. The extension is
            // sparse, so no page the store reads is rewritten.
            let tg = crate::graph::store_util::floorless_infigraph_dir(root);
            fs::write(
                tg.join(crate::graph::names::HEALTH),
                r#"{"healthy_size_bytes": 1048576}"#,
            )
            .unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(tg.join(crate::graph::names::STEM))
                .unwrap()
                .set_len(64 * 1024 * 1024)
                .unwrap();
        });

        assert!(
            matches!(
                reply,
                crate::daemon_protocol::WriteResult::FullReindexOk { .. }
            ),
            "expected FullReindexOk, got {reply:?}"
        );
        assert_eq!(
            set_aside_names(root),
            Vec::<String>::new(),
            "the bloated superseded graph must not be retained"
        );
    }

    /// Drives a `FullReindex` request directly (no real daemon process)
    /// against a real temp-dir project: seeds a graph, submits FullReindex,
    /// confirms the old content is genuinely gone and the graph is rebuilt,
    /// and confirms the old graph directory was quarantined (renamed aside),
    /// not deleted.
    #[test]
    fn a_landed_full_reindex_is_recorded_and_repairs_the_drains_problem() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let reply = full_reindex_after_old_py_moves_to_new_py(root, |root| {
            // A drain earlier lost edges; the rebuild replaces all of them.
            let mut lost = last_run::Tally::default();
            lost.note("CALLS edges dropped: missing endpoint", 3, "no such node");
            last_run::record(
                &root.join(".infigraph"),
                Kind::Index,
                last_run::RunRecord::new(true, "indexed 1 file(s)", lost),
            );
        });

        assert!(matches!(
            reply,
            crate::daemon_protocol::WriteResult::FullReindexOk { .. }
        ));
        let reindex = last_run::read(&root.join(".infigraph"), Kind::Reindex)
            .and_then(|r| r.last)
            .expect("a landed reindex left no record");
        assert!(reindex.ok, "{reindex:?}");
        assert_eq!(
            index_record(root).last_problem,
            None,
            "a rebuilt graph still carries a drain's loss"
        );
    }

    #[test]
    fn full_reindex_rebuilds_the_graph_and_quarantines_the_old_one() {
        use crate::graph::GraphBackend;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old_graph_path = root.join(".infigraph").join(crate::graph::names::STEM);
        let reply = full_reindex_after_old_py_moves_to_new_py(root, |_| {});
        match reply {
            crate::daemon_protocol::WriteResult::FullReindexOk { indexed_files, .. } => {
                assert_eq!(
                    indexed_files, 1,
                    "only new.py should be in the rebuilt graph"
                );
            }
            other => panic!("expected WriteResult::FullReindexOk, got {other:?}"),
        }

        // Verify against a completely fresh read connection, not the
        // (now-poisoned) `held` handle from before the swap.
        let verify = crate::graph::KuzuBackend::open_read_only(&old_graph_path).unwrap();
        let rows = verify.raw_query("MATCH (s:Symbol) RETURN s.name").unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert!(
            names.contains(&"new_symbol"),
            "rebuilt graph must contain the new symbol"
        );
        assert!(
            !names.contains(&"old_symbol"),
            "rebuilt graph must not contain the old symbol"
        );

        let aside = set_aside_names(root);
        // Count only BASE pool entries ("graph.previous.<ts>", all digits
        // after the infix): the retire also relocates WAL-family siblings
        // sharing the stem ("graph.previous.<ts>.wal"), which are part of
        // the same single retired entry, not extra entries.
        let base_entries: Vec<&String> = aside
            .iter()
            .filter(|n| {
                n.strip_prefix(crate::graph::names::PREVIOUS_PREFIX)
                    .or_else(|| n.strip_prefix(crate::graph::names::CORRUPT_PREFIX))
                    .is_some_and(|rest| {
                        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                    })
            })
            .collect();
        assert_eq!(
            base_entries.len(),
            1,
            "the old graph must be moved aside (renamed), not deleted: {aside:?}"
        );
        assert!(
            aside
                .iter()
                .all(|n| n.starts_with(crate::graph::names::PREVIOUS_PREFIX)),
            "a healthy superseded graph (and its WAL siblings) must go to the rollback \
             pool, not the corruption-evidence pool: {aside:?}"
        );
    }

    /// Regression coverage for the WAL-family half of the final review's C1:
    /// a rebuild interrupted by a SIGKILL can leave `graph.rebuilding.wal*`
    /// behind with its own (now dead) database ID. The stale-leftover cleanup
    /// used to be gated on the *base image* existing and only removed that,
    /// so a surviving WAL sibling was never cleaned -- and a fresh
    /// `graph.rebuilding` created beside it is permanently unopenable
    /// ("Database ID ... does not match"), wedging every future full reindex
    /// with no self-healing path. This test seeds exactly that state: a WAL
    /// sibling with NO base image, which is what the old guard skipped.
    #[test]
    fn full_reindex_clears_a_stale_rebuilding_wal_left_by_an_interrupted_run() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();

        let prism = open_project(root);
        prism.index().unwrap();

        let infigraph_dir = root.join(".infigraph");
        let stale_wal = infigraph_dir.join(crate::graph::names::sibling(".rebuilding.wal"));
        let stale_checkpoint =
            infigraph_dir.join(crate::graph::names::sibling(".rebuilding.wal.checkpoint"));
        fs::write(&stale_wal, b"a dead database's write-ahead log").unwrap();
        fs::write(&stale_checkpoint, b"and its checkpoint temp file").unwrap();
        assert!(
            !infigraph_dir.join(crate::graph::names::REBUILDING).exists(),
            "the interesting case is a WAL sibling with no base image"
        );

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        // A daemon never has a second handle on its graph.
        drop(prism);
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Ok(python_registry());

        let reply = drive_full_reindex_sync(root, &queue, &make_registry, &mut held);

        assert!(
            matches!(
                reply,
                crate::daemon_protocol::WriteResult::FullReindexOk { .. }
            ),
            "a stale WAL leftover must not wedge the reindex, got {reply:?}"
        );
        assert!(
            !stale_wal.exists() && !stale_checkpoint.exists(),
            "the stale WAL family must be cleaned up, not left for the next run to inherit"
        );
    }

    /// Regression coverage for the final review's I2: the swap replaces the
    /// graph wholesale, so TESTED_BY edges the live graph held are destroyed.
    /// Nothing downstream restores them -- the CLI's own derivation is gated
    /// on `indexed_files > 0`, and after a full rebuild every file hash
    /// matches, so the next ordinary index skips it too. The daemon must
    /// therefore re-derive them itself before swapping.
    #[test]
    fn full_reindex_rederives_tested_by_edges_the_swap_would_otherwise_destroy() {
        use crate::graph::GraphBackend;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // `test_`-prefixed function in a `test_`-named file is what marks a
        // symbol as kind `Test` (see `extract::entities`), and TESTED_BY is
        // derived from a Test symbol's CALLS edges.
        fs::write(root.join("lib.py"), "def target():\n    pass\n").unwrap();
        fs::write(
            root.join("test_lib.py"),
            "def test_target():\n    target()\n",
        )
        .unwrap();

        let prism = open_project(root);
        prism.index().unwrap();

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        // A daemon never has a second handle on its graph.
        drop(prism);
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Ok(python_registry());

        let reply = drive_full_reindex_sync(root, &queue, &make_registry, &mut held);
        assert!(
            matches!(reply, WriteResult::FullReindexOk { .. }),
            "{reply:?}"
        );

        let verify = crate::graph::KuzuBackend::open_read_only(
            &root.join(".infigraph").join(crate::graph::names::STEM),
        )
        .unwrap();
        let rows = verify
            .raw_query("MATCH (s:Symbol)-[:TESTED_BY]->(t:Symbol) RETURN s.name, t.name")
            .unwrap();
        assert!(
            !rows.is_empty(),
            "the rebuilt graph must carry TESTED_BY edges; without re-derivation \
             the swap silently drops them for good"
        );
    }

    /// Regression coverage for the registry-build failure branch of
    /// `try_start_full_reindex` (the `make_registry()` early return in
    /// `watch/mod.rs`): a `FullReindex` request whose language
    /// registry fails to build must reply with an explicit error and leave
    /// the live graph completely untouched -- no partial rebuild, no
    /// `graph.rebuilding` left behind. This is the property build-fresh-
    /// then-swap exists to guarantee; the two tests above only exercise the
    /// success path, so without this test that guarantee was unverified
    /// anywhere in the codebase.
    #[test]
    fn full_reindex_replies_with_an_error_and_leaves_the_old_graph_untouched_when_the_registry_build_fails(
    ) {
        use crate::graph::GraphBackend;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("old.py"), "def old_symbol():\n    pass\n").unwrap();

        let prism = open_project(root);
        prism.index().unwrap();

        let live_graph_path = root.join(".infigraph").join(crate::graph::names::STEM);
        assert!(live_graph_path.exists());

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Err(anyhow::anyhow!("injected registry failure"));

        let reply = drive_full_reindex_sync(root, &queue, &make_registry, &mut held);

        match reply {
            crate::daemon_protocol::WriteResult::Err { message } => {
                assert!(
                    message.contains("full reindex failed"),
                    "expected a full-reindex failure message, got: {message}"
                );
            }
            other => panic!("expected WriteResult::Err, got {other:?}"),
        }

        // Verify against a completely fresh read connection, matching the
        // success-path test's own approach: the original content must
        // still be there, untouched by the failed attempt.
        let verify = crate::graph::KuzuBackend::open_read_only(&live_graph_path).unwrap();
        let rows = verify.raw_query("MATCH (s:Symbol) RETURN s.name").unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert!(
            names.contains(&"old_symbol"),
            "a registry-build failure must leave the live graph's original content untouched"
        );

        let rebuilding_path = root
            .join(".infigraph")
            .join(crate::graph::names::REBUILDING);
        assert!(
            !rebuilding_path.exists(),
            "a registry-build failure must not leave graph.rebuilding behind"
        );
    }

    /// Regression coverage for the "superseded waiters" property of
    /// `try_start_full_reindex`: a request only *queued* (not yet
    /// executing) when `FullReindex` arrives is genuinely moot -- the full
    /// reindex is about to re-scan every file from disk regardless of what
    /// was pending -- but its waiter must still be answered, not left
    /// hanging until its own timeout. Without this test the drain-and-reply
    /// loop that implements this could regress (e.g. an early return before
    /// answering waiters, or draining without replying) and nothing would
    /// fail except a client silently hanging in production.
    #[test]
    fn full_reindex_answers_a_superseded_waiter_with_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();

        let prism = open_project(root);
        prism.index().unwrap();

        let queue = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon::queue::IndexWorkQueue::new(),
        ));
        // A request queued but not yet executing when FullReindex arrives.
        let (superseded_reply, superseded_reply_rx) = WriteReply::channel();
        queue.lock().unwrap().add_waiter(Waiter {
            kind: WaiterKind::Index,
            use_learned: false,
            reply: superseded_reply,
            paths: None,
        });

        // A daemon never has a second handle on its graph.
        drop(prism);
        let mut held = crate::daemon::HeldPrism::new();
        let make_registry = || Ok(python_registry());

        let reply = drive_full_reindex_sync(root, &queue, &make_registry, &mut held);
        assert!(
            matches!(reply, WriteResult::FullReindexOk { .. }),
            "{reply:?}"
        );

        let reply: crate::daemon_protocol::WriteResult = superseded_reply_rx.recv().unwrap();
        match reply {
            crate::daemon_protocol::WriteResult::Err { message } => {
                assert!(
                    message.contains("superseded"),
                    "a superseded waiter's reply must explain why, got: {message}"
                );
            }
            other => panic!("expected WriteResult::Err, got {other:?}"),
        }
    }

    /// Regression test for a final-review Critical finding: the watch loop's
    /// `WatchEventKind::Removed` handling used to call both `remove_file`
    /// (the exact path) and `remove_files_by_prefix` (anything nested under
    /// it, for directory removal) directly and unlocked. Coalescing removal
    /// into the queue (`add_removal`) kept only the exact-path removal --
    /// deleting a whole directory left every file that had been under it
    /// stranded in the graph forever, since the real daemon runs with no
    /// periodic whole-project scan to eventually notice the drift.
    /// `add_watch_removal` (used only for genuine filesystem removal events)
    /// restores the directory-prefix scan/removal alongside the exact-path
    /// removal.
    #[test]
    fn a_watch_removal_of_a_directory_removes_every_file_that_was_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.py"), "def a():\n    pass\n").unwrap();
        fs::write(root.join("sub/b.py"), "def b():\n    pass\n").unwrap();
        fs::write(root.join("top.py"), "def top():\n    pass\n").unwrap();

        let prism = open_project(root);
        prism.index().unwrap();

        let backend = prism.backend().unwrap();
        let hashes_before = backend.get_file_hashes().unwrap();
        assert!(hashes_before.contains_key("sub/a.py"));
        assert!(hashes_before.contains_key("sub/b.py"));
        assert!(hashes_before.contains_key("top.py"));

        // The directory is already gone from disk by the time a real
        // filesystem removal event would fire -- nothing left to inspect to
        // tell it apart from a single-file removal.
        fs::remove_dir_all(root.join("sub")).unwrap();

        let mut queue = IndexWorkQueue::new();
        queue.add_watch_removal("sub".to_string());
        let drained = queue.drain();
        let outcome = execute_drain(&prism, drained).unwrap();
        assert!(outcome.extractions.is_empty());

        let hashes_after = backend.get_file_hashes().unwrap();
        assert!(
            !hashes_after.contains_key("sub/a.py"),
            "a file under the deleted directory must be removed from the graph"
        );
        assert!(
            !hashes_after.contains_key("sub/b.py"),
            "a file under the deleted directory must be removed from the graph"
        );
        assert!(
            hashes_after.contains_key("top.py"),
            "a file outside the deleted directory must survive"
        );
    }

    /// Regression test for a final-review Important finding: every
    /// Index/UpsertFilesBulk waiter folded into a drain used to be told
    /// `extractions.len()` for the WHOLE merged batch, even when its own
    /// request named only one file -- so a targeted single-file `Index`
    /// request could report having indexed hundreds of files that were
    /// actually someone else's concurrent work riding along in the same
    /// drain. `Waiter::paths` lets a waiter's reply be scoped to what it
    /// actually asked for.
    #[test]
    fn a_targeted_waiter_reports_a_count_scoped_to_its_own_request_not_the_whole_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.py"), "def a():\n    pass\n").unwrap();
        fs::write(root.join("b.py"), "def b():\n    pass\n").unwrap();
        let prism = open_project(root);
        prism.index().unwrap();

        // Both files changed since the last index -- both will be
        // re-extracted by this one combined drain.
        fs::write(
            root.join("a.py"),
            "def a():\n    pass\n\ndef a2():\n    pass\n",
        )
        .unwrap();
        fs::write(
            root.join("b.py"),
            "def b():\n    pass\n\ndef b2():\n    pass\n",
        )
        .unwrap();

        let mut queue = IndexWorkQueue::new();
        queue.add_raw("a.py".to_string());
        queue.add_raw("b.py".to_string());

        // A targeted waiter that only ever asked about a.py.
        let (targeted_reply, targeted_reply_rx) = WriteReply::channel();
        queue.add_waiter(Waiter {
            kind: WaiterKind::Index,
            use_learned: false,
            reply: targeted_reply,
            paths: Some(vec!["a.py".to_string()]),
        });

        // A whole-project waiter, riding along in the same drain.
        let (whole_project_reply, whole_project_reply_rx) = WriteReply::channel();
        queue.add_waiter(Waiter {
            kind: WaiterKind::Index,
            use_learned: false,
            reply: whole_project_reply,
            paths: None,
        });

        let drained = queue.drain();
        let outcome = execute_drain(&prism, drained).unwrap();
        assert_eq!(
            outcome.extractions.len(),
            2,
            "test setup is wrong: both a.py and b.py should have been re-extracted"
        );

        let targeted: WriteResult = targeted_reply_rx.recv().unwrap();
        match targeted {
            WriteResult::Ok { indexed_files, .. } => assert_eq!(
                indexed_files, 1,
                "a waiter that only asked about a.py must not be told about b.py's \
                 concurrent, unrelated work"
            ),
            other => panic!("expected WriteResult::Ok, got {other:?}"),
        }

        let whole_project: WriteResult = whole_project_reply_rx.recv().unwrap();
        match whole_project {
            WriteResult::Ok { indexed_files, .. } => assert_eq!(
                indexed_files, 2,
                "a paths: None waiter is inherently whole-batch scoped"
            ),
            other => panic!("expected WriteResult::Ok, got {other:?}"),
        }
    }
}
