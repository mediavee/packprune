use alloc::vec::Vec;
use core::{cmp, iter};

#[cfg(feature = "std")]
use log::{debug, log_enabled};

use crate::{
    blocksplitter::{blocksplit, blocksplit_lz77},
    iter::ToFlagLastIterator,
    katajainen::length_limited_code_lengths_into,
    lz77::{LitLen, Lz77Store},
    squeeze::{lz77_optimal, lz77_optimal_fixed},
    symbols::{
        get_dist_extra_bits, get_dist_extra_bits_value, get_dist_symbol,
        get_dist_symbol_extra_bits, get_length_extra_bits, get_length_extra_bits_value,
        get_length_symbol, get_length_symbol_extra_bits,
    },
    tree::lengths_to_symbols_into,
    util::{ZOPFLI_NUM_D, ZOPFLI_NUM_LL, ZOPFLI_WINDOW_SIZE},
    Error, Options, Write,
};

/// A DEFLATE encoder powered by the Zopfli algorithm that compresses data written
/// to it to the specified sink. Most users will find using [`compress`](crate::compress)
/// easier and more performant.
///
/// The data will be compressed as soon as possible, without trying to fill a
/// backreference window. As a consequence, frequent short writes may cause more
/// DEFLATE blocks to be emitted with less optimal Huffman trees, which can hurt
/// compression and runtime. If they are a concern, short writes can be conveniently
/// dealt with by wrapping this encoder with a [`BufWriter`](std::io::BufWriter), as done
/// by the [`new_buffered`](DeflateEncoder::new_buffered) method. An adequate write size
/// would be >32 KiB, which allows the second complete chunk to leverage a full-sized
/// backreference window.
pub struct DeflateEncoder<W: Write> {
    options: Options,
    btype: BlockType,
    have_chunk: bool,
    chunk_start: usize,
    window_and_chunk: Vec<u8>,
    bitwise_writer: Option<BitwiseWriter<W>>,
}

impl<W: Write> DeflateEncoder<W> {
    /// Creates a new Zopfli DEFLATE encoder that will operate according to the
    /// specified options.
    pub fn new(options: Options, btype: BlockType, sink: W) -> Self {
        Self {
            options,
            btype,
            have_chunk: false,
            chunk_start: 0,
            window_and_chunk: Vec::new(),
            bitwise_writer: Some(BitwiseWriter::new(sink)),
        }
    }

    /// Creates a new Zopfli DEFLATE encoder that operates according to the
    /// specified options and is wrapped with a buffer to guarantee that
    /// data is compressed in large chunks, which is necessary for decent
    /// performance and good compression ratio.
    #[cfg(feature = "std")]
    pub fn new_buffered(options: Options, btype: BlockType, sink: W) -> std::io::BufWriter<Self> {
        std::io::BufWriter::with_capacity(
            crate::util::ZOPFLI_MASTER_BLOCK_SIZE,
            Self::new(options, btype, sink),
        )
    }

    /// Encodes any pending chunks of data and writes them to the sink,
    /// consuming the encoder and returning the wrapped sink. The sink
    /// will have received a complete DEFLATE stream when this method
    /// returns.
    ///
    /// The encoder is automatically [`finish`](Self::finish)ed when
    /// dropped, but explicitly finishing it with this method allows
    /// handling I/O errors.
    pub fn finish(mut self) -> Result<W, Error> {
        self.__finish().map(|sink| sink.unwrap())
    }

    /// Compresses the chunk stored at `window_and_chunk`. This includes
    /// a rolling window of the last `ZOPFLI_WINDOW_SIZE` data bytes, if
    /// available.
    #[inline]
    fn compress_chunk(&mut self, is_last: bool) -> Result<(), Error> {
        deflate_part(
            &self.options,
            self.btype,
            is_last,
            &self.window_and_chunk,
            self.chunk_start,
            self.window_and_chunk.len(),
            self.bitwise_writer.as_mut().unwrap(),
        )
    }

    /// Sets the next chunk that will be compressed by the next
    /// call to `compress_chunk` and updates the rolling data window
    /// accordingly.
    fn set_chunk(&mut self, chunk: &[u8]) {
        // Remove bytes exceeding the window size. Start with the
        // oldest bytes, which are at the beginning of the buffer.
        // The buffer length is then the position where the chunk
        // we've just received starts
        self.window_and_chunk.drain(
            ..self
                .window_and_chunk
                .len()
                .saturating_sub(ZOPFLI_WINDOW_SIZE),
        );
        self.chunk_start = self.window_and_chunk.len();

        self.window_and_chunk.extend_from_slice(chunk);

        self.have_chunk = true;
    }

    /// Encodes the last chunk and finishes any partial bits.
    /// The encoder will be unusable for further compression
    /// after this method returns. This is intended to be an
    /// implementation detail of the `Drop` trait and
    /// [`finish`](Self::finish) method.
    fn __finish(&mut self) -> Result<Option<W>, Error> {
        if self.bitwise_writer.is_none() {
            return Ok(None);
        }

        self.compress_chunk(true)?;

        let mut bitwise_writer = self.bitwise_writer.take().unwrap();
        bitwise_writer.finish_partial_bits()?;

        Ok(Some(bitwise_writer.out))
    }

    /// Gets a reference to the underlying writer.
    pub fn get_ref(&self) -> &W {
        &self.bitwise_writer.as_ref().unwrap().out
    }

    /// Gets a mutable reference to the underlying writer.
    ///
    /// Note that mutating the output/input state of the stream may corrupt
    /// this object, so care must be taken when using this method.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.bitwise_writer.as_mut().unwrap().out
    }
}

impl<W: Write> Write for DeflateEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        if self.have_chunk {
            self.compress_chunk(false)?;
        }
        self.set_chunk(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<(), Error> {
        let bw = self.bitwise_writer.as_mut().unwrap();
        bw.flush_buf()?;
        bw.out.flush()
    }
}

impl<W: Write> Drop for DeflateEncoder<W> {
    fn drop(&mut self) {
        self.__finish().ok();
    }
}

// Boilerplate to make latest Rustdoc happy: https://github.com/rust-lang/rust/issues/117796
#[cfg(all(doc, feature = "std"))]
impl<W: crate::io::Write> std::io::Write for DeflateEncoder<W> {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        unimplemented!()
    }

    fn flush(&mut self) -> std::io::Result<()> {
        unimplemented!()
    }
}

