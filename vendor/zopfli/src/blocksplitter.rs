use alloc::vec::Vec;

#[cfg(feature = "std")]
use log::{debug, log_enabled};

use crate::{
    deflate::{
        calculate_block_size_auto_type, calculate_block_size_auto_type_from_counts,
        calculate_fixed_symbol_bits_from_counts, fixed_symbol_bits,
    },
    hash::with_hash,
    lz77::{LitLen, Lz77Store},
    util::{ZOPFLI_NUM_D, ZOPFLI_NUM_LL},
};

/// Finds minimum of function `f(i)` for `i` in `start..end` when `end - start >= 1024`
/// using 9-point recursive narrowing.
fn find_minimum_large<F: Fn(usize) -> f64>(f: F, mut start: usize, mut end: usize) -> (usize, f64) {
    const NUM: usize = 9;
    let mut p = [0; NUM];
    let mut vp = [0.0; NUM];
    let mut lastbest = f64::INFINITY;
    let mut pos = start;

    while end - start > NUM {
        let mut besti = 0;
        let mut best = f64::INFINITY;
        let multiplier = (end - start) / (NUM + 1);
        for i in 0..NUM {
            p[i] = start + (i + 1) * multiplier;
            vp[i] = f(p[i]);
            if vp[i] < best {
                best = vp[i];
                besti = i;
            }
        }
        if best > lastbest {
            break;
        }

        start = if besti == 0 { start } else { p[besti - 1] };
        end = if besti == NUM - 1 { end } else { p[besti + 1] };

        pos = p[besti];
        lastbest = best;
    }
    (pos, lastbest)
}

/// Linearly scans `i` in `(lstart + 1)..lend` maintaining left/right histograms, byte counts
/// and fixed-tree bit counts incrementally in O(1) per step.
fn find_minimum_small(lz77: &Lz77Store, lstart: usize, lend: usize) -> (usize, f64) {
    let check_fixed = lz77.size() <= 1000;
    let mut left_ll = [0usize; ZOPFLI_NUM_LL];
    let mut left_d = [0usize; ZOPFLI_NUM_D];
    let mut right_ll = [0usize; ZOPFLI_NUM_LL];
    let mut right_d = [0usize; ZOPFLI_NUM_D];

    lz77.get_histogram_into(lstart + 1, lend, &mut right_ll, &mut right_d);
    let mut right_bytes = lz77.get_byte_range(lstart + 1, lend);
    let mut right_fixed = if check_fixed {
        calculate_fixed_symbol_bits_from_counts(&right_ll, &right_d)
    } else {
        0
    };

    let first_item = lz77.litlens[lstart];
    let first_ll = usize::from(lz77.ll_symbol[lstart]);
    left_ll[first_ll] = 1;
    if let LitLen::LengthDist(_, _) = first_item {
        left_d[usize::from(lz77.d_symbol[lstart])] = 1;
    }
    let mut left_bytes = first_item.size();
    let mut left_fixed = if check_fixed {
        fixed_symbol_bits(first_item, first_ll, usize::from(lz77.d_symbol[lstart]))
    } else {
        0
    };

    let mut best = f64::INFINITY;
    let mut result = lstart + 1;

    for i in (lstart + 1)..lend {
        let v = calculate_block_size_auto_type_from_counts(
            &left_ll,
            &left_d,
            left_bytes,
            left_fixed,
            check_fixed,
        ) + calculate_block_size_auto_type_from_counts(
            &right_ll,
            &right_d,
            right_bytes,
            right_fixed,
            check_fixed,
        );
        if v < best {
            best = v;
            result = i;
        }

        if i + 1 < lend {
            let item = lz77.litlens[i];
            let lls = usize::from(lz77.ll_symbol[i]);
            let ds = usize::from(lz77.d_symbol[i]);
            left_ll[lls] += 1;
            right_ll[lls] -= 1;
            if let LitLen::LengthDist(_, _) = item {
                left_d[ds] += 1;
                right_d[ds] -= 1;
            }
            let sz = item.size();
            left_bytes += sz;
            right_bytes -= sz;
            if check_fixed {
                let fb = fixed_symbol_bits(item, lls, ds);
                left_fixed += fb;
                right_fixed -= fb;
            }
        }
    }

    (result, best)
}

fn estimate_cost(lz77: &Lz77Store, lstart: usize, lend: usize) -> f64 {
    calculate_block_size_auto_type(lz77, lstart, lend)
}

