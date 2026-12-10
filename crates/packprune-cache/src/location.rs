//! The `PACKPRUNE_CACHE` override of the store's directory; the config and the engine resolve `cache.dir`.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use camino::Utf8PathBuf;

use crate::CacheError;

pub const ENV_VAR: &str = "PACKPRUNE_CACHE";

/// The directory `PACKPRUNE_CACHE` names; an unset or empty variable is no override.
pub fn env_override() -> Result<Option<Utf8PathBuf>, CacheError> {
    parse_override(std::env::var_os(ENV_VAR))
}

pub(crate) fn parse_override(value: Option<OsString>) -> Result<Option<Utf8PathBuf>, CacheError> {
    match value {
        Some(value) if !value.is_empty() => utf8(value.into()).map(Some),
        _ => Ok(None),
    }
}

fn utf8(path: PathBuf) -> Result<Utf8PathBuf, CacheError> {
    Utf8PathBuf::from_path_buf(path).map_err(|p| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not UTF-8: {}", p.display()),
        )
        .into()
    })
}
