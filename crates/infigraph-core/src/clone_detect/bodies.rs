//! `.infigraph/clone-bodies.bin`: what clone detection knows about each
//! function and method body.
//!
//! A regenerable sidecar, like `embeddings.bin`: nothing in it is the only
//! copy of anything, so a missing or unreadable file only costs the body
//! signal until the next `infigraph index`. Format (little endian):
//!
//! ```text
//! [magic "IGB1"][version u8][count u32]
//! per entry: [id_len u32][id][input_hash u64][signature u64][tokens u32]
//!            [sketch: 64 x u32][dim u32][f32 x dim]
//! [fnv1a64 of everything after the version byte, u64]
//! ```
//!
//! `input_hash` is the FNV-1a of the text the embedding was made from: an
//! entry whose body text is unchanged keeps its vector and is not embedded
//! again (the same skip `embeddings.bin` v3 makes). `signature` is the FNV-1a
//! of the graph's `signature_hash` for the symbol when the entry was built, so
//! a reader can tell an entry that no longer describes the symbol from one
//! that does.

use std::path::Path;

use anyhow::{Context, Result};

use super::sketch::{Sketch, SKETCH_LEN};
use crate::byte_reader::ByteReader;
use crate::embed::{atomic_write, fnv1a64};

/// The file's name under `.infigraph/`.
pub const BODIES_FILE: &str = "clone-bodies.bin";

const MAGIC: [u8; 4] = *b"IGB1";
/// A reader refuses any other version rather than guess, and the builder then
/// rebuilds the file. Bump it whenever the text a body is embedded from, or the
/// tokens its sketch is made of, would change for an unchanged body: an old
/// entry would otherwise be compared against new ones. v2: callee, member and
/// type names are kept in the normalization (v1 replaced every identifier).
pub const FORMAT_VERSION: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct BodyEntry {
    pub id: String,
    pub input_hash: u64,
    pub signature: u64,
    /// Normalized tokens in the body: what `[clones] min_tokens` measures.
    pub token_count: u32,
    pub sketch: Sketch,
    /// Empty when no embedder could embed the body: the sketch is then the
    /// whole of this symbol's signal.
    pub embedding: Vec<f32>,
}

/// Whether a function symbol has a body to describe. A symbol only a SCIP
/// indexer found (`language == "scip"`) carries the line of its identifier and
/// no span: sittir's graph holds one per file, named after the file at line 1,
/// and no update can ever give it an entry. Everything that counts functions
/// "without a body signal" leaves these out, so that count can reach zero.
pub fn has_body_span(language: &str, start_line: usize, end_line: usize) -> bool {
    !(language == "scip" && end_line <= start_line)
}

/// The value `BodyEntry::signature` holds for a graph `signature_hash`.
pub fn signature_of(signature_hash: &str) -> u64 {
    fnv1a64(signature_hash.as_bytes())
}

/// One entry of the file as it lies there: the fields an update decides by,
/// and the bytes to copy when it keeps the entry. The vector is most of an
/// entry and is only decoded by a reader that compares bodies.
#[derive(Debug, Clone, Copy)]
pub struct Stored<'a> {
    pub id: &'a str,
    pub input_hash: u64,
    pub signature: u64,
    token_count: u32,
    /// `64 x u32`, little endian.
    sketch: &'a [u8],
    /// `dim x f32`, little endian.
    embedding: &'a [u8],
    /// The whole entry, as [`encode`] wrote it.
    bytes: &'a [u8],
}

