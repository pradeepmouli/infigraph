//! Whether this daemon may start a heavy background job now.
//!
//! Every process keeps its heavy work to a few threads (`crate::pools`), but
//! each project's daemon starts its own work when its own files change, so a
//! machine with ten checkouts of one repository ran ten times those few
//! threads. [`SlotPool::background_jobs`] bounds how many such jobs run at
//! once across every project; this is the daemon's side of it for the work
//! that takes seconds: an index drain, the embeddings update that follows it,
//! a SCIP import. (A full reindex, which takes minutes, asks through
//! [`super::reindex_gate`], and a SCIP indexer where it is started.)
//!
//! As with the reindex cap, waiting holds nothing: what was waiting stays
//! where it was and is asked about again on the next tick. A wait is bounded
//! by [`MAX_JOB_WAIT`], after which the job starts without a slot, because an
//! index that stays behind the files is worse than a busy machine. Work that a
//! client is waiting for never waits here; it takes a slot when one is free,
//! so that it counts.

use std::path::Path;
use std::time::{Duration, Instant};

use super::reindex_gate::Admission;
use crate::degraded::{self, DegradedMode};
use crate::slots::SlotPool;

/// The longest a job waits for a slot before starting without one.
pub(crate) const MAX_JOB_WAIT: Duration = Duration::from_secs(60);

/// How long a job waits before the wait is reported. Slots change hands every
/// few seconds, and a notice on every answer about each such moment would say
/// nothing.
const REPORT_AFTER: Duration = Duration::from_secs(5);

/// The jobs a daemon asks about. Each waits on its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Job {
    Drain,
    Embeddings,
    ScipImport,
}

const JOBS: usize = 3;

/// One daemon's view of the machine's background-job cap.
pub(crate) struct JobGate {
    /// `None`: no cap applies to this process.
    pool: Option<SlotPool>,
    /// When each job now waiting first found no slot free, by `Job`.
    waiting_since: [Option<Instant>; JOBS],
    reported: bool,
    warned_unavailable: bool,
}

impl JobGate {
    /// The machine's cap. Unit tests are not capped by the developer's own
    /// daemons; one that is about the cap builds its own with [`with`].
    ///
    /// [`with`]: JobGate::with
    pub(crate) fn machine() -> Self {
        Self::with(if cfg!(test) {
            None
        } else {
            SlotPool::background_jobs()
        })
    }

    pub(crate) fn with(pool: Option<SlotPool>) -> Self {
        Self {
            pool,
            waiting_since: [None; JOBS],
            reported: false,
            warned_unavailable: false,
        }
    }

    /// May `job` of `root` start at `now`? `awaited` says a client is blocked
    /// on it, so it does not wait.
    pub(crate) fn admit(
        &mut self,
        root: &Path,
        job: Job,
        awaited: bool,
        now: Instant,
    ) -> Admission {
        let Some(pool) = &self.pool else {
            return Admission::Go(None);
        };
        match pool.try_claim_short() {
            Ok(Some(slot)) => {
                self.stopped_waiting(root, job);
                Admission::Go(Some(slot))
            }
            Ok(None) if awaited => {
                self.stopped_waiting(root, job);
                Admission::Go(None)
            }
            Ok(None) => {
                let since = *self.waiting_since[job as usize].get_or_insert(now);
                let waited = now.saturating_duration_since(since);
                if waited >= MAX_JOB_WAIT {
                    eprintln!(
                        "[daemon] no background-job slot freed in {}s; starting without one",
                        MAX_JOB_WAIT.as_secs()
                    );
                    self.stopped_waiting(root, job);
                    return Admission::Go(None);
                }
                if waited >= REPORT_AFTER && !std::mem::replace(&mut self.reported, true) {
                    degraded::live::set(
                        root,
                        DegradedMode::JobWaitingForSlot { limit: pool.max() },
                    );
                }
                Admission::Wait
            }
            // Fail open: a cap that cannot be read must not stop indexing.
            Err(e) => {
                if !std::mem::replace(&mut self.warned_unavailable, true) {
                    eprintln!(
                        "[daemon] background-job slots unavailable ({e:#}); running uncapped"
                    );
                }
                self.stopped_waiting(root, job);
                Admission::Go(None)
            }
        }
    }

    /// `job` is not waiting any more: it started, or there is nothing left
    /// for it to do. The next one gets a full wait of its own.
    pub(crate) fn stopped_waiting(&mut self, root: &Path, job: Job) {
        self.waiting_since[job as usize] = None;
        if self.reported && !self.is_waiting() {
            self.reported = false;
            degraded::live::clear(root, degraded::JOB_WAITING_FOR_SLOT);
        }
    }

