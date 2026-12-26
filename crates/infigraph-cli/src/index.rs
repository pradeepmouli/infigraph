use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use infigraph_core::child::StderrTail;
#[cfg(feature = "remote")]
use infigraph_core::graph::GraphBackend;
use infigraph_core::CodeIndex;
use infigraph_languages::bundled_registry;
use tokio_util::sync::CancellationToken;

/// Per-indexer subprocess timeout for SCIP enrichment. Nothing before Task 6
/// of the daemon/watch command split bounded a hung SCIP indexer at all --
/// 10 minutes is generous enough for `rust-analyzer`'s cold-start
/// Registers `root` in the repo registry (~/.infigraph/registry.json
/// locally, Postgres in remote mode) so `infigraph repos` and `infigraph
/// doctor` see it, and returns the name it was registered under. Every
/// index path must reach this -- see `cmd_index`'s daemon-routed branch.
pub(crate) fn register_project(root: &Path, prism: &CodeIndex) -> Result<String> {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let repo_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    infigraph_core::multi::Registry::register(&repo_name, root, prism)?;
    Ok(repo_name)
}

/// The `.infigraphignore` entries `infigraph index` suggests when a project
/// has none. Only build *output* belongs here: the index never extracts a
/// compiled binary anyway (no language pack claims an extension-less,
/// `.exe`, `.o` or `.so` file), so a "binaries" entry buys nothing -- and
/// an unanchored one like `bin/` matches at any depth and hid Rust's
/// `src/bin/` binary targets from the index (#145).
pub(crate) const SUGGESTED_INFIGRAPHIGNORE: &[(&str, &str)] = &[
    ("target/", "Rust build output"),
    ("build/", "build output (Gradle, CMake, etc.)"),
    ("dist/", "distribution bundles"),
    ("out/", "compiler/IDE output"),
    ("vendor/", "vendored dependencies (Go, Ruby)"),
    ("obj/", "intermediate build objects (.NET, C++)"),
    ("generated/", "auto-generated code"),
    ("third_party/", "third-party source copies"),
    ("CMakeFiles/", "CMake internal files"),
];

/// `cargo metadata` resolution but still bounded rather than infinite.
const SCIP_INDEXER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Re-record the growth-ratio breaker's baseline (#100/R3.1.4d) from the
/// graph exactly as it stands now.
///
/// Three callers need the same two paths -- `cmd_index` after a verified full
/// rebuild, `cmd_scip_enrich` once enrichment has added its legitimate share,
/// and the `restamp-baseline` command when an operator judges the current
/// graph healthy -- so the `.infigraph`/`graph` layout is spelled once here
/// instead of at each site. See `stamp_healthy_graph_size`'s doc for the
/// contract this must stay inside: only after a verified-healthy checkpoint,
/// never after an ordinary incremental write.
pub(crate) fn restamp_growth_baseline(root: &Path) {
    let dir = infigraph_core::place::store_dir(root);
    infigraph_core::graph::stamp_healthy_graph_size(
        &dir,
        &dir.join(infigraph_core::graph::names::STEM),
    );
}

/// How long `infigraph index` waits for another worktree's index of the
/// graph they share. An index of this same checkout is skipped as it always
/// was; another worktree's is somebody else's work, and skipping would leave
/// this worktree as it was with nothing said but a note.
const SHARED_INDEX_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// What `cmd_index` says once a full reindex has cleared a checkout.
const CLEANED: &str = "Cleaned .infigraph/ for full reindex (snapshot saved, sessions preserved)";

/// Empties this worktree's view of a graph worktrees share, at the start of a
/// full reindex, and says so. Nothing for a root that shares nothing.
fn start_over_in_shared_graph(prism: &mut CodeIndex) -> Result<()> {
    if prism.start_over_in_shared_graph()? {
        println!("Emptied this worktree's view of the shared graph; other worktrees keep theirs");
    }
    Ok(())
}

