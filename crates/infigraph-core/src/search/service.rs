//! Shared symbol search execution. Daemon clients send a query and receive
//! rendered matches; project rows, BM25 and vectors stay in the serving process.

use super::{find_containing_symbol, BM25Index};
use crate::embed;
use crate::graph::symbol_text;
use crate::idle_cache::IdleCache;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub type SearchData = (Vec<Vec<String>>, Vec<(String, Vec<f32>)>);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SearchMode {
    Unified,
    Symbols,
    Semantic,
    Context,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    pub mode: SearchMode,
    pub query: String,
    pub limit: usize,
    pub kind: Option<String>,
    pub file_pattern: Option<String>,
    pub regex: bool,
    /// The caller asked for everything: match lines are not held to
    /// [`crate::search::MATCH_LINES_CHAR_BUDGET`].
    #[serde(default)]
    pub detail: bool,
}

impl SearchRequest {
    pub fn from_args(mode: SearchMode, args: &Value) -> Result<Self> {
        Ok(Self {
            mode,
            query: args
                .get("query")
                .and_then(Value::as_str)
                .context("missing 'query'")?
                .into(),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(if mode == SearchMode::Unified { 20 } else { 10 })
                as usize,
            kind: args
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_lowercase),
            file_pattern: args
                .get("file_pattern")
                .and_then(Value::as_str)
                .map(str::to_owned),
            regex: args.get("regex").and_then(Value::as_bool).unwrap_or(false),
            detail: args.get("detail").and_then(Value::as_bool).unwrap_or(false),
        })
    }
    fn args(&self) -> Value {
        serde_json::json!({"query":self.query,"limit":self.limit,"kind":self.kind,
            "file_pattern":self.file_pattern,"regex":self.regex,"detail":self.detail})
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchReply {
    pub text: String,
    pub postlude: bool,
    pub staleness: Option<String>,
    /// Identifies the shared cache build, for lifecycle diagnostics.
    pub cache_generation: u64,
    pub matches: Vec<ContextMatch>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct CacheKey {
    root: PathBuf,
    source: usize,
    generation: i64,
    remote: bool,
    revision: Vec<Option<(u64, SystemTime)>>,
}
impl CacheKey {
    pub fn local(root: &Path, source: usize, generation: i64) -> Self {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        // The graph's files are at its place; the vectors are the checkout's.
        let dir = root.join(".infigraph");
        let graph_dir = crate::place::store_dir(&root);
        let stem = crate::graph::names::STEM;
        let revision = [
            graph_dir.join(stem),
            graph_dir.join(format!("{stem}.wal")),
            dir.join("embeddings.bin"),
            // A small embeddings update writes here and leaves
            // `embeddings.bin` alone (`embed::delta`).
            dir.join("embeddings.bin.delta"),
        ]
        .iter()
        .map(|path| {
            std::fs::metadata(path)
                .ok()
                .map(|m| (m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
        })
        .collect();
        Self {
            root,
            source,
            generation,
            remote: false,
            revision,
        }
    }
    pub fn remote(root: &Path, revision: SystemTime) -> Self {
        Self {
            root: root.to_path_buf(),
            source: 0,
            generation: 0,
            remote: true,
            revision: vec![Some((0, revision))],
        }
    }
}
struct SearchContext {
    key: CacheKey,
    data: CachedSearchData,
    build: u64,
}
#[derive(Clone)]
struct CachedSearchData {
    rows: Arc<Vec<Vec<String>>>,
    bm25: Arc<BM25Index>,
    docs: Arc<Vec<(String, String)>>,
    symbol_embeddings: Arc<Vec<(String, Vec<f32>)>>,
}
static CACHE: OnceLock<Mutex<IdleCache<SearchContext>>> = OnceLock::new();
static BUILD: Mutex<()> = Mutex::new(());
static BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn cache() -> &'static Mutex<IdleCache<SearchContext>> {
    CACHE.get_or_init(|| Mutex::new(IdleCache::default()))
}
pub fn drop_cache() {
    let removed = cache().lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(removed);
}
pub fn evict_idle(timeout: Duration) -> bool {
    crate::idle_cache::evict_idle(cache(), timeout)
}

/// The daemon's cache policy is independent of its process idle-exit policy.
/// Last-client release wins over the cache TTL; a query owns its cloned data
/// until it completes, and the read service counts active requests separately.
pub fn maintain_caches(timeout: Duration, no_clients_or_reads: bool) -> usize {
    if no_clients_or_reads {
        usize::from(crate::idle_cache::clear(cache())) + embed::clear_unused_caches()
    } else {
        usize::from(evict_idle(timeout)) + embed::evict_idle_caches(timeout)
    }
}
fn cached(key: &CacheKey) -> Option<(CachedSearchData, u64)> {
    if !key.remote && graph_needs_recovery(&crate::place::store_dir(&key.root)) {
        return None;
    }
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_if(|c| c.key == *key)
        .map(|c| (c.data.clone(), c.build))
}
fn get_or_build(
    key: CacheKey,
    load: impl FnOnce() -> Result<(SearchData, bool)>,
) -> Result<(CachedSearchData, u64)> {
    if let Some(found) = cached(&key) {
        return Ok(found);
    }
    // Single flight: simultaneous clients reuse the first build, without
    // holding the cache mutex while graph reads and vector loading run.
    let _build = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = cached(&key) {
        return Ok(found);
    }
    let ((rows, embeddings), cacheable) = load()?;
    let docs = build_docs_from_rows(&rows);
    let data = CachedSearchData {
        bm25: Arc::new(BM25Index::build(docs.clone())),
        rows: Arc::new(rows),
        docs: Arc::new(docs),
        symbol_embeddings: Arc::new(embeddings),
    };
    let build = BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if cacheable {
        cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(SearchContext {
                key,
                data: data.clone(),
                build,
            });
        eprintln!(
            "[search-cache] build {build}: {} symbol rows",
            data.rows.len()
        );
    }
    Ok((data, build))
}
pub fn execute(
    key: CacheKey,
    request: &SearchRequest,
    load: impl FnOnce() -> Result<(SearchData, bool)>,
) -> Result<SearchReply> {
    let path = key.root.to_string_lossy().into_owned();
    let (ctx, build) = get_or_build(key, load)?;
    let postlude = request.mode == SearchMode::Unified
        && !ctx.rows.is_empty()
        && request
            .kind
            .as_ref()
            .is_none_or(|k| ctx.rows.iter().any(|r| r[2].eq_ignore_ascii_case(k)));
    let rows = postlude.then(|| Arc::clone(&ctx.rows));
    let args = request.args();
    let mut matches = Vec::new();
    let text = match request.mode {
        SearchMode::Unified => render_unified(&args, ctx, &path)?,
        SearchMode::Symbols => render_search_symbols(&args, ctx, &path)?,
        SearchMode::Semantic => render_semantic_search(&args, ctx, &path)?,
        SearchMode::Context => {
            matches = context_matches(&ctx, &request.query, &path, request.limit)?;
            String::new()
        }
    };
    // After the render: the banner is about this answer, so it needs it.
    let staleness = rows.and_then(|rows| {
        staleness_banner_for(Path::new(&path), &rows, |changed| {
            changed_file_in_scope(changed, &text, request)
        })
    });
    Ok(SearchReply {
        text,
        postlude,
        staleness,
        cache_generation: build,
        matches,
    })
}
fn build_docs_from_rows(rows: &[Vec<String>]) -> Vec<(String, String)> {
    rows.iter()
        .map(|row| {
            let id = row[0].clone();
            let text = if row.get(4).is_some_and(|s| !s.is_empty()) {
                format!("{} {}: {}", row[2], row[1], row[4])
            } else {
                format!("{} {}", row[2], row[1])
            };
            (id, text)
        })
        .collect()
}

/// Cheap health check consulted before trusting a warm search-cache hit.
/// The cache key is `embeddings.bin`'s mtime, which a daemon crash or a
/// dead-holder WAL on the *graph* database does not touch -- without this,
/// a warm cache could silently keep serving stale data forever and never
/// execute `open_read_only_or_degrade`, so no quarantine or recovery
/// sentinel would ever get created (R3.1.4 adversarial review finding).
/// Mirrors the same dead-holder-WAL and crash-loop signals
/// `GraphStore::open_read_only_or_degrade` checks on a miss, without
/// opening the database itself.
fn graph_needs_recovery(infigraph_dir: &std::path::Path) -> bool {
    if crate::recovery::crash_loop_detected(infigraph_dir).is_some() {
        return true;
    }
    let graph_path = infigraph_dir.join(crate::graph::names::STEM);
    let lock_path = crate::graph::db_lock_path(&graph_path);
    crate::graph::unclean_shutdown_wal_holder(&graph_path, &lock_path).is_some()
}

pub fn data_from_rows(
    root: &Path,
    rows: Vec<Vec<String>>,
    generation: Option<i64>,
) -> Result<SearchData> {
    let docs = build_docs_from_rows(&rows);
    let embedder = embed::best_embedder();
    let emb_path = root.join(".infigraph").join("embeddings.bin");
    let ignored = crate::ignore_rules::VectorIgnore::load(root);
    let unvectored: std::collections::HashSet<&str> = rows
        .iter()
        .filter(|row| ignored.skips(row.get(3).map_or("", String::as_str)))
        .map(|row| row[0].as_str())
        .collect();
    let embeddings_map: HashMap<String, Vec<f32>> = if emb_path.exists() {
        // R3.3.3: warn (don't block or auto-rebuild) when embeddings.bin
        // was built from a graph generation older than the live one --
        // search still serves what's on disk, but the operator gets a
        // signal that a reindex would refresh semantic ranking.
        if let (Ok(current_gen), Some(recorded_gen)) = (
            generation.ok_or_else(|| anyhow::anyhow!("generation unavailable")),
            embed::read_generation_marker(&emb_path),
        ) {
            if current_gen > 0 && recorded_gen < current_gen {
                eprintln!(
                    "[search] warn: embeddings.bin was built from graph generation \
                     {recorded_gen}, but the graph is now at generation {current_gen} -- \
                     semantic ranking may be stale until the next reindex rebuilds it"
                );
            }
        }
        embed::load_embeddings_cached(&emb_path)?
            .into_iter()
            .collect()
    } else {
        HashMap::new()
    };

    let symbol_embeddings: Vec<(String, Vec<f32>)> = docs
        .iter()
        .filter(|(id, _)| !unvectored.contains(id.as_str()))
        .filter_map(|(id, text)| {
            embeddings_map
                .get(id)
                .cloned()
                .or_else(|| embedder.embed(text).ok())
                .map(|emb| (id.clone(), emb))
        })
        .collect();

    drop(unvectored);
    Ok((rows, symbol_embeddings))
}

fn render_unified(args: &Value, ctx: CachedSearchData, path: &str) -> Result<String> {
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .context("missing 'query'")?;
    let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(20) as usize;
    let kind_filter = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::to_lowercase);
    let file_pattern = args.get("file_pattern").and_then(|f| f.as_str());
    let use_regex = args.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);

    let rows = ctx.rows;
    if rows.is_empty() {
        return Ok("No symbols indexed. Run index_project first.".to_string());
    }

    let filtered_rows: Vec<&Vec<String>> = match &kind_filter {
        Some(k) => rows
            .iter()
            .filter(|row| row[2].to_lowercase() == *k)
            .collect(),
        None => rows.iter().collect(),
    };

    if filtered_rows.is_empty() {
        return Ok(format!(
            "No symbols found with kind '{}'.",
            kind_filter.unwrap_or_default()
        ));
    }

    let filtered_bm25;
    let filtered_docs;
    let (bm25_ref, docs_ref): (&BM25Index, &[(String, String)]) = if kind_filter.is_some() {
        filtered_docs = build_docs_from_rows(
            &filtered_rows
                .iter()
                .map(|r| (*r).clone())
                .collect::<Vec<_>>(),
        );
        filtered_bm25 = BM25Index::build(filtered_docs.clone());
        (&filtered_bm25, &filtered_docs)
    } else {
        (&ctx.bm25, &ctx.docs)
    };

    let embedder = embed::best_embedder();

    let filtered_symbol_embeddings;
    let symbol_embeddings_ref: &[(String, Vec<f32>)] = if kind_filter.is_some() {
        let ids: std::collections::HashSet<&str> =
            docs_ref.iter().map(|(id, _)| id.as_str()).collect();
        filtered_symbol_embeddings = ctx
            .symbol_embeddings
            .iter()
            .filter(|(id, _)| ids.contains(id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        &filtered_symbol_embeddings
    } else {
        &ctx.symbol_embeddings
    };

    // Compute raw scores once, blend with both alphas
    let oversample = limit * 2;
    let is_remote = crate::daemon::lifecycle::is_remote_backend();
    let tg_dir = PathBuf::from(path).join(".infigraph");
    let hnsw_path = tg_dir.join("hnsw_index.usearch");
    let emb_path = tg_dir.join("embeddings.bin");
    let (hnsw_opt, emb_opt): (Option<&std::path::Path>, Option<&std::path::Path>) = if is_remote {
        (None, None)
    } else {
        (Some(hnsw_path.as_path()), Some(emb_path.as_path()))
    };
    let raw = crate::search::compute_raw_scores(
        query,
        bm25_ref,
        embedder.as_ref(),
        symbol_embeddings_ref,
        oversample,
        hnsw_opt,
        emb_opt,
    )?;

    let mut symbol_results = blended_scores(&raw, limit);

    // Run grep search
    let root = PathBuf::from(path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(path));
    let grep_pattern = if use_regex {
        query.to_string()
    } else {
        query
            .chars()
            .flat_map(|c| {
                if r"\.+*?()|[]{}^$-".contains(c) {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
    };
    let grep_results =
        crate::search::grep_search(&root, &grep_pattern, file_pattern, TEXT_MATCH_CAP)
            .unwrap_or_default();
    let text_hits = attribute_text_hits(&rows, &grep_results);

    // Auto-escalate if results are weak
    let top_score = symbol_results.first().map(|r| r.score).unwrap_or(0.0);
    if (top_score < 0.4 || symbol_results.len() < 3) && limit < 100 {
        let esc_limit = (limit * 3).min(100);
        let esc_oversample = esc_limit * 2;
        let raw2 = crate::search::compute_raw_scores(
            query,
            bm25_ref,
            embedder.as_ref(),
            symbol_embeddings_ref,
            esc_oversample,
            hnsw_opt,
            emb_opt,
        )?;
        symbol_results = merge_ranked(
            symbol_results
                .into_iter()
                .chain(blended_scores(&raw2, esc_limit)),
        );
    }

    let symbol_results =
        rank_with_text_hits(symbol_results, &text_hits, &rows, query, limit, use_regex);

    // Build row lookup
    let row_map: std::collections::HashMap<&str, &Vec<String>> =
        rows.iter().map(|row| (row[0].as_str(), row)).collect();

    // Format output
    let text_count = if grep_results.len() >= TEXT_MATCH_CAP {
        format!("{TEXT_MATCH_CAP}+")
    } else {
        text_hits.len().to_string()
    };
    let mut out = format!(
        "Search: '{}' ({} symbol results, {} text matches)\n\n",
        query,
        symbol_results.len(),
        text_count
    );

    for r in &symbol_results {
        if let Some(row) = row_map.get(r.symbol_id.as_str()) {
            out.push_str(&hit_line(row, r.score));
            out.push('\n');
            if let Some(doc) = row.get(4).filter(|s| !s.is_empty()) {
                let preview: String = doc.chars().take(120).collect();
                out.push_str(&format!("       \"{}\"\n", preview));
            }
        }
    }

    let detail = args
        .get("detail")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    out.push_str(&render_text_matches(
        &text_hits,
        &rows,
        text_matches_shown(limit, use_regex),
        (!detail).then_some(crate::search::MATCH_LINES_CHAR_BUDGET),
    ));

    Ok(out)
}

/// A search hit: the symbol of `row` (id, name, kind, file, docstring, first
/// line, last line), then its score.
pub fn hit_line(row: &[String], score: f32) -> String {
    let field = |i: usize| row.get(i).map(String::as_str).unwrap_or("");
    let line = |i: usize| field(i).parse().unwrap_or(0);
    symbol_text::with_extra(
        &symbol_text::symbol_line(field(2), field(0), line(5), line(6)),
        &format!("score {score:.3}"),
    )
}

/// Most lines one search collects from its text leg. Far above any display
/// `limit` on purpose: the header's count has to be honest, and hits are
/// ranked before they are cut for display, not cut first in whatever order
/// the directory walk found them (#167).
const TEXT_MATCH_CAP: usize = 500;

/// A text-search hit and the symbol it falls inside, if any.
struct TextHit<'a> {
    hit: &'a crate::search::GrepMatch,
    symbol: Option<&'a str>,
}

/// Attribute each hit to the narrowest symbol containing it.
///
/// `Module` symbols are left out: every line of a file sits inside its
/// whole-file module, so attributing to one would make every hit belong to a
/// symbol nobody searched for -- which is how nearly every hit used to be
/// classed as "inside a symbol" and then dropped (#167). A line inside no
/// narrower symbol is a plain text match.
fn attribute_text_hits<'a>(
    rows: &'a [Vec<String>],
    hits: &'a [crate::search::GrepMatch],
) -> Vec<TextHit<'a>> {
    let intervals: Vec<(&str, usize, usize, &str)> = rows
        .iter()
        .filter(|row| !row[2].eq_ignore_ascii_case("module"))
        .filter_map(|row| {
            let start: usize = row.get(5)?.parse().ok()?;
            let end: usize = row.get(6)?.parse().ok()?;
            Some((row[3].as_str(), start, end, row[0].as_str()))
        })
        .collect();
    hits.iter()
        .map(|hit| TextHit {
            hit,
            symbol: find_containing_symbol(&intervals, &hit.file, hit.line_number),
        })
        .collect()
}

/// Order the symbol results, putting symbols that contain a text hit first,
/// then truncate to `limit`.
///
/// A literal the caller typed that actually occurs is stronger evidence than
/// any semantic neighbour, so its symbols lead -- and are added when they did
/// not rank at all (at score 1.0, since the match is exact). For a plain query
/// only while the literal is specific: more hits than `limit` means something
/// like `error`, and promoting those would evict every semantic result. Such
/// hits are still listed by [`render_text_matches`], just not ranked. A
/// `regex` search is the caller asking for the text itself, so it always
/// ranks its hits first.
fn rank_with_text_hits(
    mut results: Vec<crate::search::SearchResult>,
    hits: &[TextHit<'_>],
    rows: &[Vec<String>],
    query: &str,
    limit: usize,
    regex: bool,
) -> Vec<crate::search::SearchResult> {
    let mut ranked = Vec::new();
    if regex || hits.len() <= limit {
        let mut seen = std::collections::HashSet::new();
        for id in hits.iter().filter_map(|h| h.symbol) {
            if !seen.insert(id) {
                continue;
            }
            if let Some(pos) = results.iter().position(|r| r.symbol_id == id) {
                ranked.push(results.remove(pos));
            } else if let Some(row) = rows.iter().find(|row| row[0] == id) {
                ranked.push(crate::search::SearchResult {
                    symbol_id: row[0].clone(),
                    name: row[1].clone(),
                    kind: row[2].clone(),
                    file: row[3].clone(),
                    score: 1.0,
                    bm25_score: 0.0,
                    vector_score: 0.0,
                    docstring: row.get(4).filter(|d| !d.is_empty()).cloned(),
                });
            }
        }
    }
    ranked.extend(results);
    if !regex {
        lead_with_exact_names(&mut ranked, rows, query);
    }
    ranked.truncate(limit);
    ranked
}

/// Puts the symbols whose name is the whole query first, ahead of every
/// literal hit and semantic neighbour, and adds one that did not rank at all.
/// A name typed in full is the strongest evidence a query can carry: without
/// this, `record_or_write` came back behind `write` whenever its name occurred
/// on more lines than `limit`, because only a specific literal is promoted.
fn lead_with_exact_names(
    ranked: &mut Vec<crate::search::SearchResult>,
    rows: &[Vec<String>],
    query: &str,
) {
    let query = query.trim();
    let mut named: Vec<crate::search::SearchResult> = Vec::new();
    for row in rows
        .iter()
        .filter(|row| row[1] == query && !row[2].eq_ignore_ascii_case("module"))
    {
        match ranked.iter().position(|r| r.symbol_id == row[0]) {
            Some(pos) => named.push(ranked.remove(pos)),
            None => named.push(crate::search::SearchResult {
                symbol_id: row[0].clone(),
                name: row[1].clone(),
                kind: row[2].clone(),
                file: row[3].clone(),
                score: 1.0,
                bm25_score: 0.0,
                vector_score: 0.0,
                docstring: row.get(4).filter(|d| !d.is_empty()).cloned(),
            }),
        }
    }
    ranked.splice(0..0, named);
}

/// How many text matches a search lists: every one it collected for a `regex`
/// search, the first `limit` otherwise.
///
/// `regex: true` is how a caller enumerates -- every call site before a
/// rename -- and cutting that at `limit` (which also sizes the symbol list)
/// would send them to `search_code` for the rest. A plain query wants the
/// best few lines alongside its symbols, not a wall of them.
fn text_matches_shown(limit: usize, regex: bool) -> usize {
    if regex {
        TEXT_MATCH_CAP
    } else {
        limit
    }
}

/// The `Text matches:` section: every hit up to `limit`, each naming the symbol
/// it falls in. With a `budget`, lines stop once they fill that many
/// characters and the rest are counted per file (`unlisted_matches_note`).
///
/// One section rather than a `grep:` line under each symbol: search output is
/// compressed at `Summary`, and `compress_search` keeps this section but drops
/// indented lines, so per-symbol lines vanished for exactly the callers who
/// most needed them.
fn render_text_matches(
    hits: &[TextHit<'_>],
    rows: &[Vec<String>],
    limit: usize,
    budget: Option<usize>,
) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let names: std::collections::HashMap<&str, &str> = hits
        .iter()
        .filter_map(|h| h.symbol)
        .filter_map(|id| {
            let row = rows.iter().find(|row| row[0] == id)?;
            Some((id, row[1].as_str()))
        })
        .collect();
    let mut out = String::from("\n---\nText matches:\n");
    let window = &hits[..hits.len().min(limit)];
    let lines = window.iter().map(|h| {
        let mut line = format!(
            "{}:{}: {}",
            h.hit.file,
            h.hit.line_number,
            crate::search::clip_match_line(h.hit.line_text.trim())
        );
        if let Some(name) = h.symbol.and_then(|id| names.get(id)) {
            line.push_str(&format!("  (in {name})"));
        }
        line.push('\n');
        line
    });
    let listed = crate::search::push_match_lines(&mut out, lines, budget);
    if listed < window.len() {
        // Cut by size: every match not listed is still counted, per file.
        let files: Vec<&str> = hits[listed..].iter().map(|h| h.hit.file.as_str()).collect();
        out.push_str(&crate::search::unlisted_matches_note(&files));
    } else if hits.len() > limit {
        out.push_str(&format!(
            "  ... ({} more text matches)\n",
            hits.len() - limit
        ));
    }
    out
}

/// One-line warning when the project's persistent dirty set (R3.3.5) says
/// edits are awaiting reindex; `None` when everything known is drained.
/// `indexed` is the search's own symbol rows (file in column 3).
///
/// A mark for a file that is on neither disk nor in those rows has no work
/// behind it (#189): a create-then-delete FSEvents coalesced, typically an
/// editor's temp file. Nothing can make a search result stale on its
/// account, and the drain the banner promises will never come for it --
/// the periodic sweep retires it instead -- so it is left out. A vanished
/// file whose symbols are still indexed is kept: that is genuine
/// staleness, search can still return it. The lookup runs only when some
/// pending path is missing from disk, so a search pays nothing for it in
/// the common case.
#[cfg(test)]
fn staleness_banner(root: &std::path::Path, indexed: &[Vec<String>]) -> Option<String> {
    staleness_banner_for(root, indexed, |_| true)
}

/// Whether a file changed since the last index can make this answer stale.
///
/// It can when the answer shows it: a symbol's lines or a match's enclosing
/// symbol come from the index. A changed file the answer does not show
/// matters only for what the index has not seen yet. A `regex` search has
/// nothing of that kind (its matches are read from disk, so a changed file
/// with a match is always shown). A plain search may be missing a new symbol,
/// so a changed file also counts when it is where the caller is looking:
/// anywhere with no `file_pattern`, inside it otherwise.
fn changed_file_in_scope(changed: &str, answer: &str, request: &SearchRequest) -> bool {
    if mentions_path(answer, changed) {
        return true;
    }
    if request.regex {
        return false;
    }
    match request.file_pattern.as_deref() {
        None | Some("") => true,
        Some(pattern) => glob::Pattern::new(pattern).map_or(true, |glob| {
            glob.matches(changed) || {
                // A changed directory: in scope when the pattern looks inside
                // it or it lies under the pattern's literal start.
                let literal = pattern.split(['*', '?', '[']).next().unwrap_or("");
                !literal.is_empty()
                    && (literal.starts_with(changed) || changed.starts_with(literal))
            }
        }),
    }
}

/// Whether `text` names the path `path`, or a path under it, as a whole path
/// (`a.py` is not named by `data.py`).
fn mentions_path(text: &str, path: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
    text.match_indices(path).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + path.len()..].chars().next();
        !before.is_some_and(part) && !after.is_some_and(|c| part(c) && c != '/')
    })
}

/// [`staleness_banner`] over the changed files `in_scope` accepts. The
/// BLOCKED form ignores `in_scope`: a wedged index is news for every search.
fn staleness_banner_for(
    root: &std::path::Path,
    indexed: &[Vec<String>],
    in_scope: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut pending: Vec<String> = crate::dirty::pending_dirty(&root.join(".infigraph"))
        .ok()?
        .into_iter()
        .collect();
    if pending.iter().any(|rel| !root.join(rel).exists()) {
        let in_index: std::collections::HashSet<&str> = indexed
            .iter()
            .filter_map(|row| row.get(3))
            .map(String::as_str)
            .collect();
        pending.retain(|rel| root.join(rel).exists() || in_index.contains(rel.as_str()));
    }
    if pending.is_empty() {
        return None;
    }
    let listing = |names: &[&str]| {
        let sample = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
        let more = if names.len() > 3 { ", ..." } else { "" };
        (sample, more)
    };
    let mut names: Vec<&str> = pending.iter().map(String::as_str).collect();
    names.sort_unstable();
    let (sample, more) = listing(&names);

    // #153: distinguish "behind" from "blocked". Once the runaway-growth
    // breaker latches, every write path refuses, so the watcher will never
    // drain these -- promising that it will is the line that let this repo
    // sit wedged for hours with no other user-visible symptom. Reuses
    // doctor's own check rather than re-deriving the condition here.
    if crate::doctor::check_one_growth_breaker(root)
        .is_some_and(|c| c.status == crate::doctor::CheckStatus::Fail)
    {
        return Some(format!(
            "indexing is BLOCKED -- {} file(s) changed since the last index ({sample}{more}), \
             and the runaway-growth breaker is refusing every write, so the watcher cannot \
             drain them. Run `infigraph rebuild` to rebuild and unblock; `infigraph \
             doctor` has the details.",
            names.len()
        ));
    }

    names.retain(|name| in_scope(name));
    if names.is_empty() {
        return None;
    }
    let (sample, more) = listing(&names);
    Some(format!(
        "results may be stale -- {} file(s) changed since the last index ({sample}{more}); \
         the watcher drains these shortly, or run index_project to force it",
        names.len()
    ))
}

fn render_search_symbols(args: &Value, ctx: CachedSearchData, path: &str) -> Result<String> {
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .context("missing 'query'")?;
    let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(10) as usize;
    let rows = ctx.rows;

    if rows.is_empty() {
        return Ok("No symbols indexed. Run index_project first.".to_string());
    }

    let embedder = embed::best_embedder();

    let (hnsw_path, emb_path) = if crate::daemon::lifecycle::is_remote_backend() {
        (None, None)
    } else {
        let tg_dir = PathBuf::from(path).join(".infigraph");
        (
            Some(tg_dir.join("hnsw_index.usearch")),
            Some(tg_dir.join("embeddings.bin")),
        )
    };
    let results = crate::search::hybrid_search(
        query,
        &ctx.bm25,
        embedder.as_ref(),
        &ctx.symbol_embeddings,
        limit,
        0.3,
        hnsw_path.as_deref(),
        emb_path.as_deref(),
    )?;

    let mut out = String::new();
    for r in &results {
        if let Some(row) = rows.iter().find(|row| row[0] == r.symbol_id) {
            out.push_str(&hit_line(row, r.score));
            out.push('\n');
        }
    }
    if out.is_empty() {
        out = format!("No results for '{}'", query);
    }
    Ok(out)
}

fn render_semantic_search(args: &Value, ctx: CachedSearchData, path: &str) -> Result<String> {
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .context("missing 'query'")?;
    let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(10) as usize;
    let kind_filter = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::to_lowercase);
    let rows = ctx.rows;

    if rows.is_empty() {
        return Ok("No symbols indexed. Run index_project first.".to_string());
    }

    let filtered_rows: Vec<&Vec<String>> = match &kind_filter {
        Some(k) => rows
            .iter()
            .filter(|row| row[2].to_lowercase() == *k)
            .collect(),
        None => rows.iter().collect(),
    };

    if filtered_rows.is_empty() {
        return Ok(format!(
            "No symbols found with kind '{}'.",
            kind_filter.unwrap_or_default()
        ));
    }

    let filtered_bm25_sem;
    let filtered_docs_sem;
    let (bm25_ref_sem, docs_ref_sem): (&BM25Index, &[(String, String)]) = if kind_filter.is_some() {
        filtered_docs_sem = build_docs_from_rows(
            &filtered_rows
                .iter()
                .map(|r| (*r).clone())
                .collect::<Vec<_>>(),
        );
        filtered_bm25_sem = BM25Index::build(filtered_docs_sem.clone());
        (&filtered_bm25_sem, &filtered_docs_sem)
    } else {
        (&ctx.bm25, &ctx.docs)
    };

    let embedder = embed::best_embedder();

    let filtered_sym_emb_sem;
    let sym_emb_ref_sem: &[(String, Vec<f32>)] = if kind_filter.is_some() {
        let ids: std::collections::HashSet<&str> =
            docs_ref_sem.iter().map(|(id, _)| id.as_str()).collect();
        filtered_sym_emb_sem = ctx
            .symbol_embeddings
            .iter()
            .filter(|(id, _)| ids.contains(id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        &filtered_sym_emb_sem
    } else {
        &ctx.symbol_embeddings
    };

    let tg_dir = PathBuf::from(path).join(".infigraph");
    let hnsw_path = tg_dir.join("hnsw_index.usearch");
    let emb_path = tg_dir.join("embeddings.bin");
    let (hnsw_opt, emb_opt): (Option<&std::path::Path>, Option<&std::path::Path>) =
        if crate::daemon::lifecycle::is_remote_backend() {
            (None, None)
        } else {
            (Some(hnsw_path.as_path()), Some(emb_path.as_path()))
        };
    let results = crate::search::hybrid_search(
        query,
        bm25_ref_sem,
        embedder.as_ref(),
        sym_emb_ref_sem,
        limit,
        0.85,
        hnsw_opt,
        emb_opt,
    )?;

    let row_map: HashMap<&str, &Vec<String>> = filtered_rows
        .iter()
        .map(|row| (row[0].as_str(), *row))
        .collect();

    let mut out = format!("Semantic search: '{}'\n\n", query);
    for r in &results {
        if let Some(row) = row_map.get(r.symbol_id.as_str()) {
            let doc = row
                .get(4)
                .filter(|s| !s.is_empty())
                .map(|s| format!("\n     {}", s.chars().take(120).collect::<String>()))
                .unwrap_or_default();
            out.push_str(&format!("{}{}\n", hit_line(row, r.score), doc));
        }
    }
    if out.trim_end().ends_with('\'') {
        out.push_str("No results found.");
    }
    Ok(out)
}

#[cfg(test)]
mod staleness_banner_tests {
    use super::staleness_banner;

    /// #153 defect 2: a latched growth breaker means the watcher will never
    /// drain -- indexing is refused outright, not merely behind. Telling the
    /// caller "the watcher drains these shortly" is then actively wrong, and
    /// it was the only user-visible symptom while this repo sat wedged for
    /// hours on 2026-09-08.
    #[test]
    fn a_latched_growth_breaker_says_blocked_not_merely_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        // The ratio guard proper, not its `growth_min_bytes` floor.
        std::fs::write(ig.join("config.toml"), "[graph]\ngrowth_min_bytes = 0\n").unwrap();
        crate::dirty::mark_dirty(&ig, &["a.py".to_string()]).unwrap();

        // 20MB graph against a 1MB baseline: 20x, past the 10x default.
        std::fs::write(ig.join(crate::graph::names::STEM), vec![0u8; 20_000_000]).unwrap();
        std::fs::write(
            ig.join(crate::graph::names::HEALTH),
            r#"{"healthy_size_bytes": 1000000}"#,
        )
        .unwrap();

        let banner = staleness_banner(tmp.path(), &indexed(&["a.py"]))
            .expect("dirty files must still yield a banner");
        assert!(
            banner.to_lowercase().contains("blocked"),
            "must say indexing is blocked, not just stale: {banner}"
        );
        assert!(
            banner.contains("infigraph rebuild"),
            "must name the remedy that unblocks it: {banner}"
        );
        assert!(
            !banner.contains("drains these shortly"),
            "must not promise a drain that cannot happen: {banner}"
        );
    }

    #[test]
    fn changed_files_out_of_scope_yield_no_banner_and_are_left_out_of_the_count() {
        use super::staleness_banner_for;
        let tmp = marked(&["a.py", "docs/g.md"]);
        let rows = indexed(&["a.py", "docs/g.md"]);

        let banner = staleness_banner_for(tmp.path(), &rows, |f| f == "a.py").expect("a.py");
        assert!(banner.contains("1 file(s) changed"), "{banner}");
        assert!(
            banner.contains("a.py") && !banner.contains("docs/g.md"),
            "{banner}"
        );

        assert!(staleness_banner_for(tmp.path(), &rows, |_| false).is_none());
    }

    #[test]
    fn empty_or_absent_dirty_set_yields_no_banner() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(staleness_banner(tmp.path(), &[]).is_none());
    }

    #[test]
    fn pending_dirty_files_yield_a_banner_naming_count_and_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = tmp.path().join(".infigraph");
        // `mark_dirty` returns Ok WITHOUT recording anything when
        // `.infigraph/` is absent -- deliberately, so a watcher's last events
        // after a project is deleted cannot resurrect the root (#136). These
        // tests are about the banner, not that guard (which has its own test,
        // `dirty::mark_dirty_does_not_create_a_missing_infigraph_dir`), so the
        // directory has to exist or the mark below is a silent no-op and the
        // banner has nothing to report.
        std::fs::create_dir_all(&ig).unwrap();
        crate::dirty::mark_dirty(
            &ig,
            &[
                "a.py".to_string(),
                "b.py".to_string(),
                "c.py".to_string(),
                "d.py".to_string(),
            ],
        )
        .unwrap();

        let banner = staleness_banner(tmp.path(), &indexed(&["a.py", "b.py", "c.py", "d.py"]))
            .expect("4 pending files must warn");
        assert!(banner.contains("4 file(s)"), "{banner}");
        assert!(
            banner.contains("a.py"),
            "sorted sample must start at a.py: {banner}"
        );
        assert!(
            banner.contains("..."),
            "overflow marker for >3 files: {banner}"
        );
    }

    #[test]
    fn banner_clears_once_the_dirty_set_is_drained() {
        let tmp = tempfile::tempdir().unwrap();
        let ig = tmp.path().join(".infigraph");
        // Must exist before marking -- see the note in the test above.
        std::fs::create_dir_all(&ig).unwrap();
        crate::dirty::mark_dirty(&ig, &["a.py".to_string()]).unwrap();
        assert!(staleness_banner(tmp.path(), &indexed(&["a.py"])).is_some());
        crate::dirty::clear_dirty(&ig, &["a.py".to_string()]).unwrap();
        assert!(
            staleness_banner(tmp.path(), &indexed(&["a.py"])).is_none(),
            "a drained dirty set must stop warning"
        );
    }

    /// Symbol rows naming `files`, in the search's column layout (file in 3).
    fn indexed(files: &[&str]) -> Vec<Vec<String>> {
        files
            .iter()
            .map(|f| {
                vec![
                    format!("{f}::sym"),
                    "sym".into(),
                    "Function".into(),
                    f.to_string(),
                ]
            })
            .collect()
    }

    fn marked(files: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let ig = tmp.path().join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        crate::dirty::mark_dirty(&ig, &files).unwrap();
        tmp
    }

    /// #189: a mark for a file on neither disk nor in the index -- an
    /// editor's temp file whose delete FSEvents coalesced away -- has no work
    /// behind it, so it promises no drain.
    #[test]
    fn a_mark_on_neither_disk_nor_the_index_yields_no_banner() {
        let tmp = marked(&[".!12647!Cargo.toml"]);
        assert!(staleness_banner(tmp.path(), &indexed(&["src/lib.rs"])).is_none());
    }

    /// A new file awaiting its first index is on disk but not yet in the
    /// index: real pending work.
    #[test]
    fn a_new_file_awaiting_its_first_index_still_warns() {
        let tmp = marked(&["new.py"]);
        std::fs::write(tmp.path().join("new.py"), "def f(): pass\n").unwrap();
        let banner = staleness_banner(tmp.path(), &[]).expect("a new file is pending work");
        assert!(
            banner.contains("1 file(s)") && banner.contains("new.py"),
            "{banner}"
        );
    }

    /// Orphaned marks drop out of the count; real pending work stays.
    #[test]
    fn orphaned_marks_are_left_out_of_the_count() {
        let tmp = marked(&["gone.py", "deleted_but_indexed.py", "edited.py", "4913"]);
        std::fs::write(tmp.path().join("edited.py"), "x = 1\n").unwrap();
        let banner = staleness_banner(
            tmp.path(),
            &indexed(&["deleted_but_indexed.py", "edited.py"]),
        )
        .expect("two files are genuinely pending");
        assert!(banner.contains("2 file(s)"), "{banner}");
        assert!(
            !banner.contains("gone.py") && !banner.contains("4913"),
            "{banner}"
        );
    }
}

