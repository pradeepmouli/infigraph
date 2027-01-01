use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};

use crate::byte_reader::ByteReader;
use crate::idle_cache::IdleCache;
use crate::model::Symbol;

pub mod delta;
pub mod scan;
pub use delta::DeltaPolicy;

/// Compute the sibling temp path for an atomic write: same directory as
/// `path`, with a process-unique `.tmp` suffix appended to the file name.
/// Same-directory placement is required for the subsequent `rename(2)` to
/// stay on one filesystem and be atomic; the pid component keeps concurrent
/// writers in different processes from clobbering each other's temp file
/// mid-write.
pub fn atomic_tmp_path(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("out");
    path.with_file_name(format!("{name}.{}.tmp", std::process::id()))
}

/// Write `buf` to `path` atomically via temp-file-then-rename: write to a
/// sibling `.tmp` file (see `atomic_tmp_path`), then `rename(2)` it into
/// place so readers never observe a partially-written file.
///
/// Callers that can't hand over a pre-built buffer — e.g. a third-party
/// library that writes directly to a path, like `usearch::Index::save` —
/// should call `atomic_tmp_path` themselves and perform the write + rename
/// manually instead of using this helper.
pub fn atomic_write(path: &Path, buf: &[u8]) -> Result<()> {
    let tmp_path = atomic_tmp_path(path);
    std::fs::write(&tmp_path, buf)
        .with_context(|| format!("write temp file {}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("atomically replace {}", path.display()))?;
    Ok(())
}

/// Companion-file suffix for recording which graph generation a sidecar was
/// built from (R3.3.3/docs/DESIGN-hardening.md §3.3.3). A companion file
/// rather than an in-band header field: `embeddings.bin`'s binary format is
/// shared across code-symbol search, docs search, and session memory (three
/// distinct crates/callers), so threading a new header field through it
/// would ripple across every reader/writer/test that touches the shared
/// format. A tiny sibling file gets the same functional outcome -- "does
/// this sidecar match the graph's current generation" -- without touching
/// that shared surface, and the same pattern is directly reusable for other
/// sidecars (`bm25_cache.bin`, `hnsw_index.usearch`) that have no header of
/// their own to extend at all.
const GENERATION_MARKER_SUFFIX: &str = ".generation";

/// The companion file of `sidecar_path` with `suffix` appended to its name:
/// the one place a marker's path is spelled.
fn marker_sibling(sidecar_path: &Path, suffix: &str) -> PathBuf {
    let name = sidecar_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar");
    sidecar_path.with_file_name(format!("{name}{suffix}"))
}

pub(crate) fn generation_marker_path(sidecar_path: &Path) -> PathBuf {
    marker_sibling(sidecar_path, GENERATION_MARKER_SUFFIX)
}

/// Record which graph generation `sidecar_path` was just built from.
/// `generation <= 0` (the sentinel `GraphBackend::current_ast_generation`
/// returns for "unsupported/unknown", e.g. remote/Neo4j or the daemon
/// client relay) is a deliberate no-op -- writing a marker for an unknown
/// generation would make a later real staleness check falsely conclude the
/// sidecar is behind every actual generation.
pub fn write_generation_marker(sidecar_path: &Path, generation: i64) -> Result<()> {
    if generation <= 0 {
        return Ok(());
    }
    atomic_write(
        &generation_marker_path(sidecar_path),
        &generation.to_le_bytes(),
    )
}

/// Moves the generation marker on a no-op update, where `embeddings.bin` keeps
/// its bytes. The marker is part of [`EmbStamp`], so a sidecar that reflects
/// the bytes must be re-stamped with the moved identity too: otherwise the
/// next real edit captures a prior stamp the sidecar never recorded and the
/// patch declines into a full rebuild (the 45-60s one-file updates in the
/// daemon log). A sidecar that did not reflect the bytes is left alone.
pub fn record_unchanged_generation(emb_path: &Path, index_path: &Path, generation: i64) {
    let before = EmbStamp::of(emb_path);
    let _ = write_generation_marker(emb_path, generation);
    let after = EmbStamp::of(emb_path);
    if after == before {
        return;
    }
    let meta_path = index_path.with_extension("meta");
    let Ok(bytes) = std::fs::read(&meta_path) else {
        return;
    };
    let Ok(sidecar) = read_sidecar(&bytes) else {
        return;
    };
    if sidecar.stamp != Some(before) {
        return;
    }
    let ids: Vec<&str> = sidecar.ids.iter().map(String::as_str).collect();
    let _ = write_sidecar_ids(&meta_path, sidecar.emb_mtime_secs, after, sidecar.dim, &ids);
}

/// Read the generation `sidecar_path` was last built from, if a marker
/// exists and is well-formed. `None` means "no generation recorded" --
/// callers should treat that as "can't judge staleness", never as "stale".
pub fn read_generation_marker(sidecar_path: &Path) -> Option<i64> {
    let bytes = std::fs::read(generation_marker_path(sidecar_path)).ok()?;
    let arr: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some(i64::from_le_bytes(arr))
}

/// Sibling marker recording which embedder built a sidecar (#75). A second
/// file, not a field in the generation marker: that one is 8 bytes read by
/// every build, and a daemon and an MCP worker can be different builds for a
/// while, so its format must not move.
const EMBEDDER_MARKER_SUFFIX: &str = ".embedder";

/// What the marker says when the file holds vectors from more than one
/// embedder (an incremental update by a different one than built the rest).
pub const MIXED_EMBEDDERS: &str = "mixed";

fn embedder_marker_path(sidecar_path: &Path) -> PathBuf {
    marker_sibling(sidecar_path, EMBEDDER_MARKER_SUFFIX)
}

/// Sibling marker recording how many inputs the last update of `sidecar_path`
/// could not embed (the embedder failed, or returned too few vectors). Only
/// the count, and absent means zero: a sidecar that holds a vector for every
/// input has no marker, so a file that was never written by this build reads
/// as complete, which is what it was before.
const UNEMBEDDED_MARKER_SUFFIX: &str = ".unembedded";

fn unembedded_marker_path(sidecar_path: &Path) -> PathBuf {
    marker_sibling(sidecar_path, UNEMBEDDED_MARKER_SUFFIX)
}

/// Record that `count` inputs have no vector in `sidecar_path`; `0` removes
/// the marker. Atomic like the others, so a reader sees the old count or the
/// new one.
pub fn write_unembedded_count(sidecar_path: &Path, count: usize) -> Result<()> {
    let path = unembedded_marker_path(sidecar_path);
    if count == 0 {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    atomic_write(&path, count.to_string().as_bytes())
}

/// How many inputs `sidecar_path` is known to lack a vector for (0 when no
/// marker, or one that does not parse: an unreadable count must not claim a
/// shortfall nobody measured).
pub fn read_unembedded_count(sidecar_path: &Path) -> usize {
    std::fs::read_to_string(unembedded_marker_path(sidecar_path))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0)
}

/// What [`embed_in_batches`] got.
pub struct BatchedVectors {
    /// `(position in the input, vector)` for every input that got a vector.
    pub vectors: Vec<(usize, Vec<f32>)>,
    /// Why some input has none: the first error the embedder reported, or the
    /// note that it returned fewer vectors than it was asked for. `None` when
    /// every input got one.
    pub failure: Option<String>,
}

impl BatchedVectors {
    /// How many of `asked` inputs came back without a vector.
    pub fn shortfall(&self, asked: usize) -> usize {
        asked.saturating_sub(self.vectors.len())
    }
}

/// Embed `texts` in batches across the global pool, the one loop every
/// embedding writer uses (code and documents, local and remote). A batch the
/// embedder fails costs its inputs their vectors, never the run, but the
/// failure is returned, not dropped: a caller that ignores it is writing a
/// file it cannot call complete.
pub fn embed_in_batches(embedder: &dyn EmbedProvider, texts: &[&str]) -> BatchedVectors {
    use rayon::prelude::*;
    const BATCH: usize = 256;
    let first_error: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let note = |reason: String| {
        if let Ok(mut first) = first_error.lock() {
            first.get_or_insert(reason);
        }
    };
    let batches: Vec<Vec<(usize, Vec<f32>)>> = texts
        .par_chunks(BATCH)
        .enumerate()
        .map(|(n, chunk)| {
            let vecs = embedder.embed_batch(chunk).unwrap_or_else(|e| {
                note(format!("{e:#}"));
                Vec::new()
            });
            if !vecs.is_empty() && vecs.len() < chunk.len() {
                note(format!(
                    "the embedder returned {} vectors for {} texts",
                    vecs.len(),
                    chunk.len()
                ));
            }
            vecs.into_iter()
                .take(chunk.len())
                .enumerate()
                .map(|(i, v)| (n * BATCH + i, v))
                .collect()
        })
        .collect();
    let vectors: Vec<(usize, Vec<f32>)> = batches.into_iter().flatten().collect();
    let mut failure = first_error.into_inner().ok().flatten();
    if failure.is_none() && vectors.len() < texts.len() {
        failure = Some("the embedder returned fewer vectors than asked".to_string());
    }
    BatchedVectors { vectors, failure }
}

/// Record which embedder built `sidecar_path` ([`EmbedProvider::name`], or
/// [`MIXED_EMBEDDERS`]).
pub fn write_embedder_marker(sidecar_path: &Path, embedder: &str) -> Result<()> {
    atomic_write(&embedder_marker_path(sidecar_path), embedder.as_bytes())
}

/// The embedder that built `sidecar_path`, if recorded. `None` means unknown
/// (a file from before the marker existed), never "degraded".
pub fn read_embedder_marker(sidecar_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(embedder_marker_path(sidecar_path)).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// What the marker should say after a write in which `embedder` produced
/// `embedded` of the file's `count` vectors and the rest were kept. One name
/// only when every vector is known to come from it; `None` (leave it
/// unknown) when kept vectors have no recorded origin.
pub fn embedder_marker_after(
    recorded: Option<&str>,
    embedder: &str,
    embedded: usize,
    count: usize,
) -> Option<String> {
    if embedded >= count {
        return Some(embedder.to_string());
    }
    match recorded {
        Some(prior) if prior == embedder => Some(embedder.to_string()),
        Some(_) => Some(MIXED_EMBEDDERS.to_string()),
        None => None,
    }
}

// `INFIGRAPH_MODEL_DIR` predates the macro and exists upstream, so
// `embed_settings` seeds it from the legacy name; the canonical
// `INFIGRAPH_EMBED_MODEL_DIR` also works, legacy wins. Empty means "unset"
// -- `find_model_dir` falls through to the installed/repo model dirs.
//
// `delta_writes`: an update that changes few vectors writes them to
// `embeddings.bin.delta` and leaves `embeddings.bin` and the HNSW index
// alone (see `embed::delta`). Off means every update rewrites the whole file,
// as before. `delta_min_vectors`: a store smaller than this is always
// written whole.
//
// `settle_secs`: how long after the last reindex, with no other following, the
// daemon updates the embeddings (0: after every one). `settle_max_secs`: the
// longest a reindex waits for that when they never stop. See
// `daemon::embed_settle`.
crate::settings! {
    embed {
        #[legacy = "INFIGRAPH_MODEL_DIR"]
        model_dir: String = String::new(),
        delta_writes: crate::settings::Toggle = crate::settings::Toggle(true),
        delta_min_vectors: u64 = delta::DELTA_MIN_BASE_VECTORS as u64,
        settle_secs: u64 = 30,
        settle_max_secs: u64 = 120,
    }
}

/// Resolves the `embed` group -- see the group's declaration above.
pub fn embed_settings() -> Embed {
    Embed::resolve_or_default(RawEmbed::default(), crate::settings_file::ConfigScope::User)
}

struct CachedEmbeddings {
    path: PathBuf,
    modified: std::time::SystemTime,
    /// The delta folded into `data`, if any: a delta write leaves
    /// `embeddings.bin`'s own time alone.
    delta: Option<delta::DeltaStamp>,
    data: Vec<(String, Vec<f32>)>,
}

static EMBEDDINGS_CACHE: OnceLock<Mutex<IdleCache<CachedEmbeddings>>> = OnceLock::new();

fn cache_lock() -> &'static Mutex<IdleCache<CachedEmbeddings>> {
    EMBEDDINGS_CACHE.get_or_init(|| Mutex::new(IdleCache::default()))
}

/// Load embeddings with idle-expiring caching. Returns cached data if the
/// file hasn't been modified since last load. Falls back to `load_embeddings`
/// on any cache miss.
pub fn load_embeddings_cached(path: &Path) -> Result<Vec<(String, Vec<f32>)>> {
    let meta = std::fs::metadata(path).context("stat embeddings file")?;
    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let delta_stamp = delta::DeltaStamp::of(path);

    let mut guard = cache_lock().lock().unwrap();
    if let Some(cached) = guard.get_if(|cached| {
        cached.path == canon && cached.modified == mtime && cached.delta == delta_stamp
    }) {
        return Ok(cached.data.clone());
    }
    drop(guard);

    let data = load_embeddings(path)?;
    let mut guard = cache_lock().lock().unwrap();
    guard.insert(CachedEmbeddings {
        path: canon,
        modified: mtime,
        delta: delta_stamp,
        data: data.clone(),
    });
    Ok(data)
}

/// Invalidate the embeddings cache (call after save_embeddings or update_embeddings).
pub fn invalidate_embeddings_cache() {
    let removed = cache_lock().lock().ok().and_then(|mut guard| guard.take());
    drop(removed);
}

/// Embedding engine trait. Implementations can use ONNX, API calls, etc.
pub trait EmbedProvider: Send + Sync {
    /// A stable name for this embedder, recorded beside what it builds so a
    /// later reader can tell which one produced the vectors.
    fn name(&self) -> &'static str {
        "custom"
    }

    fn dimension(&self) -> usize;
    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;

    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut results = self.embed_batch(&[text])?;
        results
            .pop()
            .ok_or_else(|| anyhow::anyhow!("embedding returned no results"))
    }
}

