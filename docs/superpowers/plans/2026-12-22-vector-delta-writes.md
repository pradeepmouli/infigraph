# Vector delta writes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An embeddings update that changes few vectors writes only those vectors, instead of rewriting `embeddings.bin` and loading, patching and saving the whole HNSW index.

**Architecture:** `embeddings.bin` becomes the *base* and keeps its format. A sibling file, `embeddings.bin.delta`, holds what changed since the base was last written whole (vectors added or replaced, ids removed) and names the base it belongs to. Every reader of the base folds the delta in below the public functions, so callers see no difference. The HNSW index stays a picture of the base; `search_hnsw` corrects its answers with the delta. When the delta outgrows a twentieth of the base, the next update writes the base whole and patches the index with everything the delta held.

**Tech Stack:** Rust, `infigraph-core` `embed` module, usearch HNSW, the existing `ByteReader`, `settings!` and atomic-write helpers.

**Spec:** `docs/superpowers/specs/2026-12-21-shared-worktree-cache-design.md`, Part 2. This plan is the first step of Part 2: delta writes on the existing file. The mapped matrix layout and Part 3 (linking the base between worktrees) are not in it; Part 3 is on hold in the spec.

## Global Constraints

- `embeddings.bin` keeps format v3 byte for byte. A build that predates the delta can still read it.
- The delta is derived data. Any doubt about it (unreadable, written against another base) means it is ignored, never an error.
- A whole write of `embeddings.bin` always removes the delta.
- The HNSW index is patched, not rebuilt, when a delta is folded in: fold at `1/20` of the base, patch limit is `1/10` (`HNSW_PATCH_LIMIT_DIVISOR`).
- Default behaviour for a store under 20,000 vectors is unchanged (whole writes).
- Off switch: `[embed] delta_writes = false` or `INFIGRAPH_EMBED_DELTA_WRITES=0`.
- Commit style and `cargo fmt` / `cargo clippy -D warnings` as in `CONTRIBUTING.md`.

## Review Focus

- **A base replaced under a delta** (restore from a snapshot, a copy from another checkout, a whole write by an older build): readers must pass over the delta. Pinned by `a_delta_written_against_another_base_is_ignored`.
- **A corrupt or truncated delta:** ignored, readers return the base. Pinned by `a_corrupt_delta_is_ignored_not_fatal`.
- **A cache that used `embeddings.bin`'s time as "the symbols changed":** the search result cache and the CLI's BM25 cache must see a delta write. Pinned by `the_vectors_change_time_follows_the_delta` (the helper); the two call sites are one line each.
- **The generation marker across a delta write:** the base's bytes do not move, so the marker moves the way it does on a no-op update and the index sidecar is re-stamped; otherwise the next fold rebuilds instead of patching. Pinned by `folding_a_delta_into_the_base_patches_the_index`.
- **A daemon and an MCP worker of different builds:** an older reader sees the base without the delta (slightly stale vectors until the next fold). An older writer rewrites the base from that view, which leaves a delta no reader applies. The next update by this build finds that file, treats every symbol as in scope once (hashes are compared, only real changes are embedded), and removes it, so a vector the delta had replaced is not left stale. Pinned by `an_unusable_delta_is_dropped_and_what_it_held_is_embedded_again`.
- **A store that grows past the index threshold inside a delta:** the index must exist once the store is large enough for it, and a delta write never builds one. A run that takes the count from below `HNSW_THRESHOLD` to at or above it writes the base whole. Not pinned by a test (the threshold is 200,000 vectors); a one-line condition, `reaches_hnsw`.
- **A reader racing a whole write:** a reader could read the old base and then the new base's delta. The delta is checked against the checksum and length of the bytes the reader actually parsed (`for_each_base_entry` returns them), not against a second look at the file.

---

### Task 1: The delta file

**Files:**
- Create: `crates/infigraph-core/src/embed/delta.rs`
- Modify: `crates/infigraph-core/src/embed/mod.rs` (`pub mod delta;`, settings)

