//! `embeddings.bin.delta`: what changed since `embeddings.bin` was last
//! written whole.
//!
//! `embeddings.bin` holds every vector, and until this file existed an update
//! that changed one symbol read all of them and wrote all of them back, then
//! loaded, patched and saved the whole HNSW index. In the daemons' own phase
//! lines that rewrite is most of an embeddings update, and its cost follows
//! the size of the store, not the size of the change
//! (`docs/superpowers/specs/2026-12-21-shared-worktree-cache-design.md`).
//!
//! So a small change is written here instead, and `embeddings.bin` (the
//! *base*) and the HNSW index built from it are left alone:
//!
//! - every reader of `embeddings.bin` (`load_embeddings` and its variants,
//!   `embedding_count`) folds this file in, so nothing above the embed module
//!   can tell the difference;
//! - `search_hnsw` drops index results the delta replaced or removed and
//!   scores the delta's own vectors exactly;
//! - when the delta outgrows `1/DELTA_COMPACT_DIVISOR` of the base, the next
//!   update writes the base whole again (which removes this file) and patches
//!   the index with everything the delta held, as an update always did.
//!
//! A delta belongs to exactly one base: it records the base's trailing
//! checksum and length, and a delta whose base is gone or different is
//! ignored (and removed by the next whole write). Ignoring it is always safe,
//! because the vectors are derived: the next update finds the symbols it
//! covered missing or changed and embeds them again.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};

use crate::byte_reader::ByteReader;

const DELTA_SUFFIX: &str = ".delta";
const DELTA_MAGIC: [u8; 4] = *b"IGD1";
const DELTA_FORMAT_VERSION: u8 = 1;

/// A delta is folded back into the base once it holds more than
/// `1/DELTA_COMPACT_DIVISOR` of the base's vectors. Half the limit at which
/// the HNSW patch gives up and rebuilds (`HNSW_PATCH_LIMIT_DIVISOR`), so the
/// index is patched at compaction, not rebuilt.
pub const DELTA_COMPACT_DIVISOR: usize = 20;

/// Below this many vectors a whole write is cheap (about 1 KB a vector) and
/// the delta is not used.
pub const DELTA_MIN_BASE_VECTORS: usize = 20_000;

/// When an update may write a delta instead of the whole file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaPolicy {
    pub enabled: bool,
    /// The smallest base (in vectors) a delta is written against.
    pub min_base: usize,
}

impl DeltaPolicy {
    /// `[embed] delta_writes` and `[embed] delta_min_vectors`.
    pub fn from_settings() -> Self {
        let settings = super::embed_settings();
        Self {
            enabled: settings.delta_writes.0,
            min_base: settings.delta_min_vectors as usize,
        }
    }

    /// Every update writes the whole file, as before the delta existed.
    pub fn off() -> Self {
        Self {
            enabled: false,
            min_base: usize::MAX,
        }
    }

    /// Whether a delta of `delta_len` entries may stand against a base of
    /// `base_count` vectors.
    pub fn allows(&self, base_count: usize, delta_len: usize) -> bool {
        self.enabled
            && base_count >= self.min_base
            && delta_len.saturating_mul(DELTA_COMPACT_DIVISOR) <= base_count
    }
}

/// Which `embeddings.bin` a delta was written against: the 8-byte checksum
/// that ends the file, and its length. Two different bases with the same
/// checksum and length are not a practical concern, and the cost of being
/// wrong is a stale vector, never a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaseBinding {
    pub checksum: u64,
    pub len: u64,
}

impl BaseBinding {
    /// The binding of the file at `emb_path` now. `None` when there is no
    /// file, or it is too small or too old a format to end in a checksum.
    pub fn of(emb_path: &Path) -> Option<BaseBinding> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(emb_path).ok()?;
        let len = file.metadata().ok()?.len();
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).ok()?;
        if magic != super::EMBEDDINGS_MAGIC || len < 5 + 4 + 8 {
            return None;
        }
        file.seek(SeekFrom::End(-8)).ok()?;
        let mut tail = [0u8; 8];
        file.read_exact(&mut tail).ok()?;
        Some(BaseBinding {
            checksum: u64::from_le_bytes(tail),
            len,
        })
    }
}

