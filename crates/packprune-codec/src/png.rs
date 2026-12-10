use std::cmp::Reverse;
use std::io::{Cursor, Read, Write};
use std::num::NonZeroU64;
use std::ops::{Deref, DerefMut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::read::ZlibDecoder;

use crate::{CodecError, MAX_DECODED_BYTES, invalid, zopfli_iterations};

/// The Zopfli time budget of an image: what 512×512 takes at the default effort, about 5 s.
const ZOPFLI_PIXELS: usize = 512 * 512;
/// Stop Zopfli early once 4 consecutive iterations fail to shrink the stream further.
const ZOPFLI_STALL_LIMIT: NonZeroU64 = NonZeroU64::new(4).expect("non-zero");
/// Matches `zopfli`'s internal master block size so large streams split identically to `zopfli::compress` without
/// allocating a 1 MiB `BufWriter` per call.
const ZOPFLI_MASTER_BLOCK_SIZE: usize = 1_000_000;
/// The effort from which [`optimise`] re-encodes small images itself rather than keep oxipng's winner.
const SEARCH_EFFORT: u8 = 3;
/// The bounds of that search, which costs six libdeflate level-12 passes per palette order.
const SEARCH_PIXELS: usize = 256 * 256;
const SEARCH_ROWS: u32 = 256;
/// The filtered bytes before a row that the brute-force filter compresses along with it, and its libdeflate level:
/// on vanilla and custom textures, level 5 picks better rows than level 1 at about the same cost.
const BRUTE_CONTEXT_BYTES: usize = 8192;
const BRUTE_LEVEL: u8 = 5;
/// Run Zopfli on oxipng's `own` candidate in [`search`] only when its libdeflate-12 size is within this percentage of
/// `best`'s Zopfli size (101 = +1 %).
const OWN_FINALIST_PCT: u64 = 101;
/// Screen `search` filter candidates at libdeflate level 6 before running near-optimal level 12: apples-to-apples
/// ranking keeps every candidate within `SCREEN_PCT` % + `SCREEN_SLACK` bytes of the best fast candidate (so tiny
/// files never drop a near-tie) while skipping obviously dominated filters at level 12.
const SCREEN_LEVEL: u8 = 6;
const SCREEN_PCT: u64 = 103;
const SCREEN_SLACK: usize = 16;

const BRUTE_LVL: libdeflater::CompressionLvl =
    match libdeflater::CompressionLvl::new(BRUTE_LEVEL as i32) {
        Ok(lvl) => lvl,
        Err(_) => panic!("valid libdeflate compression level"),
    };
const SCREEN_LVL: libdeflater::CompressionLvl =
    match libdeflater::CompressionLvl::new(SCREEN_LEVEL as i32) {
        Ok(lvl) => lvl,
        Err(_) => panic!("valid libdeflate compression level"),
    };

static ACTIVE_SCOPES: AtomicUsize = AtomicUsize::new(0);
static POOL_12: CompressorPool = CompressorPool::new(libdeflater::CompressionLvl::best());
static POOL_6: CompressorPool = CompressorPool::new(SCREEN_LVL);
static POOL_5: CompressorPool = CompressorPool::new(BRUTE_LVL);

struct CompressorPool {
    level: libdeflater::CompressionLvl,
    free: Mutex<Vec<libdeflater::Compressor>>,
}

impl CompressorPool {
    const fn new(level: libdeflater::CompressionLvl) -> Self {
        Self {
            level,
            free: Mutex::new(Vec::new()),
        }
    }

    fn acquire(&'static self) -> PooledCompressor {
        let compressor = {
            let mut guard = self.free.lock().unwrap_or_else(|e| e.into_inner());
            guard.pop()
        }
        .unwrap_or_else(|| libdeflater::Compressor::new(self.level));
        PooledCompressor {
            pool: self,
            compressor: Some(compressor),
        }
    }

    fn drain(&self) {
        let mut drained = Vec::new();
        {
            let mut guard = self.free.lock().unwrap_or_else(|e| e.into_inner());
            if ACTIVE_SCOPES.load(Ordering::Acquire) == 0 {
                std::mem::swap(&mut *guard, &mut drained);
            }
        }
        // Drop compressors outside the mutex so munmap does not stall other threads.
        drop(drained);
    }
}

struct PooledCompressor {
    pool: &'static CompressorPool,
    compressor: Option<libdeflater::Compressor>,
}

impl Deref for PooledCompressor {
    type Target = libdeflater::Compressor;

    fn deref(&self) -> &Self::Target {
        self.compressor
            .as_ref()
            .expect("pooled compressor is present until drop")
    }
}

impl DerefMut for PooledCompressor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.compressor
            .as_mut()
            .expect("pooled compressor is present until drop")
    }
}

impl Drop for PooledCompressor {
    fn drop(&mut self) {
        let Some(compressor) = self.compressor.take() else {
            return;
        };
        let cap = rayon::current_num_threads().max(1);
        let leftover = {
            let mut guard = self.pool.free.lock().unwrap_or_else(|e| e.into_inner());
            if ACTIVE_SCOPES.load(Ordering::Acquire) > 0 && guard.len() < cap {
                guard.push(compressor);
                None
            } else {
                Some(compressor)
            }
        };
        drop(leftover);
    }
}

/// Keeps pooled libdeflate compressors alive across PNG optimisations in a stage and releases all of them when the
/// last active scope drops so the ~9.5 MiB level-12 states do not stay resident in RSS.
pub struct CompressorScope(());

