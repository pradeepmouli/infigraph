use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::gated::GatedConnection;
use super::scope::Scope;
use anyhow::Result;

use crate::graph::parquet_loader;
use crate::graph::store::GraphStore;
use crate::settings_file::ConfigScope;

/// A Parquet staging path for a bulk COPY, unique to this run.
///
/// Every bulk write here works the same way: serialise rows to a Parquet
/// file, then `COPY FROM` it, then delete it. The file is therefore *live*
/// between the write and the copy, and whoever owns the name owns those
/// rows. Two writers sharing one filename each copy the other's data into
/// their own graph and each delete a file the other is still reading.
///
/// This is not theoretical, and it is not confined to tests. The daemon's
/// staleness-triggered SCIP enrichment runs alongside a user's
/// `scip-enrich`, which is exactly why the INHERITS staging file was given
/// a run-unique name (#139) -- but the symbol and call staging beside it
/// kept fixed, machine-wide names, as did both resolve paths. The result
/// was silent cross-contamination: a concurrent import's symbols landing
/// wholesale in an unrelated graph, with no error anywhere, because the
/// `symbols_added` count is taken from the in-memory batch and never from
/// the file. CI surfaced it only as one test seeing another test's nodes.
///
/// Uniqueness comes from the pid (across processes), a monotonic counter
/// (across threads and repeat calls within a process), and the wall clock
/// (so a file orphaned by a crash cannot collide with a later run that
/// recycles the pid). The caller removes the file once the COPY is done.
///
/// Prefer this to hand-rolling a unique name at the call site: fixing one
/// site and leaving its neighbours is how the original bug survived in a
/// file that already documented the hazard.
pub fn staging_parquet(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{name}.{}.parquet", crate::scratch::run_id()))
}

/// How many bad-record-drop-and-retry cycles a bulk COPY gets before giving
/// up and falling back to the slow per-row UNWIND path for whatever remains.
/// Bounded so a batch with many genuinely-bad rows still terminates instead
/// of looping indefinitely.
const MAX_BAD_RECORD_RETRIES: usize = 20;

/// Absolute floor of free space required before attempting any bulk write,
/// regardless of the projected write size -- Kuzu needs headroom for WAL and
/// temp buffers even for a small COPY.
const MIN_DISK_HEADROOM_BYTES: u64 = 200 * 1024 * 1024;

/// How many bytes of free space to require per byte of projected write size
/// (source data read, or an existing on-disk estimate). Conservative
/// multiplier for WAL/temp-buffer write amplification, not a precise model.
const DISK_HEADROOM_FACTOR: u64 = 3;

/// Check that the volume holding `dir` has enough free space to safely
/// attempt a write of roughly `projected_write_bytes`. Returns `Err` with a
/// human-readable shortfall description if not -- callers should abort the
/// write entirely rather than let Kuzu run out of disk mid-transaction,
/// which crashes the whole process with an uncaught C++ exception instead of
/// surfacing a `Result` (observed on sittir: SCIP enrichment's COPY ran the
/// volume out of space and crashed with `TransactionManagerException`).
///
/// If free space can't be determined (e.g. `dir` doesn't exist, or the
/// platform call fails), the check passes -- an unrelated I/O error here
/// shouldn't block a write; let the write itself surface any real problem.
pub(crate) fn check_disk_headroom(dir: &Path, projected_write_bytes: u64) -> Result<(), String> {
    let needed = projected_write_bytes
        .saturating_mul(DISK_HEADROOM_FACTOR)
        .max(MIN_DISK_HEADROOM_BYTES);
    match fs2::available_space(dir) {
        Ok(avail) if avail >= needed => Ok(()),
        Ok(avail) => Err(format!(
            "only {} MB free on the volume holding {}, need ~{} MB headroom for a ~{} MB write",
            avail / (1024 * 1024),
            dir.display(),
            needed / (1024 * 1024),
            projected_write_bytes / (1024 * 1024),
        )),
        Err(_) => Ok(()),
    }
}

/// Kept for `check_graph_growth_ratio`'s user-facing "override with ..."
/// hint; the value itself resolves through the `graph` settings group.
const GRAPH_GROWTH_MAX_RATIO_ENV: &str = "INFIGRAPH_GRAPH_GROWTH_MAX_RATIO";
const GRAPH_GROWTH_MIN_BYTES_ENV: &str = "INFIGRAPH_GRAPH_GROWTH_MIN_BYTES";
const GRAPH_MAX_BYTES_ENV: &str = "INFIGRAPH_GRAPH_MAX_BYTES";

/// Serializes the tests that set, or would be defeated by,
/// [`GRAPH_MAX_BYTES_ENV`]: one test setting "0" disables every other test's
/// ceiling for as long as it holds. Crate-visible because the ceiling is
/// consulted outside this module too (the fold guard in `store`).
#[cfg(test)]
pub(crate) static MAX_BYTES_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A `.infigraph` directory under `tmp` whose project config turns the
/// `growth_min_bytes` floor off, so a test can exercise the ratio guard on
/// MB-scale files instead of writing hundreds of MB. A config file rather
/// than the env var, which is process-wide and would race parallel tests.
#[cfg(test)]
pub(crate) fn floorless_infigraph_dir(tmp: &Path) -> std::path::PathBuf {
    let ig = tmp.join(".infigraph");
    std::fs::create_dir_all(&ig).unwrap();
    std::fs::write(ig.join("config.toml"), "[graph]\ngrowth_min_bytes = 0\n").unwrap();
    ig
}

/// Observed pathological incidents (github.com/pradeepmouli/infigraph#100)
/// were 40-70x a healthy graph's size; the default 10x gives wide headroom
/// for legitimate growth (large refactors, new language support landing)
/// while still catching the actual pattern well before it reaches
/// disk-filling scale. Resolved via the `graph` settings group
/// (`INFIGRAPH_GRAPH_GROWTH_MAX_RATIO`).
fn graph_growth_max_ratio(scope: ConfigScope<'_>) -> u64 {
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope)
        .growth_max_ratio
}

/// Size at or below which the ratio breaker never refuses; 0 disables the
/// floor (`INFIGRAPH_GRAPH_GROWTH_MIN_BYTES`). See `check_graph_growth_ratio`.
///
/// The ratio is only as meaningful as its baseline, and the first one is
/// stamped after a project's very first write -- a few hundred KB is normal,
/// which puts the 10x trip point at a few MB of entirely ordinary indexing.
/// The pattern the breaker exists for (#100) is 40-70x a healthy graph, at
/// GB scale; 128 MiB sits far below that and far above a fresh project.
fn graph_growth_min_bytes(scope: ConfigScope<'_>) -> u64 {
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope)
        .growth_min_bytes
}

/// Absolute ceiling on the live graph plus its WAL family; 0 disables it
/// (`INFIGRAPH_GRAPH_MAX_BYTES`). See `check_graph_growth_ratio`.
fn graph_max_bytes(scope: ConfigScope<'_>) -> u64 {
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope).max_bytes
}

/// How many times a COPY retry loop may re-spend its own batch before
/// giving up and taking the caller's fallback path; 0 disables the budget
/// (`INFIGRAPH_GRAPH_COPY_RETRY_MAX_BATCH_MULTIPLE`). See
/// [`crate::graph::growth_gate::CopyRetryBudget`].
///
/// 8 against a bound of 20 attempts, each of which re-COPYs the whole
/// remaining batch. Deliberately generous rather than tight: the batch is
/// measured as *Parquet*, which is compressed and columnar, so the graph
/// bytes one COPY produces are some larger multiple of it -- a factor this
/// cannot know and should not pretend to. Erring generous costs a later
/// stop; erring tight sends a converging loop to the slow UNWIND path,
/// which is correct but much slower, and silently so.
pub(crate) fn copy_retry_max_batch_multiple(scope: ConfigScope<'_>) -> u64 {
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope)
        .copy_retry_max_batch_multiple
}

fn graph_health_path(infigraph_dir: &Path) -> std::path::PathBuf {
    infigraph_dir.join(crate::graph::names::HEALTH)
}

/// Written beside `graph.health.json` the first time a baseline lands, and
/// never removed by anything short of the full-reindex wipe that also removes
/// the graph it vouched for (#185). Its only job is to outlive the baseline:
/// without it, a baseline that was deleted reads exactly like one that was
/// never recorded, and the guard must pass the second (a first index) while
/// refusing the first.
fn baseline_marker_path(infigraph_dir: &Path) -> std::path::PathBuf {
    infigraph_dir.join(crate::graph::names::sibling(".health.recorded"))
}

fn mark_baseline_recorded(infigraph_dir: &Path) {
    let marker = baseline_marker_path(infigraph_dir);
    if !marker.exists() {
        let _ = crate::daemon_protocol::write_atomic(
            &marker,
            "A growth baseline (graph.health.json) has been recorded for this graph. \
             While this file exists, a missing graph.health.json refuses writes; run \
             `infigraph restamp-baseline` or `infigraph rebuild` to record one again.\n",
        );
    }
}

fn read_healthy_size(infigraph_dir: &Path) -> Option<u64> {
    let content = std::fs::read_to_string(graph_health_path(infigraph_dir)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&content).ok()?;
    v.get("healthy_size_bytes")?.as_u64()
}

/// Whether a growth baseline has been recorded for this project at all
/// (#180 ask 5).
///
/// [`check_graph_growth_ratio`] collapses "within the cap" and "nothing to
/// compare against" into the same `Ok(())`. That is right for a *write path* --
/// both mean proceed -- and wrong for a *reporter*: `doctor` was mapping that
/// `Ok` onto a PASS reading "graph is within the growth cap", which asserts the
/// result of a comparison that never happened. This predicate lets a reporter
/// tell the two apart without giving all eight write-path call sites a richer
/// return type they would only have to ignore.
pub(crate) fn healthy_baseline_recorded(infigraph_dir: &Path) -> bool {
    read_healthy_size(infigraph_dir).is_some()
}

/// How many times its recorded healthy size the graph currently is, or
/// `None` when no baseline exists (#183).
///
/// Not a variant of [`check_graph_growth_ratio`] despite the near-identical
/// name, and the distinction is the point: that one answers *pass or refuse*,
/// this one answers *how far*. Compaction needs the distance so it can act
/// before the refusal rather than after -- being refused blocks all indexing.
/// A named accessor rather than a richer return type on that function, whose
/// eight write-path call sites would only have to ignore it: the same
/// reasoning as [`healthy_baseline_recorded`] (#180 ask 5).
///
/// Lives here rather than in `graph::compaction` because [`read_healthy_size`]
/// is private to this module, and one caller is not reason enough to widen it.
///
/// Integer division, so 4.9x reads as 4. That errs toward *not* escalating,
/// which is the safe direction: the next sample catches it minutes later,
/// against hundreds of megabytes of headroom.
///
/// Costs no new measurement -- these bytes are already stat'd on every write.
pub(crate) fn graph_growth_ratio(infigraph_dir: &Path, graph_path: &Path) -> Option<u64> {
    let healthy = read_healthy_size(infigraph_dir)?;
    if healthy == 0 {
        // The `0 * 10 == 0` case documented on `stamp_healthy_graph_size`
        // below: a baseline stamped before the WAL folded once refused 3MB of
        // entirely legitimate data. Unknown must not read as infinite drift.
        return None;
    }
    Some(graph_family_bytes(graph_path) / healthy)
}

/// Refreshes the recorded "last known healthy size" baseline. Call this
/// only after a *verified* healthy checkpoint -- a completed full rebuild
/// (build-fresh-then-swap succeeded and the swapped-in graph reopened), not
/// after an ordinary incremental write. Stamping on every incremental
/// success would let the baseline ratchet forward with the same
/// sub-threshold growth `check_graph_growth_ratio` exists to catch --
/// successive writes each just under the cap could grow the graph without
/// bound while every individual preflight passes (adversarial review
/// finding on R3.1.4). `pub` (not `pub(crate)`): the CLI's non-daemon full
/// reindex is the one call site outside this crate.
pub fn stamp_healthy_graph_size(infigraph_dir: &Path, graph_path: &Path) {
    // Measures the SAME quantity `check_graph_growth_ratio` compares against:
    // base image *plus* WAL. Recording the base alone was a real bug, not a
    // simplification. Right after a first index the data still sits in an
    // unfolded WAL, so the base is bare-schema size and this stamped ~0 --
    // after which the check measured 3MB of entirely legitimate data against a
    // 0MB baseline and refused every further write, since `0 * 10 == 0`. It
    // surfaced as an intermittent macOS-only CI failure in
    // `concurrent_writer_reader_raw_query_correctness_under_load`: whether Kuzu
    // had folded the WAL by stamp time decided whether the baseline came out
    // realistic or zero, which is exactly the kind of thing that differs
    // between a loaded CI runner and a developer's machine.
    //
    // This is what ca6cfde's reverted "skip while the WAL is non-empty" guard
    // was reaching for (see `stamp_healthy_graph_size_if_unset`'s comment),
    // without that guard's cost of never bootstrapping a baseline at all.
    // Comparing like with like satisfies both constraints at once.
    //
    // The baseline does come out larger than before, so the ratio guard is
    // marginally more permissive -- bounded deliberately by `graph_max_bytes`,
    // the absolute ceiling that applies with or without a baseline.
    if graph_base_bytes(graph_path) == 0 && graph_wal_bytes(graph_path) == 0 {
        return; // nothing written yet -- nothing to stamp
    }
    let payload = serde_json::json!({ "healthy_size_bytes": graph_family_bytes(graph_path) });
    if crate::daemon_protocol::write_atomic(
        &graph_health_path(infigraph_dir),
        &serde_json::to_string_pretty(&payload).unwrap_or_default(),
    )
    .is_ok()
    {
        mark_baseline_recorded(infigraph_dir);
    }
}

/// Bootstraps the baseline exactly once, after a project's very first
/// successful write -- a no-op once any baseline already exists. Call this
/// (unconditionally, it's cheap) after every ordinary write, alongside the
/// preflight `check_graph_growth_ratio` call before it.
///
/// This exists because `check_graph_growth_ratio`'s own "no baseline yet"
/// branch runs as a *preflight*, before the write it's guarding -- for a
/// project's first-ever write, that captures the graph's pre-write (bare
/// schema, no data) size, not what the graph actually looks like once
/// healthy. Left uncorrected, that undersized baseline makes the *next*
/// legitimate operation -- including a verified full rebuild -- look like
/// runaway growth and get spuriously refused. This helper lets the first
/// real post-write size win instead, without re-stamping (and so ratcheting)
/// on every write after that, the way the removed unconditional per-write
/// stamp used to.
pub(crate) fn stamp_healthy_graph_size_if_unset(infigraph_dir: &Path, graph_path: &Path) {
    // ca6cfde added a "skip while the WAL is non-empty" guard here, on the
    // reasoning that a base image which has not absorbed the WAL measures
    // near-empty and would anchor every later ratio against ~0. That is sound
    // ONLY under `auto_checkpoint(false)`, where the graph file stays at
    // schema size until an explicit fold -- and that config was reverted (see
    // `Database::new`), because it hid committed data from every new
    // read-only open.
    //
    // With Kuzu checkpointing on its own schedule again the base image is
    // never far behind, and the guard's cost is concrete: a WAL is routinely
    // non-empty right after the first index, so the baseline never got
    // bootstrapped at all -- caught by
    // `ordinary_incremental_writes_do_not_move_the_growth_ratio_baseline`.
    // A too-early baseline is also self-correcting, since a verified full
    // rebuild re-stamps unconditionally; never having one is not.
    //
    // #185: a baseline that is missing *after* the marker says one existed is
    // not "unset" but lost, and bootstrapping over it would anchor the guard at
    // whatever size the graph has reached -- the ratchet. Only the explicit
    // `stamp_healthy_graph_size` may record it again. A baseline that is
    // present gets the marker here, which is how projects whose baseline
    // predates the marker acquire one: on their next ordinary write.
    if read_healthy_size(infigraph_dir).is_some() {
        mark_baseline_recorded(infigraph_dir);
    } else if !baseline_marker_path(infigraph_dir).exists() {
        stamp_healthy_graph_size(infigraph_dir, graph_path);
    }
}

