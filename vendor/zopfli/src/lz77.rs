use alloc::vec::Vec;
use core::cmp;

use crate::{
    cache::MatchRun,
    hash::{Which, ZopfliHash},
    symbols::{get_dist_symbol, get_length_symbol},
    util::{
        ZOPFLI_MAX_CHAIN_HITS, ZOPFLI_MAX_MATCH, ZOPFLI_MIN_MATCH, ZOPFLI_NUM_D, ZOPFLI_NUM_LL,
        ZOPFLI_WINDOW_MASK, ZOPFLI_WINDOW_SIZE,
    },
};

#[derive(Clone, Copy)]
pub enum LitLen {
    Literal(u16),
    LengthDist(u16, u16),
}

impl LitLen {
    #[inline(always)]
    pub const fn size(&self) -> usize {
        match *self {
            Self::Literal(_) => 1,
            Self::LengthDist(len, _) => len as usize,
        }
    }
}

/// Stores lit/length and dist pairs for LZ77, maintaining total symbol histograms and optionally
/// cumulative sub-range histograms for block splitting.
#[derive(Clone)]
pub struct Lz77Store {
    pub litlens: Vec<LitLen>,
    pub pos: Vec<usize>,

    pub(crate) ll_symbol: Vec<u16>,
    pub(crate) d_symbol: Vec<u16>,

    pub(crate) total_ll: [usize; ZOPFLI_NUM_LL],
    pub(crate) total_d: [usize; ZOPFLI_NUM_D],

    track_cumulative: bool,
    ll_counts: Vec<usize>,
    d_counts: Vec<usize>,
}

impl Default for Lz77Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Lz77Store {
    /// Creates a store that tracks cumulative histograms (needed for `blocksplit_lz77`).
    pub const fn new() -> Self {
        Self {
            litlens: vec![],
            pos: vec![],
            ll_symbol: vec![],
            d_symbol: vec![],
            total_ll: [0; ZOPFLI_NUM_LL],
            total_d: [0; ZOPFLI_NUM_D],
            track_cumulative: true,
            ll_counts: vec![],
            d_counts: vec![],
        }
    }

    /// Creates a lightweight store that tracks only whole-store totals (used inside `lz77_optimal`).
    pub const fn new_flat() -> Self {
        Self {
            litlens: vec![],
            pos: vec![],
            ll_symbol: vec![],
            d_symbol: vec![],
            total_ll: [0; ZOPFLI_NUM_LL],
            total_d: [0; ZOPFLI_NUM_D],
            track_cumulative: false,
            ll_counts: vec![],
            d_counts: vec![],
        }
    }

    pub fn reset(&mut self) {
        self.litlens.clear();
        self.pos.clear();
        self.ll_symbol.clear();
        self.d_symbol.clear();
        self.total_ll = [0; ZOPFLI_NUM_LL];
        self.total_d = [0; ZOPFLI_NUM_D];
        self.ll_counts.clear();
        self.d_counts.clear();
    }

    #[inline(always)]
    pub fn size(&self) -> usize {
        self.litlens.len()
    }

    pub fn reserve_additional(&mut self, additional: usize) {
        self.litlens.reserve(additional);
        self.pos.reserve(additional);
        if self.track_cumulative {
            self.ll_symbol.reserve(additional);
            self.d_symbol.reserve(additional);
        }
    }