impl CompressorScope {
    pub fn enter() -> Self {
        ACTIVE_SCOPES.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
}

impl Drop for CompressorScope {
    fn drop(&mut self) {
        if ACTIVE_SCOPES.fetch_sub(1, Ordering::AcqRel) == 1 {
            POOL_12.drain();
            POOL_6.drain();
            POOL_5.drain();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// Unpremultiplied RGBA8, including RGB beneath fully transparent pixels.
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub effort: u8,
    pub keep_color_type: bool,
    pub keep_bit_depth: bool,
    pub keep_grayscale: bool,
    /// The client decodes with `javax.imageio`, not stb_image: ancillary chunks and 16-bit samples stay.
    pub imageio: bool,
    /// Rewrite RGB of fully transparent texels to aid PNG filtering (safe when the client overwrites them, e.g. via
    /// `TextureUtil.solidify`, or when requested by a lossy pass).
    pub optimize_alpha: bool,
}

#[derive(Clone, Debug)]
pub struct Quantization {
    pub max_colors: u16,
    pub quality: u8,
    pub dithering: f32,
}

/// The image; a wrong CRC on a critical chunk is an error (png skips ancillary ones). [`decode_stb`] reads such a
/// file as stb_image does.
pub fn decode(bytes: &[u8]) -> Result<Image, CodecError> {
    decode_checked(bytes, true)
}

/// The image as stb_image decodes it, which skips every chunk CRC: a PNG with a wrong CRC still loads.
pub fn decode_stb(bytes: &[u8]) -> Result<Image, CodecError> {
    decode_checked(bytes, false)
}

/// The image as the client of `options` reads it: critical chunk CRCs are checked only for `javax.imageio`.
fn decode_for(bytes: &[u8], options: &Options) -> Result<Image, CodecError> {
    decode_checked(bytes, options.imageio)
}

fn decode_checked(bytes: &[u8], check_crc: bool) -> Result<Image, CodecError> {
    validate_transparency(bytes)?;
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.ignore_checksums(!check_crc);
    decoder.set_limits(png::Limits {
        bytes: MAX_DECODED_BYTES,
    });
    // png performs no colour management. STRIP_16 takes the high byte, as stb_image does.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| invalid("PNG", e))?;
    if reader.info().animation_control.is_some() {
        return Err(invalid("PNG", "animated PNG is not supported"));
    }
    let width = reader.info().width;
    let height = reader.info().height;
    let rgba_len = image_len(width, height)?;
    let size = reader
        .output_buffer_size()
        .filter(|&n| n <= MAX_DECODED_BYTES)
        .ok_or_else(|| invalid("PNG", "decoded image exceeds the memory limit"))?;
    let mut pixels = vec![0; size];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|e| invalid("PNG", e))?;
    reader.finish().map_err(|e| invalid("PNG", e))?;
    let pixels = &pixels[..info.buffer_size()];
    let mut rgba = Vec::with_capacity(rgba_len);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(pixels),
        png::ColorType::Rgb => {
            for p in pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &v in pixels {
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for p in pixels.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        png::ColorType::Indexed => return Err(invalid("PNG", "palette was not expanded")),
    }
    Ok(Image {
        width,
        height,
        rgba,
    })
}

fn validate_transparency(bytes: &[u8]) -> Result<(), CodecError> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(invalid("PNG", "invalid signature"));
    }
    let mut rest = &bytes[8..];
    let mut color = None;
    let mut palette_len = 0;
    let mut data_seen = false;
    while !rest.is_empty() {
        let header = rest
            .get(..8)
            .ok_or_else(|| invalid("PNG", "truncated chunk"))?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let chunk = rest
            .get(..len.saturating_add(12))
            .ok_or_else(|| invalid("PNG", "truncated chunk"))?;
        match &header[4..] {
            b"IHDR" => color = chunk.get(17).copied(),
            b"PLTE" => palette_len = len / 3,
            b"IDAT" => data_seen = true,
            b"tRNS" => {
                // stb rejects these even when png would ignore or repair the chunk.
                let valid = !data_seen
                    && match color {
                        Some(0) => len == 2,
                        Some(2) => len == 6,
                        Some(3) => palette_len != 0 && len <= palette_len,
                        _ => false,
                    };
                if !valid {
                    return Err(invalid(
                        "PNG",
                        "client rejects tRNS placement, color type or length",
                    ));
                }
            }
            b"IEND" => break,
            _ => {}
        }
        rest = &rest[chunk.len()..];
    }
    Ok(())
}

fn bit_depth(bytes: &[u8]) -> Option<u8> {
    bytes
        .get(24)
        .copied()
        .filter(|_| bytes.get(12..16) == Some(b"IHDR"))
}

fn image_len(width: u32, height: u32) -> Result<usize, CodecError> {
    let size = u128::from(width) * u128::from(height) * 4;
    if width == 0 || height == 0 || size > MAX_DECODED_BYTES as u128 {
        return Err(invalid(
            "PNG",
            "invalid dimensions or decoded image exceeds the memory limit",
        ));
    }
    Ok(size as usize)
}

pub(crate) fn validate(image: &Image) -> Result<(), CodecError> {
    if image_len(image.width, image.height)? != image.rgba.len() {
        return Err(invalid("PNG", "RGBA length does not match dimensions"));
    }
    Ok(())
}

/// RGBA8, the smaller of the plain encoding and oxipng's None and MinSum filters.
pub fn encode(image: &Image) -> Result<Vec<u8>, CodecError> {
    validate(image)?;
    let plain = encode_rgba(image)?;
    let raw = oxipng::RawImage::new(
        image.width,
        image.height,
        oxipng::ColorType::RGBA,
        oxipng::BitDepth::Eight,
        image.rgba.clone(),
    )
    .map_err(|e| invalid("PNG", e))?;
    // Colour type and bit depth reductions belong to `optimise`, which knows the client quirks.
    let mut options = oxipng::Options::from_preset(0);
    options.color_type_reduction = false;
    options.palette_reduction = false;
    options.bit_depth_reduction = false;
    options.grayscale_reduction = false;
    options.filters = [oxipng::FilterStrategy::NONE, oxipng::FilterStrategy::MinSum]
        .into_iter()
        .collect();
    // Level 10 is libdeflate's first near-optimal parser; below it, sparse textures lose to the JDK.
    options.deflater = oxipng::Deflater::Libdeflater { compression: 10 };
    let filtered = raw
        .create_optimized_png(&options)
        .map_err(|e| invalid("PNG", e))?;
    // The plain encoding still wins on some tiny images.
    Ok(if filtered.len() < plain.len() {
        filtered
    } else {
        plain
    })
}

fn encode_rgba(image: &Image) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| invalid("PNG", e))?;
        writer
            .write_image_data(&image.rgba)
            .map_err(|e| invalid("PNG", e))?;
        writer.finish().map_err(|e| invalid("PNG", e))?;
    }
    Ok(out)
}

fn build_oxipng_options(options: &Options) -> oxipng::Options {
    let mut oxi = oxipng::Options::from_preset(2);
    oxi.strip = if options.imageio {
        oxipng::StripChunks::Safe
    } else {
        oxipng::StripChunks::All
    };
    oxi.color_type_reduction = !options.keep_color_type;
    oxi.palette_reduction = !options.keep_color_type;
    oxi.bit_depth_reduction = !options.keep_bit_depth;
    oxi.grayscale_reduction = !options.keep_grayscale && !options.keep_color_type;
    oxi.optimize_alpha = options.optimize_alpha;
    oxi.fix_errors = !options.imageio;
    oxi.max_decompressed_size = Some(MAX_DECODED_BYTES);
    oxi.fast_evaluation = true;
    oxi.filters = [
        oxipng::FilterStrategy::NONE,
        oxipng::FilterStrategy::SUB,
        oxipng::FilterStrategy::UP,
        oxipng::FilterStrategy::AVERAGE,
        oxipng::FilterStrategy::PAETH,
        oxipng::FilterStrategy::MinSum,
        oxipng::FilterStrategy::Entropy,
        oxipng::FilterStrategy::Bigrams,
        oxipng::FilterStrategy::BigEnt,
    ]
    .into_iter()
    .collect();
    oxi.deflater = oxipng::Deflater::Libdeflater { compression: 12 };
    oxi
}

/// Fast PNG optimisation using rich filter search and libdeflate level 12 (no Zopfli).
/// Returns the optimised PNG bytes (guaranteed <= `bytes.len()`) and the decoded input image.
pub fn optimise_fast(bytes: &[u8], options: &Options) -> Result<(Vec<u8>, Image), CodecError> {
    let before = decode_for(bytes, options)?;
    let out = optimise_fast_with_decoded(bytes, &before, options)?;
    Ok((out, before))
}

fn optimise_fast_with_decoded(
    bytes: &[u8],
    before: &Image,
    options: &Options,
) -> Result<Vec<u8>, CodecError> {
    // stb_image reads 16-bit samples as their high byte, so the 8-bit image it decodes is the whole picture.
    let eight_bit;
    let source = if !options.imageio && !options.keep_bit_depth && bit_depth(bytes) == Some(16) {
        eight_bit = encode(before)?;
        &eight_bit
    } else {
        bytes
    };
    let oxi = build_oxipng_options(options);
    let out = oxipng::optimize_from_memory(source, &oxi).map_err(|e| invalid("PNG", e))?;
    if !options.optimize_alpha && decode_for(&out, options)? != *before {
        return Err(invalid("PNG", "optimisation changed client-decoded pixels"));
    }
    Ok(if out.len() < bytes.len() {
        out
    } else {
        bytes.to_vec()
    })
}

/// Fast PNG optimisation directly from an in-memory RGBA8 [`Image`] (avoids an intermediate PNG encode+decode).
pub fn optimise_raw_fast(image: &Image, options: &Options) -> Result<Vec<u8>, CodecError> {
    validate(image)?;
    let raw = oxipng::RawImage::new(
        image.width,
        image.height,
        oxipng::ColorType::RGBA,
        oxipng::BitDepth::Eight,
        image.rgba.clone(),
    )
    .map_err(|e| invalid("PNG", e))?;
    let oxi = build_oxipng_options(options);
    raw.create_optimized_png(&oxi)
        .map_err(|e| invalid("PNG", e))
}