/// Deflate a part, to allow for chunked, streaming compression with [`DeflateEncoder`].
/// It is possible to call this function multiple times in a row, shifting
/// instart and inend to next bytes of the data. If instart is larger than 0, then
/// previous bytes are used as the initial dictionary for LZ77.
/// This function will usually output multiple deflate blocks. If final is true, then
/// the final bit will be set on the last block.
/// Like deflate, but allows to specify start and end byte with instart and
/// inend. Only that part is compressed, but earlier bytes are still used for the
/// back window.
fn deflate_part<W: Write>(
    options: &Options,
    btype: BlockType,
    final_block: bool,
    in_data: &[u8],
    instart: usize,
    inend: usize,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    /* If btype=Dynamic is specified, it tries all block types. If a lesser btype is
    given, then however it forces that one. Neither of the lesser types needs
    block splitting as they have no dynamic huffman trees. */
    match btype {
        BlockType::Uncompressed => {
            add_non_compressed_block(final_block, in_data, instart, inend, bitwise_writer)
        }
        BlockType::Fixed => {
            let mut store = Lz77Store::new_flat();
            lz77_optimal_fixed(in_data, instart, inend, &mut store);
            add_lz77_block(
                btype,
                final_block,
                in_data,
                &store,
                0,
                store.size(),
                0,
                None,
                bitwise_writer,
            )
        }
        BlockType::Dynamic => blocksplit_attempt(
            options,
            final_block,
            in_data,
            instart,
            inend,
            bitwise_writer,
        ),
    }
}

/// The type of data blocks to generate for a DEFLATE stream.
#[derive(PartialEq, Eq, Copy, Clone, Debug)]
#[cfg_attr(all(test, feature = "std"), derive(proptest_derive::Arbitrary))]
#[derive(Default)]
pub enum BlockType {
    /// Non-compressed blocks (BTYPE=00).
    ///
    /// The input data will be divided into chunks up to 64 KiB big and
    /// stored in the DEFLATE stream without compression. This is mainly
    /// useful for test and development purposes.
    Uncompressed,
    /// Compressed blocks with fixed Huffman codes (BTYPE=01).
    ///
    /// The input data will be compressed into DEFLATE blocks using a fixed
    /// Huffman tree defined in the DEFLATE specification. This provides fast
    /// but poor compression, as the Zopfli algorithm is not actually used.
    Fixed,
    /// Select the most space-efficient block types for the input data.
    /// This is the recommended type for the vast majority of Zopfli
    /// applications.
    ///
    /// This mode lets the Zopfli algorithm choose the combination of block
    /// types that minimizes data size. The emitted block types may be
    /// [`Uncompressed`](Self::Uncompressed) or [`Fixed`](Self::Fixed), in
    /// addition to compressed with dynamic Huffman codes (BTYPE=10).
    #[default]
    Dynamic,
}

const FIXED_LL_LENGTHS: [u32; ZOPFLI_NUM_LL] = {
    let mut ll = [0u32; ZOPFLI_NUM_LL];
    let mut i = 0;
    while i < 144 {
        ll[i] = 8;
        i += 1;
    }
    while i < 256 {
        ll[i] = 9;
        i += 1;
    }
    while i < 280 {
        ll[i] = 7;
        i += 1;
    }
    while i < 288 {
        ll[i] = 8;
        i += 1;
    }
    ll
};

const FIXED_D_LENGTHS: [u32; ZOPFLI_NUM_D] = [5; ZOPFLI_NUM_D];

const CLCL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Changes the population counts in a way that the consequent Huffman tree
/// compression, especially its rle-part, will be more likely to compress this data
/// more efficiently. Returns `true` if any count was modified.
fn optimize_huffman_for_rle(counts: &mut [usize]) -> bool {
    let mut length = counts.len();
    loop {
        if length == 0 {
            return false;
        }
        if counts[length - 1] != 0 {
            break;
        }
        length -= 1;
    }

    let mut good_for_rle = [false; ZOPFLI_NUM_LL];

    let mut symbol = counts[0];
    let mut stride = 0;
    for (i, &count) in counts.iter().enumerate().take(length) {
        if count == symbol {
            stride += 1;
        } else {
            if (symbol == 0 && stride >= 5) || (symbol != 0 && stride >= 7) {
                for k in 0..stride {
                    good_for_rle[i - k - 1] = true;
                }
            }
            stride = 1;
            symbol = count;
        }
    }

    let mut changed = false;
    stride = 0;
    let mut limit = counts[0];
    let mut sum = 0;
    for i in 0..=length {
        if i == length || good_for_rle[i] || (counts[i] as i32 - limit as i32).abs() >= 4 {
            if stride >= 4 || (stride >= 3 && sum == 0) {
                let count = if sum == 0 {
                    0
                } else {
                    cmp::max((sum + stride / 2) / stride, 1)
                };
                for c in &mut counts[(i - stride)..i] {
                    if *c != count {
                        *c = count;
                        changed = true;
                    }
                }
            }
            stride = 0;
            sum = 0;
            if length > 2 && i < length - 3 {
                limit = (counts[i] + counts[i + 1] + counts[i + 2] + counts[i + 3] + 2) / 4;
            } else if i < length {
                limit = counts[i];
            } else {
                limit = 0;
            }
        }
        stride += 1;
        if i != length {
            sum += counts[i];
        }
    }
    changed
}

// Ensures there are at least 2 distance codes to support buggy decoders.
// Zlib 1.2.1 and below have a bug where it fails if there isn't at least 1
// distance code (with length > 0), even though it's valid according to the
// deflate spec to have 0 distance codes. On top of that, some mobile phones
// require at least two distance codes. To support these decoders too (but
// potentially at the cost of a few bytes), add dummy code lengths of 1.
// References to this bug can be found in the changelog of
// Zlib 1.2.2 and here: http://www.jonof.id.au/forum/index.php?topic=515.0.
//
// d_lengths: the 32 lengths of the distance codes.
fn patch_distance_codes_for_buggy_decoders(d_lengths: &mut [u32]) {
    let num_dist_codes = d_lengths
        .iter()
        .take(30)
        .filter(|&&d_length| d_length != 0)
        .count();

    match num_dist_codes {
        0 => {
            d_lengths[0] = 1;
            d_lengths[1] = 1;
        }
        1 => {
            let index = usize::from(d_lengths[0] != 0);
            d_lengths[index] = 1;
        }
        _ => {}
    }
}