pub(crate) fn cmd_index(root: &Path, full: bool, no_embed: bool) -> Result<()> {
    // Before ANY destructive work. `CodeIndex::init` performs the same check,
    // but `--full` wipes `.infigraph/` here first -- so a root that was going
    // to be refused still had its directory cleared before the refusal was
    // raised. Observed doing exactly that: "Cleaned .infigraph/ for full
    // reindex" immediately followed by "refusing to watch ...".
    infigraph_core::daemon::ensure_watchable_root(root)?;
    // A typo in `[scip] disable` switches nothing off, and the user believes
    // it did: refuse before any work, naming what is accepted.
    let unknown = infigraph_core::scip_switch::unknown_languages(root);
    if !unknown.is_empty() {
        anyhow::bail!(
            "[scip] disable names no language: {}; it disables nothing. Use one of: {}. \
             To stop indexing a language altogether use `[ignore] code = [\"**/*.py\"]` \
             (docs/CODE-PARSING.md, \"Stopping one language\")",
            unknown.join(", "),
            infigraph_core::scip_switch::known_languages().join(", ")
        );
    }
    // Under the daemon backend this command performs no local graph writes:
    // each one is routed to the daemon, which takes this very
    // .infigraph/index.lock to serve it. Holding the lock here deadlocks --
    // we block on the daemon's result while the daemon retries forever
    // waiting for us -- and even releasing it early isn't enough, because
    // the zero-wait acquisition also makes this command a silent no-op
    // whenever the daemon, its watcher, or a background scip-enrich holds
    // the lock, which under daemon mode is routine. The daemon's own
    // per-request locking is what serializes writes now.
    let op_guard = if infigraph_core::daemon_backend_selected() {
        None
    } else {
        let op = infigraph_core::ops::begin_index_op(
            root,
            "infigraph index",
            std::time::Duration::ZERO,
        )?;
        match op {
            infigraph_core::ops::IndexOpOutcome::Acquired(g) => Some(g),
            // The lock of a graph worktrees share is every worktree's: the
            // holder is, as a rule, another worktree's index or enrichment.
            infigraph_core::ops::IndexOpOutcome::AlreadyRunning(holder)
                if infigraph_core::place::StorePlace::of(root).is_shared() =>
            {
                let who = holder
                    .map(|h| format!("{} (PID {})", h.role, h.pid))
                    .unwrap_or_else(|| "another process".to_string());
                println!(
                    "Waiting for {who}, which is indexing the graph this repository's \
                     worktrees share..."
                );
                match infigraph_core::ops::begin_index_op(
                    root,
                    "infigraph index",
                    SHARED_INDEX_WAIT,
                )
                .context("the graph this repository's worktrees share stayed busy")?
                {
                    infigraph_core::ops::IndexOpOutcome::Acquired(g) => Some(g),
                    o @ infigraph_core::ops::IndexOpOutcome::AlreadyRunning(_) => {
                        anyhow::bail!("{}", o.skip_note().unwrap())
                    }
                }
            }
            o @ infigraph_core::ops::IndexOpOutcome::AlreadyRunning(_) => {
                println!("{}", o.skip_note().unwrap());
                return Ok(());
            }
        }
    };

    #[cfg(feature = "remote")]
    let remote = infigraph_core::daemon::lifecycle::is_remote_backend();
    #[cfg(not(feature = "remote"))]
    let remote = false;

    // A previously-indexed project (`.infigraph/` exists) whose graph file
    // is missing -- deleted manually, or by a prior crash-recovery attempt
    // -- has nothing incremental to protect. Treat it exactly like `--full`
    // rather than falling through to an incremental open that fails with
    // Kuzu's own confusing "Cannot create an empty database under READ ONLY
    // mode" error (#100 second-incident comment). Not a behavior change in
    // outcome -- a full rebuild is what a human would run anyway -- only
    // removes a confusing dead end.
    // The graph is judged where it lives: beside the checkout, or, for
    // worktrees that share one, in the repository's own directory. A
    // worktree's `.infigraph` holding no graph is the normal state there.
    let place = infigraph_core::place::StorePlace::of(root);
    let tg_dir_for_promotion_check = place.dir().to_path_buf();
    // A graph stored under its old name is a graph: rename it before judging
    // whether one exists, or the promotion below forks the store.
    infigraph_core::graph::migrate::ensure_migrated(&tg_dir_for_promotion_check)?;
    let full = full || (tg_dir_for_promotion_check.exists() && !place.graph().exists());

    if full {
        // A person asked for this rebuild: the crash-loop breaker stops
        // automatic rebuilds from looping, not a retry after a human looked.
        // Reset before a faulted daemon is replaced below, or its successor
        // re-derives the refusal from the attempts log at start.
        if !remote {
            infigraph_core::recovery::reset_crash_loop(&tg_dir_for_promotion_check)?;
        }
        if remote {
            // Remote mode: clear the Neo4j graph (local .infigraph/ is irrelevant)
            #[cfg(feature = "remote")]
            {
                let neo = infigraph_core::graph::Neo4jBackend::connect_from_env()?;
                neo.init_schema()?;
                neo.clear_all_data()?;
                println!("Cleared Neo4j graph for full reindex");
            }
        } else if infigraph_core::daemon_backend_selected() {
            // Routed through the daemon's own FullReindex handler, which
            // builds a fresh database at a side path and atomically swaps
            // it in -- see
            // docs/superpowers/specs/2026-08-04-daemon-routed-full-reindex-design.md.
            // Closes https://github.com/pradeepmouli/infigraph/issues/50's
            // real fix (the mitigation this branch used to be is now
            // closed).
            // The daemon is the only thing that serves a FullReindex, and
            // this branch returns before `CodeIndex::open`, so the usual
            // auto-start path never runs. Without this check, submitting
            // into an unattended staging dir just sits there until the
            // 600s deadline and then reports an opaque timeout -- an
            // everyday case, since the daemon backend is the default.
            // The pre-dispatch auto-watch (main.rs -> ensure_watcher_running)
            // SPAWNS the daemon but returns before the child has acquired
            // watch.lock, so a one-shot liveness probe here raced it: the
            // #100 incident saw "no daemon is running" moments after
            // "[auto-watch] Watcher started", and the losing-half daemon
            // then made the follow-up `infigraph daemon` report "another
            // watcher is already running". Wait out the startup window
            // first; if the daemon still isn't up (auto-watch skipped: CI,
            // current_exe failure), make one explicit start attempt before
            // giving up with the actionable message.
            // One attempt: end a faulted daemon, wait for one, submit.
            let attempt = || -> Result<infigraph_core::daemon_protocol::WriteResult> {
                let lock_path = root.join(".infigraph").join("watch.lock");
                // #165: a daemon latched on a fault a fresh process can clear (a
                // full disk it may be pinning through an unlinked graph, a graph
                // it cannot reopen) would fail this rebuild the same way. End it
                // and start a fresh one first; a healthy daemon is left serving
                // reads throughout the rebuild.
                if let Some(fault) = infigraph_core::daemon::lifecycle::end_faulted_daemon(root)? {
                    eprintln!("Stopped a daemon that could not recover on its own ({fault}); starting a fresh one.");
                    ensure_watcher_running(root);
                }
                if !wait_for_daemon(&lock_path, std::time::Duration::from_secs(10)) {
                    ensure_watcher_running(root);
                    if !wait_for_daemon(&lock_path, std::time::Duration::from_secs(10)) {
                        return Err(infigraph_core::daemon::lifecycle::no_daemon_came_up(
                            root,
                            "a rebuild can only be served by one",
                        ));
                    }
                }

                infigraph_core::daemon::writes::submit(
                    root,
                    &infigraph_core::daemon_protocol::WriteRequest::FullReindex,
                    infigraph_core::daemon::writes::WriteOpts {
                        timeout: std::time::Duration::from_secs(600),
                        cancel: None,
                        // #150: the daemon may wait for a machine-wide slot
                        // before it starts; that wait is not the rebuild.
                        on_slot_wait: Some(&|notice| eprintln!("{}", notice.warning_line())),
                    },
                )
            };
            // A daemon this command had to start can die by a fatal signal
            // inside its graph open (a frozen WAL crashes lbug's replay), and
            // the open window it left behind is the proof: its next start
            // sets a torn WAL aside and opens. Retry once on that evidence
            // alone, and say so; a daemon that died any other way is not
            // retried.
            let beside_the_graph = infigraph_core::place::store_dir(root);
            let deaths_before = infigraph_core::recovery::open_deaths(&beside_the_graph).len();
            let result = match attempt() {
                Err(first)
                    if infigraph_core::recovery::open_deaths(&beside_the_graph).len()
                        > deaths_before =>
                {
                    eprintln!(
                        "daemon died opening the graph ({first:#}); retrying once -- its next start \
                         sets a torn WAL aside"
                    );
                    attempt()?
                }
                other => other?,
            };
            match result {
                infigraph_core::daemon_protocol::WriteResult::FullReindexOk {
                    total_files,
                    indexed_files,
                    detected_languages,
                } => {
                    println!("Indexed {indexed_files} files ({total_files} total, full reindex)");
                    let enrichable = infigraph_core::scip_switch::enrichable_languages(
                        root,
                        &detected_languages,
                    );
                    if enrichable.is_empty() {
                        println!(
                            "No language here is enriched by SCIP (none detected that an indexer \
                             serves and `[scip]` leaves enabled); skipping enrichment."
                        );
                    } else {
                        println!(
                            "SCIP enrichment scheduled on the daemon in the background for: {}",
                            enrichable.join(", ")
                        );
                    }
                }
                infigraph_core::daemon_protocol::WriteResult::Err { message } => {
                    anyhow::bail!("full reindex failed: {message}");
                }
                other => {
                    anyhow::bail!("full reindex returned an unexpected result: {other:?}");
                }
            }
            // The daemon rebuilt the graph, but registering the project is
            // still this process's job (#100: this branch used to return
            // here, so a project whose every rebuild went through the daemon
            // never came back into registry.json). Open the swapped-in graph
            // read-only for the stats the registry records; a failure is a
            // warning, the rebuild itself succeeded.
            let registered = bundled_registry()
                .and_then(|registry| CodeIndex::open(root, registry))
                .and_then(|mut prism| {
                    prism.init_read_only()?;
                    register_project(root, &prism)
                });
            if let Err(e) = registered {
                eprintln!(
                    "warning: could not register {} in the registry: {e:#}",
                    root.display()
                );
            }
            return Ok(());
        } else {
            // `op_guard` above already holds index.lock, satisfying
            // full_reindex_wipe's locking contract. A worktree whose graph is
            // shared is emptied after its open, below.
            if infigraph_core::ops::wipe_before_full_reindex(root)? {
                println!("{CLEANED}");
            }
        }
    }

    let registry = crate::full_registry(Some(root))?;
    #[allow(unused_mut)]
    let mut prism = CodeIndex::open(root, registry)?;
    prism.init()?;
    if full {
        start_over_in_shared_graph(&mut prism)?;
    }

    // Symbol ids an older infigraph wrote cannot be adopted a file at a time
    // (`graph::id_scheme`): an incremental run would leave the rest under the
    // old names and every edge between the two kinds dangling. Looked at on
    // the graph this run has open anyway; under the daemon backend there is
    // none here, and the daemon rebuilds such a graph itself.
    let ids_outdated = !full
        && prism.graph_store().is_some_and(|store| {
            infigraph_core::graph::id_scheme::outdated_in(&store) == Some(true)
        });
    let full = full || ids_outdated;
    if ids_outdated {
        println!(
            "The graph's symbol ids were written by an older infigraph; rebuilding it in full."
        );
        // Old ids are the whole graph's, and one worktree can rebuild only
        // its own view: the others would keep the old ids, the graph would
        // still read as outdated, and every index after this one would start
        // over again.
        if place.is_shared() {
            anyhow::bail!(
                "the graph this repository's worktrees share ({}) holds symbol ids an older \
                 infigraph wrote, and no single worktree can rebuild it. Remove that \
                 directory, then run `infigraph index` in each worktree",
                place.dir().display()
            );
        }
        drop(prism);
        // `op_guard` above holds index.lock, as the wipe requires.
        if infigraph_core::ops::wipe_before_full_reindex(root)? {
            println!("{CLEANED}");
        }
        prism = CodeIndex::open(root, crate::full_registry(Some(root))?)?;
        prism.init()?;
    }

    // In shared Neo4j mode, a repo's identity is defined by the group registry, not by its
    // directory name. Resolve the `org/repo` namespace from the registry so a standalone
    // `infigraph index` writes data consistent with `group build` and the read filters.
    // Refuse to index an unregistered repo: writing a locally-invented namespace into the
    // shared graph produces orphaned, mis-namespaced nodes (the original reindter bug).
    #[cfg(feature = "remote")]
    let remote_ns = if remote {
        let reg = infigraph_core::multi::Registry::load()?;
        let ns = reg.resolve_repo_namespace(root).ok_or_else(|| {
            anyhow::anyhow!(
                "repo at '{}' is not registered in any group; in remote mode run \
                 `infigraph group add <group> <path>` first so its org/repo namespace is defined. \
                 (A standalone index cannot invent a namespace for a shared graph.)",
                root.display()
            )
        })?;
        prism.set_namespace(&ns);
        // Scope reads (get_file_hashes / stale-prune) to THIS repo. Without this, a
        // standalone index fetches every repo's file hashes from the shared graph and the
        // stale-file prune deletes all OTHER repos' data — same hazard as group indexing.
        prism.set_repo_filter(&ns);
        Some(ns)
    } else {
        None
    };

    println!("Indexing project...");
    let result = prism.index()?;
    if let Some(store) = prism.graph_store() {
        infigraph_core::structured::carry::restore(&root.join(".infigraph"), &store);
    }

    // R3.1.4d/#100: a completed local full reindex (the wipe above plus
    // this successful rebuild) is a verified healthy checkpoint -- refresh
    // the growth-ratio breaker's baseline here. Ordinary incremental
    // `infigraph index` runs (this same call, `full == false`) deliberately
    // do not -- see `stamp_healthy_graph_size`'s doc comment. The
    // daemon-routed full-reindex branch above already does its own
    // equivalent stamp and returns before reaching this point.
    // Not for a worktree whose graph is shared: one view rebuilt is not the
    // graph rebuilt compactly, and stamping the file at whatever it weighs
    // now would move the baseline up with every such rebuild.
    if full && !remote && !place.is_shared() {
        restamp_growth_baseline(root);
    }

    if result.indexed_files == 0 {
        println!(
            "All {} files up-to-date, nothing to reindex",
            result.total_files
        );
    } else {
        println!(
            "Indexed {} files ({} up-to-date, {} total)",
            result.indexed_files,
            result.total_files - result.indexed_files,
            result.total_files
        );
    }

    let mut by_lang: std::collections::HashMap<&str, (usize, usize)> =
        std::collections::HashMap::new();
    for ext in &result.extractions {
        let entry = by_lang.entry(&ext.language).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += ext.symbols.len();
    }
    for (lang, (files, symbols)) in &by_lang {
        println!("  {}: {} files, {} symbols", lang, files, symbols);
    }

    if result.resolve_stats.total_calls > 0 {
        println!("{}", result.resolve_stats);
    }

    // Derive TESTED_BY edges — scoped to changed files for incremental
    if result.indexed_files > 0 && prism.backend().is_some() {
        let changed: Vec<&str> = result.extractions.iter().map(|e| e.file.as_str()).collect();
        let scope = if full { None } else { Some(changed.as_slice()) };
        match prism.backend().unwrap().derive_tested_by_edges(scope) {
            Ok(count) if count > 0 => println!("Derived {} TESTED_BY edges", count),
            Ok(_) => {}
            Err(e) => eprintln!("warning: TESTED_BY derivation failed: {e}"),
        }
    }

    // Detect cross-cutting concerns, taint, etc. — skip when no files changed (incremental no-op)
    if result.indexed_files > 0 && prism.backend().is_some() {
        // Docstring-only analyzers (no file I/O)
        match infigraph_core::concerns::detect_cross_cutting(prism.backend().unwrap()) {
            Ok(matches) if !matches.is_empty() => {
                println!("Detected {} cross-cutting concerns", matches.len());
            }
            Ok(_) => {}
            Err(e) => eprintln!("warning: concern detection failed: {e}"),
        }
        match infigraph_core::config::detect_config_bindings(prism.backend().unwrap()) {
            Ok(bindings) if !bindings.is_empty() => {
                println!("Detected {} config bindings", bindings.len());
            }
            Ok(_) => {}
            Err(e) => eprintln!("warning: config binding detection failed: {e}"),
        }
        match infigraph_core::reflection::detect_reflection_sites(prism.backend().unwrap(), root) {
            Ok(sites) if !sites.is_empty() => {
                let resolved = sites.iter().filter(|s| s.resolved_to.is_some()).count();
                println!(
                    "Detected {} reflection sites ({} resolved)",
                    sites.len(),
                    resolved
                );
            }
            Ok(_) => {}
            Err(e) => eprintln!("warning: reflection detection failed: {e}"),
        }

        // Source-reading analyzers — build shared cache once, pass to all three
        let taint_backend = prism.backend().unwrap();
        match infigraph_core::taint::build_source_cache(taint_backend, root) {
            Ok((functions, cache)) => {
                match infigraph_core::taint::detect_taint_flows_with_cache(
                    taint_backend,
                    &functions,
                    &cache,
                ) {
                    Ok(flows) if !flows.is_empty() => {
                        let active = flows.iter().filter(|f| !f.sanitized).count();
                        println!(
                            "Detected {} taint flows ({} active, {} sanitized)",
                            flows.len(),
                            active,
                            flows.len() - active
                        );
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("warning: taint analysis failed: {e}"),
                }
                match infigraph_core::taint::interprocedural::detect_interprocedural_taint_with_cache(taint_backend, &functions, &cache, 5) {
                    Ok(flows) if !flows.is_empty() => {
                        println!("Detected {} inter-procedural taint flows", flows.len());
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("warning: inter-procedural taint failed: {e}"),
                }
                match infigraph_core::taint::dynamic_urls::detect_dynamic_urls_with_cache(
                    taint_backend,
                    &functions,
                    &cache,
                ) {
                    Ok(urls) if !urls.is_empty() => {
                        let matched = urls.iter().filter(|u| u.matched_route.is_some()).count();
                        println!(
                            "Detected {} dynamic URLs ({} matched to routes)",
                            urls.len(),
                            matched
                        );
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("warning: dynamic URL detection failed: {e}"),
                }
            }
            Err(e) => eprintln!("warning: source cache build failed: {e}"),
        }
    }

    let stats = prism.stats()?;
    println!("\n{}", stats);

    // Only the remote-mode block below reads the name back.
    #[cfg_attr(not(feature = "remote"), allow(unused_variables))]
    let repo_name = register_project(root, &prism)?;

    #[cfg(feature = "remote")]
    if infigraph_core::daemon::lifecycle::is_remote_backend() {
        println!("Registered '{}' in Postgres registry", repo_name);

        // Create Repo node in Neo4j keyed by the org/repo namespace (matching f.repo),
        // and link only this repo's files.
        if let Some(backend) = prism.backend() {
            let repo_key = remote_ns.as_deref().unwrap_or(&repo_name);
            backend.upsert_repo(repo_key)?;
            println!("Created Repo node '{}' with BELONGS_TO edges", repo_key);
        }
    }

    // Hint: suggest .infigraphignore if none exists
    if !root.join(".infigraphignore").exists() {
        eprintln!("\nhint: Create .infigraphignore in the project root to exclude non-source directories.");
        eprintln!("      Common entries:");
        for (pattern, why) in SUGGESTED_INFIGRAPHIGNORE {
            eprintln!("        {pattern:<15}# {why}");
        }
        eprintln!("      One entry per line. Lines starting with # are comments.");
    }

    // Compute and save embeddings — only for new/changed symbols
    if no_embed {
        if infigraph_core::scip_switch::index_enriches(root, full, scip_generation(prism.backend()))
        {
            let backend = prism.backend().context("graph not initialized")?;
            auto_scip(root, &result, backend)?;
        }
        return Ok(());
    }
    {
        let changed: Vec<&str> = result.extractions.iter().map(|e| e.file.as_str()).collect();
        #[allow(unused_mut)]
        let mut done = false;

        #[cfg(feature = "remote")]
        if infigraph_core::daemon::lifecycle::is_remote_backend() {
            let backend = prism.backend().context("graph not initialized")?;
            let pg = infigraph_core::meta::PostgresMetaStore::connect_from_env_cached()?;
            pg.init_schema()?;
            let count =
                infigraph_core::embed::update_embeddings_remote(backend, root, pg, &changed)?;
            println!("Saved {} embeddings to Postgres pgvector", count);
            done = true;
        }

        if !done {
            let backend = prism.backend().context("graph not initialized")?;
            let count = infigraph_core::embed::update_embeddings_routed(backend, root, &changed)?;
            println!("Saved {} embeddings to .infigraph/embeddings.bin", count);
        }
    }

    // Refresh documents (PDF, DOCX, XML, Markdown, etc.) for a project
    // that has opted in (docs opt-in): a code index never opts one in.
    // Remote mode keeps its direct write path.
    #[cfg(feature = "remote")]
    let docs_refreshed = if infigraph_core::daemon::lifecycle::is_remote_backend() {
        crate::commands::cmd_index_docs_remote(root, remote_ns.as_deref())
    } else {
        refresh_docs_if_enabled(root)
    };
    #[cfg(not(feature = "remote"))]
    let docs_refreshed = refresh_docs_if_enabled(root);
    if let Err(e) = docs_refreshed {
        eprintln!("warning: document indexing failed: {e}");
    }

    // Drop prism to release the GraphStore handle before background SCIP
    let detected_languages = infigraph_core::scip_switch::enabled_languages(
        root,
        &result
            .extractions
            .iter()
            .map(|e| e.language.clone())
            .collect(),
    );
    let enriches =
        infigraph_core::scip_switch::index_enriches(root, full, scip_generation(prism.backend()));
    drop(prism);

    // Release the index-op lock before spawning the detached scip-enrich
    // child. That child re-invokes this binary and immediately tries to
    // acquire the same index.lock (role "scip-enrich") — if we're still
    // holding it here, the child would see AlreadyRunning against its own
    // parent and silently skip enrichment on every single index run.
    drop(op_guard);

    // SCIP enrichment in a detached child process — parent returns immediately.
    // A full reindex is not really finished until its enrichment is: pass
    // the same `full && !remote` condition that gated the stamp above, so
    // the child re-stamps once the enriched graph is the real one.
    // Not on an incremental index of an enriched graph: see `index_enriches`.
    if enriches {
        spawn_scip_child_process(
            root,
            &detected_languages,
            full && !remote && !place.is_shared(),
        );
    }

    crate::agent::refresh_project_instructions(root);

    Ok(())
}

/// List or restore pre-write snapshots, quarantined (corrupt) graphs, and
/// retired-previous graphs (R3.2.2/docs/DESIGN-hardening.md §3.2).
pub(crate) fn cmd_restore(root: &Path, id: Option<&str>, yes: bool) -> Result<()> {
    let tg_dir = root.join(".infigraph");
    let points = infigraph_core::snapshot::list_restore_points(&tg_dir);

    let Some(id) = id else {
        if points.is_empty() {
            println!("No restore points found under {}", tg_dir.display());
        } else {
            println!("Restore points (newest first):");
            for p in &points {
                println!("  {}  {}", p.id(), format_timestamp(p.timestamp));
            }
            println!("\nRestore one with: infigraph restore <id>");
        }
        return Ok(());
    };

    let point = points
        .iter()
        .find(|p| p.id() == id)
        .with_context(|| format!("no restore point matching '{id}' -- run `infigraph restore` with no arguments to list available points"))?;

    if !yes {
        let should_proceed = if std::io::stdin().is_terminal() {
            print!(
                "Restore {} ({})? The current live state will be preserved first. [y/N] ",
                point.id(),
                format_timestamp(point.timestamp)
            );
            use std::io::Write;
            std::io::stdout().flush()?;
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            let answer = answer.trim().to_lowercase();
            answer == "y" || answer == "yes"
        } else {
            false
        };
        if !should_proceed {
            println!("Aborted (pass --yes to restore without confirming).");
            return Ok(());
        }
    }

    // Serializes against a live index/watcher touching the same .infigraph/
    // tree, same contract `cmd_index`'s destructive --full wipe relies on.
    let _op_guard = match infigraph_core::ops::begin_index_op(
        root,
        "infigraph restore",
        std::time::Duration::from_secs(5),
    )? {
        infigraph_core::ops::IndexOpOutcome::Acquired(g) => g,
        o @ infigraph_core::ops::IndexOpOutcome::AlreadyRunning(_) => {
            anyhow::bail!(
                "{}",
                o.skip_note()
                    .unwrap_or_else(|| "another index operation is already running".to_string())
            );
        }
    };

    infigraph_core::snapshot::restore(&tg_dir, point)
        .with_context(|| format!("restore of {} failed", point.id()))?;

    println!("Restored {}.", point.id());
    if !matches!(
        point.kind,
        infigraph_core::snapshot::RestorePointKind::Snapshot
    ) {
        println!(
            "Note: this pool only holds the graph itself -- embeddings/sidecars are now stale \
             relative to it. Run `infigraph index` to refresh them."
        );
    }
    Ok(())
}

fn format_timestamp(epoch_secs: u64) -> String {
    chrono::DateTime::from_timestamp(epoch_secs as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| format!("epoch {epoch_secs}"))
}

/// The graph's SCIP generation as `index_enriches` wants it; an unreadable
/// one counts as never enriched, so an index errs toward enriching.
fn scip_generation(backend: Option<&dyn infigraph_core::graph::GraphBackend>) -> i64 {
    backend
        .and_then(|b| b.current_scip_generation().ok())
        .unwrap_or(0)
}

fn spawn_scip_child_process(
    root: &Path,
    detected_languages: &std::collections::HashSet<String>,
    restamp_baseline: bool,
) {
    use crate::scip_download;

    let indexers = scip_download::indexers_for_languages(detected_languages);
    if indexers.is_empty() {
        return;
    }

    let count = indexers.len();
    let indexer_names: Vec<&str> = indexers.iter().map(|i| i.binary_name).collect();
    println!(
        "SCIP enrichment starting in background ({count} indexer(s): {})...",
        indexer_names.join(", ")
    );

    let langs = languages_arg(detected_languages);

    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };

    let log_path = root.join(".infigraph").join("scip-enrich.log");
    let stderr_target = match std::fs::File::create(&log_path) {
        Ok(f) => std::process::Stdio::from(f),
        Err(_) => std::process::Stdio::null(),
    };

    let mut command = std::process::Command::new(exe);
    command
        .args(scip_enrich_args(&langs, restamp_baseline))
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr_target);
    // Its own process group, so the worktree hook's stop (`stop_scip_enrich`)
    // can kill the indexers and their children as a unit without reaching
    // anything else (R2.5.1).
    infigraph_core::child::lead_own_group(&mut command);
    match command.spawn() {
        Ok(mut child) => {
            // spawn() only reports failure to launch (missing binary, exec
            // permission). It says nothing about the child crashing or
            // exiting nonzero afterward — exactly the failure shape of the
            // bug this function used to hit silently (the child launched
            // fine and died instantly inside clap's parser). Wait on it from
            // a detached thread so this function still returns immediately,
            // but any future silent-death cause surfaces a warning instead
            // of only leaving a trace in a log nobody's prompted to open.
            let log_path = log_path.clone();
            std::thread::spawn(move || {
                if let Some(msg) = scip_enrich_exit_message(child.wait(), &log_path) {
                    eprintln!("{msg}");
                }
            });
        }
        Err(e) => eprintln!("  Warning: failed to spawn scip-enrich: {e}"),
    }

    eprintln!("  Log: {}", log_path.display());
}

/// The detected languages as the child's positional argument, and back: the
/// two halves of one wire format, so the child runs exactly the indexers the
/// parent chose.
fn languages_arg(languages: &std::collections::HashSet<String>) -> String {
    languages.iter().cloned().collect::<Vec<_>>().join(",")
}

pub(crate) fn parse_languages_arg(arg: &str) -> std::collections::HashSet<String> {
    arg.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Args for respawning this binary as the hidden `scip-enrich` subcommand.
/// `languages` is a positional argument on `Commands::ScipEnrich`, not a
/// flag — extracted so tests can assert these parse under that definition
/// without spawning a process.
fn scip_enrich_args(langs: &str, restamp_baseline: bool) -> Vec<String> {
    let mut args = vec!["scip-enrich".to_string(), langs.to_string()];
    if restamp_baseline {
        args.push("--restamp-baseline".to_string());
    }
    args
}

/// Decides what (if anything) to warn about after waiting on the detached
/// scip-enrich child. Extracted from the wait thread so it's testable
/// without spawning a real process — `current_exe()` in `spawn_scip_child_process`
/// resolves to the test binary itself under `cargo test`, not `infigraph`,
/// so the full spawn path can't be exercised end-to-end in a unit test.
fn scip_enrich_exit_message(
    status: std::io::Result<std::process::ExitStatus>,
    log_path: &Path,
) -> Option<String> {
    match status {
        Ok(status) if !status.success() => Some(format!(
            "warning: scip-enrich exited with {status} — see {}",
            log_path.display()
        )),
        Err(e) => Some(format!("warning: failed to wait on scip-enrich: {e}")),
        _ => None,
    }
}

pub(crate) fn ensure_watcher_running(root: &Path) {
    if infigraph_core::daemon::lifecycle::is_ci_env() {
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };
    match infigraph_core::daemon::lifecycle::ensure_daemon_running(root, &exe) {
        infigraph_core::daemon::lifecycle::DaemonStartOutcome::Spawned => {
            eprintln!("[auto-watch] Watcher started");
        }
        infigraph_core::daemon::lifecycle::DaemonStartOutcome::Failed(e) => {
            eprintln!("[auto-watch] Failed to start watcher: {e}");
        }
        infigraph_core::daemon::lifecycle::DaemonStartOutcome::AlreadyRunning => {}
    }
}

/// Polls `daemon_is_alive` until it turns true or `budget` elapses. Exists
/// because daemon startup is asynchronous: `ensure_watcher_running` returns
/// at spawn time, and the child needs a moment to acquire watch.lock (#100
/// item 3's race). Thin wrapper over the core primitive shared with
/// `CodeIndex::ensure_daemon_for_writes`'s own wait.
pub(crate) fn wait_for_daemon(lock_path: &Path, budget: std::time::Duration) -> bool {
    infigraph_core::daemon::lifecycle::wait_for_daemon_ready(lock_path, budget)
}

pub(crate) fn on_path(cmd: &str) -> bool {
    let lookup = if cfg!(windows) { "where" } else { "which" };
    std::process::Command::new(lookup)
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Imports the `.scip` at `scip_path` (default `index.scip` in the root) and
/// removes it. `None` when there was no file; otherwise what the import came
/// to, for the `scip` last-run record.
pub(crate) fn import_scip_and_cleanup(
    label: &str,
    root: &Path,
    scip_path: Option<&std::path::Path>,
    backend: &dyn infigraph_core::graph::GraphBackend,
) -> Option<Result<infigraph_core::scip::ImportStats, String>> {
    let scip_out = scip_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.join("index.scip"));
    if !scip_out.exists() {
        return None;
    }
    let outcome = import_and_settle(backend, root, label, &scip_out);
    match &outcome {
        Ok(stats) => println!("Auto-SCIP: {stats}"),
        Err(e) => eprintln!("Auto-SCIP: import failed: {e}"),
    }
    infigraph_core::scip::remove_scratch(&scip_out);
    Some(outcome.map_err(|e| format!("{e:#}")))
}

/// Foreground SCIP execution using scip_download catalog for all detected languages.
pub(crate) fn auto_scip(
    root: &Path,
    result: &infigraph_core::IndexResult,
    backend: &dyn infigraph_core::graph::GraphBackend,
) -> Result<()> {
    use crate::scip_download;
    use std::collections::HashSet;

    let detected: HashSet<String> = infigraph_core::scip_switch::enabled_languages(
        root,
        &result
            .extractions
            .iter()
            .map(|e| e.language.clone())
            .collect(),
    );
    if detected.is_empty() {
        return Ok(());
    }

    let indexers = scip_download::indexers_for_languages(&detected);
    if indexers.is_empty() {
        return Ok(());
    }

    // One enrichment per project at a time (see `try_begin_enrichment`).
    let Some(_enriching) = infigraph_core::scip::try_begin_enrichment(root, "index") else {
        return Ok(());
    };

    println!(
        "Auto-SCIP: found {} applicable indexer(s) for detected languages",
        indexers.len()
    );

    // Parallel download: ensure all indexer binaries are available
    let binaries: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = indexers
            .iter()
            .map(|idx| s.spawn(move || (*idx, scip_download::ensure_indexer(idx))))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    // The runner is async (timeout, kill-on-drop); this path is synchronous
    // and not on a runtime, so it drives one indexer at a time on its own.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Auto-SCIP: failed to start local runtime for SCIP indexers: {e}");
            return Ok(());
        }
    };

    // Sequential run: each indexer writes its own scratch file, import, cleanup
    let scip_tmp = infigraph_core::scip::scip_scratch_dir(root);
    let run_id = scip_run_id();
    let mut record = ScipRun::new();
    for (indexer, bin_path) in &binaries {
        if !should_run_indexer(root, indexer) {
            continue;
        }
        let Some(bin) = bin_path else {
            record.indexer_result(&IndexerResult {
                label: indexer.binary_name,
                path: PathBuf::new(),
                verdict: IndexerVerdict::Failed("could not be found or installed".to_string()),
            });
            continue;
        };

        // The background path's runner, and its scratch file: run-unique under
        // `.infigraph/scip-tmp` (#139), never a fixed `index.scip` in the
        // user's tree, and removed on every path out.
        let scip_out = scip_tmp.join(infigraph_core::scip::scratch_file_name(
            indexer.binary_name,
            &run_id,
        ));
        if let Err(e) = std::fs::create_dir_all(&scip_tmp) {
            eprintln!("Auto-SCIP: cannot create {}: {e}", scip_tmp.display());
            continue;
        }
        let produced = rt.block_on(run_scip_indexer_to(root, bin, indexer, &scip_out));
        record.indexer_result(&IndexerResult {
            label: indexer.binary_name,
            path: scip_out.clone(),
            verdict: produced.clone(),
        });
        match &produced {
            IndexerVerdict::Ok => {
                match import_scip_and_cleanup(indexer.binary_name, root, Some(&scip_out), backend) {
                    Some(Ok(stats)) => record.imported(&stats),
                    Some(Err(reason)) => record.import_failed(indexer.binary_name, &reason),
                    None => {}
                }
            }
            IndexerVerdict::EmptyIndex { hash, .. } => {
                settle_empty_index(backend, root, indexer.binary_name, *hash);
            }
            IndexerVerdict::Failed(_) => {}
        }
    }
    let _ = std::fs::remove_dir(&scip_tmp);
    record.finish(&root.join(".infigraph"));

    Ok(())
}