/// Build a text representation of a symbol for embedding.
pub fn symbol_text(sym: &Symbol) -> String {
    let mut text = format!("{} {} {}", sym.kind.as_str(), sym.name, sym.language);
    if let Some(doc) = &sym.docstring {
        if !doc.is_empty() {
            text.push_str(": ");
            text.push_str(doc);
        }
    }
    text
}

/// Build a rich text representation of a symbol for embedding, including file context.
pub fn rich_symbol_text(kind: &str, name: &str, file: &str, language: &str, doc: &str) -> String {
    rich_symbol_text_full(kind, name, file, language, doc, "", "")
}

/// Extended rich text representation with parameter and return type info.
pub fn rich_symbol_text_full(
    kind: &str,
    name: &str,
    file: &str,
    language: &str,
    doc: &str,
    params: &str,
    ret: &str,
) -> String {
    let path_context = path_to_context(file);
    let mut text = format!("{kind} {name}");
    if !params.is_empty() {
        text.push_str(params);
    }
    if !ret.is_empty() {
        text.push_str(" -> ");
        text.push_str(ret);
    }
    text.push_str(" in ");
    text.push_str(&path_context);
    if !language.is_empty() {
        text.push(' ');
        text.push_str(language);
    }
    if !doc.is_empty() {
        text.push_str(": ");
        text.push_str(doc);
    }
    text
}

/// FNV-1a 64-bit. Used as the embedding-input fingerprint in v3 files.
/// 0 is reserved to mean "unknown", so a genuine hash of 0 maps to 1
/// (worst case: that one symbol always re-embeds).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_finish(fnv1a64_extend(FNV1A64_OFFSET, bytes))
}

const FNV1A64_OFFSET: u64 = 0xcbf29ce484222325;

fn fnv1a64_extend(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn fnv1a64_finish(h: u64) -> u64 {
    if h == 0 {
        1
    } else {
        h
    }
}

/// [`fnv1a64`] of everything `reader` yields, without holding it: the same
/// value as hashing the whole content at once.
pub fn fnv1a64_reader(mut reader: impl std::io::Read) -> std::io::Result<u64> {
    let mut h = FNV1A64_OFFSET;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(fnv1a64_finish(h)),
            Ok(n) => h = fnv1a64_extend(h, &buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Extract meaningful context from a file path by filtering out common directory names.
pub fn path_to_context(file: &str) -> String {
    let parts: Vec<&str> = file.split('/').collect();
    if parts.len() <= 3 {
        return file.to_string();
    }
    let filename = parts.last().unwrap_or(&"");
    let meaningful: Vec<&str> = parts
        .iter()
        .filter(|p| {
            let lower = p.to_lowercase();
            !matches!(
                lower.as_str(),
                "src" | "source" | "lib" | "include" | "_h" | "test" | "tests" | "benchmark"
            )
        })
        .copied()
        .collect();
    if meaningful.len() <= 4 {
        meaningful.join("/")
    } else {
        let last4 = &meaningful[meaningful.len() - 4..];
        if last4.contains(filename) {
            last4.join("/")
        } else {
            format!("{}/{}", last4[1..].join("/"), filename)
        }
    }
}

/// Dot-product similarity — equivalent to cosine when vectors are L2-normalized.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Lightweight, zero-dependency embedder using character n-gram hashing.
///
/// Produces fixed-size vectors by hashing character trigrams into buckets
/// using a deterministic hash. No model download, no ML framework.
/// Quality is lower than neural embeddings but sufficient for code search
/// where symbol names and docstrings carry strong lexical signal.
pub struct TrigramEmbedder {
    dim: usize,
}

impl TrigramEmbedder {
    pub fn new(dim: usize) -> Self {
        Self { dim }
    }
}

impl Default for TrigramEmbedder {
    fn default() -> Self {
        Self::new(256)
    }
}

impl EmbedProvider for TrigramEmbedder {
    fn name(&self) -> &'static str {
        TRIGRAM_EMBEDDER
    }

    fn dimension(&self) -> usize {
        self.dim
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| trigram_embed(t, self.dim)).collect())
    }
}

/// Hash a string into a fixed-size vector using character trigrams.
fn trigram_embed(text: &str, dim: usize) -> Vec<f32> {
    let mut vec = vec![0.0f32; dim];
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();

    if chars.len() < 3 {
        // For very short strings, hash unigrams and bigrams too
        for c in &chars {
            let h = fnv1a(&[*c as u8]) as usize % dim;
            vec[h] += 1.0;
        }
        if chars.len() == 2 {
            let bigram = format!("{}{}", chars[0], chars[1]);
            let h = fnv1a(bigram.as_bytes()) as usize % dim;
            vec[h] += 1.0;
        }
    } else {
        for window in chars.windows(3) {
            let trigram: String = window.iter().collect();
            let h = fnv1a(trigram.as_bytes()) as usize % dim;
            vec[h] += 1.0;
        }
    }

    // Also hash whole tokens (split on non-alphanumeric)
    for token in lower.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if token.len() > 1 {
            let h = fnv1a(token.as_bytes()) as usize % dim;
            vec[h] += 0.5; // Lower weight for whole tokens
        }
    }

    // L2 normalize
    let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for v in &mut vec {
            *v /= norm;
        }
    }

    vec
}

/// Neural-quality embedder using Model2Vec (distilled sentence transformer).
///
/// Downloads `minishlab/potion-base-8M` (~15MB) on first use from HuggingFace Hub.
/// Pure Rust inference — no ONNX, no C++ deps, no GPU needed.
/// 256-dim embeddings with much better semantic quality than trigrams.
pub struct Model2VecEmbedder {
    model: model2vec_rs::model::StaticModel,
}

impl Model2VecEmbedder {
    /// Initialize from bundled model in models/potion-base-8M/.
    pub fn new() -> Result<Self> {
        // Walk up from the executable or manifest dir to find the models/ folder
        let model_dir = Self::find_model_dir()?;
        let model = model2vec_rs::model::StaticModel::from_pretrained(model_dir, None, None, None)?;
        Ok(Self { model })
    }

    fn find_model_dir() -> Result<std::path::PathBuf> {
        // 1. Check the settings override (legacy INFIGRAPH_MODEL_DIR /
        //    canonical INFIGRAPH_EMBED_MODEL_DIR)
        let override_dir = embed_settings().model_dir;
        if !override_dir.is_empty() {
            let pb = std::path::PathBuf::from(override_dir);
            if pb.exists() {
                return Ok(pb);
            }
        }
        // 2. Check ~/.infigraph/models/ (installed by `infigraph install`)
        if let Some(home) = dirs_next::home_dir() {
            let installed = home
                .join(".infigraph")
                .join("models")
                .join("potion-base-8M");
            if installed.join("model.safetensors").exists() {
                return Ok(installed);
            }
        }
        // 3. Walk up from current exe to find models/potion-base-8M/
        let start =
            std::env::current_exe().unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
        let mut dir = start.as_path();
        loop {
            let candidate = dir.join("models/potion-base-8M");
            if candidate.join("model.safetensors").exists() {
                return Ok(candidate);
            }
            match dir.parent() {
                Some(p) => dir = p,
                None => break,
            }
        }
        // 4. Walk up from cwd
        let cwd = std::env::current_dir()?;
        let mut dir = cwd.as_path();
        loop {
            let candidate = dir.join("models/potion-base-8M");
            if candidate.join("model.safetensors").exists() {
                return Ok(candidate);
            }
            match dir.parent() {
                Some(p) => dir = p,
                None => break,
            }
        }
        anyhow::bail!(
            "models/potion-base-8M not found; set INFIGRAPH_MODEL_DIR or run from repo root"
        )
    }
}

impl EmbedProvider for Model2VecEmbedder {
    fn name(&self) -> &'static str {
        MODEL2VEC_EMBEDDER
    }

    fn dimension(&self) -> usize {
        256 // potion-base-8M outputs 256-dim
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let owned: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
        Ok(self.model.encode(&owned))
    }
}

static CODE_EMBEDDER: OnceLock<Arc<dyn EmbedProvider>> = OnceLock::new();
static DOC_EMBEDDER: OnceLock<Arc<dyn EmbedProvider>> = OnceLock::new();

/// Below this many embeddings, brute-force rayon dot-product beats HNSW
/// (index load + search overhead). Shared by the index build gate, search,
/// and the health footer's "HNSW missing" check.
pub const HNSW_THRESHOLD: usize = 200_000;

/// Process-wide latch: set when embedder construction fell back to trigram
/// hashing because Model2Vec was unavailable. Read by the MCP health footer.
static TRIGRAM_FALLBACK: AtomicBool = AtomicBool::new(false);

/// Process-wide latch: set when this process loaded the Model2Vec model.
static MODEL2VEC_LOADED: AtomicBool = AtomicBool::new(false);

pub const TRIGRAM_EMBEDDER: &str = "trigram";
pub const MODEL2VEC_EMBEDDER: &str = "model2vec";

/// Record that an embedder was constructed on the trigram fallback path.
pub fn note_trigram_fallback() {
    TRIGRAM_FALLBACK.store(true, Ordering::Relaxed);
}

/// The embedder this process embeds with, once it has built one: the name
/// [`EmbedProvider::name`] gives. `None` before any embedder exists here.
pub fn process_embedder() -> Option<&'static str> {
    if trigram_fallback_active() {
        Some(TRIGRAM_EMBEDDER)
    } else if MODEL2VEC_LOADED.load(Ordering::Relaxed) {
        Some(MODEL2VEC_EMBEDDER)
    } else {
        None
    }
}

pub fn trigram_fallback_active() -> bool {
    TRIGRAM_FALLBACK.load(Ordering::Relaxed)
}

/// True when this project is above the HNSW threshold but its index cannot
/// answer: missing, its `.meta` missing, or the `.meta` naming an older
/// `embeddings.bin` (see [`hnsw_index_current`]). Vector search is then on a
/// linear scan that no longer pays off at this scale. Below the threshold
/// there is no index by design, not degradation.
pub fn hnsw_expected_but_unusable(root: &Path) -> bool {
    let ig = root.join(".infigraph");
    !hnsw_index_current(&ig.join("hnsw_index.usearch"), &ig.join("embeddings.bin"))
        && embedding_count(root) >= HNSW_THRESHOLD
}

/// Factory: select Model2Vec if available, otherwise fall back to TrigramEmbedder.
pub fn init_embedder() -> Arc<dyn EmbedProvider> {
    match Model2VecEmbedder::new() {
        Ok(m) => {
            MODEL2VEC_LOADED.store(true, Ordering::Relaxed);
            Arc::new(m)
        }
        Err(e) => {
            note_trigram_fallback();
            eprintln!("warning: Model2Vec unavailable ({e}), using trigram fallback");
            Arc::new(TrigramEmbedder::default())
        }
    }
}

/// Singleton lazy-init code embedder (Arc-based, shared across threads).
pub fn code_embedder() -> Arc<dyn EmbedProvider> {
    Arc::clone(CODE_EMBEDDER.get_or_init(init_embedder))
}

/// Singleton lazy-init doc embedder (Arc-based, shared across threads).
pub fn doc_embedder() -> Arc<dyn EmbedProvider> {
    Arc::clone(DOC_EMBEDDER.get_or_init(init_embedder))
}

/// Create the best available embedder: Model2Vec if possible, fallback to trigram.
pub fn best_embedder() -> Box<dyn EmbedProvider> {
    match Model2VecEmbedder::new() {
        Ok(m) => {
            MODEL2VEC_LOADED.store(true, Ordering::Relaxed);
            Box::new(m)
        }
        Err(e) => {
            note_trigram_fallback();
            eprintln!("warning: Model2Vec unavailable ({e}), using trigram fallback");
            Box::new(TrigramEmbedder::default())
        }
    }
}

/// Count the number of embeddings in the binary file at `root/.infigraph/embeddings.bin`.
///
/// Magic-aware but lightweight: reads only enough bytes to locate the
/// `count:u32` field, without mmapping or checksum-validating the whole
/// file the way `load_embeddings` does. Handles both the current
/// `[magic:4][version:1][count:4]...` format and the legacy headerless
/// `[count:4]...` format that `load_embeddings` also falls back to, via the
/// shared `embeddings_header` helper — so an unrecognized version byte
/// is rejected the same way `load_embeddings` rejects it, rather than being
/// silently misread as a count.
pub fn embedding_count(root: &Path) -> usize {
    let path = root.join(".infigraph").join("embeddings.bin");
    // A delta records the count of base and delta together.
    if let Some(delta) = delta::current_delta_cached(&path) {
        return delta.live_count as usize;
    }
    base_header(&path).map_or(0, |(_version, count)| count)
}

