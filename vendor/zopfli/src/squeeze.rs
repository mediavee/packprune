//! The squeeze functions do enhanced LZ77 compression by optimal parsing with a
//! cost model, rather than greedily choosing the longest length or using a single
//! step of lazy matching like regular implementations.
//!
//! Since the cost model is based on the Huffman tree that can only be calculated
//! after the LZ77 data is generated, there is a chicken and egg problem, and
//! multiple runs are done with updated cost models to converge to a better
//! solution.

use alloc::vec::Vec;
#[cfg(feature = "std")]
use core::cell::RefCell;

#[cfg(feature = "std")]
use log::{debug, trace};

use crate::{
    cache::{MatchCache, MatchRun},
    deflate::calculate_dynamic_block_size_from_counts,
    hash::{with_hash, ZopfliHash},
    lz77::{find_longest_match_runs, Lz77Store},
    symbols::{get_dist_symbol_extra_bits, get_length_extra_bits, get_length_symbol},
    util::{
        ZOPFLI_MAX_MATCH, ZOPFLI_MIN_MATCH, ZOPFLI_NUM_D, ZOPFLI_NUM_LL, ZOPFLI_WINDOW_MASK,
        ZOPFLI_WINDOW_SIZE,
    },
};

#[cfg(not(feature = "std"))]
#[allow(unused_imports)] // False-positive
use crate::math::F64MathExt;

/// Precomputed per-symbol costs for one DP pass.
struct CostTable {
    lit_costs: [f32; 256],
    len_costs: [f32; ZOPFLI_MAX_MATCH + 1],
    dist_costs: [f32; ZOPFLI_NUM_D],
    max_match_dist1_cost: f32,
}

impl CostTable {
    fn fixed() -> Self {
        let mut lit_costs = [0.0f32; 256];
        for (i, c) in lit_costs.iter_mut().enumerate() {
            *c = if i <= 143 { 8.0 } else { 9.0 };
        }
        let mut len_costs = [0.0f32; ZOPFLI_MAX_MATCH + 1];
        for (k, c) in len_costs.iter_mut().enumerate().skip(ZOPFLI_MIN_MATCH) {
            let lsym = get_length_symbol(k);
            let lbits = get_length_extra_bits(k);
            *c = (7 + u32::from(lsym > 279) + lbits) as f32;
        }
        let mut dist_costs = [0.0f32; ZOPFLI_NUM_D];
        for (d, c) in dist_costs.iter_mut().enumerate().take(30) {
            *c = (5 + get_dist_symbol_extra_bits(d)) as f32;
        }
        let max_match_dist1_cost = len_costs[ZOPFLI_MAX_MATCH] + dist_costs[0];
        Self {
            lit_costs,
            len_costs,
            dist_costs,
            max_match_dist1_cost,
        }
    }

    fn from_stats(stats: &SymbolStats) -> Self {
        let mut lit_costs = [0.0f32; 256];
        for (dst, &src) in lit_costs.iter_mut().zip(stats.ll_symbols[..256].iter()) {
            *dst = src as f32;
        }
        let mut len_costs = [0.0f32; ZOPFLI_MAX_MATCH + 1];
        for (k, c) in len_costs.iter_mut().enumerate().skip(ZOPFLI_MIN_MATCH) {
            let lsym = get_length_symbol(k);
            *c = (f64::from(get_length_extra_bits(k)) + stats.ll_symbols[lsym]) as f32;
        }
        let mut dist_costs = [0.0f32; ZOPFLI_NUM_D];
        for (d, c) in dist_costs.iter_mut().enumerate().take(30) {
            *c = (f64::from(get_dist_symbol_extra_bits(d)) + stats.d_symbols[d]) as f32;
        }
        let max_match_dist1_cost = len_costs[ZOPFLI_MAX_MATCH] + dist_costs[0];
        Self {
            lit_costs,
            len_costs,
            dist_costs,
            max_match_dist1_cost,
        }
    }
}

/// Reusable scratch allocations across squeeze iterations and blocks.
#[derive(Default)]
struct SqueezeScratch {
    costs: Vec<f32>,
    length_array: Vec<u16>,
    dist_array: Vec<u16>,
    path: Vec<(u16, u16)>,
    cache: MatchCache,
    temp_runs: Vec<MatchRun>,
}

impl SqueezeScratch {
    const fn new() -> Self {
        Self {
            costs: Vec::new(),
            length_array: Vec::new(),
            dist_array: Vec::new(),
            path: Vec::new(),
            cache: MatchCache::new(),
            temp_runs: Vec::new(),
        }
    }

