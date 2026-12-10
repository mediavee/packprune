use alloc::boxed::Box;
#[cfg(feature = "std")]
use core::cell::RefCell;

use crate::util::{ZOPFLI_MIN_MATCH, ZOPFLI_WINDOW_MASK, ZOPFLI_WINDOW_SIZE};

const HASH_SHIFT: i32 = 5;
const HASH_MASK: u16 = 32767;
const HASH_SIZE: usize = HASH_MASK as usize + 1;

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Which {
    Hash1,
    Hash2,
}

#[derive(Clone)]
struct HashThing {
    // Upper 16 bits hold the generation (1..=u16::MAX, 0 = empty); lower 16 bits hold the index/value.
    head: [u32; HASH_SIZE],
    prev: [u16; ZOPFLI_WINDOW_SIZE],
    hashval: [u32; ZOPFLI_WINDOW_SIZE],
    val: u16,
    generation: u16,
}

impl HashThing {
    fn reset(&mut self) {
        self.val = 0;
        if self.generation == u16::MAX {
            self.head.fill(0);
            self.hashval.fill(0);
            self.generation = 1;
        } else {
            self.generation += 1;
        }
    }

    #[inline(always)]
    fn update(&mut self, hpos: usize) {
        let gen_hi = u32::from(self.generation) << 16;
        let hashval = self.val;
        let index = usize::from(hashval);
        let tagged_val = gen_hi | u32::from(hashval);
        let packed_head = self.head[index];
        let prev = if (packed_head & 0xFFFF_0000) == gen_hi {
            let head_index = (packed_head & 0xFFFF) as usize;
            if self.hashval[head_index] == tagged_val {
                head_index as u16
            } else {
                hpos as u16
            }
        } else {
            hpos as u16
        };

        self.prev[hpos] = prev;
        self.hashval[hpos] = tagged_val;
        self.head[index] = gen_hi | (hpos as u32);
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    fn hash_val_at(&self, index: usize) -> i32 {
        let tagged = self.hashval[index];
        if (tagged & 0xFFFF_0000) == (u32::from(self.generation) << 16) {
            (tagged & 0xFFFF) as i32
        } else {
            -1
        }
    }
}

#[derive(Clone)]
pub struct ZopfliHash {
    hash1: HashThing,
    hash2: HashThing,
    pub same: [u16; ZOPFLI_WINDOW_SIZE], /* Amount of repetitions of same byte after this. */
}

impl ZopfliHash {
    pub fn new() -> Box<Self> {
        // Allocate directly via zeroed layout to avoid placing the large struct on the stack.
        let layout = alloc::alloc::Layout::new::<Self>();
        // SAFETY: `Self` consists exclusively of integer primitives and fixed-size arrays thereof,
        // for which the all-zero bit pattern is valid (`generation = 0` means empty).
        let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) }.cast::<Self>();
        let Some(ptr) = core::ptr::NonNull::new(ptr) else {
            alloc::alloc::handle_alloc_error(layout);
        };
        let mut boxed = unsafe { Box::from_raw(ptr.as_ptr()) };
        boxed.hash1.generation = 1;
        boxed.hash2.generation = 1;
        boxed
    }

    pub fn reset(&mut self) {
        self.hash1.reset();
        self.hash2.reset();
    }

    pub fn warmup(&mut self, arr: &[u8], pos: usize, end: usize) {
        // Seed `same` for the predecessor of `pos` so `update` does not read stale data from an earlier run.
        self.same[pos.wrapping_sub(1) & ZOPFLI_WINDOW_MASK] = 0;

        let c = arr[pos];
        self.update_val(c);

        if pos + 1 < end {
            let c = arr[pos + 1];
            self.update_val(c);
        }
    }

    /// Update the sliding hash value with the given byte. All calls to this function
    /// must be made on consecutive input characters. Since the hash value exists out
    /// of multiple input bytes, a few warmups with this function are needed initially.
    #[inline(always)]
    fn update_val(&mut self, c: u8) {
        self.hash1.val = ((self.hash1.val << HASH_SHIFT) ^ u16::from(c)) & HASH_MASK;
    }

    #[inline(always)]
    pub fn update(&mut self, array: &[u8], pos: usize) {
        let hash_value = array.get(pos + ZOPFLI_MIN_MATCH - 1).copied().unwrap_or(0);
        self.update_val(hash_value);

        let hpos = pos & ZOPFLI_WINDOW_MASK;

        self.hash1.update(hpos);

        // Update "same".
        let same = self.same[pos.wrapping_sub(1) & ZOPFLI_WINDOW_MASK];
        let mut amount = same.saturating_sub(1);

        let mut another_index = pos + usize::from(amount) + 1;
        let array_pos = array[pos];
        while another_index < array.len() && array_pos == array[another_index] && amount < u16::MAX
        {
            amount += 1;
            another_index += 1;
        }

        self.same[hpos] = amount;

        self.hash2.val = (amount.wrapping_sub(ZOPFLI_MIN_MATCH as u16) & 255) ^ self.hash1.val;

        self.hash2.update(hpos);
    }

    #[inline(always)]
    pub fn prev_slice(&self, which: Which) -> &[u16; ZOPFLI_WINDOW_SIZE] {
        match which {
            Which::Hash1 => &self.hash1.prev,
            Which::Hash2 => &self.hash2.prev,
        }
    }

    #[inline(always)]
    pub fn hash2_table_and_tagged_val(&self) -> (&[u32; ZOPFLI_WINDOW_SIZE], u32) {
        (
            &self.hash2.hashval,
            (u32::from(self.hash2.generation) << 16) | u32::from(self.hash2.val),
        )
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    pub fn hash_val_at(&self, index: usize, which: Which) -> i32 {
        match which {
            Which::Hash1 => self.hash1.hash_val_at(index),
            Which::Hash2 => self.hash2.hash_val_at(index),
        }
    }

    #[cfg(debug_assertions)]
    #[inline(always)]
    pub fn val(&self, which: Which) -> u16 {
        match which {
            Which::Hash1 => self.hash1.val,
            Which::Hash2 => self.hash2.val,
        }
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static SCRATCH_HASH: RefCell<Option<Box<ZopfliHash>>> = const { RefCell::new(None) };
}

/// Runs `f` with a freshly reset [`ZopfliHash`], reusing a thread-local instance when `std` is enabled.
pub fn with_hash<R>(f: impl FnOnce(&mut ZopfliHash) -> R) -> R {
    #[cfg(feature = "std")]
    {
        let mut f = Some(f);
        if let Ok(Some(res)) = SCRATCH_HASH.try_with(|cell| {
            let Ok(mut guard) = cell.try_borrow_mut() else {
                return None;
            };
            let h = guard.get_or_insert_with(ZopfliHash::new);
            h.reset();
            Some((f.take().unwrap())(h))
        }) {
            return res;
        }
        let mut h = ZopfliHash::new();
        return (f.take().unwrap())(&mut h);
    }
    #[cfg(not(feature = "std"))]
    {
        let mut h = ZopfliHash::new();
        f(&mut h)
    }
}