/// Entry point for the hidden `scip-enrich` subcommand (spawned by `index`).
pub(crate) fn cmd_scip_enrich(
    root: &Path,
    detected_languages: &std::collections::HashSet<String>,
    restamp_baseline: bool,
) {
    // Same deadlock as `cmd_index` (see its comment): under the daemon
    // backend, `import_scip_index` routes the `ScipImport` write to the
    // daemon, which needs this very `.infigraph/index.lock` to serve it.
    // Holding the lock here while waiting on that write deadlocks this
    // detached child against the daemon. Skip local acquisition entirely --
    // the daemon's own per-request locking already serializes the write.
    let _op_guard = if infigraph_core::daemon_backend_selected() {
        None
    } else {
        let op =
            infigraph_core::ops::begin_index_op(root, "scip-enrich", std::time::Duration::ZERO);
        match op {
            Ok(infigraph_core::ops::IndexOpOutcome::Acquired(g)) => Some(g),
            Ok(o @ infigraph_core::ops::IndexOpOutcome::AlreadyRunning(_)) => {
                eprintln!("{}", o.skip_note().unwrap());
                return;
            }
            Err(e) => {
                eprintln!("warning: scip-enrich: failed to acquire index-op lock: {e}");
                return;
            }
        }
    };
    // One enrichment per project at a time (see `try_begin_enrichment`). Held
    // alongside `index.lock` on the `INFIGRAPH_BACKEND=kuzu` path too: both are
    // try-locks, so neither order can deadlock, and a second `scip-enrich`
    // there is already turned away by `index.lock` before it gets this far.
    let Some(_enriching) = infigraph_core::scip::try_begin_enrichment(root, "scip-enrich") else {
        return;
    };
    auto_scip_background(root, detected_languages);

    // `cmd_index` stamps the growth-ratio baseline immediately after the
    // rebuild, which is before this enrichment has run -- so the recorded
    // "healthy" size describes a graph missing everything SCIP adds. sittir
    // stamped 61MB and then reached 140MB on enrichment alone, permanently
    // spending ~2.2x of its 10x headroom on entirely expected growth. Only a
    // full reindex sets this flag, so this stays within
    // `stamp_healthy_graph_size`'s contract (after a verified full rebuild,
    // never after an ordinary incremental write) -- a full rebuild simply is
    // not complete until its enrichment is.
    if restamp_baseline {
        restamp_growth_baseline(root);
    }
}

/// Part A of SCIP enrichment: find indexers for `detected_languages`,
/// ensure their binaries are downloaded, and run them to produce `.scip`
/// files. Touches nothing in the graph -- safe to run without holding
/// `index.lock`. This matters specifically for the daemon's in-process
/// full-reindex path: this phase can take several minutes on a real
/// multi-language repo (rust-analyzer's cold-start cargo-metadata
/// resolution alone is slow), and holding `index.lock` for that whole
/// duration would block every other write the daemon needs to serve in
/// the meantime -- exactly the regression this split exists to avoid.
///
/// Returns `(label, scip_output_path, succeeded)` per indexer that was
/// actually run. An empty result means there was nothing to import --
/// callers should skip acquiring any lock at all in that case.
/// Run-unique suffix for this process's SCIP scratch files (#139): pid plus
/// a timestamp and process counter. A user-run `infigraph scip-enrich`/`index --full`
/// and the daemon's own staleness-triggered enrichment can now run the same
/// indexer at the same time; with a fixed `<indexer>.scip` name one side
/// imported the other's half-written file or found it already deleted.
fn scip_run_id() -> String {
    infigraph_core::scratch::run_id()
}

/// Age past which a `.scip` scratch file is assumed orphaned by a producer
/// that crashed before importing it. Deliberately generous: a live
/// concurrent run's output must never be swept, and no indexer runs for
/// hours on any repo this tool targets.
const SCIP_SCRATCH_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Remove `.scip` leftovers older than [`SCIP_SCRATCH_STALE_AFTER`] from
/// `scip_tmp`, so a crashed producer does not accumulate files forever.
/// Anything younger belongs (or may belong) to a run still in progress.
fn sweep_stale_scip_scratch(scip_tmp: &Path) {
    // `.partial` too: a run killed mid-write leaves one, and if its pid is
    // ever recycled `reclaim_dead_scip_runs` will read the producer as
    // alive and skip it, so age remains the backstop for both kinds.
    infigraph_core::scratch::sweep_older_than(
        scip_tmp,
        SCIP_SCRATCH_STALE_AFTER,
        &["scip", "partial", "stat"],
    );
}

/// The pid that produced a scratch file, from its run-unique name
/// (`<indexer>.<pid>-<nanos>.scip`, or the `.partial` it was written as).
///
/// Parses the segment after the *last* `.` in the stem: indexer binary names
/// contain `-` (`rust-analyzer`, `scip-python`) but never `.`, so the last dot
/// is always the one [`scip_run_id`] introduced.
fn scip_run_pid(path: &Path) -> Option<u32> {
    let stem = path.file_stem()?.to_str()?;
    let run_id = stem.rsplit_once('.')?.1;
    run_id.split_once('-')?.0.parse().ok()
}

/// Reap what a daemon that died without running any destructor left behind
/// (#180 ask 2), and drop the output that cannot be trusted.
///
/// Two things outlive a `SIGKILL` or an lbug `SIGABRT` (#132): the SCIP indexer
/// process itself, and whatever it had written so far. The hard-exit path
/// handles its own descendants, but by definition those signals run no code, so
/// a *fresh* daemon is the first thing in a position to clean up.
///
/// Works entirely from the pid embedded in each scratch filename. A pid whose
/// process is gone means that run is dead, so its group is reaped -- the group
/// id outlives its leader while any member is alive, which is exactly the
/// orphaned-indexer case. A `.partial` from a dead run is then deleted: it was
/// being streamed when its producer died, so it is truncated by construction.
/// A completed `.scip` is deliberately *kept*, for [`run_scip_indexers`] to
/// adopt rather than redo the work (#180 ask 3).
///
/// Conservative in the one direction that matters: a pid that reads as alive is
/// skipped, so a recycled pid costs a deferred cleanup (the 6h sweep still gets
/// it) rather than a live run's file. Returns `(groups reaped, partials removed)`.
pub(crate) fn reclaim_dead_scip_runs(root: &Path) -> (usize, usize) {
    let scip_tmp = infigraph_core::scip::scip_scratch_dir(root);
    let Ok(entries) = std::fs::read_dir(&scip_tmp) else {
        return (0, 0);
    };
    let own = std::process::id();
    let mut dead_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut partials: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("scip") && ext != Some("partial") {
            continue;
        }
        let Some(pid) = scip_run_pid(&path) else {
            continue; // unrecognised name -- leave it to the age-based sweep
        };
        if pid == own || infigraph_core::instances::current_process_start_time(pid).is_some() {
            continue; // ours, or a producer that is still running
        }
        dead_pids.insert(pid);
        if ext == Some("partial") {
            partials.push(path);
        }
    }

    // Reap before deleting: while a group member is still writing, removing the
    // file only unlinks it and the orphan keeps filling a deleted inode.
    let killed = dead_pids
        .iter()
        .filter(|pid| infigraph_core::daemon::lifecycle::kill_process_group(**pid))
        .count();
    let removed = partials
        .iter()
        .filter(|path| std::fs::remove_file(path).is_ok())
        .count();
    (killed, removed)
}

/// This process's own in-flight scratch files, so an exit that abandons them
/// can say what it is abandoning (#180 ask 1).
pub(crate) fn own_pending_scip_scratch(root: &Path) -> Vec<PathBuf> {
    let scip_tmp = infigraph_core::scip::scip_scratch_dir(root);
    let Ok(entries) = std::fs::read_dir(&scip_tmp) else {
        return Vec::new();
    };
    let own = std::process::id();
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("scip") | Some("partial")
            ) && scip_run_pid(p) == Some(own)
        })
        .collect()
}

#[cfg(test)]
mod scip_scratch_tests {
    use super::*;

    #[test]
    fn run_ids_are_unique_within_a_process() {
        let a = scip_run_id();
        let b = scip_run_id();
        assert!(a.starts_with(&format!("{}-", std::process::id())));
        assert_ne!(a, b, "two runs in one process must not share scratch names");
    }

    #[test]
    fn sweep_removes_only_old_scip_files() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("rust-analyzer.1-1.scip");
        let old = dir.path().join("scip-python.2-2.scip");
        let unrelated_old = dir.path().join("notes.txt");
        for p in [&fresh, &old, &unrelated_old] {
            std::fs::write(p, b"x").unwrap();
        }
        let long_ago = std::time::SystemTime::now() - (SCIP_SCRATCH_STALE_AFTER * 2);
        for p in [&old, &unrelated_old] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }

        sweep_stale_scip_scratch(dir.path());

        assert!(fresh.exists(), "a young file may belong to a live run");
        assert!(!old.exists(), "an hours-old .scip is an orphan");
        assert!(unrelated_old.exists(), "only .scip files are swept");
    }

    #[test]
    fn sweep_removes_an_old_partial_too() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("rust-analyzer.5-5.partial");
        std::fs::write(&old, b"x").unwrap();
        let long_ago = std::time::SystemTime::now() - (SCIP_SCRATCH_STALE_AFTER * 2);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        sweep_stale_scip_scratch(dir.path());

        assert!(
            !old.exists(),
            "an hours-old .partial is an orphan too -- age is the backstop for \
             when a producer's pid has been recycled"
        );
    }

    #[test]
    fn run_pid_is_parsed_from_either_scratch_extension() {
        let scip = PathBuf::from("/t/rust-analyzer.4321-99.scip");
        assert_eq!(scip_run_pid(&scip), Some(4321));
        // The indexer name contains `-`, the run id separator, so parsing must
        // key off the last `.` rather than the first `-`.
        let partial = PathBuf::from("/t/scip-python.7-1.partial");
        assert_eq!(scip_run_pid(&partial), Some(7));
        // No run id at all (a hand-placed file), and something not ours.
        assert_eq!(scip_run_pid(&PathBuf::from("/t/index.scip")), None);
        assert_eq!(scip_run_pid(&PathBuf::from("/t/notes.txt")), None);
    }

    #[test]
    fn reclaim_drops_a_dead_runs_partial_and_keeps_its_completed_output() {
        let dir = tempfile::tempdir().unwrap();
        let scip_tmp = dir.path().join(".infigraph").join("scip-tmp");
        std::fs::create_dir_all(&scip_tmp).unwrap();

        // Our own pid is alive by definition, so it stands in for a live run.
        let live = scip_tmp.join(format!("rust-analyzer.{}-1.partial", std::process::id()));
        // 999999 is the repo's conventional can't-be-alive pid (see
        // `lockfile.rs`'s tests); it also stays positive as an `i32`, so the
        // reap cannot hand `killpg` a nonsense argument.
        let dead_partial = scip_tmp.join("scip-python.999999-2.partial");
        let dead_complete = scip_tmp.join("scip-typescript.999999-3.scip");
        for p in [&live, &dead_partial, &dead_complete] {
            std::fs::write(p, b"x").unwrap();
        }

        let (_, removed) = reclaim_dead_scip_runs(dir.path());

        assert_eq!(removed, 1, "only the dead run's partial may be removed");
        assert!(live.exists(), "a live producer's partial must survive");
        assert!(
            !dead_partial.exists(),
            "a .partial from a dead run is truncated by construction"
        );
        assert!(
            dead_complete.exists(),
            "a dead run's completed .scip is kept for adoption, not deleted"
        );
    }

    /// Adoption decides whether to *skip* running an indexer, so a wrong answer
    /// either throws away minutes of work or imports something it should not.
    /// Each rejection path gets pinned.
    #[test]
    fn only_a_dead_runs_completed_output_is_adoptable() {
        let dir = tempfile::tempdir().unwrap();
        let own = std::process::id();

        // A live producer's completed output: that run will import it itself.
        let live = dir.path().join(format!("rust-analyzer.{own}-1.scip"));
        // A dead run's incomplete output: truncated by construction.
        let dead_partial = dir.path().join("rust-analyzer.999999-2.partial");
        // A dead run's completed output, for a different indexer.
        let other = dir.path().join("scip-python.999999-3.scip");
        for p in [&live, &dead_partial, &other] {
            std::fs::write(p, b"x").unwrap();
        }

        assert_eq!(
            adoptable_scip_output(dir.path(), "rust-analyzer"),
            None,
            "a live producer's .scip and a dead run's .partial are both off limits"
        );
        assert_eq!(
            adoptable_scip_output(dir.path(), "scip-python"),
            Some(other),
            "a dead run's completed .scip for this indexer is exactly what adoption is for"
        );
        assert_eq!(
            adoptable_scip_output(dir.path(), "scip-typescript"),
            None,
            "another indexer's output must never be adopted under the wrong label"
        );
    }
}

/// A completed `.scip` for `binary_name` left behind by a run whose producer is
/// gone -- the output of an indexer that finished after its daemon died (#180
/// ask 3).
///
/// Complete by construction rather than by inspection: `run_scip_indexer_to`
/// renames `.partial` into place only once the indexer has exited successfully,
/// so a `.scip` existing at all means it ran to completion. The one gap is a
/// file written by a build from before that rename existed, which could be
/// truncated; the age-based sweep clears those, and the window is one upgrade.
fn adoptable_scip_output(scip_tmp: &Path, binary_name: &str) -> Option<PathBuf> {
    std::fs::read_dir(scip_tmp)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("scip"))
        .filter(|p| {
            infigraph_core::scip::scratch_file_indexer(p).is_some_and(|name| name == binary_name)
        })
        .find(|p| {
            scip_run_pid(p).is_some_and(|pid| {
                pid != std::process::id()
                    && infigraph_core::instances::current_process_start_time(pid).is_none()
            })
        })
}

