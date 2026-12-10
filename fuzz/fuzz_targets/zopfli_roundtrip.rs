#![no_main]

use std::num::NonZeroU64;

use libfuzzer_sys::fuzz_target;
use zopfli::{Format, Options};

fuzz_target!(|data: &[u8]| {
    let (ctrl, payload) = match data.split_first() {
        Some((&ctrl, rest)) => (ctrl, rest),
        None => (0, &[][..]),
    };

    let format = match ctrl % 3 {
        0 => Format::Deflate,
        1 => Format::Zlib,
        _ => Format::Gzip,
    };
    let iterations = u64::from((ctrl >> 2) % 4) + 1;
    let max_splits = u16::from((ctrl >> 4) & 7);

    let options = Options {
        iteration_count: NonZeroU64::new(iterations).unwrap(),
        iterations_without_improvement: NonZeroU64::new(4).unwrap(),
        maximum_block_splits: max_splits,
    };

    let mut out1 = Vec::new();
    zopfli::compress(options, format, payload, &mut out1).unwrap();

    // Compress a second time on the same thread to catch TLS scratch / hash generation leakage.
    let mut out2 = Vec::new();
    zopfli::compress(options, format, payload, &mut out2).unwrap();
    assert_eq!(out1, out2);

    let inflated = match format {
        Format::Deflate => miniz_oxide::inflate::decompress_to_vec(&out1).unwrap(),
        Format::Zlib => miniz_oxide::inflate::decompress_to_vec_zlib(&out1).unwrap(),
        Format::Gzip => {
            assert!(out1.len() >= 18);
            assert_eq!(&out1[..3], &[31, 139, 8]);
            let body = &out1[10..out1.len() - 8];
            let inflated = miniz_oxide::inflate::decompress_to_vec(body).unwrap();
            let trailer = &out1[out1.len() - 8..];
            assert_eq!(&trailer[..4], &crc32fast::hash(&inflated).to_le_bytes());
            assert_eq!(&trailer[4..], &(inflated.len() as u32).to_le_bytes());
            inflated
        }
    };

    assert_eq!(inflated, payload);
});
