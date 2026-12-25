//! `infigraph verify` (R3.4.1, docs/DESIGN-hardening.md §3.4,
//! github.com/pradeepmouli/infigraph#10): offline, read-only consistency
//! check of one project's index -- does the graph open cleanly, do its
//! internal references hold, do the sidecars parse and match the graph's
//! generation. Reuses `doctor`'s `CheckResult` vocabulary so `doctor`,
//! `verify`, and CI all speak one PASS/WARN/FAIL language; unlike
//! `doctor` (cheap, fleet-wide, mtime-level), `verify` opens the real
//! database and reads real data, so it's deliberately per-project and
//! explicitly invoked.

use crate::doctor::CheckResult;
use crate::graph::observe::ObservedGraph;
use crate::graph::query_exec::QueryExec;
use crate::graph::GraphQuery;
use std::path::Path;

const CATEGORY: &str = "verify";

/// Run every verification against the project at `root`. Read-only: never
/// mutates, quarantines, or rebuilds -- it reports, the operator (or
/// `doctor`'s remediation hints) decides.
pub fn run_verify(root: &Path) -> Vec<CheckResult> {
    let ig = root.join(".infigraph");
    let graph_path = ig.join(crate::graph::names::STEM);
    let mut results = Vec::new();

    if !graph_path.exists() {
        let (detail, remedy) = if crate::graph::migrate::pending(&ig) {
            (
                "the code graph is stored under its old name; a command that writes renames it",
                "run `infigraph index` (or any command that writes) to migrate it",
            )
        } else {
            (
                "no graph database present",
                "run `infigraph index` to build one",
            )
        };
        results.push(CheckResult::warn(CATEGORY, "graph: open", detail, remedy));
        return results;
    }

    // 1. The graph opens cleanly read-only. This inherits every open-time
    //    preflight for free: the truncation check, and the unreplayed-WAL/
    //    dead-holder guard (R3.1.3) whose refusal shows up here as FAIL
    //    with the guard's own actionable message.
    let observed = match ObservedGraph::open(root, &graph_path) {
        Ok(o) => {
            results.push(CheckResult::pass(
                CATEGORY,
                "graph: open",
                if o.is_daemon() {
                    "served by the project's running daemon"
                } else {
                    "opens cleanly"
                },
            ));
            o
        }
        Err(e) if crate::graph::open_failure_is_not_a_fault(&e) => {
            // A live writer mid-transaction, a checkpoint in progress, lock
            // contention, or a probe that could not decide -- the graph is not
            // answerable right now, but it is not damaged either. Telling the
            // user to rebuild here would destroy a healthy graph over a
            // passing race, or over a probe that merely could not finish.
            results.push(CheckResult::warn(
                CATEGORY,
                "graph: open",
                format!("{e:#}"),
                "not a corruption signal -- re-run once the writer is idle \
                 (`infigraph ps` / `infigraph watch-status`)",
            ));
            return results; // nothing below is answerable without the graph
        }
        Err(e) => {
            results.push(CheckResult::fail(
                CATEGORY,
                "graph: open",
                format!("{e:#}"),
                "run `infigraph rebuild` (a snapshot is taken first)",
            ));
            return results; // nothing below is answerable without the graph
        }
    };

    // One body for both variants: a routed project and a directly opened one
    // run the same checks over `GraphQuery`.
    let checks = observed.with_query(|q| {
        let mut out = vec![check_symbol_file_references(q)];
        out.extend(check_embeddings_sidecar(q, &ig));
        out.extend(check_clone_bodies_sidecar(&ig));
        out
    });
    match checks {
        Ok(rows) => results.extend(rows),
        Err(e) => results.push(CheckResult::warn(
            CATEGORY,
            "graph: symbol->file references",
            format!("could not query the graph: {e:#}"),
            "if this persists, the graph may be corrupt -- `infigraph rebuild` repairs it",
        )),
    }
    results
}

/// Symbols whose `file` names a File node that doesn't exist. Kuzu's rel
/// tables can't dangle by construction, but `Symbol.file` is a plain
/// string property -- a partial write or interrupted removal CAN leave
/// symbols pointing at files the graph no longer knows. Computed
/// client-side as a set difference: Kuzu's Cypher subset has no reliable
/// NOT-EXISTS subquery to push this down.
fn check_symbol_file_references<E: QueryExec>(backend: &GraphQuery<E>) -> CheckResult {
    let label = "graph: symbol->file references";
    let in_view_symbol = backend.scope().holds("s");
    let in_view_file = backend.scope().holds("f");
    let distinct_symbol_files = backend.raw_query(&format!(
        "MATCH (s:Symbol) WHERE {in_view_symbol} RETURN DISTINCT s.file"
    ));
    let file_ids = backend.raw_query(&format!("MATCH (f:File) WHERE {in_view_file} RETURN f.id"));
    match (distinct_symbol_files, file_ids) {
        (Ok(sym_files), Ok(files)) => {
            let known: std::collections::HashSet<&str> = files
                .iter()
                .filter_map(|row| row.first().map(String::as_str))
                .collect();
            let orphaned: Vec<&str> = sym_files
                .iter()
                .filter_map(|row| row.first().map(String::as_str))
                .filter(|f| !known.contains(*f))
                .collect();
            if orphaned.is_empty() {
                CheckResult::pass(
                    CATEGORY,
                    label,
                    format!("every symbol's file exists ({} files)", known.len()),
                )
            } else {
                CheckResult::fail(
                    CATEGORY,
                    label,
                    format!(
                        "{} distinct file path(s) referenced by symbols have no File node \
                         (first: {})",
                        orphaned.len(),
                        orphaned.first().unwrap_or(&"?")
                    ),
                    "run `infigraph rebuild` -- it rebuilds from source consistently",
                )
            }
        }
        (Err(e), _) | (_, Err(e)) => CheckResult::warn(
            CATEGORY,
            label,
            format!("could not query the graph: {e:#}"),
            "if this persists, the graph may be corrupt -- `infigraph rebuild` repairs it",
        ),
    }
}