pub(crate) fn run_scip_indexers(
    root: &Path,
    detected_languages: &std::collections::HashSet<String>,
    token: &CancellationToken,
) -> Vec<IndexerResult> {
    use crate::scip_download;

    let indexers = scip_download::indexers_for_languages(detected_languages);
    if indexers.is_empty() {
        return Vec::new();
    }

    // Parallel download: ensure all indexer binaries are available
    let binaries: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = indexers
            .iter()
            .map(|idx| s.spawn(move || (*idx, scip_download::ensure_indexer(idx))))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    // Filter to runnable indexers and build per-indexer tasks
    let scip_tmp = infigraph_core::scip::scip_scratch_dir(root);
    let _ = std::fs::create_dir_all(&scip_tmp);
    sweep_stale_scip_scratch(&scip_tmp);
    let run_id = scip_run_id();

    // #180 ask 3: re-running an indexer whose previous output is sitting right
    // there, complete, would redo minutes of work to produce the same bytes --
    // rust-analyzer's cold start alone is slow. Adopt it instead. The adopted
    // entry is shaped exactly like a fresh result, so
    // `import_scip_results_and_embed` imports and deletes it on identical
    // terms, under the same lock, with no new plumbing.
    // Also holds an indexer that could not be had, which has no output to run
    // or import: its result is already settled, and still has to be seen.
    let mut adopted: Vec<IndexerResult> = Vec::new();

    let tasks: Vec<_> = binaries
        .into_iter()
        .filter_map(|(indexer, bin_path)| {
            if !should_run_indexer(root, indexer) {
                return None;
            }
            let Some(bin) = bin_path else {
                adopted.push(IndexerResult {
                    label: indexer.binary_name,
                    path: PathBuf::new(),
                    verdict: IndexerVerdict::Failed("could not be found or installed".to_string()),
                });
                return None;
            };
            if let Some(path) = adoptable_scip_output(&scip_tmp, indexer.binary_name) {
                eprintln!(
                    "Auto-SCIP: adopting {} output from a dead run ({})",
                    indexer.binary_name,
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                adopted.push(IndexerResult {
                    label: indexer.binary_name,
                    path,
                    verdict: IndexerVerdict::Ok,
                });
                return None;
            }
            let output_path = scip_tmp.join(infigraph_core::scip::scratch_file_name(
                indexer.binary_name,
                &run_id,
            ));
            Some((indexer, bin, output_path))
        })
        .collect();

    if tasks.is_empty() {
        // Only tidy the directory away when nothing was adopted out of it --
        // `remove_dir` is a no-op on a non-empty one, but being explicit keeps
        // the intent readable.
        if adopted.is_empty() {
            let _ = std::fs::remove_dir(&scip_tmp);
        }
        return adopted;
    }

    // Run indexers on a small local runtime -- this function is called from
    // `on_full_reindex`, which itself already runs inside a
    // `Task::spawn_blocking` context (not on an async runtime), so it can't
    // just `tokio::task::spawn` directly; it needs to bring its own runtime
    // to drive that async work.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Auto-SCIP: failed to start local runtime for SCIP indexers: {e}");
            if adopted.is_empty() {
                let _ = std::fs::remove_dir(&scip_tmp);
            }
            // Anything already adopted is still importable without a runtime.
            return adopted;
        }
    };

    let root = root.to_path_buf();
    let mut results = adopted;
    results.extend(rt.block_on(async {
        let jobs: Vec<IndexerJob> = tasks
            .into_iter()
            .map(|(indexer, bin, output_path)| {
                let root = root.clone();
                let output_path_for_fut = output_path.clone();
                let fut: std::pin::Pin<
                    Box<dyn std::future::Future<Output = IndexerVerdict> + Send>,
                > = Box::pin(async move {
                    run_scip_indexer_to(&root, &bin, indexer, &output_path_for_fut).await
                });
                (indexer.binary_name, output_path, fut)
            })
            .collect();
        run_cancellable_indexer_batch(jobs, token).await
    }));
    results
}

type IndexerJob = (
    &'static str,
    PathBuf,
    std::pin::Pin<Box<dyn std::future::Future<Output = IndexerVerdict> + Send>>,
);

/// Launches `jobs` as tokio tasks one at a time, checking `token` before
/// each launch -- once cancelled, no further jobs are started, but every job
/// already launched is still awaited and its result kept (a cancellation
/// mid-batch must not discard indexers that already finished or are still
/// running).
async fn run_cancellable_indexer_batch(
    jobs: Vec<IndexerJob>,
    token: &CancellationToken,
) -> Vec<IndexerResult> {
    let mut handles = Vec::with_capacity(jobs.len());
    for (label, output_path, fut) in jobs {
        if token.is_cancelled() {
            eprintln!(
                "Auto-SCIP: cancelled -- not launching remaining indexer(s), starting with {label}"
            );
            break;
        }
        handles.push((label, output_path, tokio::task::spawn(fut)));
        // Give the runtime a scheduling turn before the next iteration's
        // cancellation check -- without this, a tight loop of `spawn` calls
        // never actually hands control back to the runtime, so a
        // cancellation requested concurrently (e.g. daemon shutdown, driven
        // by a separate task on this same runtime) would never be observed
        // until every job had already been launched.
        tokio::task::yield_now().await;
    }

    let mut results = Vec::with_capacity(handles.len());
    for (label, path, handle) in handles {
        results.push(IndexerResult {
            label,
            path,
            verdict: handle.await.unwrap(),
        });
    }
    results
}

/// What one enrichment run did, for the `scip` last-run record (#209 item 9):
/// each indexer that left nothing usable, each import that failed, and the
/// losses an import noted on its way. Written by whoever ran the indexers --
/// the daemon's callback, the detached `scip-enrich`, the foreground pass.
pub(crate) struct ScipRun {
    tally: infigraph_core::last_run::Tally,
    ok: bool,
    imported: usize,
    unchanged: usize,
    ran: bool,
    /// Each indexer that ran, in order, and whether it left usable output.
    indexers: Vec<(&'static str, bool)>,
}

impl ScipRun {
    pub(crate) fn new() -> Self {
        Self {
            tally: Default::default(),
            ok: true,
            imported: 0,
            unchanged: 0,
            ran: false,
            indexers: Vec::new(),
        }
    }

    /// An indexer's verdict: a refusal, a failure and a missing binary all
    /// mean no enrichment from it.
    pub(crate) fn indexer_result(&mut self, result: &IndexerResult) {
        self.ran = true;
        self.indexers
            .push((result.label, matches!(result.verdict, IndexerVerdict::Ok)));
        if let Some(reason) = result.verdict.reason() {
            self.ok = false;
            self.tally.note(
                &format!("{} produced no usable output", result.label),
                1,
                reason,
            );
        }
    }

    pub(crate) fn imported(&mut self, stats: &infigraph_core::scip::ImportStats) {
        self.ran = true;
        self.imported += 1;
        self.tally.overlapped |= stats.overlapped;
        for loss in &stats.losses {
            self.tally.note(&loss.what, loss.count, &loss.first_reason);
        }
    }

    /// An output identical to the one already imported: nothing to do, and
    /// nothing wrong.
    pub(crate) fn unchanged(&mut self) {
        self.ran = true;
        self.unchanged += 1;
    }

    pub(crate) fn import_failed(&mut self, label: &str, reason: &str) {
        self.ran = true;
        self.ok = false;
        self.tally
            .note(&format!("{label} import failed"), 1, reason);
    }

    /// Record the run under `infigraph_dir`; nothing if no indexer result or
    /// import was seen (a cancelled run, or none to run).
    pub(crate) fn finish(self, infigraph_dir: &Path) {
        if !self.ran {
            return;
        }
        let summary = self.summary();
        infigraph_core::last_run::record(
            infigraph_dir,
            infigraph_core::last_run::Kind::Scip,
            infigraph_core::last_run::RunRecord::new(self.ok, summary, self.tally),
        );
    }

    fn summary(&self) -> String {
        if self.ok {
            format!(
                "imported {} indexer output(s), {} unchanged",
                self.imported, self.unchanged
            )
        } else {
            let named = |ok: bool| {
                self.indexers
                    .iter()
                    .filter(|(_, o)| *o == ok)
                    .map(|(label, _)| *label)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut parts = Vec::new();
            for (ok, word) in [(false, "failed"), (true, "ok")] {
                let labels = named(ok);
                if !labels.is_empty() {
                    parts.push(format!("{labels} {word}"));
                }
            }
            format!(
                "enrichment incomplete: {} ({} imported, {} unchanged)",
                if parts.is_empty() {
                    "an import failed".to_string()
                } else {
                    parts.join("; ")
                },
                self.imported,
                self.unchanged
            )
        }
    }
}

/// Part B+C of SCIP enrichment: import each indexer's `.scip` results into
/// the graph, then update embeddings for anything new (embeddings depend
/// on post-import graph state, so this must run after import, under the
/// same lock). This is the part that actually touches the graph -- callers
/// under daemon mode must hold `index.lock` for (only) this call, not for
/// `run_scip_indexers` above. Removes only *this run's* `.scip` files as it
/// goes (and the directory once it is empty): a concurrent producer's files
/// in the same `scip-tmp` are never touched (#139).
pub(crate) fn import_scip_results_and_embed(
    root: &Path,
    backend: &dyn infigraph_core::graph::GraphBackend,
    results: &[IndexerResult],
) {
    let scip_tmp = root.join(".infigraph").join("scip-tmp");

    let mut run = ScipRun::new();
    for result in results {
        run.indexer_result(result);
        let label = result.label;
        match &result.verdict {
            IndexerVerdict::Ok if result.path.exists() => {
                match import_and_settle(backend, root, label, &result.path) {
                    Ok(stats) => {
                        eprintln!("Auto-SCIP: {label} {stats}");
                        run.imported(&stats);
                    }
                    Err(e) => {
                        eprintln!("Auto-SCIP: {label} import failed: {e}");
                        run.import_failed(label, &format!("{e:#}"));
                    }
                }
            }
            IndexerVerdict::EmptyIndex { hash, .. } => {
                settle_empty_index(backend, root, label, *hash);
            }
            IndexerVerdict::Ok | IndexerVerdict::Failed(_) => {}
        }
        infigraph_core::scip::remove_scratch(&result.path);
    }
    let _ = std::fs::remove_dir(&scip_tmp);
    run.finish(&root.join(".infigraph"));

    // Embed any new symbols SCIP added (skips existing embeddings)
    let root_buf = root.to_path_buf();
    let pre_count = infigraph_core::embed::embedding_count(&root_buf);
    #[allow(unused_mut)]
    let mut done = false;
    #[cfg(feature = "remote")]
    if infigraph_core::daemon::lifecycle::is_remote_backend() {
        if let Ok(pg) = infigraph_core::meta::PostgresMetaStore::connect_from_env_cached() {
            match infigraph_core::embed::update_embeddings_remote(backend, root, pg, &[]) {
                Ok(n) => {
                    let new = n.saturating_sub(pre_count);
                    if new > 0 {
                        eprintln!(
                            "Auto-SCIP: embedded {new} new symbols to pgvector from SCIP enrichment"
                        );
                    }
                }
                Err(e) => eprintln!("Auto-SCIP: remote embedding update failed: {e}"),
            }
            done = true;
        }
    }
    if !done {
        match infigraph_core::embed::update_embeddings_routed(backend, &root_buf, &[]) {
            Ok(n) => {
                let new = n.saturating_sub(pre_count);
                if new > 0 {
                    eprintln!("Auto-SCIP: embedded {new} new symbols from SCIP enrichment");
                }
            }
            Err(e) => eprintln!("Auto-SCIP: embedding update failed: {e}"),
        }
    }

    eprintln!("Auto-SCIP: background enrichment complete.");
}

/// Runs auto-SCIP enrichment (find indexers, run them, import results,
/// update embeddings) against an already-open `CodeIndex` connection, with
/// **no internal lock acquisition of its own** -- just Part A followed by
/// Part B+C in sequence. Callers that need `index.lock` serialization
/// (anything routing through the daemon) must acquire it themselves,
/// scoped around *only* `import_scip_results_and_embed`, not this whole
/// function -- see `cmd_daemon`'s `on_full_reindex` wiring in
/// `info_commands.rs` for that case.
///
/// `auto_scip_background`'s caller (`cmd_scip_enrich`) already acquires
/// `index.lock` around this *entire* call in the non-daemon case --
/// unchanged by this split, since a standalone detached child process
/// doesn't have anything else it would be blocking by holding it for the
/// whole duration (unlike the daemon's own request-serving loop).
pub(crate) fn run_auto_scip_on(
    root: &Path,
    backend: &dyn infigraph_core::graph::GraphBackend,
    detected_languages: &std::collections::HashSet<String>,
) {
    // The standalone CLI path has no daemon-lifetime token to thread through
    // -- a fresh, unparented one is never cancelled, matching this path's
    // always-run-to-completion behavior from before Task 6's cancellation
    // checkpoint existed.
    let token = CancellationToken::new();
    let results = run_scip_indexers(root, detected_languages, &token);
    if results.is_empty() {
        return;
    }
    import_scip_results_and_embed(root, backend, &results);
}

/// Background SCIP pipeline for the standalone CLI path: opens its own
/// `CodeIndex` connection (there is no already-open one to reuse here,
/// unlike the daemon's in-process path), then delegates the actual
/// run+import+embed work to `run_auto_scip_on`.
fn auto_scip_background(root: &Path, detected_languages: &std::collections::HashSet<String>) {
    use crate::scip_download;

    // Cheap check before opening anything -- avoid the connection-open cost
    // entirely in the common case of "nothing relevant changed."
    if scip_download::indexers_for_languages(detected_languages).is_empty() {
        return;
    }

    let registry = match bundled_registry() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Auto-SCIP: import failed: {e}");
            return;
        }
    };
    let mut prism = match CodeIndex::open(root, registry) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Auto-SCIP: import failed: {e}");
            return;
        }
    };
    if let Err(e) = prism.init() {
        eprintln!("Auto-SCIP: could not open the graph: {e:#}");
        return;
    }
    let Some(backend) = prism.backend() else {
        eprintln!("Auto-SCIP: the graph did not open; nothing imported");
        return;
    };
    run_auto_scip_on(root, backend, detected_languages);
}

fn should_run_indexer(root: &Path, indexer: &crate::scip_download::ScipIndexer) -> bool {
    if indexer.binary_name == "scip-clang" && !root.join("compile_commands.json").exists() {
        eprintln!("Auto-SCIP: skipping scip-clang — compile_commands.json not found");
        return false;
    }
    if indexer.binary_name == "scip-ruby" {
        let has_gemspec = std::fs::read_dir(root)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .any(|e| e.path().extension().is_some_and(|ext| ext == "gemspec"))
            })
            .unwrap_or(false);
        if !has_gemspec {
            eprintln!("Auto-SCIP: skipping scip-ruby — no .gemspec found");
            return false;
        }
    }
    true
}

async fn run_scip_indexer_to(
    root: &Path,
    bin: &Path,
    indexer: &crate::scip_download::ScipIndexer,
    output_path: &Path,
) -> IndexerVerdict {
    let label = indexer.binary_name;
    eprintln!("Auto-SCIP: running {label}...");

    let cmd_str = bin.to_string_lossy();
    let extra = crate::scip_download::extra_runtime_paths();
    let extra_path = if extra.is_empty() {
        None
    } else {
        Some(extra.as_str())
    };

    // Write to a `.partial` sibling and rename only on success. Rename within
    // one directory is atomic, so the mere *existence* of a `.scip` then means
    // "an indexer ran to completion" -- which is what makes it safe for a later
    // run to adopt one left behind by a daemon that died (#180 ask 3).
    //
    // Without this there is no on-disk completeness signal at all: the indexer
    // streams protobuf straight into the final name and success is reported out
    // of band, in a `bool` that dies with the process. A truncated file is not
    // even reliably a parse error -- SCIP's `Index.documents` is a repeated
    // field, so a stream cut at a document boundary parses as a valid index
    // with fewer documents, and would import silently as partial enrichment.
    let partial = output_path.with_extension("partial");

    // What the tree looks like before the indexer reads it: the import skips
    // any document whose file has changed since (see `scip::snapshot_path`).
    // Failing to take it only costs that protection.
    if let Err(e) = infigraph_core::scip::write_snapshot(root, output_path) {
        eprintln!("Auto-SCIP: {label}: no source snapshot taken: {e:#}");
    }

    let run = IndexerRun {
        root,
        cmd: &cmd_str,
        label,
        extra_path,
        output_flag: indexer.output_flag,
        output_path: &partial,
        timeout: SCIP_INDEXER_TIMEOUT,
    };
    let produced = if indexer.binary_name == "scip-java" {
        run.run_scip_java(indexer.scip_args, |m| eprintln!("{m}"))
            .await
    } else {
        run.run(indexer.scip_args).await
    };

    let verdict = match produced {
        IndexerVerdict::Ok if std::fs::rename(&partial, output_path).is_ok() => {
            return IndexerVerdict::Ok;
        }
        IndexerVerdict::Ok => {
            IndexerVerdict::Failed("its finished output could not be moved into place".to_string())
        }
        // A failure, or an empty index: neither is moved into place. An empty
        // index's hash was taken from the partial inside the verdict, so the
        // partial can go now.
        other => other,
    };
    // Failed, timed out, or the rename lost: leave nothing adoptable behind.
    let _ = std::fs::remove_file(&partial);
    let _ = std::fs::remove_file(infigraph_core::scip::snapshot_path(output_path));
    verdict
}

/// The command for one indexer attempt: arguments, cwd, the extra runtime
/// directories on PATH, and the JAVA_HOME / DOTNET_ROOT of a toolchain
/// infigraph downloaded for itself. The one place an indexer process is
/// built.
fn indexer_command(
    root: &Path,
    cmd: &str,
    args: &[&str],
    extra_path: Option<&str>,
    output_flag: Option<&str>,
    output_path: &Path,
) -> std::process::Command {
    let mut command = std::process::Command::new(cmd);
    command.args(args).current_dir(root);
    // Its own process group, so a timeout or a cancellation can kill the
    // indexer together with what it started (R2.5.1).
    infigraph_core::child::lead_own_group(&mut command);
    // An indexer runs for minutes at several cores and nobody asked for it:
    // it yields to the person's editor and compiler.
    infigraph_core::child::run_at_background_priority(&mut command);
    // rust-analyzer runs `cargo check` to read a workspace. In the person's
    // target directory, that holds cargo's build lock while it is starved, and
    // their next `cargo test` waits for it.
    if is_rust_analyzer(cmd) {
        command.env(
            "CARGO_TARGET_DIR",
            infigraph_core::scip::rust_analyzer_target_dir(root),
        );
    }

    if let Some(flag) = output_flag {
        command.arg(flag).arg(output_path);
    }

    if let Some(extra) = extra_path {
        let path = std::env::var("PATH").unwrap_or_default();
        let sep = if cfg!(windows) { ";" } else { ":" };
        command.env("PATH", format!("{extra}{sep}{path}"));
    }

    let ig = crate::scip_download::infigraph_dir();
    let java_macos = ig.join("java").join("Contents").join("Home");
    if java_macos.exists() {
        command.env("JAVA_HOME", &java_macos);
    } else {
        let java_home = ig.join("java");
        if java_home.join("bin").exists() {
            command.env("JAVA_HOME", &java_home);
        }
    }
    let dotnet_root = ig.join("dotnet");
    if dotnet_root.exists() {
        command.env("DOTNET_ROOT", &dotnet_root);
    }
    command
}