**Interfaces:**
- Produces: `delta::BaseBinding { checksum: u64, len: u64 }` with `BaseBinding::of(&Path) -> Option<BaseBinding>`; `delta::Delta { binding, live_count: u32, upserts: Vec<(String, Vec<f32>, u64)>, removed: Vec<String> }` with `new`, `len`, `absorb(upserts, &removed)`, `apply(base)`, `apply_hashes(base)`; `delta::delta_path`, `write_delta`, `read_delta`, `current_delta`, `current_delta_cached`, `remove_delta`; `delta::DeltaPolicy { enabled, min_base }` with `from_settings`, `off`, `allows(base_count, delta_len)`; constants `DELTA_COMPACT_DIVISOR = 20`, `DELTA_MIN_BASE_VECTORS = 20_000`.
- Settings added to the `embed` group: `delta_writes: Toggle = true`, `delta_min_vectors: u64 = 20_000`.

- [x] Tests in `embed::delta::tests`: round trip and binding; another base ignored; corrupt ignored; `apply` order; `absorb` lets the later change win; the policy's two bounds.
- [x] Implement; run `cargo test -p infigraph-core --no-default-features --lib embed::delta`.

### Task 2: Readers fold the delta in

**Files:**
- Modify: `crates/infigraph-core/src/embed/mod.rs`

**Interfaces:**
- Consumes: Task 1.
- Produces: `load_embeddings`, `load_embeddings_hashed`, `load_embeddings_cached` and `embedding_count` answer for base and delta together; `load_embedding_hashes(&Path) -> Result<Vec<(String, u64)>>` (no vectors); `embeddings_modified(&Path) -> Option<SystemTime>`; the whole-file writer removes the delta.

- [x] One parser of the base, `for_each_base_entry`, behind both loaders.
- [x] `load_embeddings_cached` keys on the delta's stamp as well as the base's time.
- [x] Tests: `a_delta_leaves_the_base_and_the_index_alone_and_is_still_searched` (load, hash-only load, count), `the_vectors_change_time_follows_the_delta`.

### Task 3: The update writes a delta or folds it

**Files:**
- Modify: `crates/infigraph-core/src/embed/mod.rs` (`update_embeddings_inner`, new `write_base_and_sync_index`)

**Interfaces:**
- Consumes: Tasks 1 and 2.
- Produces: `update_embeddings` and `update_embeddings_with` unchanged in signature.

- [x] Decide what to embed from `load_embedding_hashes` (ids and hashes only).
- [x] When the store is hashed and `DeltaPolicy::allows` the delta with this run folded in: write the delta, move the generation marker with `record_unchanged_generation`, return.
- [x] Otherwise write the base whole from base, delta and this run, and patch the index with the delta's contents plus this run's (`write_base_and_sync_index`).
- [x] A delta file that `current_delta` will not return is removed, and that run compares every symbol instead of only the changed files'.
- [x] A run that takes the store across `HNSW_THRESHOLD` writes the base whole.
- [x] Tests: `folding_a_delta_into_the_base_patches_the_index` (unit); `tests/embed_delta.rs` through a real project and its daemon: one changed symbol, a removed and an added symbol, the fold after a fourth change, an unusable delta.

### Task 4: Index search and the caches

**Files:**
- Modify: `crates/infigraph-core/src/embed/mod.rs` (`search_hnsw`)
- Modify: `crates/infigraph-core/src/search/service.rs` (`CacheKey::local`)
- Modify: `crates/infigraph-cli/src/search_commands.rs` (BM25 cache freshness)

- [x] `search_hnsw` drops hits the delta replaced or removed, scores the delta's vectors by inner product, re-sorts and truncates to the same number of hits.
- [x] The search result cache key includes `embeddings.bin.delta`.
- [x] The CLI's BM25 cache compares itself with `embed::embeddings_modified`.

### Task 5: Checks

- [x] `cargo fmt --all -- --check`
- [x] `cargo clippy --workspace --all-targets --no-default-features -- -D warnings`
- [ ] `cargo test --all` with default features, and on macOS: not runnable where this was written.
- [ ] On a store of 150,000 vectors or more: compare the daemon's `[embeddings] updated` lines for one-file edits before and after.
