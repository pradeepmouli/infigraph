//! Lets the embeddings updates that drains ask for settle into one.
//!
//! An update has a cost that does not depend on how little changed (it reads
//! the vector file, every symbol's id and the clone-bodies sidecar), and it
//! ran after every drain: a build or an agent editing in bursts makes a drain
//! every few seconds, so a large project paid it back to back. The files each
//! drain wrote are collected here instead, and one update runs once drains
//! have been quiet for a while, or once the oldest has waited long enough
//! that a project which is never quiet still gets its vectors.
//!
//! Until then a changed symbol is found by its name and text as before (search
//! reads those from the graph, and embeds a symbol that has no vector at query
//! time); only the vector of an edited one is the previous text's.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::daemon_protocol::WriteRequest;

/// When a collected update is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settle {
    /// How long since the last drain. Zero runs an update after every drain.
    pub quiet: Duration,
    /// How long since the first drain that is still waiting.
    pub at_most: Duration,
}

impl Settle {
    /// `[embed] settle_secs` and `[embed] settle_max_secs`.
    pub fn from_settings() -> Self {
        let settings = crate::embed::embed_settings();
        Settle {
            quiet: Duration::from_secs(settings.settle_secs),
            at_most: Duration::from_secs(settings.settle_max_secs),
        }
    }
}

/// The files drains have written or removed since the last embeddings update.
#[derive(Debug, Default)]
pub(crate) struct PendingEmbeddings {
    files: BTreeSet<String>,
    /// When the first and the last of them arrived.
    since: Option<(Instant, Instant)>,
}

impl PendingEmbeddings {
    /// A drain at `now` wrote or removed `files`. A drain that touched none
    /// leaves the clock alone.
    pub fn add(&mut self, files: impl IntoIterator<Item = String>, now: Instant) {
        let mut files = files.into_iter().peekable();
        if files.peek().is_none() {
            return;
        }
        self.files.extend(files);
        let first = self.since.map_or(now, |(first, _)| first);
        self.since = Some((first, now));
    }

    pub fn is_empty(&self) -> bool {
        self.since.is_none()
    }

    pub fn due(&self, settle: Settle, now: Instant) -> bool {
        self.since.is_some_and(|(first, last)| {
            now.saturating_duration_since(last) >= settle.quiet
                || now.saturating_duration_since(first) >= settle.at_most
        })
    }

    /// Everything collected, leaving nothing pending.
    pub fn take(&mut self) -> Vec<String> {
        self.since = None;
        std::mem::take(&mut self.files).into_iter().collect()
    }

    /// Something else is about to bring every symbol up to date.
    pub fn clear(&mut self) {
        self.take();
    }

    /// A client's `UpdateEmbeddings` with what is pending added to it.
    ///
    /// The client's update records the graph's current generation as the one
    /// the vectors reflect, which would be untrue of a file still waiting
    /// here. An empty change list already means every symbol, so it stays
    /// empty. Any other request is returned as it came. Nothing is forgotten
    /// until the request was served (the caller then clears): one that has to
    /// wait can still be dropped with its client.
    pub fn folded_into(&self, request: WriteRequest) -> WriteRequest {
        let WriteRequest::UpdateEmbeddings { mut changed } = request else {
            return request;
        };
        if !changed.is_empty() {
            let new: Vec<String> = self
                .files
                .iter()
                .filter(|f| !changed.contains(f))
                .cloned()
                .collect();
            changed.extend(new);
        }
        WriteRequest::UpdateEmbeddings { changed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLE: Settle = Settle {
        quiet: Duration::from_secs(30),
        at_most: Duration::from_secs(120),
    };

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn twenty_saves_in_a_burst_are_one_update() {
        let start = Instant::now();
        let mut pending = PendingEmbeddings::default();
        let mut updates = Vec::new();
        // A save every second for twenty seconds, then two quiet minutes, with
        // the loop looking once a second.
        for second in 0..140 {
            let now = start + secs(second);
            if second < 20 {
                pending.add(files(&[&format!("f{}.rs", second % 3)]), now);
            }
            if pending.due(SETTLE, now) {
                updates.push((second, pending.take()));
            }
        }
        assert_eq!(updates, [(49, files(&["f0.rs", "f1.rs", "f2.rs"]))]);
    }

    #[test]
    fn a_project_that_is_never_quiet_still_gets_its_update() {
        let start = Instant::now();
        let mut pending = PendingEmbeddings::default();
        let mut at = Vec::new();
        for second in 0..=300 {
            let now = start + secs(second);
            pending.add(files(&["busy.rs"]), now);
            if pending.due(SETTLE, now) {
                pending.clear();
                at.push(second);
            }
        }
        assert_eq!(at, [120, 241], "each counts from its own first save");
    }

    #[test]
    fn a_settle_of_zero_updates_after_every_drain() {
        let now = Instant::now();
        let immediate = Settle {
            quiet: Duration::ZERO,
            at_most: secs(120),
        };
        let mut pending = PendingEmbeddings::default();
        assert!(!pending.due(immediate, now), "nothing is pending");
        pending.add(files(&["a.rs"]), now);
        assert!(pending.due(immediate, now));
    }

    #[test]
    fn a_drain_that_touched_nothing_neither_starts_nor_extends_the_wait() {
        let start = Instant::now();
        let mut pending = PendingEmbeddings::default();
        pending.add(files(&[]), start);
        assert!(pending.is_empty());
        pending.add(files(&["a.rs"]), start);
        pending.add(files(&[]), start + secs(29));
        assert!(pending.due(SETTLE, start + secs(30)));
    }

    #[test]
    fn a_clients_update_takes_the_waiting_files_with_it() {
        let mut pending = PendingEmbeddings::default();
        pending.add(files(&["a.rs", "b.rs"]), Instant::now());
        let request = pending.folded_into(WriteRequest::UpdateEmbeddings {
            changed: files(&["b.rs", "c.rs"]),
        });
        assert_eq!(
            request,
            WriteRequest::UpdateEmbeddings {
                changed: files(&["b.rs", "c.rs", "a.rs"])
            }
        );
        assert!(!pending.is_empty(), "kept until the request is served");
    }

    #[test]
    fn a_clients_full_reconcile_stays_one() {
        let mut pending = PendingEmbeddings::default();
        pending.add(files(&["a.rs"]), Instant::now());
        let request = pending.folded_into(WriteRequest::UpdateEmbeddings { changed: vec![] });
        assert_eq!(request, WriteRequest::UpdateEmbeddings { changed: vec![] });
    }

    #[test]
    fn another_request_leaves_the_waiting_files_alone() {
        let mut pending = PendingEmbeddings::default();
        pending.add(files(&["a.rs"]), Instant::now());
        let request = pending.folded_into(WriteRequest::FullReindex);
        assert_eq!(request, WriteRequest::FullReindex);
        assert!(!pending.is_empty());
    }
}
