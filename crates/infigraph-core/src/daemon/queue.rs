use crate::model::FileExtraction;
use crate::pending_paths::{PendingPaths, Taken};
use std::collections::{HashMap, HashSet};

/// A single file's pending index-shaped work, before it's known whether the
/// file needs a fresh disk read (`Raw`) or already carries pre-parsed
/// content from a client that did its own local parsing (`Structured`,
/// `ResolveOnly`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PendingIndexItem {
    /// Needs fresh extraction from disk at drain time.
    Raw,
    /// Pre-parsed by a client (`UpsertFilesBulk`); needs both upsert and resolve.
    Structured(FileExtraction),
    /// Pre-parsed by a client (`ResolveCalls`) whose content was already
    /// upserted by an earlier, separate drain -- needs resolve only, must
    /// not trigger a redundant re-upsert.
    ResolveOnly(FileExtraction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum WaiterKind {
    Index,
    UpsertFilesBulk,
    /// `UpsertFilesBulk` with `resolve_too`: answered with the stats as well.
    UpsertAndResolve,
    RemoveFiles,
    ResolveCalls,
}

/// An ad-hoc daemon-protocol caller blocked on a reply for the drain this
/// waiter was folded into. Not `Clone`: its reply is answered exactly once.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct Waiter {
    pub kind: WaiterKind,
    /// `ResolveCalls` waiters only -- ignored for other kinds.
    pub use_learned: bool,
    pub reply: crate::daemon::coordinator_port::WriteReply,
    /// The specific relative paths this waiter's own request named, so its
    /// reply can report a count scoped to what IT asked for rather than the
    /// whole merged drain (a targeted `Index`/`UpsertFilesBulk`/`RemoveFiles`
    /// request should not be told about unrelated concurrent work that rode
    /// along in the same drain). `None` means the waiter is inherently
    /// whole-project scoped (`Index { paths: None }`) or the count is not
    /// path-attributable (`ResolveCalls`), for which the batch-wide count
    /// is the correct, intended answer.
    pub paths: Option<Vec<String>>,
}

/// The full state popped off an `IndexWorkQueue` by `drain()`, ready for
/// the unified drain execution (Task 2) to run against.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct DrainedQueue {
    pub items: HashMap<String, PendingIndexItem>,
    /// The `items` to write only if their content differs from the graph's:
    /// every ask for them came from a report that the file may have changed.
    pub if_changed: HashSet<String>,
    pub removals: HashSet<String>,
    /// Paths removed via a real filesystem removal event, where the watcher
    /// can no longer tell (the path is already gone from disk) whether it
    /// was a file or a directory -- each needs a directory-prefix scan/removal
    /// in addition to the exact-path removal already covered by `removals`.
    /// A subset of `removals`, not a separate universe of paths.
    pub removal_prefixes: HashSet<String>,
    pub whole_project: bool,
    pub waiters: Vec<Waiter>,
}

/// Shared accumulator for index-shaped work across the daemon watch loop's
/// producers (periodic reindex, watch-triggered batch/removal, and four
/// ad-hoc `WriteRequest` variants). Has no timer of its own -- producers own
/// their own timing (see the design spec's "Debounce ownership" section);
/// this type just merges whatever's been contributed since the last drain.
///
/// Public only so `watch::producer::run_producer` can name it in its
/// signature (and so integration tests can construct one); every method
/// that mutates real index intent stays `pub(crate)` -- outside callers can
/// create a queue and observe emptiness, nothing more.
#[derive(Debug, Default)]
pub struct IndexWorkQueue {
    /// The coalescing rules every path queue shares; the items it keeps per
    /// path are this queue's own.
    paths: PendingPaths<PendingIndexItem>,
    /// See [`DrainedQueue::if_changed`]. May name a path no longer queued.
    if_changed: HashSet<String>,
    waiters: Vec<Waiter>,
}

