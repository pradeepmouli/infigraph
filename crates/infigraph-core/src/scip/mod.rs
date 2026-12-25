use crate::graph::gated::GatedConnection;
use crate::graph::Scope;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::DataType;
use protobuf::Message;
use scip::types::{symbol_information, Index, Occurrence, SymbolRole};

use crate::graph::parquet_loader;
use crate::graph::store_util::{
    copy_edges_with_bad_record_retry, escape, extract_bad_copy_value, fwd_slash_path,
    literal_round_trip, raw_string, staging_parquet,
};
use crate::graph::GraphStore;
use crate::model::{Span, SymbolKind};

pub mod freshness;
mod metadata;
mod snapshot;
pub use snapshot::{changed_since, remove_scratch, snapshot_path, write_snapshot};

/// (file, name) -> candidate (start_line, end_line, symbol_id) tuples --
/// see `file_name_to_ids` in `import_scip_index` for how this disambiguates
/// same-named symbols by containment.
type NameCandidates = HashMap<(String, String), Vec<(u32, u32, String)>>;

/// A newly-created (SCIP-only) symbol row, in COPY column order: id, name,
/// kind, file, start_line, end_line, docstring, scip_id.
type NewSymbolRow = (String, String, String, String, u32, u32, String, String);

/// What the import needs to know of a symbol already in the graph, besides
/// where it is: what it is enriched with (see `enrichment_hash`), the moniker
/// it was enriched with (to tell a literal member's row from its same-line
/// siblings, whose monikers differ and names do not) and its kind (a literal
/// member's tree-sitter row is a method, never the function or class that
/// merely contains its key).
struct ExistingSymbol {
    enrichment: u64,
    scip_id: String,
    kind: String,
}

/// Give every row an id that is free, in a single pass: neither in the graph
/// nor taken by a row before it in the batch.
///
/// #153: the `COPY Symbol` retry loop drops exactly ONE id per failure,
/// because Kuzu names one bad value per error. A batch holding N ids that
/// already exist therefore costs N full re-COPYs of the entire batch --
/// and each attempt commits durable data before its post-commit checkpoint
/// fails, so every one of them grows the file. sittir reached 42GB
/// (375x its baseline) through thirteen such re-COPYs of a 66k-symbol
/// batch on 2026-09-09, filling the disk; the growth breaker did fire, but
/// only between attempts, by which point tens of GB were already written.
///
/// The edge path has settled this in one pass since the sittir wedge
/// (`store_util::prefilter_pairs_against_existing`). This is the node
/// equivalent, and it costs nothing extra: the ids come from the symbol
/// preload this import already performs.
///
/// A colliding row is a different symbol that earned the same id, not a copy
/// of one, so it is NOT dropped: it takes the next free `#N` (from 2: the
/// holder of the bare id is #1). The only row dropped is the same definition
/// seen twice (same id, moniker and line), counted in the third return value.
/// Returns the rows to write, `(moniker, new id)` for each renamed row so
/// references follow it, and how many exact duplicates were dropped.
fn make_ids_unique(
    rows: Vec<NewSymbolRow>,
    existing: &std::collections::HashSet<String>,
) -> (Vec<NewSymbolRow>, Vec<(String, String)>, usize) {
    // id -> (moniker, start line) of the row that holds it in this batch
    let mut taken: HashMap<String, (String, u32)> = HashMap::with_capacity(rows.len());
    let mut kept = Vec::with_capacity(rows.len());
    let mut renamed = Vec::new();
    let mut duplicates = 0;
    for mut row in rows {
        let held_by_batch = taken.get(&row.0);
        if let Some((moniker, line)) = held_by_batch {
            if *moniker == row.7 && *line == row.4 {
                duplicates += 1;
                continue;
            }
        }
        if held_by_batch.is_some() || existing.contains(&row.0) {
            let base = row.0.clone();
            let free = (2..)
                .map(|n| format!("{base}#{n}"))
                .find(|id| !existing.contains(id) && !taken.contains_key(id))
                .expect("an unbounded range has a free ordinal");
            renamed.push((metadata::symbol_key(&row.3, &row.7), free.clone()));
            row.0 = free;
        }
        taken.insert(row.0.clone(), (row.7.clone(), row.4));
        kept.push(row);
    }
    (kept, renamed, duplicates)
}

/// Existing `(:Symbol)-[table]->(:Symbol)` pairs, keyed by source id.
type SymbolEdges = HashMap<String, std::collections::HashSet<String>>;

/// Every `table` edge between symbols already in the graph (#176).
///
/// CALLS and INHERITS are keyless rel tables, so a COPY appends whatever it
/// is handed: an import that does not filter against this re-appends every
/// edge it (or tree-sitter) already wrote, once per enrichment round. A
/// query failure propagates rather than reading as "no edges" -- that would
/// duplicate every edge, and for CALLS also make every SCIP resolution look
/// like a correction to learn.
fn preload_symbol_edges(
    conn: &GatedConnection<'_>,
    table: &str,
    scope: Scope,
) -> Result<SymbolEdges> {
    let in_view = scope.holds_all(&["a", "r"]);
    let rows = conn
        .query(&format!(
            "MATCH (a:Symbol)-[r:{table}]->(b:Symbol) WHERE {in_view} RETURN a.id, b.id"
        ))
        .with_context(|| format!("SCIP import: failed to preload existing {table} edges"))?;
    let mut edges = SymbolEdges::new();
    for row in rows {
        if row.len() < 2 {
            continue;
        }
        edges
            .entry(raw_string(&row[0]).to_string())
            .or_default()
            .insert(raw_string(&row[1]).to_string());
    }
    Ok(edges)
}

/// A symbol's enrichment as one comparable value (#178): a re-import skips
/// the `SET` for a symbol whose docstring and scip_id already match, so an
/// unchanged index stops rewriting every enriched row each round. A hash
/// rather than the strings keeps the preload from holding every docstring
/// in memory; both sides are hashed in this process, so `DefaultHasher`'s
/// per-build keys are consistent.
fn enrichment_hash(docstring: &str, scip_id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // The stored form: the enrichment SET writes through `escape`.
    (literal_round_trip(docstring), literal_round_trip(scip_id)).hash(&mut hasher);
    hasher.finish()
}

/// Where the per-indexer `.scip` content ledger lives (#184).
///
/// A sidecar rather than a `GraphMeta` column: the number of entries is the
/// number of indexers rather than a fixed set of columns; the only reader is
/// the daemon's enrichment callback, which holds a path and no graph handle;
/// and a `GraphMeta` write would need the `index.lock` that callback
/// deliberately does not hold while the external indexers run. Same
/// `write_atomic` contract and same directory as `graph.health.json`.
fn scip_ledger_path(infigraph_dir: &Path) -> std::path::PathBuf {
    infigraph_dir.join("scip-imports.json")
}

// Increment when the same SCIP input must be replayed under new import
// semantics. The ledger predates revisions; a missing revision is stale.
// 2: a type reference becomes a REFERENCES edge (it was dropped). The replay
// only adds those; the CALLS edges an earlier import wrote are not removed,
// because tree-sitter also writes CALLS to a class for a constructor call.
pub const SCIP_IMPORT_REVISION: u64 = 2;

/// The language tags each SCIP indexer serves, by indexer binary: the one
/// table both the CLI's download catalog (`scip_download::CATALOG`) and the
/// `[scip] disable` check read. A tag is a language name as the extractor
/// stores it (`Symbol.language`).
pub const INDEXER_LANGUAGES: &[(&str, &[&str])] = &[
    ("scip-tsrs", &["typescript", "javascript", "tsx", "jsx"]),
    ("scip-python", &["python"]),
    ("rust-analyzer", &["rust"]),
    ("scip-java", &["java", "kotlin", "scala"]),
    ("scip-go", &["go"]),
    ("scip-ruby", &["ruby"]),
    ("scip-dotnet", &["c_sharp", "fsharp"]),
    ("scip-clang", &["c", "cpp"]),
    ("scip-dart", &["dart"]),
    ("scip-php", &["php"]),
];

/// Ledger labels of an indexer this build no longer ships, each mapped to the
/// label that replaced it. Only the ledger rule reads it
/// ([`ledger_label_languages`]); the catalog and `[scip] disable` do not.
/// A future indexer swap adds a row here. Each successor must be in
/// `INDEXER_LANGUAGES` (a test holds that), so its languages are listed once.
pub const RETIRED_LABELS: &[(&str, &str)] = &[("scip-typescript", "scip-tsrs")];

/// The language tags `binary_name` serves, or none for an indexer the table
/// does not list.
pub fn indexer_languages(binary_name: &str) -> &'static [&'static str] {
    INDEXER_LANGUAGES
        .iter()
        .find(|(binary, _)| *binary == binary_name)
        .map_or(&[], |(_, tags)| *tags)
}

/// The languages a ledger entry's label stands for: its own row in
/// `INDEXER_LANGUAGES`, or, for a retired label, its successor's. A label in
/// neither table serves nothing.
pub fn ledger_label_languages(label: &str) -> &'static [&'static str] {
    let languages = indexer_languages(label);
    if !languages.is_empty() {
        return languages;
    }
    RETIRED_LABELS
        .iter()
        .find(|(retired, _)| *retired == label)
        .map_or(&[], |(_, successor)| indexer_languages(successor))
}

/// A whole-file fingerprint of one indexer's `.scip` output, sitting a layer
/// *above* `enrichment_hash`: that one asks "is this symbol already
/// enriched" once the index is parsed and walked, this one decides whether
/// to parse it at all.
///
/// `None` when the file can't be read. Callers must treat that as "not known
/// to be unchanged" and import anyway -- never as "unchanged", which would
/// turn an I/O error into silently skipped enrichment.
pub fn scip_output_hash(scip_path: &Path) -> Option<u64> {
    // Streamed (#150): an indexer's output can be hundreds of megabytes.
    crate::embed::fnv1a64_reader(std::fs::File::open(scip_path).ok()?).ok()
}

/// True only when `label`'s output last hashed to `hash` *and* the graph
/// still carries the `scip_generation` that import stamped.
///
/// The second half is what makes a sidecar safe. A hash-only check keeps
/// answering "unchanged, skip it" after a rebuild, a quarantine, or a
/// restore from the `previous` pool has reset `scip_generation` -- skipping
/// an import the now-unenriched graph genuinely needs, which is worse than
/// the wasted indexer run this is meant to avoid. Every path that can cost
/// the graph its enrichment also moves that generation off the recorded
/// value, so this one equality test covers all of them, including any added
/// later.
pub fn scip_import_is_redundant(
    infigraph_dir: &Path,
    label: &str,
    hash: u64,
    current_scip_generation: i64,
) -> bool {
    // 0 is the "SCIP has never run here" sentinel everywhere (see
    // `stamp_scip_generation_conn`); nothing can be redundant against it.
    if current_scip_generation <= 0 {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(scip_ledger_path(infigraph_dir)) else {
        return false;
    };
    let Ok(ledger) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(entry) = ledger.get(label) else {
        return false;
    };
    entry.get("hash").and_then(serde_json::Value::as_u64) == Some(hash)
        && entry
            .get("importer_revision")
            .and_then(serde_json::Value::as_u64)
            == Some(SCIP_IMPORT_REVISION)
        && entry
            .get("scip_generation")
            .and_then(serde_json::Value::as_i64)
            == Some(current_scip_generation)
}

/// The whole per-result decision in one place: skip only a hash we actually
/// computed *and* found redundant, for an indexer whose inputs in the graph are
/// the ones the recorded import left there.
///
/// `input_digest` is the indexer's digest when its run was decided
/// (`freshness::input_digests`). Without that half, an edit that leaves the
/// output byte for byte the same (a comment, a file put back) skipped the
/// import although writing the file had dropped its enrichment from the graph,
/// and nothing brought it back until the output changed.
///
/// This exists so the rule that matters most -- an unreadable `.scip` must
/// cost an import, never a silent skip -- is a tested function rather than an
/// `is_some_and` buried in the daemon's enrichment closure, where no test can
/// reach it.
pub fn scip_import_should_skip(
    infigraph_dir: &Path,
    label: &str,
    hash: Option<u64>,
    current_scip_generation: i64,
    input_digest: Option<&str>,
) -> bool {
    let recorded = || {
        ledger_entries(infigraph_dir)?
            .into_iter()
            .find(|entry| entry.label == label)?
            .input_digest
    };
    hash.is_some_and(|hash| {
        scip_import_is_redundant(infigraph_dir, label, hash, current_scip_generation)
            && input_digest.is_some()
            && recorded().as_deref() == input_digest
    })
}

/// One entry of the SCIP import ledger, as [`record_scip_import`] wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub label: String,
    /// The `SCIP_IMPORT_REVISION` the entry was written under; `None` for an
    /// entry that predates revisions.
    pub revision: Option<u64>,
    /// The digest of the indexer's input files as that import left them in the
    /// graph (`freshness`); `None` when the import could not vouch for them,
    /// and for an entry that predates digests.
    pub input_digest: Option<String>,
}

/// The ledger's entries. `None` when the ledger is missing, unreadable or not
/// a JSON object: an unreadable ledger says nothing about what the graph
/// holds, so it never leads to a replay.
pub fn ledger_entries(infigraph_dir: &Path) -> Option<Vec<LedgerEntry>> {
    let text = std::fs::read_to_string(scip_ledger_path(infigraph_dir)).ok()?;
    let ledger = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    Some(
        ledger
            .as_object()?
            .iter()
            .map(|(label, entry)| LedgerEntry {
                label: label.clone(),
                revision: entry
                    .get("importer_revision")
                    .and_then(serde_json::Value::as_u64),
                input_digest: entry
                    .get("input_digest")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            })
            .collect(),
    )
}

/// Record that `label`'s output, hashing to `hash`, was imported and stamped
/// `stamped_scip_generation`.
///
/// Call this only after the import actually succeeded: a hash recorded for a
/// failed import would suppress the retry, which is the one way this
/// optimisation could lose data rather than just time.
///
/// This form records no input digest, so the staleness trigger runs `label`
/// again at its next threshold; [`record_scip_import_with_digest`] is the one
/// an enrichment uses.
pub fn record_scip_import(
    infigraph_dir: &Path,
    label: &str,
    hash: u64,
    stamped_scip_generation: i64,
) {
    record_scip_import_with_digest(infigraph_dir, label, hash, stamped_scip_generation, None);
}

/// [`record_scip_import`], with the digest of the inputs the import enriched
/// (`ImportStats::input_digest`): while the graph still matches it, the
/// staleness trigger leaves this indexer alone (`freshness::behind`).
pub fn record_scip_import_with_digest(
    infigraph_dir: &Path,
    label: &str,
    hash: u64,
    stamped_scip_generation: i64,
    input_digest: Option<&str>,
) {
    let path = scip_ledger_path(infigraph_dir);
    let mut ledger = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    // Insert through `as_object_mut`, never `ledger[label] = ...`: indexing a
    // missing key on a `Value` inserts null as a side effect, which has
    // corrupted a real settings file in this repo before.
    if let Some(map) = ledger.as_object_mut() {
        let mut entry = serde_json::json!({
            "hash": hash,
            "scip_generation": stamped_scip_generation,
            "importer_revision": SCIP_IMPORT_REVISION,
        });
        if let (Some(digest), Some(fields)) = (input_digest, entry.as_object_mut()) {
            fields.insert("input_digest".to_string(), digest.into());
        }
        map.insert(label.to_string(), entry);
    }
    let _ = crate::daemon_protocol::write_atomic(
        &path,
        &serde_json::to_string_pretty(&ledger).unwrap_or_default(),
    );
}

/// True when `scip_sym` is a member (e.g. a parameter) of a symbol we
/// already know about, per SCIP's own descriptor grammar: strip a single
/// trailing `(...)` group and check whether what remains is a moniker
/// already present in `known` (built from every other non-local
/// definition occurrence in this same import pass, before this check
/// ever runs -- see `scip_sym_to_file_name`, populated before Pass 1).
///
/// Verified against real `scip-typescript` output: a parameter's moniker
/// is exactly its enclosing method's own moniker (always ending in `.`)
/// with `(paramName)` appended -- nothing else -- so this is an exact
/// string match against already-known data, not a re-derived heuristic.
/// Deliberately does NOT use `SymbolInformation.kind`: verified always
/// `UnspecifiedKind` in real output, so it carries no usable signal.
///
/// A normal top-level definition's own moniker always ends in `.` (Term),
/// `#` (Type), or `().` (Method) per SCIP's descriptor grammar -- never a
/// bare `)` -- so this never fires for a legitimately-new symbol; it can
/// only match nested member descriptors.
fn is_member_of_known_symbol(scip_sym: &str, known: &HashMap<String, (String, String)>) -> bool {
    let Some(without_group) = scip_sym.strip_suffix(')') else {
        return false;
    };
    let Some(open) = without_group.rfind('(') else {
        return false;
    };
    known.contains_key(&without_group[..open])
}

/// Why a SCIP output is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The file is empty.
    ZeroBytes,
    /// A well-formed index with no documents: what `scip-python` and
    /// `scip-go` write for a language they find nothing of, exiting 0.
    NoDocuments,
    /// Not a SCIP index at all.
    Unparseable(String),
}

/// An indexer output that must not be imported. The importer returns this as
/// a typed error (`anyhow::Error::downcast_ref`), so a caller can tell "the
/// output itself is unusable" from a failure of the import (disk headroom,
/// a lock) without reading the message.
///
/// Nothing is replaced by an import -- it is additive -- but importing an
/// empty index would stamp the graph as enriched and record the output in
/// the redundancy ledger, so the daemon would neither retry nor re-run it:
/// that false "done" is what this refuses (#73).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipRejected {
    /// The indexer, when the scratch file name says which.
    pub indexer: Option<String>,
    pub reason: Rejection,
}

/// What the indexer did, as a predicate: "produced an empty file (0 bytes)".
impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejection::ZeroBytes => write!(f, "produced an empty file (0 bytes)"),
            Rejection::NoDocuments => write!(
                f,
                "produced an index with no documents (metadata only), so there is nothing to import"
            ),
            Rejection::Unparseable(e) => write!(f, "produced a file that is not a SCIP index: {e}"),
        }
    }
}

impl std::fmt::Display for ScipRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = self.indexer.as_deref().unwrap_or("the SCIP index");
        write!(f, "{who} {}", self.reason)
    }
}

impl std::error::Error for ScipRejected {}

/// The one rule for whether an indexer's output may be imported: it must
/// have bytes and at least one document. Pure. `path` only names the indexer
/// in the message (a scratch file says which indexer wrote it).
///
/// Zero documents is the right test, measured: indexers that find nothing
/// of their language either fail (`scip-typescript`, `rust-analyzer`,
/// `scip-java`: non-zero exit, no file) or exit 0 with a metadata-only index
/// of 82-148 bytes (`scip-python`, `scip-go`), so a zero-byte test alone
/// would let exactly the second kind through. An indexer is only launched
/// for a language with files in the graph, so on those paths no documents
/// means it ran and found none of files we know are there.
pub fn validate_index(path: &Path, byte_len: usize, index: &Index) -> Result<(), ScipRejected> {
    verdict(path, byte_len as u64, !index.documents.is_empty())
}

/// The rule itself, over the two facts it needs. [`validate_index`] feeds it
/// from a decoded index and [`rejection_on_arrival`] from a scan of the
/// file, so the two cannot disagree about what is acceptable.
fn verdict(path: &Path, byte_len: u64, has_document: bool) -> Result<(), ScipRejected> {
    let rejected = |reason| ScipRejected {
        indexer: scratch_indexer_label(path).map(str::to_string),
        reason,
    };
    if byte_len == 0 {
        return Err(rejected(Rejection::ZeroBytes));
    }
    if !has_document {
        return Err(rejected(Rejection::NoDocuments));
    }
    Ok(())
}

/// The same rule, for an output an indexer has just written, without
/// decoding it (#150): an index is often hundreds of megabytes decoded, and
/// the importer decodes it again anyway. This reads only the file's
/// top-level fields, skipping each one's payload, and stops at the first
/// document.
///
/// What it cannot see is damage below the top level: a file whose framing
/// is sound but whose documents are corrupt passes here, fails the import's
/// decode, and is then discarded by [`discard_if_rejected`], which does
/// decode. A file whose top-level framing is broken is unparseable here, as
/// it is to a full decode. `None` when the file is fine or cannot be read.
pub fn rejection_on_arrival(path: &Path) -> Option<ScipRejected> {
    let file = std::fs::File::open(path).ok()?;
    let byte_len = file.metadata().ok()?.len();
    match has_top_level_document(&mut std::io::BufReader::new(file)) {
        Ok(has_document) => verdict(path, byte_len, has_document).err(),
        Err(e) => Some(ScipRejected {
            indexer: scratch_indexer_label(path).map(str::to_string),
            reason: Rejection::Unparseable(e.to_string()),
        }),
    }
}

/// Whether the serialized `Index` in `reader` has a `documents` entry.
fn has_top_level_document(reader: &mut dyn std::io::BufRead) -> protobuf::Result<bool> {
    // `Index.documents` is field 2, length-delimited (wire type 2).
    const DOCUMENTS_TAG: u32 = (2 << 3) | 2;
    let mut stream = protobuf::CodedInputStream::from_buf_read(reader);
    while let Some(tag) = stream.read_raw_tag_or_eof()? {
        if tag == DOCUMENTS_TAG {
            return Ok(true);
        }
        protobuf::rt::skip_field_for_tag(tag, &mut stream)?;
    }
    Ok(false)
}

/// [`validate_index`] on a file, decoding all of it: what the importer would
/// say. For the failure path ([`discard_if_rejected`]); an output that has
/// just arrived is checked by [`rejection_on_arrival`], which does not
/// decode. `None` when the file is fine, and also when
/// it cannot be read (missing, permission): that says nothing about the
/// output, so it is never a reason to delete it.
pub fn rejection_of(path: &Path) -> Option<ScipRejected> {
    let bytes = std::fs::read(path).ok()?;
    match Index::parse_from_bytes(&bytes) {
        Ok(index) => validate_index(path, bytes.len(), &index).err(),
        Err(e) => Some(ScipRejected {
            indexer: scratch_indexer_label(path).map(str::to_string),
            reason: Rejection::Unparseable(e.to_string()),
        }),
    }
}

/// Deletes `path` if its content is unusable and says why; leaves a usable
/// file alone. For the cleanup after a failed import: a good file that failed
/// for a transient reason must stay, so a later run can adopt it instead of
/// re-running the indexer. Decided from the file, never from error text.
pub fn discard_if_rejected(path: &Path) -> Option<ScipRejected> {
    let rejected = rejection_of(path)?;
    let _ = std::fs::remove_file(path);
    Some(rejected)
}

/// Order a file's symbols for the container lookup: the first one that holds a reference's
/// line is its container. The graph preload has no ORDER BY, so every tie must be settled by
/// the symbols themselves, never by row order, or the edges an import writes differ with it.
/// The order is: the smallest span (lines); then real code before the rest (a function,
/// method, test, class, struct or module, as `metadata::is_container` says, before a
/// variable, property or interface that happens to share its span; and among real code the
/// more deeply nested id first, so a member beats the owner that shares its span); then a
/// named symbol before a numeric literal member (`136`, `136#1`); then the earlier start
/// line; then the id.
/// `kind_of` gives a symbol's kind by id; an id it does not know ranks with the rest.
fn sort_for_containment<'a>(
    symbols: &mut [(u32, u32, String)],
    kind_of: impl Fn(&str) -> Option<&'a str>,
) {
    let key = |(start, end, id): &(u32, u32, String)| {
        let real_code = kind_of(id).is_some_and(metadata::is_container);
        let numeric = {
            let name = id.rsplit("::").next().unwrap_or(id);
            let base = name.split('#').next().unwrap_or(name);
            !base.is_empty() && base.bytes().all(|b| b.is_ascii_digit())
        };
        // Among real code, the more deeply nested id first: a class that shares its exact
        // span with its own member (`A` over `A::m`) must not be credited with the member's
        // reference. Other kinds all rank equal here.
        let nesting = if real_code {
            -(id.matches("::").count() as i64)
        } else {
            0
        };
        (
            *end as i64 - *start as i64,
            !real_code,
            nesting,
            numeric,
            *start,
            id.clone(),
        )
    };
    symbols.sort_by_cached_key(key);
}

/// Set `parent` and `visibility` on the Symbol rows the SCIP import has just matched:
/// `(id, parent, private)` per row; an id with no row is skipped.
///
/// The rows travel in a Parquet file and one `LOAD FROM` statement, not as a Cypher literal:
/// the database parses and binds a literal of structs at about 65 us a row, which was 11.3 of
/// the 31 s of a 163,358-row import, and not the lookup (the same ids as a literal list of
/// strings cost a tenth of that, and the key lookup about 1 ms for 2,000). It also needs no
/// escaping of the ids.
/// Writes each row's parent and visibility, and says which views, as bits, hold a row it
/// changed besides `scope` (none on a store of one view).
fn write_scope_metadata(
    conn: &GatedConnection<'_>,
    rows: &[(String, String, bool)],
    scope: Scope,
) -> Result<i64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let in_view = scope.holds("s");
    let _phase = crate::write_phase::enter(&"scip-import: scope metadata", rows.len() as u64);
    let column = |value: &dyn Fn(&(String, String, bool)) -> &str| -> Arc<dyn arrow::array::Array> {
        Arc::new(StringArray::from(
            rows.iter().map(value).collect::<Vec<_>>(),
        ))
    };
    let path = crate::graph::store_util::staging_parquet("infigraph_scip_scope");
    // On a graph with keys the `id` column holds each symbol's key: the file is data, where
    // no marker can stand.
    let key = scope.key_col_for("Symbol");
    let ids: Vec<&str> = rows.iter().map(|(id, _, _)| id.as_str()).collect();
    let keys = crate::graph::store_util::key_column(conn, scope, "Symbol", &ids)?;
    let names: Arc<dyn arrow::array::Array> = match keys {
        Some(keys) => Arc::new(StringArray::from(keys)),
        None => Arc::new(StringArray::from(ids)),
    };
    let written = parquet_loader::write_node_parquet(
        &path,
        &[
            ("id", DataType::Utf8),
            ("parent", DataType::Utf8),
            ("visibility", DataType::Utf8),
        ],
        vec![
            names,
            column(&|(_, parent, _)| parent.as_str()),
            column(&|(_, _, private)| if *private { "private" } else { "public" }),
        ],
    );
    // The ids travel exactly as spelled, on purpose: the old literal form folded a newline or tab
    // in an id to a space (`escape`), so such an id never matched a row the bulk COPY had
    // written as spelled. Exact is the form the COPY wrote; no id on the rule-library corpus
    // holds one, so the graph did not move.
    let result = written.and_then(|()| {
        let changed_under = if conn.store().several_views(conn)? {
            crate::graph::view_share::views_of(
                conn,
                &format!(
                    "LOAD FROM '{}' WITH id, parent, visibility MATCH (s:Symbol) WHERE s.{key} = id AND {in_view} \
                     AND s.views <> {} AND (s.parent IS NULL OR s.parent <> parent \
                     OR s.visibility IS NULL OR s.visibility <> visibility) RETURN DISTINCT s.views",
                    crate::graph::store_util::fwd_slash_path(&path),
                    scope.bit()
                ),
            )?
        } else {
            0
        };
        conn.query(&format!(
            "LOAD FROM '{}' WITH id, parent, visibility MATCH (s:Symbol) WHERE s.{key} = id AND {in_view} \
             SET s.parent = parent, s.visibility = visibility",
            crate::graph::store_util::fwd_slash_path(&path)
        ))
        .map(|_| changed_under)
        .map_err(Into::into)
    });
    let _ = std::fs::remove_file(&path);
    result
}

/// A file's container lookup (see [`sort_for_containment`]): the id of the first symbol whose
/// lines hold a reference's line. A file has far more references than distinct lines, and every
/// reference on a line has the same container, so each line is scanned once.
struct ContainerLookup<'a> {
    symbols: &'a [(u32, u32, String)],
    by_line: HashMap<u32, Option<&'a str>>,
    scans: usize,
}