/// Computes the extra bits total for all length and distance symbols in the histogram.
#[inline]
fn extra_bits_from_counts(
    ll_counts: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
) -> usize {
    let mut extra = 0usize;
    for i in 257..286 {
        extra += get_length_symbol_extra_bits(i) as usize * ll_counts[i];
    }
    for i in 0..30 {
        extra += get_dist_symbol_extra_bits(i) as usize * d_counts[i];
    }
    extra
}

/// Computes Huffman symbol bits (without extra bits) from counts and bit lengths, including end symbol 256.
#[inline]
fn huffman_bits_from_counts(
    ll_counts: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
    ll_lengths: &[u32; ZOPFLI_NUM_LL],
    d_lengths: &[u32; ZOPFLI_NUM_D],
) -> usize {
    let mut result = ll_lengths[256] as usize;
    for i in 0..256 {
        result += ll_lengths[i] as usize * ll_counts[i];
    }
    for i in 257..286 {
        result += ll_lengths[i] as usize * ll_counts[i];
    }
    for i in 0..30 {
        result += d_lengths[i] as usize * d_counts[i];
    }
    result
}

/// Computes fixed-tree symbol + extra bits (without the end symbol 256) from histograms.
pub fn calculate_fixed_symbol_bits_from_counts(
    ll_counts: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
) -> usize {
    let mut result = 0usize;
    for &c in &ll_counts[..144] {
        result += 8 * c;
    }
    for &c in &ll_counts[144..256] {
        result += 9 * c;
    }
    for i in 257..280 {
        result += (7 + get_length_symbol_extra_bits(i) as usize) * ll_counts[i];
    }
    for i in 280..286 {
        result += (8 + get_length_symbol_extra_bits(i) as usize) * ll_counts[i];
    }
    for i in 0..30 {
        result += (5 + get_dist_symbol_extra_bits(i) as usize) * d_counts[i];
    }
    result
}

/// Fixed-tree symbol + extra bits contributed by one LZ77 item.
#[inline(always)]
pub fn fixed_symbol_bits(item: LitLen, ll_symbol: usize, d_symbol: usize) -> usize {
    match item {
        LitLen::Literal(_) => FIXED_LL_LENGTHS[ll_symbol] as usize,
        LitLen::LengthDist(_, _) => {
            FIXED_LL_LENGTHS[ll_symbol] as usize
                + 5
                + get_length_symbol_extra_bits(ll_symbol) as usize
                + get_dist_symbol_extra_bits(d_symbol) as usize
        }
    }
}

/// Evaluates all 8 `(use_16, use_17, use_18)` tree-encoding modes in a single run-length scan,
/// skipping modes whose flags cannot change any run and deduplicating identical `clcounts`.
/// Returns `(best_bits, best_mask)` matching upstream tie-breaking (lowest mask in `0..8`).
fn best_tree_encoding(ll_lengths: &[u32], d_lengths: &[u32]) -> (usize, u8) {
    let mut hlit = 29;
    let mut hdist = 29;
    while hlit > 0 && ll_lengths[257 + hlit - 1] == 0 {
        hlit -= 1;
    }
    while hdist > 0 && d_lengths[hdist] == 0 {
        hdist -= 1;
    }
    let hlit2 = hlit + 257;

    // Single pass to collect runs of length >= 3 and accumulate runs of length < 3 directly.
    let mut base_counts = [0usize; 19];
    // At most (286 + 30) / 3 = 105 runs can have length >= 3.
    let mut long_runs = [(0u8, 0u16); 108];
    let mut long_len = 0usize;
    let mut has_zero_3 = false;
    let mut has_zero_11 = false;
    let mut has_any_4 = false;

    let mut cur_sym = ll_lengths[0] as u8;
    let mut cur_count = 0u16;

    let mut flush_run = |sym: u8, count: u16| {
        if count < 3 {
            base_counts[usize::from(sym)] += usize::from(count);
        } else {
            long_runs[long_len] = (sym, count);
            long_len += 1;
            if sym == 0 {
                has_zero_3 = true;
                if count >= 11 {
                    has_zero_11 = true;
                }
            }
            if count >= 4 {
                has_any_4 = true;
            }
        }
    };

    for &len in &ll_lengths[..hlit2] {
        let sym = len as u8;
        if sym == cur_sym {
            cur_count += 1;
        } else {
            flush_run(cur_sym, cur_count);
            cur_sym = sym;
            cur_count = 1;
        }
    }
    for &len in &d_lengths[..=hdist] {
        let sym = len as u8;
        if sym == cur_sym {
            cur_count += 1;
        } else {
            flush_run(cur_sym, cur_count);
            cur_sym = sym;
            cur_count = 1;
        }
    }
    flush_run(cur_sym, cur_count);

    let runs = &long_runs[..long_len];
    let mut seen_counts = [[0usize; 19]; 8];
    let mut seen_len = 0usize;
    let mut clcl = [0u32; 19];

    let mut best_size = usize::MAX;
    let mut best_mask = 0u8;

    for mask in 0u8..8 {
        let use_16 = (mask & 1) != 0;
        let use_17 = (mask & 2) != 0;
        let use_18 = (mask & 4) != 0;

        if (use_16 && !has_any_4) || (use_17 && !has_zero_3) || (use_18 && !has_zero_11) {
            continue;
        }

        let mut clcounts = base_counts;
        for &(sym, orig_count) in runs {
            let mut count = usize::from(orig_count);
            if sym == 0 && count >= 3 {
                if use_18 {
                    while count >= 11 {
                        let count2 = cmp::min(count, 138);
                        clcounts[18] += 1;
                        count -= count2;
                    }
                }
                if use_17 {
                    while count >= 3 {
                        let count2 = cmp::min(count, 10);
                        clcounts[17] += 1;
                        count -= count2;
                    }
                }
            }
            if use_16 && count >= 4 {
                count -= 1;
                clcounts[usize::from(sym)] += 1;
                while count >= 3 {
                    let count2 = cmp::min(count, 6);
                    clcounts[16] += 1;
                    count -= count2;
                }
            }
            clcounts[usize::from(sym)] += count;
        }

        if seen_counts[..seen_len].iter().any(|prev| prev == &clcounts) {
            continue;
        }
        seen_counts[seen_len] = clcounts;
        seen_len += 1;

        length_limited_code_lengths_into(&clcounts, 7, &mut clcl);

        let mut hclen = 15;
        while hclen > 0 && clcounts[CLCL_ORDER[hclen + 3]] == 0 {
            hclen -= 1;
        }

        let mut size = 14 + (hclen + 4) * 3;
        for i in 0..19 {
            size += clcl[i] as usize * clcounts[i];
        }
        size += clcounts[16] * 2 + clcounts[17] * 3 + clcounts[18] * 7;

        if size < best_size {
            best_size = size;
            best_mask = mask;
        }
    }

    (best_size, best_mask)
}