impl IndexWorkQueue {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `rel_path` as needing fresh extraction from disk. Cancels any
    /// pending removal for the same path (the file apparently exists again)
    /// and supersedes any `Structured`/`ResolveOnly` entry -- freshness
    /// always wins over a possibly-stale pre-parsed extraction, matching
    /// the "reopen fresh rather than trust a cached view" precedent from
    /// `DaemonKuzuBackend`'s read-staleness fix.
    #[allow(dead_code)]
    pub(crate) fn add_raw(&mut self, rel_path: String) {
        self.if_changed.remove(&rel_path);
        self.paths.upsert(rel_path, PendingIndexItem::Raw);
    }

    /// [`add_raw`](Self::add_raw) for a file that something says may have
    /// changed (a watch event): the drain reads it, and writes it only if its
    /// content differs from what the graph holds. An ask already queued to
    /// write it whatever it holds stays one.
    pub(crate) fn add_raw_if_changed(&mut self, rel_path: String) {
        self.note_if_changed(&rel_path);
        self.paths.upsert(rel_path, PendingIndexItem::Raw);
    }

    /// [`add_structured`](Self::add_structured) for a file a client sent
    /// because it had changed: see [`add_raw_if_changed`](Self::add_raw_if_changed).
    pub(crate) fn add_structured_if_changed(&mut self, extraction: FileExtraction) {
        let rel_path = extraction.file.clone();
        self.note_if_changed(&rel_path);
        self.put_structured(extraction);
    }

    fn note_if_changed(&mut self, rel_path: &str) {
        if !self.paths.upserts().contains_key(rel_path) {
            self.if_changed.insert(rel_path.to_string());
        }
    }

    /// Adds a pre-parsed extraction that needs both upsert and resolve
    /// (`UpsertFilesBulk`). A no-op if a `Raw` entry already exists for this
    /// path (that entry will already trigger a fresh extraction, which
    /// supersedes this possibly-stale one). Overwrites any `ResolveOnly`
    /// entry, since `Structured` is the stronger requirement.
    #[allow(dead_code)]
    pub(crate) fn add_structured(&mut self, extraction: FileExtraction) {
        self.if_changed.remove(&extraction.file);
        self.put_structured(extraction);
    }

    fn put_structured(&mut self, extraction: FileExtraction) {
        let rel_path = extraction.file.clone();
        self.paths.cancel_removal(&rel_path);
        if matches!(
            self.paths.upserts().get(&rel_path),
            Some(PendingIndexItem::Raw)
        ) {
            return;
        }
        self.paths
            .upserts_mut()
            .insert(rel_path, PendingIndexItem::Structured(extraction));
    }

    /// Adds a pre-parsed extraction that only needs resolution
    /// (`ResolveCalls`, whose content was already upserted by an earlier,
    /// separate request/drain). A no-op if *any* entry already exists for
    /// this path -- `Raw`/`Structured` will already resolve it as part of
    /// their own upsert; adding `ResolveOnly` on top would be redundant,
    /// never wrong-but-cheaper.
    #[allow(dead_code)]
    pub(crate) fn add_resolve_only(&mut self, extraction: FileExtraction) {
        let rel_path = extraction.file.clone();
        // Skipping the write would skip the resolution asked for here.
        self.if_changed.remove(&rel_path);
        self.paths.cancel_removal(&rel_path);
        self.paths
            .upserts_mut()
            .entry(rel_path)
            .or_insert(PendingIndexItem::ResolveOnly(extraction));
    }

    /// Marks `rel_path` for removal. Always wins over any pending index
    /// intent for the same path -- the file is gone, indexing it makes no
    /// sense regardless of what was queued moments before.
    #[allow(dead_code)]
    pub(crate) fn add_removal(&mut self, rel_path: String) {
        self.paths.remove(rel_path);
    }

