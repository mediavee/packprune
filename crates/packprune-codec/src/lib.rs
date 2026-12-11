pub mod audio;
pub mod glsl;
pub mod metrics;
pub mod minify;
pub mod nbt;
pub mod png;
pub mod properties;

mod vorbis_client;

#[cfg(test)]
mod validation;

use std::fmt::Display;

const MAX_DECODED_BYTES: usize = 512 * 1024 * 1024;

fn invalid(kind: &'static str, why: impl Display) -> CodecError {
    CodecError::Invalid {
        kind,
        why: why.to_string(),
    }
}

/// Zopfli's own default iteration count.
pub const DEFAULT_EFFORT: u8 = 15;

fn zopfli_iterations(effort: u8, size: usize, limit: usize) -> u64 {
    let iterations = u64::from(effort.min(DEFAULT_EFFORT));
    iterations.min(iterations * limit as u64 / size.max(1) as u64)
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("invalid {kind}: {why}")]
    Invalid { kind: &'static str, why: String },
}