/// The format version and entry count `embeddings.bin` itself declares (the
/// base alone, no delta). Version 0 is the legacy headerless format. `None`
/// for a missing, truncated or unrecognized file.
fn base_header(path: &Path) -> Option<(u8, usize)> {
    let file = std::fs::File::open(path).ok()?;
    let mut r = BufReader::new(file);
    let mut buf4 = [0u8; 4];
    r.read_exact(&mut buf4).ok()?;

    // Only new-format files need the 5th (version) byte to decide the count
    // offset; read it opportunistically so `embeddings_header` can see
    // the full header when present.
    let mut header = [0u8; 5];
    header[0..4].copy_from_slice(&buf4);
    if buf4 == EMBEDDINGS_MAGIC {
        r.read_exact(&mut header[4..5]).ok()?;
    }

    // Recognized magic but unsupported/corrupt version: treat like any
    // other unreadable file rather than silently misreading the count.
    let (count_offset, version) = embeddings_header(&header).ok()?;

    let count_buf = if count_offset == 0 {
        buf4
    } else {
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf).ok()?;
        buf
    };
    Some((version, u32::from_le_bytes(count_buf) as usize))
}

/// When the vectors on disk last changed: the newer of `embeddings.bin` and
/// its delta. What a cache built from the symbols (the BM25 cache) compares
/// itself against; `embeddings.bin`'s own time holds still across a delta
/// write.
pub fn embeddings_modified(emb_path: &Path) -> Option<std::time::SystemTime> {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let base = modified(emb_path)?;
    Some(match modified(&delta::delta_path(emb_path)) {
        Some(delta) => base.max(delta),
        None => base,
    })
}

const EMBEDDINGS_MAGIC: [u8; 4] = *b"IGE1";
const EMBEDDINGS_FORMAT_VERSION: u8 = 2;
/// v3 = v2 plus a per-entry FNV-1a input-text hash for embed-skip.
pub const EMBEDDINGS_FORMAT_VERSION_HASHED: u8 = 3;

/// Single source of truth for the embeddings.bin header layout: given the
/// leading bytes (at least 5, when available), returns (count_offset, version).
/// Legacy headerless files report version 0.
///
/// New-format files begin with `EMBEDDINGS_MAGIC` (4 bytes) followed by a
/// 1-byte version, placing `count` at offset 5. Legacy pre-header files
/// place `count` at offset 0. Both `embedding_count` and `load_embeddings`
/// call this so the offset arithmetic and version check live in one place.
///
/// Returns an error if a new-format magic is present but the version byte
/// isn't a recognized format version — callers should treat that as
/// corrupt/unsupported input, not fall back to treating it as legacy.
fn embeddings_header(header: &[u8]) -> Result<(usize, u8)> {
    if header.len() >= 5 && header[0..4] == EMBEDDINGS_MAGIC {
        let version = header[4];
        anyhow::ensure!(
            version == EMBEDDINGS_FORMAT_VERSION || version == EMBEDDINGS_FORMAT_VERSION_HASHED,
            "unsupported embeddings format version: {version}"
        );
        Ok((5, version))
    } else {
        Ok((0, 0))
    }
}

/// Save symbol embeddings to a binary file. Format:
/// [magic:4][version:u8][count:u32] then per entry [id_len:u32][id_bytes][dim:u32][f32*dim],
/// followed by an 8-byte trailing checksum (std DefaultHasher) over everything
/// from `count` through the last entry (i.e. everything after the magic+version).
pub fn save_embeddings(path: &Path, embeddings: &[(String, Vec<f32>)]) -> Result<()> {
    write_embeddings_file(
        path,
        EMBEDDINGS_FORMAT_VERSION,
        embeddings
            .iter()
            .map(|(id, vec)| (id.as_str(), vec.as_slice(), None)),
    )
}

/// Save symbol embeddings plus a per-entry input-text hash to a binary file
/// (format version 3). Format: [magic:4][version:u8=3][count:u32] then per
/// entry [id_len:u32][id_bytes][input_hash:u64][dim:u32][f32*dim], followed
/// by the same trailing checksum scheme as `save_embeddings`. The hash lets
/// callers skip re-embedding symbols whose source text hasn't changed.
pub fn save_embeddings_hashed(path: &Path, entries: &[(String, Vec<f32>, u64)]) -> Result<()> {
    write_embeddings_file(
        path,
        EMBEDDINGS_FORMAT_VERSION_HASHED,
        entries
            .iter()
            .map(|(id, vec, h)| (id.as_str(), vec.as_slice(), Some(*h))),
    )
}

/// The one writer behind `save_embeddings` (v2) and `save_embeddings_hashed`
/// (v3): the formats differ only in the version byte and in whether each
/// entry carries an `input_hash:u64` between its id and its vector, so the
/// entry stream says which (`Some(hash)` for v3, `None` for v2) and
/// everything else -- temp file, header, checksum, atomic rename, cache
/// invalidation -- is written once (#59).
fn write_embeddings_file<'a>(
    path: &Path,
    version: u8,
    entries: impl ExactSizeIterator<Item = (&'a str, &'a [f32], Option<u64>)>,
) -> Result<()> {
    use std::hash::Hasher;
    let tmp_path = atomic_tmp_path(path);
    {
        let file = std::fs::File::create(&tmp_path).context("create temp embeddings file")?;
        let mut w = BufWriter::new(file);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();

        w.write_all(&EMBEDDINGS_MAGIC)?;
        w.write_all(&[version])?;

        // NOTE: hash bytes via `Hasher::write` (raw, streaming-composable
        // concatenation of bytes) rather than the `Hash` trait's `.hash()`
        // method — `Hash for [T]`/`Hash for [T; N]` length-prefixes every
        // call, so hashing several small chunks here would NOT reproduce
        // the same digest as `load_embeddings` hashing the whole payload
        // buffer in one call. `Hasher::write` has no such prefix and is
        // safe to split across arbitrarily many calls.
        let mut put = |w: &mut BufWriter<std::fs::File>, bytes: &[u8]| -> Result<()> {
            w.write_all(bytes)?;
            hasher.write(bytes);
            Ok(())
        };

        put(&mut w, &(entries.len() as u32).to_le_bytes())?;
        for (id, vec, input_hash) in entries {
            let id_bytes = id.as_bytes();
            put(&mut w, &(id_bytes.len() as u32).to_le_bytes())?;
            put(&mut w, id_bytes)?;
            if let Some(h) = input_hash {
                put(&mut w, &h.to_le_bytes())?;
            }
            put(&mut w, &(vec.len() as u32).to_le_bytes())?;
            for &v in vec {
                put(&mut w, &v.to_le_bytes())?;
            }
        }

        w.write_all(&hasher.finish().to_le_bytes())?;
        w.flush().context("flush temp embeddings file")?;
    }
    std::fs::rename(&tmp_path, path).context("atomically replace embeddings file")?;
    // A whole write is a new base: whatever delta stood against the old one
    // is folded in or superseded. Left behind (a crash right here), it names
    // a base that no longer exists and every reader passes over it.
    delta::remove_delta(path);
    invalidate_embeddings_cache();
    Ok(())
}

/// Load symbol embeddings (with input-text hashes) from a binary file using
/// memory-mapped I/O. Transparently reads the current header+checksum
/// format (v2 or v3) and the legacy headerless format written before this
/// format existed. v2/legacy entries carry an "unknown" hash of 0.
pub fn load_embeddings_hashed(path: &Path) -> Result<Vec<(String, Vec<f32>, u64)>> {
    load_embeddings_impl(path)
}

/// The ids and input hashes [`load_embeddings_hashed`] would return, without
/// the vectors: what an update needs to decide which symbols to embed. On a
/// large store this is the difference between holding every vector on the
/// heap for each update and holding none.
pub fn load_embedding_hashes(path: &Path) -> Result<Vec<(String, u64)>> {
    let mut hashes = Vec::new();
    let binding = for_each_base_entry(path, |id, _vector, hash| hashes.push((id, hash)))?;
    Ok(match delta::delta_for(path, binding) {
        Some(delta) => delta.apply_hashes(hashes),
        None => hashes,
    })
}

/// Load symbol embeddings from a binary file using memory-mapped I/O.
/// Transparently reads both the current header+checksum format and the
/// legacy headerless format written before this format existed.
pub fn load_embeddings(path: &Path) -> Result<Vec<(String, Vec<f32>)>> {
    Ok(load_embeddings_impl(path)?
        .into_iter()
        .map(|(id, v, _)| (id, v))
        .collect())
}

fn load_embeddings_impl(path: &Path) -> Result<Vec<(String, Vec<f32>, u64)>> {
    let mut base = Vec::new();
    let binding = for_each_base_entry(path, |id, vector, hash| {
        #[allow(clippy::chunks_exact_to_as_chunks)]
        let vector: Vec<f32> = vector
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        base.push((id, vector, hash));
    })?;
    Ok(match delta::delta_for(path, binding) {
        Some(delta) => delta.apply(base),
        None => base,
    })
}

/// Walks `embeddings.bin` itself (the base, no delta): one call per entry
/// with its id, its vector's raw little-endian bytes and its input hash. The
/// one parser of the file; the checksum is verified before the first call.
///
/// Returns the binding of the bytes it read (`None` for the legacy format,
/// which ends in no checksum): a delta is applied only to the very base it
/// was written against, and the file at `path` may be replaced while a
/// reader still holds the old one.
fn for_each_base_entry(
    path: &Path,
    mut each: impl FnMut(String, &[u8], u64),
) -> Result<Option<delta::BaseBinding>> {
    use std::hash::Hasher;
    let file = std::fs::File::open(path).context("open embeddings file")?;
    let mmap = unsafe { memmap2::Mmap::map(&file) }.context("mmap embeddings file")?;
    let data = &mmap[..];

    anyhow::ensure!(data.len() >= 4, "embeddings file too small");

    let header_len = data.len().min(5);
    let (count_offset, version) = embeddings_header(&data[..header_len])?;

    let mut binding = None;
    let payload = if count_offset > 0 {
        // New format: everything after the magic+version header is the
        // counted payload, up to an 8-byte checksum trailer.
        anyhow::ensure!(
            data.len() >= count_offset + 8,
            "embeddings file has a header but is too small to hold a checksum trailer"
        );
        let payload_end = data.len() - 8;
        let payload = &data[count_offset..payload_end];
        let stored_checksum = u64::from_le_bytes(data[payload_end..].try_into().unwrap());
        binding = Some(delta::BaseBinding {
            checksum: stored_checksum,
            len: data.len() as u64,
        });
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // Raw `write`, matching the per-chunk `Hasher::write` calls in
        // `save_embeddings` — see the note there on why `.hash()` (the
        // `Hash` trait method, which length-prefixes) would not match.
        hasher.write(payload);
        anyhow::ensure!(
            hasher.finish() == stored_checksum,
            "embeddings file checksum mismatch — file is corrupt: {}",
            path.display()
        );
        payload
    } else {
        // Legacy headerless format: the whole buffer is the payload.
        data
    };

    // Every entry costs at least a 4-byte id_len plus a 4-byte dim, both
    // with their variable-length parts empty. `ByteReader::count` rejects a
    // count the remaining bytes could not describe BEFORE this reserves for
    // it -- see that method for why a corrupt file used to abort the process
    // rather than return an error.
    const MIN_ENTRY_BYTES: usize = 4 + 4;
    let mut r = ByteReader::new(payload, "embeddings file");
    let count = r.count(MIN_ENTRY_BYTES)?;

    for _ in 0..count {
        // Strict UTF-8: a symbol id is a lookup key, so a lossily-mangled
        // one would silently fail to match instead of failing loudly.
        let id = r.utf8_u32()?;
        let input_hash = if version == EMBEDDINGS_FORMAT_VERSION_HASHED {
            r.u64()?
        } else {
            0
        };
        let dim = r.u32()? as usize;
        let float_bytes = dim.checked_mul(4).ok_or_else(|| {
            anyhow::anyhow!("embeddings file: dimension {dim} overflows — corrupt")
        })?;
        each(id, r.bytes(float_bytes)?, input_hash);
    }

    Ok(binding)
}

/// Incrementally update embeddings for changed files.
///
/// Loads existing embeddings and brings symbols in `changed_files` into scope for
/// re-embedding (if `changed_files` is empty, every symbol is in scope), together
/// with any symbol that has no vector. Only their text is read; the ids of every
/// symbol are read whatever the scope, because orphans are pruned by them (see
/// `scan`). A symbol
/// only actually re-embeds when its input text's hash differs from the one stored
/// alongside its vector (v3 format) — an unchanged input keeps its existing vector
/// even when in scope. Orphaned symbols are pruned. If nothing was re-embedded and
/// nothing was pruned, the on-disk file and HNSW index are left untouched entirely.
pub fn update_embeddings(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    changed_files: &[&str],
) -> Result<usize> {
    update_embeddings_with(backend, root, changed_files, &best_embedder)
}

/// How long a client waits for the daemon's embeddings update (a cold
/// build embeds every symbol).
const ROUTED_UPDATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// [`update_embeddings`] for a process that is not the daemon. `embeddings.bin`
/// is rewritten whole from a read of itself, so two writers lose each other's
/// vectors: under the daemon backend the daemon is the only writer and this
/// asks it (`WriteRequest::UpdateEmbeddings`, answered after its own
/// updates, never alongside one); under `INFIGRAPH_BACKEND=kuzu` this process
/// holds the graph itself, no daemon can open it, and it updates in place.
/// The daemon's own calls use [`update_embeddings`] directly.
pub fn update_embeddings_routed(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    changed_files: &[&str],
) -> Result<usize> {
    if crate::validated_backend()? != crate::BackendChoice::Daemon
        || crate::daemon::lease::is_self_daemon(root)
    {
        return update_embeddings(backend, root, changed_files);
    }
    update_embeddings_routed_via(backend, root, changed_files, &|request| {
        crate::daemon::writes::submit(
            root,
            request,
            crate::daemon::writes::WriteOpts {
                timeout: ROUTED_UPDATE_TIMEOUT,
                cancel: None,
                on_slot_wait: None,
            },
        )
    })
}