    #[inline]
    pub fn append_store_item(&mut self, litlen: LitLen, pos: usize) {
        self.pos.push(pos);
        self.litlens.push(litlen);

        if self.track_cumulative {
            let origsize = self.litlens.len() - 1;
            let llstart = ZOPFLI_NUM_LL * (origsize / ZOPFLI_NUM_LL);
            let dstart = ZOPFLI_NUM_D * (origsize / ZOPFLI_NUM_D);

            if origsize.is_multiple_of(ZOPFLI_NUM_LL) {
                if origsize == 0 {
                    self.ll_counts.resize(ZOPFLI_NUM_LL, 0);
                } else {
                    self.ll_counts
                        .extend_from_within((origsize - ZOPFLI_NUM_LL)..origsize);
                }
            }

            if origsize.is_multiple_of(ZOPFLI_NUM_D) {
                if origsize == 0 {
                    self.d_counts.resize(ZOPFLI_NUM_D, 0);
                } else {
                    self.d_counts
                        .extend_from_within((origsize - ZOPFLI_NUM_D)..origsize);
                }
            }

            match litlen {
                LitLen::Literal(length) => {
                    let sym = usize::from(length);
                    self.ll_symbol.push(length);
                    self.d_symbol.push(0);
                    self.total_ll[sym] += 1;
                    self.ll_counts[llstart + sym] += 1;
                }
                LitLen::LengthDist(length, dist) => {
                    let len_sym = get_length_symbol(usize::from(length));
                    let dist_sym = get_dist_symbol(dist);
                    self.ll_symbol.push(len_sym as u16);
                    self.d_symbol.push(dist_sym);
                    self.total_ll[len_sym] += 1;
                    self.total_d[usize::from(dist_sym)] += 1;
                    self.ll_counts[llstart + len_sym] += 1;
                    self.d_counts[dstart + usize::from(dist_sym)] += 1;
                }
            }
        } else {
            match litlen {
                LitLen::Literal(length) => {
                    self.total_ll[usize::from(length)] += 1;
                }
                LitLen::LengthDist(length, dist) => {
                    let len_sym = get_length_symbol(usize::from(length));
                    let dist_sym = usize::from(get_dist_symbol(dist));
                    self.total_ll[len_sym] += 1;
                    self.total_d[dist_sym] += 1;
                }
            }
        }
    }

    #[inline]
    pub fn lit_len_dist(&mut self, length: u16, dist: u16, pos: usize) {
        let litlen = if dist == 0 {
            LitLen::Literal(length)
        } else {
            LitLen::LengthDist(length, dist)
        };

        self.append_store_item(litlen, pos);
    }

    /// Does LZ77 using an algorithm similar to gzip, with lazy matching, rather than
    /// with the slow but better "squeeze" implementation.
    /// The result is placed in the `Lz77Store`.
    /// If instart is larger than 0, it uses values before instart as starting
    /// dictionary.
    pub fn greedy(&mut self, h: &mut ZopfliHash, in_data: &[u8], instart: usize, inend: usize) {
        if instart == inend {
            return;
        }
        let windowstart = instart.saturating_sub(ZOPFLI_WINDOW_SIZE);
        h.reset();

        let arr = &in_data[..inend];
        h.warmup(arr, windowstart, inend);

        for i in windowstart..instart {
            h.update(arr, i);
        }

        let mut i = instart;
        let mut leng;
        let mut dist;
        let mut lengthscore;

        let mut prev_length = 0;
        let mut prev_match = 0;
        let mut prevlengthscore;
        let mut match_available = false;
        while i < inend {
            h.update(arr, i);

            let (bestdist, bestlength) =
                find_longest_match_best(h, arr, i, inend, ZOPFLI_MAX_MATCH);
            dist = bestdist;
            leng = bestlength;
            lengthscore = get_length_score(i32::from(leng), i32::from(dist));

            prevlengthscore = get_length_score(prev_length as i32, prev_match as i32);
            if match_available {
                match_available = false;
                if lengthscore > prevlengthscore + 1 {
                    self.lit_len_dist(u16::from(arr[i - 1]), 0, i - 1);
                    if (lengthscore as usize) >= ZOPFLI_MIN_MATCH
                        && usize::from(leng) < ZOPFLI_MAX_MATCH
                    {
                        match_available = true;
                        prev_length = u32::from(leng);
                        prev_match = u32::from(dist);
                        i += 1;
                        continue;
                    }
                } else {
                    leng = prev_length as u16;
                    dist = prev_match as u16;
                    verify_len_dist(arr, i - 1, dist, leng);
                    self.lit_len_dist(leng, dist, i - 1);
                    for _ in 2..leng {
                        debug_assert!(i < inend);
                        i += 1;
                        h.update(arr, i);
                    }
                    i += 1;
                    continue;
                }
            } else if (lengthscore as usize) >= ZOPFLI_MIN_MATCH
                && usize::from(leng) < ZOPFLI_MAX_MATCH
            {
                match_available = true;
                prev_length = u32::from(leng);
                prev_match = u32::from(dist);
                i += 1;
                continue;
            }

            if (lengthscore as usize) >= ZOPFLI_MIN_MATCH {
                verify_len_dist(arr, i, dist, leng);
                self.lit_len_dist(leng, dist, i);
            } else {
                leng = 1;
                self.lit_len_dist(u16::from(arr[i]), 0, i);
            }
            for _ in 1..leng {
                debug_assert!(i < inend);
                i += 1;
                h.update(arr, i);
            }
            i += 1;
        }
    }