impl<'a> ContainerLookup<'a> {
    /// `symbols` must already be in containment order.
    fn new(symbols: &'a [(u32, u32, String)]) -> Self {
        Self {
            symbols,
            by_line: HashMap::new(),
            scans: 0,
        }
    }

    fn of_line(&mut self, line: u32) -> Option<&'a str> {
        let symbols = self.symbols;
        let scans = &mut self.scans;
        *self.by_line.entry(line).or_insert_with(|| {
            *scans += 1;
            symbols
                .iter()
                .find(|(start, end, _)| line >= *start && line <= *end)
                .map(|(_, _, id)| id.as_str())
        })
    }
}

/// Import a SCIP index.scip file into the Infigraph graph store.
///
/// Matches SCIP definitions to existing tree-sitter symbols by (file, name)
/// and enriches them with compiler-grade type information. Builds cross-file
/// CALLS edges from SCIP references using an in-memory symbol map for speed.
pub fn import_scip_index(
    index_path: &Path,
    store: &GraphStore,
    project_root: Option<&Path>,
    scope: Scope,
) -> Result<ImportStats> {
    import_scip_index_enriched_at(index_path, store, project_root, None, scope)
}

/// `import_scip_index`, stamping `scip_generation` to
/// `enriched_ast_generation` -- the AST generation the enrichment started
/// from -- instead of the current one. See
/// `GraphStore::stamp_scip_generation_conn` for why that matters when the
/// indexers ran unlocked while the graph kept moving (the daemon's case).
pub fn import_scip_index_enriched_at(
    index_path: &Path,
    store: &GraphStore,
    project_root: Option<&Path>,
    enriched_ast_generation: Option<i64>,
    scope: Scope,
) -> Result<ImportStats> {
    with_import_losses(|| {
        import_scip_index_unrecorded(
            index_path,
            store,
            project_root,
            enriched_ast_generation,
            scope,
        )
    })
}

/// Run `import` as a `scip` run and put what it noted onto its stats, so
/// the losses reach the party that writes the `scip` last-run record even
/// when the import ran in another process (the daemon's coordinator).
fn with_import_losses(import: impl FnOnce() -> Result<ImportStats>) -> Result<ImportStats> {
    let run = crate::last_run::begin(crate::last_run::Kind::Scip);
    let result = import();
    let tally = run.end();
    result.map(|mut stats| {
        stats.losses = tally.losses;
        stats.overlapped = tally.overlapped;
        stats
    })
}

fn import_scip_index_unrecorded(
    index_path: &Path,
    store: &GraphStore,
    project_root: Option<&Path>,
    enriched_ast_generation: Option<i64>,
    scope: Scope,
) -> Result<ImportStats> {
    let views = scope.bit();
    let mut clock = crate::phase_clock::PhaseClock::start();
    let bytes = std::fs::read(index_path)
        .with_context(|| format!("failed to read {}", index_path.display()))?;

    let index = Index::parse_from_bytes(&bytes)
        .with_context(|| format!("failed to parse SCIP index: {}", index_path.display()))?;
    // Before the lock and the preflights: an output that cannot enrich
    // anything must not stamp the graph or reach the redundancy ledger.
    validate_index(index_path, bytes.len(), &index)?;
    // Only the length is needed from here on (#150): the decoded index owns
    // its strings, and the raw file is a second copy of it.
    let byte_len = bytes.len() as u64;
    drop(bytes);
    clock.lap("read+parse");

    let mut stats = ImportStats::default();
    let _lock = store.write_lock()?;
    let conn = store.connection()?;

    // Preflight disk headroom before any COPY/UNWIND write. Kuzu aborts the
    // whole process with an uncaught C++ exception on ENOSPC mid-transaction
    // rather than surfacing a Result -- this crashed sittir's SCIP import.
    if let Some(dir) = store.db_dir() {
        if let Err(shortfall) = crate::graph::store_util::check_disk_headroom(dir, byte_len) {
            anyhow::bail!("Auto-SCIP: refusing to import -- {shortfall}");
        }
        // R3.1.4d/#100: circuit breaker against the runaway-graph-growth
        // pattern, same call site as the disk-headroom preflight above.
        if let Err(msg) = crate::graph::store_util::check_graph_growth_ratio(dir, store.db_path()) {
            anyhow::bail!("Auto-SCIP: refusing to import -- {msg}");
        }
    }

    // Load learned pattern store for recording SCIP corrections
    let mut learned_store = project_root
        .map(crate::learned::LearnedStore::load)
        .unwrap_or_default();

    // Pre-load the edges already in the graph: the CALLS and INHERITS written
    // below are filtered against them (#176), and CALLS also shows when SCIP
    // resolves a call differently from tree-sitter (= a correction to learn
    // from). See the sibling Symbol preload below for why a failure here must
    // propagate.
    let existing_calls = preload_symbol_edges(&conn, "CALLS", scope)?;
    let existing_implementations = preload_symbol_edges(&conn, "IMPLEMENTS", scope)?;
    clock.lap("lock+preload edges");

    // Pre-load all symbols from graph into memory: (file, name) -> Vec<(start_line,
    // end_line, symbol_id)> -- carries each candidate's span so Pass 1 can pick the
    // SPECIFIC same-named symbol whose span contains a given occurrence, instead of
    // enriching every same-named symbol in the file (the collision bug fixed by
    // Phase 2's ordinal disambiguation in entities.rs now means genuinely distinct
    // same-named symbols have distinct, non-overlapping spans to disambiguate by).
    // file -> sorted Vec<(start_line, end_line, symbol_id)> for containment lookup
    // (unfiltered by name -- used for Pass 2's caller-attribution only).
    let mut file_name_to_ids: NameCandidates = HashMap::new();
    let mut file_symbols: HashMap<String, Vec<(u32, u32, String)>> = HashMap::new();

    // Must propagate a query failure here rather than silently falling back
    // to an empty map: every real symbol already in the graph would then
    // look brand-new to Pass 1 below and get re-inserted via COPY, and this
    // failure mode never self-heals -- the very next enrichment cycle
    // repeats it from the same graph state. This is what caused sittir's
    // graph to balloon: a large multi-language repo's `MATCH (s:Symbol)`
    // scan (tens of thousands of rows) is exactly the kind of query that
    // can fail under real-world resource pressure (buffer-manager
    // contention with the daemon's own concurrent watcher writes), and
    // `if let Ok(rows) = ...` was treating that failure identically to "this
    // is a brand-new project with no symbols yet".
    let in_view = scope.holds("s");
    let q = format!(
        "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.file, s.name, s.start_line, s.end_line, \
         s.docstring, s.scip_id, s.kind"
    );
    let rows = {
        let _phase = crate::write_phase::enter(&"scip-import: preload symbols", 0);
        conn.query(&q)
            .context("SCIP import: failed to preload existing symbols")?
    };
    // Every id already in the graph, gathered from the preload rows this
    // import is reading anyway -- see `make_ids_unique` (#153).
    let mut existing_symbol_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // What each symbol already is, by id: one map, one copy of each id.
    let mut existing: HashMap<String, ExistingSymbol> = HashMap::new();
    for row in rows {
        if row.len() < 8 {
            continue;
        }
        let sid = raw_string(&row[0]).to_string();
        existing_symbol_ids.insert(sid.clone());
        existing.insert(
            sid.clone(),
            ExistingSymbol {
                enrichment: enrichment_hash(raw_string(&row[5]), raw_string(&row[6])),
                scip_id: raw_string(&row[6]).to_string(),
                kind: raw_string(&row[7]).to_string(),
            },
        );
        let sfile = raw_string(&row[1]).to_string();
        let sname = raw_string(&row[2]).to_string();
        let sstart: u32 = row[3].to_string().trim_matches('"').parse().unwrap_or(0);
        let send: u32 = row[4].to_string().trim_matches('"').parse().unwrap_or(0);

        file_name_to_ids
            .entry((sfile.clone(), sname))
            .or_default()
            .push((sstart, send, sid.clone()));

        file_symbols
            .entry(sfile)
            .or_default()
            .push((sstart, send, sid));
    }

    // Sort file_symbols by span size (smallest first) for containment lookup
    for syms in file_symbols.values_mut() {
        sort_for_containment(syms, |id| existing.get(id).map(|e| e.kind.as_str()));
    }
    clock.lap("preload symbols");

    // #114: only documents whose file the graph already knows are imported.
    // The File set IS the ignore filter (the AST index applied
    // `.gitignore`/`.infigraphignore` when it created them) and also
    // excludes files deleted since the indexer ran -- the daemon runs
    // indexers unlocked while the graph keeps moving, so the index on disk
    // can name files the graph has since removed. Everything else would
    // become a Symbol with no File node: see `ImportStats::files_skipped`.
    // Propagated on failure for the same reason as the preloads above: an
    // empty set would silently skip every document.
    let in_view_f = scope.holds("f");
    let known_files: std::collections::HashSet<String> = conn
        .query(&format!("MATCH (f:File) WHERE {in_view_f} RETURN f.id"))
        .context("SCIP import: failed to preload File nodes")?
        .filter_map(|row| row.first().map(|v| raw_string(v).to_string()))
        .collect();
    let (documents, skipped): (Vec<_>, Vec<_>) = index
        .documents
        .iter()
        .partition(|d| known_files.contains(&d.relative_path));
    // A file edited since the indexer started is described by an output older
    // than the graph (a tree-sitter reindex may have dropped symbols this
    // document still names), so it waits for the next enrichment. Judged by
    // the snapshot beside the output; none = nothing is held back.
    let stale: std::collections::HashSet<String> = match project_root {
        Some(root) => {
            let names: Vec<&str> = documents.iter().map(|d| d.relative_path.as_str()).collect();
            snapshot::changed_since(root, index_path, &names)
                .into_iter()
                .collect()
        }
        None => Default::default(),
    };
    let documents: Vec<_> = documents
        .into_iter()
        .filter(|d| !stale.contains(&d.relative_path))
        .collect();
    let document_languages: HashMap<&str, String> = documents
        .iter()
        .map(|doc| {
            let language = match doc.language.to_ascii_lowercase().as_str() {
                "typescriptreact" => "tsx".to_owned(),
                "javascriptreact" => "jsx".to_owned(),
                "" => "scip".to_owned(),
                other => other.to_owned(),
            };
            (doc.relative_path.as_str(), language)
        })
        .collect();
    clock.lap("preload files");
    stats.files_skipped = skipped.len();
    stats.files_stale = stale.len();
    // Not filtered down to "only files that actually changed" -- SCIP
    // analyzed all of these, so treating the whole imported set as touched
    // is the safe over-approximation for a caller that just wants to notify
    // downstream consumers (e.g. the daemon's `on_event` callback) about
    // cross-file-dependents awareness.
    stats.touched_files = documents.iter().map(|d| d.relative_path.clone()).collect();
    if let Some(first) = skipped.first() {
        eprintln!(
            "Auto-SCIP: skipping {} document(s) whose file has no File node in the graph \
             (excluded by the index's ignore rules, or deleted since the indexer ran) -- \
             first: {}",
            skipped.len(),
            first.relative_path
        );
    }

    // Snapshot of what existed in the graph BEFORE this import pass -- used
    // below to scope the `.first()` fallback to genuinely pre-existing
    // ambiguity (a span-computation edge case against one already-known
    // symbol), never against a candidate `file_name_to_ids` gains *during*
    // this same Pass 1 loop. Without this, a second brand-new same-named
    // symbol in this batch sees the first one (just inserted a few lines
    // below) as its only "candidate", fails containment (their spans don't
    // overlap), and silently falls back to merging into it as an
    // "enrichment" instead of becoming its own symbol -- confirmed via
    // `probe_two_new_same_named_symbols_one_file`: two distinct new SCIP
    // symbols collapsed into one Symbol row with zero warning.
    // `file_name_to_ids` is never added to from here on; the symbols this pass
    // makes go into `made_name_to_ids`, so there is no second copy of the
    // preloaded map to take the snapshot from (#150: it held a clone of every
    // symbol's key and id for the whole import).
    let mut made_name_to_ids: NameCandidates = HashMap::new();

    // Build SCIP symbol -> definition file mapping (cross-file resolution)
    let mut scip_sym_to_file_name: HashMap<String, (String, String)> = HashMap::new();
    for doc in &documents {
        let file = &doc.relative_path;
        for occ in &doc.occurrences {
            if (occ.symbol_roles & SymbolRole::Definition as i32) == 0 {
                continue;
            }
            if occ.symbol.starts_with("local ") || occ.symbol.starts_with('<') {
                continue;
            }
            let name = scip_sym_to_name(&occ.symbol);
            scip_sym_to_file_name.insert(occ.symbol.clone(), (file.clone(), name));
        }
    }

    clock.lap("moniker map");

    // Pass 1: collect enrichments and new symbols in memory
    //
    // Enrichments only ever update `docstring`. Existing symbols already
    // have a correct start_line/end_line from tree-sitter's full-body AST
    // extraction; a SCIP definition occurrence's range is the span of the
    // identifier token itself, not the enclosing declaration, so it must
    // never be written back over the tree-sitter-derived span (previously
    // it was, silently collapsing every enriched symbol's displayed source
    // to ~1 line).
    let mut enrichments: Vec<(String, String, String)> = Vec::new();
    // Where each row's entry sits in `enrichments`: one entry per row, the LAST moniker the
    // pass gives it (a merged declaration has two monikers and one row).
    let mut enrichment_slot: HashMap<String, usize> = HashMap::new();
    let mut new_symbols: Vec<NewSymbolRow> = Vec::new();

    // SCIP moniker -> resolved tree-sitter Symbol.id, built as each definition
    // occurrence below is correlated to a specific symbol (by containment for
    // existing symbols, or its own fresh id for newly-created ones). A SCIP
    // moniker string is self-consistent across every occurrence of that symbol
    // within one index (definition AND every reference, disambiguator included),
    // so Pass 2/3 can look up a reference's target directly here instead of
    // re-deriving resolution through the lossy (file, name) map.
    let mut scip_sym_to_ts_id: HashMap<String, String> = HashMap::new();
    // (id, start line) -> the moniker of each row THIS pass made. Another
    // moniker is another symbol, whatever it is called and wherever it starts:
    // `Map#empty.` and the `empty` inside its inline type begin on one line.
    let mut made_in_pass: HashMap<(String, u32), String> = HashMap::new();
    // (id, start line) -> the moniker that enriched that EXISTING row this pass.
    let mut enriched_in_pass: HashMap<(String, u32), String> = HashMap::new();
    let mut literals_without_registry = false;

    for doc in &documents {
        let file = &doc.relative_path;
        let literal_members = literal_members_of(doc, project_root);
        literals_without_registry |= literal_members.registry_missing;

        let sym_info_map: HashMap<&str, &scip::types::SymbolInformation> = doc
            .symbols
            .iter()
            .map(|si| (si.symbol.as_str(), si))
            .collect();

        for occ in &doc.occurrences {
            if (occ.symbol_roles & SymbolRole::Definition as i32) == 0 {
                continue;
            }
            let scip_sym = &occ.symbol;
            let si = sym_info_map.get(scip_sym.as_str());
            let local_id = scip_sym
                .starts_with("local ")
                .then(|| si.and_then(|si| metadata::local_id(file, si, &sym_info_map)))
                .flatten();
            if scip_sym.starts_with('<') || (scip_sym.starts_with("local ") && local_id.is_none()) {
                continue;
            }
            if is_member_of_known_symbol(scip_sym, &scip_sym_to_file_name) {
                continue;
            }
            // A file-level definition -- scip-typescript's `a.ts/` at the file's
            // start, rust-analyzer's crate root `lib/` -- is a Module row like any
            // other, and the row is kept on purpose: it is the container of the
            // file's top-level references. Its out-edges are those references
            // (`client.ts::client.ts` has seven in the main checkout's graph), and no
            // IMPORTS edge carries them, so removing the row drops them. Checked on
            // scip-typescript, scip-tsrs and rust-analyzer output; scip-python (it
            // crashed here) and scip-go (not installed) were not.
            //
            // A type parameter or a parameter's own type is not a symbol:
            // no row, so no id for a reference to it to become an edge to.
            if is_parameter_symbol(scip_sym) {
                stats.symbols_skipped += 1;
                continue;
            }

            let span = occurrence_span(occ, file);
            // A member of an object literal: the key and the owners come from
            // the source (the moniker has the key only with a counter glued
            // on, and no owner), and are what the name, the match below and
            // the id are all made from. A literal no name binds has no
            // owners: `file::key`, numbered below like any repeated id.
            let literal = is_literal_member_moniker(scip_sym)
                .then(|| {
                    let (line, col, ..) = occurrence_range(occ);
                    literal_members.at(line, col)
                })
                .flatten()
                .filter(|member| names_literal_key(scip_sym, &member.name));
            let name = match literal {
                Some(member) => member.name.clone(),
                None if local_id.is_some() => si.unwrap().display_name.clone(),
                None => scip_sym_to_name(scip_sym),
            };
            let docstring = metadata::documentation(si);

            let key = (file.clone(), name.clone());
            // Among same-named candidates, pick the ONE whose span contains this
            // occurrence's identifier token -- not every same-named candidate.
            // Phase 2's ordinal disambiguation (entities.rs) means genuinely
            // distinct same-named symbols now have distinct, non-overlapping
            // spans, so containment reliably picks the right one. The `.first()`
            // fallback only covers a genuine span-computation edge case against
            // a symbol that already existed BEFORE this import pass -- it must
            // never fall back onto a candidate `file_name_to_ids` gained *during*
            // this same loop (that candidate is some other occurrence processed
            // moments ago, not this one), and only when pre-existing ambiguity is
            // low enough (a single candidate) to safely guess.
            //
            // A literal member is the exception on both counts: a symbol that
            // merely ENCLOSES its key (`function value() { return { value: 1 } }`)
            // is not it, so it matches only a candidate that starts on the
            // key's line (an object-literal method tree-sitter already
            // extracted), and it never takes the lone-candidate fallback.
            // Nor does it match a symbol THIS import just made: generated
            // one-line records repeat a key in sibling literals on one line,
            // and the second would merge into the first (889 sittir rows).
            // The id a literal member's own tree-sitter row would carry: the
            // best of several same-line candidates.
            let owner_bound = local_id.is_some()
                || (literal.is_none() && si.is_some_and(|info| !info.enclosing_symbol.is_empty()));
            let own_id = literal
                .as_ref()
                .map(|member| qualified_id(file, &member.owners, &name))
                .or_else(|| local_id.clone())
                .or_else(|| owner_bound.then(|| scip_symbol_id(file, scip_sym, &name)));
            // An interface member absent from the AST must not enrich the
            // only same-named class method. Rich SCIP metadata constrains
            // both containment matching and the lone-candidate fallback.
            let same_owner = |id: &str| {
                !owner_bound
                    || own_id
                        .as_ref()
                        .is_some_and(|own| without_ordinal(id) == without_ordinal(own))
            };
            // A file-level definition (see `is_file_level_definition`) is the
            // file's own container, so it matches only a Module row. Left open, a
            // name match took a function of the same name: rust-analyzer's crate
            // root `lib/` enriched `fn lib` in src/lib.rs with its moniker, and
            // the crate root had no row of its own.
            let file_level = is_file_level_definition(scip_sym, occ);
            let module_only = |id: &String| {
                !file_level
                    || existing
                        .get(id)
                        .is_some_and(|e| e.kind.eq_ignore_ascii_case("module"))
            };
            // Best candidate first: the row an earlier import gave THIS moniker,
            // then one with no moniker yet, then (a merged declaration, whose
            // two monikers share a row) one carrying another's. A row this pass
            // already gave another moniker is never a candidate, so sibling
            // members never share one.
            let rank = |s: u32, e: u32, id: &String| -> Option<u8> {
                if !same_owner(id) || !module_only(id) {
                    return None;
                }
                if made_in_pass
                    .get(&(id.clone(), s))
                    .is_some_and(|moniker| moniker != scip_sym)
                {
                    return None;
                }
                let moniker = existing
                    .get(id)
                    .map(|e| &e.scip_id)
                    .filter(|m| !m.is_empty());
                let taken = enriched_in_pass
                    .get(&(id.clone(), s))
                    .is_some_and(|m| m != scip_sym);
                if local_id.is_some() && taken {
                    return None;
                }
                if literal.is_some() {
                    if taken {
                        return None;
                    }
                    // an earlier import's row for THIS member (its moniker is
                    // unique in the file), or a method tree-sitter made that
                    // starts on the key's line
                    return match moniker {
                        Some(moniker) => (moniker == scip_sym).then_some(0),
                        None => (span.start_line == s
                            && existing
                                .get(id)
                                .is_some_and(|e| e.kind.eq_ignore_ascii_case("method")))
                        .then_some(if Some(id) == own_id.as_ref() { 1 } else { 2 }),
                    };
                }
                if span.start_line < s || span.start_line > e {
                    return None;
                }
                // a row another moniker took this pass is the last resort: two
                // monikers of a merged declaration share one, same-line
                // siblings must not
                Some(match moniker {
                    _ if taken => 3,
                    Some(moniker) if moniker == scip_sym => 0,
                    None => 1,
                    Some(_) => 2,
                })
            };
            // The preloaded candidates, then (never for a literal member) the
            // ones this pass made, in the order they were found.
            let matched = file_name_to_ids
                .get(&key)
                .into_iter()
                .chain(if literal.is_some() || file_level {
                    None
                } else {
                    made_name_to_ids.get(&key)
                })
                .flatten()
                .filter_map(|(s, e, id)| rank(*s, *e, id).map(|r| (r, *s, id)))
                // Equal ranks are ordered by start line, then id: the preload has no
                // ORDER BY, so a tie left to row order picks a different candidate on
                // each run over one unchanged graph.
                .min_by_key(|(r, s, id)| (*r, *s, id.as_str()))
                .map(|(_, s, id)| (s, id.clone()))
                .or_else(|| {
                    if literal.is_some() || local_id.is_some() {
                        return None;
                    }
                    file_name_to_ids.get(&key).and_then(|c| {
                        if c.len() == 1 {
                            c.first()
                                .filter(|(_, _, id)| same_owner(id) && module_only(id))
                                .map(|(s, _, id)| (*s, id.clone()))
                        } else {
                            None
                        }
                    })
                });

            if let Some((matched_start, sid)) = matched {
                enriched_in_pass.insert((sid.clone(), matched_start), scip_sym.clone());
                // Not compared with the row's stored value here: each of a merged
                // declaration's monikers was compared on its own, so the one equal to
                // the stored value was skipped and the other written, and a replay
                // wrote the opposite one (954 rows flipped `Name/` and `Name#` on every
                // import). The last one wins, as it always has on a fresh import, and
                // that one result is compared once, after the loop.
                let entry = (sid.clone(), docstring.to_string(), scip_sym.clone());
                match enrichment_slot.get(&sid) {
                    Some(&at) => enrichments[at] = entry,
                    None => {
                        enrichment_slot.insert(sid.clone(), enrichments.len());
                        enrichments.push(entry);
                    }
                }
                scip_sym_to_ts_id.insert(metadata::symbol_key(file, scip_sym), sid);
            } else {
                let kind = match si.map(|s| s.kind.enum_value_or_default()) {
                    Some(indexer_kind)
                        if indexer_kind != symbol_information::Kind::UnspecifiedKind =>
                    {
                        scip_kind_to_prism(&indexer_kind)
                    }
                    _ => scip_kind_from_moniker(scip_sym),
                };
                let sym_id = match literal {
                    Some(member) => qualified_id(file, &member.owners, &name),
                    None => local_id.unwrap_or_else(|| scip_symbol_id(file, scip_sym, &name)),
                };
                let (sl, _, el, _) = metadata::declaration_range(occ);
                let declared_start = scip_line_to_1based(sl);
                let declared_end = scip_line_to_1based(el);
                new_symbols.push((
                    sym_id.clone(),
                    name.clone(),
                    kind.as_str().to_string(),
                    file.clone(),
                    declared_start,
                    declared_end,
                    docstring.to_string(),
                    scip_sym.clone(),
                ));
                stats.symbols_added += 1;
                made_in_pass.insert((sym_id.clone(), declared_start), scip_sym.clone());
                scip_sym_to_ts_id.insert(metadata::symbol_key(file, scip_sym), sym_id.clone());
                made_name_to_ids.entry(key).or_default().push((
                    declared_start,
                    declared_end,
                    sym_id.clone(),
                ));
            }
        }

        stats.files_processed += 1;
    }

    // Members named without their owners are reported, not silent: the ids
    // are the counter-suffixed ones until an import that has the packs.
    if let Some(root) = project_root {
        if literals_without_registry {
            crate::degraded::live::set(
                root,
                crate::degraded::DegradedMode::ScipLiteralOwnersUnavailable,
            );
        } else {
            crate::degraded::live::clear(root, crate::degraded::SCIP_LITERAL_OWNERS_UNAVAILABLE);
        }
    }

    // Phase 2-style ordinal disambiguation (mirrors entities.rs's
    // tree-sitter path) for genuinely-distinct new SCIP symbols that share
    // an id -- `scip_symbol_id` puts the owner chain in the id, so what is
    // left is the real overloads (one moniker defined at several spans) and
    // owner-less repeats. Without this, both would carry the identical
    // unsuffixed id and the `seen_ids` dedup below would silently keep only
    // one, losing the other with no warning (confirmed via
    // `probe_two_new_same_named_symbols_one_file`). Ordinals continue past
    // whatever ids already exist for this base, so a newly-added symbol can
    // never collide with one already in the graph either.
    {
        let mut already: HashMap<&str, usize> = HashMap::new();
        for id in &existing_symbol_ids {
            *already.entry(without_ordinal(id)).or_default() += 1;
        }
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, (id, ..)) in new_symbols.iter().enumerate() {
            groups.entry(id.clone()).or_default().push(i);
        }
        for (base, mut idxs) in groups {
            let existing_count = already.get(base.as_str()).copied().unwrap_or(0);
            // Truly unambiguous: exactly one new occurrence in this batch,
            // and nothing pre-existing under this base either -- keep the
            // bare id (matches entities.rs's own single-occurrence case).
            // Otherwise (more than one new occurrence, and/or something
            // already exists for this base) every one of THIS batch's
            // occurrences needs a suffix continuing past `existing_count`,
            // including a solo one -- a lone new occurrence colliding with
            // pre-existing rows is exactly what caused a real
            // duplicated-primary-key COPY failure before this fix.
            if idxs.len() == 1 && existing_count == 0 {
                continue;
            }
            idxs.sort_by_key(|&i| (new_symbols[i].4, new_symbols[i].5));
            for (n, i) in idxs.into_iter().enumerate() {
                let new_id = format!("{base}#{}", existing_count + n + 1);
                new_symbols[i].0 = new_id.clone();
                scip_sym_to_ts_id.insert(
                    metadata::symbol_key(&new_symbols[i].3, &new_symbols[i].7),
                    new_id,
                );
            }
        }
    }

    // A row whose stored docstring and scip_id already equal what the pass last gave it is
    // left alone (#178): an unchanged index rewrites nothing.
    enrichments.retain(|(id, doc, scip_id)| {
        existing.get(id).map(|e| e.enrichment) != Some(enrichment_hash(doc, scip_id))
    });
    stats.symbols_enriched += enrichments.len();

    clock.lap("pass 1 collect");

    // Bulk insert new SCIP symbols via Parquet COPY FROM. Genuinely distinct
    // same-named symbols are disambiguated above, and `make_ids_unique` has
    // made every id free (dropping only a literal duplicate: the same
    // definition occurrence observed twice) before this point. On a COPY
    // failure against an id that already exists in the graph, drop that one
    // record and retry rather than falling back to UNWIND for the whole
    // batch; only exhausting MAX_SYMBOL_RETRIES falls back.
    const CHUNK: usize = 2000;
    const MAX_SYMBOL_RETRIES: usize = 20;
    if !new_symbols.is_empty() {
        let sym_pq = staging_parquet("infigraph_scip_symbols");

        // Collisions with rows already in the graph are settled up front, in
        // one pass, rather than one-per-failed-COPY (#153); a collision renames
        // the row, and only the same definition seen twice is dropped.
        let (mut remaining, renamed, duplicates) =
            make_ids_unique(new_symbols, &existing_symbol_ids);
        for (moniker, id) in renamed {
            scip_sym_to_ts_id.insert(moniker, id);
        }
        // The container of a reference is looked up by span: the new rows join
        // it under the ids they end up with, not the ones they were made with.
        for (id, _, _, file, start, end, ..) in &remaining {
            file_symbols
                .entry(file.clone())
                .or_default()
                .push((*start, *end, id.clone()));
        }
        let new_kinds: HashMap<&str, &str> = remaining
            .iter()
            .map(|(id, _, kind, ..)| (id.as_str(), kind.as_str()))
            .collect();
        for syms in file_symbols.values_mut() {
            sort_for_containment(syms, |id| {
                new_kinds
                    .get(id)
                    .copied()
                    .or_else(|| existing.get(id).map(|e| e.kind.as_str()))
            });
        }
        if duplicates > 0 {
            crate::last_run::note(
                "symbols dropped: the same definition twice",
                duplicates as u64,
                "an indexer reported one definition occurrence more than once",
            );
        }

        // On a store of several views, another view's import of the same file version
        // has already written the symbols only SCIP knows, under the keys they would get
        // here. This view takes those rows as they stand; only the rest is loaded.
        {
            let conn = store.connection()?;
            if store.several_views(&conn)? {
                let ids: Vec<&str> = remaining.iter().map(|(id, ..)| id.as_str()).collect();
                let taken = crate::graph::view_share::take_rows(&conn, "Symbol", &ids, scope)?;
                remaining.retain(|(id, ..)| !taken.contains(id));
            }
        }

        // Re-check growth on every attempt (#132 gap 1): each retry is a
        // whole new COPY, and a retry loop is exactly the shape that can
        // outgrow a once-per-call preflight.
        let mut gate = store.growth_gate(1);
        // ...and bound what this loop may spend, not just how big the store
        // may get (#157). This is the loop from the #153 incident: 13
        // retries carried the graph to 42GB, because each attempt re-COPYs
        // the whole remaining batch and a failed COPY still commits durable
        // data.
        let mut budget = store.copy_retry_budget();
        for attempt in 0..MAX_SYMBOL_RETRIES {
            if remaining.is_empty() {
                break;
            }
            gate.tick()?;
            let _phase =
                crate::write_phase::enter(&"scip-import: COPY Symbol", remaining.len() as u64);

            // Fresh connection every attempt -- a caught COPY failure can
            // leave Kùzu's internal transaction bookkeeping wedged for
            // whatever query runs next on that same connection (see
            // `copy_edges_with_bad_record_retry`'s doc comment for the
            // production incident this mirrors).
            let conn = store.connection()?;

            let ids: Vec<&str> = remaining.iter().map(|(id, ..)| id.as_str()).collect();
            // What the engine names a rejected row by: its key, on a graph that has them.
            let keys = crate::graph::store_util::key_column(&conn, scope, "Symbol", &ids)?;
            let names: Vec<&str> = remaining
                .iter()
                .map(|(_, name, ..)| name.as_str())
                .collect();
            let kinds: Vec<&str> = remaining
                .iter()
                .map(|(_, _, kind, ..)| kind.as_str())
                .collect();
            let files: Vec<&str> = remaining
                .iter()
                .map(|(_, _, _, file, ..)| file.as_str())
                .collect();
            let start_lines: Vec<i64> = remaining
                .iter()
                .map(|(_, _, _, _, sl, ..)| *sl as i64)
                .collect();
            let end_lines: Vec<i64> = remaining.iter().map(|(.., el, _, _)| *el as i64).collect();
            let docs: Vec<&str> = remaining.iter().map(|(.., doc, _)| doc.as_str()).collect();
            let scip_ids: Vec<&str> = remaining
                .iter()
                .map(|(.., scip_id)| scip_id.as_str())
                .collect();
            let n = remaining.len();
            let empty_str: Vec<&str> = vec![""; n];
            let scip_lang: Vec<&str> = remaining
                .iter()
                .map(|row| {
                    document_languages
                        .get(row.3.as_str())
                        .map(String::as_str)
                        .unwrap_or("scip")
                })
                .collect();
            let pub_vis: Vec<&str> = vec!["public"; n];
            let zeros: Vec<i64> = vec![0; n];
            let empty_str2: Vec<&str> = vec![""; n];

            let pq_ok = crate::graph::store_util::write_keyed_node_parquet(
                &sym_pq,
                keys.clone(),
                &[
                    ("id", DataType::Utf8),
                    ("name", DataType::Utf8),
                    ("kind", DataType::Utf8),
                    ("file", DataType::Utf8),
                    ("start_line", DataType::Int64),
                    ("end_line", DataType::Int64),
                    ("signature_hash", DataType::Utf8),
                    ("language", DataType::Utf8),
                    ("visibility", DataType::Utf8),
                    ("parent", DataType::Utf8),
                    ("docstring", DataType::Utf8),
                    ("complexity", DataType::Int64),
                    ("parameters", DataType::Utf8),
                    ("return_type", DataType::Utf8),
                    ("scip_id", DataType::Utf8),
                    ("views", DataType::Int64),
                ],
                vec![
                    Arc::new(StringArray::from(ids)),
                    Arc::new(StringArray::from(names)),
                    Arc::new(StringArray::from(kinds)),
                    Arc::new(StringArray::from(files)),
                    Arc::new(Int64Array::from(start_lines)),
                    Arc::new(Int64Array::from(end_lines)),
                    Arc::new(StringArray::from(empty_str.clone())),
                    Arc::new(StringArray::from(scip_lang)),
                    Arc::new(StringArray::from(pub_vis)),
                    Arc::new(StringArray::from(empty_str)),
                    Arc::new(StringArray::from(docs)),
                    Arc::new(Int64Array::from(zeros)),
                    Arc::new(StringArray::from(empty_str2.clone())),
                    Arc::new(StringArray::from(empty_str2)),
                    Arc::new(StringArray::from(scip_ids)),
                    Arc::new(Int64Array::from(vec![views; n])),
                ],
            )
            .is_ok();

            if !pq_ok {
                eprintln!("Auto-SCIP: parquet write failed, falling back to UNWIND");
                break;
            }
            // Arms on the first attempt only; never fires on it.
            budget.arm(std::fs::metadata(&sym_pq).map(|m| m.len()).unwrap_or(0));
            if let Some(why) = budget.exceeded() {
                eprintln!(
                    "Auto-SCIP: COPY Symbol abandoning retries at attempt {}/{MAX_SYMBOL_RETRIES} \
                     -- {why}; falling back to UNWIND",
                    attempt + 1
                );
                break;
            }

            match conn.query(&format!(
                "COPY Symbol ({}id, name, kind, file, start_line, end_line, signature_hash, language, visibility, parent, docstring, complexity, parameters, return_type, scip_id, views) FROM '{}'",
                scope.key_column_for("Symbol"),
                fwd_slash_path(&sym_pq)
            )) {
                Ok(_) => {
                    remaining.clear();
                    break;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(stop) = store.stop_if_committed_but_fold_failed(&msg) {
                        let _ = std::fs::remove_file(&sym_pq);
                        return Err(stop);
                    }
                    if let Some(bad) = extract_bad_copy_value(&msg) {
                        let before = remaining.len();
                        match &keys {
                            Some(keys) => {
                                let mut keys = keys.iter();
                                remaining.retain(|_| keys.next().is_some_and(|key| key != bad));
                            }
                            None => remaining.retain(|(id, ..)| id != bad),
                        }
                        if remaining.len() < before {
                            eprintln!(
                                "Auto-SCIP: COPY Symbol dropped bad-PK record (attempt {}/{MAX_SYMBOL_RETRIES}), retrying",
                                attempt + 1
                            );
                            continue;
                        }
                    }
                    eprintln!("Auto-SCIP: COPY Symbol failed ({e}), falling back to UNWIND");
                    break;
                }
            }
        }

        if !remaining.is_empty() {
            // Fresh connection: the retry loop above may have just failed a
            // COPY on whatever connection it was using.
            let conn = store.connection()?;
            for chunk in remaining.chunks(CHUNK) {
                gate.tick()?;
                let _phase = crate::write_phase::enter(
                    &"scip-import: UNWIND Symbol fallback",
                    chunk.len() as u64,
                );
                let rows: Vec<String> = chunk
                    .iter()
                    .map(|(id, name, kind, file, start, end, doc, scip_id)| {
                        format!(
                            "{{{}id: '{}', name: '{}', kind: '{}', file: '{}', sl: {}, el: {}, doc: '{}', scip: '{}', lang: '{}'}}",
                            scope.key_field_for("Symbol", id),
                            escape(id),
                            escape(name),
                            escape(kind),
                            escape(file),
                            start,
                            end,
                            escape(doc),
                            escape(scip_id),
                            document_languages.get(file.as_str()).map(String::as_str).unwrap_or("scip")
                        )
                    })
                    .collect();
                let _ = conn.query(&format!(
                    "UNWIND [{}] AS s CREATE (:Symbol {{{}id: s.id, name: s.name, kind: s.kind, file: s.file, start_line: s.sl, end_line: s.el, signature_hash: '', language: s.lang, visibility: 'public', parent: '', docstring: s.doc, complexity: 0, parameters: '', return_type: '', scip_id: s.scip, views: {views}}})",
                    rows.join(", "),
                    scope.key_from("s")
                ));
            }
        }
        let _ = std::fs::remove_file(&sym_pq);
    }

    // Bulk write enrichments via UNWIND (updates can't use COPY FROM).
    // Only docstring is enriched -- see the note on `enrichments` above for
    // why start_line/end_line must never be written here.
    // Fresh connection: the Symbol-COPY block above may have just failed a
    // COPY on whatever connection it was using.
    let conn = store.connection()?;
    // The views, as bits, that hold a row this import changes: on a store of several
    // views a symbol's row is every view's that holds that version of the file.
    // Each is told as soon as its rows are about to change (`rows_changed_under`), not
    // at the end: an import that stops later has still changed them.
    let mut told: i64 = 0;
    let several_views = store.several_views(&conn)?;
    let mut gate = store.growth_gate(1);
    for chunk in enrichments.chunks(CHUNK) {
        gate.tick()?;
        let _phase = crate::write_phase::enter(&"scip-import: enrich UNWIND", chunk.len() as u64);
        let rows: Vec<String> = chunk
            .iter()
            .map(|(id, doc, scip_id)| {
                format!(
                    "{{id: {}, doc: '{}', scip: '{}'}}",
                    scope.key_lit_for("Symbol", id),
                    escape(doc),
                    escape(scip_id)
                )
            })
            .collect();
        if several_views {
            let changing = crate::graph::view_share::views_of(
                &conn,
                &format!(
                    "UNWIND [{}] AS e MATCH (s:Symbol) WHERE s.{} = e.id AND {in_view} \
                     AND s.views <> {views} AND (s.docstring IS NULL OR s.docstring <> e.doc \
                     OR s.scip_id IS NULL OR s.scip_id <> e.scip) RETURN DISTINCT s.views",
                    rows.join(", "),
                    scope.key_col_for("Symbol")
                ),
            )?;
            store.rows_changed_under(&conn, &_lock, changing & !told, scope)?;
            told |= changing;
        }
        let _ = conn.query(&format!(
            "UNWIND [{}] AS e MATCH (s:Symbol) WHERE s.{} = e.id AND {in_view} SET s.docstring = e.doc, s.scip_id = e.scip",
            rows.join(", "),
            scope.key_col_for("Symbol")
        ));
    }

    clock.lap("symbol COPY+enrich");

    // Metadata enriches node attributes only after final ids (including any
    // ordinal collision fixes) are known. Local ids stay raw in scip_id, while
    // every internal lookup keys them by the document as required by SCIP.
    let mut kinds = HashMap::new();
    let mut non_containers = std::collections::HashSet::new();
    let mut parent_updates = Vec::new();
    for doc in &documents {
        for info in &doc.symbols {
            let key = metadata::symbol_key(&doc.relative_path, &info.symbol);
            let kind = info.kind.enum_value_or_default();
            if kind != symbol_information::Kind::UnspecifiedKind {
                kinds.insert(key.clone(), kind);
            }
            let Some(id) = scip_sym_to_ts_id.get(&key) else {
                continue;
            };
            if kind != symbol_information::Kind::UnspecifiedKind
                && !metadata::is_container(scip_kind_to_prism(&kind).as_str())
                && !existing
                    .get(id)
                    .is_some_and(|e| metadata::is_container(&e.kind))
            {
                non_containers.insert(id.as_str());
            }
            let parent = scip_sym_to_ts_id.get(&metadata::symbol_key(
                &doc.relative_path,
                &info.enclosing_symbol,
            ));
            if info.symbol.starts_with("local ")
                || (!existing_symbol_ids.contains(id) && parent.is_some())
            {
                parent_updates.push((
                    id.clone(),
                    parent.cloned().unwrap_or_default(),
                    info.symbol.starts_with("local "),
                ));
            }
        }
    }
    clock.lap("scope metadata");
    let mut gate = store.growth_gate(1);
    gate.tick()?;
    let changed = write_scope_metadata(&conn, &parent_updates, scope)
        .context("SCIP import: writing enclosing symbols")?;
    store.rows_changed_under(&conn, &_lock, changed & !told, scope)?;
    clock.lap("parent writes");

    // Only explicit metadata narrows the legacy containment lookup. A
    // kind-less object property may own an initializer call, while a typed
    // local variable must not steal references from its enclosing function.
    for symbols in file_symbols.values_mut() {
        symbols.retain(|(_, _, id)| !non_containers.contains(id.as_str()));
    }

    // Pass 2: occurrences retain the distinction between calls and reads /
    // writes. A named local variable cannot become a call or a caller just
    // because its token shares a line with a function body.
    let mut reference_edges: std::collections::BTreeMap<
        &str,
        std::collections::HashSet<(String, String)>,
    > = Default::default();
    for doc in &documents {
        let file = &doc.relative_path;
        let mut containers =
            ContainerLookup::new(file_symbols.get(file).map_or(&[][..], Vec::as_slice));
        for occ in &doc.occurrences {
            if (occ.symbol_roles & SymbolRole::Definition as i32) != 0
                || occ.symbol.starts_with('<')
            {
                continue;
            }
            let ref_line = scip_line_to_1based(occurrence_range(occ).0);
            let container = containers.of_line(ref_line).map(str::to_owned);
            let key = metadata::symbol_key(file, &occ.symbol);
            let Some(target_id) = scip_sym_to_ts_id.get(&key).cloned() else {
                continue;
            };
            // A reference that no symbol of the file contains starts no edge. A
            // top-level one is contained by the file-level definition, which the
            // definition pass turns into a Module row on purpose (see the note
            // there); where an indexer gave none, the reference is counted and
            // nothing is written.
            let Some(container_id) = container else {
                stats.references_without_container += 1;
                continue;
            };
            if container_id == target_id {
                continue;
            }
            let kind = if existing
                .get(&target_id)
                .is_some_and(|e| e.kind.eq_ignore_ascii_case("Function"))
            {
                Some(symbol_information::Kind::Function)
            } else {
                kinds.get(&key).copied()
            };
            let tables = metadata::reference_tables(kind, occ.symbol_roles);
            // Detect SCIP correction: if tree-sitter had a CALLS edge from
            // container_id to a *different* target for the same call name,
            // SCIP is overriding it — record as a learned pattern.
            if tables.contains(&"CALLS") && project_root.is_some() {
                if let Some(existing_targets) = existing_calls.get(&container_id) {
                    let call_name = target_id.rsplit("::").next().unwrap_or(&target_id);
                    let target_file = target_id
                        .rsplit("::")
                        .nth(1)
                        .or_else(|| target_id.split("::").next())
                        .unwrap_or(&target_id);
                    let ts_had_different = existing_targets.iter().any(|ts_tgt| {
                        ts_tgt != &target_id
                            && ts_tgt.rsplit("::").next().unwrap_or(ts_tgt) == call_name
                    });
                    if ts_had_different {
                        let source_file = container_id.split("::").next().unwrap_or(&container_id);
                        learned_store.record_correction(
                            source_file,
                            call_name,
                            target_file,
                            &target_id,
                        );
                        stats.corrections_learned += 1;
                    }
                }
            }

            for &table in tables {
                reference_edges
                    .entry(table)
                    .or_default()
                    .insert((container_id.clone(), target_id.clone()));
            }
        }
    }
    clock.lap("pass 2 occurrences");
    for (table, edges) in reference_edges {
        let pairs = crate::graph::store_util::absent_edges(
            &conn,
            table,
            "Symbol",
            "Symbol",
            edges.into_iter().collect(),
            scope,
        )?;
        stats.references_added += pairs.len();
        if pairs.is_empty() {
            continue;
        }
        let _phase = crate::write_phase::enter(&"scip-import: reference edges", pairs.len() as u64);
        copy_edges_with_bad_record_retry(
            store,
            table,
            pairs,
            "Symbol",
            "Symbol",
            &staging_parquet("infigraph_scip_references"),
            scope,
        )?;
    }

    // Pass 3: is_implementation covers both heritage and member contracts in
    // the SCIP protocol. Explicit kinds distinguish class->interface and
    // member implementations from type inheritance. Legacy metadata falls
    // back to INHERITS as before.
    let mut relationships: std::collections::BTreeMap<
        &str,
        std::collections::HashSet<(String, String)>,
    > = Default::default();
    for doc in &documents {
        for info in &doc.symbols {
            let key = metadata::symbol_key(&doc.relative_path, &info.symbol);
            let Some(source) = scip_sym_to_ts_id.get(&key) else {
                continue;
            };
            for rel in &info.relationships {
                if !rel.is_implementation {
                    continue;
                }
                let target_key = metadata::symbol_key(&doc.relative_path, &rel.symbol);
                let Some(target) = scip_sym_to_ts_id.get(&target_key) else {
                    continue;
                };
                if source == target {
                    continue;
                }
                // TypeScript also permits `implements SomeClass`. In that
                // case both SCIP kinds are Class; the AST carries the keyword.
                let table = if existing_implementations
                    .get(source)
                    .is_some_and(|targets| targets.contains(target))
                {
                    "IMPLEMENTS"
                } else {
                    metadata::implementation_table(
                        kinds.get(&key).copied(),
                        kinds.get(&target_key).copied(),
                    )
                };
                relationships
                    .entry(table)
                    .or_default()
                    .insert((source.clone(), target.clone()));
            }
        }
    }
    // Remove precisely the legacy misclassified pairs when a rich producer
    // proves them to be implementations. Other inheritance stays untouched.
    if let Some(pairs) = relationships.get("IMPLEMENTS") {
        for chunk in pairs.iter().collect::<Vec<_>>().chunks(CHUNK) {
            let _phase =
                crate::write_phase::enter(&"scip-import: correct heritage", chunk.len() as u64);
            let rows: Vec<_> = chunk
                .iter()
                .map(|(source, target)| {
                    format!(
                        "{{a: {}, b: {}}}",
                        scope.key_lit_for("Symbol", source),
                        scope.key_lit_for("Symbol", target)
                    )
                })
                .collect();
            let in_view_edge = scope.holds_all(&["a", "r"]);
            let key = scope.key_col_for("Symbol");
            if store.several_views(&conn)? {
                // Another view may hold the edge: this one lets go of it.
                let in_view_a = scope.holds("a");
                crate::graph::view_share::drop_edges(
                    &conn,
                    &format!(
                        "UNWIND [{}] AS p MATCH (a:Symbol)-[r:INHERITS]->(b:Symbol) \
                         WHERE a.{key} = p.a AND b.{key} = p.b AND {in_view_a}",
                        rows.join(", ")
                    ),
                    scope,
                )
                .context("SCIP import: correcting implementation edges")?;
                continue;
            }
            conn.query(&format!("UNWIND [{}] AS p MATCH (a:Symbol)-[r:INHERITS]->(b:Symbol) WHERE a.{key} = p.a AND b.{key} = p.b AND {in_view_edge} DELETE r", rows.join(", ")))
                .context("SCIP import: correcting implementation edges")?;
        }
    }
    for (table, edges) in relationships {
        let pairs = crate::graph::store_util::absent_edges(
            &conn,
            table,
            "Symbol",
            "Symbol",
            edges.into_iter().collect(),
            scope,
        )?;
        stats.relations_added += pairs.len();
        if pairs.is_empty() {
            continue;
        }
        let _phase =
            crate::write_phase::enter(&"scip-import: implementation edges", pairs.len() as u64);
        copy_edges_with_bad_record_retry(
            store,
            table,
            pairs,
            "Symbol",
            "Symbol",
            &staging_parquet("infigraph_scip_implementations"),
            scope,
        )?;
    }

    clock.lap("passes 2+3 edges");

    // Persist learned corrections (if any were recorded)
    if let Some(root) = project_root {
        if stats.corrections_learned > 0 {
            if let Err(e) = learned_store.save(root) {
                eprintln!("warning: failed to save learned patterns: {e}");
            }
        }
    }

    // R3.3.4: stamp only here -- never on an ordinary AST reindex -- so
    // comparing this against ast_generation surfaces exactly the drift the
    // watcher's AST-only incremental reindex silently leaves behind.
    store.stamp_scip_generation_conn(&conn, &_lock, scope, enriched_ast_generation)?;

    // Still under the write lock, so what is digested is what this import left.
    // A failure costs the record and with it one more run, never the import.
    if let (Some(root), Some(label)) = (project_root, scratch_indexer_label(index_path)) {
        match crate::graph::GraphQuery::new(&conn, scope).scip_inputs() {
            Ok(inputs) => {
                stats.input_digest =
                    freshness::digest_after_import(label, &inputs, root, index_path);
            }
            Err(e) => eprintln!("[scip-import] {label}: inputs not digested: {e:#}"),
        }
    }

    if let Some(dir) = store.db_dir() {
        crate::graph::store_util::stamp_healthy_graph_size_if_unset(
            dir,
            &dir.join(crate::graph::names::STEM),
        );
    }
    clock.lap("stamp");
    eprintln!("[scip-import] phases: {}", clock.report());

    Ok(stats)
}