/// Finds next block to try to split, the largest of the available ones.
/// The largest is chosen to make sure that if only a limited amount of blocks is
/// requested, their sizes are spread evenly.
/// lz77size: the size of the LL77 data, which is the size of the done array here.
/// done: array indicating which blocks starting at that position are no longer
///     splittable (splitting them increases rather than decreases cost).
/// splitpoints: the splitpoints found so far.
fn find_largest_splittable_block(
    lz77size: usize,
    done: &[u8],
    splitpoints: &[usize],
) -> Option<(usize, usize)> {
    let mut longest = 0;
    let mut found = None;

    let mut last = 0;

    for &item in splitpoints {
        if done[last] == 0 && item - last > longest {
            found = Some((last, item));
            longest = item - last;
        }
        last = item;
    }

    let end = lz77size - 1;
    if done[last] == 0 && end - last > longest {
        found = Some((last, end));
    }

    found
}

/// Prints the block split points as decimal and hex values in the terminal.
#[inline]
fn print_block_split_points(lz77: &Lz77Store, lz77splitpoints: &[usize]) {
    if !log_enabled!(log::Level::Debug) {
        return;
    }

    let nlz77points = lz77splitpoints.len();
    let mut splitpoints = Vec::with_capacity(nlz77points);

    let mut pos = 0;
    if nlz77points > 0 {
        for (i, item) in lz77.litlens.iter().enumerate() {
            let length = item.size();
            if lz77splitpoints[splitpoints.len()] == i {
                splitpoints.push(pos);
                if splitpoints.len() == nlz77points {
                    break;
                }
            }
            pos += length;
        }
    }
    debug_assert_eq!(splitpoints.len(), nlz77points);

    debug!(
        "block split points: {} (hex: {})",
        splitpoints
            .iter()
            .map(|&sp| format!("{sp}"))
            .collect::<Vec<_>>()
            .join(" "),
        splitpoints
            .iter()
            .map(|&sp| format!("{sp:x}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
}

/// Does blocksplitting on LZ77 data.
/// The output splitpoints are indices in the LZ77 data.
/// maxblocks: set a limit to the amount of blocks. Set to 0 to mean no limit.
pub fn blocksplit_lz77(lz77: &Lz77Store, maxblocks: u16, splitpoints: &mut Vec<usize>) {
    if lz77.size() < 10 {
        return;
    }

    let mut numblocks = 1u32;
    let mut done = vec![0; lz77.size()];
    let mut lstart = 0;
    let mut lend = lz77.size();

    while maxblocks != 0 && numblocks < u32::from(maxblocks) {
        debug_assert!(lstart < lend);
        let (llpos, splitcost) = if lend - (lstart + 1) < 64 {
            find_minimum_small(lz77, lstart, lend)
        } else {
            find_minimum_large(
                |i| estimate_cost(lz77, lstart, i) + estimate_cost(lz77, i, lend),
                lstart + 1,
                lend,
            )
        };

        debug_assert!(llpos > lstart);
        debug_assert!(llpos < lend);

        let origcost = estimate_cost(lz77, lstart, lend);

        if splitcost > origcost || llpos == lstart + 1 || llpos == lend {
            done[lstart] = 1;
        } else {
            splitpoints.push(llpos);
            splitpoints.sort_unstable();
            numblocks += 1;
        }

        let is_finished = find_largest_splittable_block(lz77.size(), &done, splitpoints)
            .is_none_or(|(start, end)| {
                lstart = start;
                lend = end;
                lend - lstart < 10
            });

        if is_finished {
            break;
        }
    }

    print_block_split_points(lz77, splitpoints);
}

/// Does blocksplitting on uncompressed data.
/// The output splitpoints are indices in the uncompressed bytes.
///
/// in_data: uncompressed input data
/// instart: where to start splitting
/// inend: where to end splitting (not inclusive)
/// maxblocks: maximum amount of blocks to split into, or 0 for no limit
/// splitpoints: dynamic array to put the resulting split point coordinates into.
///   The coordinates are indices in the input array.
pub fn blocksplit(
    in_data: &[u8],
    instart: usize,
    inend: usize,
    maxblocks: u16,
    splitpoints: &mut Vec<usize>,
) {
    splitpoints.clear();
    let mut store = Lz77Store::new();

    with_hash(|h| {
        store.greedy(h, in_data, instart, inend);
    });

    let mut lz77splitpoints = Vec::with_capacity(maxblocks as usize);
    blocksplit_lz77(&store, maxblocks, &mut lz77splitpoints);

    let nlz77points = lz77splitpoints.len();

    let mut pos = instart;
    if nlz77points > 0 {
        for (i, item) in store.litlens.iter().enumerate() {
            let length = item.size();
            if lz77splitpoints[splitpoints.len()] == i {
                splitpoints.push(pos);
                if splitpoints.len() == nlz77points {
                    break;
                }
            }
            pos += length;
        }
    }
    debug_assert_eq!(splitpoints.len(), nlz77points);
}
