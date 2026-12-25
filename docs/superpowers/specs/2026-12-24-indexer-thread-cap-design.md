# SCIP indexers keep to the thread budget

**Status: draft, for review.**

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

- **`--num-threads` only after asking.** rust-analyzer got it for `scip` in March 2026, and one without it stops at an unknown flag. Its help is one text for every command and others have the flag, so only the `scip` part counts. One without the flag primes on a single thread anyway. It is asked in the project's folder, because rustup picks the toolchain by folder, and for at most 10 s; no answer means no flag. The question costs one extra start of the binary per run.
- **A lower limit already in the environment stands** (not for `JAVA_TOOL_OPTIONS`, where ours is appended).
- **The 10 minute limit is unchanged.** Only parts of rust-analyzer and scip-tsrs are parallel, so the cap costs little on a repeat run. What it slows is a first run, which builds every build script and proc macro into a cold `.infigraph/ra-target`.

## Measured (Linux, 4 cores, so a cap of 2; indexers started as infigraph starts them)

rust-analyzer 0.3.3162 on infigraph itself (570 documents):

| run | | time | CPU time | threads running, mean |
|---|---|---:|---:|---:|
| first, cold target | no cap | 204 s | 626 s | 3.4 |
| | cap | 296 s | 556 s | 1.9 |
| repeat | no cap | 49 s, 39 s | 81 s, 58 s | 1.8, 1.6 |
| | cap | 40 s, 47 s | 52 s, 60 s | 1.3, 1.3 |

scip-tsrs 0.2.2 on pyright's sources (466 files), three runs each: 1.0 to 1.1 s without the cap, 1.0 to 1.3 s with it. It averages about one busy thread either way.

Every run of one indexer gave the same documents. (rust-analyzer writes them in a different order each time, capped or not.) `--num-threads` and `CARGO_BUILD_JOBS` do not cover the proc-macro server or rustc's own helper threads, so a capped run was still seen with up to 6 threads running for a moment.

A real `infigraph scip-enrich` gave both indexers the cap; a plain `infigraph index`, which someone waits for, gave none.

## Not done

- macOS, a machine with more cores, and sittir: its first run has other dependencies, and its times against the 10 minutes are not known.
- The other five indexers were not run; their switches come from their source or runtime.
- A release build and the default features.
- A Kotlin compile daemon that scip-java's Gradle leaves behind would keep the lower processor count for whoever reuses it.