fn calculate_tree_size(ll_lengths: &[u32], d_lengths: &[u32]) -> usize {
    best_tree_encoding(ll_lengths, d_lengths).0
}

/// Encodes the Huffman tree to `bitwise_writer` using the chosen `(use_16, use_17, use_18)` flags.
fn encode_tree<W: Write>(
    ll_lengths: &[u32],
    d_lengths: &[u32],
    use_16: bool,
    use_17: bool,
    use_18: bool,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let mut hlit = 29;
    let mut hdist = 29;
    while hlit > 0 && ll_lengths[257 + hlit - 1] == 0 {
        hlit -= 1;
    }
    while hdist > 0 && d_lengths[hdist] == 0 {
        hdist -= 1;
    }
    let hlit2 = hlit + 257;
    let lld_total = hlit2 + hdist + 1;

    let mut clcounts = [0usize; 19];
    let mut rle = [0u8; 320];
    let mut rle_bits = [0u8; 320];
    let mut rle_len = 0usize;

    let mut i = 0;
    while i < lld_total {
        let symbol = if i < hlit2 {
            ll_lengths[i]
        } else {
            d_lengths[i - hlit2]
        } as u8;

        let mut count = 1usize;
        if use_16 || (symbol == 0 && (use_17 || use_18)) {
            let mut j = i + 1;
            while j < lld_total {
                let next_sym = if j < hlit2 {
                    ll_lengths[j]
                } else {
                    d_lengths[j - hlit2]
                } as u8;
                if next_sym != symbol {
                    break;
                }
                count += 1;
                j += 1;
            }
        }

        i += count;

        if symbol == 0 && count >= 3 {
            if use_18 {
                while count >= 11 {
                    let count2 = cmp::min(count, 138);
                    rle[rle_len] = 18;
                    rle_bits[rle_len] = (count2 - 11) as u8;
                    rle_len += 1;
                    clcounts[18] += 1;
                    count -= count2;
                }
            }
            if use_17 {
                while count >= 3 {
                    let count2 = cmp::min(count, 10);
                    rle[rle_len] = 17;
                    rle_bits[rle_len] = (count2 - 3) as u8;
                    rle_len += 1;
                    clcounts[17] += 1;
                    count -= count2;
                }
            }
        }

        if use_16 && count >= 4 {
            count -= 1;
            clcounts[usize::from(symbol)] += 1;
            rle[rle_len] = symbol;
            rle_bits[rle_len] = 0;
            rle_len += 1;

            while count >= 3 {
                let count2 = cmp::min(count, 6);
                rle[rle_len] = 16;
                rle_bits[rle_len] = (count2 - 3) as u8;
                rle_len += 1;
                clcounts[16] += 1;
                count -= count2;
            }
        }

        clcounts[usize::from(symbol)] += count;
        while count > 0 {
            rle[rle_len] = symbol;
            rle_bits[rle_len] = 0;
            rle_len += 1;
            count -= 1;
        }
    }

    let mut clcl = [0u32; 19];
    let mut clsymbols = [0u32; 19];
    length_limited_code_lengths_into(&clcounts, 7, &mut clcl);
    lengths_to_symbols_into(&clcl, 7, &mut clsymbols);

    let mut hclen = 15;
    while hclen > 0 && clcounts[CLCL_ORDER[hclen + 3]] == 0 {
        hclen -= 1;
    }

    bitwise_writer.add_bits(hlit as u32, 5)?;
    bitwise_writer.add_bits(hdist as u32, 5)?;
    bitwise_writer.add_bits(hclen as u32, 4)?;

    for &item in CLCL_ORDER.iter().take(hclen + 4) {
        bitwise_writer.add_bits(clcl[item], 3)?;
    }

    for k in 0..rle_len {
        let rle_k = usize::from(rle[k]);
        let rle_bits_k = u32::from(rle_bits[k]);
        bitwise_writer.add_huffman_bits(clsymbols[rle_k], clcl[rle_k])?;
        if rle_k == 16 {
            bitwise_writer.add_bits(rle_bits_k, 2)?;
        } else if rle_k == 17 {
            bitwise_writer.add_bits(rle_bits_k, 3)?;
        } else if rle_k == 18 {
            bitwise_writer.add_bits(rle_bits_k, 7)?;
        }
    }

    Ok(())
}

fn add_dynamic_tree<W: Write>(
    ll_lengths: &[u32],
    d_lengths: &[u32],
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let (_, best) = best_tree_encoding(ll_lengths, d_lengths);
    encode_tree(
        ll_lengths,
        d_lengths,
        (best & 1) != 0,
        (best & 2) != 0,
        (best & 4) != 0,
        bitwise_writer,
    )
}