impl Stored<'_> {
    pub fn is_embedded(&self) -> bool {
        !self.embedding.is_empty()
    }

    pub fn embedding(&self) -> Vec<f32> {
        #[allow(clippy::chunks_exact_to_as_chunks)]
        self.embedding
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    /// Whether writing `entry` in this one's place would change nothing.
    pub fn is(&self, entry: &BodyEntry) -> bool {
        let mut bytes = Vec::with_capacity(self.bytes.len());
        encode(entry, &mut bytes);
        bytes == self.bytes
    }

    fn decode(&self) -> BodyEntry {
        let mut sketch = [0u32; SKETCH_LEN];
        for (slot, c) in sketch.iter_mut().zip(self.sketch.chunks(4)) {
            *slot = u32::from_le_bytes(c.try_into().unwrap());
        }
        BodyEntry {
            id: self.id.to_string(),
            input_hash: self.input_hash,
            signature: self.signature,
            token_count: self.token_count,
            sketch,
            embedding: self.embedding(),
        }
    }
}

fn encode(entry: &BodyEntry, out: &mut Vec<u8>) {
    out.extend_from_slice(&(entry.id.len() as u32).to_le_bytes());
    out.extend_from_slice(entry.id.as_bytes());
    out.extend_from_slice(&entry.input_hash.to_le_bytes());
    out.extend_from_slice(&entry.signature.to_le_bytes());
    out.extend_from_slice(&entry.token_count.to_le_bytes());
    for slot in entry.sketch {
        out.extend_from_slice(&slot.to_le_bytes());
    }
    out.extend_from_slice(&(entry.embedding.len() as u32).to_le_bytes());
    for v in &entry.embedding {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

pub fn save(path: &Path, entries: &[BodyEntry]) -> Result<()> {
    write(path, entries.len(), |out| {
        for entry in entries {
            encode(entry, out);
        }
    })
}

/// Writes the file from the entries in `kept`, byte for byte as they were
/// read, and those in `new`, ordered by id. An id is in one of the two.
pub fn save_merged(path: &Path, kept: &[Stored<'_>], new: &[BodyEntry]) -> Result<()> {
    enum From<'a> {
        Kept(&'a [u8]),
        New(&'a BodyEntry),
    }
    let mut all: Vec<(&str, From)> = kept
        .iter()
        .map(|s| (s.id, From::Kept(s.bytes)))
        .chain(new.iter().map(|e| (e.id.as_str(), From::New(e))))
        .collect();
    all.sort_unstable_by_key(|(id, _)| *id);
    write(path, all.len(), |out| {
        out.reserve(kept.iter().map(|s| s.bytes.len()).sum());
        for (_, entry) in &all {
            match entry {
                From::Kept(bytes) => out.extend_from_slice(bytes),
                From::New(entry) => encode(entry, out),
            }
        }
    })
}

/// `entries` is what appends every entry; the header, the count and the
/// checksum around them are written here.
fn write(path: &Path, count: usize, entries: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
    let mut file = Vec::new();
    file.extend_from_slice(&MAGIC);
    file.push(FORMAT_VERSION);
    let payload = file.len();
    file.extend_from_slice(&(count as u32).to_le_bytes());
    entries(&mut file);
    let checksum = fnv1a64(&file[payload..]);
    file.extend_from_slice(&checksum.to_le_bytes());
    atomic_write(path, &file).context("write the clone bodies sidecar")
}

/// Every entry in the file, or an error naming what is wrong with it. A
/// corrupt file is an error, never a panic or a partial result.
pub fn load(path: &Path) -> Result<Vec<BodyEntry>> {
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(entries(&data, path)?.iter().map(Stored::decode).collect())
}

/// [`load`] over the file's bytes, `path` naming them in errors, with every
/// entry left where it is in them.
pub fn entries<'a>(data: &'a [u8], path: &Path) -> Result<Vec<Stored<'a>>> {
    anyhow::ensure!(
        data.len() >= MAGIC.len() + 1 + 8 && data[..4] == MAGIC,
        "{} is not a clone bodies file",
        path.display()
    );
    anyhow::ensure!(
        data[4] == FORMAT_VERSION,
        "{} has unsupported format version {}",
        path.display(),
        data[4]
    );
    let (payload, trailer) = data[5..].split_at(data.len() - 5 - 8);
    anyhow::ensure!(
        fnv1a64(payload).to_le_bytes() == trailer,
        "{} fails its checksum: the file is corrupt",
        path.display()
    );

    // An entry is at least its fixed fields with an empty id and vector.
    const MIN_ENTRY_BYTES: usize = 4 + 8 + 8 + 4 + 4 * SKETCH_LEN + 4;
    let mut r = ByteReader::new(payload, "clone bodies file");
    let count = r.count(MIN_ENTRY_BYTES)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let start = r.position();
        let id_len = r.u32()? as usize;
        let id = std::str::from_utf8(r.bytes(id_len)?)
            .context("clone bodies file: an id is not UTF-8")?;
        let input_hash = r.u64()?;
        let signature = r.u64()?;
        let token_count = r.u32()?;
        let sketch = r.bytes(4 * SKETCH_LEN)?;
        let dim = r.u32()? as usize;
        let float_bytes = dim
            .checked_mul(4)
            .context("clone bodies file: a dimension overflows")?;
        let embedding = r.bytes(float_bytes)?;
        entries.push(Stored {
            id,
            input_hash,
            signature,
            token_count,
            sketch,
            embedding,
            bytes: &payload[start..r.position()],
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, dim: usize) -> BodyEntry {
        BodyEntry {
            id: id.to_string(),
            input_hash: 7,
            signature: signature_of("abc"),
            token_count: 42,
            sketch: std::array::from_fn(|i| i as u32 * 3),
            embedding: (0..dim).map(|i| i as f32 * 0.5).collect(),
        }
    }

    fn path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join(BODIES_FILE)
    }

    #[test]
    fn entries_survive_a_round_trip_with_and_without_an_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![entry("a.rs::f", 8), entry("b.rs::g", 0)];
        save(&path(&dir), &entries).unwrap();
        assert_eq!(load(&path(&dir)).unwrap(), entries);
    }

    #[test]
    fn an_empty_file_of_entries_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        save(&path(&dir), &[]).unwrap();
        assert!(load(&path(&dir)).unwrap().is_empty());
    }

    #[test]
    fn a_flipped_byte_fails_the_checksum() {
        let dir = tempfile::tempdir().unwrap();
        save(&path(&dir), &[entry("a.rs::f", 4)]).unwrap();
        let mut bytes = std::fs::read(path(&dir)).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::write(path(&dir), bytes).unwrap();
        assert!(format!("{:#}", load(&path(&dir)).unwrap_err()).contains("checksum"));
    }

    #[test]
    fn a_truncated_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        save(&path(&dir), &[entry("a.rs::f", 4)]).unwrap();
        let bytes = std::fs::read(path(&dir)).unwrap();
        for keep in [0, 3, 5, 12, bytes.len() - 1] {
            std::fs::write(path(&dir), &bytes[..keep]).unwrap();
            assert!(load(&path(&dir)).is_err(), "kept {keep} bytes");
        }
    }

    #[test]
    fn a_count_the_bytes_cannot_hold_is_refused_before_it_allocates() {
        let dir = tempfile::tempdir().unwrap();
        let mut payload = u32::MAX.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0; 16]);
        let mut file = MAGIC.to_vec();
        file.push(FORMAT_VERSION);
        file.extend_from_slice(&payload);
        file.extend_from_slice(&fnv1a64(&payload).to_le_bytes());
        std::fs::write(path(&dir), file).unwrap();
        assert!(load(&path(&dir)).is_err());
    }

    #[test]
    fn another_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        save(&path(&dir), &[]).unwrap();
        let mut bytes = std::fs::read(path(&dir)).unwrap();
        bytes[4] = FORMAT_VERSION + 1;
        std::fs::write(path(&dir), bytes).unwrap();
        assert!(format!("{:#}", load(&path(&dir)).unwrap_err()).contains("version"));
    }
}