/// The changes since the base was written: vectors added or replaced, and
/// ids removed. An id is in at most one of the two.
#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    pub binding: BaseBinding,
    /// How many vectors base and delta hold together.
    pub live_count: u32,
    /// `(id, vector, input hash)`, as an `embeddings.bin` v3 entry.
    pub upserts: Vec<(String, Vec<f32>, u64)>,
    pub removed: Vec<String>,
}

impl Delta {
    pub fn new(binding: BaseBinding) -> Self {
        Self {
            binding,
            live_count: 0,
            upserts: Vec::new(),
            removed: Vec::new(),
        }
    }

    /// Entries held: what the compaction rule counts.
    pub fn len(&self) -> usize {
        self.upserts.len() + self.removed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Folds a later update into this delta: its vectors replace earlier
    /// ones for the same id, and a removed id loses its vector. A removal is
    /// kept even for an id only this delta ever added: removing an id the
    /// base does not hold is a no-op, and not asking the base keeps this
    /// free of a second pass over it.
    pub fn absorb(&mut self, upserts: Vec<(String, Vec<f32>, u64)>, removed: &[String]) {
        if !upserts.is_empty() {
            let incoming: std::collections::HashSet<&str> =
                upserts.iter().map(|(id, _, _)| id.as_str()).collect();
            self.upserts
                .retain(|(id, _, _)| !incoming.contains(id.as_str()));
            self.removed.retain(|id| !incoming.contains(id.as_str()));
            self.upserts.extend(upserts);
        }
        if !removed.is_empty() {
            let gone: std::collections::HashSet<&str> =
                removed.iter().map(String::as_str).collect();
            self.upserts
                .retain(|(id, _, _)| !gone.contains(id.as_str()));
            let already: std::collections::HashSet<String> = self.removed.iter().cloned().collect();
            self.removed
                .extend(removed.iter().filter(|id| !already.contains(*id)).cloned());
        }
    }

    /// `base` with this delta applied: a replaced id keeps its place, a
    /// removed one is dropped, and new ids follow in the delta's order.
    pub fn apply(&self, base: Vec<(String, Vec<f32>, u64)>) -> Vec<(String, Vec<f32>, u64)> {
        let replace: HashMap<&str, usize> = self
            .upserts
            .iter()
            .enumerate()
            .map(|(i, (id, _, _))| (id.as_str(), i))
            .collect();
        let removed: std::collections::HashSet<&str> =
            self.removed.iter().map(String::as_str).collect();
        let mut used = vec![false; self.upserts.len()];
        let mut out = Vec::with_capacity(base.len() + self.upserts.len());
        for entry in base {
            if removed.contains(entry.0.as_str()) {
                continue;
            }
            match replace.get(entry.0.as_str()) {
                Some(&i) => {
                    used[i] = true;
                    out.push(self.upserts[i].clone());
                }
                None => out.push(entry),
            }
        }
        out.extend(
            self.upserts
                .iter()
                .zip(&used)
                .filter(|(_, used)| !**used)
                .map(|(entry, _)| entry.clone()),
        );
        out
    }

    /// As [`Delta::apply`], over ids and input hashes only.
    pub fn apply_hashes(&self, base: Vec<(String, u64)>) -> Vec<(String, u64)> {
        let replace: HashMap<&str, u64> = self
            .upserts
            .iter()
            .map(|(id, _, h)| (id.as_str(), *h))
            .collect();
        let removed: std::collections::HashSet<&str> =
            self.removed.iter().map(String::as_str).collect();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(base.len() + self.upserts.len());
        for (id, hash) in base {
            if removed.contains(id.as_str()) {
                continue;
            }
            let hash = match replace.get(id.as_str()) {
                Some(&h) => {
                    seen.insert(id.clone());
                    h
                }
                None => hash,
            };
            out.push((id, hash));
        }
        out.extend(
            self.upserts
                .iter()
                .filter(|(id, _, _)| !seen.contains(id))
                .map(|(id, _, h)| (id.clone(), *h)),
        );
        out
    }
}

/// Where the delta of the embeddings file at `emb_path` lives.
pub fn delta_path(emb_path: &Path) -> PathBuf {
    super::marker_sibling(emb_path, DELTA_SUFFIX)
}

/// Removes the delta beside `emb_path`, if any. Called by every whole write.
pub fn remove_delta(emb_path: &Path) {
    let _ = std::fs::remove_file(delta_path(emb_path));
    invalidate_delta_cache();
}

/// Writes `delta` beside `emb_path`, atomically. Layout:
/// `[magic:4][version:u8]` then, covered by the trailing checksum,
/// `[base_checksum:u64][base_len:u64][live_count:u32]`
/// `[upserts:u32]` x `[id_len:u32][id][input_hash:u64][dim:u32][f32*dim]`
/// `[removed:u32]` x `[id_len:u32][id]`, then `[checksum:u64]` (the same
/// `DefaultHasher` scheme as `embeddings.bin`).
pub fn write_delta(emb_path: &Path, delta: &Delta) -> Result<()> {
    use std::hash::Hasher;
    let mut payload: Vec<u8> = Vec::new();
    payload.extend_from_slice(&delta.binding.checksum.to_le_bytes());
    payload.extend_from_slice(&delta.binding.len.to_le_bytes());
    payload.extend_from_slice(&delta.live_count.to_le_bytes());
    payload.extend_from_slice(&(delta.upserts.len() as u32).to_le_bytes());
    for (id, vector, hash) in &delta.upserts {
        payload.extend_from_slice(&(id.len() as u32).to_le_bytes());
        payload.extend_from_slice(id.as_bytes());
        payload.extend_from_slice(&hash.to_le_bytes());
        payload.extend_from_slice(&(vector.len() as u32).to_le_bytes());
        for v in vector {
            payload.extend_from_slice(&v.to_le_bytes());
        }
    }
    payload.extend_from_slice(&(delta.removed.len() as u32).to_le_bytes());
    for id in &delta.removed {
        payload.extend_from_slice(&(id.len() as u32).to_le_bytes());
        payload.extend_from_slice(id.as_bytes());
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(&payload);

    let path = delta_path(emb_path);
    let tmp = super::atomic_tmp_path(&path);
    {
        let file = std::fs::File::create(&tmp).context("create temp embeddings delta")?;
        let mut w = std::io::BufWriter::new(file);
        w.write_all(&DELTA_MAGIC)?;
        w.write_all(&[DELTA_FORMAT_VERSION])?;
        w.write_all(&payload)?;
        w.write_all(&hasher.finish().to_le_bytes())?;
        w.flush().context("flush temp embeddings delta")?;
    }
    std::fs::rename(&tmp, &path).context("atomically replace embeddings delta")?;
    invalidate_delta_cache();
    super::invalidate_embeddings_cache_for(emb_path);
    Ok(())
}

/// Reads the delta beside `emb_path` whatever base it names. `Ok(None)` when
/// there is no file; `Err` for one that does not parse.
pub fn read_delta(emb_path: &Path) -> Result<Option<Delta>> {
    use std::hash::Hasher;
    let path = delta_path(emb_path);
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    anyhow::ensure!(
        data.len() >= 5 + 8 && data[..4] == DELTA_MAGIC,
        "embeddings delta has no header: {}",
        path.display()
    );
    anyhow::ensure!(
        data[4] == DELTA_FORMAT_VERSION,
        "unsupported embeddings delta version: {}",
        data[4]
    );
    let payload_end = data.len() - 8;
    let payload = &data[5..payload_end];
    let stored = u64::from_le_bytes(data[payload_end..].try_into().unwrap());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(payload);
    anyhow::ensure!(
        hasher.finish() == stored,
        "embeddings delta checksum mismatch -- file is corrupt: {}",
        path.display()
    );

    let mut r = ByteReader::new(payload, "embeddings delta");
    let binding = BaseBinding {
        checksum: r.u64()?,
        len: r.u64()?,
    };
    let live_count = r.u32()?;
    const MIN_UPSERT_BYTES: usize = 4 + 8 + 4;
    let upsert_count = r.count(MIN_UPSERT_BYTES)?;
    let mut upserts = Vec::with_capacity(upsert_count);
    for _ in 0..upsert_count {
        let id = r.utf8_u32()?;
        let hash = r.u64()?;
        let dim = r.u32()? as usize;
        let float_bytes = dim
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("embeddings delta: dimension {dim} overflows"))?;
        #[allow(clippy::chunks_exact_to_as_chunks)]
        let vector: Vec<f32> = r
            .bytes(float_bytes)?
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        upserts.push((id, vector, hash));
    }
    const MIN_REMOVED_BYTES: usize = 4;
    let removed_count = r.count(MIN_REMOVED_BYTES)?;
    let mut removed = Vec::with_capacity(removed_count);
    for _ in 0..removed_count {
        removed.push(r.utf8_u32()?);
    }
    Ok(Some(Delta {
        binding,
        live_count,
        upserts,
        removed,
    }))
}

/// The delta that applies to the `embeddings.bin` at `emb_path` as it is
/// now: present, readable, and written against this very base. Anything else
/// is `None`. A delta that does not parse is reported once per process; one
/// that names another base is the ordinary leftover of an interrupted
/// compaction or a restored file and is passed over silently.
pub fn current_delta(emb_path: &Path) -> Option<Delta> {
    if !delta_path(emb_path).exists() {
        return None;
    }
    delta_for(emb_path, BaseBinding::of(emb_path))
}

/// The delta beside `emb_path` if it was written against the base with
/// `binding`: for a reader that has the base's bytes in hand and must not
/// pair them with a delta meant for a file that has since replaced them.
pub fn delta_for(emb_path: &Path, binding: Option<BaseBinding>) -> Option<Delta> {
    let binding = binding?;
    if !delta_path(emb_path).exists() {
        return None;
    }
    match read_delta(emb_path) {
        Ok(Some(delta)) if delta.binding == binding => Some(delta),
        Ok(_) => None,
        Err(e) => {
            // Once for each file: one process can read the vectors of
            // several projects, and the second unreadable one is news too.
            static WARNED: std::sync::Mutex<Vec<std::path::PathBuf>> =
                std::sync::Mutex::new(Vec::new());
            let delta = delta_path(emb_path);
            let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
            if !warned.contains(&delta) {
                eprintln!(
                    "warning: ignoring an unreadable embeddings delta at {} ({e:#}); the next \
                     embeddings update re-embeds what it held",
                    delta.display()
                );
                warned.push(delta);
            }
            None
        }
    }
}

/// What identifies a delta file on disk for the read cache: its own time and
/// size, and the base's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaStamp {
    delta: (u64, u64),
    base: (u64, u64),
}