/// SCIP line numbers are 0-based; every line stored in the graph is 1-based,
/// because tree-sitter extraction writes `row + 1` (see `entities.rs`).
///
/// Convert at the boundary where SCIP data enters rather than at the sites
/// that compare the two. Converting at a comparison instead would leave
/// SCIP-created symbols *stored* 0-based while tree-sitter ones are 1-based,
/// so the graph would keep holding mixed-base rows and the next import would
/// hit the same mismatch from the other direction.
fn scip_line_to_1based(line: i32) -> u32 {
    (line.max(0) as u32).saturating_add(1)
}

/// An occurrence's range as `(start_line, start_col, end_line, end_col)`, all
/// 0-based as SCIP writes them. SCIP 0.10 made `typed_range` the preferred
/// form and told new producers not to set the legacy `range` array, so the
/// typed range is read first and the array only when it is absent. A range
/// that is neither (or a malformed array) reads as all zeros, as it always did.
/// The one place an occurrence's position is read.
fn occurrence_range(occ: &Occurrence) -> (i32, i32, i32, i32) {
    use scip::types::occurrence::Typed_range;
    let typed = match &occ.typed_range {
        Some(Typed_range::SingleLineRange(r)) => {
            Some((r.line, r.start_character, r.line, r.end_character))
        }
        Some(Typed_range::MultiLineRange(r)) => {
            Some((r.start_line, r.start_character, r.end_line, r.end_character))
        }
        // A typed form this version does not know: use the legacy array.
        Some(_) | None => None,
    };
    typed.unwrap_or(match occ.range.as_slice() {
        [sl, sc, el, ec] => (*sl, *sc, *el, *ec),
        [line, sc, ec] => (*line, *sc, *line, *ec),
        _ => (0, 0, 0, 0),
    })
}

fn occurrence_span(occ: &Occurrence, file: &str) -> Span {
    let (start_line, start_col, end_line, end_col) = occurrence_range(occ);
    Span {
        file: file.to_string(),
        start_line: scip_line_to_1based(start_line),
        start_col: start_col as u32,
        end_line: scip_line_to_1based(end_line),
        end_col: end_col as u32,
    }
}

/// Extract the display name of the last descriptor in a SCIP symbol string.
///
/// SCIP symbols end with a chain of `<name><suffix>` descriptors (suffix is one
/// of `.` term, `#` type, `/` namespace, `:` macro, or `(...)`.` method with an
/// optional disambiguator) and the suffix is the literal last character, e.g.
/// `rust-analyzer cargo sittir-core 0.0.0 is_allowed_node_key().` or `.../crate/`.
/// The suffix must be stripped *before* looking for the name, otherwise it reads
/// as trailing empty text.
///
/// Non-identifier names (file paths, string-literal object keys, etc.) are
/// quoted by the indexer -- backticks for file-path descriptors, double quotes
/// for term names that aren't valid bare identifiers -- and may carry a
/// trailing disambiguator digit run the indexer appends to distinguish
/// repeated non-identifier names in the same scope (e.g. `"'"0`, `` `x`1 ``).
/// A method/term descriptor may also chain a non-empty `(...)` disambiguator
/// group after its own (usually empty) parens, e.g. `findNestedSeparator().(rule).`.
/// Both kinds of disambiguator are folded back into the returned name rather
/// than dropped: dropping either collapses distinct symbols onto one name,
/// causing a primary-key collision on insert (observed on sittir -- both a
/// duplicate-symbol-insert failure and, separately, a dangling-edge-endpoint
/// failure whose "name" had silently fallen back to the raw, unparsed symbol
/// string once the old single-`if` parens handling failed to find any
/// identifier left to extract).
fn scip_sym_to_name(scip_sym: &str) -> String {
    accessor_name(descriptor_name(scip_sym))
}

/// scip-typescript spells an accessor `<get>x` / `<set>x` and a constructor
/// `<constructor>`; tree-sitter names the same `method_definition` `x` /
/// `constructor`, so these are what a SCIP row must be called to find (and be
/// found by) the row tree-sitter made. A getter and a setter then number as
/// overloads. A private member `#x` is written that way in source and tree-sitter
/// extracts none (`private_property_identifier` is not in the method pattern):
/// kept as written.
fn accessor_name(name: String) -> String {
    if let Some(rest) = name
        .strip_prefix("<get>")
        .or_else(|| name.strip_prefix("<set>"))
    {
        return rest.to_string();
    }
    if name == "<constructor>" {
        return "constructor".to_string();
    }
    name
}

/// A quoted member name keeps the source's own spelling, not the quotes the
/// indexer wraps a non-identifier name in: `'c-strings'` is `c-strings`, as
/// tree-sitter names a member it has. A name that is a single quote (`'`)
/// keeps it, as it has no pair to strip.
fn unquote_name(name: &str) -> &str {
    for quote in ['\'', '"'] {
        if name.len() >= 2 && name.starts_with(quote) && name.ends_with(quote) {
            return &name[1..name.len() - 1];
        }
    }
    name
}