/// Adds a deflate block with the given LZ77 data to the output.
/// `btype`: the block type, must be `Fixed` or `Dynamic`
/// `final_block`: whether to set the "final" bit on this block, must be the last block
/// `lstart`: where to start in the LZ77 data
/// `lend`: where to end in the LZ77 data (not inclusive)
/// `expected_data_size`: the uncompressed block size, used for assert, but you can
///   set it to `0` to not do the assertion.
/// `bitwise_writer`: writer responsible for appending bits
#[allow(clippy::too_many_arguments)]
fn add_lz77_block<W: Write>(
    btype: BlockType,
    final_block: bool,
    in_data: &[u8],
    lz77: &Lz77Store,
    lstart: usize,
    lend: usize,
    expected_data_size: usize,
    precomputed_dynamic: Option<([u32; ZOPFLI_NUM_LL], [u32; ZOPFLI_NUM_D])>,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    if btype == BlockType::Uncompressed {
        let length = lz77.get_byte_range(lstart, lend);
        let pos = if lstart == lend { 0 } else { lz77.pos[lstart] };
        let end = pos + length;
        return add_non_compressed_block(final_block, in_data, pos, end, bitwise_writer);
    }

    bitwise_writer.add_bit(u8::from(final_block))?;

    let (ll_lengths, d_lengths) = match btype {
        BlockType::Uncompressed => unreachable!(),
        BlockType::Fixed => {
            bitwise_writer.add_bit(1)?;
            bitwise_writer.add_bit(0)?;
            (FIXED_LL_LENGTHS, FIXED_D_LENGTHS)
        }
        BlockType::Dynamic => {
            bitwise_writer.add_bit(0)?;
            bitwise_writer.add_bit(1)?;
            let (ll_lengths, d_lengths) = match precomputed_dynamic {
                Some(pair) => pair,
                None => {
                    let (_, ll, d) = get_dynamic_lengths(lz77, lstart, lend);
                    (ll, d)
                }
            };

            let _detect_tree_size = bitwise_writer.bytes_written();
            add_dynamic_tree(&ll_lengths, &d_lengths, bitwise_writer)?;
            debug!(
                "treesize: {}",
                bitwise_writer.bytes_written() - _detect_tree_size
            );
            (ll_lengths, d_lengths)
        }
    };

    let mut ll_symbols = [0u32; ZOPFLI_NUM_LL];
    let mut d_symbols = [0u32; ZOPFLI_NUM_D];
    lengths_to_symbols_into(&ll_lengths, 15, &mut ll_symbols);
    lengths_to_symbols_into(&d_lengths, 15, &mut d_symbols);

    let detect_block_size = bitwise_writer.bytes_written();
    add_lz77_data(
        lz77,
        lstart,
        lend,
        expected_data_size,
        &ll_symbols,
        &ll_lengths,
        &d_symbols,
        &d_lengths,
        bitwise_writer,
    )?;

    bitwise_writer.add_huffman_bits(ll_symbols[256], ll_lengths[256])?;

    if log_enabled!(log::Level::Debug) {
        let _uncompressed_size = lz77.litlens[lstart..lend]
            .iter()
            .fold(0, |acc, &x| acc + x.size());
        let _compressed_size = bitwise_writer.bytes_written() - detect_block_size;
        debug!(
            "compressed block size: {} ({}k) (unc: {})",
            _compressed_size,
            _compressed_size / 1024,
            _uncompressed_size
        );
    }

    Ok(())
}

#[inline]
fn uncompressed_block_bits(byte_len: usize) -> f64 {
    let rem = byte_len % 65535;
    let blocks = byte_len / 65535 + usize::from(rem > 0);
    (blocks * 5 * 8 + byte_len * 8) as f64
}

/// Calculates block size in bits.
pub fn calculate_block_size(lz77: &Lz77Store, lstart: usize, lend: usize, btype: BlockType) -> f64 {
    match btype {
        BlockType::Uncompressed => uncompressed_block_bits(lz77.get_byte_range(lstart, lend)),
        BlockType::Fixed => {
            let mut ll_counts = [0usize; ZOPFLI_NUM_LL];
            let mut d_counts = [0usize; ZOPFLI_NUM_D];
            lz77.get_histogram_into(lstart, lend, &mut ll_counts, &mut d_counts);
            let sym_bits = calculate_fixed_symbol_bits_from_counts(&ll_counts, &d_counts)
                + FIXED_LL_LENGTHS[256] as usize;
            3.0 + sym_bits as f64
        }
        BlockType::Dynamic => get_dynamic_lengths(lz77, lstart, lend).0 + 3.0,
    }
}

/// Calculates dynamic block size (including 3-bit header) directly from symbol counts.
pub fn calculate_dynamic_block_size_from_counts(
    ll_counts_in: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
) -> f64 {
    get_dynamic_lengths_from_counts(ll_counts_in, d_counts).0 + 3.0
}

fn get_dynamic_lengths_from_counts(
    ll_counts_in: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
) -> (f64, [u32; ZOPFLI_NUM_LL], [u32; ZOPFLI_NUM_D]) {
    let mut ll_counts = *ll_counts_in;
    ll_counts[256] = 1; /* End symbol. */

    let mut ll_lengths = [0u32; ZOPFLI_NUM_LL];
    let mut d_lengths = [0u32; ZOPFLI_NUM_D];
    length_limited_code_lengths_into(&ll_counts, 15, &mut ll_lengths);
    length_limited_code_lengths_into(d_counts, 15, &mut d_lengths);
    patch_distance_codes_for_buggy_decoders(&mut d_lengths);

    let extra = extra_bits_from_counts(&ll_counts, d_counts);
    let treesize = calculate_tree_size(&ll_lengths, &d_lengths);
    let datasize = huffman_bits_from_counts(&ll_counts, d_counts, &ll_lengths, &d_lengths) + extra;

    let mut ll_counts2 = ll_counts;
    let mut d_counts2 = *d_counts;
    let ll_changed = optimize_huffman_for_rle(&mut ll_counts2);
    let d_changed = optimize_huffman_for_rle(&mut d_counts2);

    if !ll_changed && !d_changed {
        return ((treesize + datasize) as f64, ll_lengths, d_lengths);
    }

    let mut ll_lengths2 = ll_lengths;
    if ll_changed {
        length_limited_code_lengths_into(&ll_counts2, 15, &mut ll_lengths2);
    }
    let mut d_lengths2 = d_lengths;
    if d_changed {
        length_limited_code_lengths_into(&d_counts2, 15, &mut d_lengths2);
        patch_distance_codes_for_buggy_decoders(&mut d_lengths2);
    }

    if ll_lengths2 == ll_lengths && d_lengths2 == d_lengths {
        return ((treesize + datasize) as f64, ll_lengths, d_lengths);
    }

    let treesize2 = calculate_tree_size(&ll_lengths2, &d_lengths2);
    let datasize2 =
        huffman_bits_from_counts(&ll_counts, d_counts, &ll_lengths2, &d_lengths2) + extra;

    if treesize2 + datasize2 < treesize + datasize {
        ((treesize2 + datasize2) as f64, ll_lengths2, d_lengths2)
    } else {
        ((treesize + datasize) as f64, ll_lengths, d_lengths)
    }
}

fn get_dynamic_lengths(
    lz77: &Lz77Store,
    lstart: usize,
    lend: usize,
) -> (f64, [u32; ZOPFLI_NUM_LL], [u32; ZOPFLI_NUM_D]) {
    let mut ll_counts = [0usize; ZOPFLI_NUM_LL];
    let mut d_counts = [0usize; ZOPFLI_NUM_D];
    lz77.get_histogram_into(lstart, lend, &mut ll_counts, &mut d_counts);
    get_dynamic_lengths_from_counts(&ll_counts, &d_counts)
}

