//! What an embeddings update reads from the graph.
//!
//! An update needs two things: which symbols exist, all of them, because a
//! vector whose symbol is gone is pruned whoever removed it; and the text of
//! the symbols it may embed. The text is most of the cost, and an update told
//! which files changed needs it for those files alone. So the ids are always
//! read whole and the text is read for the changed files, plus any symbol
//! that has no vector yet.
//!
//! The change list is therefore only a hint about which *texts* may have
//! moved. It is not trusted for what was deleted: a drain that removed a
//! directory names none of the files under it, and one that only removed
//! files runs no update at all, so its vectors are the next update's to prune.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;

use crate::graph::GraphBackend;
use crate::ignore_rules::VectorIgnore;

/// Past this many files the text of the whole graph is read instead: the
/// filter compares every symbol's file with every name in the list, so a long
/// list costs more than it saves.
const MAX_SCOPED_FILES: usize = 64;

/// The columns `rich_symbol_text_full` is built from, `s.file` fourth.
const TEXT_COLUMNS: &str =
    "s.id, s.name, s.kind, s.file, s.docstring, s.language, s.parameters, s.return_type";

/// One read of the graph's symbols, files under `[ignore] vector` left out.
pub struct Symbols {
    /// The id of every symbol that should have a vector.
    pub live: HashSet<String>,
    /// [`TEXT_COLUMNS`] of the symbols whose input may have changed.
    pub texts: Vec<Vec<String>>,
}

/// `[ignore] vector`, asked once per file: matching a path walks its parents
/// through every pattern, and a graph has dozens of symbols to a file.
struct Ignored {
    rules: VectorIgnore,
    by_file: HashMap<String, bool>,
}

impl Ignored {
    fn skips(&mut self, file: &str) -> bool {
        if let Some(known) = self.by_file.get(file) {
            return *known;
        }
        let skips = self.rules.skips(file);
        self.by_file.insert(file.to_string(), skips);
        skips
    }
}

/// Reads the symbols for an update scoped to `changed_files` (empty = every
/// symbol). `has_vector` says whether an id is already on disk.
pub fn symbols(
    backend: &dyn GraphBackend,
    root: &Path,
    changed_files: &[&str],
    has_vector: &dyn Fn(&str) -> bool,
) -> Result<Symbols> {
    let mut ignored = Ignored {
        rules: VectorIgnore::load(root),
        by_file: HashMap::new(),
    };
    if changed_files.is_empty() || changed_files.len() > MAX_SCOPED_FILES {
        return everything(backend, &mut ignored);
    }

    let mut wanted: HashSet<String> = changed_files.iter().map(|f| f.to_string()).collect();
    let mut live = HashSet::new();
    let in_view = backend.scope().holds("s");
    for row in backend.raw_query(&format!(
        "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.file"
    ))? {
        let Ok([id, file]) = <[String; 2]>::try_from(row) else {
            continue;
        };
        if ignored.skips(&file) {
            continue;
        }
        if !has_vector(&id) && !wanted.contains(&file) {
            wanted.insert(file);
        }
        live.insert(id);
    }
    // A name with a newline or a tab does not survive a Cypher literal.
    let unquotable = wanted
        .iter()
        .any(|f| crate::graph::store_util::has_control_whitespace(f));
    if wanted.len() > MAX_SCOPED_FILES || unquotable {
        return everything(backend, &mut ignored);
    }

    let files = wanted
        .iter()
        .map(|f| format!("'{}'", crate::escape_str(f)))
        .collect::<Vec<_>>()
        .join(", ");
    let mut texts = backend.raw_query(&format!(
        "MATCH (s:Symbol) WHERE s.file IN [{files}] AND {in_view} RETURN {TEXT_COLUMNS}"
    ))?;
    let changed: HashSet<&str> = changed_files.iter().copied().collect();
    texts.retain(|row| {
        !ignored.skips(file_of(row)) && (changed.contains(file_of(row)) || !has_vector(&row[0]))
    });
    // Two reads: a symbol written between them is in the second only, and is
    // as live as the rest.
    live.extend(texts.iter().map(|row| row[0].clone()));
    Ok(Symbols { live, texts })
}

fn everything(backend: &dyn GraphBackend, ignored: &mut Ignored) -> Result<Symbols> {
    let in_view = backend.scope().holds("s");
    let mut texts = backend.raw_query(&format!(
        "MATCH (s:Symbol) WHERE {in_view} RETURN {TEXT_COLUMNS}"
    ))?;
    texts.retain(|row| !ignored.skips(file_of(row)));
    let live = texts.iter().map(|row| row[0].clone()).collect();
    Ok(Symbols { live, texts })
}

fn file_of(row: &[String]) -> &str {
    row.get(3).map_or("", String::as_str)
}