/// Recompresses the PNG's `IDAT` stream with Zopfli when `effort > 0` and within the pixel budget, keeping the
/// smaller of the input PNG and the Zopfli-recompressed PNG. Never emits a PNG larger than `png_bytes`.
pub fn zopfli_idat(png_bytes: &[u8], pixels: usize, effort: u8) -> Result<Vec<u8>, CodecError> {
    let Some(iteration_count) = NonZeroU64::new(zopfli_iterations(effort, pixels, ZOPFLI_PIXELS))
    else {
        return Ok(png_bytes.to_vec());
    };
    let Some((prefix, idat, suffix)) = split_idat_chunks(png_bytes) else {
        return Ok(png_bytes.to_vec());
    };
    let Some(inflated) = inflate(&idat)? else {
        return Ok(png_bytes.to_vec());
    };
    let recompressed = zopfli_zlib(&inflated, iteration_count)?;
    Ok(with_idat(prefix, &recompressed, suffix)
        .filter(|out| out.len() < png_bytes.len())
        .unwrap_or_else(|| png_bytes.to_vec()))
}

/// The zlib stream inflated; `None` beyond the memory limit.
fn inflate(zlib: &[u8]) -> Result<Option<Vec<u8>>, CodecError> {
    let mut inflated = Vec::new();
    ZlibDecoder::new(zlib)
        .take(MAX_DECODED_BYTES as u64 + 1)
        .read_to_end(&mut inflated)
        .map_err(|e| invalid("PNG", e))?;
    Ok((inflated.len() <= MAX_DECODED_BYTES).then_some(inflated))
}

fn zopfli_zlib(data: &[u8], iteration_count: NonZeroU64) -> Result<Vec<u8>, CodecError> {
    let options = zopfli::Options {
        iteration_count,
        iterations_without_improvement: ZOPFLI_STALL_LIMIT,
        ..Default::default()
    };
    let mut out = Vec::new();
    let mut encoder = zopfli::ZlibEncoder::new(options, zopfli::BlockType::Dynamic, &mut out)
        .map_err(|e| invalid("PNG", e))?;
    for chunk in data.chunks(ZOPFLI_MASTER_BLOCK_SIZE) {
        encoder.write_all(chunk).map_err(|e| invalid("PNG", e))?;
    }
    encoder.finish().map_err(|e| invalid("PNG", e))?;
    Ok(out)
}

/// `prefix` and `suffix` around a single `IDAT` chunk; `None` when `idat` is too long for one chunk.
fn with_idat(prefix: &[u8], idat: &[u8], suffix: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(prefix.len() + 12 + idat.len() + suffix.len());
    out.extend_from_slice(prefix);
    write_chunk(&mut out, b"IDAT", idat)?;
    out.extend_from_slice(suffix);
    Some(out)
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Option<()> {
    out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
    Some(())
}

/// Splits a PNG into `(before_first_idat, concatenated_idat_payload, after_last_idat)`.
fn split_idat_chunks(bytes: &[u8]) -> Option<(&[u8], Vec<u8>, &[u8])> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut pos = 8usize;
    let mut first_idat = None;
    let mut last_idat_end = 0usize;
    let mut idat = Vec::new();
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let end = pos.checked_add(12)?.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        let kind = &bytes[pos + 4..pos + 8];
        if kind == b"IDAT" {
            if first_idat.is_none() {
                first_idat = Some(pos);
            } else if last_idat_end != pos {
                // Non-contiguous IDAT is invalid PNG.
                return None;
            }
            idat.extend_from_slice(&bytes[pos + 8..pos + 8 + len]);
            last_idat_end = end;
        }
        pos = end;
        if kind == b"IEND" {
            break;
        }
    }
    let start = first_idat?;
    Some((&bytes[..start], idat, &bytes[last_idat_end..pos]))
}

pub fn optimise(bytes: &[u8], options: &Options) -> Result<Vec<u8>, CodecError> {
    let before = decode_for(bytes, options)?;
    let fast = optimise_fast_with_decoded(bytes, &before, options)?;
    let out = finish_optimise_with_decoded(&fast, &before, options)?;
    Ok(if out.len() < bytes.len() {
        out
    } else {
        bytes.to_vec()
    })
}

/// Runs the filter search and Zopfli finish stages on an already fast-optimised PNG (such as from [`optimise_fast`]),
/// checking client-decoded pixel equivalence. Never emits a PNG larger than `fast`.
pub fn finish_optimise(fast: &[u8], options: &Options) -> Result<Vec<u8>, CodecError> {
    let before = decode_for(fast, options)?;
    finish_optimise_with_decoded(fast, &before, options)
}

fn finish_optimise_with_decoded(
    fast: &[u8],
    before: &Image,
    options: &Options,
) -> Result<Vec<u8>, CodecError> {
    let pixels = before.width as usize * before.height as usize;
    let out = match search(fast, pixels, options)? {
        Some(out) => out,
        None => zopfli_idat(fast, pixels, options.effort)?,
    };
    if out != fast && !options.optimize_alpha && decode_for(&out, options)? != *before {
        return Err(invalid("PNG", "optimisation changed client-decoded pixels"));
    }
    Ok(if out.len() < fast.len() {
        out
    } else {
        fast.to_vec()
    })
}