/// Adds all lit/len and dist codes from the lists as huffman symbols. Does not add
/// end code 256. `expected_data_size` is the uncompressed block size, used for
/// assert, but you can set it to `0` to not do the assertion.
#[allow(clippy::too_many_arguments)]
fn add_lz77_data<W: Write>(
    lz77: &Lz77Store,
    lstart: usize,
    lend: usize,
    expected_data_size: usize,
    ll_symbols: &[u32],
    ll_lengths: &[u32],
    d_symbols: &[u32],
    d_lengths: &[u32],
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let mut testlength = 0;

    for &item in &lz77.litlens[lstart..lend] {
        match item {
            LitLen::Literal(lit) => {
                let litlen = usize::from(lit);
                debug_assert!(litlen < 256);
                debug_assert!(ll_lengths[litlen] > 0);
                bitwise_writer.add_huffman_bits(ll_symbols[litlen], ll_lengths[litlen])?;
                testlength += 1;
            }
            LitLen::LengthDist(len, dist) => {
                let litlen = usize::from(len);
                assert!((3..=288).contains(&litlen));
                let lls = get_length_symbol(litlen);
                let ds = usize::from(get_dist_symbol(dist));
                debug_assert!(ll_lengths[lls] > 0);
                debug_assert!(d_lengths[ds] > 0);
                bitwise_writer.add_huffman_bits(ll_symbols[lls], ll_lengths[lls])?;
                let lextra = get_length_extra_bits(litlen);
                if lextra > 0 {
                    bitwise_writer.add_bits(get_length_extra_bits_value(litlen), lextra)?;
                }
                bitwise_writer.add_huffman_bits(d_symbols[ds], d_lengths[ds])?;
                let dextra = get_dist_extra_bits(dist);
                if dextra > 0 {
                    bitwise_writer.add_bits(u32::from(get_dist_extra_bits_value(dist)), dextra)?;
                }
                testlength += litlen;
            }
        }
    }
    debug_assert!(expected_data_size == 0 || testlength == expected_data_size);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_lz77_block_auto_type<W: Write>(
    final_block: bool,
    in_data: &[u8],
    lz77: &Lz77Store,
    lstart: usize,
    lend: usize,
    expected_data_size: usize,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    if lstart == lend {
        bitwise_writer.add_bits(u32::from(final_block), 1)?;
        bitwise_writer.add_bits(1, 2)?;
        bitwise_writer.add_bits(0, 7)?;
        return Ok(());
    }

    let mut ll_counts = [0usize; ZOPFLI_NUM_LL];
    let mut d_counts = [0usize; ZOPFLI_NUM_D];
    lz77.get_histogram_into(lstart, lend, &mut ll_counts, &mut d_counts);

    let byte_range = lz77.get_byte_range(lstart, lend);
    let uncompressedcost = uncompressed_block_bits(byte_range);
    let mut fixedcost = 3.0
        + (calculate_fixed_symbol_bits_from_counts(&ll_counts, &d_counts)
            + FIXED_LL_LENGTHS[256] as usize) as f64;
    let (dyn_body, dyn_ll, dyn_d) = get_dynamic_lengths_from_counts(&ll_counts, &d_counts);
    let dyncost = dyn_body + 3.0;

    let expensivefixed = (lz77.size() < 1000) || fixedcost <= dyncost * 1.1;

    let mut fixedstore = Lz77Store::new_flat();
    if expensivefixed {
        let instart = lz77.pos[lstart];
        let inend = instart + byte_range;

        lz77_optimal_fixed(in_data, instart, inend, &mut fixedstore);
        fixedcost = calculate_block_size(&fixedstore, 0, fixedstore.size(), BlockType::Fixed);
    }

    if uncompressedcost <= fixedcost && uncompressedcost <= dyncost {
        add_lz77_block(
            BlockType::Uncompressed,
            final_block,
            in_data,
            lz77,
            lstart,
            lend,
            expected_data_size,
            None,
            bitwise_writer,
        )
    } else if fixedcost <= dyncost {
        if expensivefixed {
            add_lz77_block(
                BlockType::Fixed,
                final_block,
                in_data,
                &fixedstore,
                0,
                fixedstore.size(),
                expected_data_size,
                None,
                bitwise_writer,
            )
        } else {
            add_lz77_block(
                BlockType::Fixed,
                final_block,
                in_data,
                lz77,
                lstart,
                lend,
                expected_data_size,
                None,
                bitwise_writer,
            )
        }
    } else {
        add_lz77_block(
            BlockType::Dynamic,
            final_block,
            in_data,
            lz77,
            lstart,
            lend,
            expected_data_size,
            Some((dyn_ll, dyn_d)),
            bitwise_writer,
        )
    }
}

/// Calculates block size in bits, automatically choosing the best block type, from precomputed counts.
pub fn calculate_block_size_auto_type_from_counts(
    ll_counts: &[usize; ZOPFLI_NUM_LL],
    d_counts: &[usize; ZOPFLI_NUM_D],
    byte_len: usize,
    fixed_sym_bits: usize,
    check_fixed: bool,
) -> f64 {
    let uncompressedcost = uncompressed_block_bits(byte_len);
    let fixedcost = if check_fixed {
        3.0 + (fixed_sym_bits + FIXED_LL_LENGTHS[256] as usize) as f64
    } else {
        uncompressedcost
    };
    let dyncost = get_dynamic_lengths_from_counts(ll_counts, d_counts).0 + 3.0;
    uncompressedcost.min(fixedcost).min(dyncost)
}

/// Calculates block size in bits, automatically using the best btype.
pub fn calculate_block_size_auto_type(lz77: &Lz77Store, lstart: usize, lend: usize) -> f64 {
    let mut ll_counts = [0usize; ZOPFLI_NUM_LL];
    let mut d_counts = [0usize; ZOPFLI_NUM_D];
    lz77.get_histogram_into(lstart, lend, &mut ll_counts, &mut d_counts);
    let byte_len = lz77.get_byte_range(lstart, lend);
    let check_fixed = lz77.size() <= 1000;
    let fixed_sym_bits = if check_fixed {
        calculate_fixed_symbol_bits_from_counts(&ll_counts, &d_counts)
    } else {
        0
    };
    calculate_block_size_auto_type_from_counts(
        &ll_counts,
        &d_counts,
        byte_len,
        fixed_sym_bits,
        check_fixed,
    )
}

fn add_all_blocks<W: Write>(
    splitpoints: &[usize],
    lz77: &Lz77Store,
    final_block: bool,
    in_data: &[u8],
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let mut last = 0;
    for &item in splitpoints {
        add_lz77_block_auto_type(false, in_data, lz77, last, item, 0, bitwise_writer)?;
        last = item;
    }
    add_lz77_block_auto_type(
        final_block,
        in_data,
        lz77,
        last,
        lz77.size(),
        0,
        bitwise_writer,
    )
}

fn blocksplit_attempt<W: Write>(
    options: &Options,
    final_block: bool,
    in_data: &[u8],
    instart: usize,
    inend: usize,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let mut splitpoints_uncompressed = Vec::with_capacity(options.maximum_block_splits as usize);

    blocksplit(
        in_data,
        instart,
        inend,
        options.maximum_block_splits,
        &mut splitpoints_uncompressed,
    );
    let npoints = splitpoints_uncompressed.len();

    // Fast path for a single block: skip merging into a second Lz77Store and skip unused cost calculation.
    if npoints == 0 {
        let store = lz77_optimal(
            in_data,
            instart,
            inend,
            options.iteration_count.get(),
            options.iterations_without_improvement.get(),
        );
        return add_all_blocks(&[], &store, final_block, in_data, bitwise_writer);
    }

    let need_second_split = npoints > 1;
    let mut totalcost = 0.0;
    let mut lz77 = if need_second_split {
        Lz77Store::new()
    } else {
        Lz77Store::new_flat()
    };
    let mut splitpoints = Vec::with_capacity(npoints);

    let mut last = instart;
    for &item in &splitpoints_uncompressed {
        let store = lz77_optimal(
            in_data,
            last,
            item,
            options.iteration_count.get(),
            options.iterations_without_improvement.get(),
        );
        if need_second_split {
            totalcost += calculate_block_size_auto_type(&store, 0, store.size());
        }

        debug_assert!(instart == inend || store.size() > 0);
        for (&litlens, &pos) in store.litlens.iter().zip(store.pos.iter()) {
            lz77.append_store_item(litlens, pos);
        }

        splitpoints.push(lz77.size());
        last = item;
    }

    let store = lz77_optimal(
        in_data,
        last,
        inend,
        options.iteration_count.get(),
        options.iterations_without_improvement.get(),
    );
    if need_second_split {
        totalcost += calculate_block_size_auto_type(&store, 0, store.size());
    }

    debug_assert!(instart == inend || store.size() > 0);
    for (&litlens, &pos) in store.litlens.iter().zip(store.pos.iter()) {
        lz77.append_store_item(litlens, pos);
    }

    if need_second_split {
        let mut splitpoints2 = Vec::with_capacity(splitpoints_uncompressed.len());
        let mut totalcost2 = 0.0;

        blocksplit_lz77(&lz77, options.maximum_block_splits, &mut splitpoints2);

        let mut last = 0;
        for &item in &splitpoints2 {
            totalcost2 += calculate_block_size_auto_type(&lz77, last, item);
            last = item;
        }
        totalcost2 += calculate_block_size_auto_type(&lz77, last, lz77.size());

        if totalcost2 < totalcost {
            splitpoints = splitpoints2;
        }
    }

    add_all_blocks(&splitpoints, &lz77, final_block, in_data, bitwise_writer)
}

/// Since an uncompressed block can be max 65535 in size, it actually adds
/// multiple blocks if needed.
fn add_non_compressed_block<W: Write>(
    final_block: bool,
    in_data: &[u8],
    instart: usize,
    inend: usize,
    bitwise_writer: &mut BitwiseWriter<W>,
) -> Result<(), Error> {
    let in_data = &in_data[instart..inend];

    let in_data_chunks = in_data.chunks(65535).size_hint().0;

    for (chunk, is_final) in in_data
        .chunks(65535)
        .flag_last()
        .chain(iter::once((&[][..], true)))
        .take(if final_block {
            cmp::max(in_data_chunks, 1)
        } else {
            in_data_chunks
        })
    {
        let blocksize = chunk.len();
        let nlen = !blocksize;

        bitwise_writer.add_bit(u8::from(final_block && is_final))?;
        bitwise_writer.add_bit(0)?;
        bitwise_writer.add_bit(0)?;

        bitwise_writer.finish_partial_bits()?;

        let header = [
            (blocksize & 0xFF) as u8,
            ((blocksize >> 8) & 0xFF) as u8,
            (nlen & 0xFF) as u8,
            ((nlen >> 8) & 0xFF) as u8,
        ];
        bitwise_writer.add_bytes(&header)?;
        bitwise_writer.add_bytes(chunk)?;
    }

    Ok(())
}

const WRITE_BUF_SIZE: usize = 4096;

struct BitwiseWriter<W> {
    bitbuf: u64,
    bitcount: u32,
    buf: [u8; WRITE_BUF_SIZE],
    buf_pos: usize,
    len: usize,
    out: W,
}

impl<W: Write> BitwiseWriter<W> {
    const fn new(out: W) -> Self {
        Self {
            bitbuf: 0,
            bitcount: 0,
            buf: [0; WRITE_BUF_SIZE],
            buf_pos: 0,
            len: 0,
            out,
        }
    }

    const fn bytes_written(&self) -> usize {
        self.len + self.buf_pos + ((self.bitcount as usize) + 7) / 8
    }

    fn flush_buf(&mut self) -> Result<(), Error> {
        if self.buf_pos > 0 {
            let n = self.buf_pos;
            self.buf_pos = 0;
            self.len += n;
            self.out.write_all(&self.buf[..n])?;
        }
        Ok(())
    }

    #[inline(never)]
    fn flush_u32(&mut self) -> Result<(), Error> {
        if self.buf_pos + 4 > WRITE_BUF_SIZE {
            self.flush_buf()?;
        }
        let bytes = (self.bitbuf as u32).to_le_bytes();
        self.buf[self.buf_pos..self.buf_pos + 4].copy_from_slice(&bytes);
        self.buf_pos += 4;
        self.bitbuf >>= 32;
        self.bitcount -= 32;
        Ok(())
    }

    fn add_bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        debug_assert_eq!(self.bitcount, 0);
        self.flush_buf()?;
        self.len += bytes.len();
        self.out.write_all(bytes)
    }

    #[inline(always)]
    fn add_bit(&mut self, bit: u8) -> Result<(), Error> {
        self.add_bits(u32::from(bit), 1)
    }

    #[inline(always)]
    fn add_bits(&mut self, symbol: u32, length: u32) -> Result<(), Error> {
        debug_assert!(length <= 32);
        debug_assert!(length == 32 || symbol < (1u32 << length));
        self.bitbuf |= u64::from(symbol) << self.bitcount;
        self.bitcount += length;
        if self.bitcount >= 32 {
            self.flush_u32()?;
        }
        Ok(())
    }

    #[inline(always)]
    fn add_huffman_bits(&mut self, symbol: u32, length: u32) -> Result<(), Error> {
        debug_assert!((1..=15).contains(&length));
        let reversed = symbol.reverse_bits() >> (32 - length);
        self.add_bits(reversed, length)
    }

    fn finish_partial_bits(&mut self) -> Result<(), Error> {
        while self.bitcount >= 8 {
            if self.buf_pos == WRITE_BUF_SIZE {
                self.flush_buf()?;
            }
            self.buf[self.buf_pos] = self.bitbuf as u8;
            self.buf_pos += 1;
            self.bitbuf >>= 8;
            self.bitcount -= 8;
        }
        if self.bitcount > 0 {
            if self.buf_pos == WRITE_BUF_SIZE {
                self.flush_buf()?;
            }
            self.buf[self.buf_pos] = self.bitbuf as u8;
            self.buf_pos += 1;
            self.bitbuf = 0;
            self.bitcount = 0;
        }
        self.flush_buf()
    }
}