    /// Whether any job is waiting: work this daemon still owes, so it does
    /// not leave as idle.
    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting_since.iter().any(Option::is_some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(root: &Path) -> bool {
        degraded::live::for_root(root)
            .iter()
            .any(|n| n.key == degraded::JOB_WAITING_FOR_SLOT)
    }

    fn pool(dir: &Path, max: usize) -> SlotPool {
        SlotPool::new(dir.join("slots"), max)
    }

    /// The point of the cap: ten daemons whose files all changed at once run
    /// no more jobs than the machine allows, and every one of them runs.
    #[test]
    fn ten_daemons_never_run_more_jobs_than_the_machine_allows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut daemons: Vec<JobGate> = (0..10)
            .map(|_| JobGate::with(Some(pool(tmp.path(), 3))))
            .collect();
        let t0 = Instant::now();
        let mut running: Vec<(u64, crate::slots::Slot)> = Vec::new();
        let mut started = [false; 10];
        let mut most = 0;
        // Each job runs for four seconds; every daemon asks once a second.
        for second in 0..30 {
            running.retain(|(ends, _)| *ends > second);
            for (i, gate) in daemons.iter_mut().enumerate() {
                if started[i] {
                    continue;
                }
                match gate.admit(
                    tmp.path(),
                    Job::Drain,
                    false,
                    t0 + Duration::from_secs(second),
                ) {
                    Admission::Go(slot) => {
                        started[i] = true;
                        running.push((second + 4, slot.expect("started without a slot")));
                    }
                    Admission::Wait => {}
                }
            }
            most = most.max(running.len());
        }
        assert_eq!(most, 3);
        assert!(started.iter().all(|s| *s), "a daemon never got its turn");
    }

    #[test]
    fn work_a_client_waits_for_starts_with_every_slot_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = pool(tmp.path(), 1);
        let mut gate = JobGate::with(Some(pool.clone()));
        let now = Instant::now();
        let busy = pool.try_claim().unwrap().unwrap();
        assert!(matches!(
            gate.admit(tmp.path(), Job::Drain, true, now),
            Admission::Go(None)
        ));
        // With one free it counts like any other.
        drop(busy);
        assert!(matches!(
            gate.admit(tmp.path(), Job::Drain, true, now),
            Admission::Go(Some(_))
        ));
    }

    #[test]
    fn a_wait_ends_at_the_limit_and_the_next_one_starts_over() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = pool(tmp.path(), 1);
        let _wedged = pool.try_claim().unwrap().unwrap();
        let mut gate = JobGate::with(Some(pool));
        let t0 = Instant::now();
        let mut ask = |at: Duration| gate.admit(tmp.path(), Job::Drain, false, t0 + at);

        assert!(matches!(ask(Duration::ZERO), Admission::Wait));
        assert!(matches!(
            ask(MAX_JOB_WAIT - Duration::from_secs(1)),
            Admission::Wait
        ));
        assert!(matches!(ask(MAX_JOB_WAIT), Admission::Go(None)));
        assert!(matches!(
            ask(MAX_JOB_WAIT + Duration::from_secs(1)),
            Admission::Wait
        ));
    }

    #[test]
    fn only_a_wait_worth_mentioning_is_reported_and_only_while_it_lasts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pool = pool(root, 1);
        let busy = pool.try_claim().unwrap().unwrap();
        let mut gate = JobGate::with(Some(pool));
        let t0 = Instant::now();

        assert!(matches!(
            gate.admit(root, Job::Drain, false, t0),
            Admission::Wait
        ));
        assert!(!reported(root), "a moment's wait was reported");
        assert!(gate.is_waiting());
        assert!(matches!(
            gate.admit(root, Job::Drain, false, t0 + REPORT_AFTER),
            Admission::Wait
        ));
        assert!(reported(root));

        // Another job starts to wait and the first has nothing left to do:
        // still waiting, still reported.
        assert!(matches!(
            gate.admit(root, Job::Embeddings, false, t0 + REPORT_AFTER),
            Admission::Wait
        ));
        gate.stopped_waiting(root, Job::Drain);
        assert!(reported(root));

        drop(busy);
        assert!(matches!(
            gate.admit(root, Job::Embeddings, false, t0 + REPORT_AFTER),
            Admission::Go(Some(_))
        ));
        assert!(!gate.is_waiting());
        assert!(!reported(root), "still reported after it started");
    }

    #[test]
    fn a_pool_that_cannot_be_used_does_not_stop_the_work() {
        let tmp = tempfile::tempdir().unwrap();
        // The pool's directory is a file: every claim fails.
        std::fs::write(tmp.path().join("slots"), b"").unwrap();
        let mut gate = JobGate::with(Some(pool(tmp.path(), 1)));
        assert!(matches!(
            gate.admit(tmp.path(), Job::Drain, false, Instant::now()),
            Admission::Go(None)
        ));
        assert!(!gate.is_waiting());
    }
}