/// [`update_embeddings_routed`] with the transport supplied by the caller: the
/// seam a test uses to play a daemon that cannot read the request.
///
/// A daemon of an older build closes the connection without a reply to a
/// request it cannot parse (`ControlError::Incompatible`), which is exactly
/// what `UpdateEmbeddings` is to one that predates it. That alone falls back
/// to the old behaviour, an in-place update, with one warning naming the
/// daemon's build; any other failure is returned, since the daemon may have
/// started the update.
#[doc(hidden)]
pub fn update_embeddings_routed_via(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    changed_files: &[&str],
    send: &dyn Fn(
        &crate::daemon_protocol::WriteRequest,
    ) -> Result<crate::daemon_protocol::WriteResult>,
) -> Result<usize> {
    use crate::daemon::control::ControlError;
    use crate::daemon_protocol::WriteResult;
    let request = crate::daemon_protocol::WriteRequest::UpdateEmbeddings {
        changed: changed_files.iter().map(|f| f.to_string()).collect(),
    };
    match send(&request) {
        Ok(WriteResult::Ok { total_files, .. }) => Ok(total_files),
        Ok(WriteResult::Err { message }) => anyhow::bail!(message),
        Ok(other) => anyhow::bail!("unexpected reply to UpdateEmbeddings: {other:?}"),
        Err(e) if e.downcast_ref::<ControlError>() == Some(&ControlError::Incompatible) => {
            let daemon = crate::daemon::control::query_status(root)
                .map(|s| format!("build {}", s.build))
                .unwrap_or_else(|_| "an older build".to_string());
            eprintln!(
                "warning: the daemon ({daemon}) predates UpdateEmbeddings (this is build {}); \
                 updating embeddings in this process. Run `infigraph daemon-restart` to move \
                 them to the daemon.",
                crate::build_hash()
            );
            update_embeddings(backend, root, changed_files)
        }
        Err(e) => Err(e),
    }
}

/// [`update_embeddings`] with the embedder supplied by the caller: the seam
/// a test uses to exercise an embedder that fails.
#[doc(hidden)]
pub fn update_embeddings_with(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    changed_files: &[&str],
    make_embedder: &dyn Fn() -> Box<dyn EmbedProvider>,
) -> Result<usize> {
    let run = crate::last_run::begin(crate::last_run::Kind::Embeddings);
    let mut clock = crate::phase_clock::PhaseClock::start();
    let result = update_embeddings_inner(
        backend,
        root,
        changed_files,
        make_embedder,
        DeltaPolicy::from_settings(),
        &mut clock,
    );
    if result.is_ok() {
        crate::clone_detect::build::record_update(backend, root, changed_files, make_embedder);
        clock.lap("clone-bodies.bin");
    }
    // One line, and only for an update worth a line: it wrote the file or its
    // delta, or it was slow. An ordinary save's no-op reconcile says nothing.
    if let Ok(n) = &result {
        let wrote = clock.has_lap("write+hnsw") || clock.has_lap("write delta");
        if wrote || clock.elapsed() >= std::time::Duration::from_secs(1) {
            eprintln!(
                "[embeddings] updated ({n} on disk, {} file(s) in scope): {}",
                changed_files.len(),
                clock.report()
            );
        }
    }
    // #209: what this update lost, or why it failed, where `doctor` can see
    // it -- these used to reach only the log of whichever process ran it.
    record_embeddings_run(root, run, &result);
    // #75: whoever holds the graph says whether the embeddings now reflect
    // it, success or not -- a failed update is exactly when they do not.
    if let Ok(generation) = backend.current_ast_generation() {
        crate::degraded::live::note_embeddings_generation(root, generation);
    }
    result
}

fn record_embeddings_run(root: &Path, run: crate::last_run::Run<'_>, result: &Result<usize>) {
    let tally = run.end();
    let (ok, summary) = match result {
        Ok(count) => (true, format!("{count} embeddings")),
        Err(e) => (false, format!("embedding update failed: {e:#}")),
    };
    crate::last_run::record(
        &root.join(".infigraph"),
        crate::last_run::Kind::Embeddings,
        crate::last_run::RunRecord::new(ok, summary, tally),
    );
}

fn update_embeddings_inner(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    changed_files: &[&str],
    make_embedder: &dyn Fn() -> Box<dyn EmbedProvider>,
    policy: DeltaPolicy,
    clock: &mut crate::phase_clock::PhaseClock,
) -> Result<usize> {
    use std::sync::Arc;

    // Read before the symbols, never after: a write that lands in between
    // then leaves the marker behind the graph (reported as stale, and true)
    // rather than ahead of what was embedded. 0 = this backend has none.
    let generation = backend.current_ast_generation().unwrap_or(0);

    let emb_path = root.join(".infigraph").join("embeddings.bin");
    let hnsw_path = root.join(".infigraph").join("hnsw_index.usearch");
    // id -> input_hash for everything on disk, base and delta together; hash
    // 0 = unknown (legacy/v2 files). Ids and hashes only: deciding what to
    // embed needs no vector, and on a large store holding them all was the
    // update's biggest allocation.
    let known: std::collections::HashMap<String, u64> = load_embedding_hashes(&emb_path)
        .unwrap_or_default()
        .into_iter()
        .collect();

    // A delta file that no reader will apply (unreadable, or written against
    // another base: an interrupted fold, a restored or copied file, a whole
    // write by a build that predates the delta). What it held is lost, and
    // which symbols that was is not known, so every symbol is compared this
    // once; the file goes, or every later update would do the same.
    let stranded_delta =
        delta::delta_path(&emb_path).exists() && delta::current_delta(&emb_path).is_none();
    if stranded_delta {
        delta::remove_delta(&emb_path);
    }

    clock.lap("load vectors");
    // Every live id, and the text of the symbols in scope. Files under
    // `[ignore] vector` are in neither, so the prune below also removes the
    // vectors a file had before it was listed.
    let scope = if stranded_delta { &[] } else { changed_files };
    let symbols = scan::symbols(backend, root, scope, &|id| known.contains_key(id))?;
    clock.lap("symbol scan");

    // Early cutoff: a symbol in scope only re-embeds when its input text hash
    // differs from the one stored beside its vector.
    let mut to_embed: Vec<(String, String, u64)> = Vec::new();
    for row in &symbols.texts {
        let id = &row[0];
        let file = row.get(3).map(|s| s.as_str()).unwrap_or("");
        let name = &row[1];
        let kind = &row[2];
        let doc = row.get(4).map(|s| s.as_str()).unwrap_or("");
        let lang = row.get(5).map(|s| s.as_str()).unwrap_or("");
        let params = row.get(6).map(|s| s.as_str()).unwrap_or("");
        let ret = row.get(7).map(|s| s.as_str()).unwrap_or("");
        let text = rich_symbol_text_full(kind, name, file, lang, doc, params, ret);
        let h = fnv1a64(text.as_bytes());
        match known.get(id.as_str()) {
            Some(stored) if *stored == h => {} // input unchanged: keep the vector
            _ => to_embed.push((id.clone(), text, h)),
        }
    }

    clock.lap("hash inputs");
    // The vectors embedded this run, with their input hashes.
    let mut upserted: Vec<(String, Vec<f32>, u64)> = Vec::new();
    let mut embedder_name: Option<&'static str> = None;
    if !to_embed.is_empty() {
        let embedder: Arc<Box<dyn EmbedProvider>> = Arc::new(make_embedder());
        embedder_name = Some(embedder.name());
        let texts: Vec<&str> = to_embed.iter().map(|(_, t, _)| t.as_str()).collect();
        let batched = embed_in_batches(&**embedder, &texts);
        for (i, v) in batched.vectors {
            let (id, _, h) = &to_embed[i];
            upserted.push((id.clone(), v, *h));
        }
        if upserted.len() < to_embed.len() {
            let reason = batched
                .failure
                .unwrap_or_else(|| "the embedder returned fewer vectors than asked".to_string());
            crate::last_run::note(
                "symbols not embedded",
                (to_embed.len() - upserted.len()) as u64,
                &reason,
            );
        }
    }
    let embedded = upserted.len();

    clock.lap("embed");
    let removed: Vec<String> = known
        .keys()
        .filter(|id| !symbols.live.contains(id.as_str()))
        .cloned()
        .collect();
    let pruned = removed.len();
    let added = upserted
        .iter()
        .filter(|(id, _, _)| !known.contains_key(id))
        .count();
    let count = known.len() - pruned + added;

    // Nothing embedded, nothing pruned: the file's contents would be identical.
    // Skip the write AND the O(n) HNSW rebuild — this is the body-only-edit
    // fast path.
    // The file reflects `generation` only if every symbol that needed a new
    // vector got one. An embedder that failed leaves `embedded` short, and
    // the marker then stays where it was: moving it would call embeddings
    // fresh that were not updated.
    let reflects_generation = embedded == to_embed.len();
    clock.lap("prune");

    if embedded == 0 && pruned == 0 {
        // The file is untouched. If that is because nothing needed
        // embedding, it now reflects this generation: move the marker, or
        // every body-only edit leaves it reading as stale.
        if reflects_generation && emb_path.exists() {
            record_unchanged_generation(&emb_path, &hnsw_path, generation);
        }
        return Ok(count);
    }

    // #75: record which embedder the vectors came from, best-effort. A
    // prune-only write embedded nothing and leaves the marker.
    let record_embedder = || {
        if let Some(name) = embedder_name {
            let recorded = read_embedder_marker(&emb_path);
            if let Some(marker) = embedder_marker_after(recorded.as_deref(), name, embedded, count)
            {
                let _ = write_embedder_marker(&emb_path, &marker);
            }
        }
    };

    // A small change to a large hashed store goes to the delta: the base and
    // the HNSW index built from it keep their bytes (see `delta`). `pending`
    // is everything changed since the base was written, this run included,
    // and is what the index has not seen when the base is written whole.
    let mut pending: Option<delta::Delta> = None;
    if let (Some(binding), Some((EMBEDDINGS_FORMAT_VERSION_HASHED, base_count))) =
        (delta::BaseBinding::of(&emb_path), base_header(&emb_path))
    {
        let mut all = delta::current_delta(&emb_path).unwrap_or_else(|| delta::Delta::new(binding));
        all.absorb(upserted.clone(), &removed);
        // A store that grows past the HNSW threshold gets its index from a
        // whole write; in a delta it would sit above the threshold with no
        // index until the next fold.
        let reaches_hnsw = base_count < HNSW_THRESHOLD && count >= HNSW_THRESHOLD;
        if !reaches_hnsw && policy.allows(base_count, all.len()) {
            all.live_count = count as u32;
            delta::write_delta(&emb_path, &all)?;
            // The base's bytes did not move, so this is the marker's
            // "unchanged file" case: move it and re-stamp the index sidecar
            // that reflects those bytes.
            if reflects_generation {
                record_unchanged_generation(&emb_path, &hnsw_path, generation);
            }
            record_embedder();
            clock.lap("write delta");
            return Ok(count);
        }
        pending = Some(all);
    }

    // Whole write: base, any delta, and this run's changes become the new
    // base, and the delta goes.
    let mut step = delta::Delta::new(delta::BaseBinding {
        checksum: 0,
        len: 0,
    });
    step.absorb(upserted, &removed);
    let entries = step.apply(load_embeddings_hashed(&emb_path).unwrap_or_default());
    // What the index on disk has not seen: with a delta, everything the
    // delta held as well as this run; without one, this run alone.
    let unseen = pending.unwrap_or(step);
    write_base_and_sync_index(
        &emb_path,
        &hnsw_path,
        entries,
        unseen,
        reflects_generation.then_some(generation),
        HNSW_THRESHOLD,
    )?;
    record_embedder();
    clock.lap("write+hnsw");

    Ok(count)
}

/// Writes `entries` as the whole `embeddings.bin` (which removes any delta)
/// and brings the HNSW index in step. `unseen` is everything that changed
/// since the index on disk was written: the index reflects the file as it
/// was before this call, so those changes are what a patch applies.
/// `generation` is recorded as the file's when it is `Some`.
///
/// Takes both by value: an index build holds a copy of every vector of its own, and after
/// a rebuild `unseen` is every vector too, so each list goes once it has been used.
fn write_base_and_sync_index(
    emb_path: &Path,
    hnsw_path: &Path,
    entries: Vec<(String, Vec<f32>, u64)>,
    unseen: delta::Delta,
    generation: Option<i64>,
    hnsw_threshold: usize,
) -> Result<HnswSync> {
    let prior_stamp = EmbStamp::of(emb_path);
    save_embeddings_hashed(emb_path, &entries)?;
    // R3.3.3: record which graph generation this embeddings.bin now
    // reflects, so a stale copy can be detected on load rather than served.
    // Best-effort: a failed marker write shouldn't fail an otherwise
    // successful embeddings rebuild -- worst case, a later staleness check
    // just can't judge this file (see `read_generation_marker`).
    if let Some(generation) = generation {
        let _ = write_generation_marker(emb_path, generation);
    }

    let symbol_embeddings: Vec<(String, Vec<f32>)> =
        entries.into_iter().map(|(id, v, _)| (id, v)).collect();
    // Too much changed for a patch, whatever the index on disk holds: it held at most
    // what is here now and what was removed.
    let changes = unseen.upserts.len() + unseen.removed.len();
    let most_indexed = symbol_embeddings.len() + unseen.removed.len();
    if changes * HNSW_PATCH_LIMIT_DIVISOR > most_indexed {
        drop(unseen);
        return Ok(sync_hnsw(
            &symbol_embeddings,
            Err(format!(
                "{changes} changed vectors exceed 1/{HNSW_PATCH_LIMIT_DIVISOR} of {most_indexed}"
            )),
            hnsw_path,
            emb_path,
            hnsw_threshold,
        ));
    }
    let unseen_upserts: Vec<(String, Vec<f32>)> = unseen
        .upserts
        .into_iter()
        .map(|(id, v, _)| (id, v))
        .collect();
    Ok(sync_hnsw_index_delta(
        &symbol_embeddings,
        &HnswDelta {
            upserted: &unseen_upserts,
            removed: &unseen.removed,
        },
        prior_stamp,
        hnsw_path,
        emb_path,
        hnsw_threshold,
    ))
}

