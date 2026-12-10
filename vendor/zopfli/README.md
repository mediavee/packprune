# zopfli 0.8.4: vendored performance patches

Vendored from the crates.io `zopfli` 0.8.4 source, upstream revision
[`62df3ae`](https://github.com/zopfli-rs/zopfli/tree/62df3aebea9f458558984b106f87e980d4077c2f).
Crates.io archive SHA-256: `aaf7fc5d30c28483d93805c4a5e12b05bbb52407fa67c5f8bd552374cd01fb11`.
The upstream Apache-2.0 licence (`COPYING`) and `CONTRIBUTORS` are included unchanged.

Wired through `[patch.crates-io]` in the workspace `Cargo.toml` so both direct callers
(`packprune-zip`, `packprune-codec`) and transitive callers (`oxipng`) share one optimised crate.

## Changes vs upstream 0.8.4

1. **Generation-stamped `ZopfliHash` and thread-local scratch reuse (`src/hash.rs`, `src/squeeze.rs`)**:
   - Halved `head` from 65 536 to 32 768 entries (matching `HASH_MASK = 32767`) and split `prev: [u16; 32768]`
     from `hashval` for tighter cache locality during chain walks.
   - Replaced per-reset 704 KiB zeroing with O(1) generation stamping and thread-local reuse under `std`.
   - Reused DP scratch vectors (`costs`, `length_array`, `dist_array`, `path`, match-run cache) across
     iterations and blocks; removed the 1 MiB `BufWriter` upfront allocation in `compress()` and 32 KiB
     pre-allocation in `DeflateEncoder::new()` for small inputs.
2. **Stack-allocated two-queue Huffman fast path (`src/katajainen.rs`, `src/tree.rs`)**:
   - Added an O(n) stack-allocated two-queue unconstrained Huffman pass (matching Katajainen's tie-breaking)
     that returns immediately when `max_depth <= max_bits`.
   - Replaced the `bumpalo` arena in the bounded package-merge fallback with a reusable flat `Vec<Node>`
     indexed by `u16` (removing the `bumpalo` dependency from `vendor/zopfli/Cargo.toml`).
   - Replaced heap-allocated `Vec<u32>` returns with stack-buffer `_into` functions and `const` fixed tables.
3. **Single-scan RLE tree cost and buffered bit writer (`src/deflate.rs`)**:
   - `best_tree_encoding` scans `ll_lengths` + `d_lengths` once, extracts runs of length `>= 3`, skips
     `(use_16, use_17, use_18)` modes whose triggers are absent, and deduplicates identical `clcounts` before
     computing CLCL code lengths.
   - `get_dynamic_lengths_from_counts` skips the second Katajainen + tree-size pass when
     `optimize_huffman_for_rle` leaves counts or code lengths unchanged, and computes extra bits once.
   - `add_lz77_block_auto_type` reuses the dynamic code lengths computed during block-type selection.
   - `blocksplit_attempt` skips merging into a second `Lz77Store` and unused `totalcost` calculation when
     there is only one block (`npoints == 0`).
   - `BitwiseWriter` buffers bits in a `u64` accumulator + 4 KiB byte buffer and uses `u32::reverse_bits()`.
4. **Overflow-free streaming match-run cache and `dist_array` path tracing (`src/cache.rs`, `src/lz77.rs`, `src/squeeze.rs`)**:
   - `find_longest_match_runs` emits compact 4-byte `MatchRun { end_len_m3, dsym, dist }` segments directly
     from the hash chain walk, eliminating `sublen[259]` unpacking/repacking and `ZOPFLI_CACHE_LENGTH = 8`
     overflow misses.
   - Subsequent squeeze iterations stream sequentially from `MatchCache` using precomputed `f32`
     `CostTable` arrays and 4-wide unrolled DP relaxation with zero `ZopfliHash` updates or chain walks.
   - Storing `dist_array` during DP lets `follow_path_with_dists` emit the optimal path directly without
     re-running `ZopfliHash` or `find_longest_match`.
   - `Lz77Store::new_flat()` skips cumulative histogram maintenance inside `lz77_optimal` and `fixedstore`,
     and `lz77_optimal` swaps `outputstore`/`currentstore` instead of cloning.
   - `get_match` adds `u64` and `u32` chunks after `u128`; `find_longest_match_core` hoists loop invariants
     and rejects hash collisions on both `array[pos + bestlength]` and `array[pos]`.
5. **Incremental blocksplitter (`src/blocksplitter.rs`)**:
   - Lowered the linear-scan cutoff in `blocksplit_lz77` from 1 024 to 64 (using the 9-point search
     above 64, which cuts split evaluations dramatically on small 16×16/32×32 PNGs and JSON models;
     measured full-pack output deltas vs upstream 0.8.4: `faithful-32x` -0.0101%, `guns-plus-plus`
     -0.0063%, `ctm-overhaul` +0.0021%, `enhanced-audio` +0.00005%; 200 small PNG IDAT micro-bench
     +0.0269%).
   - `find_minimum_small` (`end - start < 64`) maintains left/right histograms, byte ranges and
     fixed-tree bit counts in O(1) per step instead of recomputing them from scratch.

All changes preserve deterministic, RFC 1950/1951/1952 compliant output.