/// #167: `search`'s text matches were computed and then almost always
/// discarded -- a hit counted only if it fell outside every symbol (never,
/// given whole-file `Module` symbols), and a hit inside a symbol showed only
/// if that symbol had already ranked semantically.
#[cfg(test)]
mod text_match_tests {
    use super::{
        attribute_text_hits, changed_file_in_scope, rank_with_text_hits, render_text_matches,
        text_matches_shown, SearchMode, SearchRequest, TextHit, TEXT_MATCH_CAP,
    };
    use crate::search::{GrepMatch, SearchResult};

    /// A row as `get_or_build_search_ctx` produces it:
    /// `[id, name, kind, file, docstring, start_line, end_line]`.
    fn row(id: &str, kind: &str, file: &str, start: usize, end: usize) -> Vec<String> {
        let name = id.rsplit("::").next().unwrap();
        vec![
            id.into(),
            name.into(),
            kind.into(),
            file.into(),
            String::new(),
            start.to_string(),
            end.to_string(),
        ]
    }

    fn hit(file: &str, line: usize, text: &str) -> GrepMatch {
        GrepMatch {
            file: file.into(),
            line_number: line,
            line_text: text.into(),
        }
    }

    fn result(id: &str, score: f32) -> SearchResult {
        SearchResult {
            symbol_id: id.into(),
            name: id.into(),
            kind: "Function".into(),
            file: "x.rs".into(),
            score,
            bm25_score: 0.0,
            vector_score: 0.0,
            docstring: None,
        }
    }