/// Update embeddings for remote mode — reads symbols from GraphBackend, stores in Postgres pgvector.
///
/// Scoped: when `changed_files` is non-empty, only fetches symbols from those files for embedding.
/// Orphan cleanup uses a lightweight ID-only query instead of fetching all vectors.
#[cfg(feature = "postgres")]
pub fn update_embeddings_remote(
    backend: &dyn crate::graph::GraphBackend,
    root: &Path,
    pg: &crate::meta::PostgresMetaStore,
    changed_files: &[&str],
) -> Result<usize> {
    use std::sync::Arc;

    let existing_ids: std::collections::HashSet<String> = pg
        .all_embedding_ids("symbol")
        .unwrap_or_default()
        .into_iter()
        .collect();

    // Fetch only symbols from changed files (or all on first index / full reindex)
    let in_view = backend.scope().holds("s");
    let rows = if changed_files.is_empty() || existing_ids.is_empty() {
        backend.raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.name, s.kind, s.file, s.docstring, s.language, s.parameters, s.return_type"
        ))?
    } else {
        let file_list = changed_files
            .iter()
            .map(|f| format!("'{}'", f.replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");
        backend.raw_query(&format!(
            "MATCH (s:Symbol) WHERE s.file IN [{}] AND {in_view} \
             RETURN s.id, s.name, s.kind, s.file, s.docstring, s.language, s.parameters, s.return_type",
            file_list
        ))?
    };

    // `[ignore] vector`, as the local update does. The orphan cleanup below
    // asks the same question, so a newly listed file loses its vectors.
    let ignored = crate::ignore_rules::VectorIgnore::load(root);
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| !ignored.skips(row.get(3).map_or("", String::as_str)))
        .collect();

    if rows.is_empty() && existing_ids.is_empty() {
        return Ok(0);
    }

    let changed_set: std::collections::HashSet<&str> = changed_files.iter().copied().collect();
    let to_embed: Vec<(String, String)> = rows
        .iter()
        .filter_map(|row| {
            let id = &row[0];
            if existing_ids.contains(id) && !changed_set.is_empty() {
                let file = row.get(3).map(|s| s.as_str()).unwrap_or("");
                if !changed_set.contains(file) {
                    return None;
                }
            }
            let name = &row[1];
            let kind = &row[2];
            let file = row.get(3).map(|s| s.as_str()).unwrap_or("");
            let doc = row.get(4).map(|s| s.as_str()).unwrap_or("");
            let lang = row.get(5).map(|s| s.as_str()).unwrap_or("");
            let params = row.get(6).map(|s| s.as_str()).unwrap_or("");
            let ret = row.get(7).map(|s| s.as_str()).unwrap_or("");
            let text = rich_symbol_text_full(kind, name, file, lang, doc, params, ret);
            Some((id.clone(), text))
        })
        .collect();

    if to_embed.is_empty() {
        return Ok(existing_ids.len());
    }

    let embedder: Arc<Box<dyn EmbedProvider>> = Arc::new(best_embedder());
    let texts: Vec<&str> = to_embed.iter().map(|(_, t)| t.as_str()).collect();
    let batched = embed_in_batches(&**embedder, &texts);
    // A symbol with no vector here is picked up again by the next update (it is
    // asked for again while pgvector lacks it), so the shortfall is reported and
    // not recorded: remote storage has no generation marker to hold back.
    let shortfall = batched.shortfall(to_embed.len());
    if shortfall > 0 {
        let reason = batched.failure.clone().unwrap_or_default();
        eprintln!("[embeddings] {shortfall} symbol(s) not embedded: {reason}");
        crate::last_run::note("symbols not embedded", shortfall as u64, &reason);
    }
    let all: Vec<(String, Vec<f32>)> = batched
        .vectors
        .into_iter()
        .map(|(i, v)| (to_embed[i].0.clone(), v))
        .collect();
    let count = all.len();
    pg.upsert_embeddings_bulk(&all, "symbol")?;

    // Clean up orphan embeddings — cheap ID-only query from Neo4j
    let valid_ids: std::collections::HashSet<String> = backend
        .raw_query(&format!(
            "MATCH (s:Symbol) WHERE {in_view} RETURN s.id, s.file"
        ))?
        .into_iter()
        .filter(|r| !ignored.skips(r.get(1).map_or("", String::as_str)))
        .filter_map(|r| r.into_iter().next())
        .collect();
    let orphans: Vec<String> = existing_ids
        .into_iter()
        .filter(|id| !valid_ids.contains(id))
        .collect();
    if !orphans.is_empty() {
        pg.delete_embeddings(&orphans)?;
    }

    Ok(count + valid_ids.len().saturating_sub(count))
}

// ---------------------------------------------------------------------------
// HNSW index (usearch) — optional acceleration for vector search
// ---------------------------------------------------------------------------

use usearch::{Index as UsearchIndex, IndexOptions, MetricKind, ScalarKind};

const HNSW_CONNECTIVITY: usize = 32;
const HNSW_EXPANSION_ADD: usize = 200;
const HNSW_EXPANSION_SEARCH: usize = 256;
const HNSW_OVERSAMPLE: usize = 20;

static HNSW_CACHE: OnceLock<Mutex<IdleCache<CachedHnsw>>> = OnceLock::new();

struct CachedHnsw {
    path: PathBuf,
    modified: std::time::SystemTime,
    index: UsearchIndex,
    id_map: Vec<String>,
}

fn hnsw_cache_lock() -> &'static Mutex<IdleCache<CachedHnsw>> {
    HNSW_CACHE.get_or_init(|| Mutex::new(IdleCache::default()))
}

fn hnsw_opts(dim: usize) -> IndexOptions {
    IndexOptions {
        dimensions: dim,
        metric: MetricKind::IP,
        quantization: ScalarKind::F32,
        connectivity: HNSW_CONNECTIVITY,
        expansion_add: HNSW_EXPANSION_ADD,
        ..IndexOptions::default()
    }
}

/// Build an HNSW index from embeddings and save to disk.
/// Returns the number of vectors indexed.
pub fn build_hnsw_index(
    embeddings: &[(String, Vec<f32>)],
    index_path: &Path,
    embeddings_path: &Path,
) -> Result<usize> {
    build_hnsw_index_with(
        embeddings,
        index_path,
        embeddings_path,
        hnsw_build_threads(),
    )
}

/// Threads an HNSW build may use: this process's budget (`pools`), so the
/// daemon's rewrite takes its few threads instead of every core; a foreground
/// command (budget 0 = unbounded) keeps every core.
fn hnsw_build_threads() -> usize {
    match crate::pools::max_threads() {
        0 => std::thread::available_parallelism().map_or(4, |t| t.get()),
        n => n,
    }
}

/// [`build_hnsw_index`] on exactly `threads` threads (measured by `search_perf`).
#[doc(hidden)]
pub fn build_hnsw_index_with(
    embeddings: &[(String, Vec<f32>)],
    index_path: &Path,
    embeddings_path: &Path,
    threads: usize,
) -> Result<usize> {
    if embeddings.is_empty() {
        return Ok(0);
    }

    let dim = embeddings[0].1.len();
    let n = embeddings.len();
    let threads = threads.max(1);

    let index =
        UsearchIndex::new(&hnsw_opts(dim)).map_err(|e| anyhow::anyhow!("usearch create: {e}"))?;
    index
        .reserve(n)
        .map_err(|e| anyhow::anyhow!("usearch reserve: {e}"))?;

    let index = std::sync::Arc::new(index);
    let chunk_size = n.div_ceil(threads);
    std::thread::scope(|s| {
        for (chunk_idx, chunk) in embeddings.chunks(chunk_size).enumerate() {
            let idx = std::sync::Arc::clone(&index);
            let offset = chunk_idx * chunk_size;
            s.spawn(move || {
                for (i, (_, v)) in chunk.iter().enumerate() {
                    let _ = idx.add((offset + i) as u64, v);
                }
            });
        }
    });

    let tmp_index_path = atomic_tmp_path(index_path);
    let tmp_index_str = tmp_index_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 temp index path"))?;
    index
        .save(tmp_index_str)
        .map_err(|e| anyhow::anyhow!("usearch save: {e}"))?;
    std::fs::rename(&tmp_index_path, index_path).context("atomically replace hnsw index file")?;

    let emb_mtime = std::fs::metadata(embeddings_path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    let sidecar_path = index_path.with_extension("meta");
    write_binary_sidecar(
        &sidecar_path,
        emb_mtime,
        EmbStamp::of(embeddings_path),
        dim,
        embeddings,
    )?;

    invalidate_hnsw_cache();
    Ok(n)
}

/// Bring the on-disk HNSW index in line with `embeddings`: rebuilt at or above
/// `threshold` vectors, absent below it. Below the threshold the linear scan
/// is the designed fast path and `search` never consults an index, so one on
/// disk is only a stale file rewritten with every update. The `.meta` goes
/// first: `search_hnsw` answers `None` when either file is missing, so it
/// never serves a half-removed pair.
pub fn sync_hnsw_index(
    embeddings: &[(String, Vec<f32>)],
    index_path: &Path,
    embeddings_path: &Path,
    threshold: usize,
) {
    sync_hnsw(
        embeddings,
        Err("a full sync: every vector is taken as changed".to_string()),
        index_path,
        embeddings_path,
        threshold,
    );
}

/// What an update changed since the index on disk was written.
pub struct HnswDelta<'a> {
    /// Vectors that are new or replaced.
    pub upserted: &'a [(String, Vec<f32>)],
    /// Ids that are gone.
    pub removed: &'a [String],
}

/// What a sync did to the on-disk index.
#[derive(Debug, PartialEq, Eq)]
pub enum HnswSync {
    Removed,
    Rebuilt,
    Updated,
}

/// Changes (or holes) beyond 1/this of the live vectors make a full rebuild
/// cheaper than patching, and bound how far a patched graph drifts from a
/// fresh one.
const HNSW_PATCH_LIMIT_DIVISOR: usize = 10;

/// [`sync_hnsw_index`] for an update whose changes are known: when the index
/// on disk reflects the `embeddings.bin` stamped `prior`
/// and little changed, the changed keys are removed and added in place (one
/// edited file costs milliseconds of graph work, not a rebuild of every
/// vector); otherwise it rebuilds, as `sync_hnsw_index` does.
pub fn sync_hnsw_index_delta(
    embeddings: &[(String, Vec<f32>)],
    delta: &HnswDelta,
    prior: EmbStamp,
    index_path: &Path,
    embeddings_path: &Path,
    threshold: usize,
) -> HnswSync {
    sync_hnsw(
        embeddings,
        Ok((delta, prior)),
        index_path,
        embeddings_path,
        threshold,
    )
}

/// `delta` is what a patch would apply and to which file, or why there can be none.
fn sync_hnsw(
    embeddings: &[(String, Vec<f32>)],
    delta: Result<(&HnswDelta, EmbStamp), String>,
    index_path: &Path,
    embeddings_path: &Path,
    threshold: usize,
) -> HnswSync {
    invalidate_hnsw_cache();
    if embeddings.len() < threshold {
        let _ = std::fs::remove_file(index_path.with_extension("meta"));
        let _ = std::fs::remove_file(index_path);
        return HnswSync::Removed;
    }
    let reason = match delta {
        Err(reason) => reason,
        Ok((delta, prior)) => {
            match patch_hnsw_index(embeddings.len(), delta, prior, index_path, embeddings_path) {
                Ok(Patch::Patched) => return HnswSync::Updated,
                Ok(Patch::Declined(reason)) => reason,
                Err(e) => {
                    eprintln!("warning: HNSW index patch failed ({e:#}), rebuilding it");
                    format!("the patch failed: {e:#}")
                }
            }
        }
    };
    note_hnsw_rebuild(&reason, embeddings.len());
    if let Err(e) = build_hnsw_index(embeddings, index_path, embeddings_path) {
        eprintln!("warning: HNSW index build failed ({e}), vector search will use brute-force");
        crate::last_run::note("HNSW index not built", 1, &format!("{e:#}"));
    }
    HnswSync::Rebuilt
}

/// Whether [`patch_hnsw_index`] applied the delta, or why it would not, so the
/// rebuild that follows can say what forced it.
enum Patch {
    Patched,
    Declined(String),
}