fn file_stamp(path: &Path) -> (u64, u64) {
    std::fs::metadata(path)
        .ok()
        .map(|m| {
            let nanos = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as u64);
            (nanos, m.len())
        })
        .unwrap_or((0, 0))
}

impl DeltaStamp {
    /// `None` when there is no delta file.
    pub fn of(emb_path: &Path) -> Option<DeltaStamp> {
        let path = delta_path(emb_path);
        path.exists().then(|| DeltaStamp {
            delta: file_stamp(&path),
            base: file_stamp(emb_path),
        })
    }
}

struct CachedDelta {
    path: PathBuf,
    stamp: DeltaStamp,
    delta: Option<Arc<Delta>>,
}

static DELTA_CACHE: OnceLock<Mutex<Option<CachedDelta>>> = OnceLock::new();

fn delta_cache() -> &'static Mutex<Option<CachedDelta>> {
    DELTA_CACHE.get_or_init(|| Mutex::new(None))
}

fn invalidate_delta_cache() {
    if let Ok(mut guard) = delta_cache().lock() {
        *guard = None;
    }
}

/// [`current_delta`] for the search path, which asks on every query: one
/// delta is kept in memory for as long as neither it nor its base changes.
pub fn current_delta_cached(emb_path: &Path) -> Option<Arc<Delta>> {
    let stamp = DeltaStamp::of(emb_path)?;
    let canon = emb_path
        .canonicalize()
        .unwrap_or_else(|_| emb_path.to_path_buf());
    if let Ok(guard) = delta_cache().lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.path == canon && cached.stamp == stamp {
                return cached.delta.clone();
            }
        }
    }
    let delta = current_delta(emb_path).map(Arc::new);
    if let Ok(mut guard) = delta_cache().lock() {
        *guard = Some(CachedDelta {
            path: canon,
            stamp,
            delta: delta.clone(),
        });
    }
    delta
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, x: f32, hash: u64) -> (String, Vec<f32>, u64) {
        (id.to_string(), vec![x, 1.0 - x], hash)
    }

    fn base_file(dir: &Path, entries: &[(String, Vec<f32>, u64)]) -> PathBuf {
        let path = dir.join("embeddings.bin");
        crate::embed::save_embeddings_hashed(&path, entries).unwrap();
        path
    }

    #[test]
    fn a_delta_round_trips_and_binds_to_its_base() {
        let dir = tempfile::tempdir().unwrap();
        let path = base_file(dir.path(), &[entry("a", 0.1, 1), entry("b", 0.2, 2)]);
        let mut delta = Delta::new(BaseBinding::of(&path).unwrap());
        delta.absorb(vec![entry("b", 0.9, 22), entry("c", 0.3, 3)], &["a".into()]);
        delta.live_count = 2;
        write_delta(&path, &delta).unwrap();

        assert_eq!(read_delta(&path).unwrap(), Some(delta.clone()));
        assert_eq!(current_delta(&path), Some(delta));
    }

    #[test]
    fn a_delta_written_against_another_base_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = base_file(dir.path(), &[entry("a", 0.1, 1)]);
        let mut delta = Delta::new(BaseBinding::of(&path).unwrap());
        delta.absorb(vec![entry("b", 0.2, 2)], &[]);
        write_delta(&path, &delta).unwrap();

        // A whole write removes the delta; put the stale one back, as an
        // interrupted compaction or a restored file would leave it.
        let stale = std::fs::read(delta_path(&path)).unwrap();
        base_file(dir.path(), &[entry("a", 0.1, 1), entry("z", 0.5, 9)]);
        assert!(
            !delta_path(&path).exists(),
            "a whole write removes the delta"
        );
        std::fs::write(delta_path(&path), stale).unwrap();

        assert_eq!(current_delta(&path), None);
        let loaded = crate::embed::load_embeddings_hashed(&path).unwrap();
        assert_eq!(loaded, vec![entry("a", 0.1, 1), entry("z", 0.5, 9)]);
    }

    #[test]
    fn a_corrupt_delta_is_ignored_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = base_file(dir.path(), &[entry("a", 0.1, 1)]);
        std::fs::write(delta_path(&path), b"IGD1\x01 not a delta at all").unwrap();
        assert!(read_delta(&path).is_err());
        assert_eq!(current_delta(&path), None);
        assert_eq!(
            crate::embed::load_embeddings_hashed(&path).unwrap(),
            vec![entry("a", 0.1, 1)]
        );
    }

    #[test]
    fn apply_replaces_in_place_drops_removed_and_appends_new() {
        let binding = BaseBinding {
            checksum: 0,
            len: 0,
        };
        let mut delta = Delta::new(binding);
        delta.absorb(vec![entry("b", 0.9, 22), entry("d", 0.4, 4)], &["a".into()]);
        let base = vec![entry("a", 0.1, 1), entry("b", 0.2, 2), entry("c", 0.3, 3)];
        assert_eq!(
            delta.apply(base.clone()),
            vec![entry("b", 0.9, 22), entry("c", 0.3, 3), entry("d", 0.4, 4)]
        );
        let hashes: Vec<(String, u64)> = base.into_iter().map(|(id, _, h)| (id, h)).collect();
        assert_eq!(
            delta.apply_hashes(hashes),
            vec![("b".into(), 22), ("c".into(), 3), ("d".into(), 4)]
        );
    }

    #[test]
    fn absorb_lets_the_later_change_win() {
        let mut delta = Delta::new(BaseBinding {
            checksum: 0,
            len: 0,
        });
        delta.absorb(vec![entry("a", 0.1, 1), entry("b", 0.2, 2)], &["c".into()]);
        // a is removed, c comes back, b is replaced.
        delta.absorb(vec![entry("c", 0.3, 3), entry("b", 0.8, 8)], &["a".into()]);
        assert_eq!(delta.upserts, vec![entry("c", 0.3, 3), entry("b", 0.8, 8)]);
        assert_eq!(delta.removed, vec!["a".to_string()]);
        assert_eq!(delta.len(), 3);
    }

    #[test]
    fn the_policy_needs_a_big_enough_base_and_a_small_enough_delta() {
        let policy = DeltaPolicy {
            enabled: true,
            min_base: 100,
        };
        assert!(policy.allows(100, 5));
        assert!(!policy.allows(100, 6), "more than a twentieth compacts");
        assert!(!policy.allows(99, 1), "a small base is written whole");
        assert!(!DeltaPolicy::off().allows(1_000_000, 1));
    }
}