    fn ids(results: &[SearchResult]) -> Vec<&str> {
        results.iter().map(|r| r.symbol_id.as_str()).collect()
    }

    /// Every line of a file sits inside its `Module` symbol, so the module
    /// can never be the answer -- the narrowest symbol around the line is.
    #[test]
    fn a_hit_belongs_to_the_innermost_symbol_not_the_whole_file_module() {
        let rows = vec![
            row("a.rs::crate", "Module", "a.rs", 0, 300),
            row("a.rs::Outer", "Class", "a.rs", 10, 200),
            row("a.rs::Outer::inner", "Method", "a.rs", 50, 60),
        ];
        let hits = vec![hit("a.rs", 55, "the literal")];
        let attributed = attribute_text_hits(&rows, &hits);
        assert_eq!(attributed[0].symbol, Some("a.rs::Outer::inner"));
    }

    #[test]
    fn a_hit_outside_every_narrower_symbol_is_a_plain_text_match() {
        let rows = vec![
            row("a.rs::crate", "Module", "a.rs", 0, 300),
            row("a.rs::f", "Function", "a.rs", 10, 20),
        ];
        let hits = vec![hit("a.rs", 3, "use the::literal;")];
        assert_eq!(attribute_text_hits(&rows, &hits)[0].symbol, None);
    }