/// Every rebuild says why it happened, and counts them for the process, so a
/// slow write in the daemon log names its cause instead of looking random.
fn note_hnsw_rebuild(reason: &str, vectors: usize) {
    static REBUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = REBUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    eprintln!(
        "[hnsw] rebuilding the index over {vectors} vectors (rebuild #{n} this process): {reason}"
    );
}

/// Applies `delta` to the index on disk. `Declined` means "not patchable,
/// rebuild", with the reason: no index, one that does not reflect the
/// previous `embeddings.bin`, a different dimension, too many changes or
/// holes, or live ids that do not add up to `live_after` (so the sidecar and
/// the new embeddings disagree about what changed).
///
/// Keys are positions in the sidecar's id list. A removed or replaced id
/// leaves an empty hole at its key and an added one takes the next key, so
/// nothing already stored moves.
fn patch_hnsw_index(
    live_after: usize,
    delta: &HnswDelta,
    prior: EmbStamp,
    index_path: &Path,
    embeddings_path: &Path,
) -> Result<Patch> {
    let meta_path = index_path.with_extension("meta");
    if !index_path.exists() {
        return Ok(Patch::Declined("no index file on disk".into()));
    }
    let sidecar = read_sidecar(&std::fs::read(&meta_path).context("read hnsw sidecar")?)?;
    if sidecar.stamp != Some(prior) {
        return Ok(Patch::Declined(format!(
            "the index reflects a different embeddings.bin (sidecar stamp {:?}, expected {:?})",
            sidecar.stamp, prior
        )));
    }
    let dim = sidecar.dim;
    let mut ids = sidecar.ids;
    let mut key_of: std::collections::HashMap<String, usize> = ids
        .iter()
        .enumerate()
        .filter(|(_, id)| !id.is_empty())
        .map(|(key, id)| (id.clone(), key))
        .collect();
    let changes = delta.upserted.len() + delta.removed.len();
    if delta.upserted.iter().any(|(_, v)| v.len() != dim) {
        return Ok(Patch::Declined(format!(
            "a vector's dimension differs from the index's ({dim})"
        )));
    }
    if changes * HNSW_PATCH_LIMIT_DIVISOR > key_of.len() {
        return Ok(Patch::Declined(format!(
            "{changes} changed vectors exceed 1/{HNSW_PATCH_LIMIT_DIVISOR} of the {} indexed",
            key_of.len()
        )));
    }

    let index = UsearchIndex::new(&hnsw_opts(dim)).map_err(|e| anyhow::anyhow!("usearch: {e}"))?;
    let path_str = index_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 index path"))?;
    index
        .load(path_str)
        .map_err(|e| anyhow::anyhow!("usearch load: {e}"))?;
    index
        .reserve(index.size() + delta.upserted.len())
        .map_err(|e| anyhow::anyhow!("usearch reserve: {e}"))?;

    let mut drop_key = |id: &str, ids: &mut Vec<String>| -> Result<()> {
        if let Some(key) = key_of.remove(id) {
            index
                .remove(key as u64)
                .map_err(|e| anyhow::anyhow!("usearch remove: {e}"))?;
            ids[key].clear();
        }
        Ok(())
    };
    for id in delta.removed {
        drop_key(id, &mut ids)?;
    }
    let mut added: Vec<(usize, &str)> = Vec::with_capacity(delta.upserted.len());
    for (id, vector) in delta.upserted {
        drop_key(id, &mut ids)?;
        let key = ids.len();
        ids.push(id.clone());
        index
            .add(key as u64, vector)
            .map_err(|e| anyhow::anyhow!("usearch add: {e}"))?;
        added.push((key, id));
    }
    for (key, id) in added {
        key_of.insert(id.to_string(), key);
    }
    let holes = ids.len() - key_of.len();
    if key_of.len() != live_after {
        return Ok(Patch::Declined(format!(
            "{} live ids after the patch, but the embeddings hold {live_after}",
            key_of.len()
        )));
    }
    if holes * HNSW_PATCH_LIMIT_DIVISOR > key_of.len() {
        return Ok(Patch::Declined(format!(
            "{holes} holes exceed 1/{HNSW_PATCH_LIMIT_DIVISOR} of the {} live vectors",
            key_of.len()
        )));
    }

    let tmp_index_path = atomic_tmp_path(index_path);
    let tmp_index_str = tmp_index_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 temp index path"))?;
    index
        .save(tmp_index_str)
        .map_err(|e| anyhow::anyhow!("usearch save: {e}"))?;
    std::fs::rename(&tmp_index_path, index_path).context("atomically replace hnsw index file")?;
    write_sidecar_ids(
        &meta_path,
        mtime_secs(embeddings_path),
        EmbStamp::of(embeddings_path),
        dim,
        &ids.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    Ok(Patch::Patched)
}

/// Invalidate the HNSW cache.
pub fn invalidate_hnsw_cache() {
    let removed = hnsw_cache_lock()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    drop(removed);
}

/// Release both lower-level caches, including the separate vector copy.
pub fn invalidate_caches() {
    invalidate_embeddings_cache();
    invalidate_hnsw_cache();
}

/// Called by long-lived workers/daemons even while client transports stay open.
pub fn evict_idle_caches(timeout: std::time::Duration) -> usize {
    usize::from(crate::idle_cache::evict_idle(cache_lock(), timeout))
        + usize::from(crate::idle_cache::evict_idle(hnsw_cache_lock(), timeout))
}

/// Release shared vector state after the daemon's last client and read left.
pub fn clear_unused_caches() -> usize {
    usize::from(crate::idle_cache::clear(cache_lock()))
        + usize::from(crate::idle_cache::clear(hnsw_cache_lock()))
}

/// Which `embeddings.bin` an index reflects, finer than the whole seconds
/// the freshness predicate compares: two writes inside one second (or a
/// crash between a write and the index patch that follows it) must not read
/// as the same file, because a patch applied to an index that missed a write
/// would keep the miss forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbStamp {
    nanos: u64,
    len: u64,
    /// The graph generation `embeddings.bin.generation` records (0 = none).
    /// Not a per-write counter -- it holds still across writes within one
    /// generation and is not written for an unknown one -- so it narrows the
    /// identity (a restored or copied file from another generation differs)
    /// without replacing the mtime and size.
    generation: i64,
}

impl EmbStamp {
    /// The stamp of the file at `path` now; an absent file stamps as nothing.
    pub fn of(path: &Path) -> EmbStamp {
        let meta = std::fs::metadata(path).ok();
        EmbStamp {
            nanos: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as u64),
            len: meta.map_or(0, |m| m.len()),
            generation: read_generation_marker(path).unwrap_or(0),
        }
    }
}

fn write_binary_sidecar(
    path: &Path,
    emb_mtime: std::time::SystemTime,
    stamp: EmbStamp,
    dim: usize,
    embeddings: &[(String, Vec<f32>)],
) -> Result<()> {
    let mtime_secs = emb_mtime
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    write_sidecar_ids(
        path,
        mtime_secs,
        stamp,
        dim,
        &embeddings
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
    )
}

/// The sidecar's bytes for `ids` (position = usearch key; an empty id is a
/// removed key's hole).
fn write_sidecar_ids(
    path: &Path,
    emb_mtime_secs: u64,
    stamp: EmbStamp,
    dim: usize,
    ids: &[&str],
) -> Result<()> {
    let mut buf = Vec::with_capacity(1 + 4 + 4 + 8 + ids.len() * 40);
    buf.push(1u8); // version
    buf.extend_from_slice(&(ids.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(dim as u32).to_le_bytes());
    buf.extend_from_slice(&emb_mtime_secs.to_le_bytes());
    for id in ids {
        let id_bytes = id.as_bytes();
        buf.extend_from_slice(&(id_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(id_bytes);
    }
    // After the ids, where a reader that stops at `count` ids never looks.
    buf.extend_from_slice(&stamp.nanos.to_le_bytes());
    buf.extend_from_slice(&stamp.len.to_le_bytes());
    buf.extend_from_slice(&stamp.generation.to_le_bytes());
    atomic_write(path, &buf)?;
    Ok(())
}

/// Whole seconds since the epoch of `path`'s modification time; 0 when it
/// cannot be read. The unit the sidecar records `embeddings.bin` in.
fn mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Bytes of a binary sidecar up to and including `emb_mtime_secs`:
/// `[version:u8][count:u32][dim:u32][emb_mtime_secs:u64]`. The id list that
/// follows is most of the file (8 MB at 117k symbols) and a freshness check
/// has no use for it.
const SIDECAR_HEADER_BYTES: u64 = 1 + 4 + 4 + 8;

/// The `embeddings.bin` modification time the sidecar at `path` records, read
/// from its header alone. A pre-upgrade JSON sidecar has no fixed header, so
/// that one is read whole.
fn sidecar_emb_mtime_secs(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut head = Vec::with_capacity(SIDECAR_HEADER_BYTES as usize);
    std::fs::File::open(path)
        .ok()?
        .take(SIDECAR_HEADER_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    if head.first() == Some(&b'{') {
        return read_sidecar(&std::fs::read(path).ok()?)
            .ok()
            .map(|s| s.emb_mtime_secs);
    }
    let mut r = ByteReader::new(&head, "hnsw sidecar header");
    (r.u8().ok()? == 1).then_some(())?;
    r.u32().ok()?;
    r.u32().ok()?;
    r.u64().ok()
}

/// True when the HNSW index at `index_path` can answer a query: the index and
/// its `.meta` both exist and the `.meta` names the current `embeddings.bin`.
/// The one definition of "usable" -- `search_hnsw` serves only an index this
/// accepts, and the degraded-mode check reports every index it rejects, so
/// the two cannot disagree.
pub fn hnsw_index_current(index_path: &Path, embeddings_path: &Path) -> bool {
    index_path.exists()
        && sidecar_emb_mtime_secs(&index_path.with_extension("meta"))
            == Some(mtime_secs(embeddings_path))
}

struct SidecarData {
    emb_mtime_secs: u64,
    dim: usize,
    ids: Vec<String>,
    /// Absent in a sidecar written before the stamp existed.
    stamp: Option<EmbStamp>,
}

fn read_sidecar(bytes: &[u8]) -> Result<SidecarData> {
    if bytes.is_empty() {
        anyhow::bail!("empty sidecar file");
    }
    if bytes[0] == b'{' {
        // JSON fallback for pre-upgrade sidecars
        let sidecar: serde_json::Value =
            serde_json::from_slice(bytes).context("parse json hnsw sidecar")?;
        let mtime = sidecar["emb_mtime_secs"].as_u64().unwrap_or(0);
        let dim = sidecar["dim"].as_u64().unwrap_or(256) as usize;
        let ids = sidecar["ids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        return Ok(SidecarData {
            emb_mtime_secs: mtime,
            dim,
            ids,
            stamp: None,
        });
    }
    // Binary format: [version:u8] [count:u32] [dim:u32] [emb_mtime_secs:u64] foreach: [id_len:u32] [id_bytes]
    // Binary layout, after the version byte:
    //   [count:u32] [dim:u32] [emb_mtime_secs:u64] then count * [id_len:u32][id]
    // Each id costs at least its own 4-byte length prefix.
    const ID_MIN_BYTES: usize = 4;
    let mut r = ByteReader::new(bytes, "hnsw sidecar");
    anyhow::ensure!(r.u8()? == 1, "unsupported sidecar version {}", bytes[0]);
    // `count` precedes `dim`/`emb_mtime_secs` on disk, but it can only be
    // validated against the bytes that follow the whole header -- so read the
    // trailing header fields first and check the count against what is left.
    let raw_count = r.u32()? as usize;
    let dim = r.u32()? as usize;
    let emb_mtime_secs = r.u64()?;
    let max_ids = r.remaining() / ID_MIN_BYTES;
    anyhow::ensure!(
        raw_count <= max_ids,
        "hnsw sidecar: claims {raw_count} ids but only {} bytes remain (at most {max_ids}) — corrupt",
        r.remaining()
    );
    let mut ids = Vec::with_capacity(raw_count);
    for _ in 0..raw_count {
        ids.push(r.string_u32()?);
    }
    let stamp = (r.remaining() >= 24).then(|| EmbStamp {
        nanos: r.u64().unwrap_or(0),
        len: r.u64().unwrap_or(0),
        generation: r.u64().unwrap_or(0) as i64,
    });
    Ok(SidecarData {
        emb_mtime_secs,
        dim,
        ids,
        stamp,
    })
}

/// Query result from HNSW search.
pub struct HnswResult {
    pub id: String,
    pub score: f32,
}

fn query_index(
    index: &UsearchIndex,
    id_map: &[String],
    query: &[f32],
    top_k: usize,
) -> Result<Vec<HnswResult>> {
    let fetch_k = top_k * HNSW_OVERSAMPLE;
    let results = index
        .search(query, fetch_k)
        .map_err(|e| anyhow::anyhow!("usearch search: {e}"))?;
    let out: Vec<HnswResult> = results
        .keys
        .iter()
        .zip(results.distances.iter())
        .filter_map(|(&key, &dist)| {
            let idx = key as usize;
            id_map
                .get(idx)
                .filter(|id| !id.is_empty())
                .map(|id| HnswResult {
                    id: id.clone(),
                    score: 1.0 - dist,
                })
        })
        .collect();
    Ok(out)
}

/// Search the HNSW index, returning top-k results by inner product similarity.
/// Returns None if no valid index exists (caller should fall back to brute-force).
///
/// The index is built from `embeddings.bin` itself. Where a delta stands
/// beside it, an index hit the delta replaced or removed is dropped, and the
/// delta's own vectors are scored exactly (a delta is a small fraction of the
/// store by construction), so the answer is over base and delta together.
pub fn search_hnsw(
    index_path: &Path,
    embeddings_path: &Path,
    query: &[f32],
    top_k: usize,
) -> Result<Option<Vec<HnswResult>>> {
    let Some(mut results) = search_hnsw_base(index_path, embeddings_path, query, top_k)? else {
        return Ok(None);
    };
    if let Some(delta) = delta::current_delta_cached(embeddings_path) {
        let touched: std::collections::HashSet<&str> = delta
            .upserts
            .iter()
            .map(|(id, _, _)| id.as_str())
            .chain(delta.removed.iter().map(String::as_str))
            .collect();
        results.retain(|r| !touched.contains(r.id.as_str()));
        // The index's metric is inner product, and a hit's score is
        // `1 - distance`: the inner product itself.
        results.extend(
            delta
                .upserts
                .iter()
                .filter(|(_, v, _)| v.len() == query.len())
                .map(|(id, v, _)| HnswResult {
                    id: id.clone(),
                    score: query.iter().zip(v).map(|(a, b)| a * b).sum(),
                }),
        );
        results.sort_unstable_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(top_k * HNSW_OVERSAMPLE);
    }
    Ok(Some(results))
}

/// [`search_hnsw`] over the index alone: what `embeddings.bin` held when the
/// index was last built or patched.
fn search_hnsw_base(
    index_path: &Path,
    embeddings_path: &Path,
    query: &[f32],
    top_k: usize,
) -> Result<Option<Vec<HnswResult>>> {
    if !hnsw_index_current(index_path, embeddings_path) {
        return Ok(None);
    }
    let sidecar_path = index_path.with_extension("meta");

    let canon = index_path
        .canonicalize()
        .unwrap_or_else(|_| index_path.to_path_buf());
    let idx_mtime = std::fs::metadata(index_path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);

    // Try cache first
    let mut guard = hnsw_cache_lock().lock().unwrap();
    if let Some(cached) =
        guard.get_if(|cached| cached.path == canon && cached.modified == idx_mtime)
    {
        return Ok(Some(query_index(
            &cached.index,
            &cached.id_map,
            query,
            top_k,
        )?));
    }
    drop(guard);

    // Cache miss — load the sidecar (freshness was checked above)
    let sidecar_bytes = std::fs::read(&sidecar_path).context("read hnsw sidecar")?;
    let sidecar = read_sidecar(&sidecar_bytes)?;
    let id_map = sidecar.ids;

    let dim = sidecar.dim;
    let path_str = index_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-utf8 index path"))?;
    let index = UsearchIndex::new(&hnsw_opts(dim))
        .map_err(|e| anyhow::anyhow!("usearch create for load: {e}"))?;
    index
        .view(path_str)
        .map_err(|e| anyhow::anyhow!("usearch view: {e}"))?;
    index.change_expansion_search(HNSW_EXPANSION_SEARCH);

    let out = query_index(&index, &id_map, query, top_k)?;

    let mut guard = hnsw_cache_lock().lock().unwrap();
    guard.insert(CachedHnsw {
        path: canon,
        modified: idx_mtime,
        index,
        id_map,
    });

    Ok(Some(out))
}

/// FNV-1a hash (deterministic, fast, good distribution).
fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod corrupt_input_tests {
    use super::*;

    /// #132-class regression: the entry count is an unvalidated `u32` read
    /// straight off disk, so a corrupt file names an arbitrary number of
    /// 56-byte `(String, Vec<f32>, u64)` tuples. Reserving that many up front
    /// asked glibc for ~92GB, and Rust's allocation-failure handler aborted
    /// the whole process -- no `Result`, nothing to catch, the entire test
    /// binary gone. It only reproduced on Linux because macOS overcommits.
    ///
    /// These are the exact bytes and the exact arithmetic from the CI abort:
    /// `b"garbage"` reads "garb" as 1_651_663_207, and 1_651_663_207 * 56 is
    /// 92_493_139_592 -- the byte count in the failure message.
    ///
    /// A corrupt file must be a plain `Err`, which is what the caller
    /// (`infigraph verify`) already reports as a FAIL.
    #[test]
    fn a_garbage_embeddings_file_errors_instead_of_aborting_the_process() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("embeddings.bin");
        std::fs::write(&path, b"garbage").unwrap();

        let err = load_embeddings(&path).expect_err("garbage must not parse");
        assert!(
            err.to_string().contains("corrupt"),
            "a bogus entry count must be reported as corruption, got: {err}"
        );
    }

    /// The count is only trustworthy relative to how many bytes actually
    /// follow it, so bound it by the payload rather than by a magic constant:
    /// a file claiming more entries than its own length could hold is corrupt
    /// however it was produced.
    #[test]
    fn an_entry_count_larger_than_the_payload_could_hold_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("embeddings.bin");
        // Legacy headerless payload: count = 1000, then nothing to back it up.
        let mut buf = 1000u32.to_le_bytes().to_vec();
        buf.extend_from_slice(&[0u8; 16]);
        std::fs::write(&path, &buf).unwrap();

        assert!(
            load_embeddings(&path).is_err(),
            "a count the payload cannot possibly hold must be rejected"
        );
    }

    /// The sidecar loader carries the same unvalidated count in its own
    /// header and had the same abort.
    #[test]
    fn a_sidecar_claiming_more_ids_than_it_holds_is_rejected() {
        // [version=1][count=u32::MAX][dim][emb_mtime] and no ids at all.
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());

        assert!(
            read_sidecar(&bytes).is_err(),
            "a sidecar id count beyond its own length must be rejected"
        );
    }
}

