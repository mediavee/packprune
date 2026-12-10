use alloc::vec::Vec;
#[cfg(feature = "std")]
use core::cell::RefCell;
use core::cmp;

use crate::util::ZOPFLI_NUM_LL;

// Bounded package merge algorithm, based on the paper
// "A Fast and Space-Economical Algorithm for Length-Limited Coding"
// (Jyrki Katajainen, Alistair Moffat, Andrew Turpin), preceded by an
// O(n) stack-allocated two-queue Huffman fast path when unconstrained
// code lengths already fit within `max_bits`.

#[derive(Clone, Copy)]
struct Leaf {
    weight: usize,
    count: u16,
}

#[derive(Clone, Copy)]
struct Node {
    weight: usize,
    count: u16,
    tail: u16,
}

const NO_TAIL: u16 = u16::MAX;

#[derive(Clone, Copy)]
struct List {
    lookahead0: u16,
    lookahead1: u16,
}

/// Calculates the bitlengths for the Huffman tree into `bit_lengths`, based on the counts of each
/// symbol. `bit_lengths` must have the same length as `frequencies` (at most 288).
pub fn length_limited_code_lengths_into(
    frequencies: &[usize],
    max_bits: usize,
    bit_lengths: &mut [u32],
) {
    let num_freqs = frequencies.len();
    assert!(num_freqs <= ZOPFLI_NUM_LL);
    assert_eq!(bit_lengths.len(), num_freqs);

    bit_lengths.fill(0);

    // Collect non-zero symbols on the stack without allocating.
    let mut leaves = [Leaf {
        weight: 0,
        count: 0,
    }; ZOPFLI_NUM_LL];
    let mut num_symbols = 0;
    for (i, &freq) in frequencies.iter().enumerate() {
        if freq != 0 {
            leaves[num_symbols] = Leaf {
                weight: freq,
                count: i as u16,
            };
            num_symbols += 1;
        }
    }

    if num_symbols <= 2 {
        for leaf in &leaves[..num_symbols] {
            bit_lengths[usize::from(leaf.count)] = 1;
        }
        return;
    }

    // Sort leaves by ascending (weight, symbol index); identical to stable sort by weight with no heap scratch.
    let leaves = &mut leaves[..num_symbols];
    leaves.sort_unstable_by_key(|l| (l.weight, l.count));

    let max_bits = cmp::min(num_symbols - 1, max_bits);
    assert!(max_bits <= 15);

    // Fast path: two-queue unconstrained Huffman on the stack. Taking internal nodes before
    // equal-weight leaves matches Katajainen's tie-breaking.
    if try_unconstrained_huffman(leaves, max_bits, bit_lengths) {
        return;
    }

    // Fallback: bounded package-merge into a flat reusable node buffer.
    boundary_pm_solve(leaves, max_bits, bit_lengths);
}

/// Calculates the bitlengths for the Huffman tree, based on the counts of each symbol.
#[cfg(test)]
pub fn length_limited_code_lengths(frequencies: &[usize], max_bits: usize) -> Vec<u32> {
    let mut bit_lengths = vec![0; frequencies.len()];
    length_limited_code_lengths_into(frequencies, max_bits, &mut bit_lengths);
    bit_lengths
}

/// Runs O(n) two-queue Huffman on sorted `leaves`. If the maximum code length is `<= max_bits`,
/// writes the exact bit lengths to `bit_lengths` and returns `true`; otherwise returns `false`.
fn try_unconstrained_huffman(leaves: &[Leaf], max_bits: usize, bit_lengths: &mut [u32]) -> bool {
    let n = leaves.len();
    let mut int_weight = [0usize; ZOPFLI_NUM_LL];
    let mut int_parent = [0u16; ZOPFLI_NUM_LL];
    let mut leaf_parent = [0u16; ZOPFLI_NUM_LL];

    let mut l = 0usize;
    let mut r = 0usize;
    for node in 0..(n - 1) {
        let w1 = if l < n && (r >= node || leaves[l].weight < int_weight[r]) {
            leaf_parent[l] = node as u16;
            let w = leaves[l].weight;
            l += 1;
            w
        } else {
            int_parent[r] = node as u16;
            let w = int_weight[r];
            r += 1;
            w
        };
        let w2 = if l < n && (r >= node || leaves[l].weight < int_weight[r]) {
            leaf_parent[l] = node as u16;
            let w = leaves[l].weight;
            l += 1;
            w
        } else {
            int_parent[r] = node as u16;
            let w = int_weight[r];
            r += 1;
            w
        };
        int_weight[node] = w1 + w2;
    }

    let mut int_depth = [0u16; ZOPFLI_NUM_LL];
    // Root is `n - 2` with depth 0.
    for node in (0..(n - 2)).rev() {
        int_depth[node] = int_depth[usize::from(int_parent[node])] + 1;
    }

    // Least frequent leaf (`leaves[0]`) is guaranteed to have the maximum depth.
    let max_depth = usize::from(int_depth[usize::from(leaf_parent[0])]) + 1;
    if max_depth > max_bits {
        return false;
    }

    for (i, leaf) in leaves.iter().enumerate() {
        let depth = u32::from(int_depth[usize::from(leaf_parent[i])]) + 1;
        debug_assert!(depth as usize <= max_bits);
        bit_lengths[usize::from(leaf.count)] = depth;
    }
    true
}