    /// The reported case: the literal exists, but the function holding it did
    /// not rank semantically. It must now appear, ahead of the neighbours.
    #[test]
    fn a_specific_literal_pulls_its_unranked_symbol_into_the_results_first() {
        let rows = vec![
            row("d.rs::run_write_coordinator", "Function", "d.rs", 485, 1400),
            row("d.rs::COORDINATOR_TICK", "Variable", "d.rs", 31, 31),
        ];
        let hits = vec![hit("d.rs", 1134, "// Piggybacks on this loop's tick")];
        let semantic = vec![
            result("d.rs::COORDINATOR_TICK", 0.97),
            result("z.rs::other", 0.85),
        ];

        let ranked = rank_with_text_hits(
            semantic,
            &attribute_text_hits(&rows, &hits),
            &rows,
            "",
            5,
            false,
        );

        assert_eq!(
            ids(&ranked),
            [
                "d.rs::run_write_coordinator",
                "d.rs::COORDINATOR_TICK",
                "z.rs::other"
            ]
        );
    }

    #[test]
    fn a_symbol_already_ranked_is_moved_up_not_duplicated() {
        let rows = vec![row("a.rs::f", "Function", "a.rs", 1, 9)];
        let hits = vec![hit("a.rs", 4, "literal"), hit("a.rs", 5, "literal again")];
        let semantic = vec![result("b.rs::g", 0.9), result("a.rs::f", 0.6)];

        let ranked = rank_with_text_hits(
            semantic,
            &attribute_text_hits(&rows, &hits),
            &rows,
            "",
            5,
            false,
        );

        assert_eq!(ids(&ranked), ["a.rs::f", "b.rs::g"]);
    }