    /// Reconstructs the LZ77 stream directly from traced `(length, dist)` pairs without re-running
    /// hash lookups.
    pub fn follow_path_with_dists(
        &mut self,
        in_data: &[u8],
        instart: usize,
        inend: usize,
        path: &[(u16, u16)],
    ) {
        if instart == inend {
            return;
        }

        self.reserve_additional(path.len());
        let arr = &in_data[..inend];
        let mut pos = instart;
        for &(mut length, dist) in path.iter().rev() {
            debug_assert!(pos < inend);

            if length >= ZOPFLI_MIN_MATCH as u16 {
                verify_len_dist(arr, pos, dist, length);
                self.lit_len_dist(length, dist, pos);
            } else {
                length = 1;
                self.lit_len_dist(u16::from(arr[pos]), 0, pos);
            }

            debug_assert!(pos + usize::from(length) <= inend);
            pos += usize::from(length);
        }
    }

    fn get_histogram_at_into(
        &self,
        lpos: usize,
        ll: &mut [usize; ZOPFLI_NUM_LL],
        d: &mut [usize; ZOPFLI_NUM_D],
    ) {
        let llpos = ZOPFLI_NUM_LL * (lpos / ZOPFLI_NUM_LL);
        let dpos = ZOPFLI_NUM_D * (lpos / ZOPFLI_NUM_D);

        ll.copy_from_slice(&self.ll_counts[llpos..llpos + ZOPFLI_NUM_LL]);
        let end = cmp::min(llpos + ZOPFLI_NUM_LL, self.size());
        for i in (lpos + 1)..end {
            ll[usize::from(self.ll_symbol[i])] -= 1;
        }

        d.copy_from_slice(&self.d_counts[dpos..dpos + ZOPFLI_NUM_D]);
        let end = cmp::min(dpos + ZOPFLI_NUM_D, self.size());
        for i in (lpos + 1)..end {
            if let LitLen::LengthDist(_, _) = self.litlens[i] {
                d[usize::from(self.d_symbol[i])] -= 1;
            }
        }
    }

    /// Gets the histogram of lit/len and dist symbols in `[lstart, lend)` into caller-provided
    /// stack buffers, without heap allocation. Does not add the end symbol 256.
    pub fn get_histogram_into(
        &self,
        lstart: usize,
        lend: usize,
        ll: &mut [usize; ZOPFLI_NUM_LL],
        d: &mut [usize; ZOPFLI_NUM_D],
    ) {
        if lstart == 0 && lend == self.size() {
            *ll = self.total_ll;
            *d = self.total_d;
            return;
        }
        if !self.track_cumulative {
            ll.fill(0);
            d.fill(0);
            for &item in &self.litlens[lstart..lend] {
                match item {
                    LitLen::Literal(lit) => ll[usize::from(lit)] += 1,
                    LitLen::LengthDist(len, dist) => {
                        ll[get_length_symbol(usize::from(len))] += 1;
                        d[usize::from(get_dist_symbol(dist))] += 1;
                    }
                }
            }
            return;
        }
        if lstart + ZOPFLI_NUM_LL * 3 > lend {
            ll.fill(0);
            d.fill(0);
            for i in lstart..lend {
                ll[usize::from(self.ll_symbol[i])] += 1;
                if let LitLen::LengthDist(_, _) = self.litlens[i] {
                    d[usize::from(self.d_symbol[i])] += 1;
                }
            }
        } else {
            self.get_histogram_at_into(lend - 1, ll, d);
            if lstart > 0 {
                let mut ll2 = [0usize; ZOPFLI_NUM_LL];
                let mut d2 = [0usize; ZOPFLI_NUM_D];
                self.get_histogram_at_into(lstart - 1, &mut ll2, &mut d2);
                for (a, &b) in ll.iter_mut().zip(ll2.iter()) {
                    *a -= b;
                }
                for (a, &b) in d.iter_mut().zip(d2.iter()) {
                    *a -= b;
                }
            }
        }
    }