/// The clone bodies sidecar parses. Absent is the mode `degraded` words; a
/// file that does not parse is derived data to delete, as for embeddings.
fn check_clone_bodies_sidecar(ig: &Path) -> Vec<CheckResult> {
    const LABEL: &str = "clone-bodies.bin: parse";
    let path = ig.join(crate::clone_detect::bodies::BODIES_FILE);
    if !path.exists() {
        let mode = crate::degraded::DegradedMode::CloneBodiesUnavailable;
        return vec![CheckResult::warn(
            CATEGORY,
            LABEL,
            mode.message(),
            mode.remedy(),
        )];
    }
    vec![match crate::clone_detect::bodies::load(&path) {
        Ok(entries) => CheckResult::pass(
            CATEGORY,
            LABEL,
            format!("{} function bodies described", entries.len()),
        ),
        Err(e) => CheckResult::fail(
            CATEGORY,
            LABEL,
            format!("sidecar does not parse: {e:#}"),
            "delete it and run `infigraph index` -- it is derived data, rebuilding is safe",
        ),
    }]
}

/// The embeddings sidecar parses, its recorded generation matches the live
/// graph's, and its entry count is sane relative to the symbol count.
fn check_embeddings_sidecar<E: QueryExec>(backend: &GraphQuery<E>, ig: &Path) -> Vec<CheckResult> {
    let mut results = Vec::new();
    let emb_path = ig.join("embeddings.bin");
    if !emb_path.exists() {
        // Worded by the one definition of this mode. (The hint here used to
        // say search falls back to BM25; it embeds at query time instead.)
        let mode = crate::degraded::DegradedMode::EmbeddingsMissing;
        results.push(CheckResult::warn(
            CATEGORY,
            "embeddings.bin: parse",
            mode.message(),
            mode.remedy(),
        ));
        return results;
    }

    let in_view = backend.scope().holds("s");
    let symbol_count = backend
        .raw_query(&format!("MATCH (s:Symbol) WHERE {in_view} RETURN count(s)"))
        .ok()
        .and_then(|rows| rows.first().and_then(|r| r.first()).cloned())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    match crate::embed::load_embeddings(&emb_path) {
        Ok(embeddings) => {
            results.push(CheckResult::pass(
                CATEGORY,
                "embeddings.bin: parse",
                format!(
                    "{} embeddings ({} symbols in graph)",
                    embeddings.len(),
                    symbol_count
                ),
            ));
            if embeddings.is_empty() && symbol_count > 0 {
                results.push(CheckResult::warn(
                    CATEGORY,
                    "embeddings.bin: coverage",
                    format!(
                        "0 embeddings for {symbol_count} symbols -- semantic search is dead weight"
                    ),
                    "run `infigraph index` to rebuild embeddings",
                ));
            }
        }
        Err(e) => {
            results.push(CheckResult::fail(
                CATEGORY,
                "embeddings.bin: parse",
                format!("sidecar does not parse: {e:#}"),
                "delete it and run `infigraph index` -- embeddings are derived data, rebuilding is safe",
            ));
            return results; // generation check is meaningless for an unparseable file
        }
    }

    // Generation match (R3.3.3): the marker records which graph generation
    // the sidecar was built from; 0/absent means "predates generation
    // tracking or backend doesn't track" -- can't judge, stay silent.
    let current_gen = backend.generation("ast_generation");
    let recorded = crate::embed::read_generation_marker(&emb_path);
    match (current_gen, recorded) {
        (0, _) | (_, None) => {}
        (current, Some(recorded)) if recorded == current => {
            results.push(CheckResult::pass(
                CATEGORY,
                "embeddings.bin: generation",
                format!("matches the live graph (generation {current})"),
            ));
        }
        (current, Some(recorded)) => {
            results.push(CheckResult::warn(
                CATEGORY,
                "embeddings.bin: generation",
                format!(
                    "built from graph generation {recorded}, live graph is at {current} -- \
                     search may return stale symbols"
                ),
                "run `infigraph index` to refresh",
            ));
        }
    }
    results
}