fn descriptor_name(scip_sym: &str) -> String {
    let mut s = scip_sym.trim_end();

    // Strip a trailing method terminator.
    if let Some(rest) = s.strip_suffix('.') {
        s = rest;
    }

    // Strip trailing `(...)` disambiguator groups, possibly chained. An
    // empty group (the common case for a plain method call) carries no
    // information and is dropped; a non-empty one is preserved by appending
    // it to the extracted name below.
    let mut suffix = String::new();
    while s.ends_with(')') {
        let Some(open) = s.rfind('(') else { break };
        let inner = &s[open + 1..s.len() - 1];
        if !inner.is_empty() {
            suffix = format!(".{inner}{suffix}");
        }
        s = s[..open].trim_end_matches(['#', '/', ':', '.']);
    }

    // Strip a single trailing suffix marker (type/namespace/macro/term).
    let mut s = s.trim_end_matches(['#', '/', ':', '.']);

    // Peel off a trailing disambiguator digit run that immediately follows a
    // closing quote, keeping it to append to the extracted name below.
    let mut disambiguator = "";
    let digit_start = s
        .rfind(|c: char| !c.is_ascii_digit())
        .map(|i| i + 1)
        .unwrap_or(0);
    if digit_start > 0 && digit_start < s.len() {
        let quote = s.as_bytes()[digit_start - 1];
        if quote == b'`' || quote == b'"' {
            disambiguator = &s[digit_start..];
            s = &s[..digit_start];
        }
    }

    // Quoted descriptor name: `Name` or "Name" (with disambiguators re-attached).
    for quote in ['`', '"'] {
        if let Some(rest) = s.strip_suffix(quote) {
            if let Some(start) = rest.rfind(quote) {
                let name = unquote_name(&rest[start + 1..]);
                return format!("{name}{disambiguator}{suffix}");
            }
        }
    }

    // Bare identifier: trailing run of alphanumeric/underscore characters.
    // `$` is an identifier character in JavaScript and TypeScript (`$kind`),
    // and tree-sitter names the member with it, so the SCIP name keeps it.
    let ident_start = s
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .map(|i| i + 1)
        .unwrap_or(0);
    if ident_start < s.len() {
        format!("{}{disambiguator}{suffix}", &s[ident_start..])
    } else if !suffix.is_empty() {
        suffix.trim_start_matches('.').to_string()
    } else {
        scip_sym.to_string()
    }
}

/// The language packs the import reads object-literal owners with. Set once
/// per process by whoever opens a project (`CodeIndex::open_shared`), because
/// the import runs behind `GraphBackend`, which carries no registry, and
/// every process uses the one bundled set. Without it (a bare store in a
/// test) a literal member simply keeps the id its moniker gives it.
static LANGUAGES: std::sync::OnceLock<Arc<crate::lang::LanguageRegistry>> =
    std::sync::OnceLock::new();

/// Hand the import the process's language registry. The first call wins.
pub fn use_language_registry(registry: Arc<crate::lang::LanguageRegistry>) {
    let _ = LANGUAGES.set(registry);
}

/// True when `scip_sym` is the object-literal member `key` (its last descriptor
/// is the key and the indexer's per-file counter). The key is read from the
/// file as it is now, the index may be older: a shifted line puts the position
/// on another member, whose name is then not this moniker's.
///
/// scip-typescript spells a key that is not an identifier with its quotes, so
/// the moniker's descriptor is `'a-b'0` or `"a-b"0` while `key` is `a-b`: both
/// spellings are tried. `key` is the source's text between the quotes, which
/// the moniker repeats as written (`'it\'s'0`).
fn names_literal_key(scip_sym: &str, key: &str) -> bool {
    let spellings = [key.to_string(), format!("'{key}'"), format!("\"{key}\"")];
    scip_descriptors(scip_sym)
        .and_then(|mut d| d.pop())
        .is_some_and(|last| {
            spellings.iter().any(|spelled| {
                last.name
                    .strip_prefix(spelled.as_str())
                    .is_some_and(|counter| {
                        !counter.is_empty() && counter.bytes().all(|b| b.is_ascii_digit())
                    })
            })
        })
}

/// scip-typescript names an object-literal member `<key><N>:` -- the key and
/// a per-file counter, with no owner. A meta descriptor ending in a digit is
/// how the moniker says so; the key itself comes from the source, because
/// `x1` + counter 0 and `x` + counter 10 read the same.
fn is_literal_member_moniker(scip_sym: &str) -> bool {
    scip_descriptors(scip_sym)
        .and_then(|mut d| d.pop())
        .is_some_and(|last| {
            last.kind == DescriptorKind::Meta
                && !is_type_literal(&last.name)
                && last.name.ends_with(|c: char| c.is_ascii_digit())
        })
}

/// The object-literal members of one file, as SCIP's positions find them.
struct FileLiterals {
    members: HashMap<(u32, u32), crate::extract::LiteralMember>,
    source: Vec<u8>,
    /// Byte offset where each line starts.
    line_starts: Vec<usize>,
    /// The file defines literal members and this process has no language
    /// registry to ask who owns them (`use_language_registry` never ran).
    registry_missing: bool,
}

impl FileLiterals {
    fn none() -> Self {
        Self {
            members: HashMap::new(),
            source: Vec::new(),
            line_starts: Vec::new(),
            registry_missing: false,
        }
    }

    /// The member whose key starts at SCIP's `(line, column)`. SCIP counts the
    /// column in UTF-16 units from the start of the line (scip-typescript) and
    /// tree-sitter in bytes, so a line with non-ASCII text before the key
    /// would miss it without the conversion. Lines are split at `\n` only: a
    /// file with a BOM, a lone `\r` or U+2028 counts lines differently from
    /// the indexer, so its members are not found (they keep the SCIP name).
    fn at(&self, line: i32, utf16_col: i32) -> Option<&crate::extract::LiteralMember> {
        let (line, col) = (line.max(0) as u32, utf16_col.max(0) as u32);
        self.members.get(&(line, self.byte_column(line, col)))
    }

    fn byte_column(&self, line: u32, utf16_col: u32) -> u32 {
        let Some(&start) = self.line_starts.get(line as usize) else {
            return utf16_col;
        };
        let end = self
            .line_starts
            .get(line as usize + 1)
            .copied()
            .unwrap_or(self.source.len());
        let Ok(text) = std::str::from_utf8(&self.source[start..end]) else {
            return utf16_col;
        };
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units >= utf16_col {
                return byte as u32;
            }
            units += ch.len_utf16() as u32;
        }
        text.len() as u32
    }
}

/// The object-literal members of `doc`'s file, when the document defines any
/// (`is_literal_member_moniker`): read from the file as it is now, with the
/// pack's own `@member.*` captures. Empty when there is nothing to ask,
/// nowhere to read it from, or no pack to ask with.
fn literal_members_of(doc: &scip::types::Document, project_root: Option<&Path>) -> FileLiterals {
    let defines_one = doc.occurrences.iter().any(|o| {
        (o.symbol_roles & SymbolRole::Definition as i32) != 0
            && !o.symbol.starts_with("local ")
            && is_literal_member_moniker(&o.symbol)
    });
    let (true, Some(root), Some(registry)) = (defines_one, project_root, LANGUAGES.get()) else {
        return FileLiterals {
            registry_missing: defines_one && LANGUAGES.get().is_none(),
            ..FileLiterals::none()
        };
    };
    let Ok(source) = std::fs::read(root.join(&doc.relative_path)) else {
        return FileLiterals::none();
    };
    let Some(pack) = registry.for_file_with_content(&doc.relative_path, &source) else {
        return FileLiterals::none();
    };
    let members = crate::extract::literal_members(&source, pack);
    let line_starts = std::iter::once(0)
        .chain(
            source
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        )
        .collect();
    FileLiterals {
        members,
        source,
        line_starts,
        registry_missing: false,
    }
}

/// One descriptor of a SCIP symbol: a name and what the suffix after it said.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Descriptor {
    name: String,
    kind: DescriptorKind,
}

/// SCIP's descriptor suffixes: `/` namespace, `#` type, `.` term,
/// `name(disambiguator).` method, `:` meta, `!` macro, `[name]` type
/// parameter, `(name)` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DescriptorKind {
    Namespace,
    Type,
    Term,
    Method,
    Meta,
    Macro,
    TypeParam,
    Param,
}

/// Whether a definition is a whole file's own namespace: the last descriptor is
/// a namespace and the definition starts at the file's first position. That is
/// rust-analyzer's crate root (`lib/` at 0:0, `bin/<package>/` for a binary) and
/// scip-typescript's `a.ts/`. A namespace declared in the file (`namespace Box`)
/// starts later on its line, so it is not one.
fn is_file_level_definition(scip_sym: &str, occ: &Occurrence) -> bool {
    let (line, col, ..) = occurrence_range(occ);
    line == 0
        && col == 0
        && scip_descriptors(scip_sym).and_then(|d| d.last().map(|d| d.kind))
            == Some(DescriptorKind::Namespace)
}

/// The descriptors of `scip_sym`, in order, or `None` when it does not parse
/// (a symbol from an indexer that bends the grammar keeps its old id).
///
/// A symbol is `<scheme> <manager> <package> <version> <descriptors>`; a
/// field holding a space doubles it.
fn scip_descriptors(scip_sym: &str) -> Option<Vec<Descriptor>> {
    let mut rest = scip_sym;
    for _ in 0..4 {
        let mut chars = rest.char_indices().peekable();
        let cut = loop {
            let (i, c) = chars.next()?;
            if c != ' ' {
                continue;
            }
            if chars.peek().is_some_and(|&(_, n)| n == ' ') {
                chars.next();
                continue;
            }
            break i + 1;
        };
        rest = &rest[cut..];
    }
    let chars: Vec<char> = rest.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // `` `quoted name` `` (a backtick doubles) or a bare run up to a suffix.
    let name_at = |i: &mut usize, stop: &[char]| -> Option<String> {
        let mut name = String::new();
        if chars.get(*i) == Some(&'`') {
            *i += 1;
            loop {
                let c = *chars.get(*i)?;
                *i += 1;
                if c == '`' {
                    if chars.get(*i) == Some(&'`') {
                        name.push('`');
                        *i += 1;
                        continue;
                    }
                    break;
                }
                name.push(c);
            }
            name = unquote_name(&name).to_string();
        } else {
            while let Some(&c) = chars.get(*i) {
                if stop.contains(&c) {
                    break;
                }
                name.push(c);
                *i += 1;
            }
        }
        Some(name)
    };
    while i < chars.len() {
        match chars[i] {
            '(' => {
                i += 1;
                let name = name_at(&mut i, &[')'])?;
                i += 1;
                if chars.get(i) == Some(&'.') {
                    i += 1;
                }
                out.push(Descriptor {
                    name,
                    kind: DescriptorKind::Param,
                });
            }
            '[' => {
                i += 1;
                let name = name_at(&mut i, &[']'])?;
                i += 1;
                out.push(Descriptor {
                    name,
                    kind: DescriptorKind::TypeParam,
                });
            }
            _ => {
                let name = name_at(&mut i, &['/', '#', '.', ':', '!', '('])?;
                let kind = match chars.get(i)? {
                    '/' => DescriptorKind::Namespace,
                    '#' => DescriptorKind::Type,
                    '.' => DescriptorKind::Term,
                    ':' => DescriptorKind::Meta,
                    '!' => DescriptorKind::Macro,
                    '(' => {
                        while *chars.get(i)? != ')' {
                            i += 1;
                        }
                        i += 1;
                        if chars.get(i) != Some(&'.') {
                            return None;
                        }
                        DescriptorKind::Method
                    }
                    _ => return None,
                };
                i += 1;
                out.push(Descriptor { name, kind });
            }
        }
    }
    Some(out)
}

/// scip-typescript names an anonymous type literal `typeLiteral<N>:`; the
/// member path says more than the counter does.
fn is_type_literal(name: &str) -> bool {
    name.strip_prefix("typeLiteral")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// True when `scip_sym` names a type parameter (`Box#[T]`), a parameter
/// (`f().(x)`), or something inside a parameter's inline type
/// (`f().(opts)typeLiteral3:key.`): syntax with no stable owner of its own,
/// which indexers report as definitions. Decided on the descriptors' kinds,
/// never on a name. rust-analyzer's `impl#[Type]` is no type parameter: the
/// bracket names the type the block is for.
fn is_parameter_symbol(scip_sym: &str) -> bool {
    let Some(descriptors) = scip_descriptors(scip_sym) else {
        return false;
    };
    descriptors.iter().enumerate().any(|(i, d)| match d.kind {
        DescriptorKind::Param => true,
        DescriptorKind::TypeParam => {
            let owner = descriptors[..i]
                .iter()
                .rev()
                .find(|p| p.kind != DescriptorKind::TypeParam);
            !owner.is_some_and(|o| o.kind == DescriptorKind::Type && o.name == "impl")
        }
        _ => false,
    })
}

/// The names that own `scip_sym`, outermost first: the types, terms and
/// methods before its last descriptor. A namespace is the file or module (the
/// id already has the file), a type parameter or parameter is no owner, and
/// rust-analyzer's `impl#[Type]` is owned by `Type`.
fn scip_owner_chain(file: &str, scip_sym: &str) -> Vec<String> {
    let Some(descriptors) = scip_descriptors(scip_sym) else {
        return Vec::new();
    };
    let Some((last, before)) = descriptors.split_last() else {
        return Vec::new();
    };
    if matches!(last.kind, DescriptorKind::Param | DescriptorKind::TypeParam) {
        return Vec::new();
    }
    // scip-typescript writes the file's path as namespace descriptors, the
    // last one being the file itself; a `namespace` declared in the file comes
    // after it and owns what it declares. Anything before is the path.
    let file_name = file.rsplit('/').next().unwrap_or(file);
    let declared_from = match before.iter().position(|d| d.name == file_name) {
        Some(file_at) if scip_sym.starts_with("scip-typescript ") => file_at + 1,
        _ => before.len(),
    };
    let mut chain = Vec::new();
    for (i, d) in before.iter().enumerate() {
        match d.kind {
            DescriptorKind::Type if d.name == "impl" => {
                if let Some(ty) = before[i + 1..]
                    .iter()
                    .find(|n| n.kind == DescriptorKind::TypeParam)
                {
                    chain.push(ty.name.clone());
                }
            }
            DescriptorKind::Type
            | DescriptorKind::Term
            | DescriptorKind::Method
            | DescriptorKind::Macro => chain.push(d.name.clone()),
            DescriptorKind::Meta if is_type_literal(&d.name) => {}
            DescriptorKind::Namespace if i >= declared_from => chain.push(d.name.clone()),
            DescriptorKind::Meta
            | DescriptorKind::Namespace
            | DescriptorKind::TypeParam
            | DescriptorKind::Param => {}
        }
    }
    chain
}

/// The id the import gives each definition of `relative_path` in a SCIP index
/// that it would make a symbol of, for a test to hold against what tree-sitter
/// extracts from the same file: a member both find must read the same, or the
/// import makes a second symbol instead of enriching the first.
#[doc(hidden)]
pub fn definition_ids(index_bytes: &[u8], relative_path: &str) -> Result<Vec<String>> {
    let index = Index::parse_from_bytes(index_bytes).context("not a SCIP index")?;
    let Some(doc) = index
        .documents
        .iter()
        .find(|d| d.relative_path == relative_path)
    else {
        return Ok(Vec::new());
    };
    Ok(doc
        .occurrences
        .iter()
        .filter(|o| (o.symbol_roles & SymbolRole::Definition as i32) != 0)
        .filter(|o| !o.symbol.starts_with("local ") && !o.symbol.starts_with('<'))
        .filter(|o| !is_parameter_symbol(&o.symbol))
        .map(|o| scip_symbol_id(relative_path, &o.symbol, &scip_sym_to_name(&o.symbol)))
        .collect())
}

/// The id of a symbol only SCIP knows: `file::Owner::...::name`, the shape
/// tree-sitter gives a method (`entities.rs`), so one member of a type reads
/// the same whichever indexer found it. No owner, `file::name`.
fn scip_symbol_id(file: &str, scip_sym: &str, name: &str) -> String {
    qualified_id(file, &scip_owner_chain(file, scip_sym), name)
}

/// `file::Owner::...::name`.
fn qualified_id(file: &str, owners: &[String], name: &str) -> String {
    let mut id = String::from(file);
    for owner in owners {
        id.push_str("::");
        id.push_str(owner);
    }
    id.push_str("::");
    id.push_str(name);
    id
}

/// `id` without a trailing `#<digits>` ordinal.
fn without_ordinal(id: &str) -> &str {
    match id.rsplit_once('#') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => id,
    }
}

/// The kind of a symbol the indexer reports no kind for (scip-typescript
/// reports none at all), read from the last descriptor of its moniker: a
/// namespace is a module, a term (a property or variable) a variable, and a
/// type a class (a moniker cannot tell a class from an interface or a type
/// alias). A meta descriptor (`:`) that is an object-literal member (a key
/// and a counter, `is_literal_member_moniker`) is a property, so a variable,
/// like a term. Other meta descriptors keep their kind: scip-python gives the
/// file-level module `mod/__init__:`, which is not a variable. A method is a
/// method when a type owns it, else a function.
fn scip_kind_from_moniker(scip_sym: &str) -> SymbolKind {
    let Some(descriptors) = scip_descriptors(scip_sym) else {
        return SymbolKind::Function;
    };
    let Some((last, before)) = descriptors.split_last() else {
        return SymbolKind::Function;
    };
    match last.kind {
        DescriptorKind::Namespace => SymbolKind::Module,
        DescriptorKind::Term => SymbolKind::Variable,
        DescriptorKind::Meta if is_literal_member_moniker(scip_sym) => SymbolKind::Variable,
        DescriptorKind::Type => SymbolKind::Class,
        DescriptorKind::Method
            if before
                .last()
                .is_some_and(|d| d.kind == DescriptorKind::Type) =>
        {
            SymbolKind::Method
        }
        _ => SymbolKind::Function,
    }
}

fn scip_kind_to_prism(kind: &symbol_information::Kind) -> SymbolKind {
    use symbol_information::Kind::*;
    match kind {
        Function | AbstractMethod | StaticMethod | PureVirtualMethod | ProtocolMethod
        | TraitMethod | TypeClassMethod => SymbolKind::Function,
        Method | MethodAlias | MethodReceiver | MethodSpecification => SymbolKind::Method,
        Class | SingletonClass => SymbolKind::Class,
        Struct => SymbolKind::Struct,
        Interface => SymbolKind::Interface,
        Trait | TypeClass => SymbolKind::Trait,
        Enum | EnumMember => SymbolKind::Enum,
        File | Module | Namespace | Package => SymbolKind::Module,
        Variable | StaticVariable | Field | Property | SelfParameter | Parameter => {
            SymbolKind::Variable
        }
        Constant => SymbolKind::Constant,
        _ => SymbolKind::Function,
    }
}

#[derive(Default, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ImportStats {
    pub files_processed: usize,
    pub symbols_added: usize,
    pub symbols_enriched: usize,
    pub symbols_skipped: usize,
    pub relations_added: usize,
    pub references_added: usize,
    /// References whose target this import knows but whose position lies in no
    /// symbol of the file (no container), so no edge can start there. Dropped
    /// silently until this counter: a reference at the top level of a file is
    /// dropped when the file has no file-level definition to contain it (see the
    /// container lookup in the reference pass). Nothing is written for them.
    #[serde(default)]
    pub references_without_container: usize,
    pub corrections_learned: usize,
    /// Every document this SCIP index covered, relative to the project
    /// root. Not filtered down to "only files that actually changed" --
    /// SCIP analyzed all of these, so treating the whole set as touched is
    /// the safe over-approximation for a caller that just wants to notify
    /// downstream consumers (e.g. the daemon's `on_event` callback) about
    /// cross-file-dependents awareness, not re-derive a precise per-file
    /// diff from the enrichment/new-symbol passes above.
    pub touched_files: Vec<String>,
    /// Documents the indexer analyzed whose file has no `File` node in the
    /// graph, skipped whole rather than imported (#114). A SCIP indexer
    /// runs over the entire checkout and never reads `.gitignore`/
    /// `.infigraphignore`, so its output covers paths the AST index
    /// deliberately excluded (`dist/`, nested worktrees under an ignored
    /// `scratchpad/`) plus any file deleted after the indexer ran. Symbols
    /// created for those have no DEFINES edge, are invisible to file-scoped
    /// queries, are never reached by the file/prefix removal paths (which
    /// find files via File nodes), come back on every enrichment after an
    /// `index --full`, and fail `infigraph verify`.
    #[serde(default)]
    pub files_skipped: usize,
    /// Documents whose file changed after the indexer started (see
    /// [`snapshot_path`]): skipped whole, because the output describes a file
    /// the graph has since seen differently. The next enrichment covers them.
    #[serde(default)]
    pub files_stale: usize,
    /// What the import lost on its way (edges the COPY dropped, ...), for the
    /// `scip` last-run record (#209). Empty for a clean import.
    #[serde(default)]
    pub losses: Vec<crate::last_run::Loss>,
    /// Another run was active in the importing process, so `losses` may
    /// include its own.
    #[serde(default)]
    pub overlapped: bool,
    /// The digest of the indexer's inputs as this import left them in the
    /// graph (`freshness`), for the ledger entry the import earns. `None` when
    /// the import has no indexer behind it, or a file it reads changed while it
    /// ran.
    #[serde(default)]
    pub input_digest: Option<String>,
}

impl ImportStats {
    /// The multi-line, label-per-line form `infigraph scip-import` and the
    /// `scip_import` MCP tool print.
    pub fn report(&self) -> String {
        format!(
            "SCIP import complete:\n  files processed: {}\n  files skipped (no File node): {}\n  \
             files skipped (changed since the indexer ran): {}\n  symbols added: {}\n  symbols enriched: {}\n  relations added: {}\n  \
             references added: {}\n  corrections learned: {}",
            self.files_processed,
            self.files_skipped,
            self.files_stale,
            self.symbols_added,
            self.symbols_enriched,
            self.relations_added,
            self.references_added,
            self.corrections_learned,
        )
    }
}

/// The one-line form every `Auto-SCIP:`/daemon log line uses.
impl std::fmt::Display for ImportStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "enriched {} symbols, {} new symbols, {} references, {} type relationships, \
             {} corrections learned ({} files processed, {} skipped: no File node{}{}{})",
            self.symbols_enriched,
            self.symbols_added,
            self.references_added,
            self.relations_added,
            self.corrections_learned,
            self.files_processed,
            self.files_skipped,
            if self.files_stale > 0 {
                format!(
                    ", {} left for the next run: changed since the indexer ran",
                    self.files_stale
                )
            } else {
                String::new()
            },
            if self.symbols_skipped > 0 {
                format!(", {} parameter descriptors left out", self.symbols_skipped)
            } else {
                String::new()
            },
            if self.references_without_container > 0 {
                format!(
                    ", {} references with no enclosing symbol left out",
                    self.references_without_container
                )
            } else {
                String::new()
            },
        )
    }
}

/// The completion line for a SCIP import, naming the indexer behind it when
/// one is known.
///
/// The daemon already labels every SCIP *failure* path -- `SCIP {label} import
/// skipped`/`failed`/`abandoned` (`infigraph-cli/src/info_commands.rs`) -- and
/// dropped the label only on success, so a completed import could not be
/// attributed to a language (#186). This joins that family rather than adding
/// a sixth phrasing for one concept.
///
/// The caller supplies its own prefix (`[daemon] ` for the coordinator,
/// `Auto-SCIP: ` for the CLI path), so this deliberately carries neither.
///
/// `None` for an import with no indexer behind it -- a user's own
/// `scip-import --index <path>` -- which prints the original unlabelled form.
pub fn scip_import_log_line(label: Option<&str>, stats: &ImportStats) -> String {
    match label {
        Some(label) => format!("SCIP {label} import complete: {stats}"),
        None => format!("SCIP import complete: {stats}"),
    }
}

/// The per-project lock around one SCIP enrichment (running the indexers and
/// importing what they wrote).
pub const SCIP_ENRICH_LOCK: &str = "scip-enrich.lock";

/// The entry of a main checkout's `.infigraph/` that holds rust-analyzer's own
/// build artifacts (see [`rust_analyzer_target_dir`]). A cache a full rebuild,
/// a snapshot and a clone all leave alone.
pub const RUST_ANALYZER_TARGET: &str = "ra-target";

/// The `CARGO_TARGET_DIR` for rust-analyzer's SCIP run in `root`.
///
/// rust-analyzer reads a Rust workspace by running `cargo check` (for build
/// scripts and proc macros), which takes cargo's lock on the target directory's
/// build dir. Left to inherit the environment it shares that directory with the
/// builds a person runs, and a foreground `cargo test` then waits for the
/// indexer (measured: "Blocking waiting for file lock on build directory"). The
/// indexer runs in the background class, so that wait is as long as the
/// indexer's starvation. A directory of its own removes the contention at the
/// price of one more set of build artifacts.
///
/// One per main checkout, not per worktree: the worktrees of a repository share
/// it, since they share the dependencies it caches. A path outside git is its
/// own main checkout.
pub fn rust_analyzer_target_dir(root: &Path) -> PathBuf {
    let main = crate::worktree::main_worktree_path(root).unwrap_or_else(|_| root.to_path_buf());
    main.join(".infigraph").join(RUST_ANALYZER_TARGET)
}

/// What the loser of [`try_begin_enrichment`] says, to whichever log it writes
/// to. A skipped enrichment is not a failure: it is logged, never recorded as a
/// problem.
pub const ENRICHMENT_SKIPPED: &str = "SCIP enrichment already running for this project; skipped";

/// Held for the length of one enrichment. Dropping it frees the project for the
/// next one; so does the holder dying, since it is an OS lock.
pub struct EnrichmentGuard {
    _lock: Option<crate::lockfile::LockFile>,
}

/// Try to become the one enrichment of `root` that is running. `None` means
/// another is, and this has already said so ([`ENRICHMENT_SKIPPED`]); the caller
/// returns without running indexers. It never waits.
///
/// Every entry point takes it: the daemon's enrichment task, the detached
/// `scip-enrich` child, and the foreground `--no-embed` pass. Without it two
/// of them run the same indexers at once (the deterministic repro in #209 item
/// 15), one's cleanup removes the shared `scip-tmp/` under the other's output,
/// and the slot pool queues other projects behind the duplicates. The trade-off
/// is accepted: the loser does not pick up edits made after the running
/// enrichment started; the next `index` or the staleness trigger does.
pub fn try_begin_enrichment(root: &Path, role: &str) -> Option<EnrichmentGuard> {
    let dir = root.join(".infigraph");
    // Nothing to enrich without a project directory, and a lock file would
    // create one.
    if !dir.is_dir() {
        return Some(EnrichmentGuard { _lock: None });
    }
    let path = dir.join(SCIP_ENRICH_LOCK);
    match crate::lockfile::try_acquire(&path, role) {
        Ok(Some(lock)) => Some(EnrichmentGuard { _lock: Some(lock) }),
        Ok(None) => {
            match crate::lockfile::read_holder(&path) {
                Some(holder) => eprintln!(
                    "{ENRICHMENT_SKIPPED} (held by pid {}, {})",
                    holder.pid, holder.role
                ),
                None => eprintln!("{ENRICHMENT_SKIPPED}"),
            }
            None
        }
        // A lock that cannot be taken must not stop enrichment: fail open, as
        // the slot pools do.
        Err(e) => {
            eprintln!("warning: could not take {SCIP_ENRICH_LOCK}: {e:#}; enriching without it");
            Some(EnrichmentGuard { _lock: None })
        }
    }
}

/// The directory SCIP indexers write their scratch output to, under a
/// project's `.infigraph/`.
pub const SCIP_SCRATCH_DIR: &str = "scip-tmp";

/// `<root>/.infigraph/scip-tmp` -- where every SCIP indexer's scratch output
/// lands, and the only directory [`scratch_indexer_label`] will name an
/// indexer from.
pub fn scip_scratch_dir(root: &Path) -> std::path::PathBuf {
    root.join(".infigraph").join(SCIP_SCRATCH_DIR)
}

/// The run-unique name for one indexer's scratch output (#139): `run_id` is
/// `<pid>-<nanos>`, so the daemon's own staleness-triggered enrichment cannot
/// collide with a user's concurrent `scip-enrich`/`index --full`.
///
/// Paired with [`scratch_indexer_label`], which reads the indexer back out of
/// it. Keep them together: a divergence between the two surfaces only as a
/// silently missing label, never as a failure.
pub fn scratch_file_name(binary_name: &str, run_id: &str) -> String {
    format!("{binary_name}.{run_id}.scip")
}