    /// Marks `rel_path` for removal exactly like `add_removal`, and
    /// additionally records it as needing a directory-prefix scan/removal.
    /// For a real filesystem removal event, `rel_path` is already gone from
    /// disk by the time this fires, so there is no way to tell whether it
    /// named a file or a directory -- mirrors the pre-`IndexWorkQueue` inline
    /// watch-loop removal handling, which unconditionally ran both
    /// `remove_file` and `remove_files_by_prefix` for every such event.
    /// Not used for protocol-level `RemoveFiles` requests, whose caller
    /// names specific files it already knows are files.
    #[allow(dead_code)]
    pub(crate) fn add_watch_removal(&mut self, rel_path: String) {
        self.paths.remove_tree(rel_path);
    }

    /// The drain step will additionally compute the full changed-file set
    /// (a whole-project scan + hash-diff), same as `CodeIndex::index()`
    /// does today, in addition to whatever's explicitly queued.
    #[allow(dead_code)]
    pub(crate) fn mark_whole_project(&mut self) {
        self.paths.mark_whole();
    }

    /// Registers a reply target for the next drain this queue produces.
    #[allow(dead_code)]
    pub(crate) fn add_waiter(&mut self, waiter: Waiter) {
        self.waiters.push(waiter);
    }

    /// Whether a whole-project pass is queued: the hash-diffing scan that
    /// finds anything a watcher missed.
    pub fn wants_whole_project(&self) -> bool {
        self.paths.wants_whole()
    }

    /// Whether a client is blocked on what is queued.
    pub fn has_waiters(&self) -> bool {
        !self.waiters.is_empty()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.waiters.is_empty()
    }

    /// Whether `rel` is queued to be indexed, for a test measuring how soon
    /// an edit is seen.
    pub fn holds_path(&self, rel: &str) -> bool {
        self.paths.upserts().contains_key(rel)
    }