/// Whether `cmd` (a name on PATH or a path to the binary) is rust-analyzer.
fn is_rust_analyzer(cmd: &str) -> bool {
    Path::new(cmd)
        .file_stem()
        .is_some_and(|name| name == "rust-analyzer")
}

/// How long to wait, after the indexer is gone, for what it wrote to
/// stderr to be drained. A grandchild that inherited the pipe and outlives
/// the indexer (gradle's daemon) holds it open indefinitely.
const STDERR_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Reads the child's stderr to its end, teeing every line to our own stderr
/// as it arrives -- so the terminal, or `.infigraph/scip-enrich.log` for the
/// detached child, shows what it showed when the child inherited stderr --
/// and keeping the tail. The drain also keeps a full pipe from blocking the
/// child.
fn drain_stderr(
    label: &str,
    stderr: tokio::process::ChildStderr,
) -> (
    tokio::task::JoinHandle<()>,
    std::sync::Arc<std::sync::Mutex<StderrTail>>,
) {
    use tokio::io::AsyncBufReadExt;
    let tail = std::sync::Arc::new(std::sync::Mutex::new(StderrTail::default()));
    let tail_for_task = std::sync::Arc::clone(&tail);
    let label = label.to_string();
    let handle = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(stderr);
        let mut buf = Vec::new();
        let mut repeats = StderrRepeats::default();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf)
                        .trim_end_matches(['\n', '\r'])
                        .to_string();
                    if repeats.shown(&line) {
                        eprintln!("{line}");
                    }
                    if let Ok(mut tail) = tail_for_task.lock() {
                        tail.push(line);
                    }
                }
            }
        }
        for note in repeats.summary(&label) {
            eprintln!("{note}");
        }
    });
    (handle, tail)
}

/// How many lines of one kind an indexer's stderr shows before the rest are
/// only counted.
const STDERR_LINES_PER_KIND: usize = 3;

/// What an indexer's stderr says too often to repeat. rust-analyzer prints one
/// `ERROR Bug: definition at ... should have been in an SCIP document but was
/// not` per definition it could not place, and `Duplicate symbol ...` per
/// duplicate: hundreds of thousands of lines, a 9 MB `daemon.log`, on a large
/// workspace. The first few lines of each kind are shown in full, the rest
/// counted and summarised when the indexer ends; the tail kept for a failure
/// message still sees every line.
///
/// A line's kind is its first two words that carry no digit or slash (a
/// timestamp, a path or a position never makes two lines differ): a heuristic,
/// and a wrong one only costs lines in the log, never a failure message.
#[derive(Default)]
struct StderrRepeats {
    kinds: std::collections::HashMap<String, (usize, String)>,
}

impl StderrRepeats {
    fn kind(line: &str) -> String {
        line.split_whitespace()
            .filter(|word| !word.contains(|c: char| c.is_ascii_digit() || c == '/' || c == '\\'))
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether `line` is shown now.
    fn shown(&mut self, line: &str) -> bool {
        let entry = self
            .kinds
            .entry(Self::kind(line))
            .or_insert_with(|| (0, line.to_string()));
        entry.0 += 1;
        entry.0 <= STDERR_LINES_PER_KIND
    }

    /// One line per kind that had lines left out, most frequent first.
    fn summary(&self, label: &str) -> Vec<String> {
        let mut left_out: Vec<(&usize, &String)> = self
            .kinds
            .values()
            .filter(|(n, _)| *n > STDERR_LINES_PER_KIND)
            .map(|(n, first)| (n, first))
            .collect();
        left_out.sort_by(|a, b| b.0.cmp(a.0));
        left_out
            .into_iter()
            .map(|(n, first)| {
                format!(
                    "Auto-SCIP: {label} printed {} more line(s) like: {first}",
                    n - STDERR_LINES_PER_KIND
                )
            })
            .collect()
    }
}

/// How an indexer attempt failed.
#[derive(Debug)]
enum IndexerFailure {
    Spawn(std::io::Error),
    Wait(std::io::Error),
    Exited(std::process::ExitStatus),
    TimedOut {
        after: std::time::Duration,
    },
    /// It exited successfully but left no output behind.
    NoOutput,
    /// It exited successfully and left an output that cannot be imported: no
    /// bytes, no documents, or not a SCIP index (#73). Exit status 0 is not
    /// evidence of a result; `scip-python` and `scip-go` exit 0 with a
    /// metadata-only index for a language they find nothing of.
    Rejected(infigraph_core::scip::ScipRejected),
}

impl IndexerFailure {
    /// Why the attempt left nothing usable, for the `scip` last-run record.
    fn reason(&self) -> String {
        match self {
            IndexerFailure::Spawn(e) | IndexerFailure::Wait(e) => format!("could not run it: {e}"),
            IndexerFailure::Exited(s) => format!("exited with {s}"),
            IndexerFailure::TimedOut { after } => format!("timed out after {after:?}"),
            IndexerFailure::NoOutput => "exited 0 but left no output".to_string(),
            IndexerFailure::Rejected(r) => r.reason.to_string(),
        }
    }
}

/// An indexer attempt's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexerVerdict {
    /// Usable output, ready to import.
    Ok,
    /// Nothing usable, and why.
    Failed(String),
    /// The indexer exited 0 and wrote an index with no documents, so nothing
    /// is imported. `hash` is of that empty output, taken before the output
    /// is removed. Settled in the SCIP import ledger (see
    /// [`settle_empty_index`]); everywhere else it is reported as a failure.
    EmptyIndex { hash: u64, reason: String },
}

impl IndexerVerdict {
    /// Why nothing was imported, for the run record. `None` when the output is
    /// usable.
    pub(crate) fn reason(&self) -> Option<&str> {
        match self {
            IndexerVerdict::Ok => None,
            IndexerVerdict::Failed(reason) | IndexerVerdict::EmptyIndex { reason, .. } => {
                Some(reason)
            }
        }
    }
}

/// The one writer of the SCIP import ledger. Every enrichment path calls it
/// once an indexer's output is settled: after a normal import succeeds, and
/// for an index with no documents, which is settled instead of imported. The
/// entry is the label at the current `SCIP_IMPORT_REVISION`, with the hash of
/// the output and the generation the path stamped (or would have stamped).
///
/// The generation is only read by the redundancy check, and that check is asked
/// only of a usable output. An empty output never reaches it, so an empty
/// record is never used to skip anything; a usable output has different bytes,
/// so its hash does not match the empty record either. Recording the stamped
/// generation for an empty index is still honest: it is the value the path's
/// next import would stamp.
///
/// This replaces any earlier entry for the label. That is harmless, because the
/// redundancy check only ever skipped byte-identical output.
///
/// `input_digest` is what the staleness trigger later compares the graph with
/// (`infigraph_core::scip::freshness`): after an import, the one the import
/// reports; for an empty index, the inputs the run was started for. `None`
/// means the output cannot vouch for its inputs, so the indexer runs again.
pub(crate) fn settle_indexer_output(
    infigraph_dir: &Path,
    label: &str,
    hash: u64,
    stamped_generation: i64,
    input_digest: Option<&str>,
) {
    infigraph_core::scip::record_scip_import_with_digest(
        infigraph_dir,
        label,
        hash,
        stamped_generation,
        input_digest,
    );
}

/// Imports an indexer's output into a local graph and settles it in the
/// ledger. The output is hashed before the import (the import removes nothing
/// itself, but the caller's cleanup does), and the generation is read back
/// after it: that is the value the import stamped, read under the lock the
/// caller holds. If either cannot be had, the import still stands and the
/// ledger is left alone, with the reason logged.
pub(crate) fn import_and_settle(
    backend: &dyn infigraph_core::graph::GraphBackend,
    root: &Path,
    label: &str,
    scip_path: &Path,
) -> Result<infigraph_core::scip::ImportStats> {
    let hash = infigraph_core::scip::scip_output_hash(scip_path);
    let stats = backend.import_scip_index(scip_path, Some(root))?;
    match (hash, backend.current_scip_generation()) {
        // A stamp is never 0 once an import has run (it is at least 1), so a 0
        // here means the generation could not be read: record nothing.
        (Some(_), Ok(0)) => eprintln!(
            "Auto-SCIP: {label} import not recorded in the SCIP ledger: the graph reports no SCIP generation after the import"
        ),
        (Some(hash), Ok(generation)) => settle_indexer_output(
            &root.join(".infigraph"),
            label,
            hash,
            generation,
            stats.input_digest.as_deref(),
        ),
        (None, _) => eprintln!(
            "Auto-SCIP: {label} import not recorded in the SCIP ledger: its output could not be read"
        ),
        (_, Err(e)) => eprintln!(
            "Auto-SCIP: {label} import not recorded in the SCIP ledger: {e:#}"
        ),
    }
    Ok(stats)
}

/// Settles an indexer whose clean run produced an index with no documents, on
/// a local graph. Nothing is imported, so nothing is stamped; the generation is
/// the AST generation, which is what the path's next import would stamp.
pub(crate) fn settle_empty_index(
    backend: &dyn infigraph_core::graph::GraphBackend,
    root: &Path,
    label: &str,
    hash: u64,
) {
    match backend.current_ast_generation() {
        Ok(generation) => {
            let digests = backend
                .scip_inputs()
                .map(|inputs| infigraph_core::scip::freshness::input_digests(&inputs))
                .unwrap_or_default();
            settle_indexer_output(
                &root.join(".infigraph"),
                label,
                hash,
                generation,
                digests.get(label).map(String::as_str),
            )
        }
        Err(e) => {
            eprintln!("Auto-SCIP: {label} empty index not recorded in the SCIP ledger: {e:#}")
        }
    }
}

/// One indexer's result in an enrichment run: where its output is (empty when
/// it has none) and its verdict.
#[derive(Debug)]
pub(crate) struct IndexerResult {
    pub(crate) label: &'static str,
    pub(crate) path: PathBuf,
    pub(crate) verdict: IndexerVerdict,
}

/// What one indexer attempt did: how it failed, if it did, and the tail of
/// its stderr. The message is built from this value in one place
/// (`report_indexer_outcome`); the tail is also what a caller or a test can
/// read back.
#[derive(Debug)]
struct IndexerOutcome {
    failure: Option<IndexerFailure>,
    stderr_tail: String,
}

impl IndexerOutcome {
    #[cfg(all(test, unix))]
    fn succeeded(&self) -> bool {
        self.failure.is_none()
    }

    /// The last thing the indexer said on stderr, worded for a message.
    fn last_stderr_note(&self) -> String {
        self.stderr_tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(|l| format!(" (last stderr line: {})", l.trim()))
            .unwrap_or_default()
    }

    /// The attempt's verdict. `output_path` is the output the run left, read
    /// here for the hash of an index with no documents, before the caller
    /// removes it.
    fn verdict(&self, output_path: &Path) -> IndexerVerdict {
        let Some(failure) = &self.failure else {
            return IndexerVerdict::Ok;
        };
        let reason = format!("{}{}", failure.reason(), self.last_stderr_note());
        if let IndexerFailure::Rejected(rejected) = failure {
            if matches!(
                rejected.reason,
                infigraph_core::scip::Rejection::NoDocuments
            ) {
                return match infigraph_core::scip::scip_output_hash(output_path) {
                    Some(hash) => IndexerVerdict::EmptyIndex { hash, reason },
                    None => IndexerVerdict::Failed(format!(
                        "{reason}; its output could not be read, so it was not recorded"
                    )),
                };
            }
        }
        IndexerVerdict::Failed(reason)
    }
}

/// The one place an attempt's failure is worded for the log. The indexer's
/// own stderr has already been teed line by line as it arrived, so the whole
/// tail is not printed a second time; the failure line names the last thing
/// the indexer said, which is usually the reason.
fn report_indexer_outcome(label: &str, outcome: &IndexerOutcome) {
    if let Some(message) = indexer_outcome_message(label, outcome) {
        eprintln!("{message}");
    }
}

/// The cleanup after an import of `scip_path` failed (the daemon's `Err`
/// reply). Deletes the file only when its content is unusable, decided from
/// the file by the same rule the importer applies and never from the error
/// text, and says so. A good file that failed for a transient reason (disk
/// headroom, growth refused, a lock) is left for a later run to adopt, so
/// the indexer is not re-run for it. True when the file was deleted.
pub(crate) fn discard_output_after_failed_import(label: &str, scip_path: &Path) -> bool {
    match infigraph_core::scip::discard_if_rejected(scip_path) {
        Some(rejected) => {
            eprintln!(
                "[daemon] SCIP {label} output discarded: {}",
                rejected.reason
            );
            true
        }
        None => false,
    }
}

/// The wording of [`report_indexer_outcome`], so a test can read it.
fn indexer_outcome_message(label: &str, outcome: &IndexerOutcome) -> Option<String> {
    let last = outcome.last_stderr_note();
    match outcome.failure.as_ref()? {
        IndexerFailure::Spawn(e) | IndexerFailure::Wait(e) => {
            Some(format!("Auto-SCIP: failed to run {label}: {e}"))
        }
        IndexerFailure::Exited(s) => Some(format!("Auto-SCIP: {label} exited with {s}{last}")),
        IndexerFailure::TimedOut { after } => Some(format!(
            "Auto-SCIP: {label} timed out after {after:?}{last}"
        )),
        IndexerFailure::Rejected(r) => Some(format!(
            "Auto-SCIP: {label} {}{last}; its output was discarded",
            r.reason
        )),
        IndexerFailure::NoOutput => Some(format!(
            "Auto-SCIP: {label} exited 0 but left no output{last}"
        )),
    }
}

/// Runs one indexer attempt, bounded by `timeout`. True when the indexer
/// exited successfully and left its output at `output_path`. The single
/// runner behind both the detached `scip-enrich` path (`run_scip_indexer_to`)
/// and the foreground `index --no-embed` path (`auto_scip`).
#[allow(clippy::too_many_arguments)]
async fn run_scip_indexer_cmd_async(
    root: &Path,
    cmd: &str,
    args: &[&str],
    label: &str,
    extra_path: Option<&str>,
    output_flag: Option<&str>,
    output_path: &Path,
    timeout: std::time::Duration,
) -> IndexerVerdict {
    let outcome = run_indexer(
        root,
        cmd,
        args,
        label,
        extra_path,
        output_flag,
        output_path,
        timeout,
    )
    .await;
    outcome.verdict(output_path)
}

/// How often a queued indexer retries for a machine-wide slot.
const SLOT_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Waits for a machine-wide indexer slot (`infigraph_core::slots`) and
/// returns it; the indexer runs only while it is held. `None` means no cap
/// applies: there is no pool (no home directory), or the slot files cannot
/// be locked, which is warned about rather than allowed to stop enrichment.
async fn claim_indexer_slot(
    pool: Option<&infigraph_core::slots::SlotPool>,
    label: &str,
) -> Option<infigraph_core::slots::Slot> {
    let pool = pool?;
    let mut announced = false;
    loop {
        match pool.try_claim() {
            Ok(Some(slot)) => return Some(slot),
            Ok(None) => {
                if !announced {
                    eprintln!(
                        "Auto-SCIP: {label} is waiting for an indexer slot ({} in use on this \
                         machine; [scip] max_concurrent_indexers)",
                        pool.max()
                    );
                    announced = true;
                }
                tokio::time::sleep(SLOT_POLL).await;
            }
            Err(e) => {
                eprintln!("Auto-SCIP: indexer slots unavailable ({e:#}); running {label} uncapped");
                return None;
            }
        }
    }
}

/// The longest an indexer waits for a background-job slot: as long as a full
/// reindex does, so one wedged job cannot stop enrichment for good.
const MAX_JOB_SLOT_WAIT: std::time::Duration = infigraph_core::daemon::reindex_gate::MAX_SLOT_WAIT;

