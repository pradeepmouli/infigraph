# One limit on all background work

**Status: draft, for review.** The decisions below were made while drafting and nobody has ruled on them yet.

## Problem

Each infigraph process keeps its heavy work to a few threads (`pools`: `clamp(cores/4, 2, 4)` for a daemon or an MCP server). Nothing limits how many of those processes are busy at once. One project per worktree means one daemon per worktree, so a branch switch, a build or several agents editing at the same time start an index drain in each. Ten daemons on a 14-core machine may run 30 threads, plus the SCIP indexers, which size themselves to the machine.

Two slot pools already limit one kind of work each (two SCIP indexers, two full reindexes). Everything a daemon does after an ordinary edit is outside both.

Reading the code turned up a second gap. The MCP `index_project` tool starts `infigraph index` as a child, and that command parses in its own process, also under the daemon backend. It counts as a command a person waits on, so it takes every core.

## Design

A third `SlotPool`, `background_jobs()`: `[index] max_background_jobs`, default 3, 0 = no cap, user layer only. A heavy background job runs only while it holds one of its slots, whatever project it is for.

| job | takes | waits at most |
|---|---|---|
| index drain | any slot | 60 s; 20 s in any minute, all together, for those a client waits for |
| embeddings update after drains or SCIP imports | any slot | 60 s |
| SCIP import | any slot | 60 s |
| full reindex (beside its own pool's slot) | any but the last | 10 min, as before |
| background SCIP indexer (beside its own pool's slot) | any but the last | 10 min |

With each job at the per-process budget that is about 9 threads on a 14-core machine, however many worktrees there are.

`index_project`'s child is marked (`pools::start_for_client`) and takes half of the cores. A detached `scip-enrich` now takes the background share, like the daemon.

## Decisions

- **Count jobs, not threads.** Rayon's global pool and lbug's workers are sized once per process, so a job cannot take "whatever threads are left". Jobs of a known size through the pool that already exists get the same bound with no new mechanism.
- **Long work never takes the last slot.** Three rebuilds at once would otherwise hold every other project's edits back for minutes. With a cap of 1 there is none to spare and long work may take it.
- **A wait is bounded.** After it the job runs without a slot. A wedged holder must not stop indexing, and an index that stays behind the files is worse than a busy machine. So the cap is firm for as long as jobs are shorter than the wait, and gives way after that.
- **A client waits too, but less.** The first draft let any drain with a waiting client through. Those are the largest drains: `infigraph index` parses in its own process and sends the daemon the whole batch, then asks it to resolve the calls. The maintainer's sittir log of Dec 23 has two such drains, of 60 s and 18 s, and that draft would have let both start whatever else was running. They now wait, up to 20 s in any minute for all of a client's drains together: one index is several (each file it removes is one), and `index_project` allows 180 s for all of it.
- **Waiting holds nothing.** Edits stay queued and collect, so what waited is one drain. Reads are served. A wait over 5 s shows as `job-waiting-for-slot` in `doctor` and tool footers, and a waiting daemon does not leave as idle.
- **Half the cores for `index_project`, not the background share.** Its client gives up after 180 s (`INDEX_SUBPROCESS_TIMEOUT`). On 3 of 14 cores a first index that fits today might not.

## Also changed

The `drain phases` log line now says how many files a client sent. Without that, the two sittir drains read "scanned 0 file(s), extracted 0 file(s)", as if a minute went into nothing.

Noticed, not changed: such a drain resolves the calls of everything it writes, and the client then asks for the same files to be resolved again. In that log the second pass took 17.6 s.

## Not covered

- **An indexer's own threads.** It counts as one job, but rust-analyzer and the others still start as many threads as they like. Each would need its own switch, and a slower indexer can run into its 10 minute limit. Not measured.
- **Memory.** The limit does not lower it. In the same kind of trial (4 projects of 900 files, `infigraph index` in all at once), all daemons together peaked at about 1.8 GB with a cap of 3 and 1.9 GB with a cap of 1, and still held that or more 20 s after the work ended. Each daemon keeps what its largest drain made it allocate, so running drains one after another only changes when the total is reached. Lowering the soft memory ceiling to where it fired (`[watchdog] rss_soft_pct = 2`) did not bring it down either. That needs its own fix.
- Reads and searches, a client's own `UpdateEmbeddings`, document indexing, and what a stopping daemon flushes.
- A drain takes its slot before it waits (up to 30 s) for the project's `index.lock`, as a full reindex does.
- Any process still running an older build does not take part.

## Measurements

Linux, 4 cores, dev build, synthetic: 8 projects of 400 Python files, one real daemon each, every file of every project rewritten at once. Two runs each; `max_background_jobs = 0` is today's behaviour.

| | no cap | cap of 3 |
|---|---:|---:|
| threads running at once, mean | 9.6 to 10.7 | 3.7 |
| threads running at once, highest seen | 18 | 8 |
| time until all 8 were indexed | 9 to 10 s | 15 s |
| jobs that ran out of patience and started without a slot | 0 | 0 |

With the drains a client sends (5 projects of 400 files, `infigraph index` in all at once), the daemons busy at once averaged 4.1 to 4.3 without a cap, 4.1 with the first draft's exemption, and 2.6 to 2.7 without it. All five finished in 34 to 38 s each time.

The work is spread out, not reduced: total CPU time was 33 to 35 s without the cap and 39 s with it. Not measured on macOS, on a real project, or with an indexer or an embeddings model running.

## Tests

`slots.rs`, `daemon/job_gate.rs` and `daemon/reindex_gate.rs` hold the unit tests, among them ten simulated daemons that all want to start at once. `crates/infigraph-cli/tests/job_slots.rs` runs a real daemon with a cap of one and its slot held: an edit waits, says so, and lands when the slot is freed, and a client's `index` is held for less and completes meanwhile.