/// Re-encodes the image data of `png_bytes` with each single filter and a deflate-guided filter per row, and an
/// indexed image also with its palette by frequency, all at libdeflate level 12. Zopfli then compresses the smallest
/// encoding, and also compresses the input's own when its libdeflate-12 size stays within [`OWN_FINALIST_PCT`] % of
/// that Zopfli result. Keeps every other chunk. `None`, leaving the caller's plain Zopfli pass, when the image is
/// outside the search bounds.
fn search(
    png_bytes: &[u8],
    pixels: usize,
    options: &Options,
) -> Result<Option<Vec<u8>>, CodecError> {
    if options.effort < SEARCH_EFFORT || pixels > SEARCH_PIXELS {
        return Ok(None);
    }
    let Some((prefix, own_idat, suffix)) = split_idat_chunks(png_bytes) else {
        return Ok(None);
    };
    let Some(image) = Scanlines::read(png_bytes).filter(|image| image.height <= SEARCH_ROWS) else {
        return Ok(None);
    };
    let _scope = CompressorScope::enter();
    let own_total = prefix.len() + own_idat.len();
    let mut best_idat = own_idat.clone();
    let mut best_filtered: Option<Vec<u8>> = None;
    let mut best_is_own = true;
    let mut best_total = own_total;
    let mut sorted_prefix_buf: Option<Vec<u8>> = None;

    {
        let mut screened: Vec<(bool, usize, Vec<u8>)> =
            Vec::with_capacity(SEARCH_FILTERS.len() * 2);
        let mut best_fast = usize::MAX;
        {
            let mut c_fast = POOL_6.acquire();
            image.screen_candidates(
                options.optimize_alpha,
                false,
                prefix.len(),
                &mut c_fast,
                &mut best_fast,
                &mut screened,
            );
            if !options.keep_color_type
                && let Some(sorted) = image.palette_by_frequency()
                && let Some(sp) = with_palette(prefix, &sorted.palette)
            {
                sorted.screen_candidates(
                    options.optimize_alpha,
                    true,
                    sp.len(),
                    &mut c_fast,
                    &mut best_fast,
                    &mut screened,
                );
                sorted_prefix_buf = Some(sp);
            }
        }

        let sp_len = sorted_prefix_buf.as_ref().map_or(0, Vec::len);
        let cutoff = ((best_fast as u64).saturating_mul(SCREEN_PCT) / 100) as usize + SCREEN_SLACK;
        let mut best_uses_sorted = false;

        if screened.iter().any(|&(_, fast, _)| fast <= cutoff) {
            let mut c12 = POOL_12.acquire();
            let mut zlib_buf = Vec::new();
            for (uses_sorted, fast, filtered) in screened {
                if fast > cutoff {
                    continue;
                }
                let p_len = if uses_sorted { sp_len } else { prefix.len() };
                if best_total <= p_len + 1 {
                    continue;
                }
                let bound = c12.zlib_compress_bound(filtered.len());
                let limit = (best_total - p_len - 1).min(bound);
                if limit == 0 {
                    continue;
                }
                if zlib_buf.len() < limit {
                    zlib_buf.resize(limit, 0);
                }
                if let Ok(len) = c12.zlib_compress(&filtered, &mut zlib_buf[..limit]) {
                    best_total = p_len + len;
                    best_idat.clear();
                    best_idat.extend_from_slice(&zlib_buf[..len]);
                    best_filtered = Some(filtered);
                    best_is_own = false;
                    best_uses_sorted = uses_sorted;
                }
            }
        }
        if !best_uses_sorted {
            sorted_prefix_buf = None;
        }
    }

    let mut best_prefix = sorted_prefix_buf.as_deref().unwrap_or(prefix);
    if let Some(iterations) =
        NonZeroU64::new(zopfli_iterations(options.effort, pixels, ZOPFLI_PIXELS))
    {
        let best_inflated = match best_filtered {
            Some(filtered) => Some(filtered),
            None => inflate(&best_idat)?,
        };
        if let Some(inflated) = best_inflated {
            let squeezed = zopfli_zlib(&inflated, iterations)?;
            if best_prefix.len() + squeezed.len() < best_total {
                best_total = best_prefix.len() + squeezed.len();
                best_idat = squeezed;
            }
        }
        if !best_is_own
            && (own_total as u64).saturating_mul(100)
                <= (best_total as u64).saturating_mul(OWN_FINALIST_PCT)
            && let Some(inflated) = inflate(&own_idat)?
        {
            let squeezed = zopfli_zlib(&inflated, iterations)?;
            if prefix.len() + squeezed.len() < best_total {
                best_prefix = prefix;
                best_idat = squeezed;
            }
        }
    }

    Ok(Some(
        with_idat(best_prefix, &best_idat, suffix)
            .filter(|out| out.len() < png_bytes.len())
            .unwrap_or_else(|| png_bytes.to_vec()),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowFilter {
    None = 0,
    Sub = 1,
    Up = 2,
    Average = 3,
    Paeth = 4,
}

impl RowFilter {
    const ALL: [Self; 5] = [Self::None, Self::Sub, Self::Up, Self::Average, Self::Paeth];
}

#[derive(Clone, Copy)]
enum FilterKind {
    Basic(RowFilter),
    Brute,
}

const SEARCH_FILTERS: [FilterKind; 6] = [
    FilterKind::Basic(RowFilter::None),
    FilterKind::Basic(RowFilter::Sub),
    FilterKind::Basic(RowFilter::Up),
    FilterKind::Basic(RowFilter::Average),
    FilterKind::Basic(RowFilter::Paeth),
    FilterKind::Brute,
];

#[inline]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(c));
    let p = a16 + b16 - c16;
    let pa = (p - a16).abs();
    let pb = (p - b16).abs();
    let pc = (p - c16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn optimize_alpha_row(filter: RowFilter, bpp: usize, row: &mut [u8], prev: &[u8]) {
    if filter == RowFilter::None || bpp < 2 {
        return;
    }
    let color_bytes = bpp - 1;
    let pixels = row.len() / bpp;
    for i in 0..pixels {
        if row[i * bpp + color_bytes] != 0 {
            continue;
        }
        let prev_px = if i == 0 {
            (0..pixels)
                .find(|&j| row[j * bpp + color_bytes] != 0)
                .unwrap_or(0)
        } else {
            i - 1
        };
        let dst = i * bpp;
        match filter {
            RowFilter::None => unreachable!(),
            RowFilter::Sub => {
                if prev_px != i {
                    let src = prev_px * bpp;
                    for j in 0..color_bytes {
                        row[dst + j] = row[src + j];
                    }
                }
            }
            RowFilter::Up => {
                row[dst..dst + color_bytes].copy_from_slice(&prev[dst..dst + color_bytes]);
            }
            RowFilter::Average => {
                for j in 0..color_bytes {
                    row[dst + j] = if i == 0 {
                        prev[dst + j] >> 1
                    } else {
                        ((u16::from(row[dst - bpp + j]) + u16::from(prev[dst + j])) >> 1) as u8
                    };
                }
            }
            RowFilter::Paeth => {
                for j in 0..color_bytes {
                    row[dst + j] = if i == 0 {
                        row[prev_px * bpp + j].min(prev[dst + j])
                    } else {
                        paeth_predictor(row[dst - bpp + j], prev[dst + j], prev[dst - bpp + j])
                    };
                }
            }
        }
    }
}

fn filter_row(filter: RowFilter, bpp: usize, row: &[u8], prev: &[u8], out: &mut Vec<u8>) {
    out.push(filter as u8);
    match filter {
        RowFilter::None => out.extend_from_slice(row),
        RowFilter::Sub => {
            out.extend_from_slice(&row[..bpp]);
            out.extend(row[bpp..].iter().zip(row).map(|(c, l)| c.wrapping_sub(*l)));
        }
        RowFilter::Up => {
            out.extend(row.iter().zip(prev).map(|(c, u)| c.wrapping_sub(*u)));
        }
        RowFilter::Average => {
            out.extend(
                row[..bpp]
                    .iter()
                    .zip(prev)
                    .map(|(c, &u)| c.wrapping_sub(u >> 1)),
            );
            out.extend(
                row[bpp..]
                    .iter()
                    .zip(row)
                    .zip(&prev[bpp..])
                    .map(|((&c, &l), &u)| {
                        c.wrapping_sub(((u16::from(l) + u16::from(u)) >> 1) as u8)
                    }),
            );
        }
        RowFilter::Paeth => {
            out.extend(row[..bpp].iter().zip(prev).map(|(c, &u)| c.wrapping_sub(u)));
            out.extend(
                row[bpp..]
                    .iter()
                    .zip(row)
                    .zip(&prev[bpp..])
                    .zip(prev)
                    .map(|(((&c, &l), &u), &lu)| c.wrapping_sub(paeth_predictor(l, u, lu))),
            );
        }
    }
}

/// The unfiltered rows of a non-interlaced PNG of at most 8 bits per sample, packed as in the file.
struct Scanlines {
    width: u32,
    height: u32,
    bpp: usize,
    has_alpha: bool,
    depth: u8,
    palette: Vec<oxipng::RGBA8>,
    data: Vec<u8>,
}

impl Scanlines {
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_limits(png::Limits {
            bytes: MAX_DECODED_BYTES,
        });
        decoder.set_transformations(png::Transformations::IDENTITY);
        let mut reader = decoder.read_info().ok()?;
        let info = reader.info();
        if info.interlaced || info.animation_control.is_some() {
            return None;
        }
        let depth = match info.bit_depth {
            png::BitDepth::One => 1,
            png::BitDepth::Two => 2,
            png::BitDepth::Four => 4,
            png::BitDepth::Eight => 8,
            png::BitDepth::Sixteen => return None,
        };
        let (bpp, has_alpha, palette) = match info.color_type {
            png::ColorType::Grayscale => (1, false, Vec::new()),
            png::ColorType::Rgb => (3, false, Vec::new()),
            png::ColorType::Indexed => {
                let alpha = info.trns.as_deref().unwrap_or_default();
                let palette = info.palette.as_deref()?.as_chunks::<3>().0;
                let entries = palette
                    .iter()
                    .enumerate()
                    .map(|(i, &[r, g, b])| {
                        oxipng::RGBA8::new(r, g, b, alpha.get(i).copied().unwrap_or(255))
                    })
                    .collect();
                (1, false, entries)
            }
            png::ColorType::GrayscaleAlpha => (2, true, Vec::new()),
            png::ColorType::Rgba => (4, true, Vec::new()),
        };
        let (width, height) = info.size();
        if height == 0 {
            return None;
        }
        let mut data = vec![0; reader.output_buffer_size()?];
        reader.next_frame(&mut data).ok()?;
        let stride = data.len() / height as usize;
        if stride < bpp || stride * height as usize != data.len() {
            return None;
        }
        Some(Self {
            width,
            height,
            bpp,
            has_alpha,
            depth,
            palette,
            data,
        })
    }

    fn stride(&self) -> usize {
        self.data.len() / self.height as usize
    }

    fn filter_basic(&self, filter: RowFilter, optimize_alpha: bool, out: &mut Vec<u8>) {
        let stride = self.stride();
        out.clear();
        out.reserve(self.height as usize * (stride + 1));
        if optimize_alpha && self.has_alpha {
            let mut prev = vec![0u8; stride];
            let mut row_buf = vec![0u8; stride];
            for row in self.data.chunks_exact(stride) {
                row_buf.copy_from_slice(row);
                optimize_alpha_row(filter, self.bpp, &mut row_buf, &prev);
                filter_row(filter, self.bpp, &row_buf, &prev, out);
                std::mem::swap(&mut prev, &mut row_buf);
            }
        } else {
            let zeros = vec![0u8; stride];
            let mut prev = zeros.as_slice();
            for row in self.data.chunks_exact(stride) {
                filter_row(filter, self.bpp, row, prev, out);
                prev = row;
            }
        }
    }

    fn filter_brute(&self, optimize_alpha: bool, out: &mut Vec<u8>) {
        let stride = self.stride();
        let line_len = stride + 1;
        let num_lines = BRUTE_CONTEXT_BYTES.div_ceil(line_len) + 1;
        let limit = line_len * num_lines;
        out.clear();
        out.reserve(self.height as usize * line_len);

        let mut compressor = POOL_5.acquire();
        let cap = compressor.deflate_compress_bound(limit);
        let mut scratch = vec![0u8; cap];
        let mut best_line = Vec::with_capacity(line_len);
        let opt_alpha = optimize_alpha && self.has_alpha;
        let mut prev_buf = vec![0u8; stride];
        let mut row_buf = if opt_alpha {
            vec![0u8; stride]
        } else {
            Vec::new()
        };
        let mut best_raw = if opt_alpha {
            vec![0u8; stride]
        } else {
            Vec::new()
        };

        for (row_idx, row) in self.data.chunks_exact(stride).enumerate() {
            let prev = if opt_alpha || row_idx == 0 {
                prev_buf.as_slice()
            } else {
                &self.data[(row_idx - 1) * stride..row_idx * stride]
            };
            if row.iter().all(|&x| x == 0) {
                filter_row(RowFilter::None, self.bpp, row, prev, out);
                if opt_alpha {
                    prev_buf.copy_from_slice(row);
                }
                continue;
            }
            let offset = out.len();
            let mut best_limit = cap;
            best_line.clear();
            for filter in RowFilter::ALL {
                if opt_alpha {
                    row_buf.copy_from_slice(row);
                    optimize_alpha_row(filter, self.bpp, &mut row_buf, prev);
                    filter_row(filter, self.bpp, &row_buf, prev, out);
                } else {
                    filter_row(filter, self.bpp, row, prev, out);
                }
                let ctx_start = out.len().saturating_sub(limit);
                if let Ok(size) =
                    compressor.deflate_compress(&out[ctx_start..], &mut scratch[..best_limit])
                {
                    best_line.clear();
                    best_line.extend_from_slice(&out[offset..]);
                    if opt_alpha {
                        best_raw.copy_from_slice(&row_buf);
                    }
                    best_limit = size.saturating_sub(1);
                }
                out.truncate(offset);
            }
            out.extend_from_slice(&best_line);
            if opt_alpha {
                prev_buf.copy_from_slice(&best_raw);
            }
        }
    }

    fn filter(&self, kind: FilterKind, optimize_alpha: bool, out: &mut Vec<u8>) {
        match kind {
            FilterKind::Basic(filter) => self.filter_basic(filter, optimize_alpha, out),
            FilterKind::Brute => self.filter_brute(optimize_alpha, out),
        }
    }

    /// Filters the scanlines with each search strategy and screens them at libdeflate level 6, keeping candidates
    /// within [`SCREEN_PCT`] % + [`SCREEN_SLACK`] B of the best fast candidate for the level-12 pass.
    fn screen_candidates(
        &self,
        optimize_alpha: bool,
        uses_sorted: bool,
        prefix_len: usize,
        c_fast: &mut libdeflater::Compressor,
        best_fast: &mut usize,
        out: &mut Vec<(bool, usize, Vec<u8>)>,
    ) {
        let filtered_len = self.height as usize * (self.stride() + 1);
        let bound = c_fast.zlib_compress_bound(filtered_len);
        let mut zlib_buf = vec![0u8; bound];
        let mut filtered = Vec::with_capacity(filtered_len);

        for kind in SEARCH_FILTERS {
            self.filter(kind, optimize_alpha, &mut filtered);
            let limit = if *best_fast == usize::MAX {
                bound
            } else {
                let cutoff =
                    ((*best_fast as u64).saturating_mul(SCREEN_PCT) / 100) as usize + SCREEN_SLACK;
                cutoff.saturating_sub(prefix_len).min(bound)
            };
            if limit == 0 {
                continue;
            }
            if let Ok(len) = c_fast.zlib_compress(&filtered, &mut zlib_buf[..limit]) {
                let total = prefix_len + len;
                if total < *best_fast {
                    *best_fast = total;
                }
                let mut kept = Vec::new();
                std::mem::swap(&mut kept, &mut filtered);
                out.push((uses_sorted, total, kept));
            }
        }
    }

    #[cfg(test)]
    fn compress(&self, optimize_alpha: bool) -> Result<Vec<Vec<u8>>, CodecError> {
        let _scope = CompressorScope::enter();
        let mut compressor = POOL_12.acquire();
        let filtered_len = self.height as usize * (self.stride() + 1);
        let bound = compressor.zlib_compress_bound(filtered_len);
        let mut filtered = Vec::with_capacity(filtered_len);
        let mut out = Vec::with_capacity(SEARCH_FILTERS.len());
        for kind in SEARCH_FILTERS {
            self.filter(kind, optimize_alpha, &mut filtered);
            let mut idat = vec![0u8; bound];
            let len = compressor
                .zlib_compress(&filtered, &mut idat)
                .map_err(|e| invalid("PNG", e))?;
            idat.truncate(len);
            out.push(idat);
        }
        Ok(out)
    }

    /// The indexed image with its unused entries dropped and the others by decreasing use, translucent ones first so
    /// tRNS stays short; `None` when that is already the order. oxipng's own sorts ignore frequency.
    fn palette_by_frequency(&self) -> Option<Self> {
        let palette = &self.palette;
        let bits = self.depth as usize;
        if palette.is_empty() {
            return None;
        }
        let stride = self.stride();
        let mask = u8::MAX >> (8 - bits);
        let shift = |x: usize| 8 - bits - (x * bits) % 8;
        let mut counts = vec![0_usize; palette.len()];
        for row in self.data.chunks_exact(stride) {
            for x in 0..self.width as usize {
                let index = (row[x * bits / 8] >> shift(x)) & mask;
                *counts.get_mut(usize::from(index))? += 1;
            }
        }
        let mut order: Vec<_> = (0..palette.len()).filter(|&i| counts[i] > 0).collect();
        order.sort_by_key(|&i| (palette[i].a == u8::MAX, Reverse(counts[i]), i));
        if order.iter().copied().eq(0..palette.len()) {
            return None;
        }
        let mut remap = vec![0_u8; palette.len()];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = u8::try_from(new).ok()?;
        }
        let mut data = self.data.clone();
        for row in data.chunks_exact_mut(stride) {
            for x in 0..self.width as usize {
                let byte = &mut row[x * bits / 8];
                let index = (*byte >> shift(x)) & mask;
                *byte = (*byte & !(mask << shift(x))) | (remap[usize::from(index)] << shift(x));
            }
        }
        Some(Self {
            palette: order.iter().map(|&i| palette[i]).collect(),
            data,
            ..*self
        })
    }
}

/// `prefix` (the chunks before IDAT) with its PLTE and tRNS rewritten for `palette`; `None` when another chunk
/// refers to palette indices.
fn with_palette(prefix: &[u8], palette: &[oxipng::RGBA8]) -> Option<Vec<u8>> {
    let mut out = prefix.get(..8)?.to_vec();
    let mut rest = &prefix[8..];
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let chunk = rest.get(..len.checked_add(12)?)?;
        match &chunk[4..8] {
            b"PLTE" => {
                let rgb: Vec<_> = palette.iter().flat_map(|c| [c.r, c.g, c.b]).collect();
                write_chunk(&mut out, b"PLTE", &rgb)?;
                if let Some(last) = palette.iter().rposition(|c| c.a != u8::MAX) {
                    let alpha: Vec<_> = palette[..=last].iter().map(|c| c.a).collect();
                    write_chunk(&mut out, b"tRNS", &alpha)?;
                }
            }
            b"tRNS" => {}
            b"bKGD" | b"hIST" => return None,
            _ => out.extend_from_slice(chunk),
        }
        rest = &rest[chunk.len()..];
    }
    Some(out)
}

/// The image with the colour of fully transparent pixels zeroed; `None` when none has a colour.
pub fn clear_transparent(image: &Image) -> Option<Image> {
    let hidden = |p: &[u8; 4]| p[3] == 0 && p[..3] != [0; 3];
    if !image.rgba.as_chunks::<4>().0.iter().any(hidden) {
        return None;
    }
    let mut cleared = image.clone();
    for pixel in cleared.rgba.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            pixel[..3].fill(0);
        }
    }
    Some(cleared)
}

