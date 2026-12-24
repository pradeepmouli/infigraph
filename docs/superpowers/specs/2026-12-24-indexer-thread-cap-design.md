# SCIP indexers keep to the thread budget

**Status: draft. The wiring has never been compiled with the rest of the workspace, and no real indexer has run with it.**

## Problem

`[index] max_background_jobs` counts a SCIP indexer as one job, but the indexer sizes itself to the machine. infigraph's own thread budget (`pools::max_threads`) does not reach another program.

## Design

`indexer_threads::limit` tells each indexer this process's budget, in `indexer_command`, the one place an indexer is built. No new setting: a background run takes `clamp(cores/4, 2, 4)` (3 of 14 cores), one started for a waiting MCP client half, one a person waits on is not limited, and `[index] max_threads` overrides them all.

| indexer | switch | read in |
|---|---|---|
| rust-analyzer | `CARGO_BUILD_JOBS`; `--num-threads` when its help lists it for `scip` | its source, master |
| scip-tsrs | `RAYON_NUM_THREADS` | tsrs_compiler 0.24.0, which the pinned v0.2.2 uses |
| scip-go | `GOMAXPROCS` | Go runtime setting; no switch of its own in its source |
| scip-java | `-XX:ActiveProcessorCount` in `JAVA_TOOL_OPTIONS` | JVM option; it runs Gradle with `--no-daemon` |
| scip-dotnet | `DOTNET_PROCESSOR_COUNT` (decimal) | the .NET runtime's source |
| scip-clang | `--jobs` | its source |
| scip-ruby | `--max-threads` | its source |

scip-python, scip-dart and scip-php get nothing. scip-python's indexing code starts no workers; the other two were not looked into.

## Decisions

- **`--num-threads` only after asking.** rust-analyzer got it for `scip` in March 2026, and one without it stops at an unknown flag. Its help is one text for every command and others have the flag, so only the `scip` part counts. One without the flag primes on a single thread anyway. The question costs one extra start of the binary per run.
- **A lower limit already in the environment stands** (not for `JAVA_TOOL_OPTIONS`, where ours is appended).
- **The 10 minute limit is unchanged.** Only parts of the two indexers sittir needs are parallel. rust-analyzer: `cargo check` and priming its caches (its authors measured about 39 s on one thread against 35 s on all, on their own repository); the walk over the files is one thread. scip-tsrs: loading and binding; the walk uses one checker. The risk is a first run, with a cold `.infigraph/ra-target`, in a workspace with many dependencies.

## Measured (Linux, 4 cores)

- `indexer_threads.rs` compiled on its own: 7 tests pass, 5 of them seen failing first.
- `cargo check` on 24 made-up crates, cold: up to 4 rustc at once in 23.5 to 25.6 s by default (2 runs), up to 2 in 43.2 s with `CARGO_BUILD_JOBS=2` (1 run). So the check itself slows about in proportion.
- `GOMAXPROCS=2` and `ActiveProcessorCount=2` are seen by a Go and a Java program.

## Not done

- Building the workspace, clippy, and the existing suites with the wiring in.
- A test through `indexer_command` that a configured budget reaches the indexer.
- rust-analyzer and scip-tsrs for real: threads and time, capped against not, cold and warm, and the same `.scip` content from both.
- macOS, and sittir's own times against the 10 minutes.
- A Kotlin compile daemon that scip-java's Gradle leaves behind would keep the lower processor count for whoever reuses it.