/// The indexer that produced a SCIP scratch file, recovered from its path.
///
/// Reads back what [`scratch_file_name`] wrote (#139), and is the complement
/// of `infigraph-cli`'s `scip_run_pid`, which takes the run-id half of the
/// same `rsplit_once('.')` -- the two must agree, so both read the name the
/// same way.
///
/// Recovering the label from the path is what lets the daemon's import log
/// name its indexer (#186) without adding a field to the serde-serialized
/// `WriteRequest::ScipImport`, whose shape older clients still depend on.
///
/// `None` for anything that is not a scratch file: a user's own
/// `scip-import --index <path>` has no indexer behind it, and a dot in its
/// stem must not be misread as one.
pub fn scratch_indexer_label(scip_path: &Path) -> Option<&str> {
    if scip_path.parent()?.file_name()?.to_str()? != SCIP_SCRATCH_DIR {
        return None;
    }
    scratch_file_indexer(scip_path)
}

/// The indexer a scratch file's *name* belongs to, without asking where the
/// file lives.
///
/// For callers already scanning the scratch directory -- `adoptable_scip_output`
/// is handed the directory to scan, so re-checking its name is both redundant
/// and wrong. [`scratch_indexer_label`] is the guarded reading, for callers
/// holding a path of unknown provenance. One parse, two policies: the format
/// itself is read here and nowhere else.
///
/// Reads `.partial` as readily as `.scip` -- the reclaim paths (#180 ask 3)
/// inspect both.
pub fn scratch_file_indexer(scip_path: &Path) -> Option<&str> {
    let (binary, _run_id) = scip_path.file_stem()?.to_str()?.rsplit_once('.')?;
    Some(binary)
}

#[cfg(test)]
mod import_losses_tests {
    use super::{with_import_losses, ImportStats};

    /// #209 item 11: what an import loses on its way (edges a COPY drops)
    /// is noted where it happens, and has to reach whoever writes the `scip`
    /// record -- the daemon's callback, which sees only the stats.
    #[test]
    fn losses_noted_during_an_import_ride_on_its_stats() {
        let stats = with_import_losses(|| {
            crate::last_run::note("REFERENCES edges dropped: missing endpoint", 4, "no node");
            Ok(ImportStats::default())
        })
        .unwrap();

        assert_eq!(stats.losses.len(), 1, "{stats:?}");
        assert_eq!(stats.losses[0].count, 4);
        assert!(!stats.overlapped);
    }

    #[test]
    fn a_clean_import_has_no_losses() {
        let stats = with_import_losses(|| Ok(ImportStats::default())).unwrap();
        assert!(stats.losses.is_empty());
    }

    #[test]
    fn a_failed_import_is_still_an_error_and_closes_its_run() {
        let failed = with_import_losses(|| anyhow::bail!("refused"));
        assert!(failed.is_err());
        // The run closed with it: a later one is not flagged as overlapping.
        let next = with_import_losses(|| Ok(ImportStats::default())).unwrap();
        assert!(!next.overlapped);
    }
}

#[cfg(test)]
mod import_log_line_tests {
    use super::{scip_import_log_line, ImportStats};

    fn stats() -> ImportStats {
        ImportStats {
            files_processed: 3,
            symbols_enriched: 7,
            ..Default::default()
        }
    }

    /// The daemon already labels every SCIP *failure* path -- `[daemon] SCIP
    /// {label} import skipped/failed/abandoned` (`info_commands.rs`) -- and
    /// dropped the label only on success (#186). A completed import joins
    /// that family rather than inventing a sixth phrasing.
    #[test]
    fn a_labelled_import_names_its_indexer_in_the_daemon_log_family() {
        let line = scip_import_log_line(Some("scip-typescript"), &stats());
        assert!(
            line.starts_with("SCIP scip-typescript import complete: "),
            "expected the `SCIP {{label}} import ...` shape, got: {line}"
        );
        assert!(line.contains("7 symbols"), "stats must survive: {line}");
    }

    /// A user's own `scip-import --index <path>` has no indexer behind it, so
    /// the line must degrade to the unlabelled wording rather than print an
    /// empty slot or a bogus name.
    #[test]
    fn an_unlabelled_import_omits_the_indexer_slot_entirely() {
        let line = scip_import_log_line(None, &stats());
        assert!(
            line.starts_with("SCIP import complete: "),
            "expected the unlabelled shape, got: {line}"
        );
    }
}

#[cfg(test)]
mod scratch_name_tests {
    use super::{scip_scratch_dir, scratch_file_indexer, scratch_file_name, scratch_indexer_label};
    use std::path::Path;

    /// The parse and the directory guard are separate concerns, and conflating
    /// them broke adoption: `adoptable_scip_output` scans a directory it was
    /// handed and already knows is the scratch dir, so re-checking that
    /// directory's *name* is both redundant and wrong -- its own test hands it
    /// a bare temp dir. Callers holding an arbitrary path (the daemon, which
    /// may be given a user's `scip-import --index`) want the guarded reading;
    /// callers already inside the scratch dir want the plain one. One parse,
    /// two policies.
    #[test]
    fn the_unguarded_reading_names_an_indexer_the_guarded_one_refuses() {
        let path = Path::new("/tmp/whatever/scip-python.999999-3.scip");
        assert_eq!(scratch_file_indexer(path), Some("scip-python"));
        assert_eq!(scratch_indexer_label(path), None);
    }

    /// The point of owning both halves in one place: a name built by the
    /// producer must read back through the parser. Before this, the format
    /// lived in four hand-rolled copies across `infigraph-cli` (the `format!`
    /// in `run_scip_indexers`, `adoptable_scip_output`, `scip_run_pid`) and
    /// nothing would have caught them drifting apart -- a divergence only
    /// shows up as a silently missing label, never as a failure.
    #[test]
    fn a_produced_scratch_name_reads_back_as_its_own_indexer() {
        let path = scip_scratch_dir(Path::new("/repo"))
            .join(scratch_file_name("scip-typescript", "999999-3"));
        assert_eq!(scratch_indexer_label(&path), Some("scip-typescript"));
    }

    /// `.partial` is the same name with a different extension (#180 ask 3), so
    /// the parser must read it too -- reclaim paths inspect both.
    #[test]
    fn a_partial_scratch_name_still_names_its_indexer() {
        let path = scip_scratch_dir(Path::new("/repo")).join("rust-analyzer.4242-7.partial");
        assert_eq!(scratch_indexer_label(&path), Some("rust-analyzer"));
    }

    /// The scratch directory is `<root>/.infigraph/scip-tmp` -- built by hand
    /// at four sites in `index.rs` before this.
    #[test]
    fn the_scratch_dir_hangs_off_the_projects_infigraph_dir() {
        assert_eq!(
            scip_scratch_dir(Path::new("/repo")),
            Path::new("/repo/.infigraph/scip-tmp")
        );
    }
}

#[cfg(test)]
mod scratch_label_tests {
    use super::scratch_indexer_label;
    use std::path::Path;

    /// `run_scip_indexers` names every scratch file
    /// `<binary>.<pid>-<nanos>.scip` (`infigraph-cli/src/index.rs`, #139), so
    /// the indexer behind an import is recoverable from the path alone. That
    /// is what lets the daemon's log name it (#186) without adding a field to
    /// the serde-serialized `WriteRequest::ScipImport`.
    #[test]
    fn names_the_indexer_that_produced_a_scratch_file() {
        assert_eq!(
            scratch_indexer_label(Path::new(
                "/repo/.infigraph/scip-tmp/scip-typescript.999999-3.scip"
            )),
            Some("scip-typescript"),
        );
    }

    /// A user's own `scip-import --index <path>` is not a scratch file, and a
    /// dot inside its stem must not be misread as an indexer name -- without
    /// the directory check, `my.index.scip` would be labelled `my`.
    #[test]
    fn declines_to_name_an_indexer_for_a_user_supplied_index() {
        assert_eq!(scratch_indexer_label(Path::new("/tmp/my.index.scip")), None);
    }
}

#[cfg(test)]
mod prefilter_tests {
    use super::make_ids_unique;

    fn row(id: &str) -> super::NewSymbolRow {
        (
            id.to_string(),
            "n".into(),
            "function".into(),
            "f.rs".into(),
            1,
            2,
            String::new(),
            String::new(),
        )
    }