#[cfg(feature = "std")]
std::thread_local! {
    static PM_NODES: RefCell<Vec<Node>> = const { RefCell::new(Vec::new()) };
}

fn boundary_pm_solve(leaves: &[Leaf], max_bits: usize, bit_lengths: &mut [u32]) {
    #[cfg(feature = "std")]
    {
        let done = PM_NODES
            .try_with(|cell| {
                let Ok(mut nodes) = cell.try_borrow_mut() else {
                    return false;
                };
                nodes.clear();
                boundary_pm_with_nodes(leaves, max_bits, bit_lengths, &mut nodes);
                true
            })
            .unwrap_or(false);
        if done {
            return;
        }
    }
    let mut nodes = Vec::with_capacity(max_bits * 2 * leaves.len());
    boundary_pm_with_nodes(leaves, max_bits, bit_lengths, &mut nodes);
}

struct PmState<'a> {
    nodes: &'a mut Vec<Node>,
    leaves: &'a [Leaf],
    lists: [List; 15],
}

fn boundary_pm_with_nodes(
    leaves: &[Leaf],
    max_bits: usize,
    bit_lengths: &mut [u32],
    nodes: &mut Vec<Node>,
) {
    let num_symbols = leaves.len();
    let needed = max_bits * 2 * num_symbols;
    if nodes.capacity() < needed {
        nodes.reserve(needed - nodes.len());
    }

    nodes.push(Node {
        weight: leaves[0].weight,
        count: 1,
        tail: NO_TAIL,
    });
    nodes.push(Node {
        weight: leaves[1].weight,
        count: 2,
        tail: NO_TAIL,
    });

    let lists = [List {
        lookahead0: 0,
        lookahead1: 1,
    }; 15];

    let mut state = PmState {
        nodes,
        leaves,
        lists,
    };

    let num_boundary_pm_runs = 2 * num_symbols - 4;
    for _ in 0..(num_boundary_pm_runs - 1) {
        state.boundary_pm(max_bits - 1);
    }
    state.boundary_pm_final(max_bits - 1);
    state.extract_bit_lengths(max_bits, bit_lengths);
}