    fn prepare_dp(&mut self, blocksize: usize) {
        let needed = blocksize + 1;
        self.costs.clear();
        self.costs.resize(needed, f32::INFINITY);
        self.costs[0] = 0.0;
        self.length_array.clear();
        self.length_array.resize(needed, 0);
        self.dist_array.clear();
        self.dist_array.resize(needed, 0);
    }

    fn trace(&mut self, size: usize) {
        self.path.clear();
        if size == 0 {
            return;
        }
        let mut index = size;
        while index > 0 {
            let lai = self.length_array[index];
            let dist = self.dist_array[index];
            let laiu = usize::from(lai);
            self.path.push((lai, dist));
            debug_assert!(laiu <= index);
            debug_assert!(laiu <= ZOPFLI_MAX_MATCH);
            debug_assert_ne!(lai, 0);
            index -= laiu;
        }
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static SQUEEZE_SCRATCH: RefCell<SqueezeScratch> = const { RefCell::new(SqueezeScratch::new()) };
}

fn with_scratch<R>(f: impl FnOnce(&mut SqueezeScratch) -> R) -> R {
    #[cfg(feature = "std")]
    {
        let mut f = Some(f);
        if let Ok(Some(res)) = SQUEEZE_SCRATCH.try_with(|cell| {
            let Ok(mut guard) = cell.try_borrow_mut() else {
                return None;
            };
            Some((f.take().unwrap())(&mut guard))
        }) {
            return res;
        }
        let mut scratch = SqueezeScratch::new();
        return (f.take().unwrap())(&mut scratch);
    }
    #[cfg(not(feature = "std"))]
    {
        let mut scratch = SqueezeScratch::new();
        f(&mut scratch)
    }
}

#[derive(Default)]
struct RanState {
    m_w: u32,
    m_z: u32,
}

impl RanState {
    const fn new() -> Self {
        Self { m_w: 1, m_z: 2 }
    }

    /// Get random number: "Multiply-With-Carry" generator of G. Marsaglia
    fn random_marsaglia(&mut self) -> u32 {
        self.m_z = 36969 * (self.m_z & 65535) + (self.m_z >> 16);
        self.m_w = 18000 * (self.m_w & 65535) + (self.m_w >> 16);
        (self.m_z << 16).wrapping_add(self.m_w)
    }
}

#[derive(Copy, Clone)]
struct SymbolStats {
    litlens: [usize; ZOPFLI_NUM_LL],
    dists: [usize; ZOPFLI_NUM_D],
    ll_symbols: [f64; ZOPFLI_NUM_LL],
    d_symbols: [f64; ZOPFLI_NUM_D],
}

impl Default for SymbolStats {
    fn default() -> Self {
        Self {
            litlens: [0; ZOPFLI_NUM_LL],
            dists: [0; ZOPFLI_NUM_D],
            ll_symbols: [0.0; ZOPFLI_NUM_LL],
            d_symbols: [0.0; ZOPFLI_NUM_D],
        }
    }
}

impl SymbolStats {
    fn randomize_stat_freqs(&mut self, state: &mut RanState) {
        fn randomize_freqs(freqs: &mut [usize], state: &mut RanState) {
            let n = freqs.len();
            for i in 0..n {
                if (state.random_marsaglia() >> 4).is_multiple_of(3) {
                    let index = state.random_marsaglia() as usize % n;
                    freqs[i] = freqs[index];
                }
            }
        }
        randomize_freqs(&mut self.litlens, state);
        randomize_freqs(&mut self.dists, state);
        self.litlens[256] = 1; // End symbol.
    }

    /// Calculates the entropy of each symbol, based on the counts of each symbol. The
    /// result is similar to the result of `length_limited_code_lengths`, but with the
    /// actual theoretical bit lengths according to the entropy. Since the resulting
    /// values are fractional, they cannot be used to encode the tree specified by
    /// DEFLATE.
    fn calculate_entropy(&mut self) {
        fn calculate_and_store_entropy(count: &[usize], bitlengths: &mut [f64]) {
            let n = count.len();
            let sum: usize = count.iter().sum();
            let log2sum = (if sum == 0 { n } else { sum } as f64).log2();

            for i in 0..n {
                if count[i] == 0 {
                    bitlengths[i] = log2sum;
                } else {
                    bitlengths[i] = log2sum - (count[i] as f64).log2();
                }
            }
        }

        calculate_and_store_entropy(&self.litlens, &mut self.ll_symbols);
        calculate_and_store_entropy(&self.dists, &mut self.d_symbols);
    }