#[cfg(test)]
mod hnsw_freshness_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn vectors(n: usize) -> Vec<(String, Vec<f32>)> {
        (0..n)
            .map(|i| (format!("s{i}"), vec![i as f32 + 1.0, 1.0, 0.0, 0.0]))
            .collect()
    }

    /// A project dir holding `n` saved embeddings; returns (index, embeddings) paths.
    fn project_with(n: usize) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let emb = dir.path().join("embeddings.bin");
        save_embeddings(&emb, &vectors(n)).unwrap();
        let index = dir.path().join("hnsw_index.usearch");
        (dir, index, emb)
    }

    fn touch_forward(path: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn an_index_built_from_the_current_embeddings_is_current() {
        let (_d, index, emb) = project_with(4);
        build_hnsw_index(&vectors(4), &index, &emb).unwrap();
        assert!(hnsw_index_current(&index, &emb));
    }

    #[test]
    fn an_index_is_not_current_once_embeddings_change_or_a_file_is_absent() {
        let (_d, index, emb) = project_with(4);
        assert!(!hnsw_index_current(&index, &emb), "no index at all");
        build_hnsw_index(&vectors(4), &index, &emb).unwrap();

        touch_forward(&emb, 30);
        assert!(
            !hnsw_index_current(&index, &emb),
            "meta names an older embeddings.bin"
        );
        assert!(
            search_hnsw(&index, &emb, &[1.0, 1.0, 0.0, 0.0], 2)
                .unwrap()
                .is_none(),
            "search refuses exactly what the predicate rejects"
        );

        std::fs::remove_file(index.with_extension("meta")).unwrap();
        assert!(!hnsw_index_current(&index, &emb), "no meta");
    }

    #[test]
    fn the_predicate_reads_only_the_meta_header() {
        let (_d, index, emb) = project_with(4);
        build_hnsw_index(&vectors(4), &index, &emb).unwrap();
        let meta = index.with_extension("meta");
        // Keep the 17-byte header, drop every id: still judged by the header alone.
        let bytes = std::fs::read(&meta).unwrap();
        std::fs::write(&meta, &bytes[..17]).unwrap();
        assert!(hnsw_index_current(&index, &emb));
    }

    #[test]
    fn below_the_threshold_there_is_no_index_and_growing_back_rebuilds_it() {
        let (_d, index, emb) = project_with(3);
        sync_hnsw_index(&vectors(3), &index, &emb, 3);
        assert!(
            hnsw_index_current(&index, &emb),
            "at the threshold it builds"
        );

        save_embeddings(&emb, &vectors(2)).unwrap();
        sync_hnsw_index(&vectors(2), &index, &emb, 3);
        assert!(!index.exists(), "index removed below the threshold");
        assert!(
            !index.with_extension("meta").exists(),
            "meta removed with it"
        );
        assert!(search_hnsw(&index, &emb, &[1.0, 1.0, 0.0, 0.0], 2)
            .unwrap()
            .is_none());

        save_embeddings(&emb, &vectors(3)).unwrap();
        sync_hnsw_index(&vectors(3), &index, &emb, 3);
        assert!(hnsw_index_current(&index, &emb), "growing back rebuilds");
    }

    #[test]
    fn a_failed_hnsw_build_is_noted_on_the_active_run() {
        let (_d, index, emb) = project_with(3);
        // A directory where the index goes: the build cannot replace it.
        std::fs::create_dir(&index).unwrap();
        let run = crate::last_run::begin(crate::last_run::Kind::Embeddings);
        sync_hnsw_index(&vectors(3), &index, &emb, 3);
        let tally = run.end();
        assert!(
            tally
                .losses
                .iter()
                .any(|l| l.what == "HNSW index not built"),
            "{tally:?}"
        );
    }

    // ---- patching the index in place -----------------------------------

    const PATCH_THRESHOLD: usize = 3;

    type Vectors = Vec<(String, Vec<f32>)>;

    /// Sixty vectors, indexed and current: (project, index, embeddings, the
    /// stamp of the embeddings.bin the index reflects).
    fn indexed_sixty() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        EmbStamp,
    ) {
        let (d, index, emb) = project_with(60);
        sync_hnsw_index(&vectors(60), &index, &emb, PATCH_THRESHOLD);
        assert!(hnsw_index_current(&index, &emb));
        let prior = EmbStamp::of(&emb);
        (d, index, emb, prior)
    }

    fn top(index: &Path, emb: &Path, query: &[f32; 4]) -> Vec<String> {
        search_hnsw(index, emb, query, 1)
            .unwrap()
            .expect("index is current")
            .into_iter()
            .take(1)
            .map(|r| r.id)
            .collect()
    }

    /// `vectors(60)` with s5 replaced, s7 gone and n1 added, saved as the new
    /// `embeddings.bin`; returns the list and the delta's parts.
    fn edited_sixty(emb: &Path) -> (Vectors, Vectors, Vec<String>) {
        let upserted = vec![
            ("s5".to_string(), vec![0.0, 0.0, 5.0, 0.0]),
            ("n1".to_string(), vec![0.0, 0.0, 0.0, 5.0]),
        ];
        let mut all: Vec<(String, Vec<f32>)> = vectors(60)
            .into_iter()
            .filter(|(id, _)| id != "s7" && id != "s5")
            .collect();
        all.extend(upserted.clone());
        save_embeddings(emb, &all).unwrap();
        touch_forward(emb, 30);
        (all, upserted, vec!["s7".to_string()])
    }

    #[test]
    fn a_small_change_patches_the_index_in_place() {
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        let done = sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD);
        assert_eq!(done, HnswSync::Updated, "not a rebuild");
        assert!(hnsw_index_current(&index, &emb), "meta names the new file");
        assert_eq!(top(&index, &emb, &[0.0, 0.0, 1.0, 0.0]), ["s5"], "replaced");
        assert_eq!(top(&index, &emb, &[0.0, 0.0, 0.0, 1.0]), ["n1"], "added");
        let near_s7 = search_hnsw(&index, &emb, &[8.0, 1.0, 0.0, 0.0], 5)
            .unwrap()
            .unwrap();
        assert!(
            near_s7.iter().all(|r| r.id != "s7"),
            "a removed id is never answered: {:?}",
            near_s7.iter().map(|r| &r.id).collect::<Vec<_>>()
        );
        assert!(
            near_s7.iter().any(|r| r.id == "s6"),
            "its neighbours remain"
        );
    }

    #[test]
    fn many_patches_in_a_row_stay_exact() {
        let (_d, index, emb, mut prior) = indexed_sixty();
        let mut all = vectors(60);
        for round in 0..6usize {
            let id = format!("s{}", round * 3);
            let v = vec![0.0, 0.0, round as f32 + 2.0, 1.0];
            all.retain(|(i, _)| *i != id);
            all.push((id.clone(), v.clone()));
            save_embeddings(&emb, &all).unwrap();
            touch_forward(&emb, 30 + round as u64);
            let upserted = vec![(id.clone(), v)];
            let delta = HnswDelta {
                upserted: &upserted,
                removed: &[],
            };
            let done = sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD);
            assert_eq!(done, HnswSync::Updated, "round {round}");
            prior = EmbStamp::of(&emb);
            assert_eq!(
                top(&index, &emb, &[0.0, 0.0, round as f32 + 2.0, 1.0]),
                [id]
            );
        }
    }

    /// Regression for the bimodal daemon log (1s patched, 45-60s rebuilt): a
    /// no-op update moves the generation marker while `embeddings.bin` keeps
    /// its bytes. The next real edit captures its prior stamp AFTER that
    /// move, so the sidecar's stamp no longer matches and the patch declined,
    /// forcing a full rebuild for a one-file change.
    #[test]
    fn a_marker_only_move_keeps_the_index_patchable() {
        let (_d, index, emb, _prior) = indexed_sixty();
        record_unchanged_generation(&emb, &index, 7);
        assert!(
            hnsw_index_current(&index, &emb),
            "a no-op must not invalidate the index"
        );
        let prior = EmbStamp::of(&emb);
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        assert_eq!(
            sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD),
            HnswSync::Updated,
            "a one-file edit after a no-op must patch, not rebuild"
        );
    }

    /// A rebuild is only diagnosable if the decline says what forced it.
    #[test]
    fn a_declined_patch_says_why() {
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        let stale = EmbStamp {
            nanos: prior.nanos + 1,
            ..prior
        };
        match patch_hnsw_index(all.len(), &delta, stale, &index, &emb).unwrap() {
            Patch::Declined(reason) => assert!(
                reason.contains("different embeddings.bin"),
                "named: {reason}"
            ),
            Patch::Patched => panic!("a stale stamp must decline"),
        }
    }

    #[test]
    fn what_cannot_be_patched_is_rebuilt() {
        // An index that was current for some other embeddings.bin.
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        assert_eq!(
            sync_hnsw_index_delta(
                &all,
                &delta,
                EmbStamp {
                    nanos: prior.nanos + 1,
                    ..prior
                },
                &index,
                &emb,
                PATCH_THRESHOLD
            ),
            HnswSync::Rebuilt,
            "stale index"
        );
        assert!(hnsw_index_current(&index, &emb));

        // Live ids that do not add up: the delta forgot a removal.
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, _) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &[],
        };
        assert_eq!(
            sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD),
            HnswSync::Rebuilt,
            "inconsistent delta"
        );
        assert_eq!(top(&index, &emb, &[0.0, 0.0, 1.0, 0.0]), ["s5"]);

        // No index at all.
        let (_d, index, emb) = project_with(60);
        let upserted = vec![("n1".to_string(), vec![0.0, 0.0, 0.0, 5.0])];
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &[],
        };
        let mut all = vectors(60);
        all.extend(upserted.clone());
        save_embeddings(&emb, &all).unwrap();
        assert_eq!(
            sync_hnsw_index_delta(
                &all,
                &delta,
                EmbStamp::of(&emb),
                &index,
                &emb,
                PATCH_THRESHOLD
            ),
            HnswSync::Rebuilt,
            "no index"
        );
        assert!(hnsw_index_current(&index, &emb));
    }

    #[test]
    fn an_embeddings_write_the_index_never_saw_forces_a_rebuild() {
        // A crash between writing embeddings.bin and patching the index
        // leaves the index one write behind. The next run's "previous
        // embeddings.bin" is that write, which the index does not reflect:
        // patching it would keep the missed change forever. No pause between
        // the writes, so a whole-second comparison could not tell them apart.
        let (_d, index, emb, _) = indexed_sixty();
        let mut lost = vectors(60);
        lost[3].1 = vec![0.0, 9.0, 0.0, 0.0];
        save_embeddings(&emb, &lost).unwrap();
        let after_lost_write = EmbStamp::of(&emb);

        let mut now = lost.clone();
        now[4].1 = vec![0.0, 0.0, 9.0, 0.0];
        save_embeddings(&emb, &now).unwrap();
        let upserted = vec![now[4].clone()];
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &[],
        };
        assert_eq!(
            sync_hnsw_index_delta(
                &now,
                &delta,
                after_lost_write,
                &index,
                &emb,
                PATCH_THRESHOLD
            ),
            HnswSync::Rebuilt
        );
        assert_eq!(
            top(&index, &emb, &[0.0, 1.0, 0.0, 0.0]),
            ["s3"],
            "the missed write is in"
        );
    }

    #[test]
    fn a_patched_index_answers_like_a_fresh_one() {
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        assert_eq!(
            sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD),
            HnswSync::Updated
        );

        let (_fd, fresh_index, fresh_emb) = project_with(1);
        save_embeddings(&fresh_emb, &all).unwrap();
        build_hnsw_index(&all, &fresh_index, &fresh_emb).unwrap();

        let ids = |index: &Path, emb: &Path, q: &[f32]| -> Vec<String> {
            let mut ids: Vec<String> = search_hnsw(index, emb, q, 5)
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            ids.sort();
            ids
        };
        for q in [
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [8.0, 1.0, 0.0, 0.0],
            [30.0, 1.0, 0.0, 0.0],
            [1.0, 1.0, 1.0, 1.0],
        ] {
            assert_eq!(
                ids(&index, &emb, &q),
                ids(&fresh_index, &fresh_emb, &q),
                "query {q:?}"
            );
        }
    }

    #[test]
    fn an_embeddings_file_from_another_graph_generation_is_not_patched() {
        // Same mtime and size, different generation: a restore or a copy
        // that kept the file's times but not its place in the graph's history.
        let (_d, index, emb, prior) = indexed_sixty();
        let (all, upserted, removed) = edited_sixty(&emb);
        let delta = HnswDelta {
            upserted: &upserted,
            removed: &removed,
        };
        let other_generation = EmbStamp {
            generation: prior.generation + 1,
            ..prior
        };
        assert_eq!(
            sync_hnsw_index_delta(
                &all,
                &delta,
                other_generation,
                &index,
                &emb,
                PATCH_THRESHOLD
            ),
            HnswSync::Rebuilt
        );
    }

    #[test]
    fn a_large_change_is_rebuilt_not_patched() {
        let (_d, index, emb, prior) = indexed_sixty();
        let removed: Vec<String> = (0..10).map(|i| format!("s{i}")).collect();
        let all: Vec<(String, Vec<f32>)> = vectors(60).into_iter().skip(10).collect();
        save_embeddings(&emb, &all).unwrap();
        touch_forward(&emb, 30);
        let delta = HnswDelta {
            upserted: &[],
            removed: &removed,
        };
        assert_eq!(
            sync_hnsw_index_delta(&all, &delta, prior, &index, &emb, PATCH_THRESHOLD),
            HnswSync::Rebuilt
        );
        assert!(hnsw_index_current(&index, &emb));
    }

    #[test]
    fn below_the_threshold_nothing_is_built() {
        let (_d, index, emb) = project_with(2);
        sync_hnsw_index(&vectors(2), &index, &emb, 3);
        assert!(!index.exists());
        assert!(!index.with_extension("meta").exists());
    }
}