    pub fn get_byte_range(&self, lstart: usize, lend: usize) -> usize {
        if lstart == lend {
            return 0;
        }

        let l = lend - 1;
        self.pos[l] + self.litlens[l].size() - self.pos[lstart]
    }
}

/// Finds how many leading bytes of `scan_arr` and `match_arr` are equal.
#[inline]
fn get_match(scan_arr: &[u8], match_arr: &[u8]) -> usize {
    let max_prefix_len = cmp::min(scan_arr.len(), match_arr.len());
    let mut i = 0;

    const CHUNK16: usize = core::mem::size_of::<u128>();
    while i + CHUNK16 <= max_prefix_len {
        let scan_chunk = u128::from_le_bytes(scan_arr[i..i + CHUNK16].try_into().unwrap());
        let match_chunk = u128::from_le_bytes(match_arr[i..i + CHUNK16].try_into().unwrap());
        let diff = scan_chunk ^ match_chunk;
        if diff != 0 {
            return i + diff.trailing_zeros() as usize / 8;
        }
        i += CHUNK16;
    }

    if i + 8 <= max_prefix_len {
        let scan_chunk = u64::from_le_bytes(scan_arr[i..i + 8].try_into().unwrap());
        let match_chunk = u64::from_le_bytes(match_arr[i..i + 8].try_into().unwrap());
        let diff = scan_chunk ^ match_chunk;
        if diff != 0 {
            return i + diff.trailing_zeros() as usize / 8;
        }
        i += 8;
    }

    if i + 4 <= max_prefix_len {
        let scan_chunk = u32::from_le_bytes(scan_arr[i..i + 4].try_into().unwrap());
        let match_chunk = u32::from_le_bytes(match_arr[i..i + 4].try_into().unwrap());
        let diff = scan_chunk ^ match_chunk;
        if diff != 0 {
            return i + diff.trailing_zeros() as usize / 8;
        }
        i += 4;
    }

    while i < max_prefix_len {
        if scan_arr[i] != match_arr[i] {
            return i;
        }
        i += 1;
    }

    max_prefix_len
}

/// Finds the longest match `(distance, length)` without recording sub-length runs (used by `greedy`).
pub fn find_longest_match_best(
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    size: usize,
    mut limit: usize,
) -> (u16, u16) {
    if size - pos < ZOPFLI_MIN_MATCH {
        return (0, 0);
    }
    if pos + limit > size {
        limit = size - pos;
    }
    let mut dummy = Vec::new();
    let (dist, len) = find_longest_match_core::<false>(h, array, pos, size, limit, &mut dummy);
    (dist, len as u16)
}

/// Finds all shortest-distance match runs at `pos`, appending them directly to `runs`.
/// Returns the number of runs appended.
pub fn find_longest_match_runs(
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    size: usize,
    mut limit: usize,
    runs: &mut Vec<MatchRun>,
) -> u16 {
    if size - pos < ZOPFLI_MIN_MATCH {
        return 0;
    }
    if pos + limit > size {
        limit = size - pos;
    }
    let (_, count) = find_longest_match_core::<true>(h, array, pos, size, limit, runs);
    count as u16
}