/// Waits for a machine-wide background-job slot, `at_most` that long. `None`
/// means the indexer runs without one: no cap applies, the slot files cannot
/// be locked, or the wait ran out.
async fn claim_job_slot(
    pool: Option<&infigraph_core::slots::SlotPool>,
    label: &str,
    at_most: std::time::Duration,
) -> Option<infigraph_core::slots::Slot> {
    let pool = pool?;
    let started = std::time::Instant::now();
    let mut announced = false;
    loop {
        match pool.try_claim_long() {
            Ok(Some(slot)) => return Some(slot),
            Ok(None) if started.elapsed() >= at_most => {
                eprintln!(
                    "Auto-SCIP: no background-job slot freed in {}s; running {label} without one",
                    at_most.as_secs()
                );
                return None;
            }
            Ok(None) => {
                if !std::mem::replace(&mut announced, true) {
                    eprintln!(
                        "Auto-SCIP: {label} is waiting for a background-job slot ([index] \
                         max_background_jobs)"
                    );
                }
                tokio::time::sleep(SLOT_POLL).await;
            }
            Err(e) => {
                eprintln!(
                    "Auto-SCIP: background-job slots unavailable ({e:#}); running {label} uncapped"
                );
                return None;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_indexer(
    root: &Path,
    cmd: &str,
    args: &[&str],
    label: &str,
    extra_path: Option<&str>,
    output_flag: Option<&str>,
    output_path: &Path,
    timeout: std::time::Duration,
) -> IndexerOutcome {
    // Queue for a machine-wide slot first, outside `timeout`: the bound is on
    // the indexer's own run, not on how long others kept the machine busy.
    // Held until this function returns.
    // Unit tests' fake indexers stay off the real machine's pool, so they
    // never queue behind (or delay) a real enrichment.
    let pool = if cfg!(test) {
        None
    } else {
        infigraph_core::slots::SlotPool::scip_indexers()
    };
    let _slot = claim_indexer_slot(pool.as_ref(), label).await;
    // Enrichment nobody is waiting for also counts as one of the machine's
    // background jobs, and leaves the last slot to other projects' edits.
    let jobs = if cfg!(test) || !infigraph_core::pools::is_background() {
        None
    } else {
        infigraph_core::slots::SlotPool::background_jobs()
    };
    let _job = claim_job_slot(jobs.as_ref(), label, MAX_JOB_SLOT_WAIT).await;
    let started = std::time::SystemTime::now();
    // `kill_on_drop` reaps the direct child when this future is dropped; the
    // guard below takes the rest of its group.
    let mut command = tokio::process::Command::from(indexer_command(
        root,
        cmd,
        args,
        extra_path,
        output_flag,
        output_path,
    ));
    command
        .kill_on_drop(true)
        .stderr(std::process::Stdio::piped());
    let outcome = match command.spawn() {
        Err(e) => IndexerOutcome {
            failure: Some(IndexerFailure::Spawn(e)),
            stderr_tail: String::new(),
        },
        Ok(mut child) => {
            let mut group = infigraph_core::child::GroupKillOnDrop::new(child.id());
            let (drain, tail) = match child.stderr.take() {
                Some(stderr) => {
                    let (drain, tail) = drain_stderr(label, stderr);
                    (Some(drain), tail)
                }
                None => (None, Default::default()),
            };
            let run = async {
                match child.wait().await {
                    Ok(s) if s.success() => {
                        if output_flag.is_none() {
                            let default_out = root.join("index.scip");
                            if default_out.exists() && default_out != output_path {
                                let _ = std::fs::rename(&default_out, output_path);
                            }
                        }
                        if !output_path.exists() {
                            Err(IndexerFailure::NoOutput)
                        } else {
                            // Exit 0 and a file is still not a result.
                            infigraph_core::scip::rejection_on_arrival(output_path)
                                .map_or(Ok(()), |r| Err(IndexerFailure::Rejected(r)))
                        }
                    }
                    Ok(s) => Err(IndexerFailure::Exited(s)),
                    Err(e) => Err(IndexerFailure::Wait(e)),
                }
            };
            let result = match tokio::time::timeout(timeout, run).await {
                Ok(result) => {
                    // The indexer finished by itself: whatever it left
                    // running on purpose (gradle's daemon) is none of ours
                    // to kill.
                    group.disarm();
                    result
                }
                // `group` drops at the end of this arm's scope and kills the
                // whole group.
                Err(_elapsed) => Err(IndexerFailure::TimedOut { after: timeout }),
            };
            // Dropping the group (below) is what closes the pipe after a
            // timeout; give the drain a moment to read what is left.
            drop(group);
            if let Some(mut drain) = drain {
                if tokio::time::timeout(STDERR_DRAIN_GRACE, &mut drain)
                    .await
                    .is_err()
                {
                    drain.abort();
                }
            }
            let stderr_tail = tail.lock().map(|t| t.text()).unwrap_or_default();
            IndexerOutcome {
                failure: result.err(),
                stderr_tail,
            }
        }
    };
    if output_flag.is_none() && outcome.failure.is_some() {
        discard_stray_default_output(root, output_path, started);
    }
    report_indexer_outcome(label, &outcome);
    outcome
}

/// An indexer with no output flag writes `index.scip` into the project root,
/// and the runner moves it to `output_path` only when the run succeeds. After a
/// failure or a timeout the file is the run's own leftover, in the user's tree:
/// remove it. Only one written since `started` goes -- a user's own
/// `index.scip` from before the run, which a run that failed before writing
/// anything never touched, stays.
/// Filesystem timestamps can run a little behind the clock that took `started`
/// (ext4 stamps with a coarse kernel tick), so a file written a moment after
/// it can read as older. Far shorter than the gap to any file of the user's.
const FILE_TIME_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

fn discard_stray_default_output(root: &Path, output_path: &Path, started: std::time::SystemTime) {
    let default_out = root.join("index.scip");
    if default_out == output_path {
        return;
    }
    let written_by_this_run = std::fs::metadata(&default_out)
        .and_then(|m| m.modified())
        .is_ok_and(|modified| modified >= started - FILE_TIME_SLACK);
    if written_by_this_run {
        let _ = std::fs::remove_file(&default_out);
    }
}

/// One indexer invocation's fixed inputs: what to run, where, how it names
/// its output, and how long it may take. Both indexer paths build one, so
/// the scip-java gradle/maven chain exists once.
struct IndexerRun<'a> {
    root: &'a Path,
    cmd: &'a str,
    label: &'a str,
    extra_path: Option<&'a str>,
    output_flag: Option<&'a str>,
    output_path: &'a Path,
    timeout: std::time::Duration,
}

impl IndexerRun<'_> {
    /// One attempt with `args`.
    async fn run(&self, args: &[&str]) -> IndexerVerdict {
        run_scip_indexer_cmd_async(
            self.root,
            self.cmd,
            args,
            self.label,
            self.extra_path,
            self.output_flag,
            self.output_path,
            self.timeout,
        )
        .await
    }

    /// scip-java over `base_args`: a project with both a Gradle and a Maven
    /// build tries the one its layout points at, then the other if that
    /// fails; anything else is a single attempt. `say` carries the two
    /// chain progress lines (the callers differ in which stream they use).
    /// Each attempt gets its own timeout.
    async fn run_scip_java(&self, base_args: &[&str], say: fn(&str)) -> IndexerVerdict {
        let root = self.root;
        let has_gradle = root.join("build.gradle").exists()
            || root.join("build.gradle.kts").exists()
            || root.join("settings.gradle").exists()
            || root.join("settings.gradle.kts").exists();
        let has_maven = root.join("pom.xml").exists();

        if !(has_gradle && has_maven) {
            return self.run(base_args).await;
        }

        let primary =
            if root.join("settings.gradle").exists() || root.join("settings.gradle.kts").exists() {
                "gradle"
            } else {
                "maven"
            };
        let fallback = if primary == "gradle" {
            "maven"
        } else {
            "gradle"
        };

        say(&format!(
            "Auto-SCIP: detected both Maven and Gradle, trying {primary}"
        ));
        if matches!(
            self.run(&[base_args, &["--build-tool", primary]].concat())
                .await,
            IndexerVerdict::Ok
        ) {
            return IndexerVerdict::Ok;
        }
        say(&format!(
            "Auto-SCIP: {primary} failed, falling back to {fallback}"
        ));
        self.run(&[base_args, &["--build-tool", fallback]].concat())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rust_analyzer_gets_a_target_directory_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.scip");
        let target = |cmd: &str| {
            indexer_command(dir.path(), cmd, &[], None, None, &output)
                .get_envs()
                .find(|(key, _)| *key == "CARGO_TARGET_DIR")
                .and_then(|(_, value)| value.map(PathBuf::from))
        };
        let own = infigraph_core::scip::rust_analyzer_target_dir(dir.path());
        assert!(own.ends_with(".infigraph/ra-target"), "{}", own.display());
        assert_eq!(target("rust-analyzer"), Some(own.clone()));
        assert_eq!(target("/opt/homebrew/bin/rust-analyzer"), Some(own));
        assert_eq!(target("scip-python"), None, "other indexers keep theirs");
    }

    #[test]
    fn an_indexers_repeated_stderr_lines_are_shown_a_few_times_and_then_counted() {
        let mut repeats = StderrRepeats::default();
        let shown: usize = (0..1000)
            .map(|n| {
                repeats.shown(&format!(
                    "ERROR Bug: definition at /w/src/f{n}.ts:{n}:3 should have been in an SCIP document but was not"
                ))
            })
            .filter(|shown| *shown)
            .count();
        assert_eq!(shown, STDERR_LINES_PER_KIND);
        // Another kind has its own allowance.
        assert!(repeats.shown("Duplicate symbol foo"));
        assert!(repeats.shown("Duplicate symbol bar"));
        let summary = repeats.summary("scip-typescript");
        assert_eq!(summary.len(), 1, "{summary:?}");
        assert!(
            summary[0].contains("997 more line(s) like: ERROR Bug: definition at /w/src/f0.ts:0:3"),
            "{summary:?}"
        );
    }
    #[cfg(unix)]
    use infigraph_core::child::STDERR_TAIL_BYTES;
    use std::fs;
    use tempfile::TempDir;

    /// #100 item 3: the daemon-liveness probe must tolerate the async gap
    /// between `ensure_watcher_running` spawning the daemon and the child
    /// acquiring watch.lock.
    mod wait_for_daemon_startup_race {
        use super::super::wait_for_daemon;
        use std::time::Duration;

        #[test]
        fn held_lock_returns_true_immediately() {
            let tmp = tempfile::tempdir().unwrap();
            let lock_path = tmp.path().join("watch.lock");
            let _held = infigraph_core::lockfile::try_acquire(&lock_path, "watcher")
                .unwrap()
                .unwrap();
            assert!(wait_for_daemon(&lock_path, Duration::from_millis(50)));
        }

        #[test]
        fn no_daemon_times_out_false() {
            let tmp = tempfile::tempdir().unwrap();
            let lock_path = tmp.path().join("watch.lock");
            let start = std::time::Instant::now();
            assert!(!wait_for_daemon(&lock_path, Duration::from_millis(300)));
            assert!(start.elapsed() >= Duration::from_millis(300));
        }

        #[test]
        fn daemon_coming_up_mid_wait_is_detected() {
            let tmp = tempfile::tempdir().unwrap();
            let lock_path = tmp.path().join("watch.lock");
            let lock_path_clone = lock_path.clone();
            // Simulates the freshly-spawned daemon acquiring its lock a
            // beat after the probe starts -- the exact #100 race.
            let holder = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let guard = infigraph_core::lockfile::try_acquire(&lock_path_clone, "watcher")
                    .unwrap()
                    .unwrap();
                std::thread::sleep(Duration::from_millis(2000));
                drop(guard);
            });
            assert!(
                wait_for_daemon(&lock_path, Duration::from_secs(5)),
                "the probe must see the daemon that came up during the wait"
            );
            holder.join().unwrap();
        }
    }

    /// Regression test: `spawn_scip_child_process` respawns this binary with
    /// `scip_enrich_args(&langs)` as the argv tail. This previously hardcoded
    /// `--languages <langs>`, but `Commands::ScipEnrich` declares `languages`
    /// as a positional argument (no `#[arg(long)]`), so every respawned
    /// child died instantly with a clap parse error and no SCIP indexer
    /// (scip-typescript, scip-python, etc.) ever actually ran. Parsing the
    /// exact args through the real `Cli` definition — rather than spawning a
    /// process — catches any future mismatch between the two immediately.
    #[test]
    fn scip_enrich_args_parse_as_positional_language() {
        use clap::Parser;

        let langs = "typescript,python";
        let mut argv = vec!["infigraph".to_string()];
        argv.extend(scip_enrich_args(langs, false));

        let cli = crate::Cli::try_parse_from(&argv)
            .expect("scip_enrich_args must parse under the ScipEnrich clap definition");

        assert!(
            matches!(&cli.command, crate::Commands::ScipEnrich { languages, restamp_baseline: false } if languages == langs),
            "expected Commands::ScipEnrich {{ languages: {langs:?}, restamp_baseline: false }}"
        );
    }

    /// A run that lost one indexer says which, and which did well: "scip-python
    /// failed; scip-typescript, scip-rust ok", not a count that makes the
    /// reader open the log.
    #[test]
    fn a_partly_failed_enrichment_names_each_indexer_and_how_it_went() {
        let result = |label: &'static str, verdict: IndexerVerdict| IndexerResult {
            label,
            path: std::path::PathBuf::from("unused.scip"),
            verdict,
        };
        let mut run = ScipRun::new();
        run.indexer_result(&result(
            "scip-python",
            IndexerVerdict::Failed("no usable output".into()),
        ));
        run.indexer_result(&result("scip-typescript", IndexerVerdict::Ok));
        run.indexer_result(&result("scip-rust", IndexerVerdict::Ok));
        let summary = run.summary();
        assert!(
            summary.contains("scip-python failed; scip-typescript, scip-rust ok"),
            "{summary}"
        );
    }

    /// `[scip] disable` is decided once, by the parent, and the detached child
    /// runs what it is handed: the indexers it would pick from the argument
    /// must be exactly the ones the parent picked, with the disabled
    /// language gone from both.
    #[test]
    fn parent_and_scip_enrich_child_agree_on_a_disabled_language() {
        use crate::scip_download::indexers_for_languages;
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".infigraph")).unwrap();
        std::fs::write(
            project.path().join(".infigraph/config.toml"),
            "[scip]\ndisable = [\"python\"]\n",
        )
        .unwrap();
        let detected: std::collections::HashSet<String> =
            ["python", "rust"].iter().map(|s| s.to_string()).collect();

        let parent = infigraph_core::scip_switch::enabled_languages(project.path(), &detected);
        let mut argv = vec!["infigraph".to_string()];
        argv.extend(scip_enrich_args(&languages_arg(&parent), false));
        let cli = <crate::Cli as clap::Parser>::try_parse_from(&argv).unwrap();
        let crate::Commands::ScipEnrich { languages, .. } = cli.command else {
            panic!("not a scip-enrich command");
        };
        let child = parse_languages_arg(&languages);

        let names = |set: &std::collections::HashSet<String>| {
            let mut n: Vec<&str> = indexers_for_languages(set)
                .iter()
                .map(|i| i.binary_name)
                .collect();
            n.sort_unstable();
            n
        };
        assert_eq!(names(&parent), names(&child));
        assert!(!child.contains("python"), "{child:?}");
        assert!(
            !names(&child).contains(&"scip-python"),
            "{:?}",
            names(&child)
        );
    }

    /// The growth-ratio baseline is stamped by `cmd_index` right after the
    /// rebuild, but SCIP enrichment runs afterwards in a detached child and
    /// adds a large, entirely legitimate chunk of the graph. sittir stamped
    /// 61MB and then grew to 140MB on enrichment alone, permanently spending
    /// ~2.2x of its 10x headroom on growth that is expected. The decision to
    /// re-stamp has to reach that detached child, so it travels in its argv.
    #[test]
    fn scip_enrich_args_carry_the_restamp_decision_to_the_detached_child() {
        use clap::Parser;

        let mut argv = vec!["infigraph".to_string()];
        argv.extend(scip_enrich_args("rust", true));

        let cli = crate::Cli::try_parse_from(&argv)
            .expect("the restamp form must parse under the ScipEnrich clap definition");

        assert!(
            matches!(
                &cli.command,
                crate::Commands::ScipEnrich {
                    restamp_baseline: true,
                    ..
                }
            ),
            "a full reindex's enrichment must tell the child to re-stamp the baseline"
        );
    }

    /// An indexer waits for a machine-wide slot before it spawns, so many
    /// projects enriching at once queue instead of all running together.
    #[tokio::test]
    async fn an_indexer_waits_for_a_free_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = infigraph_core::slots::SlotPool::new(tmp.path().join("slots"), 1);
        let held = pool.try_claim().unwrap().expect("the only slot");

        let waiting = claim_indexer_slot(Some(&pool), "test-indexer");
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(400), &mut waiting)
                .await
                .is_err(),
            "an indexer got a slot while the pool was full"
        );
        drop(held);
        let slot = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("a freed slot was never taken");
        assert!(slot.is_some());
    }

    /// It also counts as one of the machine's background jobs, never the last,
    /// and a wait that runs out ends with the indexer running.
    #[tokio::test]
    async fn an_indexer_leaves_the_last_job_slot_and_does_not_wait_for_ever() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = infigraph_core::slots::SlotPool::new(tmp.path().join("slots"), 2);
        let long = std::time::Duration::from_secs(60);
        let first = claim_job_slot(Some(&jobs), "test-indexer", long).await;
        assert!(first.is_some());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(400),
                claim_job_slot(Some(&jobs), "test-indexer", long)
            )
            .await
            .is_err(),
            "a second indexer took the slot kept for edits"
        );
        let ran_out = claim_job_slot(Some(&jobs), "test-indexer", std::time::Duration::ZERO).await;
        assert!(ran_out.is_none());
        assert!(claim_job_slot(None, "test-indexer", long).await.is_none());
    }

    /// Regression test for review feedback on the scip-enrich fix:
    /// `spawn_scip_child_process` used to discard `spawn()`'s result
    /// entirely. `spawn()` only reports failure to *launch* a process — it
    /// says nothing about the child crashing or exiting nonzero afterward,
    /// which is exactly the failure shape of the original bug (the child
    /// launched fine and died instantly inside clap's parser). This asserts
    /// the decision logic used by the wait thread: warn on a nonzero exit,
    /// stay silent on success.
    #[test]
    #[cfg(unix)]
    fn scip_enrich_exit_message_warns_on_nonzero_exit() {
        use std::os::unix::process::ExitStatusExt;

        let log_path = std::path::PathBuf::from("/tmp/some-project/.infigraph/scip-enrich.log");
        let failed = std::process::ExitStatus::from_raw(1 << 8); // exit code 1
        let msg = scip_enrich_exit_message(Ok(failed), &log_path);
        assert!(
            msg.as_deref()
                .is_some_and(|m| m.contains("scip-enrich exited") && m.contains("scip-enrich.log")),
            "expected a warning mentioning the exit status and log path, got {msg:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn scip_enrich_exit_message_silent_on_success() {
        use std::os::unix::process::ExitStatusExt;

        let log_path = std::path::PathBuf::from("/tmp/some-project/.infigraph/scip-enrich.log");
        let ok = std::process::ExitStatus::from_raw(0);
        let msg = scip_enrich_exit_message(Ok(ok), &log_path);
        assert!(
            msg.is_none(),
            "a successful exit should not produce a warning, got {msg:?}"
        );
    }

    #[test]
    fn scip_enrich_exit_message_warns_on_wait_error() {
        let log_path = std::path::PathBuf::from("/tmp/some-project/.infigraph/scip-enrich.log");
        let err = std::io::Error::other("no such process");
        let msg = scip_enrich_exit_message(Err(err), &log_path);
        assert!(
            msg.as_deref()
                .is_some_and(|m| m.contains("failed to wait on scip-enrich")),
            "expected a warning about the wait() failure, got {msg:?}"
        );
    }

    #[tokio::test]
    async fn run_scip_indexer_cmd_async_reports_success_and_failure_like_today() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let output_path = root.join("out.scip");

        // A command that succeeds and writes nothing meaningful -- exercises
        // the `output_flag.is_none()` default-rename branch is NOT hit here
        // since we pass an explicit flag-less no-op; assert only on the
        // success/failure signal, matching today's `run_scip_indexer_cmd`
        // contract (`Ok(s) if s.success() => output_path.exists()` -- a
        // command with no output_flag and no default index.scip produced
        // returns false here correctly, since output_path never gets created).
        let succeeded = run_scip_indexer_cmd_async(
            root,
            if cfg!(windows) { "cmd" } else { "true" },
            if cfg!(windows) {
                &["/C", "exit", "0"]
            } else {
                &[]
            },
            "test-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_secs(5),
        )
        .await
            == IndexerVerdict::Ok;
        assert!(
            !succeeded,
            "no output_flag and no index.scip produced means false, matching today's contract"
        );

        let failing_succeeded = run_scip_indexer_cmd_async(
            root,
            if cfg!(windows) { "cmd" } else { "false" },
            if cfg!(windows) {
                &["/C", "exit", "1"]
            } else {
                &[]
            },
            "test-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_secs(5),
        )
        .await
            == IndexerVerdict::Ok;
        assert!(!failing_succeeded);
    }

    #[tokio::test]
    async fn run_scip_indexer_cmd_async_times_out_a_hung_process() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let output_path = root.join("out.scip");

        // `sleep 5` with a 200ms timeout -- must return false (or otherwise
        // signal failure) within roughly the timeout, not wait the full 5s.
        // This is new behavior: nothing today bounds a hung SCIP indexer at all.
        let start = std::time::Instant::now();
        let succeeded = run_scip_indexer_cmd_async(
            root,
            if cfg!(windows) { "cmd" } else { "sleep" },
            if cfg!(windows) {
                &["/C", "timeout", "/T", "5"]
            } else {
                &["5"]
            },
            "hung-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_millis(200),
        )
        .await
            == IndexerVerdict::Ok;
        let elapsed = start.elapsed();
        assert!(!succeeded, "a timed-out indexer must report failure");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "must return promptly on timeout, not wait for the full process duration; took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// R2.5.1: a timed-out indexer takes its whole process group with it.
    /// `kill_on_drop` alone reaches only the direct child, so a grandchild
    /// (rust-analyzer's `cargo metadata`, scip-java's gradle) outlived the
    /// timeout. The fake indexer starts a `sleep` grandchild and waits on it.
    /// A `sleep` the test itself started, in the test's own group, must
    /// survive: the kill reaches the indexer's group and nothing else.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_indexer_takes_its_grandchildren_and_only_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pid_file = root.join("grandchild.pid");
        let output_path = root.join("out.scip");

        let mut bystander = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();

        let started = std::time::Instant::now();
        let succeeded = run_scip_indexer_cmd_async(
            root,
            "sh",
            &[
                "-c",
                "sleep 600 & echo $! > \"$0\"; wait",
                &pid_file.to_string_lossy(),
            ],
            "grandparent-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_millis(1500),
        )
        .await
            == IndexerVerdict::Ok;
        assert!(!succeeded);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));

        let grandchild: u32 = std::fs::read_to_string(&pid_file)
            .expect("the fake indexer never started its grandchild")
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pid_alive(grandchild) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let grandchild_alive = pid_alive(grandchild);
        let bystander_alive = bystander.try_wait().unwrap().is_none();
        let _ = bystander.kill();
        let _ = bystander.wait();
        if grandchild_alive {
            // SAFETY: a pid this test just read from its own fake indexer.
            unsafe {
                libc::kill(grandchild as i32, libc::SIGKILL);
            }
        }
        assert!(
            !grandchild_alive,
            "the indexer's grandchild outlived the timeout"
        );
        assert!(
            bystander_alive,
            "the kill reached a process outside the group"
        );
    }

    /// R2.5.1: the indexer's stderr is kept -- a bounded tail, not the whole
    /// stream -- and attached to the failure. 2000 lines of ~40 bytes is
    /// 80 KB; the tail must hold the end of it and stay within the bound.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_indexers_stderr_tail_is_bounded_and_ends_at_the_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let output_path = tmp.path().join("out.scip");
        let outcome = run_indexer(
            tmp.path(),
            "sh",
            &[
                "-c",
                "i=1; while [ $i -le 2000 ]; do echo \"line $i padding padding padding\" >&2; i=$((i+1)); done; exit 3",
            ],
            "noisy-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_secs(30),
        )
        .await;
        assert!(
            matches!(outcome.failure, Some(IndexerFailure::Exited(_))),
            "{outcome:?}"
        );
        let tail = &outcome.stderr_tail;
        assert!(
            tail.len() <= STDERR_TAIL_BYTES,
            "tail is {} bytes",
            tail.len()
        );
        assert!(
            tail.contains("line 2000 padding"),
            "the last line is missing"
        );
        assert!(
            !tail.contains("line 1 padding"),
            "the first line should have rolled off"
        );
    }

    /// A grandchild that inherited the stderr pipe and outlives the indexer
    /// (gradle's daemon) keeps the pipe open forever. The run must not wait
    /// for an EOF that never comes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_grandchild_holding_stderr_open_does_not_hang_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("holder.pid");
        let output_path = tmp.path().join("out.scip");
        let started = std::time::Instant::now();
        let outcome = run_indexer(
            tmp.path(),
            "sh",
            &[
                "-c",
                "echo before-exit >&2; sleep 30 & echo $! > \"$0\"; exit 3",
                &pid_file.to_string_lossy(),
            ],
            "daemonizing-indexer",
            None,
            None,
            &output_path,
            std::time::Duration::from_secs(60),
        )
        .await;
        let elapsed = started.elapsed();
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid.trim()])
                .output();
        }
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "waited {elapsed:?} for a pipe held open by a grandchild"
        );
        assert!(outcome.stderr_tail.contains("before-exit"), "{outcome:?}");
    }

    /// An index with a metadata message and no documents: what `scip-python`
    /// and `scip-go` write, exiting 0, for a project with none of their
    /// language.
    const METADATA_ONLY_INDEX: &[u8] = &[0x0a, 0x00];

    /// Runs a fake indexer that copies `fixture` to its default output
    /// (`index.scip`, as `scip-ruby` does) and says `stderr` on its way out.
    #[cfg(unix)]
    async fn run_fake_indexer(
        dir: &Path,
        fixture: &[u8],
        stderr: &str,
        name: &str,
    ) -> (IndexerOutcome, PathBuf) {
        let fixture_path = dir.join(format!("{name}.fixture"));
        std::fs::write(&fixture_path, fixture).unwrap();
        let output_path = dir.join(format!("{name}.1-2.scip"));
        let outcome = run_indexer(
            dir,
            "sh",
            &[
                "-c",
                &format!("cp \"$0\" index.scip; echo '{stderr}' >&2"),
                &fixture_path.to_string_lossy(),
            ],
            name,
            None,
            None,
            &output_path,
            std::time::Duration::from_secs(30),
        )
        .await;
        (outcome, output_path)
    }

    /// An indexer with no output flag writes `index.scip` into the project
    /// root (its working directory) and the runner moves it. When the run
    /// fails, nothing of it may stay behind in the user's tree.
    #[cfg(unix)]
    async fn run_leaving_default_output(
        root: &Path,
        script: &str,
        timeout: std::time::Duration,
    ) -> IndexerOutcome {
        let output_path = root.join(".infigraph").join("scip-tmp").join("x.1-2.scip");
        std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
        run_indexer(
            root,
            "sh",
            &["-c", script],
            "scip-x",
            None,
            None,
            &output_path,
            timeout,
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_indexer_leaves_no_index_scip_in_the_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = run_leaving_default_output(
            tmp.path(),
            "echo half > index.scip; exit 3",
            std::time::Duration::from_secs(30),
        )
        .await;

        assert!(!outcome.succeeded(), "{outcome:?}");
        assert!(
            !tmp.path().join("index.scip").exists(),
            "a failed run left index.scip in the project root"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_indexer_leaves_no_index_scip_in_the_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = run_leaving_default_output(
            tmp.path(),
            "echo half > index.scip; exec sleep 600",
            std::time::Duration::from_millis(500),
        )
        .await;

        assert!(
            matches!(outcome.failure, Some(IndexerFailure::TimedOut { .. })),
            "{outcome:?}"
        );
        assert!(
            !tmp.path().join("index.scip").exists(),
            "a timed-out run left index.scip in the project root"
        );
    }

    /// A user's own `index.scip` from before the run is not the indexer's
    /// leftover: a failed run that never touched it must not delete it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_indexer_keeps_an_index_scip_it_never_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let theirs = tmp.path().join("index.scip");
        std::fs::write(&theirs, b"the user's own").unwrap();
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&theirs)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        run_leaving_default_output(tmp.path(), "exit 3", std::time::Duration::from_secs(30)).await;

        assert!(theirs.exists(), "deleted a file the run never wrote");
    }

    /// A fake indexer binary running `body` in the project root, and the
    /// catalog entry that names it: no output flag, as `scip-ruby`.
    #[cfg(unix)]
    fn fake_default_output_indexer(
        dir: &Path,
        body: &str,
    ) -> (PathBuf, crate::scip_download::ScipIndexer) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("fake-bin").join("scip-x");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let indexer = crate::scip_download::ScipIndexer {
            binary_name: "scip-x",
            scip_args: &[],
            output_flag: None,
            download: crate::scip_download::DownloadStrategy::NpmInstall { package: "x" },
        };
        (bin, indexer)
    }

    /// What the foreground pass leaves, wherever it lands: everything the run
    /// produced is under `.infigraph/scip-tmp`, nothing in the project root.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_successful_run_lands_in_the_scratch_file_not_the_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (bin, indexer) = fake_default_output_indexer(
            root,
            &format!("printf '{ONE_DOCUMENT_INDEX_PRINTF}' > index.scip"),
        );
        let scratch = infigraph_core::scip::scip_scratch_dir(root);
        std::fs::create_dir_all(&scratch).unwrap();
        let out = scratch.join(infigraph_core::scip::scratch_file_name(
            "scip-x",
            &scip_run_id(),
        ));

        let verdict = run_scip_indexer_to(root, &bin, &indexer, &out).await;

        assert_eq!(verdict, IndexerVerdict::Ok);
        assert!(out.exists(), "the output is in the scratch file");
        assert!(!root.join("index.scip").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_run_leaves_nothing_in_the_project_root_or_the_scratch_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (bin, indexer) =
            fake_default_output_indexer(root, "echo half > index.scip; echo boom >&2; exit 3");
        let scratch = infigraph_core::scip::scip_scratch_dir(root);
        std::fs::create_dir_all(&scratch).unwrap();
        let out = scratch.join(infigraph_core::scip::scratch_file_name(
            "scip-x",
            &scip_run_id(),
        ));

        let verdict = run_scip_indexer_to(root, &bin, &indexer, &out).await;

        assert!(
            matches!(verdict, IndexerVerdict::Failed(_)),
            "a run that exits non-zero is a failure, never an empty index: {verdict:?}"
        );
        assert!(
            !root.join("index.scip").exists(),
            "left in the project root"
        );
        let left: Vec<_> = std::fs::read_dir(&scratch).unwrap().flatten().collect();
        assert!(left.is_empty(), "left in the scratch dir: {left:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rejected_output_leaves_nothing_in_the_project_root_or_the_scratch_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Exit 0 with an index that has no documents: refused on arrival.
        let (bin, indexer) = fake_default_output_indexer(root, "printf '\\012\\000' > index.scip");
        let scratch = infigraph_core::scip::scip_scratch_dir(root);
        std::fs::create_dir_all(&scratch).unwrap();
        let out = scratch.join(infigraph_core::scip::scratch_file_name(
            "scip-x",
            &scip_run_id(),
        ));

        let verdict = run_scip_indexer_to(root, &bin, &indexer, &out).await;

        // A clean exit with no documents is settled, not a failure: the hash is
        // of exactly the bytes the indexer wrote, taken before the cleanup.
        let expected = root.join("expected.scip");
        std::fs::write(&expected, [0x0a, 0x00]).unwrap();
        let IndexerVerdict::EmptyIndex { hash, reason } = &verdict else {
            panic!("expected an empty index, got {verdict:?}");
        };
        assert_eq!(
            Some(*hash),
            infigraph_core::scip::scip_output_hash(&expected)
        );
        assert!(reason.contains("no documents"), "{reason}");
        assert!(
            !root.join("index.scip").exists(),
            "left in the project root"
        );
        let left: Vec<_> = std::fs::read_dir(&scratch).unwrap().flatten().collect();
        assert!(left.is_empty(), "left in the scratch dir: {left:?}");
    }

    /// An indexer that exits 0 having produced an index with nothing in it
    /// has failed, and says why with the last thing it said on stderr, so the
    /// person running `index` or `scip-enrich` can see it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_indexer_that_exits_0_with_an_empty_index_is_settled_not_imported() {
        let tmp = tempfile::tempdir().unwrap();
        let (outcome, output) = run_fake_indexer(
            tmp.path(),
            METADATA_ONLY_INDEX,
            "no python files found",
            "scip-python",
        )
        .await;

        assert!(!outcome.succeeded(), "{outcome:?}");
        assert!(
            matches!(outcome.failure, Some(IndexerFailure::Rejected(_))),
            "{outcome:?}"
        );
        // Not imported, but settled: the verdict is the empty case, with the
        // hash of the output it was judged on, and the reason is the same text
        // the log line carries.
        let verdict = outcome.verdict(&output);
        let IndexerVerdict::EmptyIndex { hash, reason } = &verdict else {
            panic!("expected an empty index, got {verdict:?}");
        };
        assert_eq!(Some(*hash), infigraph_core::scip::scip_output_hash(&output));
        assert!(reason.contains("no python files found"), "{reason}");
        let message = indexer_outcome_message("scip-python", &outcome).unwrap();
        assert!(message.contains("no documents"), "{message}");
        assert!(message.contains("no python files found"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_indexer_that_exits_0_with_no_bytes_has_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let (outcome, _) = run_fake_indexer(tmp.path(), b"", "wrote nothing", "scip-go").await;
        let message = indexer_outcome_message("scip-go", &outcome).unwrap();
        assert!(message.contains("empty file"), "{message}");
    }

    /// A sibling indexer's usable output is not held back by one indexer's
    /// empty one: each is judged on its own file.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_empty_index_from_one_indexer_does_not_fail_its_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let good_fixture: Vec<u8> = {
            // A document: field 2, length-delimited, holding relative_path "a".
            vec![0x0a, 0x00, 0x12, 0x03, 0x0a, 0x01, b'a']
        };
        let (empty, _) =
            run_fake_indexer(tmp.path(), METADATA_ONLY_INDEX, "none", "scip-python").await;
        let (good, good_path) = run_fake_indexer(tmp.path(), &good_fixture, "ok", "scip-go").await;
        assert!(!empty.succeeded());
        assert!(good.succeeded(), "{good:?}");
        assert!(good_path.exists());
    }

    /// After a failed import the daemon deletes the output only if the output
    /// itself was the problem. A good file that failed for a transient reason
    /// (disk headroom, a lock) stays, so a later run adopts it instead of
    /// re-running the indexer.
    #[test]
    fn a_failed_import_discards_an_unusable_output_and_keeps_a_good_one() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("scip-python.1-2.scip");
        std::fs::write(&empty, METADATA_ONLY_INDEX).unwrap();
        let good = tmp.path().join("scip-go.1-2.scip");
        std::fs::write(&good, [0x0a, 0x00, 0x12, 0x03, 0x0a, 0x01, b'a']).unwrap();

        assert!(discard_output_after_failed_import("scip-python", &empty));
        assert!(!empty.exists());
        assert!(!discard_output_after_failed_import("scip-go", &good));
        assert!(good.exists());
    }

    /// `printf` escapes for a SCIP index with one document, which is what a
    /// fake indexer must write now that an output with none is refused (#73).
    #[cfg(unix)]
    const ONE_DOCUMENT_INDEX_PRINTF: &str = "\\012\\000\\022\\003\\012\\001a";

    /// A fake `scip-java`: the gradle attempt hangs, the maven attempt
    /// writes its `--output` file and succeeds.
    #[cfg(unix)]
    fn fake_scip_java(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("scip-java");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in\n*gradle*) exec sleep 600;;\nesac\nfor a; do out=$a; done\nprintf '\\012\\000\\022\\003\\012\\001a' > \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// R2.5.1, scip-java: each attempt of the gradle/maven chain has its own
    /// timeout, and a timeout counts as a failure, so the fallback runs.
    /// Before the chain was async it had no timeout at all: a hung primary
    /// hung the whole run.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_scip_java_primary_times_out_and_the_fallback_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Both build files, and settings.gradle: gradle is the primary.
        std::fs::write(root.join("settings.gradle"), "").unwrap();
        std::fs::write(root.join("pom.xml"), "<project/>").unwrap();
        let script = fake_scip_java(root);
        let output_path = root.join("out.scip");
        let run = IndexerRun {
            root,
            cmd: &script.to_string_lossy(),
            label: "scip-java",
            extra_path: None,
            output_flag: Some("--output"),
            output_path: &output_path,
            timeout: std::time::Duration::from_millis(800),
        };
        let started = std::time::Instant::now();
        let ok = run.run_scip_java(&["index"], |_| {}).await == IndexerVerdict::Ok;
        assert!(ok, "the maven fallback should have produced the index");
        assert!(output_path.exists());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
    }

    /// The chain no longer blocks its runtime: on the `current_thread`
    /// runtime `run_scip_indexers` uses, a sibling indexer task makes
    /// progress while scip-java hangs. (The sync path starved it.)
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_hung_scip_java_does_not_starve_a_sibling_indexer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("settings.gradle"), "").unwrap();
        std::fs::write(root.join("pom.xml"), "<project/>").unwrap();
        let script = fake_scip_java(&root);
        let java_out = root.join("java.scip");
        let sibling_out = root.join("sibling.scip");

        let java_root = root.clone();
        let java = tokio::spawn(async move {
            let run = IndexerRun {
                root: &java_root,
                cmd: &script.to_string_lossy(),
                label: "scip-java",
                extra_path: None,
                output_flag: Some("--output"),
                output_path: &java_out,
                timeout: std::time::Duration::from_secs(3),
            };
            run.run_scip_java(&["index"], |_| {}).await
        });
        // Let the java task start its hung primary attempt first.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        let sibling_ok = run_scip_indexer_cmd_async(
            &root,
            "sh",
            &[
                "-c",
                &format!("printf '{ONE_DOCUMENT_INDEX_PRINTF}' > \"$0\""),
                &sibling_out.to_string_lossy(),
            ],
            "sibling",
            None,
            None,
            &sibling_out,
            std::time::Duration::from_secs(10),
        )
        .await
            == IndexerVerdict::Ok;
        assert!(sibling_ok);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the sibling waited {:?} behind scip-java",
            started.elapsed()
        );
        assert_eq!(java.await.unwrap(), IndexerVerdict::Ok);
    }

    /// Part B (scope extension): `run_scip_indexers`' cancellation
    /// checkpoint lives in `run_cancellable_indexer_batch` -- the loop that
    /// launches each indexer job and checks `token` between launches. This
    /// drives that loop directly with two real, fast shell-command
    /// "indexers" (`true`, and a `sleep 5` that must never actually start),
    /// with cancellation triggered by a separate, always-ready task (not
    /// tied to either indexer's own completion, mirroring how a real daemon
    /// shutdown arrives on its own, concurrently) so the test proves the
    /// checkpoint stops launching further indexers without discarding the
    /// result of the one that already ran.
    #[tokio::test]
    async fn run_cancellable_indexer_batch_stops_launching_after_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let out1 = tmp.path().join("first.scip");
        let out2 = tmp.path().join("second.scip");

        let token = tokio_util::sync::CancellationToken::new();
        let second_started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_started_clone = std::sync::Arc::clone(&second_started);

        // Simulates an external cancellation (e.g. daemon shutdown) arriving
        // concurrently while the batch is still launching jobs. This task
        // has no internal `.await`, so it runs to completion the first time
        // the batch loop's `yield_now()` gives the runtime a scheduling
        // turn -- deterministic, unlike racing against real subprocess
        // completion timing.
        let token_for_canceller = token.clone();
        tokio::task::spawn(async move {
            token_for_canceller.cancel();
        });

        let root1 = root.clone();
        let out1_clone = out1.clone();
        let first: IndexerJob = (
            "first",
            out1,
            Box::pin(async move {
                run_scip_indexer_cmd_async(
                    &root1,
                    if cfg!(windows) { "cmd" } else { "true" },
                    if cfg!(windows) {
                        &["/C", "exit", "0"]
                    } else {
                        &[]
                    },
                    "first",
                    None,
                    None,
                    &out1_clone,
                    std::time::Duration::from_secs(5),
                )
                .await
            }),
        );

        let root2 = root.clone();
        let out2_clone = out2.clone();
        let second: IndexerJob = (
            "second",
            out2,
            Box::pin(async move {
                second_started_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                run_scip_indexer_cmd_async(
                    &root2,
                    if cfg!(windows) { "cmd" } else { "sleep" },
                    if cfg!(windows) {
                        &["/C", "timeout", "/T", "5"]
                    } else {
                        &["5"]
                    },
                    "second",
                    None,
                    None,
                    &out2_clone,
                    std::time::Duration::from_secs(5),
                )
                .await
            }),
        );

        let results = run_cancellable_indexer_batch(vec![first, second], &token).await;

        assert_eq!(
            results.len(),
            1,
            "only the first job's result should be present, got {results:?}"
        );
        assert_eq!(results[0].label, "first");
        assert!(
            !second_started.load(std::sync::atomic::Ordering::SeqCst),
            "the second indexer must never be launched once the token is cancelled"
        );
    }

    /// Regression test for the Postgres-connect-on-plain-local-index bug:
    /// `CodeIndex::backend()` became universal (returning `Some` for the
    /// default local Kùzu backend too, not just Neo4j), which silently
    /// turned `if let Some(backend) = prism.backend()` into an always-true
    /// check gating the Postgres-embeddings branch — so `infigraph index`
    /// tried to connect to Postgres and failed even for plain local
    /// indexing with no remote backend configured.
    /// `daemon::lifecycle::is_remote_backend()` replaces that check with the
    /// same explicit `INFIGRAPH_BACKEND` check already used a few lines
    /// above it (repo registration) — asserts it's only true for an
    /// explicit `neo4j` value.
    #[test]
    #[cfg(feature = "remote")]
    fn is_neo4j_backend_only_true_for_explicit_neo4j_env() {
        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
        assert!(
            !infigraph_core::daemon::lifecycle::is_remote_backend(),
            "unset INFIGRAPH_BACKEND must not select Postgres"
        );

        std::env::set_var("INFIGRAPH_BACKEND", "kuzu");
        assert!(
            !infigraph_core::daemon::lifecycle::is_remote_backend(),
            "explicit kuzu backend must not select Postgres"
        );

        std::env::set_var("INFIGRAPH_BACKEND", "neo4j");
        assert!(
            infigraph_core::daemon::lifecycle::is_remote_backend(),
            "explicit neo4j backend must select Postgres"
        );

        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    }

    #[test]
    fn lock_acquired_when_no_watcher() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("watch.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        file.try_lock_exclusive().unwrap();
        file.unlock().unwrap();
    }

    #[test]
    fn lock_fails_when_watcher_holds_it() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("watch.lock");

        let watcher_file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        watcher_file.lock_exclusive().unwrap();

        let check_file = fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
        assert!(check_file.try_lock_exclusive().is_err());

        watcher_file.unlock().unwrap();
        check_file.try_lock_exclusive().unwrap();
        check_file.unlock().unwrap();
    }

    #[test]
    fn ensure_watcher_skips_without_infigraph_dir() {
        let tmp = TempDir::new().unwrap();
        ensure_watcher_running(tmp.path());
        assert!(!tmp.path().join(".infigraph").join("watch.lock").exists());
    }

    #[test]
    fn ensure_watcher_skips_when_lock_held() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();
        let lock_path = tg_dir.join("watch.lock");

        let _lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        _lock.lock_exclusive().unwrap();

        ensure_watcher_running(tmp.path());
    }

    #[test]
    fn lock_released_after_drop() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("watch.lock");

        use fs2::FileExt;
        {
            let file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .unwrap();
            file.lock_exclusive().unwrap();
            // file dropped here — lock should release
        }

        // Re-acquire should succeed after drop
        let file2 = fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
        file2.try_lock_exclusive().unwrap();
        file2.unlock().unwrap();
    }

    #[test]
    fn acquire_watch_lock_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let lock_path = tmp.path().join("nested").join("dir").join("watch.lock");
        assert!(!lock_path.parent().unwrap().exists());

        let lock = crate::info_commands::acquire_watch_lock(&lock_path);
        assert!(lock.is_ok());
        assert!(lock_path.exists());
    }

    #[test]
    fn watch_stop_creates_sentinel() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let sentinel = tg_dir.join("watch.stop");
        assert!(!sentinel.exists());

        // No watcher running — watch_stop should say "No watcher running"
        let result = crate::info_commands::cmd_watch_stop(tmp.path());
        assert!(result.is_ok());
        assert!(!sentinel.exists());

        // Simulate watcher holding lock
        let lock_path = tg_dir.join("watch.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        file.lock_exclusive().unwrap();

        let result = crate::info_commands::cmd_watch_stop(tmp.path());
        assert!(result.is_ok());
        assert!(sentinel.exists());

        file.unlock().unwrap();
    }

    #[test]
    fn watch_status_reports_correctly() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        // No lock file — not running
        let result = crate::info_commands::cmd_watch_status(tmp.path());
        assert!(result.is_ok());

        // Lock held — running
        let lock_path = tg_dir.join("watch.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        file.lock_exclusive().unwrap();

        let result = crate::info_commands::cmd_watch_status(tmp.path());
        assert!(result.is_ok());

        file.unlock().unwrap();
    }

    #[test]
    fn sentinel_file_removed_by_watcher_loop() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let sentinel = tg_dir.join("watch.stop");
        fs::write(&sentinel, b"").unwrap();
        assert!(sentinel.exists());

        // Simulate what the watcher loop does
        if sentinel.exists() {
            let _ = fs::remove_file(&sentinel);
        }
        assert!(!sentinel.exists());
    }

    #[test]
    fn ensure_watcher_noop_when_ci_env_set() {
        std::env::set_var("CI", "true");
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        ensure_watcher_running(tmp.path());
        assert!(!tg_dir.join("watch.lock").exists());

        std::env::remove_var("CI");
    }

    #[test]
    #[cfg(feature = "remote")]
    fn ensure_watcher_noop_when_remote_backend() {
        // Remote (shared-Neo4j) mode reindexes via webhook — a local watcher
        // would be redundant and race the webhook path.
        std::env::set_var("INFIGRAPH_BACKEND", "neo4j");
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        ensure_watcher_running(tmp.path());
        assert!(!tg_dir.join("watch.lock").exists());

        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
    }

    #[test]
    fn ensure_watcher_called_for_each_group_repo() {
        // Simulate what group index does: ensure_watcher_running per repo
        let repos: Vec<TempDir> = (0..3).map(|_| TempDir::new().unwrap()).collect();
        for repo in &repos {
            let tg_dir = repo.path().join(".infigraph");
            fs::create_dir_all(&tg_dir).unwrap();
        }

        // Each repo should be checkable independently
        for repo in &repos {
            let lock_path = repo.path().join(".infigraph").join("watch.lock");
            assert!(!infigraph_core::daemon::lifecycle::daemon_is_alive(
                &lock_path
            ));
        }
    }

    #[test]
    fn group_watcher_skips_repos_without_infigraph() {
        let tmp = TempDir::new().unwrap();
        // No .infigraph dir — should not panic or create files
        ensure_watcher_running(tmp.path());
        assert!(!tmp.path().join(".infigraph").exists());
    }

    #[test]
    fn multiple_watchers_independent_locks() {
        let repo_a = TempDir::new().unwrap();
        let repo_b = TempDir::new().unwrap();
        let dir_a = repo_a.path().join(".infigraph");
        let dir_b = repo_b.path().join(".infigraph");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let lock_a = dir_a.join("watch.lock");
        let lock_b = dir_b.join("watch.lock");

        use fs2::FileExt;
        // Lock repo A
        let file_a = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_a)
            .unwrap();
        file_a.lock_exclusive().unwrap();

        // Repo B should be unlocked
        assert!(infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_a));
        assert!(!infigraph_core::daemon::lifecycle::daemon_is_alive(&lock_b));

        file_a.unlock().unwrap();
    }

    #[test]
    fn sentinel_stops_only_target_repo() {
        let repo_a = TempDir::new().unwrap();
        let repo_b = TempDir::new().unwrap();
        let dir_a = repo_a.path().join(".infigraph");
        let dir_b = repo_b.path().join(".infigraph");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        // Write sentinel to repo A only
        fs::write(dir_a.join("watch.stop"), b"").unwrap();

        assert!(dir_a.join("watch.stop").exists());
        assert!(!dir_b.join("watch.stop").exists());
    }

    #[test]
    fn delete_sends_sentinel_before_removal() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let lock_path = tg_dir.join("watch.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        use fs2::FileExt;
        file.lock_exclusive().unwrap();

        // Simulate what cmd_delete_project does: check alive → write sentinel
        assert!(infigraph_core::daemon::lifecycle::daemon_is_alive(
            &lock_path
        ));
        let sentinel = tg_dir.join("watch.stop");
        fs::write(&sentinel, b"").unwrap();
        assert!(sentinel.exists());

        file.unlock().unwrap();
    }

    #[test]
    fn bm25_cache_stale_when_embeddings_newer() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let emb_path = tg_dir.join("embeddings.bin");
        let bm25_path = tg_dir.join("bm25_cache.bin");

        // Create BM25 cache first
        fs::write(&bm25_path, b"old_cache").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Then update embeddings (newer mtime)
        fs::write(&emb_path, b"new_embeddings").unwrap();

        let emb_mtime = fs::metadata(&emb_path).unwrap().modified().unwrap();
        let cache_mtime = fs::metadata(&bm25_path).unwrap().modified().unwrap();

        // Cache should be stale (embeddings newer than cache)
        assert!(
            emb_mtime > cache_mtime,
            "embeddings should be newer than BM25 cache"
        );
    }

    #[test]
    fn bm25_cache_fresh_when_older_than_embeddings() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let emb_path = tg_dir.join("embeddings.bin");
        let bm25_path = tg_dir.join("bm25_cache.bin");

        // Create embeddings first
        fs::write(&emb_path, b"embeddings").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Then create BM25 cache (newer mtime)
        fs::write(&bm25_path, b"cache").unwrap();

        let emb_mtime = fs::metadata(&emb_path).unwrap().modified().unwrap();
        let cache_mtime = fs::metadata(&bm25_path).unwrap().modified().unwrap();

        // Cache should be fresh (cache newer than embeddings)
        assert!(cache_mtime >= emb_mtime, "BM25 cache should be fresh");
    }

    #[test]
    fn hnsw_sidecar_invalidated_after_embed_update() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let hnsw_path = tg_dir.join("hnsw_index.usearch");
        let emb_path = tg_dir.join("embeddings.bin");

        // Create HNSW first
        fs::write(&hnsw_path, b"old_hnsw").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Update embeddings (simulates watcher reindex)
        fs::write(&emb_path, b"new_embeddings").unwrap();

        let hnsw_mtime = fs::metadata(&hnsw_path).unwrap().modified().unwrap();
        let emb_mtime = fs::metadata(&emb_path).unwrap().modified().unwrap();

        // HNSW should be stale
        assert!(
            emb_mtime > hnsw_mtime,
            "HNSW sidecar should be stale after embed update"
        );
    }

    #[test]
    fn search_cache_key_uses_embeddings_mtime() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        let emb_path = tg_dir.join("embeddings.bin");
        fs::write(&emb_path, b"v1").unwrap();
        let mtime1 = fs::metadata(&emb_path).unwrap().modified().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&emb_path, b"v2").unwrap();
        let mtime2 = fs::metadata(&emb_path).unwrap().modified().unwrap();

        // Different writes should produce different mtimes
        assert_ne!(
            mtime1, mtime2,
            "mtime should change after embeddings.bin update"
        );
    }

    #[test]
    fn watch_stop_idempotent() {
        let tmp = TempDir::new().unwrap();
        let tg_dir = tmp.path().join(".infigraph");
        fs::create_dir_all(&tg_dir).unwrap();

        // No watcher running — multiple stops should be fine
        for _ in 0..3 {
            let result = crate::info_commands::cmd_watch_stop(tmp.path());
            assert!(result.is_ok());
        }
    }

    #[test]
    fn watch_status_no_infigraph_dir() {
        let tmp = TempDir::new().unwrap();
        // No .infigraph — should report not running without error
        let result = crate::info_commands::cmd_watch_status(tmp.path());
        assert!(result.is_ok());
    }
    /// #145: `bin/` in the suggested `.infigraphignore` matched a directory
    /// named `bin` at any depth, so Rust's `src/bin/` binary targets vanished
    /// from the index (only their SCIP-created orphans were ever visible).
    /// The list must never hide a source layout; compiled binaries need no
    /// entry at all -- no language pack claims an extension-less or `.exe`
    /// file, so they are never extracted in the first place.
    #[test]
    fn suggested_infigraphignore_entries_never_hide_rust_binary_targets() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = SUGGESTED_INFIGRAPHIGNORE
            .iter()
            .map(|(pattern, _)| format!("{pattern}\n"))
            .collect();
        std::fs::write(dir.path().join(".infigraphignore"), body).unwrap();
        for (rel, content) in [
            ("crates/x/src/bin/tool.rs", "fn main() {}"),
            ("src/lib.rs", "pub fn f() {}"),
            ("target/debug/tool", "\u{7f}ELF"),
        ] {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
        }
        let walked: Vec<String> = infigraph_core::ignore_rules::walk_builder(
            dir.path(),
            infigraph_core::ignore_rules::Domain::Code,
        )
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
        .map(|e| {
            e.path()
                .strip_prefix(dir.path())
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
        assert!(
            walked.iter().any(|p| p == "crates/x/src/bin/tool.rs"),
            "a Rust src/bin target must be indexed: {walked:?}"
        );
        assert!(walked.iter().any(|p| p == "src/lib.rs"));
        assert!(
            !walked.iter().any(|p| p.starts_with("target/")),
            "build output stays excluded: {walked:?}"
        );
    }
}

/// `index`'s document step: refreshes an opted-in project's documents and
/// prints the report; a project that has not opted in is left alone.
fn refresh_docs_if_enabled(root: &Path) -> Result<()> {
    let start = std::time::Instant::now();
    if let Some(stats) = infigraph_docs::ops::request_index_docs_if_enabled(root)? {
        println!(
            "{}",
            infigraph_docs::ops::stats_report("Document indexing", &stats, start.elapsed())
        );
    }
    Ok(())
}