/// Bytes of the base image alone, split out only because
/// `check_graph_growth_ratio`'s message reports the two halves separately.
fn graph_base_bytes(graph_path: &Path) -> u64 {
    std::fs::metadata(graph_path).map(|m| m.len()).unwrap_or(0)
}

/// Bytes of every WAL-family sibling of `graph_path`.
///
/// The checkpointed `graph` file alone isn't the whole story -- a sittir
/// incident (2026-08-31) crashed with `graph.wal` grown to ~97GB while
/// `graph` itself stayed small, which the growth check missed entirely
/// before this was summed in. Any new measurement of "how big is this
/// graph" belongs on [`graph_family_bytes`] for the same reason.
pub(crate) fn graph_wal_bytes(graph_path: &Path) -> u64 {
    crate::graph::store::wal_family_paths(graph_path)
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

/// The graph's total on-disk footprint: base image plus uncommitted WAL.
pub(crate) fn graph_family_bytes(graph_path: &Path) -> u64 {
    graph_base_bytes(graph_path).saturating_add(graph_wal_bytes(graph_path))
}

/// Circuit breaker against the runaway-WAL-growth pattern from #100 (a live
/// graph observed growing 40-70x its healthy size before crashing). This is
/// NOT a fix for the underlying cause (why Kuzu's WAL isn't checkpointing
/// under the observed workloads) -- only a refusal before a write can push
/// the graph further into that pattern. Passes rather than refuses when no
/// baseline exists yet -- there's nothing to compare against, unless
/// `graph.health.recorded` says one existed and was lost (#185) -- but
/// deliberately does NOT establish one itself: this runs as a *preflight*,
/// before the write it guards, so stamping here would capture the graph's
/// pre-write size. `stamp_healthy_graph_size_if_unset`, called by the same
/// write paths *after* their write completes, is what actually bootstraps
/// the first real baseline. Neither refusal applies to a graph at or below
/// `[graph] growth_min_bytes`; the absolute ceiling (`[graph] max_bytes`)
/// applies at any size.
pub(crate) fn check_graph_growth_ratio(
    infigraph_dir: &Path,
    graph_path: &Path,
) -> Result<(), String> {
    let graph_size = graph_base_bytes(graph_path);
    let wal_size = graph_wal_bytes(graph_path);
    if graph_size == 0 && wal_size == 0 {
        return Ok(()); // fresh/missing graph -- nothing to compare
    }
    let current = graph_size + wal_size;

    // Absolute ceiling first (#153). The ratio guard below is relative to a
    // recorded baseline AND is only consulted between operations, so a
    // single runaway operation can blow past it by orders of magnitude
    // before anything looks again -- sittir's SCIP import reached 42GB
    // against a 107MB baseline and filled the disk, with the ratio breaker
    // firing only after 20GB had been written. This bound is not relative
    // to anything and deliberately applies even when no baseline exists.
    let scope = crate::settings_file::ConfigScope::of_infigraph_dir(Some(infigraph_dir));
    let ceiling = graph_max_bytes(scope);
    if ceiling > 0 && current > ceiling {
        return Err(format!(
            "graph at {} is {} MB, past the absolute ceiling of {} MB -- refusing further \
             growth (override with {GRAPH_MAX_BYTES_ENV} or `[graph] max_bytes` in \
             .infigraph/config.toml, 0 disables). ALL indexing is blocked until this is \
             resolved -- run `infigraph rebuild`, which rebuilds the graph compactly and \
             re-stamps the baseline",
            graph_path.display(),
            current / (1024 * 1024),
            ceiling / (1024 * 1024),
        ));
    }

    // Below the size floor neither baseline-relative refusal applies: not the
    // ratio, whose baseline may have been stamped at a few hundred KB, and not
    // #185's lost baseline, since a graph this small is not a runaway either.
    // The latter still never re-anchors -- `stamp_healthy_graph_size_if_unset`
    // honours the marker regardless -- so once the graph passes the floor it
    // is refused exactly as before.
    let floor = graph_growth_min_bytes(scope);
    if current <= floor {
        return Ok(());
    }

    let Some(healthy) = read_healthy_size(infigraph_dir) else {
        // #185: no baseline is a first index, and passes -- unless the marker
        // says one was recorded, in which case it was lost and this graph's
        // size is unvouched for. Only the live graph is held to that: a rebuild
        // at a side path is fresh from source, and is the remedy named below.
        if baseline_marker_path(infigraph_dir).exists()
            && graph_path == infigraph_dir.join(crate::graph::names::STEM)
        {
            return Err(format!(
                "graph at {} is {} MB, and its growth baseline ({}) is missing or \
                 unreadable although {} records that one existed -- refusing further \
                 growth rather than re-anchoring the guard at a size nothing has \
                 vouched for. ALL indexing is blocked until this is resolved -- run \
                 `infigraph rebuild`, which rebuilds the graph compactly and re-stamps \
                 the baseline, or, if the current graph is known to be healthy, \
                 `infigraph restamp-baseline` to accept its size as the baseline",
                graph_path.display(),
                current / (1024 * 1024),
                graph_health_path(infigraph_dir).display(),
                baseline_marker_path(infigraph_dir).display(),
            ));
        }
        return Ok(());
    };
    let ratio = graph_growth_max_ratio(scope);
    let max_allowed = healthy.saturating_mul(ratio);
    if current > max_allowed {
        return Err(format!(
            "graph at {} is {} MB ({} MB graph + {} MB WAL), {}x its recorded healthy size \
             ({} MB) -- refusing further growth (cap: {}x once past {} MB; override with \
             {GRAPH_GROWTH_MAX_RATIO_ENV} or `[graph] growth_max_ratio`, and the size \
             floor with {GRAPH_GROWTH_MIN_BYTES_ENV} or `[graph] growth_min_bytes`, in \
             .infigraph/config.toml); this guards against the runaway-WAL-growth pattern \
             from github.com/pradeepmouli/infigraph#100. ALL indexing is blocked until this is \
             resolved -- run `infigraph rebuild`, which rebuilds the graph compactly and \
             re-stamps the baseline, or, if this growth is legitimate, \
             `infigraph restamp-baseline` to accept the current size as the new baseline",
            graph_path.display(),
            current / (1024 * 1024),
            graph_size / (1024 * 1024),
            wal_size / (1024 * 1024),
            current / healthy.max(1),
            healthy / (1024 * 1024),
            ratio,
            floor / (1024 * 1024),
        ));
    }
    Ok(())
}

/// Serialized-size proxy for a batch of file extractions, used as the
/// `check_disk_headroom` write estimate by bulk upsert/resolve paths that
/// have no raw source-file byte count on hand (unlike SCIP import, which
/// reads the whole `.scip` file into memory up front). Not exact -- the
/// actual on-disk write is Parquet/CSV, not JSON -- but proportional to
/// what's about to be written, which is what the headroom check needs.
pub(crate) fn estimate_extractions_write_bytes(
    extractions: &[crate::model::FileExtraction],
) -> u64 {
    // Counted as it is serialized, never buffered (#150): the buffer was a
    // second image of every extraction, built to take its length.
    let mut counted = ByteCount(0);
    match serde_json::to_writer(&mut counted, extractions) {
        Ok(()) => counted.0,
        Err(_) => 0,
    }
}

/// An `io::Write` that keeps only how many bytes it was given.
struct ByteCount(u64);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A string property exactly as stored; NULL (or any non-string) reads as "".
///
/// Use this rather than `value.to_string().trim_matches('"')`: lbug's
/// `Display` already writes a string raw, so the trim only ever removes a
/// quote that is *part of the value*. SCIP names quoted descriptors, so ids
/// like `grammar.ts::"_anonymous_'"` are real -- trimmed, they no longer match
/// the graph, and the SCIP Symbol preload's pre-filter missed exactly those,
/// costing sittir's import 17 whole-batch COPY retries on duplicate keys
/// every round (#179).
pub(crate) fn raw_string(value: &kuzu::Value) -> &str {
    match value {
        kuzu::Value::String(s) => s,
        _ => "",
    }
}

/// Escape single quotes and control characters for Kuzu string literals.
pub(crate) fn escape(s: &str) -> String {
    literal_round_trip(s)
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
}

/// Whether [`escape`] would fold something in `s`: a newline, a carriage return or a tab.
pub(crate) fn has_control_whitespace(s: &str) -> bool {
    s.contains(['\n', '\r', '\t'])
}

/// What a string [`escape`]d into a literal reads back as: the parser undoes
/// the backslash and quote escapes, not the whitespace folding. Compare this,
/// not the original, when asking whether a write would change a stored value
/// (#178) -- a multi-line docstring never equals its stored form.
pub(crate) fn literal_round_trip(s: &str) -> String {
    // Most ids and names hold none of the three: one scan and a copy, not three replaces.
    if !has_control_whitespace(s) {
        return s.to_owned();
    }
    s.replace('\n', " ").replace('\r', "").replace('\t', " ")
}

/// Convert a path to forward-slash form (needed on Windows for Kuzu COPY FROM).
pub(crate) fn fwd_slash_path(p: &std::path::Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Lookup stem for a Module file id (a path): final path segment with its file
/// extension stripped, lower-cased. "pkg/helpers.py" -> "helpers".
pub(crate) fn file_stem(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base);
    stem.to_lowercase()
}

/// Lookup stem for an import target module name: the last dotted/slashed
/// segment, lower-cased. Python "src.lib" -> "lib"; "pkg/mod" -> "mod";
/// bare "helpers" -> "helpers". Matches `file_stem` so an import resolves to
/// the imported file's Module node (whose stem is computed via `file_stem`).
pub(crate) fn import_stem(module_name: &str) -> String {
    module_name
        .rsplit(['.', '/', '\\'])
        .next()
        .unwrap_or(module_name)
        .to_lowercase()
}

/// Resolve an import's bare module name to a Module file path when the
/// basename stem has more than one candidate (e.g. both `app/service/constants.py`
/// and `app/test/e2e/constants.py` exist). Picks the candidate whose path,
/// normalized to `/`-separated lowercase segments, ends with `module_name`'s
/// own dotted/slashed segments -- so `app.service.constants` matches
/// `app/service/constants.py` but not `app/test/e2e/constants.py`. Returns
/// `None` (skip the edge) rather than guessing when no candidate matches or
/// more than one does -- a wrong IMPORTS edge is worse than a missing one.
pub(crate) fn resolve_import_candidate<'a>(
    module_name: &str,
    candidates: &[&'a str],
) -> Option<&'a str> {
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    let wanted: Vec<String> = module_name
        .split(['.', '/', '\\'])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    if wanted.len() < 2 {
        // Bare single-segment import name (e.g. "constants") carries no
        // disambiguating path info -- can't tell candidates apart.
        return None;
    }
    let mut matches = candidates.iter().filter(|file| {
        // Strip the extension from the basename only (matches `file_stem`),
        // not the whole path -- a dot in a directory name (e.g. "app/v1.2/x.py")
        // must not be mistaken for the extension separator.
        let (dir, base) = file.rsplit_once(['/', '\\']).unwrap_or(("", file));
        let base_no_ext = base.rsplit_once('.').map(|(b, _)| b).unwrap_or(base);
        let path_no_ext = if dir.is_empty() {
            base_no_ext.to_string()
        } else {
            format!("{dir}/{base_no_ext}")
        };
        let segments: Vec<String> = path_no_ext
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        segments.ends_with(&wanted)
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        None
    } else {
        Some(first)
    }
}

/// Writes the `IMPORTS` edges of `extractions`, each import resolved to a module the
/// view holds. Call once the rows of every file of the write exist.
///
/// The bulk loaders resolve an import against the files of their own batch, which is
/// every file on a full index. A write of a few files has to look at the graph instead:
/// an extraction names what it imports by module name (`{file}::{module name}`), not by
/// the imported file's id, and the file it imports is usually not in the write. Same
/// rule as the loaders ([`import_stem`], [`resolve_import_candidate`]): an import that
/// names no module of the project, or more than one, gets no edge.
///
/// Not covered: a file this write does not rewrite whose import would resolve
/// differently now. A file it names was added, or came back after a removal; or a
/// second file of that name was added or removed, which makes the name ambiguous or
/// settles it. The graph does not keep what a file imports by name, only the edges, so
/// that file's edges are as its last write left them (and [`IncomingEdges`] carries
/// them over an edit of their target) until it, or everything, is indexed again.
pub(crate) fn write_resolved_imports<'a>(
    conn: &GatedConnection<'_>,
    extractions: impl IntoIterator<Item = &'a crate::model::FileExtraction>,
    scope: Scope,
) -> Result<()> {
    use crate::model::RelationKind;
    let imports: Vec<(&str, &str)> = extractions
        .into_iter()
        .flat_map(|e| e.relations.iter())
        .filter(|rel| matches!(rel.kind, RelationKind::Imports | RelationKind::ImportedBy))
        .map(|rel| (rel.source_id.as_str(), rel.target_id.as_str()))
        .collect();
    if imports.is_empty() {
        return Ok(());
    }
    let in_view = scope.holds("m");
    let modules: Vec<String> = conn
        .query(&format!("MATCH (m:Module) WHERE {in_view} RETURN m.id"))
        .map_err(|e| anyhow::anyhow!("reading the modules an import can name: {e}"))?
        .filter_map(|row| row.first().map(|id| raw_string(id).to_string()))
        .collect();
    let known: HashSet<&str> = modules.iter().map(String::as_str).collect();
    let mut by_stem: std::collections::HashMap<String, Vec<&str>> =
        std::collections::HashMap::new();
    for module in &modules {
        by_stem.entry(file_stem(module)).or_default().push(module);
    }
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for (source, target) in imports {
        let module_name = target.rsplit("::").next().unwrap_or(target);
        let Some(candidates) = by_stem.get(&import_stem(module_name)) else {
            continue;
        };
        let Some(target_file) = resolve_import_candidate(module_name, candidates) else {
            continue;
        };
        if known.contains(source) && target_file != source && seen.insert((source, target_file)) {
            pairs.push((source, target_file));
        }
    }
    write_absent_edges(conn, "Module", "Module", MODULE_EDGE_TABLE, &pairs, scope)
}

/// Batch-insert edges via UNWIND in chunks of 500, each chunk built by
/// `pair_edge_statement` so it plans as primary-key lookups. This is the
/// terminal fallback of `copy_edges_with_bad_record_retry`, so it runs on
/// exactly the batches COPY could not take -- the largest ones. It kept the
/// pre-2026-09-02 cross-product shape after the other write paths moved off
/// it, which wedged a sittir SCIP import at 100% CPU for 15+ minutes on a
/// 130k-symbol graph (500 pairs x |A| x |B| per chunk).
pub(crate) fn unwind_edges_from_pairs(
    store: &GraphStore,
    conn: &GatedConnection,
    pairs: &[(&str, &str)],
    rel_type: &str,
    src_label: &str,
    dst_label: &str,
    scope: Scope,
) -> Result<()> {
    const CHUNK: usize = 500;
    // Re-check growth per chunk, like every other long write loop here
    // (#132 gap 1). This loop had no gate at all, which is the one place it
    // was least affordable: by its own contract above it runs on the
    // batches COPY could not take -- the largest ones -- and it reaches
    // them precisely when something is already wrong, which on sittir was
    // `COPY ... failed (Transaction committed successfully, but the
    // post-commit checkpoint failed)`. A graph that cannot checkpoint is
    // exactly the graph that must not be handed thousands more writes: it
    // grew to 39 GB, 643x its 65 MB baseline, and was quarantined and
    // dropped whole (41 GB) twice in two days. The gate could not be added
    // by accident, either -- this took only a `&Connection`, so it had no
    // way to reach the store the check needs.
    let mut gate = store.growth_gate(1);
    let mut failed = 0usize;
    let mut sent = 0usize;
    // Edges in the chunks that failed, and the first reason, for the run's
    // last-run record (#209): "N chunks failed" hid how many edges that was.
    let mut lost = 0usize;
    let mut first_error: Option<String> = None;
    for chunk in pairs.chunks(CHUNK) {
        gate.tick()?;
        sent += 1;
        let pair_list: Vec<String> = chunk
            .iter()
            .map(|(a, b)| {
                format!(
                    "{{a: {}, b: {}}}",
                    scope.key_lit_for(src_label, a),
                    scope.key_lit_for(dst_label, b)
                )
            })
            .collect();
        // Per-chunk failures stay non-fatal: this is the terminal
        // fallback and a chunk can legitimately fail on a bad endpoint.
        // But counting them turns "silently wrote nothing, at length" into
        // something a log can show -- every chunk failing looks identical
        // to success today.
        // MERGE: this runs on a batch a failed COPY may already have partly
        // committed ("a failed COPY still commits durable data").
        if let Err(e) = conn.query(&pair_edge_merge_statement(
            src_label,
            dst_label,
            rel_type,
            &pair_list.join(", "),
            scope,
        )) {
            failed += 1;
            lost += chunk.len();
            first_error.get_or_insert_with(|| e.to_string());
        }
    }
    if failed > 0 {
        eprintln!("warn: UNWIND fallback for {rel_type}: {failed}/{sent} chunk(s) failed");
        crate::last_run::note(
            &format!("{rel_type} edges not written"),
            lost as u64,
            first_error.as_deref().unwrap_or("a chunk failed"),
        );
    }
    Ok(())
}