#[cfg(test)]
mod test {
    use miniz_oxide::inflate;

    use super::*;

    #[test]
    fn weird_encoder_write_size_combinations_works() {
        let mut compressed_data = vec![];

        let default_options = Options::default();
        let mut encoder =
            DeflateEncoder::new(default_options, BlockType::default(), &mut compressed_data);

        encoder.write_all(&[0]).unwrap();
        encoder.write_all(&[]).unwrap();
        encoder.write_all(&[1, 2]).unwrap();
        encoder.write_all(&[]).unwrap();
        encoder.write_all(&[]).unwrap();
        encoder.write_all(&[3]).unwrap();
        encoder.write_all(&[4]).unwrap();

        encoder.finish().unwrap();

        let decompressed_data = inflate::decompress_to_vec(&compressed_data)
            .expect("Could not inflate compressed stream");

        assert_eq!(
            &[0, 1, 2, 3, 4][..],
            decompressed_data,
            "Decompressed data should match input data"
        );
    }

    #[test]
    fn too_small_write_buffer_works() {
        let mut tiny_buf = [0; 4];
        let mut encoder =
            DeflateEncoder::new(Options::default(), BlockType::Fixed, &mut tiny_buf[..]);

        encoder
            .write_all(b"data which won't compress into a very tiny buffer")
            .expect("First small data write should buffer into a chunk");

        encoder
            .finish()
            .expect_err("Flushing the pending buffer to the stream should fail gracefully");
    }