/// The image quantised to a palette, as an indexed PNG for [`optimise`]; `None` when no pixel changes.
pub fn quantize(image: &Image, quantization: &Quantization) -> Result<Option<Vec<u8>>, CodecError> {
    validate(image)?;
    let pixels: Vec<_> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
        .collect();
    let mut attr = imagequant::new();
    attr.set_max_colors(u32::from(quantization.max_colors))
        .map_err(|e| invalid("PNG quantization", e))?;
    attr.set_quality(0, quantization.quality)
        .map_err(|e| invalid("PNG quantization", e))?;
    let mut input = attr
        .new_image(pixels, image.width as usize, image.height as usize, 0.0)
        .map_err(|e| invalid("PNG quantization", e))?;
    let mut result = attr
        .quantize(&mut input)
        .map_err(|e| invalid("PNG quantization", e))?;
    result
        .set_dithering_level(quantization.dithering)
        .map_err(|e| invalid("PNG quantization", e))?;
    let (palette, indices) = result
        .remapped(&mut input)
        .map_err(|e| invalid("PNG quantization", e))?;
    let unchanged = indices
        .iter()
        .zip(image.rgba.as_chunks::<4>().0)
        .all(|(&i, p)| {
            let c = palette[usize::from(i)];
            [c.r, c.g, c.b, c.a] == *p
        });
    if unchanged {
        return Ok(None);
    }
    let mut candidate = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut candidate, image.width, image.height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(
            palette
                .iter()
                .flat_map(|p| [p.r, p.g, p.b])
                .collect::<Vec<_>>(),
        );
        encoder.set_trns(palette.iter().map(|p| p.a).collect::<Vec<_>>());
        let mut writer = encoder.write_header().map_err(|e| invalid("PNG", e))?;
        writer
            .write_image_data(&indices)
            .map_err(|e| invalid("PNG", e))?;
        writer.finish().map_err(|e| invalid("PNG", e))?;
    }
    Ok(Some(candidate))
}