/// The COPY error Kuzu reports when an edge endpoint names no row in the
/// node table. Shared by `extract_bad_copy_value` and the endpoint
/// pre-filter so the two can never drift apart.
const MISSING_PK_MARKER: &str = "Unable to find primary key value ";

/// Every primary key currently present in `label`'s node table: the ids, or the keys on a
/// graph that keys `label` by `vkey`.
///
/// One scan of the key column. Only ever called after a COPY has already
/// failed with a missing endpoint, so the happy path never pays for it.
fn existing_ids(conn: &GatedConnection, label: &str, scope: Scope) -> Result<HashSet<String>> {
    let in_view = scope.holds("n");
    let key = scope.key_col_for(label);
    let result = conn
        .query(&format!("MATCH (n:{label}) WHERE {in_view} RETURN n.{key}"))
        .map_err(|e| anyhow::anyhow!("failed to read {label} ids: {e}"))?;
    let mut ids = HashSet::new();
    for row in result {
        if let Some(v) = row.first() {
            ids.insert(unquote(v.to_string()));
        }
    }
    Ok(ids)
}

/// Kuzu renders a STRING value with surrounding double quotes; ids come back
/// through `Value::to_string` so strip one matched pair, and only a matched
/// pair -- an id that genuinely starts or ends with a quote must survive.
fn unquote(s: String) -> String {
    match s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) => inner.to_string(),
        None => s,
    }
}

/// Drop every pair whose source or target names no existing node, in a
/// single pass over both id sets.
///
/// `extract_bad_copy_value` names only *one* offending value per COPY
/// failure, so draining a batch that way costs one whole re-COPY per bad
/// endpoint and cannot converge within `MAX_BAD_RECORD_RETRIES` when there
/// are more bad endpoints than retries. sittir's SCIP import hit exactly
/// that: attempts 17-20 dropped 254, 1, 2 and 253 records and still ran out,
/// dumping a 113k-edge batch into the slow fallback. Two id-column scans
/// settle it in one retry instead.
fn prefilter_pairs_against_existing(
    store: &GraphStore,
    pairs: &mut Vec<(String, String)>,
    src_label: &str,
    dst_label: &str,
    scope: Scope,
) -> Result<()> {
    let keys = key_pairs(&store.connection()?, scope, src_label, dst_label, pairs)?;
    // A fresh connection, not the one that just failed: a caught COPY
    // failure can leave that connection's transaction bookkeeping wedged
    // (see this function's caller).
    let conn = store.connection()?;
    let src_ids = existing_ids(&conn, src_label, scope)?;
    let dst_ids = if src_label == dst_label {
        None
    } else {
        Some(existing_ids(&conn, dst_label, scope)?)
    };
    let dst_ids = dst_ids.as_ref().unwrap_or(&src_ids);
    let mut keys = keys.iter();
    pairs.retain(|_| {
        keys.next()
            .is_some_and(|(a, b)| src_ids.contains(a) && dst_ids.contains(b))
    });
    Ok(())
}

/// The value of the key column for the row of `label` with this id: what a bulk load's
/// file names an end by, where no marker can stand. The id itself where `id` is the key.
pub(crate) fn key_value(
    conn: &GatedConnection<'_>,
    scope: Scope,
    label: &str,
    id: &str,
) -> Result<String> {
    use super::scope::KeyKind;
    Ok(match (scope.keyed(), KeyKind::of(label)) {
        (false, _) | (_, KeyKind::Id) => id.to_string(),
        (true, KeyKind::View) => super::view_map::view_key(scope.view_number(), id),
        (true, KeyKind::Version) => conn
            .key_of(scope, id)
            .map_err(|e| anyhow::anyhow!("reading the key of {id}: {e}"))?,
    })
}