#[cfg(test)]
mod delta_index_tests {
    //! The HNSW index and the readers of `embeddings.bin` with a delta
    //! standing beside it (`delta`).
    use super::*;

    const THRESHOLD: usize = 3;

    fn hashed(n: usize) -> Vec<(String, Vec<f32>, u64)> {
        (0..n)
            .map(|i| {
                (
                    format!("s{i}"),
                    vec![i as f32 + 1.0, 1.0, 0.0, 0.0],
                    i as u64 + 1,
                )
            })
            .collect()
    }

    fn plain(entries: &[(String, Vec<f32>, u64)]) -> Vec<(String, Vec<f32>)> {
        entries
            .iter()
            .map(|(id, v, _)| (id.clone(), v.clone()))
            .collect()
    }

    /// Sixty hashed vectors with a current index over them:
    /// (project, index path, embeddings path).
    fn indexed_sixty() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        let emb = dir.path().join(".infigraph").join("embeddings.bin");
        let index = dir.path().join(".infigraph").join("hnsw_index.usearch");
        save_embeddings_hashed(&emb, &hashed(60)).unwrap();
        sync_hnsw_index(&plain(&hashed(60)), &index, &emb, THRESHOLD);
        assert!(hnsw_index_current(&index, &emb));
        (dir, index, emb)
    }

    /// s5 replaced, s7 removed, n1 added: written as a delta against `emb`,
    /// the way an update writes one.
    fn write_edit_as_delta(emb: &Path, index: &Path) -> delta::Delta {
        let mut d = delta::Delta::new(delta::BaseBinding::of(emb).unwrap());
        d.absorb(
            vec![
                ("s5".to_string(), vec![0.0, 0.0, 5.0, 0.0], 500),
                ("n1".to_string(), vec![0.0, 0.0, 0.0, 5.0], 900),
            ],
            &["s7".to_string()],
        );
        d.live_count = 60;
        delta::write_delta(emb, &d).unwrap();
        record_unchanged_generation(emb, index, 7);
        d
    }

    fn top(index: &Path, emb: &Path, query: &[f32; 4]) -> String {
        search_hnsw(index, emb, query, 1)
            .unwrap()
            .expect("index is current")
            .into_iter()
            .next()
            .map(|r| r.id)
            .unwrap()
    }

    fn assert_edit_is_answered(index: &Path, emb: &Path) {
        assert_eq!(top(index, emb, &[0.0, 0.0, 1.0, 0.0]), "s5", "replaced");
        assert_eq!(top(index, emb, &[0.0, 0.0, 0.0, 1.0]), "n1", "added");
        let near_s7 = search_hnsw(index, emb, &[8.0, 1.0, 0.0, 0.0], 5)
            .unwrap()
            .unwrap();
        let ids: Vec<&str> = near_s7.iter().map(|r| r.id.as_str()).collect();
        assert!(
            !ids.contains(&"s7"),
            "a removed id is never answered: {ids:?}"
        );
        assert!(ids.contains(&"s6"), "its neighbours remain: {ids:?}");
        assert_eq!(
            ids.iter().filter(|id| **id == "s5").count(),
            usize::from(ids.contains(&"s5")),
            "a replaced id is answered once, from the delta: {ids:?}"
        );
    }

    #[test]
    fn a_delta_leaves_the_base_and_the_index_alone_and_is_still_searched() {
        let (dir, index, emb) = indexed_sixty();
        let base_before = std::fs::read(&emb).unwrap();
        let index_before = std::fs::read(&index).unwrap();

        write_edit_as_delta(&emb, &index);

        assert_eq!(std::fs::read(&emb).unwrap(), base_before, "base untouched");
        assert_eq!(
            std::fs::read(&index).unwrap(),
            index_before,
            "index untouched"
        );
        assert!(hnsw_index_current(&index, &emb), "and still current");
        assert_edit_is_answered(&index, &emb);
        assert_eq!(embedding_count(dir.path()), 60, "59 kept, 1 added");

        let loaded = load_embeddings_hashed(&emb).unwrap();
        assert_eq!(loaded.len(), 60);
        assert!(loaded.iter().all(|(id, _, _)| id != "s7"));
        let s5 = loaded.iter().find(|(id, _, _)| id == "s5").unwrap();
        assert_eq!((s5.1.as_slice(), s5.2), (&[0.0, 0.0, 5.0, 0.0][..], 500));
        let hashes = load_embedding_hashes(&emb).unwrap();
        assert_eq!(
            hashes,
            loaded
                .iter()
                .map(|(id, _, h)| (id.clone(), *h))
                .collect::<Vec<_>>(),
            "the hash-only view is the same list"
        );
    }

    #[test]
    fn folding_a_delta_into_the_base_patches_the_index() {
        let (dir, index, emb) = indexed_sixty();
        let d = write_edit_as_delta(&emb, &index);
        let entries = load_embeddings_hashed(&emb).unwrap();

        let done = write_base_and_sync_index(&emb, &index, entries.clone(), d, Some(8), THRESHOLD)
            .unwrap();

        assert_eq!(done, HnswSync::Updated, "patched with what the delta held");
        assert!(!delta::delta_path(&emb).exists(), "the delta is folded in");
        assert!(hnsw_index_current(&index, &emb));
        assert_edit_is_answered(&index, &emb);
        assert_eq!(embedding_count(dir.path()), 60);
        assert_eq!(read_generation_marker(&emb), Some(8));
        assert_eq!(load_embeddings_hashed(&emb).unwrap(), entries);
    }

    #[test]
    fn a_write_that_changed_most_vectors_builds_the_index_anew() {
        let (dir, index, emb) = indexed_sixty();
        let mut d = delta::Delta::new(delta::BaseBinding::of(&emb).unwrap());
        let replaced: Vec<_> = hashed(60)
            .into_iter()
            .map(|(id, v, h)| (id, v.iter().rev().copied().collect(), h + 1))
            .filter(|(id, _, _): &(String, Vec<f32>, u64)| id != "s7")
            .collect();
        d.absorb(replaced, &["s7".to_string()]);
        let entries = d.apply(hashed(60));
        let wanted = top(&index, &emb, &[9.0, 1.0, 0.0, 0.0]);

        let done = write_base_and_sync_index(&emb, &index, entries.clone(), d, Some(8), THRESHOLD)
            .unwrap();

        assert_eq!(done, HnswSync::Rebuilt);
        assert!(hnsw_index_current(&index, &emb));
        assert_eq!(embedding_count(dir.path()), 59);
        assert_eq!(load_embeddings_hashed(&emb).unwrap(), entries);
        assert_eq!(top(&index, &emb, &[0.0, 0.0, 1.0, 9.0]), wanted);
        let all = search_hnsw(&index, &emb, &[0.0, 0.0, 1.0, 9.0], 59)
            .unwrap()
            .unwrap();
        assert!(all.iter().all(|r| r.id != "s7"), "a removed id is gone");
    }

    #[test]
    fn the_vectors_change_time_follows_the_delta() {
        let (_dir, index, emb) = indexed_sixty();
        let base_time = std::fs::metadata(&emb).unwrap().modified().unwrap();
        assert_eq!(embeddings_modified(&emb), Some(base_time));

        write_edit_as_delta(&emb, &index);
        let later = base_time + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(delta::delta_path(&emb))
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(
            embeddings_modified(&emb),
            Some(later),
            "a cache built from the symbols must see a delta write"
        );
    }
}