    /// The reported case: the query is a symbol's whole name, the symbol is in
    /// the index, and its name also appears on more lines than `limit` (call
    /// sites), so no text hit is promoted and the semantic neighbour `write`
    /// leads. A name typed in full is the strongest evidence there is.
    #[test]
    fn a_query_that_is_a_symbols_whole_name_ranks_that_symbol_first() {
        let rows = vec![
            row("w.rs::write", "Function", "w.rs", 1, 9),
            row("d.rs::record_or_write", "Function", "d.rs", 10, 40),
        ];
        let hits: Vec<GrepMatch> = (0..30)
            .map(|i| hit("c.rs", i + 1, "record_or_write(entry);"))
            .collect();
        let semantic = vec![result("w.rs::write", 0.97), result("z.rs::other", 0.85)];

        let ranked = rank_with_text_hits(
            semantic,
            &attribute_text_hits(&rows, &hits),
            &rows,
            "record_or_write",
            5,
            false,
        );

        assert_eq!(
            ids(&ranked)[0],
            "d.rs::record_or_write",
            "{:?}",
            ids(&ranked)
        );
    }

    /// A literal matching more lines than the caller asked for is not specific
    /// evidence (think `error`); promoting its symbols would evict every
    /// semantic result. Its lines are still listed, just not ranked.
    #[test]
    fn a_common_literal_leaves_the_semantic_order_alone() {
        let rows = vec![
            row("a.rs::f", "Function", "a.rs", 1, 9),
            row("a.rs::g", "Function", "a.rs", 10, 19),
        ];
        let hits = vec![
            hit("a.rs", 2, "error"),
            hit("a.rs", 11, "error"),
            hit("a.rs", 12, "error"),
        ];
        let semantic = vec![result("b.rs::best", 0.9), result("b.rs::next", 0.8)];

        let ranked = rank_with_text_hits(
            semantic,
            &attribute_text_hits(&rows, &hits),
            &rows,
            "",
            2,
            false,
        );

        assert_eq!(ids(&ranked), ["b.rs::best", "b.rs::next"]);
    }