/// The key column of a node table's bulk-load file: the key of each id, in order. `None`
/// where `id` is the label's key, and the file has no such column.
pub(crate) fn key_column<S: AsRef<str>>(
    conn: &GatedConnection<'_>,
    scope: Scope,
    label: &str,
    ids: &[S],
) -> Result<Option<Vec<String>>> {
    if scope.key_column_for(label).is_empty() {
        return Ok(None);
    }
    ids.iter()
        .map(|id| key_value(conn, scope, label, id.as_ref()))
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

/// A node table's bulk-load file with `keys` as its first column, `vkey`, when there are
/// keys to write.
pub(crate) fn write_keyed_node_parquet(
    path: &Path,
    keys: Option<Vec<String>>,
    fields: &[(&str, arrow::datatypes::DataType)],
    mut columns: Vec<std::sync::Arc<dyn arrow::array::Array>>,
) -> Result<()> {
    let Some(keys) = keys else {
        return parquet_loader::write_node_parquet(path, fields, columns);
    };
    let mut keyed = vec![("vkey", arrow::datatypes::DataType::Utf8)];
    keyed.extend(fields.iter().cloned());
    columns.insert(
        0,
        std::sync::Arc::new(arrow::array::StringArray::from(keys)),
    );
    parquet_loader::write_node_parquet(path, &keyed, columns)
}

/// [`key_value`] for both ends of each pair.
pub(crate) fn key_pairs(
    conn: &GatedConnection<'_>,
    scope: Scope,
    src_label: &str,
    dst_label: &str,
    pairs: &[(String, String)],
) -> Result<Vec<(String, String)>> {
    if !scope.keyed() {
        return Ok(pairs.to_vec());
    }
    pairs
        .iter()
        .map(|(a, b)| {
            Ok((
                key_value(conn, scope, src_label, a)?,
                key_value(conn, scope, dst_label, b)?,
            ))
        })
        .collect()
}

/// Extract the offending value from a Kuzu COPY-failure error message, if it
/// looks like a bad-primary-key error recoverable by dropping just that
/// record and retrying -- a duplicate id within the batch (or one that
/// already exists in the graph), or an edge endpoint id that doesn't match
/// any existing row. Returns `None` for errors that don't name a specific
/// value, so callers know to fall back rather than retry blindly.
pub(crate) fn extract_bad_copy_value(err: &str) -> Option<&str> {
    for marker in ["duplicated primary key value ", MISSING_PK_MARKER] {
        if let Some(idx) = err.find(marker) {
            let rest = &err[idx + marker.len()..];
            let end = rest.find(", which").unwrap_or(rest.len());
            let val = rest[..end].trim_end_matches('.').trim();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Bulk-COPY an edge table from `pairs`, retrying with the offending
/// endpoint's pairs dropped whenever the failure is a recoverable
/// bad-primary-key error (a duplicate edge, or an endpoint id that doesn't
/// exist in `src_label`/`dst_label`). Falls back to per-row UNWIND only once
/// retries are exhausted (`MAX_BAD_RECORD_RETRIES`) or the error isn't
/// recognized as recoverable -- avoids paying the slow UNWIND path for an
/// entire batch over a handful of bad rows.
///
/// Takes `store` rather than a borrowed `Connection`: a caught COPY failure
/// can leave Kùzu's internal transaction bookkeeping on that connection in a
/// state where the *next* statement fails immediately with `Invalid
/// transaction type to rollback.` (observed in production -- a Symbol-table
/// COPY's bad-PK retries left the connection wedged for the CALLS-table COPY
/// that followed on the same connection). None of these bulk loads are
/// wrapped in an explicit transaction, so sharing a connection across them
/// buys no atomicity -- asking `store` for a fresh one every attempt is
/// free of that risk and no more expensive (`GraphStore::connection` is a
/// cheap `Connection::new` per call).
pub(crate) fn copy_edges_with_bad_record_retry(
    store: &GraphStore,
    table: &str,
    mut pairs: Vec<(String, String)>,
    src_label: &str,
    dst_label: &str,
    edge_pq: &Path,
    scope: Scope,
) -> Result<()> {
    // Every attempt is a whole new COPY -- re-check growth each time
    // (#132 gap 1) rather than trusting the caller's once-per-call preflight.
    let mut gate = store.growth_gate(1);
    // ...and bound what the *loop* may spend, not just how big the store may
    // get (#157). Every attempt below re-COPYs the whole remaining batch, so
    // exhausting the attempt count costs `batch x MAX_BAD_RECORD_RETRIES`
    // with no bound in bytes.
    let mut budget = store.copy_retry_budget();
    // The endpoint pre-filter is a whole-batch fix, so it is worth at most
    // one attempt; if a missing endpoint is still reported afterwards the
    // cause is something the id sets cannot see, and the per-value drops
    // below take over.
    let mut prefiltered = false;
    for attempt in 0..MAX_BAD_RECORD_RETRIES {
        if pairs.is_empty() {
            return Ok(());
        }
        gate.tick()?;
        let conn = store.connection()?;
        // The file names each end by its key; `pairs` keeps the ids, for the fallback.
        let keys = key_pairs(&conn, scope, src_label, dst_label, &pairs)?;
        let refs: Vec<(&str, &str)> = keys.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        if parquet_loader::write_scoped_edge_parquet(edge_pq, &refs, scope.bit()).is_err() {
            break;
        }
        // Arms on the first attempt only; never fires on it, so a loop that
        // succeeds outright -- or that the pre-filter settles in one retry --
        // is untouched.
        budget.arm(std::fs::metadata(edge_pq).map(|m| m.len()).unwrap_or(0));
        if let Some(why) = budget.exceeded() {
            eprintln!(
                "warn: COPY {table} abandoning retries at attempt {}/{MAX_BAD_RECORD_RETRIES} -- \
                 {why}; falling back to UNWIND",
                attempt + 1
            );
            break;
        }
        match conn.query(&format!(
            "COPY {table} (views) FROM '{}'",
            fwd_slash_path(edge_pq)
        )) {
            Ok(_) => {
                let _ = std::fs::remove_file(edge_pq);
                return Ok(());
            }
            Err(e) => {
                let msg = e.to_string();
                if let Some(stop) = store.stop_if_committed_but_fold_failed(&msg) {
                    let _ = std::fs::remove_file(edge_pq);
                    return Err(stop);
                }
                if !prefiltered && msg.contains(MISSING_PK_MARKER) {
                    prefiltered = true;
                    let before = pairs.len();
                    match prefilter_pairs_against_existing(
                        store, &mut pairs, src_label, dst_label, scope,
                    ) {
                        Ok(()) if pairs.len() < before => {
                            eprintln!(
                                "warn: COPY {table} dropped {} pair(s) with a missing endpoint in one pass (attempt {}/{MAX_BAD_RECORD_RETRIES}), retrying",
                                before - pairs.len(),
                                attempt + 1
                            );
                            crate::last_run::note(
                                &format!("{table} edges dropped: missing endpoint"),
                                (before - pairs.len()) as u64,
                                "an endpoint names no node in the graph",
                            );
                            continue;
                        }
                        Ok(()) => {}
                        Err(pe) => eprintln!(
                            "warn: COPY {table} endpoint pre-filter failed ({pe}), falling back to per-value retries"
                        ),
                    }
                }
                if let Some(bad) = extract_bad_copy_value(&msg) {
                    let before = pairs.len();
                    let mut keys = keys.iter();
                    pairs.retain(|_| keys.next().is_some_and(|(a, b)| a != bad && b != bad));
                    if pairs.len() < before {
                        eprintln!(
                            "warn: COPY {table} dropped {} bad-PK record(s) (attempt {}/{MAX_BAD_RECORD_RETRIES}), retrying",
                            before - pairs.len(),
                            attempt + 1
                        );
                        crate::last_run::note(
                            &format!("{table} edges dropped: bad primary key"),
                            (before - pairs.len()) as u64,
                            &format!("the engine rejected {bad}"),
                        );
                        continue;
                    }
                }
                eprintln!("warn: COPY {table} via parquet failed ({e}), falling back to UNWIND");
                break;
            }
        }
    }
    let conn = store.connection()?;
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let outcome = unwind_edges_from_pairs(store, &conn, &refs, table, src_label, dst_label, scope);
    let _ = std::fs::remove_file(edge_pq);
    outcome
}

/// The statement that creates one edge per `{a: <src id>, b: <dst id>}`
/// row of `pairs_literal` (already escaped). Written as two `MATCH`
/// clauses on purpose: `MATCH (a:X), (b:Y) WHERE a.id = p.a AND b.id = p.b`
/// -- the shape every write path used until 2026-09-02 -- is planned by
/// lbug as CROSS_PRODUCT over full scans of both node tables, N x |X| x |Y|
/// per batch; sittir's 71-file incremental write spun a daemon at 100%
/// CPU for over 15 minutes on a 130k-symbol graph. This form plans as two
/// QUERY_PRIMARY_KEY_LOOKUPs (verified with EXPLAIN; see the test).
///
/// The split is needed *only* because `p.a` is a variable. A literal id
/// is pushed into a primary-key scan from either layout, so the
/// single-edge `MATCH (a:X), (b:Y) WHERE a.id = '..' AND b.id = '..'`
/// writes elsewhere in this crate are already optimal -- see
/// `only_variable_id_joins_need_the_split_match_form`.
///
/// Both ends are looked up in `scope`, and the edge is written with `scope`'s bit.
pub(crate) fn pair_edge_statement(
    src_label: &str,
    dst_label: &str,
    rel: &str,
    pairs_literal: &str,
    scope: Scope,
) -> String {
    pair_edge_statement_stamped(src_label, dst_label, rel, pairs_literal, scope, scope.bit())
}

/// [`pair_edge_statement`] writing `views` instead of the bit of `scope`: for an edge that
/// is put back as it was, which may belong to more views than the one that replaces it.
pub(crate) fn pair_edge_statement_stamped(
    src_label: &str,
    dst_label: &str,
    rel: &str,
    pairs_literal: &str,
    scope: Scope,
    views: i64,
) -> String {
    let in_view_a = scope.holds("a");
    let in_view_b = scope.holds("b");
    let (key_a, key_b) = (scope.key_col_for(src_label), scope.key_col_for(dst_label));
    format!(
        "UNWIND [{pairs_literal}] AS p MATCH (a:{src_label}) WHERE a.{key_a} = p.a AND {in_view_a} \
         MATCH (b:{dst_label}) WHERE b.{key_b} = p.b AND {in_view_b} \
         CREATE (a)-[:{rel} {{views: {views}}}]->(b)"
    )
}

/// [`pair_edge_statement`] with `MERGE`: for a batch that may already be
/// partly in the graph, where a keyless rel table would take a second copy
/// of every edge `CREATE` re-applies (#176). The ordinary write paths delete
/// a file's edges before re-creating them and keep the cheaper `CREATE`.
///
/// The edge it matches is one `scope` holds; one it creates gets `scope`'s bit.
pub(crate) fn pair_edge_merge_statement(
    src_label: &str,
    dst_label: &str,
    rel: &str,
    pairs_literal: &str,
    scope: Scope,
) -> String {
    let in_view_a = scope.holds("a");
    let in_view_b = scope.holds("b");
    let views = scope.bit();
    let (key_a, key_b) = (scope.key_col_for(src_label), scope.key_col_for(dst_label));
    format!(
        "UNWIND [{pairs_literal}] AS p MATCH (a:{src_label}) WHERE a.{key_a} = p.a AND {in_view_a} \
         MATCH (b:{dst_label}) WHERE b.{key_b} = p.b AND {in_view_b} \
         MERGE (a)-[:{rel} {{views: {views}}}]->(b)"
    )
}

/// The `{a, b}` literal list [`pair_edge_statement`] takes, for pairs of ids.
pub(crate) fn pair_literals(
    src_label: &str,
    dst_label: &str,
    pairs: &[(String, String)],
    scope: Scope,
) -> String {
    pairs
        .iter()
        .map(|(src, dst)| {
            format!(
                "{{a: {}, b: {}}}",
                scope.key_lit_for(src_label, src),
                scope.key_lit_for(dst_label, dst)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Pairs per write statement in [`write_absent_edges`].
const PAIRS_PER_WRITE: usize = 2000;

/// Appends the `rel` edges of `pairs` that [`absent_edges`] lets through, in
/// chunks. Every per-file and bulk writer of a keyless table calls this rather
/// than writing its own pair list.
pub(crate) fn write_absent_edges<S: AsRef<str>, D: AsRef<str>>(
    conn: &GatedConnection<'_>,
    src_label: &str,
    dst_label: &str,
    rel: &str,
    pairs: &[(S, D)],
    scope: Scope,
) -> Result<()> {
    write_absent_edges_stamped(conn, src_label, dst_label, rel, pairs, scope, scope.bit())
}

/// [`write_absent_edges`] writing `views` instead of the bit of `scope`. See
/// [`pair_edge_statement_stamped`].
pub(crate) fn write_absent_edges_stamped<S: AsRef<str>, D: AsRef<str>>(
    conn: &GatedConnection<'_>,
    src_label: &str,
    dst_label: &str,
    rel: &str,
    pairs: &[(S, D)],
    scope: Scope,
    views: i64,
) -> Result<()> {
    let owned: Vec<(String, String)> = pairs
        .iter()
        .map(|(src, dst)| (src.as_ref().to_string(), dst.as_ref().to_string()))
        .collect();
    let owned = absent_edges(conn, rel, src_label, dst_label, owned, scope)?;
    // A refused chunk fails the call: its edges are not in the graph, and a
    // caller must not report them written. The pairs of earlier chunks stay
    // written.
    for chunk in owned.chunks(PAIRS_PER_WRITE) {
        conn.query(&pair_edge_statement_stamped(
            src_label,
            dst_label,
            rel,
            &pair_literals(src_label, dst_label, chunk, scope),
            scope,
            views,
        ))?;
    }
    Ok(())
}

/// The edges of one table that carried one value of `views`, with the label of the rows
/// at both ends (`Symbol` for a symbol edge, `Module` for `IMPORTS`).
struct SavedEdges {
    label: &'static str,
    table: &'static str,
    views: i64,
    pairs: Vec<(String, String)>,
}

/// The edge between two modules that an edit of the imported file must carry: it is
/// written with the importing file, which an edit of the imported one does not rewrite.
const MODULE_EDGE_TABLE: &str = "IMPORTS";

/// The edges into the symbols and the modules of `files` that come from other files,
/// read before those rows are deleted and written back by [`Self::restore`].
///
/// Into the modules: the `IMPORTS` edges of the files that import one of `files`. An
/// importing file is not rewritten when the file it imports changes, so nothing else
/// writes that edge again until the next full index.
///
/// Cost follows the edges, not the files: one scoped read per table over the
/// rows that point into `files`, then one [`write_absent_edges`] per table.
/// A hub of 1,600 children costs 1,600 pairs and no re-extraction. A restored
/// edge is kept only where its target id still exists after the rewrite, so
/// an edge to a symbol that was renamed or removed is dropped, and a name that
/// now resolves to something new is not picked up (only the resolver does that).
#[derive(Default)]
pub(crate) struct IncomingEdges {
    saved: Vec<SavedEdges>,
    scope: Option<Scope>,
}

impl IncomingEdges {
    /// The edges `scope` holds into the symbols and the modules of `files`. Each keeps
    /// the `views` it had, so an edge more than one view holds is written back for all
    /// of them.
    pub(crate) fn capture(
        conn: &GatedConnection<'_>,
        files: &[&str],
        scope: Scope,
    ) -> Result<Self> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        let in_view = scope.holds_all(&["a", "r"]);
        let list: Vec<String> = files.iter().map(|f| format!("'{}'", escape(f))).collect();
        let list = list.join(", ");
        let mut saved = Vec::new();
        let tables = super::schema::SYMBOL_EDGE_TABLES
            .iter()
            .map(|&table| ("Symbol", table))
            .chain([("Module", MODULE_EDGE_TABLE)]);
        for (label, table) in tables {
            let rows = conn
                .query(&format!(
                    "MATCH (a:{label})-[r:{table}]->(b:{label}) \
                     WHERE {in_view} AND b.file IN [{list}] AND NOT (a.file IN [{list}]) \
                     RETURN a.id, b.id, r.views"
                ))
                .map_err(|e| anyhow::anyhow!("reading the incoming {table} edges: {e}"))?;
            let mut by_views: std::collections::BTreeMap<i64, Vec<(String, String)>> =
                std::collections::BTreeMap::new();
            for row in rows.filter(|row| row.len() >= 3) {
                let views = match &row[2] {
                    kuzu::Value::Int64(v) => *v,
                    _ => scope.bit(),
                };
                by_views.entry(views).or_default().push((
                    raw_string(&row[0]).to_string(),
                    raw_string(&row[1]).to_string(),
                ));
            }
            for (views, pairs) in by_views {
                saved.push(SavedEdges {
                    label,
                    table,
                    views,
                    pairs,
                });
            }
        }
        Ok(Self {
            saved,
            scope: Some(scope),
        })
    }

    /// Writes the captured edges back. Call after the replaced symbols and modules
    /// exist again: in the transaction of their delete where the write is one, after
    /// the loads where it is not (a batch the bulk loader takes). An edge whose target
    /// was not written again (a removed file, a removed symbol) is dropped.
    pub(crate) fn restore(self, conn: &GatedConnection<'_>) -> Result<()> {
        let Some(scope) = self.scope else {
            return Ok(());
        };
        for edges in self.saved {
            write_absent_edges_stamped(
                conn,
                edges.label,
                edges.label,
                edges.table,
                &edges.pairs,
                scope,
                edges.views,
            )?;
        }
        Ok(())
    }
}

/// Source ids per existence query in [`absent_edges`].
const EXISTING_SOURCES_PER_QUERY: usize = 1000;

/// From this many sources a chunk is looked up with [`existing_edges_unwind`]; below it
/// with [`existing_edges_in_list`].
///
/// 100 is a crossover MEASURED on one graph, not a property of the query forms. Read-only
/// on one 498,436-symbol graph (the rule-library snapshot), median of 5, CALLS, READS and
/// REFERENCES alike: the IN-list form costs 5 ms for 1 source, 8 ms for 10, 34 ms for 100
/// and 285-288 ms for 1,000; the UNWIND form costs a flat 25-35 ms for 1, 10 and 100
/// sources, and 38-44 ms for 1,000. An incremental one-file index asks about a handful of
/// sources per edge table. A different engine version or a graph of a very different size
/// or shape could move the crossover; re-measure both forms at 1, 10, 100 and 1,000
/// sources before changing this number.
const UNWIND_FROM_SOURCES: usize = 100;

/// The edges of `table` that start at one of `sources`, as `(source id, target id)`.
fn existing_edges_of(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    sources: &[&str],
    scope: Scope,
) -> Result<Vec<(String, String)>> {
    if sources.len() < UNWIND_FROM_SOURCES {
        existing_edges_in_list(conn, table, src_label, dst_label, sources, scope)
    } else {
        existing_edges_unwind(conn, table, src_label, dst_label, sources, scope)
    }
}

fn id_literals(label: &str, sources: &[&str], scope: Scope) -> String {
    sources
        .iter()
        .map(|s| scope.key_lit_for(label, s))
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_edge_rows(
    conn: &GatedConnection<'_>,
    table: &str,
    query: &str,
) -> Result<Vec<(String, String)>> {
    let rows = conn
        .query(query)
        .map_err(|e| anyhow::anyhow!("reading the existing {table} edges: {e}"))?;
    Ok(rows
        .filter(|row| row.len() >= 2)
        .map(|row| {
            (
                raw_string(&row[0]).to_string(),
                raw_string(&row[1]).to_string(),
            )
        })
        .collect())
}

/// `WHERE a.id IN [...]`: cheap for a few sources, and the cost grows with their number.
fn existing_edges_in_list(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    sources: &[&str],
    scope: Scope,
) -> Result<Vec<(String, String)>> {
    let in_view = scope.holds_all(&["a", "r"]);
    read_edge_rows(
        conn,
        table,
        &format!(
            "MATCH (a:{src_label})-[r:{table}]->(b:{dst_label}) WHERE a.{} IN [{}] AND {in_view} RETURN a.id, b.id",
            scope.key_col_for(src_label),
            id_literals(src_label, sources, scope)
        ),
    )
}

/// `UNWIND [...] AS x MATCH (a {id: x})`: a flat cost, so it wins for many sources. EXPLAIN
/// of this form shows two table scans and four hash joins and no primary-key scan, so the
/// gain is the measured one and not a key lookup.
fn existing_edges_unwind(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    sources: &[&str],
    scope: Scope,
) -> Result<Vec<(String, String)>> {
    let in_view = scope.holds_all(&["a", "r"]);
    read_edge_rows(
        conn,
        table,
        &format!(
            "UNWIND [{}] AS x MATCH (a:{src_label} {{{}: x}})-[r:{table}]->(b:{dst_label}) WHERE {in_view} RETURN a.id, b.id",
            id_literals(src_label, sources, scope),
            scope.key_col_for(src_label)
        ),
    )
}

/// A batch of at least this many pairs is checked with [`existing_edges_join`]; a smaller
/// one with the per-source lookups ([`existing_edges_of`]), unless it names an id holding
/// control whitespace (the join is the only form that can read a raw-stored one).
///
/// 100 is a crossover MEASURED on one graph, as [`UNWIND_FROM_SOURCES`] is, not a property of
/// the two forms. CALLS on the 498,436-symbol rule-library snapshot, one pass, 2 runs: the
/// per-source form costs 5-8 ms for 1 pair, 8-15 ms for 10, 36 ms for 100, 52-55 ms for 1,000
/// and 371-381 ms for 10,000 (about 25-35 us a pair at 149k: 3-5 s); the join costs a flat
/// 34-38 ms for 1, 10 and 100 pairs, 38 ms for 1,000 and 42-49 ms for 10,000, since it
/// scans the edge table once whatever the batch. An incremental index asks about a handful.
/// Re-measure both forms at 1, 10, 100, 1,000 and 10,000 pairs before changing this number.
const JOIN_FROM_PAIRS: usize = 100;

/// The edges of `table` that join one of `probes`, as the stored `(source id, target id)`.
///
/// The probes travel in a Parquet file and the statement is one join, not a Cypher literal of
/// ids: the database parses a literal at a cost per id, and the per-source form scans the edge
/// table once per chunk of 1,000 sources (see [`existing_edges_unwind`]). The ids are matched
/// exactly as the file spells them, so a raw-stored id (the bulk COPY stores one as spelled)
/// is found by the probe that spells it raw, which no literal can do (`escape` folds).
fn existing_edges_join(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    probes: &[(&str, &str)],
    scope: Scope,
) -> Result<Vec<(String, String)>> {
    let in_view = scope.holds_all(&["a", "r"]);
    use arrow::array::StringArray;
    use arrow::datatypes::DataType;

    // The file is data, where no marker can stand: it names each end by its key.
    let sources = probes
        .iter()
        .map(|(s, _)| key_value(conn, scope, src_label, s))
        .collect::<Result<Vec<_>>>()?;
    let targets = probes
        .iter()
        .map(|(_, t)| key_value(conn, scope, dst_label, t))
        .collect::<Result<Vec<_>>>()?;
    let (key_a, key_b) = (scope.key_col_for(src_label), scope.key_col_for(dst_label));
    let sources = StringArray::from(sources);
    let targets = StringArray::from(targets);
    let path = staging_parquet("infigraph_absent_edges");
    let result = parquet_loader::write_node_parquet(
        &path,
        &[("s", DataType::Utf8), ("t", DataType::Utf8)],
        vec![std::sync::Arc::new(sources), std::sync::Arc::new(targets)],
    )
    .and_then(|()| {
        read_edge_rows(
            conn,
            table,
            &format!(
                "LOAD FROM '{}' WITH s, t MATCH (a:{src_label})-[r:{table}]->(b:{dst_label}) \
                 WHERE a.{key_a} = s AND b.{key_b} = t AND {in_view} RETURN a.id, b.id",
                fwd_slash_path(&path)
            ),
        )
    });
    let _ = std::fs::remove_file(&path);
    result
}

/// The `(source, target)` pairs of `table` the graph does not hold yet, each
/// once, in their original order.
///
/// Every writer of a keyless edge table (CALLS, INHERITS, ...) comes through
/// here, because such a table has no uniqueness: a COPY or CREATE appends
/// whatever it is handed, and an edge written twice stays twice. The check
/// covers the edges already in the graph and repeats inside `pairs`; a pair is judged in
/// the form a writer stores (see [`literal_round_trip`]), and the graph's own edges are
/// compared as they are read, not folded (see the comment in the body). A small batch looks
/// up only its own sources, in chunks, so its cost follows the batch, not the size of the
/// table; from [`JOIN_FROM_PAIRS`] pairs (or with a control-whitespace id) one join against
/// the pairs themselves does it, at a flat cost.
pub(crate) fn absent_edges(
    conn: &GatedConnection<'_>,
    table: &str,
    src_label: &str,
    dst_label: &str,
    pairs: Vec<(String, String)>,
    scope: Scope,
) -> Result<Vec<(String, String)>> {
    if pairs.is_empty() {
        return Ok(pairs);
    }
    let mut present: HashSet<(String, String)> = HashSet::new();
    let holds_control_whitespace = pairs
        .iter()
        .any(|(src, dst)| has_control_whitespace(src) || has_control_whitespace(dst));
    if pairs.len() >= JOIN_FROM_PAIRS || holds_control_whitespace {
        // Each pair as spelled and, when it differs, as a writer stores it: the graph holds
        // whichever form the path that wrote the edge used.
        let folded: Vec<(String, String)> = pairs
            .iter()
            .filter(|(src, dst)| has_control_whitespace(src) || has_control_whitespace(dst))
            .map(|(src, dst)| (literal_round_trip(src), literal_round_trip(dst)))
            .collect();
        let probes: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(src, dst)| (src.as_str(), dst.as_str()))
            .chain(folded.iter().map(|(src, dst)| (src.as_str(), dst.as_str())))
            .collect();
        present.extend(existing_edges_join(
            conn, table, src_label, dst_label, &probes, scope,
        )?);
    } else {
        let sources: Vec<&str> = pairs
            .iter()
            .map(|(src, _)| src.as_str())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for chunk in sources.chunks(EXISTING_SOURCES_PER_QUERY) {
            present.extend(existing_edges_of(
                conn, table, src_label, dst_label, chunk, scope,
            )?);
        }
    }
    // `escape` folds control whitespace to a space when an id is written, so the pair a writer
    // stores is the folded one: `line\nbreak` and `line break` are one edge, the one the graph
    // holds or the one about to be written. `present` is NOT folded, because the graph has no
    // single stored form: the bulk COPY path stores an id as spelled, so `d\ne` and `d e` can
    // be two nodes, and folding the stored side would hide the edge to one behind the edge to
    // the other. A pair is therefore dropped when it is in `present` as spelled, or when its
    // folded form is, or when its folded form is already queued. Both forms are looked up
    // (the join probes each pair as spelled and folded), so an edge is found whichever way
    // either end was stored. The per-source form, used for a small batch with no such id,
    // cannot spell a raw id in its literal, which is why a batch holding one never uses it.
    // The pairs handed back keep the spelling they came in with.
    let mut queued: HashSet<(String, String)> = HashSet::new();
    Ok(pairs
        .into_iter()
        .filter(|pair| {
            if present.contains(pair) {
                return false;
            }
            let stored = (literal_round_trip(&pair.0), literal_round_trip(&pair.1));
            !present.contains(&stored) && queued.insert(stored)
        })
        .collect())
}

/// One parent to many children (CONTAINS, DEFINES): the parent by primary
/// key, then each child id of `child_ids_literal` (already escaped, quoted)
/// by primary-key lookup -- not `s.id IN [...]`, which full-scans the
/// child table under a FILTER. See `pair_edge_statement`.
pub(crate) fn fanout_edge_statement<S: AsRef<str>>(
    parent_label: &str,
    child_label: &str,
    rel: &str,
    parent_id: &str,
    child_ids: &[S],
    scope: Scope,
) -> String {
    let in_view_m = scope.holds("m");
    let in_view_s = scope.holds("s");
    let views = scope.bit();
    let parent_is = scope.id_is_for(parent_label, "m", parent_id);
    let child_key = scope.key_col_for(child_label);
    let child_ids_literal = child_ids
        .iter()
        .map(|id| scope.key_lit_for(child_label, id.as_ref()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "MATCH (m:{parent_label}) WHERE {parent_is} AND {in_view_m} \
         UNWIND [{child_ids_literal}] AS cid MATCH (s:{child_label}) WHERE s.{child_key} = cid AND {in_view_s} \
         CREATE (m)-[:{rel} {{views: {views}}}]->(s)"
    )
}

/// Whether `file` is a dependency lockfile: machine-generated, often enormous,
/// and of no navigational value -- `index_manifests` already extracts the
/// dependency data from the manifests these are locked against. sittir's
/// `pnpm-lock.yaml` alone contributed 3,498 symbols.
///
/// Consulted at file discovery (`CodeIndex::collect_files` and the watch
/// producer) so these never enter the graph, and still consulted by
/// [`classify_file`] for anything an older index already stored.
///
/// Note on reach: discovery gates on `registry.for_file`, so an extension with
/// no language pack is already filtered before this is asked. In practice that
/// means this only changes the outcome for `pnpm-lock.yaml` (a `.yaml` pack)
/// and `package-lock.json` (a `.json` pack). `.lock` and `go.sum` are listed
/// for complete *classification*, not because they alter discovery today.
pub fn is_lockfile(file: &str) -> bool {
    let fl = file.to_ascii_lowercase();
    fl.ends_with("-lock.yaml")
        || fl.ends_with(".lock")
        || fl == "go.sum"
        || fl.ends_with("/go.sum")
        || fl.contains("pnpm-lock")
        || fl.contains("package-lock")
        || fl.contains("yarn.lock")
}

pub fn classify_file(file: &str) -> &'static str {
    if is_lockfile(file) {
        return "config";
    }
    let fl = file.to_ascii_lowercase();
    if fl.ends_with(".md") || fl.contains("/docs/") || fl.contains("/doc/") {
        return "docs";
    }
    if fl.ends_with(".yaml") || fl.ends_with(".yml") || fl.ends_with(".json") {
        if fl.contains("test")
            || fl.contains("eval")
            || fl.contains("golden")
            || fl.contains("dataset")
            || fl.contains("fixture")
        {
            return "test";
        }
        return "config";
    }
    if fl.contains("/test/")
        || fl.contains("/tests/")
        || fl.contains("/__tests__/")
        || fl.contains("/__mocks__/")
        || fl.starts_with("test_")
        || fl.contains("/test_")
        || fl.contains(".test.")
        || fl.contains(".spec.")
        || fl.contains("/e2e/")
        || fl.starts_with("e2e/")
        || fl.contains("/fixtures/")
        || fl.starts_with("fixtures/")
        || fl.contains("/testdata/")
        || fl.starts_with("testdata/")
        || fl.starts_with("__tests__/")
        || fl.starts_with("__mocks__/")
    {
        return "test";
    }
    "impl"
}

#[cfg(test)]
mod tests {
    use crate::GraphStore;

    use super::{
        check_disk_headroom, check_graph_growth_ratio, classify_file,
        copy_edges_with_bad_record_retry, extract_bad_copy_value, floorless_infigraph_dir,
        graph_growth_ratio, is_lockfile, prefilter_pairs_against_existing, read_healthy_size,
        resolve_import_candidate, stamp_healthy_graph_size, stamp_healthy_graph_size_if_unset,
        unwind_edges_from_pairs, GRAPH_MAX_BYTES_ENV, MAX_BAD_RECORD_RETRIES,
    };

    /// The estimate is the length of the extractions' JSON, as it always
    /// was; it is now counted without building that JSON (#150).
    #[test]
    fn the_write_estimate_is_the_json_length_of_the_extractions() {
        use crate::model::{FileExtraction, Relation, RelationKind, Span, Symbol, SymbolKind};
        let span = Span {
            file: "a.py".into(),
            start_line: 1,
            start_col: 0,
            end_line: 9,
            end_col: 4,
        };
        let extractions: Vec<FileExtraction> = (0..3)
            .map(|i| FileExtraction {
                file: format!("src/f{i}.py"),
                language: "python".into(),
                content_hash: "abc".into(),
                symbols: vec![Symbol {
                    id: format!("src/f{i}.py::f"),
                    name: "f \"quoted\" \u{e9}".into(),
                    kind: SymbolKind::Function,
                    span: span.clone(),
                    signature_hash: "h".into(),
                    parent: None,
                    language: "python".into(),
                    visibility: Some("public".into()),
                    docstring: Some("line one\nline two".into()),
                    complexity: 3,
                    parameters: Some("(x, y)".into()),
                    return_type: None,
                    scip_id: None,
                }],
                relations: vec![Relation {
                    source_id: format!("src/f{i}.py::f"),
                    target_id: "src/g.py::g".into(),
                    kind: RelationKind::Calls,
                    span: Some(span.clone()),
                    receiver: Some("self".into()),
                }],
                statements: Vec::new(),
            })
            .collect();
        let json_len = serde_json::to_vec(&extractions).unwrap().len() as u64;
        assert!(json_len > 0);
        assert_eq!(
            super::estimate_extractions_write_bytes(&extractions),
            json_len
        );
        assert_eq!(super::estimate_extractions_write_bytes(&[]), 2);
    }

    /// A store holding Symbol nodes `s0..s{n}` and nothing else.
    fn store_with_symbols(dir: &std::path::Path, n: usize) -> super::super::GraphStore {
        let store = super::super::GraphStore::open(&dir.join(crate::graph::names::STEM)).unwrap();
        {
            let conn = store.connection().unwrap();
            for i in 0..n {
                conn.query(&format!(
                    "CREATE (s:Symbol {{vkey: 'v0:a.py::s{i}', id: 'a.py::s{i}', name: 's{i}', kind: 'Function', file: 'a.py'}})"
                ))
                .unwrap();
            }
        }
        store
    }

    fn calls_edge_count(store: &super::super::GraphStore) -> usize {
        let conn = store.connection().unwrap();
        let mut r = conn
            .query("MATCH ()-[r:CALLS]->() RETURN count(r)")
            .unwrap();
        r.next()
            .and_then(|row| row.first().map(|v| v.to_string()))
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap()
    }

    /// A file holding one class per name, and no relations.
    pub(crate) fn extraction_of(file: &str, names: &[&str]) -> crate::model::FileExtraction {
        use crate::model::{FileExtraction, Span, Symbol, SymbolKind};
        let span = Span {
            file: file.into(),
            start_line: 1,
            start_col: 0,
            end_line: 2,
            end_col: 0,
        };
        FileExtraction {
            file: file.into(),
            language: "python".into(),
            content_hash: "abc".into(),
            symbols: names
                .iter()
                .map(|name| Symbol {
                    id: format!("{file}::{name}"),
                    name: name.to_string(),
                    kind: SymbolKind::Class,
                    span: span.clone(),
                    signature_hash: "h".into(),
                    parent: None,
                    language: "python".into(),
                    visibility: Some("public".into()),
                    docstring: None,
                    complexity: 1,
                    parameters: None,
                    return_type: None,
                    scip_id: None,
                })
                .collect(),
            relations: Vec::new(),
            statements: Vec::new(),
        }
    }

    pub(crate) fn inherits_count(store: &super::super::GraphStore) -> usize {
        let conn = store.connection().unwrap();
        let mut r = conn
            .query("MATCH ()-[r:INHERITS]->() RETURN count(r)")
            .unwrap();
        r.next()
            .and_then(|row| row.first().map(|v| v.to_string()))
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
    }

    /// A chunk the database refuses must fail the write, not vanish: the
    /// caller is told its edges were not written. A read-only store passes
    /// the existence check (a read) and refuses the CREATE (a write).
    #[test]
    fn a_refused_chunk_write_fails_the_call() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(crate::graph::names::STEM);
        {
            let store = super::super::GraphStore::open(&path).unwrap();
            store
                .upsert_file(
                    &extraction_of("child.py", &["Child"]),
                    crate::graph::Scope::SOLE,
                )
                .unwrap();
            store
                .upsert_file(
                    &extraction_of("base.py", &["Base"]),
                    crate::graph::Scope::SOLE,
                )
                .unwrap();
        }
        let store = super::super::GraphStore::open_read_only(&path).unwrap();
        let conn = store.connection().unwrap();
        let res = super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "INHERITS",
            &[("child.py::Child", "base.py::Base")],
            crate::graph::Scope::SOLE,
        );
        assert!(
            res.is_err(),
            "a chunk the database refused must fail the call, not be dropped"
        );
    }

    #[test]
    fn replacing_a_file_keeps_the_edges_other_files_hold_into_it() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        store
            .upsert_file(
                &extraction_of("base.py", &["Base"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        store
            .upsert_file(
                &extraction_of("child.py", &["Child"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        {
            let conn = store.connection().unwrap();
            super::write_absent_edges(
                &conn,
                "Symbol",
                "Symbol",
                "INHERITS",
                &[("child.py::Child", "base.py::Base")],
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        }

        store
            .upsert_file(
                &extraction_of("base.py", &["Base"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();

        assert_eq!(
            inherits_count(&store),
            1,
            "base.py was replaced; child.py's edge into it must survive"
        );
    }

    /// The cost bound for a hub: 1,600 children extend one base. Replacing the
    /// base writes back 1,600 edges; no child file is re-extracted.
    #[test]
    fn replacing_a_hub_restores_every_child_edge_in_one_write() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        let children: Vec<String> = (0..1600).map(|i| format!("C{i}")).collect();
        let child_names: Vec<&str> = children.iter().map(String::as_str).collect();
        store
            .upsert_file(
                &extraction_of("child.py", &child_names),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        store
            .upsert_file(
                &extraction_of("base.py", &["Base"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        let edges: Vec<(String, String)> = children
            .iter()
            .map(|c| (format!("child.py::{c}"), "base.py::Base".to_string()))
            .collect();
        {
            let conn = store.connection().unwrap();
            super::write_absent_edges(
                &conn,
                "Symbol",
                "Symbol",
                "INHERITS",
                &edges,
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        }
        assert_eq!(inherits_count(&store), 1600);

        store
            .upsert_file(
                &extraction_of("base.py", &["Base"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();

        assert_eq!(inherits_count(&store), 1600);
    }

    #[test]
    fn an_edge_into_a_symbol_the_replacement_no_longer_has_is_not_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        store
            .upsert_file(
                &extraction_of("base.py", &["Base"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        store
            .upsert_file(
                &extraction_of("child.py", &["Child"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        {
            let conn = store.connection().unwrap();
            super::write_absent_edges(
                &conn,
                "Symbol",
                "Symbol",
                "INHERITS",
                &[("child.py::Child", "base.py::Base")],
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        }

        store
            .upsert_file(
                &extraction_of("base.py", &["Renamed"]),
                crate::graph::Scope::SOLE,
            )
            .unwrap();

        assert_eq!(
            inherits_count(&store),
            0,
            "base.py::Base is gone, so the edge to it has no target to restore to"
        );
    }

    /// The daemon's path: a batch that replaces a file goes through
    /// `upsert_files_bulk`. One extraction takes the per-file UNWIND branch;
    /// more than 100 take the Parquet COPY branch. Both must keep the edge.
    #[test]
    fn a_batch_replacing_a_file_keeps_the_edges_into_it_on_both_write_paths() {
        use crate::graph::backend::GraphBackend;
        for unrelated in [0usize, 100] {
            let tmp = tempfile::tempdir().unwrap();
            let store = super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM))
                .unwrap();
            store
                .upsert_file(
                    &extraction_of("base.py", &["Base"]),
                    crate::graph::Scope::SOLE,
                )
                .unwrap();
            store
                .upsert_file(
                    &extraction_of("child.py", &["Child"]),
                    crate::graph::Scope::SOLE,
                )
                .unwrap();
            {
                let conn = store.connection().unwrap();
                super::write_absent_edges(
                    &conn,
                    "Symbol",
                    "Symbol",
                    "INHERITS",
                    &[("child.py::Child", "base.py::Base")],
                    crate::graph::Scope::SOLE,
                )
                .unwrap();
            }
            let backend = crate::graph::kuzu_backend::KuzuBackend::from_store(store);
            let mut batch = vec![extraction_of("base.py", &["Base"])];
            batch
                .extend((0..unrelated).map(|i| extraction_of(&format!("other{i}.py"), &["Other"])));

            backend.upsert_files_bulk(&batch, false).unwrap();

            assert_eq!(
                inherits_count(&backend.store()),
                1,
                "a batch of {} extraction(s) replacing base.py",
                batch.len()
            );
        }
    }

    fn write_calls(store: &super::super::GraphStore, pairs: &[(&str, &str)]) {
        let conn = store.connection().unwrap();
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            pairs,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
    }

    #[test]
    fn writing_the_same_pairs_again_adds_no_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 3);
        let pairs = [("a.py::s0", "a.py::s1"), ("a.py::s1", "a.py::s2")];

        write_calls(&store, &pairs);
        write_calls(&store, &pairs);
        write_calls(&store, &pairs);

        assert_eq!(calls_edge_count(&store), 2, "one row per distinct pair");
    }

    #[test]
    fn a_batch_repeating_a_pair_or_an_existing_edge_writes_only_the_new_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 3);
        write_calls(&store, &[("a.py::s0", "a.py::s1")]);

        let batch: Vec<(String, String)> = vec![
            ("a.py::s0".into(), "a.py::s1".into()),
            ("a.py::s0".into(), "a.py::s2".into()),
            ("a.py::s0".into(), "a.py::s2".into()),
        ];
        let conn = store.connection().unwrap();
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            batch,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(
            fresh,
            vec![("a.py::s0".to_string(), "a.py::s2".to_string())],
            "the existing edge and the in-batch repeat are both dropped"
        );
    }

    /// A batch of any size finds its existing edges, on either side of the cutover.
    #[test]
    fn absent_edges_drops_existing_edges_below_and_above_the_unwind_cutover() {
        for n in [
            1,
            super::UNWIND_FROM_SOURCES - 1,
            super::UNWIND_FROM_SOURCES,
            250,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let store = store_with_symbols(tmp.path(), n + 1);
            let pairs: Vec<(String, String)> = (0..n)
                .map(|i| (format!("a.py::s{i}"), format!("a.py::s{}", i + 1)))
                .collect();
            let refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            write_calls(&store, &refs);
            let conn = store.connection().unwrap();
            let fresh = super::absent_edges(
                &conn,
                "CALLS",
                "Symbol",
                "Symbol",
                pairs,
                crate::graph::Scope::SOLE,
            )
            .unwrap();
            assert!(fresh.is_empty(), "n={n}: every edge exists: {fresh:?}");
        }
    }

    /// The lookup form changed from `WHERE a.id IN [...]` to `UNWIND ... {id: x}`. The two
    /// must return the same rows, including for ids that need escaping in the literal.
    #[test]
    fn the_unwind_lookup_returns_what_the_in_list_lookup_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        let ids: Vec<String> = vec![
            "plain".into(),
            "it's".into(),
            "back\\slash".into(),
            "quo\"te".into(),
            "tail\\".into(),
            "\\'mixed\\\"'".into(),
            "caf\u{e9}::\u{65e5}\u{672c}".into(),
            "line\nbreak".into(),
            "a b\ttab".into(),
            "{id: 'x'}".into(),
            "$param".into(),
            "".into(),
        ];
        {
            let conn = store.connection().unwrap();
            for id in &ids {
                conn.query(&format!(
                    "CREATE (s:Symbol {{vkey: 'v0:{0}', id: '{0}', name: 'n', kind: 'Function', file: 'a.py'}})",
                    super::escape(id)
                ))
                .unwrap();
            }
        }
        // `escape` folds control whitespace to spaces (`literal_round_trip`), so an id with a
        // newline or tab is STORED as its folded form, and that is the id an edge names. The
        // raw ids still go into both lookups below, which fold them the same way.
        let stored: Vec<String> = ids.iter().map(|id| super::literal_round_trip(id)).collect();
        // every id calls the next one, and the first calls the last
        let pairs: Vec<(String, String)> = (0..stored.len())
            .map(|i| (stored[i].clone(), stored[(i + 1) % stored.len()].clone()))
            .collect();
        let conn = store.connection().unwrap();
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &refs,
            crate::graph::Scope::SOLE,
        )
        .unwrap();

        let sources: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
        let in_list: std::collections::BTreeSet<(String, String)> = super::existing_edges_in_list(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            &sources,
            crate::graph::Scope::SOLE,
        )
        .unwrap()
        .into_iter()
        .collect();
        let unwind: std::collections::BTreeSet<(String, String)> = super::existing_edges_unwind(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            &sources,
            crate::graph::Scope::SOLE,
        )
        .unwrap()
        .into_iter()
        .collect();

        // not two empty results: the IN-list form finds every edge written above
        assert_eq!(
            in_list.len(),
            ids.len(),
            "the IN-list form finds every edge: {in_list:?}"
        );
        assert_eq!(unwind, in_list);
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            pairs,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert!(
            fresh.is_empty(),
            "every edge exists, so none is absent: {fresh:?}"
        );
    }

    /// `escape` folds control whitespace to a space, so an id with a newline or tab is STORED
    /// as its folded form. `absent_edges` must judge a pair in that stored form: an edge
    /// written once for `line\nbreak` is the edge for `line break`, and asking again with
    /// either spelling must not offer it a second time (a keyless edge table would keep both).
    #[test]
    fn a_pair_with_a_newline_or_tab_is_compared_in_its_stored_form() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        {
            let conn = store.connection().unwrap();
            for id in ["line break", "a b tab", "plain"] {
                conn.query(&format!(
                    "CREATE (s:Symbol {{vkey: 'v0:{id}', id: '{id}', name: 'n', kind: 'Function', file: 'a.py'}})"
                ))
                .unwrap();
            }
        }
        let conn = store.connection().unwrap();
        // written once, named with the raw characters
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &[("line\nbreak", "a b\ttab")],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(calls_edge_count(&store), 1);

        let again: Vec<(String, String)> = vec![
            ("line\nbreak".into(), "a b\ttab".into()),
            ("line break".into(), "a b tab".into()),
            ("line\nbreak".into(), "plain".into()),
            ("line break".into(), "plain".into()),
        ];
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            again,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(
            fresh,
            vec![("line\nbreak".to_string(), "plain".to_string())],
            "the written edge is present in either spelling, and the two spellings of the new \
             one are one edge"
        );

        // and through the real writer: both spellings of the new edge, offered together,
        // leave exactly one new row, and offering all four again adds nothing
        let all = [
            ("line\nbreak", "a b\ttab"),
            ("line break", "a b tab"),
            ("line\nbreak", "plain"),
            ("line break", "plain"),
        ];
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &all,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(
            calls_edge_count(&store),
            2,
            "one written edge and one new edge"
        );
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &all,
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(calls_edge_count(&store), 2, "a replay writes nothing");
    }

    /// A graph whose nodes came through the bulk COPY path, which stores an id exactly as it
    /// is spelled (`upsert_all_parquet_conn` does not fold), with one CALLS edge per
    /// `(source, target)` of `calls`. Every listed id is a Function of `a.py`.
    fn bulk_graph(
        ids: &[&str],
        calls: &[(&str, &str)],
    ) -> (tempfile::TempDir, super::super::GraphStore) {
        use crate::model::{FileExtraction, Relation, RelationKind, Span, Symbol, SymbolKind};
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        let symbol = |id: &str| Symbol {
            scip_id: None,
            id: id.to_string(),
            name: "n".to_string(),
            kind: SymbolKind::Function,
            span: Span {
                file: "a.py".to_string(),
                start_line: 1,
                start_col: 0,
                end_line: 2,
                end_col: 0,
            },
            signature_hash: format!("hash_{id}"),
            parent: None,
            language: "python".to_string(),
            visibility: None,
            docstring: None,
            complexity: 1,
            parameters: None,
            return_type: None,
        };
        store
            .upsert_all_parquet(
                &[FileExtraction {
                    file: "a.py".to_string(),
                    language: "python".to_string(),
                    content_hash: "h".to_string(),
                    symbols: ids.iter().map(|id| symbol(id)).collect(),
                    relations: calls
                        .iter()
                        .map(|(src, dst)| Relation {
                            source_id: src.to_string(),
                            target_id: dst.to_string(),
                            kind: RelationKind::Calls,
                            span: None,
                            receiver: None,
                        })
                        .collect(),
                    statements: vec![],
                }],
                crate::graph::Scope::SOLE,
            )
            .unwrap();
        (tmp, store)
    }

    /// The bulk COPY path can store `d\ne` raw beside a distinct node `d e`. A stored edge to
    /// the raw one is not the edge to the folded one, so a new pair naming `d e` is absent
    /// and must be written, and written once.
    #[test]
    fn an_edge_to_a_raw_stored_target_does_not_hide_the_edge_to_its_folded_twin() {
        let (_tmp, store) = bulk_graph(&["src", "d\ne", "d e"], &[("src", "d\ne")]);
        assert_eq!(
            calls_edge_count(&store),
            1,
            "the raw edge came through the COPY"
        );
        let conn = store.connection().unwrap();

        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            vec![("src".into(), "d e".into())],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(fresh, vec![("src".to_string(), "d e".to_string())]);

        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &[("src", "d e")],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(
            calls_edge_count(&store),
            2,
            "the folded twin got its own edge"
        );
        super::write_absent_edges(
            &conn,
            "Symbol",
            "Symbol",
            "CALLS",
            &[("src", "d e")],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(calls_edge_count(&store), 2, "a replay adds nothing");
    }

    /// A raw-stored SOURCE (`r\nsrc`, written by the bulk COPY as spelled) is found by its edges,
    /// as a raw target is. The id-literal lookup could not do it: it folds the sources it is
    /// given, so the raw node's edges were never read and the pair was offered again. A batch
    /// that holds such an id is looked up by the pairs themselves (see `existing_edges_join`).
    /// This test pinned the old limit ("known limit"); it was changed on purpose.
    #[test]
    fn a_raw_stored_source_is_found_by_its_edges_like_a_raw_target() {
        let (_tmp, store) = bulk_graph(
            &["r\nsrc", "t", "src", "d\ne"],
            &[("r\nsrc", "t"), ("src", "d\ne")],
        );
        assert_eq!(calls_edge_count(&store), 2);
        let conn = store.connection().unwrap();
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            vec![("r\nsrc".into(), "t".into()), ("src".into(), "d\ne".into())],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert!(
            fresh.is_empty(),
            "both raw-stored edges are recognised: {fresh:?}"
        );
    }

    /// A source stored FOLDED (`f src`, written through a literal) is found by a batch that
    /// spells it with the control character: the pair a writer stores is the folded one.
    #[test]
    fn a_folded_stored_source_is_found_by_a_batch_that_spells_it_raw() {
        let (_tmp, store) = bulk_graph(&["f src", "t"], &[("f src", "t")]);
        assert_eq!(calls_edge_count(&store), 1);
        let conn = store.connection().unwrap();
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            vec![("f\tsrc".into(), "t".into())],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert!(fresh.is_empty(), "{fresh:?}");
    }

    /// A raw node and its folded twin are two nodes. An edge from the raw one is not the edge
    /// from the folded one, in either direction of the lookup.
    #[test]
    fn a_raw_source_and_its_folded_twin_keep_their_own_edges() {
        let (_tmp, store) = bulk_graph(&["s\nx", "s x", "t"], &[("s\nx", "t")]);
        let conn = store.connection().unwrap();
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            vec![("s x".into(), "t".into())],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(
            fresh,
            vec![("s x".to_string(), "t".to_string())],
            "the folded twin has no edge of its own yet"
        );
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            vec![("s\nx".into(), "t".into())],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert!(fresh.is_empty(), "the raw one has its edge: {fresh:?}");
    }

    #[test]
    fn absent_edges_checks_every_source_chunk_not_only_the_first() {
        let tmp = tempfile::tempdir().unwrap();
        let n = super::EXISTING_SOURCES_PER_QUERY + 50;
        let store = store_with_symbols(tmp.path(), n);
        // A source in the second lookup chunk already has its edge.
        let late = format!("a.py::s{}", n - 1);
        write_calls(&store, &[(late.as_str(), "a.py::s0")]);

        let batch: Vec<(String, String)> = (0..n)
            .map(|i| (format!("a.py::s{i}"), "a.py::s0".to_string()))
            .collect();
        let conn = store.connection().unwrap();
        let fresh = super::absent_edges(
            &conn,
            "CALLS",
            "Symbol",
            "Symbol",
            batch,
            crate::graph::Scope::SOLE,
        )
        .unwrap();

        assert_eq!(
            fresh.len(),
            n - 1,
            "the edge from the second chunk's source must not be written again"
        );
        assert!(
            fresh.iter().all(|(src, _)| src != &late),
            "{late} already has its edge"
        );
    }

    #[test]
    fn prefilter_drops_every_pair_with_a_missing_endpoint_in_one_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 3);

        let mut pairs: Vec<(String, String)> = vec![
            ("a.py::s0".into(), "a.py::s1".into()),
            ("a.py::s0".into(), "a.py::ghost".into()),
            ("a.py::ghost".into(), "a.py::s2".into()),
            ("a.py::s1".into(), "a.py::s2".into()),
        ];
        prefilter_pairs_against_existing(
            &store,
            &mut pairs,
            "Symbol",
            "Symbol",
            crate::graph::Scope::SOLE,
        )
        .unwrap();

        assert_eq!(
            pairs,
            vec![
                ("a.py::s0".to_string(), "a.py::s1".to_string()),
                ("a.py::s1".to_string(), "a.py::s2".to_string()),
            ],
            "both directions of a missing endpoint must go, and only those"
        );
    }

    /// The wedge behind sittir's 21-minute SCIP import (2026-09-02): a COPY
    /// error names one bad value, so dropping them one re-COPY at a time
    /// cannot converge once the batch holds more bad endpoints than
    /// `MAX_BAD_RECORD_RETRIES`. It then dumped the whole batch into the slow
    /// UNWIND fallback. The pre-filter must settle it and keep every good
    /// pair.
    #[test]
    fn copy_edges_converges_with_more_bad_endpoints_than_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 4);

        let good: Vec<(String, String)> = vec![
            ("a.py::s0".into(), "a.py::s1".into()),
            ("a.py::s1".into(), "a.py::s2".into()),
            ("a.py::s2".into(), "a.py::s3".into()),
        ];
        let bad_endpoints = MAX_BAD_RECORD_RETRIES * 3;
        let mut pairs = good.clone();
        for i in 0..bad_endpoints {
            pairs.push(("a.py::s0".into(), format!("a.py::ghost{i}")));
        }

        copy_edges_with_bad_record_retry(
            &store,
            "CALLS",
            pairs,
            "Symbol",
            "Symbol",
            &tmp.path().join("edges.parquet"),
            crate::graph::Scope::SOLE,
        )
        .unwrap();

        assert_eq!(
            calls_edge_count(&store),
            good.len(),
            "every good pair must survive, and no ghost edge may be invented"
        );
    }

    /// #209 item 11: the pairs a COPY drops used to be counted only in a log
    /// line.
    #[test]
    fn edges_dropped_for_a_missing_endpoint_are_noted_on_the_active_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 4);
        let mut pairs: Vec<(String, String)> = vec![("a.py::s0".into(), "a.py::s1".into())];
        for i in 0..5 {
            pairs.push(("a.py::s0".into(), format!("a.py::ghost{i}")));
        }

        let run = crate::last_run::begin(crate::last_run::Kind::Index);
        copy_edges_with_bad_record_retry(
            &store,
            "CALLS",
            pairs,
            "Symbol",
            "Symbol",
            &tmp.path().join("edges.parquet"),
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        let tally = run.end();

        let loss = tally
            .losses
            .iter()
            .find(|l| l.what == "CALLS edges dropped: missing endpoint")
            .unwrap_or_else(|| panic!("the drop was not noted: {tally:?}"));
        assert_eq!(loss.count, 5, "{loss:?}");
    }

    /// A chunk of the UNWIND fallback that fails is edges that were not
    /// written. A relationship table that does not exist fails every chunk.
    #[test]
    fn edges_in_a_failed_unwind_chunk_are_noted_on_the_active_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 4);
        let conn = store.connection().unwrap();
        let pairs = [("a.py::s0", "a.py::s1"), ("a.py::s1", "a.py::s2")];

        let run = crate::last_run::begin(crate::last_run::Kind::Index);
        unwind_edges_from_pairs(
            &store,
            &conn,
            &pairs,
            "NO_SUCH_REL",
            "Symbol",
            "Symbol",
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        let tally = run.end();

        let loss = tally
            .losses
            .iter()
            .find(|l| l.what == "NO_SUCH_REL edges not written")
            .unwrap_or_else(|| panic!("the failed chunk was not noted: {tally:?}"));
        assert_eq!(loss.count, 2, "{loss:?}");
        assert!(!loss.first_reason.is_empty());
    }

    #[test]
    fn growth_check_passes_rather_than_refuses_with_no_baseline_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1024]).unwrap();

        // Deliberately does NOT establish a baseline itself -- this is a
        // preflight, run before the write it guards, so stamping here would
        // capture the pre-write size. See `stamp_healthy_graph_size_if_unset`.
        assert!(check_graph_growth_ratio(&ig, &graph_path).is_ok());
        assert!(!ig.join(crate::graph::names::HEALTH).exists());
    }

    #[test]
    fn stamp_if_unset_establishes_a_baseline_once_and_never_again() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1024]).unwrap();

        stamp_healthy_graph_size_if_unset(tmp.path(), &graph_path);
        assert_eq!(read_healthy_size(tmp.path()), Some(1024));

        // A later call must not overwrite an already-established baseline --
        // that's the unconditional `stamp_healthy_graph_size`'s job, called
        // only at a verified full-rebuild checkpoint.
        std::fs::write(&graph_path, vec![0u8; 999_999]).unwrap();
        stamp_healthy_graph_size_if_unset(tmp.path(), &graph_path);
        assert_eq!(read_healthy_size(tmp.path()), Some(1024));
    }

    /// #185: a baseline that existed and is now gone is not a first index.
    /// Following the old "delete graph.health.json" advice, or losing the file
    /// any other way, used to pass every preflight and then let
    /// `stamp_healthy_graph_size_if_unset` anchor a new baseline at the
    /// bloated size. The preflight must refuse instead, and say how to recover.
    #[test]
    fn growth_check_refuses_when_a_recorded_baseline_has_gone_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1024]).unwrap();
        stamp_healthy_graph_size_if_unset(&ig, &graph_path);
        assert!(check_graph_growth_ratio(&ig, &graph_path).is_ok());

        std::fs::remove_file(ig.join(crate::graph::names::HEALTH)).unwrap();
        let err = check_graph_growth_ratio(&ig, &graph_path)
            .expect_err("a baseline that once existed and is gone must refuse, not pass");
        assert!(
            err.contains("restamp-baseline") && err.contains("infigraph rebuild"),
            "the refusal must name both ways to record a baseline again: {err}"
        );

        // Nor may the post-write bootstrap quietly re-anchor it.
        stamp_healthy_graph_size_if_unset(&ig, &graph_path);
        assert!(read_healthy_size(&ig).is_none());

        // The explicit restamp is the way back.
        stamp_healthy_graph_size(&ig, &graph_path);
        assert!(check_graph_growth_ratio(&ig, &graph_path).is_ok());
    }

    /// #185 migration: a project whose baseline predates the marker must
    /// have it recorded by its next ordinary write, or deleting that baseline
    /// would still read as a first index.
    #[test]
    fn a_baseline_recorded_before_the_marker_existed_gains_one_on_the_next_write() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1024]).unwrap();
        std::fs::write(
            ig.join(crate::graph::names::HEALTH),
            r#"{"healthy_size_bytes": 1024}"#,
        )
        .unwrap();

        stamp_healthy_graph_size_if_unset(&ig, &graph_path);
        std::fs::remove_file(ig.join(crate::graph::names::HEALTH)).unwrap();
        assert!(check_graph_growth_ratio(&ig, &graph_path).is_err());
    }

    /// #185: `infigraph rebuild` is the remedy the refusal names, and under
    /// the daemon it builds at a side path. That build is fresh from source,
    /// so a lost baseline for the graph it replaces says nothing about it.
    #[test]
    fn a_lost_baseline_does_not_refuse_a_rebuild_at_a_side_path() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let live = ig.join(crate::graph::names::STEM);
        std::fs::write(&live, vec![0u8; 1024]).unwrap();
        stamp_healthy_graph_size(&ig, &live);
        std::fs::remove_file(ig.join(crate::graph::names::HEALTH)).unwrap();

        let side = ig.join(crate::graph::names::REBUILDING);
        std::fs::write(&side, vec![0u8; 1024]).unwrap();
        assert!(check_graph_growth_ratio(&ig, &side).is_ok());
    }

    /// #183: compaction escalates on *how close to refusal* the graph is, so
    /// absence of a baseline must read as "unknown", never as a ratio.
    #[test]
    fn growth_ratio_is_none_without_a_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4096]).unwrap();
        assert_eq!(graph_growth_ratio(tmp.path(), &graph_path), None);
    }

    #[test]
    fn growth_ratio_reports_how_far_past_the_baseline_the_graph_is() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4096]).unwrap();
        stamp_healthy_graph_size(tmp.path(), &graph_path);
        std::fs::write(&graph_path, vec![0u8; 4096 * 5]).unwrap();
        assert_eq!(graph_growth_ratio(tmp.path(), &graph_path), Some(5));
    }

    /// The runaway that reached 39 GB got there through this fallback.
    ///
    /// `copy_edges_with_bad_record_retry` re-checks growth on every COPY
    /// attempt, but its terminal UNWIND fallback ran outside that gate --
    /// and the fallback is reached exactly when the graph is already
    /// misbehaving (on sittir, a COPY whose post-commit checkpoint failed).
    /// So the one path that ran on the largest batches, at the worst moment,
    /// was the one path with no brake. It must refuse, not write through.
    #[test]
    fn the_unwind_fallback_refuses_rather_than_writing_through_runaway_growth() {
        let dir = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(dir.path());
        let db_path = ig.join(crate::graph::names::STEM);
        let store = GraphStore::open(&db_path).unwrap();
        let conn = store.connection().unwrap();

        // A deliberately tiny baseline, so the real graph is already far past
        // the 10x cap -- honest and cheap, versus staging gigabytes on disk.
        std::fs::write(
            ig.join(crate::graph::names::HEALTH),
            r#"{"healthy_size_bytes": 1024}"#,
        )
        .unwrap();

        let pairs: Vec<(String, String)> = (0..600)
            .map(|i| (format!("a{i}"), format!("b{i}")))
            .collect();
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();

        let err = unwind_edges_from_pairs(
            &store,
            &conn,
            &refs,
            "CALLS",
            "Symbol",
            "Symbol",
            crate::graph::Scope::SOLE,
        )
        .expect_err("the fallback must refuse once the graph is past the growth cap");
        assert!(
            err.to_string().contains("refusing to index"),
            "unexpected error: {err}"
        );
    }

    /// The floor bounds the ratio from below, not away: once a graph is past
    /// it, the ratio refuses as it always did, and the refusal names the
    /// floor's setting beside the ratio's.
    #[test]
    fn past_the_size_floor_the_ratio_still_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        std::fs::write(
            ig.join("config.toml"),
            "[graph]\ngrowth_min_bytes = 2000000\n",
        )
        .unwrap();
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 100_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path); // baseline: 100KB

        std::fs::write(&graph_path, vec![0u8; 1_500_000]).unwrap(); // 15x, under the floor
        let out = check_graph_growth_ratio(&ig, &graph_path);
        assert!(
            out.is_ok(),
            "under the 2MB floor the ratio must not refuse: {out:?}"
        );

        std::fs::write(&graph_path, vec![0u8; 3_000_000]).unwrap(); // 30x, past the floor
        let err = check_graph_growth_ratio(&ig, &graph_path)
            .expect_err("30x past the floor must be refused at the 10x default");
        assert!(err.contains("healthy size"), "unexpected message: {err}");
        assert!(
            err.contains("`[graph] growth_min_bytes`"),
            "the refusal must name the floor's setting: {err}"
        );
    }

    /// #185 below the floor: a lost baseline on a graph this small passes
    /// rather than blocking all indexing -- but it is still lost. Nothing
    /// re-anchors it, so the refusal returns the moment the graph passes the
    /// floor.
    #[test]
    fn a_lost_baseline_under_the_size_floor_passes_without_re_anchoring() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1024]).unwrap();
        stamp_healthy_graph_size_if_unset(tmp.path(), &graph_path);
        std::fs::remove_file(tmp.path().join(crate::graph::names::HEALTH)).unwrap();

        let out = check_graph_growth_ratio(tmp.path(), &graph_path);
        assert!(out.is_ok(), "1KB is under the default floor: {out:?}");
        stamp_healthy_graph_size_if_unset(tmp.path(), &graph_path);
        assert!(
            read_healthy_size(tmp.path()).is_none(),
            "passing under the floor must not let the bootstrap re-anchor the lost baseline"
        );
    }

    /// A baseline stamped while the graph is tiny -- `stamp_healthy_graph_size_if_unset`
    /// fires after a project's very first write -- put the ratio's trip point
    /// at a few MB, where growth is ordinary indexing rather than the multi-GB
    /// runaway the breaker exists for, and a refusal blocks all indexing until
    /// a rebuild. It flaked `concurrent_writer_reader_raw_query_correctness_under_load`
    /// on macOS CI: "4 MB (3 MB graph + 0 MB WAL), 10x its recorded healthy
    /// size (0 MB)". Below `[graph] growth_min_bytes` the ratio does not apply.
    #[test]
    fn growth_under_the_size_floor_is_never_refused_by_the_ratio() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 300_000]).unwrap();
        stamp_healthy_graph_size(tmp.path(), &graph_path); // baseline: ~300KB

        std::fs::write(&graph_path, vec![0u8; 4_000_000]).unwrap(); // ~13x, but 4MB
        let out = check_graph_growth_ratio(tmp.path(), &graph_path);
        assert!(
            out.is_ok(),
            "4MB is far under the default size floor, so the ratio must not refuse it: {out:?}"
        );
    }

    #[test]
    fn growth_check_refuses_once_current_size_exceeds_the_ratio() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path); // baseline: ~1MB

        std::fs::write(&graph_path, vec![0u8; 20_000_000]).unwrap(); // 20x -- over the 10x default
        let err = check_graph_growth_ratio(&ig, &graph_path)
            .expect_err("20x growth over a 1MB baseline must be refused at the 10x default");
        assert!(err.contains("healthy size"), "unexpected message: {err}");
    }

    /// #153 defect 2: when the breaker latches, indexing stops entirely, so
    /// the refusal is the one place a user is guaranteed to see. It named
    /// only "delete the baseline file", which resets the guard without
    /// fixing the graph. `index --full` rebuilds compactly and re-stamps the
    /// baseline -- on the 2026-09-08 incident it took 18486MB back to 23MB.
    #[test]
    fn growth_refusal_names_the_rebuild_remedy() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path);

        std::fs::write(&graph_path, vec![0u8; 20_000_000]).unwrap();
        let err = check_graph_growth_ratio(&ig, &graph_path).expect_err("must refuse");
        assert!(
            err.contains("infigraph rebuild"),
            "the refusal must name the remedy that actually recovers the graph: {err}"
        );
    }

    /// #180 ask 5: the refusal used to offer "delete graph.health.json to reset
    /// the baseline without rebuilding". Following that advice does not reset the
    /// guard, it defeats it -- the next write finds no baseline and passes, then
    /// `stamp_healthy_graph_size_if_unset` anchors a *new* baseline to the
    /// already-bloated size, so the cap silently becomes 10x the bloat. The
    /// visible `restamp-baseline` command (d06679f) makes accepting the current
    /// size an explicit act instead of a side effect of `rm`.
    #[test]
    fn growth_refusal_offers_an_explicit_restamp_not_a_file_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path);

        std::fs::write(&graph_path, vec![0u8; 20_000_000]).unwrap();
        let err = check_graph_growth_ratio(&ig, &graph_path).expect_err("must refuse");
        assert!(
            err.contains("restamp-baseline"),
            "the refusal must name the explicit restamp command: {err}"
        );
        assert!(
            !err.contains("delete"),
            "it must not advise deleting the baseline, which re-anchors the guard \
             to the bloated size rather than resetting it: {err}"
        );
    }

    /// #153, second guard: the ratio breaker is relative to a recorded
    /// baseline and is only consulted BETWEEN operations, so a single
    /// runaway operation can overshoot it by orders of magnitude before
    /// anything looks again -- sittir reached 42GB against a 107MB baseline
    /// on 2026-09-09 and filled the disk. An absolute ceiling bounds the
    /// damage regardless of ratio, and unlike the ratio it must apply even
    /// when no baseline has been recorded yet.
    #[test]
    fn an_absolute_ceiling_refuses_even_with_no_baseline_recorded() {
        let _g = MAX_BYTES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4_000_000]).unwrap();
        // No graph.health.json at all: the ratio check has nothing to say.
        assert!(read_healthy_size(tmp.path()).is_none());

        std::env::set_var(GRAPH_MAX_BYTES_ENV, "1000000");
        let err = check_graph_growth_ratio(tmp.path(), &graph_path)
            .expect_err("4MB must be refused against a 1MB absolute ceiling");
        std::env::remove_var(GRAPH_MAX_BYTES_ENV);

        assert!(
            err.contains("absolute"),
            "the refusal must say which guard tripped: {err}"
        );
    }

    /// The ceiling is opt-outable, and 0 means disabled.
    #[test]
    fn an_absolute_ceiling_of_zero_is_disabled() {
        let _g = MAX_BYTES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let graph_path = tmp.path().join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4_000_000]).unwrap();

        std::env::set_var(GRAPH_MAX_BYTES_ENV, "0");
        let out = check_graph_growth_ratio(tmp.path(), &graph_path);
        std::env::remove_var(GRAPH_MAX_BYTES_ENV);
        assert!(out.is_ok(), "0 must disable the ceiling: {out:?}");
    }

    use super::MAX_BYTES_ENV_LOCK;

    /// #160: the ceiling is reachable from the project's own config file,
    /// which is the whole case for a per-project graph bound -- one repo's
    /// legitimately huge graph should not force the bound up for every
    /// other project on the machine. The scope comes from the store's
    /// `.infigraph` directory, so the graph must live in one.
    #[test]
    fn a_project_config_file_sets_the_absolute_ceiling() {
        let _g = MAX_BYTES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var(GRAPH_MAX_BYTES_ENV);
        let tmp = tempfile::tempdir().unwrap();
        let infigraph_dir = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&infigraph_dir).unwrap();
        let graph_path = infigraph_dir.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 4_000_000]).unwrap();
        assert!(
            check_graph_growth_ratio(&infigraph_dir, &graph_path).is_ok(),
            "4MB is far under the 8GiB default"
        );

        std::fs::write(
            infigraph_dir.join("config.toml"),
            "[graph]\nmax_bytes = 1000000\n",
        )
        .unwrap();
        let err = check_graph_growth_ratio(&infigraph_dir, &graph_path)
            .expect_err("4MB must be refused against the project's 1MB ceiling");
        assert!(
            err.contains("`[graph] max_bytes`"),
            "the refusal must point at the config key, not only the env var: {err}"
        );
    }

    #[test]
    fn growth_check_passes_for_ordinary_growth_under_the_ratio() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path);

        std::fs::write(&graph_path, vec![0u8; 3_000_000]).unwrap(); // 3x -- under the 10x default
        assert!(check_graph_growth_ratio(&ig, &graph_path).is_ok());
    }

    #[test]
    fn growth_check_catches_runaway_wal_even_when_the_checkpointed_graph_stays_small() {
        // Reproduces the sittir incident (2026-08-31): `graph` itself never
        // grew past a healthy size, but `graph.wal` (uncommitted) ballooned
        // to ~97GB. Before this fix, check_graph_growth_ratio only ever
        // stat'd `graph_path` and would have passed this case cleanly.
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path); // baseline: ~1MB

        // graph stays small...
        std::fs::write(&graph_path, vec![0u8; 1_000_000]).unwrap();
        // ...but its WAL balloons to 20x the baseline.
        let wal_path = ig.join(crate::graph::names::sibling(".wal"));
        std::fs::write(&wal_path, vec![0u8; 20_000_000]).unwrap();

        let err = check_graph_growth_ratio(&ig, &graph_path)
            .expect_err("a runaway WAL must be caught even when the checkpointed graph is small");
        assert!(err.contains("MB graph"), "unexpected message: {err}");
        assert!(err.contains("MB WAL"), "unexpected message: {err}");
    }

    /// The guard must stamp and check the *same* quantity. It did not:
    /// `check_graph_growth_ratio` compares base + WAL, while
    /// `stamp_healthy_graph_size` recorded the base alone. A baseline taken
    /// right after a first index -- while the data is still in an unfolded WAL
    /// and the base is bare-schema size -- therefore recorded ~nothing, and
    /// every later legitimate write was measured against it. `0 * 10 == 0`
    /// refuses everything.
    ///
    /// This surfaced as an intermittent macOS-only CI failure in
    /// `concurrent_writer_reader_raw_query_correctness_under_load` (run
    /// 34700794085): "4 MB (3 MB graph + 0 MB WAL), 10x its recorded healthy
    /// size (0 MB)". Intermittent because whether Kuzu had folded the WAL by
    /// stamp time decides whether the baseline comes out realistic or zero --
    /// which differs between a loaded CI runner and a developer's machine, so
    /// it passed locally every time.
    ///
    /// Deliberately reproduces the near-zero baseline rather than a merely
    /// smaller one: this test fails against a base-only stamp.
    #[test]
    fn a_baseline_stamped_while_the_wal_is_pending_still_admits_the_folded_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = floorless_infigraph_dir(tmp.path());
        let graph_path = ig.join(crate::graph::names::STEM);
        let wal_path = ig.join(crate::graph::names::sibling(".wal"));

        // The state `stamp_healthy_graph_size_if_unset` actually fires in:
        // bare-schema base, real data still pending in the WAL.
        std::fs::write(&graph_path, vec![0u8; 4_096]).unwrap();
        std::fs::write(&wal_path, vec![0u8; 3_000_000]).unwrap();
        stamp_healthy_graph_size(&ig, &graph_path);

        assert_eq!(
            read_healthy_size(&ig),
            Some(4_096 + 3_000_000),
            "the baseline must measure base + WAL -- the same quantity \
             check_graph_growth_ratio compares against"
        );

        // Now Kuzu folds the WAL into the base image: the same bytes, moved.
        // Nothing grew, so the guard must not refuse.
        std::fs::write(&graph_path, vec![0u8; 3_004_096]).unwrap();
        std::fs::remove_file(&wal_path).unwrap();
        assert!(
            check_graph_growth_ratio(&ig, &graph_path).is_ok(),
            "folding a WAL into the base image moves bytes without adding any; \
             a base-only baseline made that look like runaway growth"
        );
    }

    #[test]
    fn disk_headroom_passes_for_tiny_projected_write_on_real_dir() {
        // Real syscall against a real directory -- any dev/CI machine has
        // far more than 200MB free on the temp volume, and a 1-byte
        // projected write floors to the minimum headroom, not scaled up.
        assert!(check_disk_headroom(&std::env::temp_dir(), 1).is_ok());
    }

    #[test]
    fn disk_headroom_does_not_block_on_unreadable_path() {
        // Can't determine free space for a path that doesn't exist -- must
        // not block the write over an unrelated lookup failure.
        let bogus = std::path::Path::new("/does/not/exist/anywhere/infigraph-test");
        assert!(check_disk_headroom(bogus, 1024 * 1024 * 1024 * 1024).is_ok());
    }

    #[test]
    fn extracts_duplicated_primary_key_value() {
        // Real Kuzu COPY-failure text observed on sittir's SCIP enrichment.
        let err = "Found duplicated primary key value packages/codegen/src/compiler/link.ts::\"'\"0, which violates the uniqueness constraint of the primary key column.";
        assert_eq!(
            extract_bad_copy_value(err),
            Some("packages/codegen/src/compiler/link.ts::\"'\"0")
        );
    }

    #[test]
    fn extracts_unable_to_find_primary_key_value() {
        let err = "Unable to find primary key value packages/codegen/src/compiler/collect-slots.ts::scip-typescript npm @sittir/codegen 0.1.0 src/compiler/`collect-slots.ts`/findNestedSeparator().(rule).";
        assert_eq!(
            extract_bad_copy_value(err),
            Some(
                "packages/codegen/src/compiler/collect-slots.ts::scip-typescript npm @sittir/codegen 0.1.0 src/compiler/`collect-slots.ts`/findNestedSeparator().(rule)"
            )
        );
    }

    #[test]
    fn returns_none_for_unrecognized_errors() {
        assert_eq!(
            extract_bad_copy_value("Invalid transaction type to rollback."),
            None
        );
        assert_eq!(extract_bad_copy_value("No space left on device"), None);
    }

    #[test]
    fn impl_files() {
        assert_eq!(classify_file("src/main.rs"), "impl");
        assert_eq!(classify_file("lib/parser.py"), "impl");
        assert_eq!(classify_file("cmd/server/handler.go"), "impl");
    }

    #[test]
    fn test_files() {
        assert_eq!(classify_file("src/tests/unit.rs"), "test");
        assert_eq!(classify_file("test_parser.py"), "test");
        assert_eq!(classify_file("src/__tests__/App.test.tsx"), "test");
        assert_eq!(classify_file("src/handler.spec.ts"), "test");
        assert_eq!(classify_file("e2e/login.test.js"), "test");
        assert_eq!(classify_file("src/__mocks__/db.ts"), "test");
        assert_eq!(classify_file("testdata/input.go"), "test");
        assert_eq!(classify_file("src/fixtures/sample.py"), "test");
    }

    #[test]
    fn test_yaml_json_files() {
        assert_eq!(classify_file("tests/golden/expected.json"), "test");
        assert_eq!(classify_file("eval/dataset.yaml"), "test");
        assert_eq!(classify_file("fixtures/data.yml"), "test");
        assert_eq!(classify_file("config/settings.yaml"), "config");
        assert_eq!(classify_file("package.json"), "config");
    }

    #[test]
    fn config_files() {
        assert_eq!(classify_file("Cargo.lock"), "config");
        assert_eq!(classify_file("pnpm-lock.yaml"), "config");
        assert_eq!(classify_file("package-lock.json"), "config");
        assert_eq!(classify_file("yarn.lock"), "config");
        assert_eq!(classify_file("docker-compose.yml"), "config");
    }

    /// The set discovery refuses. `go.sum` is the one this adds over the
    /// branch that used to live inline in `classify_file`.
    #[test]
    fn lockfiles_are_recognized() {
        for f in [
            "Cargo.lock",
            "poetry.lock",
            "Gemfile.lock",
            "yarn.lock",
            "pnpm-lock.yaml",
            "package-lock.json",
            "go.sum",
            "services/api/go.sum",
            "packages/web/pnpm-lock.yaml",
        ] {
            assert!(is_lockfile(f), "{f} must be treated as a lockfile");
        }
    }

    /// The boundary matters because these patterns are substring matches: a
    /// source file that merely *talks about* locking must still be indexed.
    /// `crates/infigraph-core/src/lockfile.rs` is this crate's own advisory
    /// lock module, and skipping it would silently drop real code.
    #[test]
    fn source_files_are_not_lockfiles() {
        for f in [
            "crates/infigraph-core/src/lockfile.rs",
            "src/lock.rs",
            "src/locks/mod.rs",
            "tests/lockfile.rs",
            "docs/go.sum.md",
            "src/main.rs",
            "package.json",
        ] {
            assert!(!is_lockfile(f), "{f} must not be treated as a lockfile");
        }
    }

    #[test]
    fn docs_files() {
        assert_eq!(classify_file("README.md"), "docs");
        assert_eq!(classify_file("docs/api.md"), "docs");
        assert_eq!(classify_file("doc/architecture.md"), "docs");
    }

    #[test]
    fn resolve_import_candidate_single_candidate_always_resolves() {
        assert_eq!(
            resolve_import_candidate("constants", &["app/service/constants.py"]),
            Some("app/service/constants.py")
        );
    }

    #[test]
    fn resolve_import_candidate_disambiguates_by_dotted_path() {
        let candidates = ["app/service/constants.py", "app/test/e2e/constants.py"];
        assert_eq!(
            resolve_import_candidate("app.service.constants", &candidates),
            Some("app/service/constants.py")
        );
        assert_eq!(
            resolve_import_candidate("app.test.e2e.constants", &candidates),
            Some("app/test/e2e/constants.py")
        );
    }

    #[test]
    fn resolve_import_candidate_skips_ambiguous_bare_name() {
        let candidates = ["app/service/constants.py", "app/test/e2e/constants.py"];
        assert_eq!(resolve_import_candidate("constants", &candidates), None);
    }

    #[test]
    fn resolve_import_candidate_skips_when_no_suffix_matches() {
        let candidates = ["app/service/constants.py", "app/test/e2e/constants.py"];
        assert_eq!(
            resolve_import_candidate("other.pkg.constants", &candidates),
            None
        );
    }

    /// The wedge behind sittir's incremental-write timeouts (2026-09-02): an
    /// edge batch written as `MATCH (a), (b) WHERE a.id = p.a AND b.id =
    /// p.b` plans as CROSS_PRODUCT over full scans of both node tables,
    /// N x |A| x |B| per batch; a 71-file write on a 130k-symbol graph spun
    /// for 15+ minutes. The helpers must plan as primary-key lookups.
    #[test]
    fn edge_statements_plan_as_primary_key_lookups_not_cross_products() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        let conn = store.connection().unwrap();
        let plan = |statement: &str| -> String {
            conn.query(&format!("EXPLAIN {statement}"))
                .unwrap()
                .map(|row| {
                    row.iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let pair = super::pair_edge_statement(
            "Symbol",
            "Symbol",
            "CALLS",
            "{a: 'a.py::f', b: 'a.py::g'}, {a: 'a.py::f', b: 'b.py::h'}",
            crate::graph::Scope::SOLE,
        );
        let p = plan(&pair);
        assert!(!p.contains("CROSS_PRODUCT"), "pair edge plan:\n{p}");
        assert_eq!(
            p.matches("QUERY_PRIMARY_KEY_LOOKUP").count(),
            2,
            "pair edge plan:\n{p}"
        );

        let fanout = super::fanout_edge_statement(
            "File",
            "Symbol",
            "DEFINES",
            "a.py",
            &["a.py::f", "a.py::g"],
            crate::graph::Scope::SOLE,
        );
        let p = plan(&fanout);
        assert!(!p.contains("CROSS_PRODUCT"), "fan-out edge plan:\n{p}");
        assert!(
            p.contains("QUERY_PRIMARY_KEY_LOOKUP"),
            "fan-out edge plan:\n{p}"
        );
        assert!(
            p.contains("PRIMARY_KEY_SCAN_NODE_TABLE"),
            "fan-out edge plan:\n{p}"
        );
    }

    /// Why `Symbol.file` and `Symbol.name` do NOT carry ART secondary
    /// indexes, despite an index being worth 3.4x on the incremental
    /// reindex path (a 71-file cycle over a 130k-symbol graph: 2.88s ->
    /// 0.86s, ~20ms to build, ~2% write overhead).
    ///
    /// lbug's bulk `COPY` does not maintain ART indexes. The rows land and
    /// the primary key finds them, but an index-backed lookup on the copied
    /// column returns **zero rows, silently**. Every write path in this
    /// crate bulk-loads, so adding the index would make `WHERE s.file =
    /// '<literal>'` blind to every symbol in the graph -- and because
    /// `remove_file_conn` swallows its query errors, the per-file prune
    /// would simply stop deleting anything, with no error anywhere.
    /// Observed as three failures in `embed_skip.rs` ("symbols from the
    /// deleted file must be pruned") the moment the indexes were added on
    /// lbug 0.20.2.
    ///
    /// A drop-the-index / bulk-load / rebuild-the-index bracket was built
    /// and then abandoned (2026-09-03). The bracket itself is sound -- a
    /// rebuild does reindex rows already inserted by COPY -- and ART indexes
    /// are NOT unsafe at scale: one index, two indexes, three rounds of
    /// drop/recreate churn and a reopen were all verified healthy over 62k
    /// COPY-loaded rows. An earlier note here claimed otherwise on the
    /// strength of a single failing run; that was wrong. (The abort it saw
    /// came from wiring the rebuild into `init_schema`, which then ran on
    /// every open including the `graph.rebuilding` scratch graph. A minimal
    /// bracket at the bulk-write site alone produced a perfectly healthy
    /// 62k-symbol graph.)
    ///
    /// What actually killed it is that the win is not there. Measured
    /// end-to-end on a 2000-file / 62k-symbol corpus through the real
    /// pipeline:
    ///
    /// | | full reindex | 71-file incremental |
    /// |---|---|---|
    /// | no index | 6.29s | 4.22s |
    /// | one ART index on `Symbol.file` | 7.84s | 4.39s |
    ///
    /// The incremental cycle is dominated by parsing, bulk COPY and
    /// resolution; the per-file `WHERE s.file = '<literal>'` deletes and
    /// reads that an index accelerates are a rounding error inside it. The
    /// 3.4x that motivated all of this came from timing those queries alone
    /// in a tight loop, which is not a workload this product runs.
    ///
    /// So: correct, but pointless, and it costs ~25% on a full reindex.
    ///
    /// lbug 0.23 fixed the COPY defect, which this test now pins. That is NOT
    /// on its own a reason to add indexes -- re-measure the pipeline first.
    #[test]
    fn copy_maintains_art_indexes() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            super::super::GraphStore::open(&tmp.path().join(crate::graph::names::STEM)).unwrap();
        let conn = store.connection().unwrap();
        conn.query("CREATE ART INDEX ix_probe_file FOR (n:Symbol) ON (n.file)")
            .unwrap();

        let csv = tmp.path().join("symbols.csv");
        std::fs::write(
            &csv,
            (0..3)
                .map(|i| format!("v0:a.py::s{i},a.py::s{i},s{i},Function,a.py\n"))
                .collect::<String>(),
        )
        .unwrap();
        conn.query(&format!(
            "COPY Symbol (vkey, id, name, kind, file) FROM '{}'",
            csv.to_string_lossy()
        ))
        .expect("the COPY itself succeeds -- that is what makes this silent");

        let count = |q: &str| conn.query(q).unwrap().count();
        assert_eq!(
            count("MATCH (s:Symbol) RETURN s.id"),
            3,
            "the rows really are in the table"
        );
        assert_eq!(
            count("MATCH (s:Symbol) WHERE s.id = 'a.py::s1' RETURN s.id"),
            1,
            "and the primary-key index sees them"
        );
        assert_eq!(
            count("MATCH (s:Symbol) WHERE s.file = 'a.py' RETURN s.id"),
            3,
            "and so does the ART index"
        );
    }

    /// Which statement shapes lbug can plan as primary-key lookups, pinned
    /// against the planner itself.
    ///
    /// The rule is about the *id expression*, not the `MATCH` layout: a
    /// literal id is pushed into a PRIMARY_KEY_SCAN_NODE_TABLE whether it is
    /// written as one comma-separated `MATCH` or two, so the many
    /// single-edge `MATCH (a:X), (b:Y) WHERE a.id = '..' AND b.id = '..'`
    /// writes across this crate are already optimal and must not be churned
    /// "for consistency". A *variable* id (`a.id = p.a`, from `UNWIND`) was
    /// not pushed down before lbug 0.23: written as one `MATCH` it planned as
    /// CROSS_PRODUCT over full scans of both node tables and is what wedged
    /// sittir's SCIP import for 21 minutes. 0.23 looks those up by key too
    /// (QUERY_PRIMARY_KEY_LOOKUP), so `pair_edge_statement` is no longer
    /// needed for the plan.
    ///
    /// The CROSS_PRODUCT left in the constant-id plans joins two one-row
    /// inputs, so it is free -- counting full scans, not cross products, is
    /// what separates the two classes.
    #[test]
    fn id_joins_plan_as_key_lookups() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_with_symbols(tmp.path(), 200);
        let conn = store.connection().unwrap();
        let plan = |q: &str| -> String {
            conn.query(&format!("EXPLAIN {q}"))
                .unwrap()
                .map(|row| {
                    row.iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let full_scans = |q: &str| -> usize {
            let p = plan(q);
            p.matches("SCAN_NODE_TABLE").count() - p.matches("PRIMARY_KEY_SCAN_NODE_TABLE").count()
        };

        // Literal keys: both layouts already plan as key lookups. A symbol's primary key
        // is `vkey`; a match on `id` scans (`tests/engine_key_assumptions.rs`), which is
        // why every statement asks its scope how to name a row.
        assert_eq!(
            full_scans(
                "MATCH (a:Symbol), (b:Symbol) WHERE a.vkey = 'v0:a.py::s1' AND b.vkey = 'v0:a.py::s2' \
                 CREATE (a)-[:CALLS]->(b)"
            ),
            0
        );
        assert_eq!(
            full_scans(
                "MATCH (a:Symbol) WHERE a.vkey = 'v0:a.py::s1' MATCH (b:Symbol) WHERE b.vkey = 'v0:a.py::s2' \
                 CREATE (a)-[:CALLS]->(b)"
            ),
            0
        );

        // Variable ids, in the one-`MATCH` form that used to scan both tables.
        let lit = "{a: 'v0:a.py::s1', b: 'v0:a.py::s2'}, {a: 'v0:a.py::s1', b: 'v0:a.py::s3'}";
        let one_match = format!(
            "UNWIND [{lit}] AS p MATCH (a:Symbol), (b:Symbol) \
             WHERE a.vkey = p.a AND b.vkey = p.b CREATE (a)-[:CALLS]->(b)"
        );
        assert!(
            plan(&one_match).contains("PRIMARY_KEY_LOOKUP"),
            "variable ids must be looked up by key: {}",
            plan(&one_match)
        );
        assert_eq!(full_scans(&one_match), 0);
        assert_eq!(
            full_scans(&super::pair_edge_statement(
                "Symbol",
                "Symbol",
                "CALLS",
                lit,
                crate::graph::Scope::SOLE
            )),
            0
        );
    }
}
