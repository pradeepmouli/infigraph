//! Handing freed heap back to the operating system.
//!
//! An allocator keeps the pages a program frees for the next allocation. A
//! daemon's drain allocates a table of every symbol in the graph, frees it and
//! then sits idle, so those pages are kept for nothing: measured on a
//! 547,200-symbol graph (Linux, glibc), a daemon that had indexed one edited
//! file held 1,218 MB, and 751 MB after one `malloc_trim`. With a daemon per
//! worktree that adds up.

/// Asks the allocator to return the free pages it holds. Call when a burst of
/// heavy work has ended and its results are dropped; what is still in use (the
/// graph's buffer pool, open caches) is untouched. A no-op where the allocator
/// has no such call.
pub fn release_freed() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` takes no pointer and is thread-safe.
        unsafe { libc::malloc_trim(0) };
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means every zone and a goal of 0 as much as
        // possible (malloc/malloc.h); no pointer of ours is involved.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}

/// How long a daemon must have been asked for nothing before it releases. A
/// trim took 0.7 s for 900 MB of small blocks here, and the next drain or read
/// allocates the pages again, so a burst of edits must not pay for one each.
const QUIET_SECS: u64 = 5;

/// Decides when a daemon calls [`release_freed`]: once after each burst of
/// work, its own (drains, embeddings, a rebuild) or its clients' (a read of a
/// large graph leaves as much freed heap behind as a drain does).
#[derive(Debug, Default)]
pub struct QuietRelease {
    /// When the daemon last finished heavy work of its own, unix seconds.
    worked_at: u64,
    /// The stamp the last release came after.
    released_after: Option<u64>,
}

impl QuietRelease {
    /// The daemon finished a piece of heavy work.
    pub fn worked(&mut self, now: u64) {
        self.worked_at = now;
    }

    /// Whether to release now. `last_request` is when a client last asked for
    /// anything (unix seconds) and `busy` whether anything runs. Answers `true`
    /// once per burst.
    pub fn due(&mut self, last_request: u64, busy: bool, now: u64) -> bool {
        let last = self.worked_at.max(last_request);
        if busy || self.released_after == Some(last) || now.saturating_sub(last) < QUIET_SECS {
            return false;
        }
        self.released_after = Some(last);
        true
    }
}

#[cfg(test)]
mod quiet_tests {
    use super::QuietRelease;

    #[test]
    fn a_burst_of_requests_is_followed_by_one_release() {
        let mut quiet = QuietRelease::default();
        assert!(!quiet.due(100, false, 104), "still within the quiet time");
        assert!(!quiet.due(100, true, 110), "a read is still running");
        assert!(quiet.due(100, false, 110));
        assert!(!quiet.due(100, false, 500), "nothing was asked since");
        assert!(!quiet.due(501, false, 502));
        assert!(quiet.due(501, false, 506), "a new burst ended");
    }

    /// A watcher's drains are no client's request: without `worked` a daemon
    /// nobody queries would never give anything back.
    #[test]
    fn the_daemons_own_work_counts_as_a_burst() {
        let mut quiet = QuietRelease::default();
        assert!(quiet.due(100, false, 200));
        quiet.worked(300);
        assert!(!quiet.due(100, false, 303));
        quiet.worked(304);
        assert!(!quiet.due(100, false, 308), "another edit came in between");
        assert!(quiet.due(100, false, 309));
        assert!(!quiet.due(100, false, 400));
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    fn rss_mb() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            / 1024
    }

    /// Many small strings freed below one that lives on: glibc's own trim only
    /// gives back the top of the heap, so without the call they stay.
    #[test]
    fn freed_small_allocations_leave_the_process() {
        let mut strings: Vec<String> = (0..3_000_000).map(|i| format!("{i:>64}")).collect();
        let kept = strings.pop();
        let full = rss_mb();
        drop(strings);
        super::release_freed();
        let after = rss_mb();
        assert!(
            full.saturating_sub(after) > 150,
            "resident {full} MB before, {after} MB after ({kept:?} is still live)"
        );
    }
}
