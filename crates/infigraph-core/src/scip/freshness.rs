//! Is an indexer's enrichment still what its files call for? The one
//! definition of "stale" for SCIP: the daemon's staleness trigger (R3.3.4a)
//! runs the indexers it names, and `doctor` (R3.3.4) reports them.
//!
//! Generations cannot answer this. `ast_generation` moves once per completed
//! write whatever the write changed, and one counter stands for every indexer
//! at once. So each indexer gets a digest of its own inputs, taken from the
//! graph: every file it reads as `(path, content hash, how many of its symbols
//! carry SCIP data)`. The digest an import leaves behind goes into the import ledger
//! (`scip-imports.json`, `input_digest`); an indexer is behind when the digest
//! of the graph as it is now differs, or when nothing usable is recorded.
//!
//! The third part of the tuple is why the digest is taken after the import and
//! not from the content alone. A write drops what SCIP added to the symbols it
//! changed (`graph::scip_carry`), so a function edited and put back (a branch
//! checked out and left again) has the content the last import saw and none of
//! its enrichment. The same
//! part makes the record safe across a rebuild, a quarantine or a restore: a
//! graph that lost its enrichment does not match a digest taken with it.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use sha2::{Digest, Sha256};

/// One file as the indexers' inputs see it (`GraphQuery::scip_inputs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipInput {
    pub file: String,
    pub language: String,
    pub content_hash: String,
    /// How many symbols of the file carry a SCIP moniker.
    pub enriched: usize,
}

/// Indexer label (a binary of `INDEXER_LANGUAGES`) to the digest of its inputs.
/// An indexer with no source file here has no entry.
pub type InputDigests = BTreeMap<String, String>;

/// Build files an indexer reads beside its sources, by file name: an edit to
/// one can change its output with every source file as it was. Only those the
/// graph holds count (they are ordinary files of a data language there).
const BUILD_FILES: &[(&str, &[&str])] = &[
    ("rust-analyzer", &["Cargo.toml"]),
    ("scip-tsrs", &["package.json", "jsconfig.json"]),
    ("scip-python", &["pyproject.toml"]),
    ("scip-java", &["pom.xml"]),
    ("scip-clang", &["compile_commands.json"]),
    ("scip-php", &["composer.json"]),
    ("scip-dart", &["pubspec.yaml"]),
];

fn is_build_file(label: &str, file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    // `tsconfig.json`, `tsconfig.build.json`, ...
    (label == "scip-tsrs" && name.starts_with("tsconfig") && name.ends_with(".json"))
        || BUILD_FILES
            .iter()
            .any(|(indexer, names)| *indexer == label && names.contains(&name))
}

/// The files of `inputs` that `label`'s indexer reads, or none when no source
/// file of its languages is among them: a `package.json` alone is not a
/// TypeScript project.
pub(super) fn inputs_of<'a>(label: &str, inputs: &'a [ScipInput]) -> Vec<&'a ScipInput> {
    let languages = super::indexer_languages(label);
    let is_source = |input: &ScipInput| languages.contains(&input.language.as_str());
    if !inputs.iter().any(is_source) {
        return Vec::new();
    }
    inputs
        .iter()
        .filter(|input| is_source(input) || is_build_file(label, &input.file))
        .collect()
}