    /// #153's real mechanism, reproduced live on sittir 2026-09-09: the COPY
    /// retry loop drops exactly ONE id per failure, because Kuzu names one
    /// bad value per error. A batch holding N ids that already exist
    /// therefore costs N full re-COPYs of the WHOLE batch, and each attempt
    /// commits durable data before its checkpoint fails -- thirteen such
    /// re-COPYs of a 66k-symbol batch took that graph to 42GB. The edge path
    /// has settled this in one pass since the sittir wedge
    /// (`prefilter_pairs_against_existing`); nodes must too.
    #[test]
    fn a_symbol_batch_is_prefiltered_against_ids_already_in_the_graph() {
        let existing: std::collections::HashSet<String> =
            ["a", "c"].iter().map(|s| s.to_string()).collect();
        let (kept, _, dropped) =
            make_ids_unique(vec![row("a"), row("b"), row("c"), row("d")], &existing);

        assert!(
            kept.iter().all(|(id, ..)| !existing.contains(id)),
            "every id already in the graph must be settled in ONE pass -- leaving even one \
             costs a full re-COPY of the entire batch"
        );
        let ids: Vec<&str> = kept.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids, vec!["a#2", "b", "c#2", "d"], "renamed, not dropped");
        assert_eq!(dropped, 0);
    }

    /// Nothing to drop must not disturb the batch.
    #[test]
    fn a_batch_with_no_collisions_is_untouched() {
        let existing = std::collections::HashSet::new();
        let (kept, renamed, dropped) = make_ids_unique(vec![row("x"), row("y")], &existing);
        assert_eq!((kept.len(), renamed.len(), dropped), (2, 0, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scip::types::{Document, Occurrence, Relationship, SymbolInformation};

    #[test]
    fn a_scip_property_is_a_variable_like_a_field() {
        assert_eq!(
            scip_kind_to_prism(&symbol_information::Kind::Property),
            SymbolKind::Variable
        );
        assert_eq!(
            scip_kind_to_prism(&symbol_information::Kind::Field),
            SymbolKind::Variable
        );
    }

    #[test]
    fn an_unchanged_scip_is_redundant_only_while_the_graph_keeps_that_generation() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path();
        record_scip_import(ig, "scip-rust", 42, 7);

        assert!(
            scip_import_is_redundant(ig, "scip-rust", 42, 7),
            "same bytes and the same enrichment still in the graph: skip"
        );
        assert!(
            !scip_import_is_redundant(ig, "scip-rust", 42, 0),
            "a rebuilt graph reads generation 0 -- the enrichment those bytes \
             produced is gone, so it must be re-imported, not skipped"
        );
        assert!(
            !scip_import_is_redundant(ig, "scip-rust", 42, 8),
            "the graph moved past the generation this hash was recorded \
             against; re-import rather than assume"
        );
    }

    #[test]
    fn a_scip_we_could_not_hash_is_imported_rather_than_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path();
        record_scip_import_with_digest(ig, "scip-rust", 42, 7, Some("inputs"));

        assert!(
            scip_import_should_skip(ig, "scip-rust", Some(42), 7, Some("inputs")),
            "a hash we computed, matching, with the generation intact: skip"
        );
        assert!(
            !scip_import_should_skip(ig, "scip-rust", None, 7, Some("inputs")),
            "an unreadable `.scip` must cost an import -- treating 'could not \
             read' as 'unchanged' would silently drop enrichment"
        );
    }

    #[test]
    fn a_different_scip_or_indexer_is_never_redundant() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path();
        record_scip_import(ig, "scip-rust", 42, 7);

        assert!(!scip_import_is_redundant(ig, "scip-rust", 43, 7));
        assert!(
            !scip_import_is_redundant(ig, "scip-python", 42, 7),
            "one indexer's ledger entry must never answer for another's"
        );
    }

    #[test]
    fn an_absent_or_unreadable_ledger_is_never_redundant() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path();
        assert!(
            !scip_import_is_redundant(ig, "scip-rust", 42, 7),
            "no ledger means nothing is known to be unchanged"
        );

        std::fs::write(ig.join("scip-imports.json"), "{ not json").unwrap();
        assert!(
            !scip_import_is_redundant(ig, "scip-rust", 42, 7),
            "a corrupt ledger must fall back to importing, not skipping"
        );
    }

    #[test]
    fn recording_one_indexer_leaves_the_others_intact() {
        let dir = tempfile::tempdir().unwrap();
        let ig = dir.path();
        record_scip_import(ig, "scip-rust", 1, 5);
        record_scip_import(ig, "scip-python", 2, 5);
        record_scip_import(ig, "scip-rust", 9, 6);

        assert!(scip_import_is_redundant(ig, "scip-python", 2, 5));
        assert!(scip_import_is_redundant(ig, "scip-rust", 9, 6));
        assert!(
            !scip_import_is_redundant(ig, "scip-rust", 1, 5),
            "the rust entry was replaced, not accumulated"
        );
    }

    #[test]
    fn the_streamed_output_hash_is_the_hash_of_the_whole_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.scip");
        // Several read buffers long, and not a multiple of one.
        let content: Vec<u8> = (0..300_001u32).map(|i| (i * 31 % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();
        assert_eq!(
            scip_output_hash(&path),
            Some(crate::embed::fnv1a64(&content))
        );
        let empty = dir.path().join("empty.scip");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(scip_output_hash(&empty), Some(crate::embed::fnv1a64(b"")));
    }

    #[test]
    fn scip_output_hash_reads_content_and_reports_an_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.scip");
        let b = dir.path().join("b.scip");
        std::fs::write(&a, b"same bytes").unwrap();
        std::fs::write(&b, b"same bytes").unwrap();
        assert_eq!(scip_output_hash(&a), scip_output_hash(&b));

        std::fs::write(&b, b"other bytes").unwrap();
        assert_ne!(scip_output_hash(&a), scip_output_hash(&b));

        assert_eq!(
            scip_output_hash(&dir.path().join("missing.scip")),
            None,
            "callers must be able to tell 'could not read' from a real hash"
        );
    }

    #[test]
    fn scip_sym_to_name_strips_trailing_suffix_markers() {
        // Real rust-analyzer output: suffix char is the literal last byte.
        assert_eq!(
            scip_sym_to_name("rust-analyzer cargo sittir-core 0.0.0 crate/"),
            "crate"
        );
        assert_eq!(
            scip_sym_to_name("rust-analyzer cargo sittir-core 0.0.0 K_IDENTIFIER."),
            "K_IDENTIFIER"
        );
        assert_eq!(
            scip_sym_to_name("rust-analyzer cargo sittir-core 0.0.0 is_allowed_node_key()."),
            "is_allowed_node_key"
        );
        assert_eq!(
            scip_sym_to_name("rust-analyzer cargo sittir-core 0.0.0 SomeTrait#method()."),
            "method"
        );
    }

    #[test]
    fn scip_sym_to_name_handles_chained_disambiguator_group() {
        // Real scip-typescript output that crashed sittir's SCIP import: a
        // method descriptor's empty `()` chained with a further non-empty
        // `(rule)` disambiguator. The old single-`if` parens handling
        // stripped only the last group, left a dangling `()` with nothing
        // extractable after it, and fell back to returning the entire raw,
        // unparsed symbol string as the "name" -- which then couldn't match
        // any real Symbol id, causing a dangling-edge COPY failure.
        assert_eq!(
            scip_sym_to_name(
                "scip-typescript npm @sittir/codegen 0.1.0 src/compiler/`collect-slots.ts`/findNestedSeparator().(rule)."
            ),
            "findNestedSeparator.rule"
        );
    }

    #[test]
    fn scip_sym_to_name_empty_disambiguator_group_still_strips_cleanly() {
        // A plain method call's empty `()` must still resolve to the bare
        // method name, unaffected by the loop that now also handles
        // non-empty chained groups.
        assert_eq!(
            scip_sym_to_name("rust-analyzer cargo sittir-core 0.0.0 is_allowed_node_key()."),
            "is_allowed_node_key"
        );
    }

    #[test]
    fn scip_sym_to_name_handles_backtick_quoted_descriptors() {
        // Real scip-typescript output: file-path descriptors are backtick-quoted.
        assert_eq!(
            scip_sym_to_name("scip-typescript npm test 1.0.0 `test.ts`/Animal#"),
            "Animal"
        );
        assert_eq!(
            scip_sym_to_name("scip-python python test-pkg 1.0.0 `test`/Animal#"),
            "Animal"
        );
    }

    #[test]
    fn scip_sym_to_name_drops_the_quotes_round_a_quoted_member() {
        // scip-typescript wraps a non-identifier property name in its quotes
        // (`'c-strings'`); the member is named as the source spells it.
        assert_eq!(
            scip_sym_to_name("scip-typescript npm t 1.0.0 `a.ts`/Flags#`'c-strings'`."),
            "c-strings"
        );
        assert_eq!(
            scip_sym_to_name("scip-typescript npm t 1.0.0 `a.ts`/Flags#`\"x\"`."),
            "x"
        );
    }

    #[test]
    fn scip_sym_to_name_keeps_a_dollar_in_an_identifier() {
        // scip-typescript writes `readonly $kind` as a bare `$kind.`; tree-sitter
        // names the member `$kind`, so the two must agree.
        assert_eq!(
            scip_sym_to_name("scip-typescript npm t 1.0.0 `a.ts`/As#$kind."),
            "$kind"
        );
    }

    #[test]
    fn scip_sym_to_name_handles_double_quoted_descriptors_with_disambiguator() {
        // Real scip-typescript output for a non-identifier term name (e.g. an
        // object property literally named `'`): the quoted name is followed
        // by a disambiguator digit, then the term suffix `.`.
        assert_eq!(
            scip_sym_to_name("scip-typescript npm @sittir/codegen 0.1.0 `link.ts`/\"'\"0."),
            "'0"
        );
    }

    #[test]
    fn scip_sym_to_name_disambiguator_keeps_repeated_quoted_names_distinct() {
        // Two different quoted-name symbols in the same scope that share a
        // disambiguator digit must not collapse onto the same extracted name
        // -- doing so caused a primary-key collision on sittir's graph.
        let a = scip_sym_to_name("scip-typescript npm test 1.0.0 \"'\"0.");
        let b = scip_sym_to_name("scip-typescript npm test 1.0.0 \",\"0.");
        assert_ne!(a, b);
        assert_eq!(a, "'0");
        assert_eq!(b, ",0");
    }

    /// How an occurrence's range is written: SCIP 0.10 made `typed_range` the
    /// preferred form and told new producers not to set `range`.
    #[derive(Clone, Copy)]
    enum RangeForm {
        /// Only the legacy `range` array.
        Legacy,
        /// Only `typed_range`.
        Typed,
        /// Both, the legacy one pointing at the wrong line: the typed one must win.
        TypedWithStaleLegacy,
    }

    /// An occurrence (symbol and roles left default) whose range is the
    /// single-line range `line`:`start`..`end` written in `form`.
    fn ranged(form: RangeForm, line: i32, start: i32, end: i32) -> Occurrence {
        use scip::types::{occurrence::Typed_range, SingleLineRange};
        let typed = || {
            Some(Typed_range::SingleLineRange(SingleLineRange {
                line,
                start_character: start,
                end_character: end,
                ..Default::default()
            }))
        };
        match form {
            RangeForm::Legacy => Occurrence {
                range: vec![line, start, end],
                ..Default::default()
            },
            RangeForm::Typed => Occurrence {
                typed_range: typed(),
                ..Default::default()
            },
            RangeForm::TypedWithStaleLegacy => Occurrence {
                range: vec![line + 100, start, end],
                typed_range: typed(),
                ..Default::default()
            },
        }
    }

    fn scip_symbol(name: &str, file: &str) -> String {
        format!("scip-test npm test 1.0.0 `{file}`/{name}#")
    }

    fn make_scip_index(file: &str, child: &str, parent: &str) -> Vec<u8> {
        let child_sym = scip_symbol(child, file);
        let parent_sym = scip_symbol(parent, file);

        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    range: vec![0, 0, 0, parent.len() as i32],
                    symbol: parent_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                Occurrence {
                    range: vec![5, 0, 5, child.len() as i32],
                    symbol: child_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: parent_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: child_sym.clone(),
                    relationships: vec![Relationship {
                        symbol: parent_sym.clone(),
                        is_implementation: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        index
            .write_to_bytes()
            .expect("serialize synthetic SCIP index")
    }

    struct TestEnv {
        _dir: tempfile::TempDir,
        store: GraphStore,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
            Self { _dir: dir, store }
        }

        /// Registers `file` as a file the AST index knows about. SCIP
        /// enrichment only ever runs after AST indexing, so every real
        /// document arrives with its File node already present (#114) --
        /// each import test mirrors that precondition explicitly.
        fn add_file(&self, file: &str) {
            let conn = self.store.connection().unwrap();
            conn.query(&format!(
                "CREATE (:File {{vkey: 'v0:{file}', id: '{file}', name: '{file}', path: '{file}', \
                 language: 'typescript', symbol_count: 0}})"
            ))
            .unwrap();
        }
    }

    /// Regression test for #114: a SCIP indexer runs over the whole
    /// checkout and never reads `.gitignore`/`.infigraphignore`, so its
    /// index carries documents for paths the AST index deliberately skipped
    /// (`dist/`, a gitignored `scratchpad/` of nested worktrees) -- or for
    /// files deleted after the indexer ran. Creating symbols for those used
    /// to leave rows whose `file` names no File node: no DEFINES edge,
    /// invisible to file-scoped queries, never reached by the file/prefix
    /// removal paths (they find files via File nodes), recreated by every
    /// daemon enrichment after each `index --full`, and a permanent
    /// `infigraph verify` FAIL. Such documents must be skipped whole.
    #[test]
    fn documents_for_files_the_graph_does_not_know_are_skipped_not_orphaned() {
        let env = TestEnv::new();
        env.add_file("src/app.ts");

        let known_doc = two_same_named_defs_doc(
            "src/app.ts",
            "scip-test npm test 1.0.0 `src/app.ts`/A#foo().",
            "scip-test npm test 1.0.0 `src/app.ts`/B#foo().",
        );
        let ignored_doc = two_same_named_defs_doc(
            "dist/app.d.ts",
            "scip-test npm test 1.0.0 `dist/app.d.ts`/A#foo().",
            "scip-test npm test 1.0.0 `dist/app.d.ts`/B#foo().",
        );
        let index = Index {
            documents: vec![ignored_doc, known_doc],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.files_processed, 1, "only the known file is imported");
        assert_eq!(
            stats.files_skipped, 1,
            "the unknown file is counted, not imported"
        );
        assert_eq!(
            stats.symbols_added, 2,
            "both symbols of the known file are added"
        );
        assert_eq!(
            stats.touched_files,
            vec!["src/app.ts".to_string()],
            "downstream consumers must not be told about a file the graph never imported"
        );

        let conn = env.store.connection().unwrap();
        let rows = conn
            .query("MATCH (s:Symbol) RETURN DISTINCT s.file ORDER BY s.file")
            .unwrap();
        let files: Vec<String> = rows
            .into_iter()
            .map(|row| row[0].to_string().trim_matches('"').to_string())
            .collect();
        assert_eq!(
            files,
            vec!["src/app.ts".to_string()],
            "no Symbol row may name a file that has no File node"
        );
    }

    #[test]
    fn is_implementation_relationship_creates_inherits_edge() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let bytes = make_scip_index("test.ts", "Dog", "Animal");

        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.relations_added, 1);

        let pairs = edge_pairs(&env, "INHERITS", "name");
        assert_eq!(pairs, vec![("Dog".to_string(), "Animal".to_string())]);
    }

    #[test]
    fn non_implementation_relationship_does_not_create_inherits_edge() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let file = "test.ts";
        let child_sym = scip_symbol("Dog", file);
        let parent_sym = scip_symbol("Animal", file);

        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    range: vec![0, 0, 0, 6],
                    symbol: parent_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                Occurrence {
                    range: vec![5, 0, 5, 3],
                    symbol: child_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: parent_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: child_sym.clone(),
                    // is_reference only, NOT is_implementation -- must not become INHERITS.
                    relationships: vec![Relationship {
                        symbol: parent_sym.clone(),
                        is_reference: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.relations_added, 0);

        let conn = env.store.connection().unwrap();
        let rows = conn
            .query("MATCH (a:Symbol)-[:INHERITS]->(b:Symbol) RETURN a.name, b.name")
            .unwrap();
        assert!(rows.into_iter().next().is_none());
    }

    /// An index holding one definition of `widen` in `test.ts`, on 0-based
    /// line 9 (inside a tree-sitter span starting at line 10), documented as
    /// `documentation`.
    fn widen_index(documentation: &str) -> Vec<u8> {
        let sym = scip_symbol("widen", "test.ts");
        let doc = Document {
            relative_path: "test.ts".to_string(),
            occurrences: vec![Occurrence {
                range: vec![9, 9, 9, 14],
                symbol: sym.clone(),
                symbol_roles: SymbolRole::Definition as i32,
                ..Default::default()
            }],
            symbols: vec![SymbolInformation {
                symbol: sym,
                documentation: vec![documentation.to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        Index {
            documents: vec![doc],
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    }

    /// #178: a re-import of an unchanged index rewrote every enriched symbol
    /// each round. It must skip one whose docstring and scip_id already match
    /// -- including a docstring with the quotes and newlines lbug's value
    /// formatting could otherwise make look different.
    #[test]
    fn reimporting_an_unchanged_index_rewrites_no_enrichment() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        env.store
            .connection()
            .unwrap()
            .query(
                "CREATE (:Symbol {vkey: 'v0:test.ts::widen', id: 'test.ts::widen', name: 'widen', kind: 'function', \
                 file: 'test.ts', start_line: 10, end_line: 50, signature_hash: '', \
                 language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, widen_index("Widens a \"quoted\"\nvalue.")).unwrap();

        let first =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(first.symbols_enriched, 1);
        let second =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            second.symbols_enriched, 0,
            "nothing changed, so nothing is rewritten"
        );

        std::fs::write(&index_path, widen_index("Widens a value, differently.")).unwrap();
        let third =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            third.symbols_enriched, 1,
            "a changed docstring is still written"
        );
    }

    #[test]
    fn enrichment_does_not_overwrite_existing_symbol_span() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();

        // Simulate tree-sitter's correct full-body extraction: a function
        // spanning lines 10-50.
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::widen', id: 'test.ts::widen', name: 'widen', kind: 'function', \
             file: 'test.ts', start_line: 10, end_line: 50, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', docstring: '', \
             complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();

        // SCIP's definition occurrence for the same symbol only spans the
        // identifier token itself (a single line) -- never the full body.
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, widen_index("Widens a value.")).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.symbols_enriched, 1, "enrichment path must have run");

        let rows = conn
            .query(
                "MATCH (s:Symbol {id: 'test.ts::widen'}) RETURN s.start_line, s.end_line, s.docstring",
            )
            .unwrap();
        let row = rows.into_iter().next().expect("symbol must still exist");
        let start: i64 = row[0].to_string().parse().unwrap();
        let end: i64 = row[1].to_string().parse().unwrap();
        let docstring = row[2].to_string().trim_matches('"').to_string();

        assert_eq!(
            start, 10,
            "SCIP enrichment must not overwrite the existing full-body start_line with the narrow definition-occurrence range"
        );
        assert_eq!(
            end, 50,
            "SCIP enrichment must not overwrite the existing full-body end_line with the narrow definition-occurrence range"
        );
        assert_eq!(
            docstring, "Widens a value.",
            "docstring enrichment should still apply"
        );
    }

    #[test]
    fn scip_parameter_descriptor_does_not_become_a_new_symbol() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let file = "test.ts";
        // Real scip-typescript shape, verified against real output: a
        // parameter's moniker is exactly its enclosing method's own moniker
        // (always ending in `.`) with `(paramName)` appended.
        let method_sym = "scip-test npm test 1.0.0 `test.ts`/mintFn().".to_string();
        let param_sym = "scip-test npm test 1.0.0 `test.ts`/mintFn().(rulesBag)".to_string();

        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    range: vec![0, 16, 22],
                    symbol: method_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                Occurrence {
                    range: vec![0, 23, 31],
                    symbol: param_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: method_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: param_sym.clone(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            stats.symbols_added, 1,
            "only the method itself should become a new symbol -- the parameter must be suppressed"
        );

        let conn = env.store.connection().unwrap();
        let rows = conn.query("MATCH (s:Symbol) RETURN s.name").unwrap();
        let names: Vec<String> = rows
            .into_iter()
            .map(|row| row[0].to_string().trim_matches('"').to_string())
            .collect();
        assert_eq!(
            names,
            vec!["mintFn".to_string()],
            "no node should exist for the parameter descriptor, and its name must not \
             leak through as a raw unparsed moniker on any node"
        );
    }

    /// Regression: two SCIP imports running at the same time must not copy
    /// each other's rows.
    ///
    /// The bulk symbol path writes a Parquet file and then `COPY FROM`s it,
    /// so the file is live between those two steps. Both staging paths here
    /// were fixed, machine-wide filenames, which made that window shared:
    /// one import overwrote the file another was about to read, and the
    /// second import's graph silently gained the first's symbols. CI found
    /// it as one test observing a sibling test's nodes, but `cargo test`'s
    /// threads are not the only concurrent writers -- the daemon's
    /// staleness-triggered enrichment runs alongside a user's `scip-enrich`
    /// (the same collision #139 fixed for the INHERITS file, and only that
    /// file).
    ///
    /// Each thread imports into its own store with its own symbol names, so
    /// any row from another thread is unambiguous contamination rather than
    /// a timing artefact. The symbol count is well past the COPY threshold
    /// to keep the write window wide enough to overlap.
    #[test]
    fn concurrent_imports_do_not_copy_each_others_symbols() {
        const THREADS: usize = 4;
        const SYMS: usize = 200;

        let envs: Vec<TestEnv> = (0..THREADS).map(|_| TestEnv::new()).collect();
        std::thread::scope(|scope| {
            for (t, env) in envs.iter().enumerate() {
                scope.spawn(move || {
                    env.add_file("test.ts");
                    let mut occurrences = Vec::with_capacity(SYMS);
                    let mut symbols = Vec::with_capacity(SYMS);
                    for i in 0..SYMS {
                        let sym = format!("scip-test npm test 1.0.0 `test.ts`/t{t}s{i}().");
                        occurrences.push(Occurrence {
                            range: vec![i as i32, 0, 4],
                            symbol: sym.clone(),
                            symbol_roles: SymbolRole::Definition as i32,
                            ..Default::default()
                        });
                        symbols.push(SymbolInformation {
                            symbol: sym,
                            ..Default::default()
                        });
                    }
                    let index = Index {
                        documents: vec![Document {
                            relative_path: "test.ts".to_string(),
                            occurrences,
                            symbols,
                            ..Default::default()
                        }],
                        ..Default::default()
                    };
                    let path = env._dir.path().join("index.scip");
                    std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();
                    import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
                });
            }
        });

        for (t, env) in envs.iter().enumerate() {
            let conn = env.store.connection().unwrap();
            let rows = conn.query("MATCH (s:Symbol) RETURN s.name").unwrap();
            let names: Vec<String> = rows
                .into_iter()
                .map(|row| row[0].to_string().trim_matches('"').to_string())
                .collect();
            let mine = format!("t{t}s");
            let foreign: Vec<&String> = names.iter().filter(|n| !n.starts_with(&mine)).collect();
            assert!(
                foreign.is_empty(),
                "import {t} copied another import's staging file: {foreign:?}"
            );
            assert_eq!(
                names.len(),
                SYMS,
                "import {t} should hold exactly its own symbols"
            );
        }
    }

    #[test]
    fn calls_edge_still_attributes_to_enclosing_method_when_a_parameter_is_suppressed() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();

        // Seed two pre-existing tree-sitter symbols with real full-body
        // spans, the normal case: SCIP enriches an already-known function,
        // it doesn't need to add it.
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::mintFn', id: 'test.ts::mintFn', name: 'mintFn', kind: 'function', \
             file: 'test.ts', start_line: 1, end_line: 10, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', docstring: '', \
             complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::helper', id: 'test.ts::helper', name: 'helper', kind: 'function', \
             file: 'test.ts', start_line: 20, end_line: 25, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', docstring: '', \
             complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();

        let file = "test.ts";
        let method_sym = "scip-test npm test 1.0.0 `test.ts`/mintFn().".to_string();
        let param_sym = "scip-test npm test 1.0.0 `test.ts`/mintFn().(rulesBag)".to_string();
        let helper_sym = "scip-test npm test 1.0.0 `test.ts`/helper().".to_string();

        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                // mintFn's own definition occurrence (identifier token only,
                // line 0 == 1-based line 1, matching the seeded start_line).
                Occurrence {
                    range: vec![0, 16, 22],
                    symbol: method_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                // Its parameter -- must be suppressed, not create a node
                // that could steal container_id for the reference below.
                Occurrence {
                    range: vec![0, 23, 31],
                    symbol: param_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                // helper's own definition occurrence (1-based line 20).
                Occurrence {
                    range: vec![19, 9, 15],
                    symbol: helper_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                // A reference to helper() from inside mintFn's body (line 4,
                // 0-based -> 1-based line 5, within mintFn's seeded [1,10]
                // span and nowhere near the suppressed parameter's own
                // narrow single-line range).
                Occurrence {
                    range: vec![4, 2, 8],
                    symbol: helper_sym.clone(),
                    symbol_roles: 0, // reference, not definition
                    ..Default::default()
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: method_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: param_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: helper_sym.clone(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            stats.symbols_added, 0,
            "both mintFn and helper already exist -- only enrichment, and the \
             parameter must be suppressed, not added"
        );

        let rows = conn
            .query("MATCH (a:Symbol)-[:CALLS]->(b:Symbol) RETURN a.name, b.name")
            .unwrap();
        let pairs: Vec<(String, String)> = rows
            .into_iter()
            .map(|row| {
                (
                    row[0].to_string().trim_matches('"').to_string(),
                    row[1].to_string().trim_matches('"').to_string(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![("mintFn".to_string(), "helper".to_string())],
            "the CALLS edge must attribute to the real enclosing method, not be \
             dropped or misattributed to a suppressed parameter pseudo-symbol"
        );
    }

    /// Regression test for Phase 2's Part B: the old `.first()`-off-
    /// file_name_to_ids resolution picked an arbitrary same-named symbol as
    /// a CALLS edge's target whenever more than one existed in a file --
    /// here, two distinct types (A, B) each with their own `foo` method
    /// (same extracted name, different SCIP monikers, different spans).
    /// A real call to specifically `B::foo` must resolve there, not fall
    /// back to `A::foo` just because it happened to be inserted first.
    /// A caller whose one reference resolves to `B::foo`, beside a same-named
    /// `A::foo` -- the tree-sitter symbols in the graph plus the `.scip` for them.
    fn caller_of_b_foo_fixture() -> (TestEnv, std::path::PathBuf) {
        caller_of_b_foo_fixture_in(RangeForm::Legacy)
    }

    /// [`caller_of_b_foo_fixture`] with every occurrence's range written in `form`.
    fn caller_of_b_foo_fixture_in(form: RangeForm) -> (TestEnv, std::path::PathBuf) {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();

        // Two pre-existing tree-sitter symbols with the SAME name but
        // different parents/ids and non-overlapping spans -- exactly what
        // Phase 2 Part A's ordinal disambiguation (or simply two distinct
        // types) produces today.
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::A::foo', id: 'test.ts::A::foo', name: 'foo', kind: 'method', \
             file: 'test.ts', start_line: 1, end_line: 5, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: 'test.ts::A', \
             docstring: '', complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::B::foo', id: 'test.ts::B::foo', name: 'foo', kind: 'method', \
             file: 'test.ts', start_line: 10, end_line: 15, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: 'test.ts::B', \
             docstring: '', complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::caller', id: 'test.ts::caller', name: 'caller', kind: 'function', \
             file: 'test.ts', start_line: 20, end_line: 25, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', docstring: '', \
             complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();

        let file = "test.ts";
        // A#foo and B#foo both extract to name "foo" via scip_sym_to_name
        // (the `A#`/`B#` type-qualifier prefix is stripped) -- a realistic
        // compiler-emitted collision, not a contrived string.
        let a_foo_sym = "scip-test npm test 1.0.0 `test.ts`/A#foo().".to_string();
        let b_foo_sym = "scip-test npm test 1.0.0 `test.ts`/B#foo().".to_string();
        let caller_sym = "scip-test npm test 1.0.0 `test.ts`/caller().".to_string();

        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    // 1-based line 2, within A::foo's [1,5]
                    symbol: a_foo_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(form, 1, 4, 7)
                },
                Occurrence {
                    // 1-based line 11, within B::foo's [10,15]
                    symbol: b_foo_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(form, 10, 4, 7)
                },
                Occurrence {
                    // 1-based line 21, within caller's [20,25]
                    symbol: caller_sym.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(form, 20, 9, 15)
                },
                // A call to B::foo specifically, from inside caller's body.
                Occurrence {
                    symbol: b_foo_sym.clone(),
                    symbol_roles: 0, // reference, not definition
                    ..ranged(form, 21, 2, 5)
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: a_foo_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: b_foo_sym.clone(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: caller_sym.clone(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();
        drop(conn); // it borrows `env.store`, which moves out below
        (env, index_path)
    }

    /// A reference that no symbol of its file contains starts no edge, and is
    /// counted: `hello()` is called on line 3, outside `hello` (line 1), and the
    /// file has no file-level definition to contain it.
    #[test]
    fn a_reference_no_symbol_contains_is_counted_and_starts_no_edge() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        {
            let conn = env.store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:test.ts::hello', id: 'test.ts::hello', name: 'hello', kind: 'function', \
                 file: 'test.ts', start_line: 1, end_line: 1, signature_hash: '', \
                 language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        let hello = "scip-test npm test 1.0.0 `test.ts`/hello().".to_string();
        let doc = Document {
            relative_path: "test.ts".to_string(),
            occurrences: vec![
                Occurrence {
                    symbol: hello.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 0, 9, 14)
                },
                // 0-based line 2: the top-level call, outside `hello`'s line 1.
                Occurrence {
                    symbol: hello.clone(),
                    symbol_roles: 0,
                    ..ranged(RangeForm::Legacy, 2, 0, 5)
                },
            ],
            symbols: vec![SymbolInformation {
                symbol: hello,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.references_without_container, 1, "{stats:?}");
        assert_eq!(stats.references_added, 0, "{stats:?}");
        assert!(
            edge_pairs(&env, "CALLS", "id").is_empty(),
            "a reference with no container wrote an edge"
        );
        let line = stats.to_string();
        assert!(
            line.contains("1 references with no enclosing symbol left out"),
            "the stats line does not show the count: {line}"
        );
    }

    const LIB_ROOT: &str = "rust-analyzer cargo shape 0.1.0 lib/";
    const LIB_FN: &str = "rust-analyzer cargo shape 0.1.0 lib/lib().";
    const BIN_ROOT: &str = "rust-analyzer cargo probebin 0.1.0 bin/probebin/";
    const BIN_MAIN: &str = "rust-analyzer cargo probebin 0.1.0 bin/probebin/main().";

    /// What a rust-analyzer-shaped index does to a file that already has a
    /// tree-sitter row for `name`: a file-level definition `root` at 0:0, and the
    /// definition `function` at `fn_at` (0-based line and column), where the row
    /// starts at 1-based line `fn_line`. Returns the file's rows as
    /// `(id, kind, scip_id)`, ordered by id.
    fn file_rows_after_import(
        file: &str,
        name: &str,
        root: &str,
        function: &str,
        fn_at: (i32, i32),
        fn_line: i64,
    ) -> Vec<(String, String, String)> {
        let env = TestEnv::new();
        env.add_file(file);
        {
            let conn = env.store.connection().unwrap();
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{file}::{name}', id: '{file}::{name}', name: '{name}', kind: 'Function', \
                 file: '{file}', start_line: {fn_line}, end_line: {end}, signature_hash: 'h', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 1, parameters: '', return_type: ''}})",
                end = fn_line + 2
            ))
            .unwrap();
        }
        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    symbol: root.to_string(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 0, 0, 0)
                },
                Occurrence {
                    symbol: function.to_string(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(
                        RangeForm::Legacy,
                        fn_at.0,
                        fn_at.1,
                        fn_at.1 + name.len() as i32,
                    )
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: root.to_string(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: function.to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let conn = env.store.connection().unwrap();
        conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.file = '{file}' RETURN s.id, s.kind, s.scip_id ORDER BY s.id"
        ))
        .unwrap()
        .map(|row| (row[0].to_string(), row[1].to_string(), row[2].to_string()))
        .collect()
    }

    /// The crate root has a row of its own, `#2` because the function already
    /// holds the bare id, and the function keeps its id and kind and takes its
    /// own moniker.
    fn assert_crate_root_has_its_own_row(rows: &[(String, String, String)]) {
        let expected = vec![
            (
                "src/lib.rs::lib".to_string(),
                "Function".to_string(),
                LIB_FN.to_string(),
            ),
            (
                "src/lib.rs::lib#2".to_string(),
                "Module".to_string(),
                LIB_ROOT.to_string(),
            ),
        ];
        assert_eq!(rows, expected);
    }

    /// The function is on the crate root's line, so the containment rank used to
    /// match them.
    #[test]
    fn a_crate_root_does_not_take_a_function_of_its_name_on_its_own_line() {
        let rows = file_rows_after_import("src/lib.rs", "lib", LIB_ROOT, LIB_FN, (0, 7), 1);
        assert_crate_root_has_its_own_row(&rows);
    }

    /// The function starts further down the file, so only the lone-candidate
    /// fallback used to reach it.
    #[test]
    fn a_crate_root_does_not_take_a_function_of_its_name_further_down() {
        let rows = file_rows_after_import("src/lib.rs", "lib", LIB_ROOT, LIB_FN, (2, 7), 3);
        assert_crate_root_has_its_own_row(&rows);
    }

    /// rust-analyzer names a binary's root for the package (`bin/probebin/`), not
    /// for `main`, so `fn main` is never a candidate of the crate root's name.
    /// This holds under either rule: the test documents it.
    #[test]
    fn a_binary_crate_root_is_named_for_its_package_and_main_keeps_its_row() {
        let rows = file_rows_after_import("src/main.rs", "main", BIN_ROOT, BIN_MAIN, (0, 3), 1);
        let expected = vec![
            (
                "src/main.rs::main".to_string(),
                "Function".to_string(),
                BIN_MAIN.to_string(),
            ),
            (
                "src/main.rs::probebin".to_string(),
                "Module".to_string(),
                BIN_ROOT.to_string(),
            ),
        ];
        assert_eq!(rows, expected);
    }

    /// scip-typescript's `a.ts/` is the file's container: a top-level reference
    /// is an edge from it, and the row stays a Module.
    #[test]
    fn a_typescript_file_level_definition_contains_its_top_level_references() {
        let env = TestEnv::new();
        env.add_file("a.ts");
        {
            let conn = env.store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:a.ts::hello', id: 'a.ts::hello', name: 'hello', kind: 'Function', \
                 file: 'a.ts', start_line: 3, end_line: 5, signature_hash: 'h', \
                 language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                 complexity: 1, parameters: '', return_type: ''})",
            )
            .unwrap();
        }
        let file = "scip-test npm test 1.0.0 `a.ts`/".to_string();
        let hello = "scip-test npm test 1.0.0 `a.ts`/hello().".to_string();
        let doc = Document {
            relative_path: "a.ts".to_string(),
            occurrences: vec![
                Occurrence {
                    symbol: file.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    // The file, as scip-typescript gives it: its enclosing range
                    // is the whole file, and that is what holds the references.
                    enclosing_range: vec![0, 0, 9, 0],
                    ..ranged(RangeForm::Legacy, 0, 0, 0)
                },
                Occurrence {
                    symbol: hello.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 2, 9, 14)
                },
                // Line 6 (1-based 7) is outside `hello`: top level of the file.
                Occurrence {
                    symbol: hello.clone(),
                    symbol_roles: 0,
                    ..ranged(RangeForm::Legacy, 6, 0, 5)
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: file,
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: hello,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let conn = env.store.connection().unwrap();
        let kinds: Vec<(String, String)> = conn
            .query("MATCH (s:Symbol) WHERE s.file = 'a.ts' RETURN s.id, s.kind ORDER BY s.id")
            .unwrap()
            .map(|row| (row[0].to_string(), row[1].to_string()))
            .collect();
        assert!(
            kinds.contains(&("a.ts::a.ts".to_string(), "Module".to_string())),
            "the file-level row is not a Module: {kinds:?}"
        );
        assert!(
            edge_pairs(&env, "CALLS", "id")
                .contains(&("a.ts::a.ts".to_string(), "a.ts::hello".to_string())),
            "the top-level reference lost its container"
        );
    }

    /// `table` edges between symbols, as `(source, target)` values of `prop`.
    fn edge_pairs(env: &TestEnv, table: &str, prop: &str) -> Vec<(String, String)> {
        let conn = env.store.connection().unwrap();
        conn.query(&format!(
            "MATCH (a:Symbol)-[:{table}]->(b:Symbol) RETURN a.{prop}, b.{prop}"
        ))
        .unwrap()
        .map(|row| {
            (
                raw_string(&row[0]).to_string(),
                raw_string(&row[1]).to_string(),
            )
        })
        .collect()
    }

    #[test]
    fn calls_edge_resolves_to_the_specific_same_named_target_not_first_in_file() {
        let (env, index_path) = caller_of_b_foo_fixture();

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();

        let pairs = edge_pairs(&env, "CALLS", "id");
        assert_eq!(
            pairs,
            vec![("test.ts::caller".to_string(), "test.ts::B::foo".to_string())],
            "the CALLS edge must resolve to the specific B::foo the reference \
             actually pointed at, not arbitrarily pick A::foo"
        );
    }

    /// A reference written only as `typed_range` must still be attributed to
    /// the method that encloses its line. Read as the (empty) legacy range it
    /// lands on line 1, inside `A::foo`, and the CALLS edge starts there.
    #[test]
    fn a_typed_range_only_occurrence_resolves_to_the_enclosing_symbol() {
        let (env, index_path) = caller_of_b_foo_fixture_in(RangeForm::Typed);

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();

        assert_eq!(
            edge_pairs(&env, "CALLS", "id"),
            vec![("test.ts::caller".to_string(), "test.ts::B::foo".to_string())]
        );
    }

    /// When both are present the typed range wins (SCIP's rule); the stale
    /// legacy one would put the reference 100 lines away from its caller.
    #[test]
    fn the_typed_range_wins_over_a_legacy_range() {
        let (env, index_path) = caller_of_b_foo_fixture_in(RangeForm::TypedWithStaleLegacy);

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();

        assert_eq!(
            edge_pairs(&env, "CALLS", "id"),
            vec![("test.ts::caller".to_string(), "test.ts::B::foo".to_string())]
        );
    }

    /// New symbols take their line span from the definition occurrence,
    /// single- or multi-line, in the typed form.
    #[test]
    fn typed_definition_ranges_give_new_symbols_their_lines() {
        use scip::types::{occurrence::Typed_range, MultiLineRange};
        let env = TestEnv::new();
        env.add_file("t.ts");
        let one = scip_symbol("one", "t.ts");
        let many = scip_symbol("many", "t.ts");
        let index = Index {
            documents: vec![Document {
                relative_path: "t.ts".to_string(),
                occurrences: vec![
                    Occurrence {
                        symbol: one.clone(),
                        symbol_roles: SymbolRole::Definition as i32,
                        ..ranged(RangeForm::Typed, 6, 0, 3)
                    },
                    Occurrence {
                        symbol: many.clone(),
                        symbol_roles: SymbolRole::Definition as i32,
                        typed_range: Some(Typed_range::MultiLineRange(MultiLineRange {
                            start_line: 9,
                            start_character: 0,
                            end_line: 14,
                            end_character: 1,
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ],
                symbols: vec![
                    SymbolInformation {
                        symbol: one,
                        ..Default::default()
                    },
                    SymbolInformation {
                        symbol: many,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let path = env._dir.path().join("index.scip");
        std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();

        import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();

        let conn = env.store.connection().unwrap();
        let mut lines: Vec<(String, String, String)> = conn
            .query("MATCH (s:Symbol) RETURN s.name, s.start_line, s.end_line")
            .unwrap()
            .map(|r| {
                (
                    raw_string(&r[0]).to_string(),
                    r[1].to_string(),
                    r[2].to_string(),
                )
            })
            .collect();
        lines.sort();
        assert_eq!(
            lines,
            vec![
                ("many".to_string(), "10".to_string(), "15".to_string()),
                ("one".to_string(), "7".to_string(), "7".to_string()),
            ]
        );
    }

    /// #176: CALLS is a keyless rel table, so an import that did not filter
    /// against the graph appended a copy of every edge on each enrichment
    /// round -- including the tree-sitter edge SCIP merely confirms.
    #[test]
    fn reimporting_an_index_does_not_duplicate_calls_edges() {
        let (env, index_path) = caller_of_b_foo_fixture();
        let expected = vec![("test.ts::caller".to_string(), "test.ts::B::foo".to_string())];

        let first =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(first.references_added, 1);
        let second =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(edge_pairs(&env, "CALLS", "id"), expected);
        assert_eq!(
            second.references_added, 0,
            "the edge is already in the graph"
        );
    }

    /// Two symbols with spans of the same length (a class and its constructor, or any two
    /// one-line members that share a line: a span is lines only, so they tie) both contain a
    /// reference. The graph preload has no ORDER BY, so which one the reference belonged to
    /// followed the row order. The winner is now fixed by `sort_for_containment`: real code
    /// before a variable, a named symbol before a numeric one, then start line, then id.
    /// Builds the graph with the two symbols created in the given order, imports one
    /// reference inside both, and returns the CALLS edges.
    fn twin_callers_graph(
        first: (&str, &str),
        second: (&str, &str),
    ) -> std::collections::BTreeSet<(String, String)> {
        let env = TestEnv::new();
        env.add_file("test.ts");
        {
            let conn = env.store.connection().unwrap();
            let create = |id: &str, kind: &str, start: u32, end: u32| {
                conn.query(&format!(
                    "CREATE (:Symbol {{vkey: 'v0:test.ts::{id}', id: 'test.ts::{id}', name: '{id}', kind: '{kind}', \
                     file: 'test.ts', start_line: {start}, end_line: {end}, signature_hash: '', \
                     language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                     complexity: 0, parameters: '', return_type: ''}})"
                ))
                .unwrap();
            };
            create("target", "function", 1, 5);
            create(first.0, first.1, 20, 25);
            create(second.0, second.1, 20, 25);
        }
        let target = "scip-test npm test 1.0.0 `test.ts`/target().".to_string();
        let doc = Document {
            relative_path: "test.ts".to_string(),
            occurrences: vec![
                Occurrence {
                    symbol: target.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 1, 9, 15)
                },
                Occurrence {
                    symbol: target.clone(),
                    symbol_roles: 0,
                    ..ranged(RangeForm::Legacy, 21, 2, 8)
                },
            ],
            symbols: vec![SymbolInformation {
                symbol: target,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let path = env._dir.path().join("index.scip");
        std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();
        import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        edge_pairs(&env, "CALLS", "id").into_iter().collect()
    }

    #[test]
    fn a_reference_inside_two_symbols_of_one_span_belongs_to_the_same_one_whatever_the_row_order() {
        let ab = twin_callers_graph(("caller_a", "function"), ("caller_b", "function"));
        let ba = twin_callers_graph(("caller_b", "function"), ("caller_a", "function"));
        assert_eq!(ab, ba, "the container followed the preload's row order");
        assert_eq!(ab.len(), 1, "{ab:?}");
    }

    /// The ids are chosen so a bare id tie-break would pick the wrong one ("a_var" < "z_fn").
    #[test]
    fn a_function_beats_a_variable_on_one_span_whatever_the_row_order() {
        let want: std::collections::BTreeSet<(String, String)> =
            [("test.ts::z_fn".to_string(), "test.ts::target".to_string())].into();
        assert_eq!(
            twin_callers_graph(("a_var", "variable"), ("z_fn", "function")),
            want
        );
        assert_eq!(
            twin_callers_graph(("z_fn", "function"), ("a_var", "variable")),
            want
        );
    }

    /// A class whose span is exactly its member's must not take the member's reference: "A"
    /// sorts before "A::m" as a string, so a bare id tie would credit the owner.
    #[test]
    fn a_member_beats_the_owner_that_shares_its_span_whatever_the_row_order() {
        let want: std::collections::BTreeSet<(String, String)> =
            [("test.ts::A::m".to_string(), "test.ts::target".to_string())].into();
        assert_eq!(twin_callers_graph(("A", "class"), ("A::m", "method")), want);
        assert_eq!(twin_callers_graph(("A::m", "method"), ("A", "class")), want);
    }

    /// "136" sorts before "named" as a string; the named variable must still win.
    #[test]
    fn a_named_variable_beats_a_numeric_one_on_one_span_whatever_the_row_order() {
        let want: std::collections::BTreeSet<(String, String)> =
            [("test.ts::named".to_string(), "test.ts::target".to_string())].into();
        assert_eq!(
            twin_callers_graph(("136#1", "variable"), ("named", "variable")),
            want
        );
        assert_eq!(
            twin_callers_graph(("named", "variable"), ("136#1", "variable")),
            want
        );
    }

    /// A merged declaration (an interface or class and a namespace of one name) has two
    /// monikers, `Name#` and `Name/`, and one graph row. Each moniker used to be compared on
    /// its own with the row's value from BEFORE the import, so with the row holding one of
    /// them only the OTHER was pushed, and every replay wrote the opposite moniker: 954 rows
    /// on one real graph flipped `Name/` and `Name#` on every import, forever.
    #[test]
    fn a_merged_declaration_keeps_one_scip_id_across_replays() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        {
            let conn = env.store.connection().unwrap();
            conn.query(
                "CREATE (:Symbol {vkey: 'v0:test.ts::Name', id: 'test.ts::Name', name: 'Name', kind: 'class', \
                 file: 'test.ts', start_line: 1, end_line: 10, signature_hash: '', \
                 language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: '', scip_id: ''})",
            )
            .unwrap();
        }
        let as_type = "scip-test npm test 1.0.0 `test.ts`/Name#".to_string();
        let as_namespace = "scip-test npm test 1.0.0 `test.ts`/Name/".to_string();
        let doc = Document {
            relative_path: "test.ts".to_string(),
            occurrences: vec![
                Occurrence {
                    symbol: as_type.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 1, 6, 10)
                },
                Occurrence {
                    symbol: as_namespace.clone(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..ranged(RangeForm::Legacy, 6, 10, 14)
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: as_type,
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: as_namespace.clone(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let path = env._dir.path().join("index.scip");
        std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();
        let scip_id = |env: &TestEnv| -> String {
            let conn = env.store.connection().unwrap();
            let mut r = conn
                .query("MATCH (s:Symbol {id: 'test.ts::Name'}) RETURN s.scip_id")
                .unwrap();
            raw_string(&r.next().unwrap()[0]).to_string()
        };

        let first = import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let after_first = scip_id(&env);
        assert_eq!(
            first.symbols_enriched, 1,
            "one row, enriched once: {first:?}"
        );
        for replay in 1..=3 {
            let stats =
                import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
            assert_eq!(
                scip_id(&env),
                after_first,
                "replay {replay} changed the scip_id"
            );
            assert_eq!(stats.symbols_enriched, 0, "replay {replay} rewrote the row");
        }
        // what a fresh import has always stored: the last moniker the pass gave the row
        assert_eq!(after_first, as_namespace);
    }

    /// Two same-named symbols of one span rank equally for a definition that names neither
    /// by moniker; the one `scip_id` landed on followed the preload's row order.
    fn enriched_of_twin_defs(first: &str, second: &str) -> Vec<String> {
        let env = TestEnv::new();
        env.add_file("test.ts");
        {
            let conn = env.store.connection().unwrap();
            for id in [first, second] {
                conn.query(&format!(
                    "CREATE (:Symbol {{vkey: 'v0:test.ts::{id}::foo', id: 'test.ts::{id}::foo', name: 'foo', kind: 'method', \
                     file: 'test.ts', start_line: 10, end_line: 15, signature_hash: '', \
                     language: 'typescript', visibility: 'public', parent: 'test.ts::{id}', \
                     docstring: '', complexity: 0, parameters: '', return_type: '', scip_id: ''}})"
                ))
                .unwrap();
            }
        }
        let foo = "scip-test npm test 1.0.0 `test.ts`/foo().".to_string();
        let doc = Document {
            relative_path: "test.ts".to_string(),
            occurrences: vec![Occurrence {
                symbol: foo.clone(),
                symbol_roles: SymbolRole::Definition as i32,
                ..ranged(RangeForm::Legacy, 10, 4, 7)
            }],
            symbols: vec![SymbolInformation {
                symbol: foo,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let path = env._dir.path().join("index.scip");
        std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();
        import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let conn = env.store.connection().unwrap();
        let mut ids: Vec<String> = conn
            .query("MATCH (s:Symbol) WHERE s.scip_id <> '' RETURN s.id")
            .unwrap()
            .map(|r| raw_string(&r[0]).to_string())
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn a_definition_that_two_equal_candidates_fit_enriches_the_same_one_whatever_the_row_order() {
        let ab = enriched_of_twin_defs("A", "B");
        let ba = enriched_of_twin_defs("B", "A");
        assert_eq!(
            ab, ba,
            "the enriched symbol followed the preload's row order"
        );
    }

    /// #176, the tree-sitter half: an edge the AST pass already wrote is not
    /// written again by the first SCIP import that agrees with it.
    #[test]
    fn an_edge_tree_sitter_already_wrote_is_not_copied_again() {
        let (env, index_path) = caller_of_b_foo_fixture();
        env.store
            .connection()
            .unwrap()
            .query(
                "MATCH (a:Symbol {id: 'test.ts::caller'}), (b:Symbol {id: 'test.ts::B::foo'}) \
                 CREATE (a)-[:CALLS]->(b)",
            )
            .unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(edge_pairs(&env, "CALLS", "id").len(), 1);
        assert_eq!(stats.references_added, 0);
    }

    /// #179: an id really can start or end with a quote -- SCIP names quoted
    /// descriptors -- and the preloads must read it as stored. The old
    /// `trim_matches('"')` turned `test.ts::"a"` into `test.ts::"a`, which
    /// matched nothing in the graph: the Symbol pre-filter missed such ids and
    /// sittir's import retried its whole COPY once per miss, 17 times a round.
    #[test]
    fn preloads_keep_a_quote_that_is_part_of_the_id() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();
        let (a, b) = (r#"test.ts::"a""#, r#"test.ts::"b""#);
        for id in [a, b] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{0}', id: '{0}', name: 'n', kind: 'function', file: 'test.ts', \
                 start_line: 1, end_line: 2, signature_hash: '', language: 'typescript', \
                 visibility: 'public', parent: '', docstring: '', complexity: 0, \
                 parameters: '', return_type: ''}})",
                escape(id)
            ))
            .unwrap();
        }
        conn.query(&format!(
            "MATCH (x:Symbol {{id: '{}'}}), (y:Symbol {{id: '{}'}}) CREATE (x)-[:CALLS]->(y)",
            escape(a),
            escape(b)
        ))
        .unwrap();

        let edges = preload_symbol_edges(&conn, "CALLS", crate::graph::Scope::SOLE).unwrap();
        assert!(
            edges.get(a).is_some_and(|targets| targets.contains(b)),
            "the preload must hold the ids exactly: {edges:?}"
        );
    }

    fn kind_of(env: &TestEnv, id: &str) -> String {
        let conn = env.store.connection().unwrap();
        conn.query(&format!(
            "MATCH (s:Symbol) WHERE s.id = '{id}' RETURN s.kind"
        ))
        .unwrap()
        .map(|row| raw_string(&row[0]).to_string())
        .next()
        .unwrap_or_else(|| panic!("no symbol {id}"))
    }

    /// scip-typescript reports no symbol kind: a namespace, a property, a method
    /// and a type are each the kind their moniker says, not all a function.
    #[test]
    fn a_symbol_the_indexer_gives_no_kind_takes_its_kind_from_the_moniker() {
        let env = TestEnv::new();
        env.add_file("a.ts");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/scip_ts_namespace/scip.bin");
        import_scip_index(&fixture, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        for (id, want) in [
            ("a.ts::Pattern", "Module"),
            ("a.ts::Pattern::Map", "Class"),
            ("a.ts::Outer::Inner::K::m", "Method"),
            ("a.ts::Literal::String", "Module"),
        ] {
            assert_eq!(kind_of(&env, id), want, "{id}");
        }
    }

    /// Re-enrichment writes a symbol's kind only when it creates the symbol: a
    /// symbol an earlier import stored as a function keeps that kind until the
    /// graph is rebuilt, which is why the new kinds need `index --full`.
    #[test]
    fn a_reimport_does_not_rewrite_the_kind_of_a_stored_symbol() {
        let env = TestEnv::new();
        env.add_file("a.ts");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/scip_ts_namespace/scip.bin");
        import_scip_index(&fixture, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        {
            let conn = env.store.connection().unwrap();
            conn.query("MATCH (s:Symbol) WHERE s.id = 'a.ts::Pattern' SET s.kind = 'Function'")
                .unwrap();
        }
        import_scip_index(&fixture, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(kind_of(&env, "a.ts::Pattern"), "Function");
    }

    #[test]
    fn scip_kind_from_moniker_reads_the_last_descriptor() {
        let ts = "scip-typescript npm t 1.0.0 `a.ts`/";
        for (sym, want) in [
            (format!("{ts}Pattern/"), SymbolKind::Module),
            (format!("{ts}Flags#`'c-strings'`."), SymbolKind::Variable),
            (format!("{ts}As#$kind."), SymbolKind::Variable),
            (format!("{ts}As#m()."), SymbolKind::Method),
            (format!("{ts}f()."), SymbolKind::Function),
            (format!("{ts}N/f()."), SymbolKind::Function),
            (format!("{ts}N/Map#"), SymbolKind::Class),
            // An object-literal member is a meta descriptor: a variable, bare or quoted.
            (format!("{ts}bare0:"), SymbolKind::Variable),
            (
                format!("{ts}`'unfielded-symbol-slot'0`:"),
                SymbolKind::Variable,
            ),
            (format!("{ts}`\"dq-key\"0`:"), SymbolKind::Variable),
            // scip-python's file-level module is a meta descriptor with no counter: not a member.
            (format!("{ts}mod/__init__:"), SymbolKind::Function),
        ] {
            assert_eq!(scip_kind_from_moniker(&sym), want, "{sym}");
        }
        assert_eq!(scip_kind_from_moniker("garbage"), SymbolKind::Function);
    }

    #[test]
    fn a_quoted_literal_key_matches_its_moniker_in_either_quote_style() {
        let ts = "scip-typescript npm t 1.0.0 `a.ts`/";
        assert!(names_literal_key(
            &format!("{ts}`'unfielded-symbol-slot'0`:"),
            "unfielded-symbol-slot"
        ));
        assert!(names_literal_key(&format!("{ts}`\"dq-key\"0`:"), "dq-key"));
        assert!(names_literal_key(&format!("{ts}`'it\\'s'0`:"), "it\\'s"));
        assert!(names_literal_key(&format!("{ts}bare0:"), "bare"));
        assert!(
            !names_literal_key(&format!("{ts}`'a-b'0`:"), "a"),
            "a prefix of the key is not the key"
        );
    }

    /// #176: INHERITS is keyless too.
    #[test]
    fn reimporting_an_index_does_not_duplicate_inherits_edges() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, make_scip_index("test.ts", "Dog", "Animal")).unwrap();

        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let second =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            edge_pairs(&env, "INHERITS", "name"),
            vec![("Dog".to_string(), "Animal".to_string())]
        );
        assert_eq!(
            second.relations_added, 0,
            "the edge is already in the graph"
        );
    }

    /// Regression test for the sittir graph-explosion incident: a failed
    /// CALLS preload used to be silently treated as "no existing CALLS
    /// edges", corrupting the learned-pattern store's correction detection
    /// on every enrichment cycle a query happened to fail under real-world
    /// resource pressure. It must now propagate as an error instead.
    #[test]
    fn import_scip_index_fails_loudly_when_the_calls_preload_query_errors() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();
        conn.query("DROP TABLE CALLS").unwrap();

        let bytes = make_scip_index("test.ts", "Dog", "Animal");
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let result = import_scip_index(
            &index_path,
            &env.store,
            Some(env._dir.path()),
            crate::graph::Scope::SOLE,
        );
        assert!(
            result.is_err(),
            "a failed CALLS preload must propagate as an error, not silently \
             proceed with an empty existing_calls map"
        );
    }

    /// Regression test for the sittir graph-explosion incident's more severe
    /// half: a failed preload of existing Symbol rows used to be silently
    /// treated as "this project has no symbols yet", which made every
    /// already-indexed symbol look brand-new and re-inserted it via COPY --
    /// non-self-healing, since the next enrichment cycle repeats the same
    /// failure against the same graph state. Confirmed against sittir's own
    /// watch.log: ~27,000 "new" symbols reported on every single background
    /// enrichment cycle instead of converging toward zero.
    #[test]
    fn import_scip_index_fails_loudly_when_the_symbol_preload_query_errors() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();
        // Break the exact columns `MATCH (s:Symbol) RETURN s.id, s.file,
        // s.name, s.start_line, s.end_line` selects, without touching the
        // table's usability for the initial write_lock()/connection() calls
        // that must still succeed before this preload query ever runs.
        conn.query("ALTER TABLE Symbol DROP start_line").unwrap();

        let bytes = make_scip_index("test.ts", "Dog", "Animal");
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let result = import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE);
        assert!(
            result.is_err(),
            "a failed Symbol preload must propagate as an error, not silently \
             proceed with an empty file_name_to_ids map that makes every \
             existing symbol look new"
        );
    }

    fn two_same_named_defs_doc(file: &str, a_sym: &str, b_sym: &str) -> Document {
        Document {
            relative_path: file.to_string(),
            occurrences: vec![
                Occurrence {
                    range: vec![1, 0, 1, 3],
                    symbol: a_sym.to_string(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                Occurrence {
                    range: vec![10, 0, 10, 3],
                    symbol: b_sym.to_string(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
            ],
            symbols: vec![
                SymbolInformation {
                    symbol: a_sym.to_string(),
                    ..Default::default()
                },
                SymbolInformation {
                    symbol: b_sym.to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    /// Regression test: two brand-new SCIP symbols in the same file that
    /// both extract to the same name via `scip_sym_to_name` (e.g. `A#foo()`
    /// and `B#foo()` -- a realistic same-named-method-on-different-types
    /// collision, no existing graph state at all) must both survive as
    /// distinct Symbol rows, each under its own owner (`A::foo`, `B::foo`)
    /// -- not silently collapse into one via the
    /// `.first()` enrichment fallback (they used to: confirmed
    /// `symbols_added: 1, symbols_enriched: 1` and only one graph row before
    /// this fix) or via the `seen_ids` bulk-insert dedup (confirmed
    /// `symbols_added: 2` but still only one graph row, before the ordinal
    /// disambiguation half of this fix).
    #[test]
    fn two_new_same_named_symbols_in_one_file_both_survive_under_their_own_owner() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let file = "test.ts";
        let a_foo_sym = "scip-test npm test 1.0.0 `test.ts`/A#foo().".to_string();
        let b_foo_sym = "scip-test npm test 1.0.0 `test.ts`/B#foo().".to_string();

        let doc = two_same_named_defs_doc(file, &a_foo_sym, &b_foo_sym);
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            stats.symbols_added, 2,
            "both distinct symbols must be counted as added"
        );
        assert_eq!(
            stats.symbols_enriched, 0,
            "neither is an enrichment of the other"
        );

        let conn = env.store.connection().unwrap();
        let rows = conn
            .query("MATCH (s:Symbol) RETURN s.id, s.start_line ORDER BY s.start_line")
            .unwrap();
        let ids: Vec<(String, String)> = rows
            .into_iter()
            .map(|row| {
                (
                    row[0].to_string().trim_matches('"').to_string(),
                    row[1].to_string(),
                )
            })
            .collect();
        // 2 and 11, not 1 and 10: the fixture's occurrences are at 0-based
        // SCIP lines 1 and 10, and SCIP-created symbols are now stored 1-based
        // like every other row in the graph. What this test actually pins --
        // two distinct ordinal-suffixed ids ordered by span position -- is
        // unchanged.
        assert_eq!(
            ids,
            vec![
                ("test.ts::A::foo".to_string(), "2".to_string()),
                ("test.ts::B::foo".to_string(), "11".to_string()),
            ],
            "both symbols must survive as distinct rows, each under its own type"
        );
    }

    /// Regression test: a genuinely new same-named symbol introduced in an
    /// import pass where TWO symbols under that (file, name) key already
    /// exist in the graph (e.g. from a prior run's own ordinal
    /// disambiguation) must get an ordinal-suffixed id continuing past the
    /// existing count -- `#3`, not `#1` or `#2` (which would collide with
    /// one of the pre-existing rows and hit a real duplicated-primary-key
    /// COPY failure) and not the bare unsuffixed id either. With 2+
    /// pre-existing candidates the `.first()` fallback correctly refuses to
    /// guess (see its `c.len() == 1` guard), so this occurrence takes the
    /// "new symbol" path, which is what needs the continued ordinal.
    #[test]
    fn new_symbol_colliding_with_two_preexisting_same_named_symbols_gets_next_ordinal() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        let conn = env.store.connection().unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::C::foo#1', id: 'test.ts::C::foo#1', name: 'foo', kind: 'method', \
             file: 'test.ts', start_line: 1, end_line: 5, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', \
             docstring: '', complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();
        conn.query(
            "CREATE (:Symbol {vkey: 'v0:test.ts::C::foo#2', id: 'test.ts::C::foo#2', name: 'foo', kind: 'method', \
             file: 'test.ts', start_line: 10, end_line: 15, signature_hash: '', \
             language: 'typescript', visibility: 'public', parent: '', \
             docstring: '', complexity: 0, parameters: '', return_type: ''})",
        )
        .unwrap();

        let file = "test.ts";
        let c_foo_sym = "scip-test npm test 1.0.0 `test.ts`/C#foo().".to_string();
        let doc = Document {
            relative_path: file.to_string(),
            occurrences: vec![Occurrence {
                range: vec![20, 0, 20, 3],
                symbol: c_foo_sym.clone(),
                symbol_roles: SymbolRole::Definition as i32,
                ..Default::default()
            }],
            symbols: vec![SymbolInformation {
                symbol: c_foo_sym.clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let bytes = index.write_to_bytes().unwrap();
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, bytes).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.symbols_added, 1);
        assert_eq!(stats.symbols_enriched, 0);

        let rows = conn
            .query("MATCH (s:Symbol) RETURN s.id ORDER BY s.start_line")
            .unwrap();
        let ids: Vec<String> = rows
            .into_iter()
            .map(|row| row[0].to_string().trim_matches('"').to_string())
            .collect();
        assert_eq!(
            ids,
            vec![
                "test.ts::C::foo#1".to_string(),
                "test.ts::C::foo#2".to_string(),
                "test.ts::C::foo#3".to_string(),
            ],
            "the new symbol must continue the ordinal sequence, not collide with either \
             pre-existing row"
        );
    }

    /// SCIP line numbers are 0-based; tree-sitter spans are stored 1-based
    /// (`entities.rs` writes `row + 1`). The containment match compares the
    /// two directly, so it fails whenever the definition identifier sits on
    /// the symbol's first line -- which is the dominant shape (`fn foo(`,
    /// `def foo():`).
    ///
    /// A single candidate hides this, because the `.first()` fallback rescues
    /// it. With two same-named candidates the fallback correctly refuses, the
    /// occurrence takes the new-symbol path, and a duplicate Symbol row is
    /// inserted for a symbol that was already indexed.
    #[test]
    fn scip_definition_matches_a_symbol_whose_identifier_is_on_its_first_line() {
        let env = TestEnv::new();
        // #114: a document whose file has no File node is skipped wholesale,
        // so the precondition has to be mirrored explicitly.
        env.add_file("a.rs");
        let conn = env.store.connection().unwrap();

        for (id, start, end) in [("a.rs::A::foo", 10, 15), ("a.rs::B::foo", 20, 25)] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: 'foo', kind: 'function', \
                 file: 'a.rs', start_line: {start}, end_line: {end}, signature_hash: '', \
                 language: 'rust', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''}})"
            ))
            .unwrap();
        }

        // Definition occurrences on each symbol's FIRST line, 0-based:
        // 1-based 10 and 20 are 0-based 9 and 19.
        let mut occurrences = Vec::new();
        let mut symbols = Vec::new();
        for (scip_name, line) in [("A#foo", 9), ("B#foo", 19)] {
            let sym = scip_symbol(scip_name, "a.rs");
            occurrences.push(Occurrence {
                range: vec![line, 7, line, 10],
                symbol: sym.clone(),
                symbol_roles: SymbolRole::Definition as i32,
                ..Default::default()
            });
            symbols.push(SymbolInformation {
                symbol: sym,
                documentation: vec![format!("docs for {scip_name}")],
                ..Default::default()
            });
        }
        let index = Index {
            documents: vec![Document {
                relative_path: "a.rs".to_string(),
                occurrences,
                symbols,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();

        let stats =
            import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap();

        let rows = conn
            .query("MATCH (s:Symbol) WHERE s.name = 'foo' RETURN count(*)")
            .unwrap();
        let count: i64 = rows
            .into_iter()
            .next()
            .map(|r| r[0].to_string().trim_matches('"').parse().unwrap_or(-1))
            .unwrap_or(-1);

        assert_eq!(
            count,
            2,
            "both definitions were already indexed, so containment must match \
             them; instead {} duplicate row(s) were inserted (symbols_added={})",
            count - 2,
            stats.symbols_added
        );
        assert_eq!(
            stats.symbols_added, 0,
            "no occurrence here is a genuinely new symbol"
        );
        assert_eq!(stats.symbols_enriched, 2, "both symbols must be enriched");
    }

    // --- the output contract (#73): an index with nothing in it is refused ---

    /// What `scip-python` and `scip-go` write for a project with none of their
    /// language: a metadata message and no documents. Exit status 0.
    fn metadata_only_index() -> Vec<u8> {
        Index {
            metadata: protobuf::MessageField::some(scip::types::Metadata {
                project_root: "file:///x".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    }

    fn scratch_path(dir: &Path, name: &str) -> std::path::PathBuf {
        let scratch = dir.join(".infigraph").join(SCIP_SCRATCH_DIR);
        std::fs::create_dir_all(&scratch).unwrap();
        scratch.join(name)
    }

    /// The check on arrival reads the file's top-level fields; the importer
    /// decodes all of it. They must say the same thing about every kind of
    /// output, or an output would be judged twice by two rules.
    #[test]
    fn the_arrival_scan_and_the_full_decode_give_the_same_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let one_document = make_scip_index("a.ts", "Child", "Parent");
        // The document is not the first field: metadata and an external
        // symbol come before it on the wire.
        let mut document_last = Index {
            external_symbols: Index::parse_from_bytes(&one_document).unwrap().documents[0]
                .symbols
                .clone(),
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap();
        document_last.splice(0..0, [0x0a, 0x00]); // empty metadata message
        document_last.extend_from_slice(&one_document);

        let cases: [(&str, Vec<u8>, &str); 5] = [
            ("zero bytes", Vec::new(), "zero-bytes"),
            ("metadata only", vec![0x0a, 0x00], "no-documents"),
            ("one document", one_document.clone(), "ok"),
            ("a document after other fields", document_last, "ok"),
            (
                "garbage",
                b"this is not a SCIP index".to_vec(),
                "unparseable",
            ),
        ];
        let kind = |rejected: Option<ScipRejected>| match rejected.map(|r| r.reason) {
            None => "ok",
            Some(Rejection::ZeroBytes) => "zero-bytes",
            Some(Rejection::NoDocuments) => "no-documents",
            Some(Rejection::Unparseable(_)) => "unparseable",
        };
        for (name, bytes, expected) in cases {
            let path = scratch_path(dir.path(), "scip-python.1-2.scip");
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(kind(rejection_on_arrival(&path)), expected, "scan: {name}");
            assert_eq!(kind(rejection_of(&path)), expected, "full decode: {name}");
        }
        // A file that cannot be read says nothing about the output.
        assert_eq!(rejection_on_arrival(&dir.path().join("missing.scip")), None);
    }

    #[test]
    fn an_index_with_documents_is_valid() {
        let bytes = make_scip_index("a.ts", "Child", "Parent");
        let index = Index::parse_from_bytes(&bytes).unwrap();
        assert_eq!(
            validate_index(Path::new("x.scip"), bytes.len(), &index),
            Ok(())
        );
    }

    #[test]
    fn zero_bytes_and_zero_documents_are_refused_with_distinct_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = scratch_path(dir.path(), "scip-python.123-456.scip");
        let empty = Index::default();

        let zero = validate_index(&path, 0, &empty).unwrap_err();
        let metadata_only = metadata_only_index();
        let none = validate_index(
            &path,
            metadata_only.len(),
            &Index::parse_from_bytes(&metadata_only).unwrap(),
        )
        .unwrap_err();

        assert_eq!(zero.reason, Rejection::ZeroBytes);
        assert_eq!(none.reason, Rejection::NoDocuments);
        assert_ne!(zero.to_string(), none.to_string());
        // The indexer is named when the scratch file name says which it is.
        assert!(zero.to_string().contains("scip-python"), "{zero}");
        assert!(none.to_string().contains("scip-python"), "{none}");
        // A user's own file has no indexer behind it.
        let user = validate_index(Path::new("/tmp/mine.scip"), 0, &empty).unwrap_err();
        assert_eq!(user.indexer, None);
        assert!(!user.to_string().contains("scip-"), "{user}");
    }

    /// The harm of an empty output was never a replacement (an import is
    /// additive): it was the enrichment stamp. A rejected import must leave
    /// the stamp, and what earlier imports wrote, exactly as they were.
    #[test]
    fn a_metadata_only_index_is_refused_before_it_stamps_the_graph() {
        let env = TestEnv::new();
        env.add_file("test.ts");
        env.store
            .connection()
            .unwrap()
            .query(
                "CREATE (:Symbol {vkey: 'v0:test.ts::widen', id: 'test.ts::widen', name: 'widen', kind: 'function', \
                 file: 'test.ts', start_line: 10, end_line: 50, signature_hash: '', \
                 language: 'typescript', visibility: 'public', parent: '', docstring: '', \
                 complexity: 0, parameters: '', return_type: ''})",
            )
            .unwrap();
        let good = env._dir.path().join("good.scip");
        std::fs::write(&good, widen_index("Widens a value.")).unwrap();
        import_scip_index(&good, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        let stamped = env.store.current_scip_generation().unwrap();
        assert!(stamped > 0);

        // The graph moves on, so an import that did stamp would change it.
        {
            let lock = env.store.write_lock().unwrap();
            let conn = env.store.connection().unwrap();
            env.store
                .bump_ast_generation_conn(&conn, &lock, Scope::SOLE)
                .unwrap();
        }

        let empty = env._dir.path().join("scip-python.1-2.scip");
        std::fs::write(&empty, metadata_only_index()).unwrap();
        let err =
            import_scip_index(&empty, &env.store, None, crate::graph::Scope::SOLE).unwrap_err();
        let rejected = err
            .downcast_ref::<ScipRejected>()
            .unwrap_or_else(|| panic!("not a typed rejection: {err:#}"));
        assert_eq!(rejected.reason, Rejection::NoDocuments);

        assert_eq!(env.store.current_scip_generation().unwrap(), stamped);
        let rows: Vec<_> = env
            .store
            .connection()
            .unwrap()
            .query("MATCH (s:Symbol {id: 'test.ts::widen'}) RETURN s.docstring")
            .unwrap()
            .collect();
        assert!(
            rows[0][0].to_string().contains("Widens a value"),
            "{rows:?}"
        );
    }

    #[test]
    fn a_zero_byte_file_is_refused_not_imported_as_an_empty_index() {
        let env = TestEnv::new();
        let empty = env._dir.path().join("empty.scip");
        std::fs::write(&empty, b"").unwrap();
        let err =
            import_scip_index(&empty, &env.store, None, crate::graph::Scope::SOLE).unwrap_err();
        let rejected = err.downcast_ref::<ScipRejected>().expect("typed");
        assert_eq!(rejected.reason, Rejection::ZeroBytes);
        assert_eq!(env.store.current_scip_generation().unwrap(), 0);
    }

    /// The daemon's cleanup decides from the file it still holds, not from
    /// error text: only an output that is itself unusable is deleted, so a
    /// good file that failed for a transient reason stays adoptable.
    #[test]
    fn discard_if_rejected_deletes_only_an_unusable_output() {
        let dir = tempfile::tempdir().unwrap();
        let empty = scratch_path(dir.path(), "scip-go.1-2.scip");
        std::fs::write(&empty, metadata_only_index()).unwrap();
        let garbage = scratch_path(dir.path(), "scip-java.1-2.scip");
        std::fs::write(&garbage, b"not a protobuf \xff\xff\xff").unwrap();
        let good = scratch_path(dir.path(), "scip-rust.1-2.scip");
        std::fs::write(&good, make_scip_index("a.ts", "C", "P")).unwrap();
        let missing = scratch_path(dir.path(), "scip-ruby.1-2.scip");

        assert_eq!(
            discard_if_rejected(&empty).map(|r| r.reason),
            Some(Rejection::NoDocuments)
        );
        assert!(!empty.exists());
        assert!(matches!(
            discard_if_rejected(&garbage).map(|r| r.reason),
            Some(Rejection::Unparseable(_))
        ));
        assert!(!garbage.exists());
        assert_eq!(discard_if_rejected(&good), None);
        assert!(good.exists(), "a good output must survive for adoption");
        assert_eq!(discard_if_rejected(&missing), None);
    }

    // ---- owner-qualified ids for symbols only SCIP knows ----

    const TS: &str = "scip-typescript npm test 1.0.0 ";

    #[test]
    fn the_owner_chain_is_the_types_and_terms_before_the_last_descriptor() {
        for (moniker, want) in [
            ("`test.ts`/View#filter().", vec!["View"]),
            (
                "src/`test.ts`/AssembledNodeBase#userFacing.",
                vec!["AssembledNodeBase"],
            ),
            // a type literal's counter is replaced by the member path
            (
                "src/`test.ts`/StringIndexRange#start.typeLiteral1:index.",
                vec!["StringIndexRange", "start"],
            ),
            ("src/`test.ts`/helper().", vec![]),
            ("src/`test.ts`/Thing#", vec![]),
            // an object-literal member's moniker has no owner at all
            ("src/`test.ts`/ignorePatterns0:", vec![]),
            // a parameter or a type parameter is no one's member
            ("src/`test.ts`/f().(x)", vec![]),
            ("src/`test.ts`/Box#[T]", vec![]),
        ] {
            let sym = format!("{TS}{moniker}");
            assert_eq!(scip_owner_chain("a.ts", &sym), want, "{sym}");
        }
        // other indexers: a module path is no owner; rust-analyzer's impl
        // block is owned by its type
        assert_eq!(
            scip_owner_chain(
                "a.ts",
                "rust-analyzer cargo sittir-scm 0.0.0 render/node/AnyNode#Program#"
            ),
            vec!["AnyNode"]
        );
        assert_eq!(
            scip_owner_chain("a.ts", "rust-analyzer cargo krate 0.0.0 impl#[`Foo`]bar()."),
            vec!["Foo"]
        );
        // a package name with a space (doubled) does not shift the fields
        assert_eq!(
            scip_owner_chain("a.ts", "scip-x npm my  pkg 1.0.0 `a.ts`/A#m()."),
            vec!["A"]
        );
        // not a SCIP symbol: no owner, the old id
        assert!(scip_owner_chain("a.ts", "garbage").is_empty());
    }

    #[test]
    fn type_parameters_and_the_types_inside_parameters_are_not_symbols() {
        let env = TestEnv::new();
        env.add_file("t.ts");
        let boxed = format!("{TS}`t.ts`/Box#");
        let box_t = format!("{TS}`t.ts`/Box#[T]");
        let fn_f = format!("{TS}`t.ts`/f().");
        let fn_type_param = format!("{TS}`t.ts`/f().[F]");
        let param = format!("{TS}`t.ts`/f().(opts)");
        let in_param_type = format!("{TS}`t.ts`/f().(opts)typeLiteral3:key.");
        let method = format!("{TS}`t.ts`/Box#get().");
        let impl_method = "rust-analyzer cargo krate 0.0.0 impl#[`Box`]get().".to_string();
        let stats = import_defs(
            &env,
            "t.ts",
            &[
                (&boxed, 1),
                (&box_t, 2),
                (&fn_f, 3),
                (&fn_type_param, 4),
                (&param, 5),
                (&in_param_type, 6),
                (&method, 7),
                (&impl_method, 8),
            ],
        );
        assert_eq!(
            ids_in_line_order(&env),
            vec![
                "t.ts::Box",
                "t.ts::f",
                "t.ts::Box::get#1",
                "t.ts::Box::get#2"
            ],
            "a generic type, a function with parameters and a method stay; the impl block's \
             type is its owner, not a type parameter"
        );
        assert_eq!(
            stats.symbols_skipped, 3,
            "the parameter itself was already suppressed"
        );
        assert!(stats
            .to_string()
            .contains("3 parameter descriptors left out"));
    }

    #[test]
    fn a_descriptor_is_a_parameter_by_its_kind_not_by_its_name() {
        // `T`, `x` and `opts` are ordinary names for a real type and a real term
        for sym in [
            "scip-x npm p 1.0.0 `a.ts`/T#",
            "scip-x npm p 1.0.0 `a.ts`/x.",
            "scip-x npm p 1.0.0 `a.ts`/opts().",
        ] {
            assert!(!is_parameter_symbol(sym), "{sym}");
        }
        for sym in [
            "scip-x npm p 1.0.0 `a.ts`/T#[T]",
            "scip-x npm p 1.0.0 `a.ts`/f().(x)",
            "scip-x npm p 1.0.0 `a.ts`/f().(x)typeLiteral1:k.",
        ] {
            assert!(is_parameter_symbol(sym), "{sym}");
        }
        assert!(!is_parameter_symbol(
            "rust-analyzer cargo k 0.0.0 impl#[`Foo`][`Tr`]bar()."
        ));
    }

    #[test]
    fn an_accessor_or_constructor_is_named_as_tree_sitter_names_it() {
        for (descriptor, want) in [
            ("A#`<get>slots`.", "slots"),
            ("A#`<set>slots`.", "slots"),
            ("A#`<constructor>`().", "constructor"),
            // a private member is written `#x` in source: kept as written
            ("A#`#computing`.", "#computing"),
            ("A#plain().", "plain"),
        ] {
            assert_eq!(
                scip_sym_to_name(&format!("{TS}`t.ts`/{descriptor}")),
                want,
                "{descriptor}"
            );
        }
    }

    #[test]
    fn a_getter_and_a_setter_enrich_the_two_rows_tree_sitter_made_for_them() {
        let env = TestEnv::new();
        env.add_file("t.ts");
        let conn = env.store.connection().unwrap();
        for (id, line) in [("t.ts::A::slots#1", 3), ("t.ts::A::slots#2", 4)] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: 'slots', kind: 'method', file: 't.ts', \
                 start_line: {line}, end_line: {line}, signature_hash: '', language: 'typescript', \
                 visibility: 'public', parent: '', docstring: '', complexity: 0, parameters: '', \
                 return_type: ''}})"
            ))
            .unwrap();
        }
        let get = format!("{TS}`t.ts`/A#`<get>slots`.");
        let set = format!("{TS}`t.ts`/A#`<set>slots`.");
        let stats = import_defs(&env, "t.ts", &[(&get, 2), (&set, 3)]);
        assert_eq!(
            stats.symbols_added, 0,
            "no second row beside the tree-sitter one"
        );
        assert_eq!(stats.symbols_enriched, 2);
        let carried: Vec<String> = conn
            .query("MATCH (s:Symbol) RETURN s.id, s.scip_id ORDER BY s.start_line")
            .unwrap()
            .map(|r| {
                format!(
                    "{} {}",
                    r[0].to_string().trim_matches('"'),
                    r[1].to_string()
                        .trim_matches('"')
                        .rsplit('/')
                        .next()
                        .unwrap()
                )
            })
            .collect();
        assert_eq!(
            carried,
            vec![
                "t.ts::A::slots#1 A#`<get>slots`.",
                "t.ts::A::slots#2 A#`<set>slots`."
            ],
            "the moniker lands on the tree-sitter row"
        );
    }

    fn row(id: &str, scip: &str, line: u32) -> super::NewSymbolRow {
        (
            id.to_string(),
            "x".to_string(),
            "function".to_string(),
            "a.ts".to_string(),
            line,
            line,
            String::new(),
            scip.to_string(),
        )
    }

    #[test]
    fn a_row_whose_id_is_taken_gets_the_next_free_ordinal_not_a_silent_drop() {
        let existing: std::collections::HashSet<String> =
            ["a.ts::x".to_string(), "a.ts::x#2".to_string()].into();
        let rows = vec![
            row("a.ts::x", "m1", 3), // taken by the graph
            row("a.ts::y", "m2", 4),
            row("a.ts::y", "m3", 5), // taken by the row before it
        ];
        let (kept, renamed, dropped) = super::make_ids_unique(rows, &existing);
        let ids: Vec<&str> = kept.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(ids, vec!["a.ts::x#3", "a.ts::y", "a.ts::y#2"]);
        assert_eq!(dropped, 0);
        assert_eq!(
            renamed,
            vec![
                ("m1".to_string(), "a.ts::x#3".to_string()),
                ("m3".to_string(), "a.ts::y#2".to_string())
            ],
            "references to a renamed row follow it"
        );
    }

    #[test]
    fn only_the_same_definition_seen_twice_is_dropped_and_counted() {
        let rows = vec![row("a.ts::z", "m", 3), row("a.ts::z", "m", 3)];
        let (kept, renamed, dropped) = super::make_ids_unique(rows, &Default::default());
        assert_eq!((kept.len(), renamed.len(), dropped), (1, 0, 1));
    }

    #[test]
    fn two_members_on_one_line_with_the_same_name_both_survive() {
        // GrammarTypeMap#empty. and the `empty` inside its inline type, one line
        let env = TestEnv::new();
        env.add_file("t.ts");
        let outer = format!("{TS}`t.ts`/GrammarTypeMap#empty.");
        let inner = format!("{TS}`t.ts`/GrammarTypeMap#empty.typeLiteral12:empty.");
        let stats = import_defs(&env, "t.ts", &[(&outer, 0), (&inner, 0)]);
        assert_eq!(stats.symbols_added, 2);
        assert_eq!(
            ids_in_line_order(&env)
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                "t.ts::GrammarTypeMap::empty",
                "t.ts::GrammarTypeMap::empty::empty"
            ],
            "the second definition must not merge into the one this import just made"
        );
    }

    fn import_defs(env: &TestEnv, file: &str, defs: &[(&str, i32)]) -> ImportStats {
        let doc = Document {
            relative_path: file.to_string(),
            occurrences: defs
                .iter()
                .map(|(sym, line)| Occurrence {
                    range: vec![*line, 0, *line, 3],
                    symbol: sym.to_string(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                })
                .collect(),
            symbols: defs
                .iter()
                .map(|(sym, _)| SymbolInformation {
                    symbol: sym.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let index = Index {
            documents: vec![doc],
            ..Default::default()
        };
        let index_path = env._dir.path().join("index.scip");
        std::fs::write(&index_path, index.write_to_bytes().unwrap()).unwrap();
        import_scip_index(&index_path, &env.store, None, crate::graph::Scope::SOLE).unwrap()
    }

    fn ids_in_line_order(env: &TestEnv) -> Vec<String> {
        env.store
            .connection()
            .unwrap()
            .query("MATCH (s:Symbol) RETURN s.id ORDER BY s.start_line")
            .unwrap()
            .map(|row| row[0].to_string().trim_matches('"').to_string())
            .collect()
    }

    #[test]
    fn a_new_member_of_a_type_is_named_under_its_type() {
        let env = TestEnv::new();
        env.add_file("src/t.ts");
        let user_facing = format!("{TS}src/`t.ts`/AssembledNodeBase#userFacing.");
        let nested = format!("{TS}src/`t.ts`/Range#start.typeLiteral1:index.");
        let top = format!("{TS}src/`t.ts`/helper().");
        import_defs(
            &env,
            "src/t.ts",
            &[(&user_facing, 1), (&nested, 5), (&top, 9)],
        );
        assert_eq!(
            ids_in_line_order(&env),
            vec![
                "src/t.ts::AssembledNodeBase::userFacing",
                "src/t.ts::Range::start::index",
                "src/t.ts::helper",
            ]
        );
    }

    #[test]
    fn overloads_of_one_member_keep_an_ordinal_and_other_owners_do_not_need_one() {
        let env = TestEnv::new();
        env.add_file("t.ts");
        let filter = format!("{TS}`t.ts`/View#filter().");
        let other = format!("{TS}`t.ts`/Other#filter().");
        // one moniker defined at two spans: the real overload case
        import_defs(&env, "t.ts", &[(&filter, 1), (&filter, 4), (&other, 8)]);
        assert_eq!(
            ids_in_line_order(&env),
            vec![
                "t.ts::View::filter#1",
                "t.ts::View::filter#2",
                "t.ts::Other::filter"
            ]
        );
    }

    #[test]
    fn a_new_member_never_takes_the_id_of_a_row_already_in_the_graph() {
        let env = TestEnv::new();
        env.add_file("t.ts");
        let conn = env.store.connection().unwrap();
        // tree-sitter's own row for A.foo, and an owner-less foo, both far from line 20
        for (id, line) in [("t.ts::A::foo", 1), ("t.ts::foo", 5)] {
            conn.query(&format!(
                "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: 'foo', kind: 'method', file: 't.ts', \
                 start_line: {line}, end_line: {line}, signature_hash: '', language: 'typescript', \
                 visibility: 'public', parent: '', docstring: '', complexity: 0, parameters: '', \
                 return_type: ''}})"
            ))
            .unwrap();
        }
        let second_a = format!("{TS}`t.ts`/A#foo().");
        let b = format!("{TS}`t.ts`/B#foo().");
        // two candidates for (t.ts, foo): the import cannot guess, so both
        // definitions are new, and neither may collide
        import_defs(&env, "t.ts", &[(&second_a, 20), (&b, 30)]);
        let ids = ids_in_line_order(&env);
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        assert!(ids.contains(&"t.ts::A::foo".to_string()), "kept: {ids:?}");
        assert!(
            ids.contains(&"t.ts::A::foo#2".to_string()),
            "continued: {ids:?}"
        );
        assert!(
            ids.contains(&"t.ts::B::foo".to_string()),
            "no ordinal needed: {ids:?}"
        );
    }

    #[test]
    fn importing_again_adds_nothing_and_matches_every_row_it_made() {
        let env = TestEnv::new();
        env.add_file("t.ts");
        let a = format!("{TS}`t.ts`/A#m.");
        let b = format!("{TS}`t.ts`/B#m.");
        let first = import_defs(&env, "t.ts", &[(&a, 1), (&b, 5)]);
        assert_eq!(first.symbols_added, 2);
        let again = import_defs(&env, "t.ts", &[(&a, 1), (&b, 5)]);
        assert_eq!(again.symbols_added, 0, "matched rows stay matched");
        assert_eq!(ids_in_line_order(&env), vec!["t.ts::A::m", "t.ts::B::m"]);
    }
    #[test]
    fn an_importer_update_replays_an_unchanged_scip() {
        let directory = tempfile::tempdir().unwrap();
        record_scip_import(directory.path(), "scip-tsrs", 123, 9);
        assert!(scip_import_is_redundant(
            directory.path(),
            "scip-tsrs",
            123,
            9
        ));
        let path = scip_ledger_path(directory.path());
        let mut ledger: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        ledger
            .get_mut("scip-tsrs")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("importer_revision");
        std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(!scip_import_is_redundant(
            directory.path(),
            "scip-tsrs",
            123,
            9
        ));
    }

    #[test]
    fn rich_scip_imports_scoped_locals_and_distinguishes_contracts_from_inheritance() {
        use scip::types::symbol_information::Kind;
        use scip::types::{MultiLineRange, SingleLineRange};
        let env = TestEnv::new();
        env.add_file("a.ts");
        env.add_file("b.ts");
        // Mirror the real AST gap: the class method is indexed, while the
        // same-named interface signature will be discovered only by SCIP.
        {
            let _lock = env.store.write_lock().unwrap();
            let conn = env.store.connection().unwrap();
            conn.query("CREATE (:Symbol {vkey: 'v0:a.ts::Parent::run', id: 'a.ts::Parent::run', name: 'run', kind: 'Method', file: 'a.ts', start_line: 1, end_line: 1, signature_hash: '', language: 'typescript', visibility: 'public', parent: 'a.ts::Parent', docstring: '', complexity: 0, parameters: '', return_type: '', scip_id: ''})").unwrap();
            conn.query("MATCH (f:File {id: 'a.ts'}), (s:Symbol {id: 'a.ts::Parent::run'}) CREATE (f)-[:DEFINES]->(s)").unwrap();
        }
        let global = |file: &str, descriptor: &str| {
            format!("scip-typescript npm native-test 1.0.0 `{file}`/{descriptor}")
        };
        let parent = global("a.ts", "Parent#");
        let contract = global("a.ts", "Contract#");
        let child = global("a.ts", "Child#");
        let widget = global("a.ts", "Widget#");
        let abstract_run = format!("{contract}run().");
        let run = format!("{widget}run().");
        let one = global("a.ts", "one().");
        let two = global("b.ts", "two().");
        let related = |symbol: &str| Relationship {
            symbol: symbol.into(),
            is_implementation: true,
            ..Default::default()
        };
        let info = |symbol: &str,
                    name: &str,
                    kind: Kind,
                    owner: &str,
                    relationships: Vec<Relationship>| SymbolInformation {
            symbol: symbol.into(),
            display_name: name.into(),
            kind: kind.into(),
            enclosing_symbol: owner.into(),
            relationships,
            ..Default::default()
        };
        let occurrence = |symbol: &str, line: i32, roles: i32, extent: Option<i32>| {
            let mut occurrence = Occurrence {
                symbol: symbol.into(),
                symbol_roles: roles,
                ..Default::default()
            };
            occurrence.set_single_line_range(SingleLineRange {
                line,
                start_character: 0,
                end_character: 3,
                ..Default::default()
            });
            if let Some(end_line) = extent {
                occurrence.set_multi_line_enclosing_range(MultiLineRange {
                    start_line: line,
                    start_character: 0,
                    end_line,
                    end_character: 1,
                    ..Default::default()
                });
            }
            occurrence
        };
        let definition = SymbolRole::Definition as i32;
        let mut a = Document {
            language: "TypeScript".into(),
            relative_path: "a.ts".into(),
            symbols: vec![
                info(&parent, "Parent", Kind::Class, "", vec![]),
                info(&contract, "Contract", Kind::Interface, "", vec![]),
                info(
                    &child,
                    "Child",
                    Kind::Interface,
                    "",
                    vec![related(&contract)],
                ),
                info(
                    &widget,
                    "Widget",
                    Kind::Class,
                    "",
                    vec![related(&parent), related(&child)],
                ),
                info(&abstract_run, "run", Kind::Method, &contract, vec![]),
                info(
                    &run,
                    "run",
                    Kind::Method,
                    &widget,
                    vec![related(&abstract_run)],
                ),
                info(&one, "one", Kind::Function, "", vec![]),
                info("local 0", "count", Kind::Variable, &one, vec![]),
                info("local 99", "", Kind::UnspecifiedKind, &one, vec![]),
            ],
            occurrences: vec![
                occurrence(&parent, 0, definition, None),
                occurrence(&contract, 2, definition, None),
                occurrence(&abstract_run, 3, definition, None),
                occurrence(&child, 4, definition, None),
                occurrence(&widget, 5, definition, Some(8)),
                occurrence(&run, 6, definition, Some(7)),
                occurrence(&one, 10, definition, Some(16)),
                occurrence("local 0", 11, definition, None),
                // A same-line read must belong to the enclosing function,
                // even though the variable's token is the narrowest span.
                occurrence(
                    "local 0",
                    11,
                    SymbolRole::ReadAccess as i32 | SymbolRole::WriteAccess as i32,
                    None,
                ),
                occurrence("local 99", 13, definition, None),
            ],
            ..Default::default()
        };
        a.symbols[6].documentation = vec!["Computes a result.".into()];
        a.symbols[6].signature_documentation =
            protobuf::MessageField::some(scip::types::Signature {
                language: "TypeScript".into(),
                text: "function one(): number".into(),
                ..Default::default()
            });
        let b = Document {
            language: "TypeScript".into(),
            relative_path: "b.ts".into(),
            symbols: vec![
                info(&two, "two", Kind::Function, "", vec![]),
                info("local 0", "count", Kind::Variable, &two, vec![]),
            ],
            occurrences: vec![
                occurrence(&two, 0, definition, Some(4)),
                occurrence("local 0", 1, definition, None),
                occurrence("local 0", 2, 0, None),
            ],
            ..Default::default()
        };
        let index = Index {
            documents: vec![a, b],
            ..Default::default()
        };
        let path = env._dir.path().join("index.scip");
        std::fs::write(&path, index.write_to_bytes().unwrap()).unwrap();
        import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            edge_pairs(&env, "READS", "id"),
            vec![
                ("a.ts::one".into(), "a.ts::one::count".into()),
                ("b.ts::two".into(), "b.ts::two::count".into())
            ]
        );
        assert_eq!(
            edge_pairs(&env, "WRITES", "id"),
            vec![("a.ts::one".into(), "a.ts::one::count".into())]
        );
        assert!(edge_pairs(&env, "CALLS", "id").is_empty());
        assert_eq!(
            edge_pairs(&env, "IMPLEMENTS", "id"),
            vec![
                ("a.ts::Widget".into(), "a.ts::Child".into()),
                ("a.ts::Widget::run".into(), "a.ts::Contract::run".into())
            ]
        );
        assert_eq!(
            edge_pairs(&env, "INHERITS", "id"),
            vec![
                ("a.ts::Child".into(), "a.ts::Contract".into()),
                ("a.ts::Widget".into(), "a.ts::Parent".into())
            ]
        );
        let conn = env.store.connection().unwrap();
        let rows: Vec<_> = conn.query("MATCH (s:Symbol) WHERE s.name = 'count' RETURN s.id, s.parent, s.visibility, s.language ORDER BY s.id").unwrap().collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(raw_string(&rows[0][1]), "a.ts::one");
        assert_eq!(raw_string(&rows[1][1]), "b.ts::two");
        assert!(rows.iter().all(|r| raw_string(&r[2]) == "private"));
        assert!(rows.iter().all(|r| raw_string(&r[3]) == "typescript"));
        let prose: Vec<_> = conn
            .query("MATCH (s:Symbol {id: 'a.ts::one'}) RETURN s.docstring")
            .unwrap()
            .collect();
        assert!(raw_string(&prose[0][0])
            .contains("Computes a result.\n\n```TypeScript\nfunction one(): number\n```"));
        let query = crate::graph::GraphQuery::new(&conn, crate::graph::Scope::SOLE);
        let hierarchy = query.get_type_hierarchy("a.ts::Widget", 4).unwrap();
        assert_eq!(hierarchy.ancestors.len(), 3);
        assert_eq!(
            query.find_all_references("b.ts::two::count").unwrap().len(),
            1
        );
        drop(conn);
        let stats = import_scip_index(&path, &env.store, None, crate::graph::Scope::SOLE).unwrap();
        assert_eq!(stats.symbols_added, 0);
        assert_eq!(stats.references_added, 0);
        assert_eq!(stats.relations_added, 0);
    }
}

#[cfg(test)]
mod scope_metadata_tests {
    use super::*;

    fn store() -> (tempfile::TempDir, GraphStore) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = GraphStore::open(&dir.path().join(crate::graph::names::STEM)).unwrap();
        (dir, store)
    }

    fn seed(conn: &GatedConnection<'_>, id: &str) {
        let id = escape(id);
        conn.query(&format!(
            "CREATE (:Symbol {{vkey: 'v0:{id}', id: '{id}', name: 'n', kind: 'function', file: 'f.ts', start_line: 1, \
             end_line: 1, signature_hash: '', language: 'typescript', visibility: 'old', \
             parent: 'old', docstring: '', complexity: 0, parameters: '', return_type: ''}})"
        ))
        .unwrap();
    }

    fn scope_of(conn: &GatedConnection<'_>, id: &str) -> Option<(String, String)> {
        let mut rows = conn
            .query(&format!(
                "MATCH (s:Symbol) WHERE s.id = '{}' RETURN s.parent, s.visibility",
                escape(id)
            ))
            .unwrap();
        rows.next().map(|r| (r[0].to_string(), r[1].to_string()))
    }

    #[test]
    fn it_sets_parent_and_visibility_on_matched_rows_whatever_the_id_holds() {
        let (_dir, store) = store();
        let _lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        let ids = [
            "f.ts::plain",
            "f.ts::it's",
            "f.ts::back\\slash",
            "f.ts::naïve::日本",
            "f.ts::a\"quote\"",
        ];
        for id in ids {
            seed(&conn, id);
        }
        let rows: Vec<(String, String, bool)> = ids
            .iter()
            .enumerate()
            .map(|(n, id)| (id.to_string(), format!("owner'{n}\\"), n % 2 == 0))
            .collect();
        write_scope_metadata(&conn, &rows, crate::graph::Scope::SOLE).unwrap();
        for (id, parent, private) in &rows {
            assert_eq!(
                scope_of(&conn, id),
                Some((
                    parent.clone(),
                    if *private { "private" } else { "public" }.to_string()
                )),
                "{id:?}"
            );
        }
    }

    #[test]
    fn an_id_with_no_row_is_skipped_and_an_empty_batch_writes_nothing() {
        let (_dir, store) = store();
        let _lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        seed(&conn, "f.ts::here");
        write_scope_metadata(&conn, &[], crate::graph::Scope::SOLE).unwrap();
        assert_eq!(
            scope_of(&conn, "f.ts::here"),
            Some(("old".into(), "old".into()))
        );
        write_scope_metadata(
            &conn,
            &[
                ("f.ts::absent".into(), "x".into(), true),
                ("f.ts::here".into(), "P".into(), false),
            ],
            crate::graph::Scope::SOLE,
        )
        .unwrap();
        assert_eq!(scope_of(&conn, "f.ts::absent"), None);
        assert_eq!(
            scope_of(&conn, "f.ts::here"),
            Some(("P".into(), "public".into()))
        );
    }

    #[test]
    fn more_rows_than_one_chunk_all_land() {
        let (_dir, store) = store();
        let _lock = store.write_lock().unwrap();
        let conn = store.connection().unwrap();
        let rows: Vec<(String, String, bool)> = (0..4500)
            .map(|n| (format!("f.ts::s{n}"), format!("p{n}"), n % 3 == 0))
            .collect();
        for (id, _, _) in &rows {
            seed(&conn, id);
        }
        write_scope_metadata(&conn, &rows, crate::graph::Scope::SOLE).unwrap();
        for n in [0usize, 1, 1999, 2000, 2001, 4499] {
            let (id, parent, private) = &rows[n];
            assert_eq!(
                scope_of(&conn, id),
                Some((
                    parent.clone(),
                    if *private { "private" } else { "public" }.to_string()
                ))
            );
        }
    }
}

#[cfg(test)]
mod container_lookup_tests {
    use super::*;

    /// Overlapping spans, a tie on span, a gap and a one-line symbol: the shapes a real file has.
    fn file() -> Vec<(u32, u32, String)> {
        let mut symbols = vec![
            (3, 3, "f.rs::one_liner".to_string()),
            (2, 8, "f.rs::A::m".to_string()),
            (1, 10, "f.rs::A".to_string()),
            (20, 30, "f.rs::g".to_string()),
            (22, 24, "f.rs::g::inner".to_string()),
        ];
        sort_for_containment(&mut symbols, |_| None);
        symbols
    }

    fn naive(symbols: &[(u32, u32, String)], line: u32) -> Option<&str> {
        symbols
            .iter()
            .find(|(start, end, _)| line >= *start && line <= *end)
            .map(|(_, _, id)| id.as_str())
    }

    #[test]
    fn it_answers_every_line_as_a_linear_scan_does() {
        let symbols = file();
        let mut lookup = ContainerLookup::new(&symbols);
        for line in 0..40 {
            assert_eq!(lookup.of_line(line), naive(&symbols, line), "line {line}");
        }
        // Asked again, in another order: the same answers.
        for line in (0..40).rev() {
            assert_eq!(lookup.of_line(line), naive(&symbols, line), "line {line}");
        }
    }

    #[test]
    fn a_line_asked_twice_is_scanned_once() {
        let symbols = file();
        let mut lookup = ContainerLookup::new(&symbols);
        assert_eq!(lookup.of_line(23), Some("f.rs::g::inner"));
        assert_eq!(lookup.of_line(23), Some("f.rs::g::inner"));
        assert_eq!(lookup.of_line(15), None);
        assert_eq!(
            lookup.of_line(15),
            None,
            "a line no symbol holds is cached too"
        );
        assert_eq!(lookup.scans, 2, "two distinct lines, four questions");
    }
}

#[cfg(test)]
mod enrichment_lock_tests {
    use super::*;

    #[test]
    fn one_enrichment_per_project_and_a_drop_frees_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".infigraph")).unwrap();

        let first = try_begin_enrichment(tmp.path(), "first").expect("the lock was free");
        assert!(
            try_begin_enrichment(tmp.path(), "second").is_none(),
            "a second enrichment of the same project must be turned away"
        );
        drop(first);
        assert!(
            try_begin_enrichment(tmp.path(), "third").is_some(),
            "dropping the guard frees the project"
        );
    }

    #[test]
    fn projects_do_not_block_each_other() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [&a, &b] {
            std::fs::create_dir_all(d.path().join(".infigraph")).unwrap();
        }
        let _a = try_begin_enrichment(a.path(), "a").unwrap();
        assert!(try_begin_enrichment(b.path(), "b").is_some());
    }

    #[test]
    fn a_project_without_an_infigraph_dir_is_not_given_one() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = try_begin_enrichment(tmp.path(), "x");
        assert!(guard.is_some(), "nothing to guard, nothing to refuse");
        assert!(
            !tmp.path().join(".infigraph").exists(),
            "taking the lock must not create the project directory"
        );
    }

    /// The worktrees of a repository share one rust-analyzer build cache, kept
    /// with the main checkout; a directory outside git is its own main checkout.
    #[test]
    fn rust_analyzer_target_dir_is_one_per_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("a.txt"), "a").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "one"]);
        let linked = tmp.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "b", linked.to_str().unwrap()],
        );

        let shared = rust_analyzer_target_dir(&main);
        assert_eq!(rust_analyzer_target_dir(&linked), shared);
        assert!(shared.ends_with(".infigraph/ra-target"), "{shared:?}");

        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            rust_analyzer_target_dir(outside.path()),
            outside.path().join(".infigraph").join("ra-target")
        );
    }
}