#[cfg(test)]
mod tests {
    use std::iter;

    use super::*;

    fn fixture(depth: png::BitDepth, color: png::ColorType, pixels: &[u8], gamma: bool) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 1, 1);
            encoder.set_depth(depth);
            encoder.set_color(color);
            if gamma {
                encoder.set_source_gamma(png::ScaledFloat::new(1.0));
            }
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(pixels).unwrap();
        }
        out
    }

    /// `bytes` with the CRC of its first `kind` chunk wrong.
    fn with_wrong_crc(mut bytes: Vec<u8>, kind: &[u8; 4]) -> Vec<u8> {
        let mut pos = 8;
        loop {
            let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            if &bytes[pos + 4..pos + 8] == kind {
                bytes[pos + 8 + len] ^= 0xff;
                return bytes;
            }
            pos += 12 + len;
        }
    }

    #[test]
    fn a_wrong_crc_is_optimised_for_stb_and_kept_for_imageio() {
        // Grey RGBA, which oxipng shrinks, with a large ICC profile after IHDR, as some editors write it.
        let rgba: Vec<u8> = (0..=255u8).flat_map(|v| [v, v, v, 255]).collect();
        let mut clean = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut clean, 16, 16);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&rgba).unwrap();
        }
        let mut profile = b"icc\0\0".to_vec();
        let noise: Vec<u8> = iter::repeat_with(noise(7)).take(2048).collect();
        profile.extend(zopfli_zlib(&noise, NonZeroU64::MIN).unwrap());
        let mut tagged = clean[..33].to_vec();
        write_chunk(&mut tagged, b"iCCP", &profile).unwrap();
        tagged.extend_from_slice(&clean[33..]);
        let image = decode(&clean).unwrap();

        let ancillary = with_wrong_crc(tagged, b"iCCP");
        let critical = with_wrong_crc(clean, b"IDAT");
        assert_eq!(
            decode(&ancillary).unwrap(),
            image,
            "png skips ancillary CRCs"
        );
        assert!(decode(&critical).is_err());
        for bytes in [ancillary, critical] {
            assert_eq!(decode_stb(&bytes).unwrap(), image);
            for options in [Options::default(), SEARCHED] {
                let out = optimise(&bytes, &options).unwrap();
                assert!(out.len() < bytes.len());
                assert_eq!(decode(&out).unwrap(), image, "CRCs written right");
                let imageio = Options {
                    imageio: true,
                    ..options
                };
                assert!(optimise(&bytes, &imageio).is_err());
            }
        }
    }

    #[test]
    fn stb_rejects_invalid_transparency_chunks() {
        // LWJGL stb 3.4.1 rejects these fixtures before decoding any pixels.
        for bytes in [
            include_bytes!("fixtures/rgba-trns.png").as_slice(),
            include_bytes!("fixtures/gray-alpha-trns.png"),
            include_bytes!("fixtures/rgb-short-trns.png"),
            include_bytes!("fixtures/gray-long-trns.png"),
            include_bytes!("fixtures/rgb-late-trns.png"),
            include_bytes!("fixtures/palette-early-trns.png"),
            include_bytes!("fixtures/palette-long-trns.png"),
        ] {
            assert!(decode(bytes).is_err());
            assert!(optimise(bytes, &Options::default()).is_err());
        }
        let valid = include_bytes!("fixtures/rgb-valid-trns.png");
        assert_eq!(decode(valid).unwrap().rgba, [0, 0, 0, 0]);
    }

    #[test]
    fn stb_gamma_and_high_byte_semantics_survive_optimisation() {
        for (depth, pixels, expected) in [
            (
                png::BitDepth::Eight,
                vec![32, 128, 240, 0],
                vec![32, 128, 240, 0],
            ),
            (
                png::BitDepth::Sixteen,
                vec![0x12, 0xff, 0x80, 0xfe, 0xab, 0xcd, 0xff, 0],
                vec![0x12, 0x80, 0xab, 0xff],
            ),
        ] {
            let bytes = fixture(depth, png::ColorType::Rgba, &pixels, true);
            assert_eq!(decode(&bytes).unwrap().rgba, expected);
            let out = optimise(&bytes, &Options::default()).unwrap();
            assert_eq!(decode(&out).unwrap().rgba, expected);
        }
    }

    #[test]
    fn palette_low_depth_and_grayscale_alpha_expand_to_rgba() {
        let grey = fixture(
            png::BitDepth::Two,
            png::ColorType::Grayscale,
            &[0b1000_0000],
            false,
        );
        assert_eq!(decode(&grey).unwrap().rgba, [170, 170, 170, 255]);
        let ga = fixture(
            png::BitDepth::Eight,
            png::ColorType::GrayscaleAlpha,
            &[17, 9],
            false,
        );
        assert_eq!(decode(&ga).unwrap().rgba, [17, 17, 17, 9]);
    }

    #[test]
    fn transparent_rgb_and_thread_count_are_preserved() {
        let bytes = fixture(
            png::BitDepth::Eight,
            png::ColorType::Rgba,
            &[42, 7, 15, 0],
            false,
        );
        let outputs: Vec<_> = [1, 8]
            .into_iter()
            .map(|threads| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| optimise(&bytes, &Options::default()).unwrap())
            })
            .collect();
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(decode(&outputs[0]).unwrap().rgba, [42, 7, 15, 0]);
    }

    #[test]
    fn quantization_changes_pixels_or_yields_nothing() {
        let rgba = (0..1024)
            .flat_map(|i| {
                let grey = (i % 32 * 8) as u8;
                [grey, grey, grey, 255]
            })
            .collect::<Vec<_>>();
        let image = Image {
            width: 32,
            height: 32,
            rgba,
        };
        let exact = Quantization {
            max_colors: 256,
            quality: 100,
            dithering: 1.0,
        };
        assert_eq!(quantize(&image, &exact).unwrap(), None);
        let coarse = Quantization {
            max_colors: 4,
            ..exact
        };
        let candidate = quantize(&image, &coarse).unwrap().unwrap();
        let out = decode(&optimise(&candidate, &Options::default()).unwrap()).unwrap();
        assert_ne!(out, image);
        let colours: std::collections::BTreeSet<_> = out.rgba.as_chunks::<4>().0.iter().collect();
        assert!(colours.len() <= 4, "{}", colours.len());
    }

    #[test]
    fn encoding_is_no_larger_than_the_jdk() {
        // A 64×64 sparse texture as JDK 25's ImageIO writes it (TYPE_INT_ARGB).
        let jdk = include_bytes!("fixtures/jdk-sparse.png");
        let image = decode(jdk).unwrap();
        let out = encode(&image).unwrap();
        assert!(out.len() <= jdk.len(), "{} > {}", out.len(), jdk.len());
        assert_eq!(decode(&out).unwrap(), image);
    }

    #[test]
    fn encoding_is_never_larger_than_plain_rgba() {
        // oxipng spends a few more bytes than plain RGBA on a single opaque pixel.
        let image = Image {
            width: 1,
            height: 1,
            rgba: vec![25, 37, 52, 255],
        };
        let plain = encode_rgba(&image).unwrap();
        assert_eq!(encode(&image).unwrap(), plain);
    }

    #[test]
    fn encoding_leaves_colour_type_reductions_to_the_quirk_aware_optimiser() {
        // ImageIO clients (1.12.2 and older) brighten a grey PNG; only the optimiser knows which
        // clients a file meets, so the encoder must not make the PNG grey itself.
        let image = Image {
            width: 16,
            height: 16,
            rgba: (0..=255u8).flat_map(|v| [v, v, v, 255]).collect(),
        };
        let bytes = encode(&image).unwrap();
        assert_eq!((bytes[24], bytes[25]), (8, 6), "RGBA8");
        let kept = optimise(
            &bytes,
            &Options {
                keep_grayscale: true,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(!matches!(kept[25], 0 | 4), "colour type {}", kept[25]);
    }

    #[test]
    fn clearing_transparent_colour_touches_only_hidden_pixels() {
        let image = Image {
            width: 2,
            height: 2,
            rgba: vec![7, 8, 9, 0, 1, 2, 3, 255, 0, 0, 0, 0, 4, 5, 6, 128],
        };
        let cleared = clear_transparent(&image).unwrap();
        assert_eq!(
            cleared.rgba,
            [0, 0, 0, 0, 1, 2, 3, 255, 0, 0, 0, 0, 4, 5, 6, 128]
        );
        assert_eq!(clear_transparent(&cleared), None);
    }

    fn chunks(bytes: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        let mut rest = &bytes[8..];
        while rest.len() >= 12 {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            names.push(String::from_utf8_lossy(&rest[4..8]).into_owned());
            rest = &rest[12 + len..];
        }
        names
    }

    #[test]
    fn stb_clients_lose_ancillary_chunks_and_sixteen_bit_samples_imageio_keeps_them() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 4, 4);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            encoder.set_source_gamma(png::ScaledFloat::new(0.45455));
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            encoder.set_pixel_dims(Some(png::PixelDimensions {
                xppu: 2835,
                yppu: 2835,
                unit: png::Unit::Meter,
            }));
            let pixels: Vec<u8> = (0..16u16)
                .flat_map(|i| {
                    let v = i * 4099;
                    [v, v / 2, 65535 - v, 65535]
                        .into_iter()
                        .flat_map(u16::to_be_bytes)
                })
                .collect();
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&pixels).unwrap();
        }
        let before = decode(&bytes).unwrap();

        let stb = optimise(&bytes, &Options::default()).unwrap();
        assert_eq!(decode(&stb).unwrap(), before);
        assert_eq!(stb[24], 8, "bit depth");
        assert!(
            chunks(&stb)
                .iter()
                .all(|c| ["IHDR", "PLTE", "tRNS", "IDAT", "IEND"].contains(&c.as_str())),
            "{:?}",
            chunks(&stb)
        );

        let imageio = optimise(
            &bytes,
            &Options {
                imageio: true,
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(imageio[24], 16, "bit depth");
        assert!(
            chunks(&imageio).iter().any(|c| c == "sRGB"),
            "{:?}",
            chunks(&imageio)
        );
    }

    /// A deterministic pseudo-random byte stream.
    fn noise(seed: u32) -> impl FnMut() -> u8 {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8
        }
    }

    /// Grey bands that alternate between noisy horizontal and noisy vertical gradients, so the best filter changes
    /// every 8 rows between Sub and Up.
    fn striped_gradient() -> Vec<u8> {
        let (width, height) = (64, 64);
        let mut next = noise(7);
        let mut grey = vec![0_u8; width * height];
        for y in 0..height {
            for x in 0..width {
                let step = next() % 5;
                grey[y * width + x] = if y / 8 % 2 == 0 {
                    let left = if x == 0 {
                        next()
                    } else {
                        grey[y * width + x - 1]
                    };
                    left.wrapping_add(step).wrapping_sub(2)
                } else {
                    let up = if y % 8 == 0 {
                        next()
                    } else {
                        grey[(y - 1) * width + x]
                    };
                    up.wrapping_add(step).wrapping_sub(2)
                };
            }
        }
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width as u32, height as u32);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&grey).unwrap();
        }
        out
    }

    /// 32×32 at 4 bits: ten opaque entries, then two fully transparent ones with distinct RGB, the last of which
    /// is the background.
    fn backwards_palette() -> (Vec<u8>, Vec<[u8; 4]>) {
        let mut palette: Vec<_> = (0..10_u8)
            .map(|i| [i * 25, 200 - i * 20, 40 + i * 9, 255])
            .collect();
        palette.extend([[10, 10, 200, 0], [10, 200, 10, 0]]);
        let (width, height) = (32_usize, 32_usize);
        let indices: Vec<u8> = (0..width * height)
            .map(|i| {
                let (x, y) = (i % width, i / width);
                let (dx, dy) = (x.abs_diff(16), y.abs_diff(16));
                if dx * dx + dy * dy < 100 {
                    ((x + y) / 3 % 10) as u8
                } else if x < 4 && y < 4 {
                    10
                } else {
                    11
                }
            })
            .collect();
        let packed: Vec<u8> = indices
            .chunks_exact(width)
            .flat_map(|row| {
                row.chunks(2)
                    .map(|pair| pair[0] << 4 | pair.get(1).copied().unwrap_or(0))
            })
            .collect();
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width as u32, height as u32);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Four);
            encoder.set_palette(
                palette
                    .iter()
                    .flat_map(|c| [c[0], c[1], c[2]])
                    .collect::<Vec<_>>(),
            );
            encoder.set_trns(palette.iter().map(|c| c[3]).collect::<Vec<_>>());
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&packed).unwrap();
        }
        (out, palette)
    }

    fn chunk<'a>(bytes: &'a [u8], kind: &str) -> Option<&'a [u8]> {
        let mut rest = &bytes[8..];
        while rest.len() >= 12 {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            if &rest[4..8] == kind.as_bytes() {
                return Some(&rest[8..8 + len]);
            }
            rest = &rest[12 + len..];
        }
        None
    }

    const SEARCHED: Options = Options {
        effort: crate::DEFAULT_EFFORT,
        keep_color_type: false,
        keep_bit_depth: false,
        keep_grayscale: false,
        imageio: false,
        optimize_alpha: false,
    };

    /// What `optimise` gave before it searched: oxipng's winner recompressed by Zopfli.
    fn oxipng_then_zopfli(bytes: &[u8], options: &Options) -> Vec<u8> {
        let (fast, image) = optimise_fast(bytes, options).unwrap();
        let pixels = image.width as usize * image.height as usize;
        zopfli_idat(&fast, pixels, options.effort).unwrap()
    }

    #[test]
    fn brute_force_row_filter_beats_every_single_filter_on_mixed_bands() {
        let bytes = striped_gradient();
        let sizes: Vec<_> = Scanlines::read(&bytes)
            .unwrap()
            .compress(false)
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect();
        let (single, brute) = (&sizes[..5], sizes[5]);
        assert!(single.iter().all(|&size| brute < size), "{sizes:?}");

        let out = optimise(&bytes, &SEARCHED).unwrap();
        assert_eq!(decode(&out).unwrap(), decode(&bytes).unwrap());
        let before = oxipng_then_zopfli(&bytes, &SEARCHED);
        assert!(
            out.len() < before.len(),
            "{} >= {}",
            out.len(),
            before.len()
        );
    }

    #[test]
    fn palette_by_frequency_shortens_trns_and_keeps_transparent_colours() {
        let (bytes, palette) = backwards_palette();
        let before = decode(&bytes).unwrap();
        assert!(before.rgba.as_chunks::<4>().0.contains(&[10, 10, 200, 0]));
        let out = search(&bytes, 32 * 32, &SEARCHED).unwrap().unwrap();
        assert!(out.len() < bytes.len(), "{} >= {}", out.len(), bytes.len());
        assert_eq!((out[24], out[25]), (4, 3), "bit depth and colour type");
        let plte = chunk(&out, "PLTE").unwrap();
        assert_eq!(plte[..6], [10, 200, 10, 10, 10, 200], "background first");
        assert_eq!(plte.len(), palette.len() * 3);
        assert_eq!(chunk(&out, "tRNS").unwrap(), [0, 0]);
        assert_eq!(decode(&out).unwrap(), before);

        let optimised = optimise(&bytes, &SEARCHED).unwrap();
        assert_eq!(decode(&optimised).unwrap(), before);
        assert!(optimised.len() <= oxipng_then_zopfli(&bytes, &SEARCHED).len());
    }

    #[test]
    fn search_is_deterministic_across_thread_counts() {
        for bytes in [striped_gradient(), backwards_palette().0] {
            let image = decode(&bytes).unwrap();
            let pixels = image.width as usize * image.height as usize;
            assert!(search(&bytes, pixels, &SEARCHED).unwrap().is_some());
            let outputs: Vec<_> = [1, 8]
                .into_iter()
                .map(|threads| {
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .build()
                        .unwrap()
                        .install(|| optimise(&bytes, &SEARCHED).unwrap())
                })
                .collect();
            assert_eq!(outputs[0], outputs[1]);
        }
    }

    #[test]
    fn search_keeps_client_quirks() {
        let (indexed, _) = backwards_palette();
        let kept = optimise(
            &indexed,
            &Options {
                keep_color_type: true,
                ..SEARCHED
            },
        )
        .unwrap();
        assert_eq!(kept[25], 3, "colour type");
        assert_eq!(chunk(&kept, "PLTE"), chunk(&indexed, "PLTE"));
        assert_eq!(decode(&kept).unwrap(), decode(&indexed).unwrap());

        let grey = encode(&Image {
            width: 16,
            height: 16,
            rgba: (0..=255u8).flat_map(|v| [v, v, v, 255]).collect(),
        })
        .unwrap();
        let kept = optimise(
            &grey,
            &Options {
                keep_grayscale: true,
                ..SEARCHED
            },
        )
        .unwrap();
        assert!(!matches!(kept[25], 0 | 4), "colour type {}", kept[25]);

        let mut tagged = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut tagged, 32, 32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            encoder.set_pixel_dims(Some(png::PixelDimensions {
                xppu: 2835,
                yppu: 2835,
                unit: png::Unit::Meter,
            }));
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&decode(&indexed).unwrap().rgba)
                .unwrap();
        }
        let imageio = Options {
            imageio: true,
            ..SEARCHED
        };
        let kept = optimise(&tagged, &imageio).unwrap();
        let fast = optimise_fast(&tagged, &imageio).unwrap().0;
        assert!(search(&fast, 32 * 32, &imageio).unwrap().is_some());
        assert_eq!(decode(&kept).unwrap(), decode(&tagged).unwrap());
        for kind in ["sRGB", "pHYs"] {
            assert!(
                chunk(&kept, kind).is_some(),
                "{kind} in {:?}",
                chunks(&kept)
            );
        }
    }

    #[test]
    fn zopfli_zlib_matches_zopfli_compress() {
        let next = noise(42);
        let samples: [Vec<u8>; 3] = [
            Vec::new(),
            b"hello world".to_vec(),
            iter::repeat_with(next).take(8192).collect(),
        ];
        let iters = NonZeroU64::new(3).unwrap();
        let options = zopfli::Options {
            iteration_count: iters,
            iterations_without_improvement: ZOPFLI_STALL_LIMIT,
            ..Default::default()
        };
        for sample in &samples {
            let mut expected = Vec::new();
            zopfli::compress(
                options,
                zopfli::Format::Zlib,
                sample.as_slice(),
                &mut expected,
            )
            .unwrap();
            let actual = zopfli_zlib(sample, iters).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn finish_optimise_matches_full_optimise() {
        for bytes in [striped_gradient(), backwards_palette().0] {
            let full = optimise(&bytes, &SEARCHED).unwrap();
            let (fast, _) = optimise_fast(&bytes, &SEARCHED).unwrap();
            let finished = finish_optimise(&fast, &SEARCHED).unwrap();
            assert_eq!(finished, full);
        }
    }

    #[test]
    fn in_memory_filters_round_trip_every_color_type() {
        let mut next = noise(99);
        let cases: Vec<(png::ColorType, Vec<u8>)> = vec![
            (
                png::ColorType::Grayscale,
                iter::repeat_with(&mut next).take(16 * 16).collect(),
            ),
            (
                png::ColorType::Rgb,
                iter::repeat_with(&mut next).take(16 * 16 * 3).collect(),
            ),
            (
                png::ColorType::GrayscaleAlpha,
                iter::repeat_with(&mut next).take(16 * 16 * 2).collect(),
            ),
            (
                png::ColorType::Rgba,
                (0..16 * 16)
                    .flat_map(|i| {
                        let a = if i % 5 == 0 { 0 } else { next() };
                        [next(), next(), next(), a]
                    })
                    .collect(),
            ),
        ];
        for (color, pixels) in cases {
            let mut encoded = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut encoded, 16, 16);
                encoder.set_color(color);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().unwrap();
                writer.write_image_data(&pixels).unwrap();
            }
            let expected = decode(&encoded).unwrap();
            let (prefix, _, suffix) = split_idat_chunks(&encoded).unwrap();
            let scanlines = Scanlines::read(&encoded).unwrap();
            for idat in scanlines.compress(false).unwrap() {
                let candidate = with_idat(prefix, &idat, suffix).unwrap();
                assert_eq!(decode(&candidate).unwrap(), expected);
            }
            if color == png::ColorType::Rgba {
                for idat in scanlines.compress(true).unwrap() {
                    let candidate = with_idat(prefix, &idat, suffix).unwrap();
                    let decoded = decode(&candidate).unwrap();
                    for (before_px, after_px) in expected
                        .rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(decoded.rgba.as_chunks::<4>().0)
                    {
                        assert_eq!(before_px[3], after_px[3]);
                        if before_px[3] != 0 {
                            assert_eq!(before_px, after_px);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn compressor_pool_reuses_and_drains_when_scope_exits() {
        static TEST_POOL: CompressorPool = CompressorPool::new(BRUTE_LVL);
        let scope = CompressorScope::enter();
        {
            let _c1 = TEST_POOL.acquire();
            let _c2 = TEST_POOL.acquire();
        }
        assert!(!TEST_POOL.free.lock().unwrap().is_empty());
        drop(scope);
        TEST_POOL.drain();
        if ACTIVE_SCOPES.load(Ordering::Acquire) == 0 {
            assert!(TEST_POOL.free.lock().unwrap().is_empty());
        }
    }
}