    /// `regex: true` is the caller saying "I want the text", so the specificity
    /// guard above does not apply: a pattern matching 13 call sites must list
    /// their symbols, not semantic neighbours of the pattern's words.
    #[test]
    fn a_regex_search_ranks_its_hit_symbols_first_however_many_there_are() {
        let rows = vec![
            row("a.rs::f", "Function", "a.rs", 1, 9),
            row("a.rs::g", "Function", "a.rs", 10, 19),
        ];
        let hits = vec![
            hit("a.rs", 2, "x"),
            hit("a.rs", 11, "x"),
            hit("a.rs", 12, "x"),
        ];
        let semantic = vec![result("b.rs::best", 0.9), result("b.rs::next", 0.8)];

        let ranked = rank_with_text_hits(
            semantic,
            &attribute_text_hits(&rows, &hits),
            &rows,
            "",
            2,
            true,
        );

        assert_eq!(ids(&ranked), ["a.rs::f", "a.rs::g"]);
    }

    /// Search output is compressed at `Summary`, which strips indented lines
    /// under a symbol but keeps the `Text matches:` section -- so every hit,
    /// attributed or not, is rendered there, naming its symbol.
    #[test]
    fn every_hit_is_listed_in_the_text_matches_section_with_its_symbol() {
        let rows = vec![row("a.rs::f", "Function", "a.rs", 1, 9)];
        let hits = vec![hit("a.rs", 4, "  inside f  "), hit("b.rs", 7, "top level")];
        let attributed: Vec<TextHit> = attribute_text_hits(&rows, &hits);

        let section = render_text_matches(&attributed, &rows, 10, None);

        assert!(section.starts_with("\n---\nText matches:\n"), "{section}");
        assert!(section.contains("a.rs:4: inside f  (in f)"), "{section}");
        assert!(section.contains("b.rs:7: top level\n"), "{section}");
        assert!(!section.contains("grep:"), "{section}");
    }