#[inline(always)]
fn find_longest_match_core<const RECORD_RUNS: bool>(
    h: &ZopfliHash,
    array: &[u8],
    pos: usize,
    _size: usize,
    limit: usize,
    runs_out: &mut Vec<MatchRun>,
) -> (u16, usize) {
    let mut using_hash1 = true;
    let mut prev_table = h.prev_slice(Which::Hash1);
    let hpos = pos & ZOPFLI_WINDOW_MASK;
    let same0 = h.same[hpos];
    let array_pos = array[pos];
    let (hash2_vals, hash2_tagged) = h.hash2_table_and_tagged_val();

    let mut pp = hpos;
    let mut p = usize::from(prev_table[pp]);

    let mut dist = if p < pp {
        pp - p
    } else {
        ZOPFLI_WINDOW_SIZE - p + pp
    };

    let mut bestlength = 1usize;
    let mut bestdist = 0usize;
    let mut best_u16 = u16::from_ne_bytes([array[pos], array[pos + 1]]);
    let mut chain_counter = ZOPFLI_MAX_CHAIN_HITS;
    let arrayend = pos + limit;
    let runs_start = runs_out.len();

    while dist < ZOPFLI_WINDOW_SIZE && chain_counter > 0 {
        #[cfg(debug_assertions)]
        {
            let which = if using_hash1 {
                Which::Hash1
            } else {
                Which::Hash2
            };
            debug_assert!(p < ZOPFLI_WINDOW_SIZE);
            debug_assert_eq!(p, usize::from(h.prev_slice(which)[pp]));
            debug_assert_eq!(h.hash_val_at(p, which), i32::from(h.val(which)));
            debug_assert!(dist > 0);
            debug_assert!(pos < _size);
            debug_assert!(dist <= pos);
        }

        let mut scan_offset = pos;
        let mut match_offset = pos - dist;
        let tail_pos = match_offset + bestlength - 1;
        let cand_u16 = u16::from_ne_bytes([array[tail_pos], array[tail_pos + 1]]);

        if cand_u16 == best_u16 && array[match_offset] == array_pos {
            if same0 > 2 {
                let same1 = h.same[(pos - dist) & ZOPFLI_WINDOW_MASK];
                let same = usize::from(cmp::min(cmp::min(same0, same1), limit as u16));
                scan_offset += same;
                match_offset += same;
            }
            let matched = get_match(
                &array[scan_offset..arrayend],
                &array[match_offset..arrayend],
            );
            let currentlength = (scan_offset + matched) - pos;

            if currentlength > bestlength {
                if RECORD_RUNS && currentlength >= ZOPFLI_MIN_MATCH {
                    runs_out.push(MatchRun {
                        end_len_m3: (currentlength - ZOPFLI_MIN_MATCH) as u8,
                        dsym: get_dist_symbol(dist as u16) as u8,
                        dist: dist as u16,
                    });
                }
                bestdist = dist;
                bestlength = currentlength;
                if currentlength >= limit {
                    break;
                }
                best_u16 =
                    u16::from_ne_bytes([array[pos + bestlength - 1], array[pos + bestlength]]);
            }
        }

        if using_hash1 && bestlength >= usize::from(same0) && hash2_vals[p] == hash2_tagged {
            using_hash1 = false;
            prev_table = h.prev_slice(Which::Hash2);
        }

        pp = p;
        p = usize::from(prev_table[p]);
        if p == pp {
            break;
        }

        dist += pp.wrapping_sub(p) & ZOPFLI_WINDOW_MASK;
        chain_counter -= 1;
    }

    if RECORD_RUNS {
        (bestdist as u16, runs_out.len() - runs_start)
    } else {
        (bestdist as u16, bestlength)
    }
}

/// Gets a score of the length given the distance. Typically, the score of the
/// length is the length itself, but if the distance is very long, decrease the
/// score of the length a bit to make up for the fact that long distances use large
/// amounts of extra bits.
///
/// This is not an accurate score, it is a heuristic only for the greedy LZ77
/// implementation. More accurate cost models are employed later. Making this
/// heuristic more accurate may hurt rather than improve compression.
///
/// The two direct uses of this heuristic are:
/// -avoid using a length of 3 in combination with a long distance. This only has
///  an effect if length == 3.
/// -make a slightly better choice between the two options of the lazy matching.
///
/// Indirectly, this affects:
/// -the block split points if the default of block splitting first is used, in a
///  rather unpredictable way
/// -the first zopfli run, so it affects the chance of the first run being closer
///  to the optimal output
#[inline(always)]
const fn get_length_score(length: i32, distance: i32) -> i32 {
    if distance > 1024 {
        length - 1
    } else {
        length
    }
}

#[cfg(debug_assertions)]
fn verify_len_dist(data: &[u8], pos: usize, dist: u16, length: u16) {
    for i in 0..length {
        let d1 = data[pos - usize::from(dist) + usize::from(i)];
        let d2 = data[pos + usize::from(i)];
        if d1 != d2 {
            assert_eq!(d1, d2);
            break;
        }
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
fn verify_len_dist(_data: &[u8], _pos: usize, _dist: u16, _length: u16) {}