fn digest_of(label: &str, inputs: &[ScipInput]) -> Option<String> {
    let mut files = inputs_of(label, inputs);
    if files.is_empty() {
        return None;
    }
    files.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    let mut hasher = Sha256::new();
    for input in files {
        // NUL ends each part: no path or hash holds one, so no two lists of
        // files spell the same bytes.
        hasher.update(input.file.as_bytes());
        hasher.update([0]);
        hasher.update(input.content_hash.as_bytes());
        hasher.update([0]);
        hasher.update(input.enriched.to_le_bytes());
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// The digest of every indexer that has a source file in `inputs`.
pub fn input_digests(inputs: &[ScipInput]) -> InputDigests {
    super::INDEXER_LANGUAGES
        .iter()
        .filter_map(|(label, _)| Some((label.to_string(), digest_of(label, inputs)?)))
        .collect()
}

/// The digest an import leaves for `label`: of the graph as the import left
/// it, and only when the files stood still from the moment the indexer started
/// (`super::changed_since`, by the snapshot beside its output). `None`
/// otherwise, which reads as "run it again": the output describes some file as
/// it no longer is.
pub(super) fn digest_after_import(
    label: &str,
    inputs: &[ScipInput],
    root: &Path,
    scip_path: &Path,
) -> Option<String> {
    // `changed_since` takes a missing snapshot for "nothing changed", which is
    // right for holding documents back and wrong for vouching.
    if !super::snapshot_path(scip_path).is_file() {
        return None;
    }
    let files: Vec<&str> = inputs_of(label, inputs)
        .iter()
        .map(|input| input.file.as_str())
        .collect();
    if !super::changed_since(root, scip_path, &files).is_empty() {
        return None;
    }
    digest_of(label, inputs)
}

/// Why an indexer is behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A file it reads was added, edited, removed or written again since its
    /// last import.
    FilesChanged,
    /// The ledger holds nothing usable for it: it never ran here, it failed,
    /// its last import could not vouch for its inputs, or the entry is from an
    /// older build or import revision.
    NotRecorded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehindIndexer {
    pub label: &'static str,
    /// The languages it would be run for: present, and not in `[scip] disable`.
    pub languages: Vec<String>,
    pub why: Why,
}

/// The indexers of a project that have something to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Behind {
    pub indexers: Vec<BehindIndexer>,
    /// The languages of all of them, sorted: what an enrichment is asked for.
    pub languages: Vec<String>,
}

impl Behind {
    /// The behind languages in words, each group with its reason.
    pub fn describe(&self) -> String {
        let of = |why: Why| -> String {
            let languages: Vec<&str> = self
                .indexers
                .iter()
                .filter(|i| i.why == why)
                .flat_map(|i| i.languages.iter().map(String::as_str))
                .collect();
            languages.join(", ")
        };
        let (changed, unrecorded) = (of(Why::FilesChanged), of(Why::NotRecorded));
        match (changed.is_empty(), unrecorded.is_empty()) {
            (false, false) => {
                format!("{changed} (files changed); {unrecorded} (no completed run recorded)")
            }
            (false, true) => format!("{changed} (files changed)"),
            (true, false) => format!("{unrecorded} (no completed run recorded)"),
            (true, true) => String::new(),
        }
    }
}

/// The enabled indexers of `root` whose enrichment is behind the files in
/// `inputs` (the whole graph's, `GraphQuery::scip_inputs`).
pub fn behind(root: &Path, inputs: &[ScipInput]) -> Behind {
    let present: HashSet<String> = inputs.iter().map(|i| i.language.clone()).collect();
    let enabled = crate::scip_switch::enabled_languages(root, &present);
    // An unreadable ledger vouches for nothing.
    let ledger = super::ledger_entries(&root.join(".infigraph")).unwrap_or_default();
    let digests = input_digests(inputs);

    let mut found = Behind::default();
    for (label, tags) in super::INDEXER_LANGUAGES {
        let languages: Vec<String> = tags
            .iter()
            .filter(|tag| enabled.contains(**tag))
            .map(|tag| tag.to_string())
            .collect();
        if languages.is_empty() {
            continue;
        }
        let recorded = ledger
            .iter()
            .find(|entry| entry.label == *label)
            .filter(|entry| entry.revision == Some(super::SCIP_IMPORT_REVISION))
            .and_then(|entry| entry.input_digest.as_ref());
        let why = match recorded {
            None => Why::NotRecorded,
            Some(digest) if digests.get(*label) != Some(digest) => Why::FilesChanged,
            Some(_) => continue,
        };
        found.languages.extend(languages.iter().cloned());
        found.indexers.push(BehindIndexer {
            label,
            languages,
            why,
        });
    }
    found.languages.sort_unstable();
    found
}
