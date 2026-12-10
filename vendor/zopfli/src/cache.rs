use alloc::vec::Vec;

/// One contiguous range of match lengths `(prev_end + 1)..=(end_len_m3 as usize + 3)` sharing the
/// same minimum distance `dist` and precomputed DEFLATE distance symbol `dsym`.
#[derive(Clone, Copy)]
pub struct MatchRun {
    pub end_len_m3: u8,
    pub dsym: u8,
    pub dist: u16,
}

/// Complete, overflow-free cache of per-position match runs built on the first optimal-parse
/// iteration and streamed sequentially on all subsequent iterations without re-running `ZopfliHash`.
#[derive(Default)]
pub struct MatchCache {
    pub rle_skips: Vec<u32>,
    pub run_counts: Vec<u16>,
    pub runs: Vec<MatchRun>,
}

impl MatchCache {
    pub const fn new() -> Self {
        Self {
            rle_skips: Vec::new(),
            run_counts: Vec::new(),
            runs: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.rle_skips.clear();
        self.run_counts.clear();
        self.runs.clear();
    }

    pub fn shrink_if_oversized(&mut self, max_block_bytes: usize) {
        if self.run_counts.capacity() > max_block_bytes {
            self.run_counts = Vec::new();
        }
        if self.runs.capacity() > max_block_bytes * 4 {
            self.runs = Vec::new();
        }
        if self.rle_skips.capacity() > 4096 {
            self.rle_skips = Vec::new();
        }
    }

    pub fn reserve_for_block(&mut self, blocksize: usize) {
        if self.run_counts.capacity() < blocksize {
            self.run_counts.reserve(blocksize - self.run_counts.len());
        }
        let target_runs = blocksize.saturating_mul(2);
        if self.runs.capacity() < target_runs {
            self.runs.reserve(target_runs - self.runs.len());
        }
    }
}