    /// Returns and clears the full accumulated state in one shot.
    #[allow(dead_code)]
    pub(crate) fn drain(&mut self) -> DrainedQueue {
        let Taken {
            upserts,
            removals,
            removal_prefixes,
            whole,
        } = self.paths.take_in_place();
        DrainedQueue {
            if_changed: std::mem::take(&mut self.if_changed),
            items: upserts,
            removals,
            removal_prefixes,
            whole_project: whole,
            waiters: std::mem::take(&mut self.waiters),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extraction(file: &str) -> FileExtraction {
        FileExtraction {
            file: file.to_string(),
            language: "python".to_string(),
            content_hash: "deadbeef".to_string(),
            symbols: Vec::new(),
            relations: Vec::new(),
            statements: Vec::new(),
        }
    }

    #[test]
    fn add_raw_evicts_an_existing_structured_entry_for_the_same_path() {
        let mut q = IndexWorkQueue::new();
        q.add_structured(extraction("a.py"));
        q.add_raw("a.py".to_string());
        let drained = q.drain();
        assert_eq!(drained.items.get("a.py"), Some(&PendingIndexItem::Raw));
    }

    #[test]
    fn add_structured_after_add_raw_is_a_no_op() {
        let mut q = IndexWorkQueue::new();
        q.add_raw("a.py".to_string());
        q.add_structured(extraction("a.py"));
        let drained = q.drain();
        assert_eq!(
            drained.items.get("a.py"),
            Some(&PendingIndexItem::Raw),
            "Raw must survive a later add_structured for the same path"
        );
    }

    #[test]
    fn an_ask_to_write_a_file_whatever_it_holds_survives_one_that_does_not_insist() {
        let mut q = IndexWorkQueue::new();
        q.add_raw_if_changed("event.py".to_string());
        q.add_structured_if_changed(extraction("sent.py"));
        // Forced, in either order and in either form.
        q.add_raw("first.py".to_string());
        q.add_raw_if_changed("first.py".to_string());
        q.add_raw_if_changed("last.py".to_string());
        q.add_structured(extraction("last.py"));
        // A client that asked for resolution gets it.
        q.add_raw_if_changed("resolve.py".to_string());
        q.add_resolve_only(extraction("resolve.py"));
        let drained = q.drain();
        assert_eq!(drained.items.len(), 5);
        let expected: HashSet<String> = ["event.py", "sent.py"].map(String::from).into();
        assert_eq!(drained.if_changed, expected);
        assert!(q.drain().if_changed.is_empty(), "a drain takes them along");
    }

    #[test]
    fn add_structured_overwrites_an_existing_resolve_only_entry() {
        let mut q = IndexWorkQueue::new();
        q.add_resolve_only(extraction("a.py"));
        q.add_structured(extraction("a.py"));
        let drained = q.drain();
        assert!(matches!(
            drained.items.get("a.py"),
            Some(PendingIndexItem::Structured(_))
        ));
    }

    #[test]
    fn add_resolve_only_is_a_no_op_when_a_raw_entry_already_exists() {
        let mut q = IndexWorkQueue::new();
        q.add_raw("a.py".to_string());
        q.add_resolve_only(extraction("a.py"));
        let drained = q.drain();
        assert_eq!(drained.items.get("a.py"), Some(&PendingIndexItem::Raw));
    }

    #[test]
    fn add_resolve_only_is_a_no_op_when_a_structured_entry_already_exists() {
        let mut q = IndexWorkQueue::new();
        q.add_structured(extraction("a.py"));
        q.add_resolve_only(extraction("a.py"));
        let drained = q.drain();
        assert!(matches!(
            drained.items.get("a.py"),
            Some(PendingIndexItem::Structured(_))
        ));
    }

    #[test]
    fn add_removal_clears_any_pending_index_entry_for_the_same_path() {
        let mut q = IndexWorkQueue::new();
        q.add_raw("a.py".to_string());
        q.add_removal("a.py".to_string());
        let drained = q.drain();
        assert!(!drained.items.contains_key("a.py"));
        assert!(drained.removals.contains("a.py"));
    }

    #[test]
    fn add_raw_cancels_a_pending_removal_for_the_same_path() {
        let mut q = IndexWorkQueue::new();
        q.add_removal("a.py".to_string());
        q.add_raw("a.py".to_string());
        let drained = q.drain();
        assert!(!drained.removals.contains("a.py"));
        assert_eq!(drained.items.get("a.py"), Some(&PendingIndexItem::Raw));
    }

    #[test]
    fn is_empty_and_drain_round_trip() {
        let mut q = IndexWorkQueue::new();
        assert!(q.is_empty());

        q.add_raw("a.py".to_string());
        assert!(!q.is_empty());

        let drained = q.drain();
        assert_eq!(drained.items.len(), 1);
        assert!(q.is_empty(), "drain must clear all accumulated state");
    }

    #[test]
    fn mark_whole_project_is_reflected_in_the_drained_snapshot_and_reset_after() {
        let mut q = IndexWorkQueue::new();
        q.mark_whole_project();
        assert!(!q.is_empty());
        let drained = q.drain();
        assert!(drained.whole_project);
        assert!(q.is_empty(), "whole_project flag must reset after drain");
    }

    #[test]
    fn waiters_accumulate_across_multiple_add_waiter_calls_before_one_drain() {
        let mut q = IndexWorkQueue::new();
        q.add_waiter(Waiter {
            kind: WaiterKind::Index,
            use_learned: false,
            reply: crate::daemon::coordinator_port::WriteReply::internal(),
            paths: None,
        });
        q.add_waiter(Waiter {
            kind: WaiterKind::ResolveCalls,
            use_learned: true,
            reply: crate::daemon::coordinator_port::WriteReply::internal(),
            paths: None,
        });
        let drained = q.drain();
        assert_eq!(drained.waiters.len(), 2);
    }

    #[test]
    fn add_watch_removal_marks_both_the_exact_path_and_its_directory_prefix() {
        let mut q = IndexWorkQueue::new();
        q.add_watch_removal("sub".to_string());
        let drained = q.drain();
        assert!(
            drained.removals.contains("sub"),
            "a watch removal must still remove the exact path, same as add_removal"
        );
        assert!(
            drained.removal_prefixes.contains("sub"),
            "a watch removal must additionally be scanned as a possible directory prefix"
        );
    }

    /// What the coalescing contract needs from a queue, so one set of
    /// assertions runs against every instance of it.
    trait Coalescing {
        fn upsert(&mut self, rel: &str);
        fn remove(&mut self, rel: &str);
        fn remove_tree(&mut self, rel: &str);
        fn whole(&mut self);
        /// (pending upserts sorted, removals sorted, whole-project asked)
        fn state(&mut self) -> (Vec<String>, Vec<String>, bool);
    }

    impl Coalescing for PendingPaths<()> {
        fn upsert(&mut self, rel: &str) {
            PendingPaths::upsert(self, rel.to_string(), ());
        }
        fn remove(&mut self, rel: &str) {
            PendingPaths::remove(self, rel.to_string());
        }
        fn remove_tree(&mut self, rel: &str) {
            PendingPaths::remove_tree(self, rel.to_string());
        }
        fn whole(&mut self) {
            self.mark_whole();
        }
        fn state(&mut self) -> (Vec<String>, Vec<String>, bool) {
            let taken = self.take_in_place();
            sorted(taken.upserts.into_keys(), taken.removals, taken.whole)
        }
    }

    impl Coalescing for IndexWorkQueue {
        fn upsert(&mut self, rel: &str) {
            self.add_raw(rel.to_string());
        }
        fn remove(&mut self, rel: &str) {
            self.add_removal(rel.to_string());
        }
        fn remove_tree(&mut self, rel: &str) {
            self.add_watch_removal(rel.to_string());
        }
        fn whole(&mut self) {
            self.mark_whole_project();
        }
        fn state(&mut self) -> (Vec<String>, Vec<String>, bool) {
            let drained = self.drain();
            sorted(
                drained.items.into_keys(),
                drained.removals,
                drained.whole_project,
            )
        }
    }

    fn sorted(
        upserts: impl Iterator<Item = String>,
        removals: HashSet<String>,
        whole: bool,
    ) -> (Vec<String>, Vec<String>, bool) {
        let mut upserts: Vec<String> = upserts.collect();
        let mut removals: Vec<String> = removals.into_iter().collect();
        upserts.sort();
        removals.sort();
        (upserts, removals, whole)
    }

    /// The rules a path queue must keep, whichever store it feeds.
    fn the_coalescing_contract(mut q: impl Coalescing) {
        // A removal wins over a pending upsert, and an upsert after a removal
        // cancels it.
        q.upsert("a.md");
        q.remove("a.md");
        q.remove("b.md");
        q.upsert("b.md");
        assert_eq!(
            q.state(),
            (vec!["b.md".to_string()], vec!["a.md".to_string()], false)
        );

        // A removed tree takes the pending upserts below `dir/`, not the
        // siblings that share its prefix.
        for p in ["dir/a.md", "dir/deep/b.md", "dir2/c.md", "dir.md"] {
            q.upsert(p);
        }
        q.remove_tree("dir");
        let (upserts, removals, whole) = q.state();
        assert_eq!(upserts, ["dir.md", "dir2/c.md"]);
        assert_eq!(removals, ["dir"]);
        assert!(!whole);

        // A whole-project ask survives later asks and is cleared by taking.
        q.whole();
        q.upsert("late.md");
        let (upserts, _, whole) = q.state();
        assert!(whole);
        assert_eq!(upserts, ["late.md"]);
        assert_eq!(q.state(), (vec![], vec![], false));
    }

    #[test]
    fn the_pending_set_keeps_the_coalescing_contract() {
        the_coalescing_contract(PendingPaths::<()>::new());
    }

    #[test]
    fn the_code_queue_keeps_the_coalescing_contract() {
        the_coalescing_contract(IndexWorkQueue::new());
    }
}