impl PmState<'_> {
    #[inline(always)]
    fn push_node(&mut self, node: Node) -> u16 {
        let idx = self.nodes.len() as u16;
        self.nodes.push(node);
        idx
    }

    fn boundary_pm(&mut self, index: usize) {
        let num_symbols = self.leaves.len();
        let old_l1 = self.lists[index].lookahead1;
        let last_count = usize::from(self.nodes[usize::from(old_l1)].count);

        if index == 0 && last_count >= num_symbols {
            return;
        }

        self.lists[index].lookahead0 = old_l1;

        if index == 0 {
            let tail = self.nodes[usize::from(old_l1)].tail;
            let new_chain = self.push_node(Node {
                weight: self.leaves[last_count].weight,
                count: (last_count + 1) as u16,
                tail,
            });
            self.lists[index].lookahead1 = new_chain;
        } else {
            let prev = self.lists[index - 1];
            let weight_sum = self.nodes[usize::from(prev.lookahead0)].weight
                + self.nodes[usize::from(prev.lookahead1)].weight;

            if last_count < num_symbols && weight_sum > self.leaves[last_count].weight {
                let tail = self.nodes[usize::from(old_l1)].tail;
                let new_chain = self.push_node(Node {
                    weight: self.leaves[last_count].weight,
                    count: (last_count + 1) as u16,
                    tail,
                });
                self.lists[index].lookahead1 = new_chain;
            } else {
                let new_chain = self.push_node(Node {
                    weight: weight_sum,
                    count: last_count as u16,
                    tail: prev.lookahead1,
                });
                self.lists[index].lookahead1 = new_chain;

                self.boundary_pm(index - 1);
                self.boundary_pm(index - 1);
            }
        }
    }

    fn boundary_pm_final(&mut self, index: usize) {
        let num_symbols = self.leaves.len();
        let old_l1 = self.lists[index].lookahead1;
        let last_count = usize::from(self.nodes[usize::from(old_l1)].count);

        let prev = self.lists[index - 1];
        let weight_sum = self.nodes[usize::from(prev.lookahead0)].weight
            + self.nodes[usize::from(prev.lookahead1)].weight;

        if last_count < num_symbols && weight_sum > self.leaves[last_count].weight {
            let tail = self.nodes[usize::from(old_l1)].tail;
            let new_chain = self.push_node(Node {
                weight: 0,
                count: (last_count + 1) as u16,
                tail,
            });
            self.lists[index].lookahead1 = new_chain;
        } else {
            self.nodes[usize::from(old_l1)].tail = prev.lookahead1;
        }
    }

    fn extract_bit_lengths(&self, max_bits: usize, bit_lengths: &mut [u32]) {
        let mut counts = [0usize; 16];
        let mut end = 16;
        let mut ptr = 15;
        let mut value = 1u32;

        let mut node_idx = self.lists[max_bits - 1].lookahead1;
        let mut node = self.nodes[usize::from(node_idx)];

        end -= 1;
        counts[end] = usize::from(node.count);

        while node.tail != NO_TAIL {
            node_idx = node.tail;
            node = self.nodes[usize::from(node_idx)];
            end -= 1;
            counts[end] = usize::from(node.count);
        }

        let mut val = counts[15];

        while ptr >= end {
            while val > counts[ptr - 1] {
                bit_lengths[usize::from(self.leaves[val - 1].count)] = value;
                val -= 1;
            }
            ptr -= 1;
            value += 1;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_from_paper_3() {
        let input = [1, 1, 5, 7, 10, 14];
        let output = length_limited_code_lengths(&input, 3);
        let answer = vec![3, 3, 3, 3, 2, 2];
        assert_eq!(output, answer);
    }

    #[test]
    fn test_from_paper_4() {
        let input = [1, 1, 5, 7, 10, 14];
        let output = length_limited_code_lengths(&input, 4);
        let answer = vec![4, 4, 3, 2, 2, 2];
        assert_eq!(output, answer);
    }

    #[test]
    fn max_bits_7() {
        let input = [252, 0, 1, 6, 9, 10, 6, 3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let output = length_limited_code_lengths(&input, 7);
        let answer = vec![1, 0, 6, 4, 3, 3, 3, 5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(output, answer);
    }

    #[test]
    fn max_bits_15() {
        let input = [
            0, 0, 0, 0, 0, 0, 18, 0, 6, 0, 12, 2, 14, 9, 27, 15, 23, 15, 17, 8, 1, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0,
        ];
        let output = length_limited_code_lengths(&input, 15);
        let answer = vec![
            0, 0, 0, 0, 0, 0, 3, 0, 5, 0, 4, 6, 4, 4, 3, 4, 3, 3, 3, 4, 6, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0,
        ];
        assert_eq!(output, answer);
    }

    #[test]
    fn no_frequencies() {
        let input = [0, 0, 0, 0, 0];
        let output = length_limited_code_lengths(&input, 7);
        let answer = vec![0, 0, 0, 0, 0];
        assert_eq!(output, answer);
    }

    #[test]
    fn only_one_frequency() {
        let input = [0, 10, 0];
        let output = length_limited_code_lengths(&input, 7);
        let answer = vec![0, 1, 0];
        assert_eq!(output, answer);
    }

    #[test]
    fn only_two_frequencies() {
        let input = [0, 0, 0, 0, 252, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let output = length_limited_code_lengths(&input, 7);
        let answer = [0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(output, answer);
    }

    /// Independent textbook Larmore-Hirschberg package-merge reference (does not share code with
    /// `try_unconstrained_huffman` or `boundary_pm_solve`).
    fn reference_package_merge(frequencies: &[usize], max_bits: usize) -> Vec<u32> {
        let active: Vec<(usize, usize)> = frequencies
            .iter()
            .enumerate()
            .filter_map(|(sym, &w)| (w != 0).then_some((w, sym)))
            .collect();
        let n = active.len();
        let mut out = vec![0u32; frequencies.len()];
        if n <= 2 {
            for &(_, sym) in &active {
                out[sym] = 1;
            }
            return out;
        }
        let max_bits = cmp::min(n - 1, max_bits);
        let mut prev_packages: Vec<(usize, Vec<usize>)> = Vec::new();
        for level in 0..max_bits {
            let mut items: Vec<(usize, Vec<usize>)> = active
                .iter()
                .map(|&(w, sym)| (w, vec![sym]))
                .chain(prev_packages)
                .collect();
            items.sort_by_key(|(w, _)| *w);
            if level + 1 == max_bits {
                for (_, syms) in items.into_iter().take(2 * n - 2) {
                    for sym in syms {
                        out[sym] += 1;
                    }
                }
                return out;
            }
            prev_packages = items
                .chunks_exact(2)
                .map(|pair| {
                    let mut syms = pair[0].1.clone();
                    syms.extend_from_slice(&pair[1].1);
                    (pair[0].0 + pair[1].0, syms)
                })
                .collect();
        }
        out
    }

    fn assert_valid_and_optimal(frequencies: &[usize], max_bits: usize) {
        let actual = length_limited_code_lengths(frequencies, max_bits);
        let reference = reference_package_merge(frequencies, max_bits);
        let active = frequencies.iter().filter(|&&f| f != 0).count();

        let mut kraft = 0u64;
        let mut actual_cost = 0u128;
        let mut ref_cost = 0u128;
        for (&freq, (&len, &rlen)) in frequencies.iter().zip(actual.iter().zip(reference.iter())) {
            if freq == 0 {
                assert_eq!(len, 0);
            } else {
                assert!((1..=max_bits as u32).contains(&len));
                kraft += 1u64 << (max_bits as u32 - len);
                actual_cost += freq as u128 * len as u128;
                ref_cost += freq as u128 * rlen as u128;
            }
        }
        if active >= 2 {
            assert_eq!(
                kraft,
                1u64 << max_bits,
                "incomplete or over-subscribed code"
            );
        }
        assert_eq!(actual_cost, ref_cost, "non-optimal code length cost");
    }

    #[test]
    fn code_lengths_match_independent_package_merge_reference() {
        // Fibonacci alphabets from 3..=25 symbols hit both the unconstrained fast path and the
        // length-limited package-merge fallback at max_bits = 7 and max_bits = 15.
        for count in 3..=25 {
            let mut fib = vec![0usize; count + 4];
            fib[0] = 1;
            fib[1] = 1;
            for i in 2..count {
                fib[i] = fib[i - 1] + fib[i - 2];
            }
            for max_bits in [5, 7, 15] {
                if (1usize << max_bits) >= count {
                    assert_valid_and_optimal(&fib, max_bits);
                }
            }
        }

        // Uniform, all-equal, and geometric distributions across small and medium alphabets.
        for count in [3, 4, 7, 16, 19, 32] {
            let equal = vec![5usize; count];
            assert_valid_and_optimal(&equal, 7);
            assert_valid_and_optimal(&equal, 15);

            let geom: Vec<usize> = (0..count).map(|i| 1usize << (i.min(20))).collect();
            assert_valid_and_optimal(&geom, 7);
            assert_valid_and_optimal(&geom, 15);
        }

        // Pseudo-random frequency tables (deterministic LCG): verify Kraft sum, length bound,
        // optimality against textbook package-merge, and exact tie-breaking parity when the
        // unconstrained fast path applies.
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..300 {
            let mut freqs = [0usize; 32];
            let mut active = 0;
            for f in &mut freqs {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                if (seed >> 60) < 8 {
                    *f = ((seed >> 32) & 0x3F) as usize + 1;
                    active += 1;
                }
            }
            if active < 3 {
                continue;
            }
            for max_bits in [5, 7, 15] {
                if (1usize << max_bits) < active {
                    continue;
                }
                assert_valid_and_optimal(&freqs, max_bits);

                // When the unconstrained fast path succeeds, also verify it matches `boundary_pm_solve`.
                let mut leaves: Vec<Leaf> = freqs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &w)| {
                        (w != 0).then_some(Leaf {
                            weight: w,
                            count: i as u16,
                        })
                    })
                    .collect();
                leaves.sort_unstable_by_key(|l| (l.weight, l.count));
                let eff_max = cmp::min(active - 1, max_bits);
                let mut fast_out = [0u32; 32];
                if try_unconstrained_huffman(&leaves, eff_max, &mut fast_out) {
                    let mut pm_out = [0u32; 32];
                    boundary_pm_solve(&leaves, eff_max, &mut pm_out);
                    assert_eq!(fast_out, pm_out);
                }
            }
        }
    }
}