    fn reference_encode_tree_no_output(
        ll_lengths: &[u32],
        d_lengths: &[u32],
        use_16: bool,
        use_17: bool,
        use_18: bool,
    ) -> usize {
        let mut hlit = 29;
        let mut hdist = 29;
        let mut clcounts = [0usize; 19];
        while hlit > 0 && ll_lengths[257 + hlit - 1] == 0 {
            hlit -= 1;
        }
        while hdist > 0 && d_lengths[hdist] == 0 {
            hdist -= 1;
        }
        let hlit2 = hlit + 257;
        let lld_total = hlit2 + hdist + 1;
        let mut i = 0;
        while i < lld_total {
            let symbol = if i < hlit2 {
                ll_lengths[i]
            } else {
                d_lengths[i - hlit2]
            } as u8;
            let mut count = 1;
            if use_16 || (symbol == 0 && (use_17 || use_18)) {
                let mut j = i + 1;
                while j < lld_total {
                    let next_sym = if j < hlit2 {
                        ll_lengths[j]
                    } else {
                        d_lengths[j - hlit2]
                    } as u8;
                    if next_sym != symbol {
                        break;
                    }
                    count += 1;
                    j += 1;
                }
            }
            i += count;
            if symbol == 0 && count >= 3 {
                if use_18 {
                    while count >= 11 {
                        let c2 = cmp::min(count, 138);
                        clcounts[18] += 1;
                        count -= c2;
                    }
                }
                if use_17 {
                    while count >= 3 {
                        let c2 = cmp::min(count, 10);
                        clcounts[17] += 1;
                        count -= c2;
                    }
                }
            }
            if use_16 && count >= 4 {
                count -= 1;
                clcounts[usize::from(symbol)] += 1;
                while count >= 3 {
                    let c2 = cmp::min(count, 6);
                    clcounts[16] += 1;
                    count -= c2;
                }
            }
            clcounts[usize::from(symbol)] += count;
        }
        let mut clcl = [0u32; 19];
        length_limited_code_lengths_into(&clcounts, 7, &mut clcl);
        let mut hclen = 15;
        while hclen > 0 && clcounts[CLCL_ORDER[hclen + 3]] == 0 {
            hclen -= 1;
        }
        let mut size = 14 + (hclen + 4) * 3;
        for idx in 0..19 {
            size += clcl[idx] as usize * clcounts[idx];
        }
        size + clcounts[16] * 2 + clcounts[17] * 3 + clcounts[18] * 7
    }

    #[test]
    fn best_tree_encoding_matches_exhaustive_reference() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..200 {
            let mut ll = [0u32; ZOPFLI_NUM_LL];
            let mut d = [0u32; ZOPFLI_NUM_D];
            let mut run_val = 0u32;
            let mut run_rem = 0usize;
            for v in ll.iter_mut().chain(d.iter_mut()) {
                if run_rem == 0 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    run_val = if (seed >> 60) < 6 {
                        0
                    } else {
                        ((seed >> 32) % 15) as u32 + 1
                    };
                    run_rem = ((seed >> 48) % 20) as usize + 1;
                }
                *v = run_val;
                run_rem -= 1;
            }
            ll[256] = 1;
            d[0] = 1;
            d[1] = 1;

            let (fast_size, fast_mask) = best_tree_encoding(&ll, &d);
            let mut ref_size = usize::MAX;
            let mut ref_mask = 0u8;
            for mask in 0u8..8 {
                let s = reference_encode_tree_no_output(
                    &ll,
                    &d,
                    (mask & 1) != 0,
                    (mask & 2) != 0,
                    (mask & 4) != 0,
                );
                if s < ref_size {
                    ref_size = s;
                    ref_mask = mask;
                }
            }
            assert_eq!(fast_size, ref_size);
            assert_eq!(fast_mask, ref_mask);
        }
    }
}