    #[test]
    fn the_rendered_section_is_capped_at_the_limit_and_says_how_many_it_left_out() {
        let rows: Vec<Vec<String>> = Vec::new();
        let hits: Vec<GrepMatch> = (1..=5).map(|n| hit("a.rs", n, "x")).collect();
        let section = render_text_matches(&attribute_text_hits(&rows, &hits), &rows, 2, None);
        assert_eq!(section.matches("a.rs:").count(), 2, "{section}");
        assert!(section.contains("3 more"), "{section}");
    }

    /// `regex: true` is how a caller enumerates -- every call site before a
    /// rename -- so it lists every match the search collected, not the first
    /// `limit` (which also sizes the symbol list). That is what lets `search`
    /// stand in for `search_code` rather than send callers to a second tool.
    /// 500 lines of a common pattern ran to 60-80 KB, which an agent's
    /// context refuses whole. Past the budget the rest are counted per file,
    /// so the total is still honest and the caller sees where to narrow.
    #[test]
    fn past_the_size_budget_the_rest_are_counted_per_file_not_listed() {
        let rows: Vec<Vec<String>> = Vec::new();
        let mut hits: Vec<GrepMatch> = (1..=40).map(|n| hit("src/a.rs", n, "let x = 1;")).collect();
        hits.extend((1..=3).map(|n| hit("src/b.rs", n, "let x = 1;")));
        let attributed = attribute_text_hits(&rows, &hits);

        let section = render_text_matches(&attributed, &rows, TEXT_MATCH_CAP, Some(200));
        let listed = section.matches(": let x = 1;").count();
        assert!((1..43).contains(&listed), "{section}");
        assert!(
            section.contains(&format!("{} more text matches not listed", 43 - listed)),
            "{section}"
        );
        assert!(section.contains("    src/b.rs: 3\n"), "{section}");
        assert!(
            section.contains(&format!("    src/a.rs: {}\n", 40 - listed)),
            "{section}"
        );
        assert!(section.contains("detail=true"), "{section}");

        // No budget (`detail=true`): every line, no note.
        let all = render_text_matches(&attributed, &rows, TEXT_MATCH_CAP, None);
        assert_eq!(all.matches(": let x = 1;").count(), 43, "{all}");
        assert!(!all.contains("not listed"), "{all}");

        // The first line is listed however small the budget.
        let one = render_text_matches(&attributed, &rows, TEXT_MATCH_CAP, Some(1));
        assert_eq!(one.matches(": let x = 1;").count(), 1, "{one}");
        assert!(one.contains("42 more text matches not listed"), "{one}");
    }