    fn set_from_store(&mut self, store: &Lz77Store) {
        self.litlens = store.total_ll;
        self.dists = store.total_d;
        self.litlens[256] = 1;
        self.calculate_entropy();
    }
}

fn add_weighed_stat_freqs(
    stats1: &SymbolStats,
    w1: f64,
    stats2: &SymbolStats,
    w2: f64,
) -> SymbolStats {
    let mut result = SymbolStats::default();

    for i in 0..ZOPFLI_NUM_LL {
        result.litlens[i] =
            (stats1.litlens[i] as f64 * w1 + stats2.litlens[i] as f64 * w2) as usize;
    }
    for i in 0..ZOPFLI_NUM_D {
        result.dists[i] = (stats1.dists[i] as f64 * w1 + stats2.dists[i] as f64 * w2) as usize;
    }
    result.litlens[256] = 1; // End symbol.
    result
}

/// Applies the DP relaxations for the runs at offset `j`.
#[inline(always)]
fn relax_runs(
    j: usize,
    cost_j: f32,
    runs: &[MatchRun],
    cost_table: &CostTable,
    costs: &mut [f32],
    length_array: &mut [u16],
    dist_array: &mut [u16],
) {
    let Some(last) = runs.last() else {
        return;
    };
    let max_k = usize::from(last.end_len_m3) + ZOPFLI_MIN_MATCH;
    let costs_win = &mut costs[j..=j + max_k];
    let len_win = &mut length_array[j..=j + max_k];
    let dist_win = &mut dist_array[j..=j + max_k];
    let len_costs = &cost_table.len_costs[..=max_k];

    let mut k = ZOPFLI_MIN_MATCH;
    for run in runs {
        let end_k = usize::from(run.end_len_m3) + ZOPFLI_MIN_MATCH;
        let base_cost = cost_j + cost_table.dist_costs[usize::from(run.dsym)];
        let dist = run.dist;
        while k + 3 <= end_k {
            let c0 = base_cost + len_costs[k];
            let c1 = base_cost + len_costs[k + 1];
            let c2 = base_cost + len_costs[k + 2];
            let c3 = base_cost + len_costs[k + 3];
            let b0 = c0 < costs_win[k];
            let b1 = c1 < costs_win[k + 1];
            let b2 = c2 < costs_win[k + 2];
            let b3 = c3 < costs_win[k + 3];
            if b0 | b1 | b2 | b3 {
                if b0 {
                    costs_win[k] = c0;
                    len_win[k] = k as u16;
                    dist_win[k] = dist;
                }
                if b1 {
                    costs_win[k + 1] = c1;
                    len_win[k + 1] = (k + 1) as u16;
                    dist_win[k + 1] = dist;
                }
                if b2 {
                    costs_win[k + 2] = c2;
                    len_win[k + 2] = (k + 2) as u16;
                    dist_win[k + 2] = dist;
                }
                if b3 {
                    costs_win[k + 3] = c3;
                    len_win[k + 3] = (k + 3) as u16;
                    dist_win[k + 3] = dist;
                }
            }
            k += 4;
        }
        while k <= end_k {
            let new_cost = base_cost + len_costs[k];
            if new_cost < costs_win[k] {
                costs_win[k] = new_cost;
                len_win[k] = k as u16;
                dist_win[k] = dist;
            }
            k += 1;
        }
    }
}

/// First DP pass (or single-pass run): walks `ZopfliHash` once, optionally populating `scratch.cache`
/// for subsequent iterations.
fn get_best_lengths_with_hash<const POPULATE_CACHE: bool>(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    cost_table: &CostTable,
    h: &mut ZopfliHash,
    scratch: &mut SqueezeScratch,
) {
    let blocksize = inend - instart;
    scratch.prepare_dp(blocksize);
    if instart == inend {
        return;
    }

    if POPULATE_CACHE {
        scratch.cache.clear();
        scratch.cache.reserve_for_block(blocksize);
    }

    let windowstart = instart.saturating_sub(ZOPFLI_WINDOW_SIZE);
    h.reset();
    let arr = &in_data[..inend];
    h.warmup(arr, windowstart, inend);
    for i in windowstart..instart {
        h.update(arr, i);
    }

    let costs = &mut scratch.costs;
    let length_array = &mut scratch.length_array;
    let dist_array = &mut scratch.dist_array;

    let mut i = instart;
    while i < inend {
        let mut j = i - instart;
        h.update(arr, i);

        if h.same[i & ZOPFLI_WINDOW_MASK] > ZOPFLI_MAX_MATCH as u16 * 2
            && i > instart + ZOPFLI_MAX_MATCH + 1
            && i + ZOPFLI_MAX_MATCH * 2 + 1 < inend
            && h.same[(i - ZOPFLI_MAX_MATCH) & ZOPFLI_WINDOW_MASK] > ZOPFLI_MAX_MATCH as u16
        {
            if POPULATE_CACHE {
                scratch.cache.rle_skips.push(j as u32);
            }
            let symbolcost = cost_table.max_match_dist1_cost;
            for _ in 0..ZOPFLI_MAX_MATCH {
                costs[j + ZOPFLI_MAX_MATCH] = costs[j] + symbolcost;
                length_array[j + ZOPFLI_MAX_MATCH] = ZOPFLI_MAX_MATCH as u16;
                dist_array[j + ZOPFLI_MAX_MATCH] = 1;
                i += 1;
                j += 1;
                h.update(arr, i);
            }
        }

        let cost_j = costs[j];

        // Literal.
        let lit_cost = cost_table.lit_costs[usize::from(arr[i])] + cost_j;
        if lit_cost < costs[j + 1] {
            costs[j + 1] = lit_cost;
            length_array[j + 1] = 1;
            dist_array[j + 1] = 0;
        }

        // Match runs.
        if POPULATE_CACHE {
            let run_start = scratch.cache.runs.len();
            let count = find_longest_match_runs(
                h,
                arr,
                i,
                inend,
                ZOPFLI_MAX_MATCH,
                &mut scratch.cache.runs,
            );
            scratch.cache.run_counts.push(count);
            let runs = &scratch.cache.runs[run_start..run_start + usize::from(count)];
            relax_runs(j, cost_j, runs, cost_table, costs, length_array, dist_array);
        } else {
            scratch.temp_runs.clear();
            find_longest_match_runs(h, arr, i, inend, ZOPFLI_MAX_MATCH, &mut scratch.temp_runs);
            relax_runs(
                j,
                cost_j,
                &scratch.temp_runs,
                cost_table,
                costs,
                length_array,
                dist_array,
            );
        }

        i += 1;
    }

    debug_assert!(costs[blocksize] >= 0.0);
}

/// Subsequent DP passes: streams sequentially from `scratch.cache` with zero hash-table work.
fn get_best_lengths_cached(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    cost_table: &CostTable,
    scratch: &mut SqueezeScratch,
) {
    let blocksize = inend - instart;
    scratch.prepare_dp(blocksize);
    if instart == inend {
        return;
    }

    let arr = &in_data[instart..inend];
    let costs = &mut scratch.costs;
    let length_array = &mut scratch.length_array;
    let dist_array = &mut scratch.dist_array;
    let rle_skips = &scratch.cache.rle_skips;
    let run_counts = &scratch.cache.run_counts;
    let all_runs = &scratch.cache.runs;

    let mut skip_idx = 0usize;
    let mut rc_idx = 0usize;
    let mut run_idx = 0usize;
    let mut j = 0usize;

    while j < blocksize {
        if skip_idx < rle_skips.len() && rle_skips[skip_idx] as usize == j {
            skip_idx += 1;
            let symbolcost = cost_table.max_match_dist1_cost;
            for _ in 0..ZOPFLI_MAX_MATCH {
                costs[j + ZOPFLI_MAX_MATCH] = costs[j] + symbolcost;
                length_array[j + ZOPFLI_MAX_MATCH] = ZOPFLI_MAX_MATCH as u16;
                dist_array[j + ZOPFLI_MAX_MATCH] = 1;
                j += 1;
            }
        }

        let cost_j = costs[j];

        let lit_cost = cost_table.lit_costs[usize::from(arr[j])] + cost_j;
        if lit_cost < costs[j + 1] {
            costs[j + 1] = lit_cost;
            length_array[j + 1] = 1;
            dist_array[j + 1] = 0;
        }

        let count = usize::from(run_counts[rc_idx]);
        rc_idx += 1;
        let runs = &all_runs[run_idx..run_idx + count];
        run_idx += count;

        relax_runs(j, cost_j, runs, cost_table, costs, length_array, dist_array);

        j += 1;
    }

    debug_assert_eq!(skip_idx, rle_skips.len());
    debug_assert_eq!(rc_idx, run_counts.len());
    debug_assert_eq!(run_idx, all_runs.len());
    debug_assert!(costs[blocksize] >= 0.0);
}

/// Does the same as `lz77_optimal`, but optimized for the fixed tree of the
/// deflate standard.
/// The fixed tree never gives the best compression. But this gives the best
/// possible LZ77 encoding possible with the fixed tree.
/// This does not create or output any fixed tree, only LZ77 data optimized for
/// using with a fixed tree.
/// If `instart` is larger than `0`, it uses values before `instart` as starting
/// dictionary.
pub fn lz77_optimal_fixed(in_data: &[u8], instart: usize, inend: usize, store: &mut Lz77Store) {
    let cost_table = CostTable::fixed();
    with_hash(|h| {
        with_scratch(|scratch| {
            get_best_lengths_with_hash::<false>(in_data, instart, inend, &cost_table, h, scratch);
            scratch.trace(inend - instart);
            store.follow_path_with_dists(in_data, instart, inend, &scratch.path);
        });
    });
}

/// Calculates lit/len and dist pairs for given data.
/// If `instart` is larger than 0, it uses values before `instart` as starting dictionary.
pub fn lz77_optimal(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    max_iterations: u64,
    max_iterations_without_improvement: u64,
) -> Lz77Store {
    let mut currentstore = Lz77Store::new_flat();
    let mut outputstore = Lz77Store::new_flat();

    with_hash(|h| {
        with_scratch(|scratch| {
            /* Initial greedy run to seed symbol statistics. */
            currentstore.greedy(h, in_data, instart, inend);
            let mut stats = SymbolStats::default();
            stats.set_from_store(&currentstore);

            let mut beststats = SymbolStats::default();
            let mut bestcost = f64::INFINITY;
            let mut lastcost = 0.0;
            let mut ran_state = RanState::new();
            let mut lastrandomstep = u64::MAX;

            let mut iterations_without_improvement = 0;
            let mut iterations = (0..max_iterations).peekable();
            let populate_cache = max_iterations > 1;
            let mut cache_ready = false;

            while let Some(current_iteration) = iterations.next() {
                currentstore.reset();
                let cost_table = CostTable::from_stats(&stats);
                if !cache_ready {
                    if populate_cache {
                        get_best_lengths_with_hash::<true>(
                            in_data,
                            instart,
                            inend,
                            &cost_table,
                            h,
                            scratch,
                        );
                        cache_ready = true;
                    } else {
                        get_best_lengths_with_hash::<false>(
                            in_data,
                            instart,
                            inend,
                            &cost_table,
                            h,
                            scratch,
                        );
                    }
                } else {
                    get_best_lengths_cached(in_data, instart, inend, &cost_table, scratch);
                }

                scratch.trace(inend - instart);
                currentstore.follow_path_with_dists(in_data, instart, inend, &scratch.path);

                let cost = calculate_dynamic_block_size_from_counts(
                    &currentstore.total_ll,
                    &currentstore.total_d,
                );

                let improved = cost < bestcost;
                if improved {
                    iterations_without_improvement = 0;
                    core::mem::swap(&mut outputstore, &mut currentstore);
                    beststats = stats;
                    bestcost = cost;

                    debug!("Iteration {current_iteration}: {cost} bit");
                } else {
                    trace!("Iteration {current_iteration}: {cost} bit (no improvement)");

                    iterations_without_improvement += 1;
                    if iterations_without_improvement >= max_iterations_without_improvement {
                        break;
                    }
                }

                if iterations.peek().is_none() {
                    continue;
                }

                let laststats = stats;
                let latest_store = if improved {
                    &outputstore
                } else {
                    &currentstore
                };
                stats.set_from_store(latest_store);
                if lastrandomstep != u64::MAX {
                    stats = add_weighed_stat_freqs(&stats, 1.0, &laststats, 0.5);
                    stats.calculate_entropy();
                }
                if current_iteration > 5 && (cost - lastcost).abs() < f64::EPSILON {
                    stats = beststats;
                    stats.randomize_stat_freqs(&mut ran_state);
                    stats.calculate_entropy();
                    lastrandomstep = current_iteration;
                }

                lastcost = cost;
            }

            // Cap retained TLS scratch after very large blocks to keep worker-thread RSS bounded.
            const MAX_RETAINED_BLOCK: usize = 256 * 1024;
            if inend - instart > MAX_RETAINED_BLOCK {
                scratch.costs = Vec::new();
                scratch.length_array = Vec::new();
                scratch.dist_array = Vec::new();
                scratch.path = Vec::new();
                scratch.cache.shrink_if_oversized(MAX_RETAINED_BLOCK);
            }
        });
    });

    outputstore
}