    #[test]
    fn an_overlong_match_line_is_cut_and_marked() {
        let rows: Vec<Vec<String>> = Vec::new();
        let long = "x".repeat(crate::search::MATCH_LINE_MAX_CHARS + 50);
        let hits = vec![hit("min.js", 1, &long), hit("a.rs", 2, "short")];
        let section = render_text_matches(&attribute_text_hits(&rows, &hits), &rows, 10, None);
        let cut = "x".repeat(crate::search::MATCH_LINE_MAX_CHARS);
        assert!(
            section.contains(&format!("min.js:1: {cut} [line cut]\n")),
            "{section}"
        );
        assert!(section.contains("a.rs:2: short\n"), "{section}");
    }

    fn request(regex: bool, file_pattern: Option<&str>) -> SearchRequest {
        SearchRequest {
            mode: SearchMode::Unified,
            query: "q".into(),
            limit: 20,
            kind: None,
            file_pattern: file_pattern.map(str::to_owned),
            regex,
            detail: false,
        }
    }

    /// The banner is about this answer: a changed file counts when the answer
    /// shows it, or when the index may hold something new where the caller is
    /// looking.
    #[test]
    fn a_changed_file_is_in_scope_when_the_answer_shows_it_or_the_caller_looks_there() {
        let answer = "Function src/a.rs::f  L1-9  (score 1.000)\nsrc/data.py:3: x\n";

        // Shown in the answer: always.
        assert!(changed_file_in_scope(
            "src/a.rs",
            answer,
            &request(true, None)
        ));
        assert!(changed_file_in_scope("src", answer, &request(true, None)));
        // Not a whole-path match: `a.py` is not `data.py`.
        assert!(!changed_file_in_scope("a.py", answer, &request(true, None)));

        // A regex search reads its matches from disk: an unshown file adds nothing.
        assert!(!changed_file_in_scope(
            "docs/g.md",
            answer,
            &request(true, None)
        ));
        assert!(!changed_file_in_scope(
            "docs/g.md",
            answer,
            &request(true, Some("src/**"))
        ));

        // A plain search may be missing a new symbol where the caller looks.
        assert!(changed_file_in_scope(
            "docs/g.md",
            answer,
            &request(false, None)
        ));
        assert!(!changed_file_in_scope(
            "docs/g.md",
            answer,
            &request(false, Some("src/**"))
        ));
        assert!(changed_file_in_scope(
            "src/new.rs",
            answer,
            &request(false, Some("src/**"))
        ));
        assert!(changed_file_in_scope(
            "src/sub",
            answer,
            &request(false, Some("src/sub/**"))
        ));
        assert!(changed_file_in_scope(
            "src",
            answer,
            &request(false, Some("src/sub/*.rs"))
        ));
    }

    #[test]
    fn a_regex_search_lists_every_collected_match_and_a_plain_one_stops_at_the_limit() {
        assert_eq!(text_matches_shown(20, true), TEXT_MATCH_CAP);
        assert_eq!(text_matches_shown(20, false), 20);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSearchRequest {
    pub query: String,
    pub limit: usize,
    pub alpha: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSearchResult {
    pub chunk_id: String,
    pub doc_file: String,
    pub heading: Option<String>,
    pub text: String,
    pub score: f32,
    pub bm25_score: f32,
    pub vector_score: f32,
    pub start_offset: usize,
    pub end_offset: usize,
    pub page: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextMatch {
    pub result: super::SearchResult,
    pub row: Vec<String>,
}

fn context_matches(
    ctx: &CachedSearchData,
    query: &str,
    path: &str,
    limit: usize,
) -> Result<Vec<ContextMatch>> {
    if ctx.rows.is_empty() {
        return Ok(Vec::new());
    }
    let embedder = embed::best_embedder();
    let dir = Path::new(path).join(".infigraph");
    let local = !crate::daemon::lifecycle::is_remote_backend();
    let hnsw = dir.join("hnsw_index.usearch");
    let embeddings = dir.join("embeddings.bin");
    let raw = super::compute_raw_scores(
        query,
        &ctx.bm25,
        embedder.as_ref(),
        &ctx.symbol_embeddings,
        limit * 2,
        local.then_some(hnsw.as_path()),
        local.then_some(embeddings.as_path()),
    )?;
    let mut results = blended_scores(&raw, limit);
    results.truncate(limit);
    let rows: HashMap<&str, &Vec<String>> = ctx.rows.iter().map(|r| (r[0].as_str(), r)).collect();
    Ok(results
        .into_iter()
        .filter_map(|result| {
            rows.get(result.symbol_id.as_str()).map(|row| ContextMatch {
                result,
                row: (*row).clone(),
            })
        })
        .collect())
}

fn blended_scores(raw: &super::RawScores, limit: usize) -> Vec<super::SearchResult> {
    merge_ranked(
        super::combine_scores(raw, 0.3, limit)
            .into_iter()
            .chain(super::combine_scores(raw, 0.85, limit)),
    )
}
fn merge_ranked(
    results: impl IntoIterator<Item = super::SearchResult>,
) -> Vec<super::SearchResult> {
    let mut merged = HashMap::<String, super::SearchResult>::new();
    for result in results {
        merged
            .entry(result.symbol_id.clone())
            .and_modify(|existing| {
                if result.score > existing.score {
                    *existing = result.clone();
                }
            })
            .or_insert(result);
    }
    let mut results: Vec<_> = merged.into_values().collect();
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results
}

#[cfg(test)]
mod hit_line_tests {
    use super::hit_line;

    fn row(fields: &[&str]) -> Vec<String> {
        fields.iter().map(|f| f.to_string()).collect()
    }

    #[test]
    fn a_hit_is_its_symbol_then_its_score() {
        let hit = row(&[
            "src/a.rs::T::f",
            "f",
            "Method",
            "src/a.rs",
            "Does f.",
            "3",
            "9",
        ]);
        assert_eq!(
            hit_line(&hit, 0.8651),
            "Method src/a.rs::T::f  L3-9  (score 0.865)"
        );
    }

    #[test]
    fn a_hit_without_lines_has_none() {
        let no_end = row(&["src/a.rs::f", "f", "Function", "src/a.rs", "", "3", ""]);
        assert_eq!(
            hit_line(&no_end, 1.0),
            "Function src/a.rs::f  L3  (score 1.000)"
        );
        let short = row(&["src/a.rs::f", "f", "Function", "src/a.rs"]);
        assert_eq!(hit_line(&short, 1.0), "Function src/a.rs::f  (score 1.000)");
    }
}
