//! Content-addressed store `v2/<build>/<2 hex>/<62 hex>`.
//!
//! The store holds bytes and knows nothing of packs. A value that crosses runs is serialised with its strings: it
//! never holds a run-local `Sym`, and the caller re-interns it on load through its `RunCx`.

mod location;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use camino::Utf8PathBuf;

pub use location::{ENV_VAR, env_override};

const LEGACY_VERSION_DIR: &str = "v1";
const VERSION_DIR: &str = "v2";
const TEMP_PREFIX: &str = ".tmp-";
/// A temporary file older than this belongs to a writer that crashed.
const STALE_TEMP: Duration = Duration::from_secs(3600);
/// Fallback allocation granularity on platforms without `st_blocks` or filesystems reporting zero blocks.
const FALLBACK_BLOCK_BYTES: u64 = 4096;
/// Retries when a concurrent eviction prunes an empty shard between `create_dir_all` and `tempfile_in`.
const CREATE_TEMP_ATTEMPTS: usize = 16;

const MAGIC: [u8; 4] = *b"PPC1";
const HEADER_LEN: usize = MAGIC.len() + size_of::<u64>() + blake3::OUT_LEN;

/// `blake3(tool version ‖ step id ‖ canonical options ‖ input digests)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(pub [u8; 32]);

impl Key {
    /// Every field is length-prefixed, so moving a byte from one field to the next changes the key.
    /// `options` is the step's canonical serialisation; the order of `inputs` is significant.
    pub fn derive(tool_version: &str, step_id: &str, options: &[u8], inputs: &[[u8; 32]]) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("packprune cache key v1");
        for field in [tool_version.as_bytes(), step_id.as_bytes(), options] {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        hasher.update(&(inputs.len() as u64).to_le_bytes());
        for digest in inputs {
            hasher.update(digest);
        }
        Self(*hasher.finalize().as_bytes())
    }

    pub fn to_hex(&self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }
}

#[derive(Debug)]
pub struct Store {
    pub dir: Utf8PathBuf,
    pub max_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Store {
    /// A corrupt or absent entry is a miss.
    pub fn get(&self, build: &str, key: &Key) -> Option<Vec<u8>> {
        let bytes = fs::read(self.entry_path(build, key)).ok()?;
        decode(&bytes).map(<[u8]>::to_vec)
    }

    /// Writes a temporary file and renames it, so a reader sees a whole entry or none. An existing entry, valid
    /// or not, is replaced.
    pub fn put(&self, build: &str, key: &Key, value: &[u8]) -> Result<(), CacheError> {
        let path = self.entry_path(build, key);
        let shard = path.parent().expect("an entry path has a shard directory");
        let mut temp = create_temp(shard)?;
        temp.write_all(&header(value))?;
        temp.write_all(value)?;
        // No fsync: after a power loss the renamed file may be short or empty, and the checksum makes it a miss.
        temp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Drops entries written by other builds (and any legacy `v1` tree) first, then evicts the current build's
    /// least-recently-written entries down to `max_bytes` counted by on-disk allocated size.
    pub fn evict(&self, build: &str) -> Result<(), CacheError> {
        let now = SystemTime::now();
        let current = build_dir(build);

        // A tree that cannot be swept must not stop the current build's eviction: report its error afterwards.
        // Legacy v1 entries are never read by v2; sweep them like another build's tree.
        let mut swept = sweep_build_tree(self.dir.join(LEGACY_VERSION_DIR).as_std_path(), now);

        let v2_root = self.dir.join(VERSION_DIR).into_std_path_buf();
        if let Some(builds) = read_dir_sorted(&v2_root)? {
            for entry in builds {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| is_build_dir(name) && name != current)
                {
                    let result = sweep_build_tree(&entry.path(), now);
                    if swept.is_ok() {
                        swept = result;
                    }
                }
            }
        }

        self.evict_current(&v2_root.join(&current), now)?;
        Ok(swept?)
    }

    fn evict_current(&self, root: &Path, now: SystemTime) -> Result<(), CacheError> {
        let Some(shards) = read_dir_sorted(root)? else {
            return Ok(());
        };
        let mut entries = Vec::new();
        let mut total = 0u64;
        for shard in shards {
            let Some(shard_name) = shard.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_shard_name(&shard_name) || !shard.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let shard_path = shard.path();
            let Some(files) = read_dir_sorted(&shard_path)? else {
                continue;
            };
            let mut kept = false;
            for file in files {
                let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                    kept = true;
                    continue;
                };
                let Some(meta) = file.metadata().ok().filter(|m| m.is_file()) else {
                    kept = true;
                    continue;
                };
                let written = meta.modified()?;
                if is_entry_name(&name) {
                    let size = allocated_bytes(&meta);
                    total = total.saturating_add(size);
                    entries.push((written, file.path(), size));
                    kept = true;
                } else if name.starts_with(TEMP_PREFIX)
                    && now
                        .duration_since(written)
                        .is_ok_and(|age| age > STALE_TEMP)
                {
                    remove(&file.path())?;
                } else {
                    kept = true;
                }
            }
            if !kept {
                remove_empty_dir(&shard_path)?;
            }
        }
        // The path breaks ties, so two entries with one timestamp always go in the same order.
        entries.sort();
        let mut touched_shards = BTreeSet::new();
        for (_, path, size) in entries {
            if total <= self.max_bytes {
                break;
            }
            remove(&path)?;
            if let Some(shard) = path.parent() {
                touched_shards.insert(shard.to_path_buf());
            }
            total = total.saturating_sub(size);
        }
        for shard in touched_shards {
            remove_empty_dir(&shard)?;
        }
        if total == 0 {
            remove_empty_dir(root)?;
        }
        Ok(())
    }

    fn entry_path(&self, build: &str, key: &Key) -> PathBuf {
        let hex = key.to_hex();
        let (shard, rest) = hex.split_at(2);
        self.dir
            .join(VERSION_DIR)
            .join(build_dir(build))
            .join(shard)
            .join(rest)
            .into_std_path_buf()
    }
}

/// Fixed-length hex directory name for `build`, so arbitrary strings stay a single safe path segment.
fn build_dir(build: &str) -> String {
    blake3::Hasher::new_derive_key("packprune cache build v2")
        .update(build.as_bytes())
        .finalize()
        .to_hex()
        .to_string()
}

fn create_temp(shard: &Path) -> io::Result<tempfile::NamedTempFile> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let result = fs::create_dir_all(shard).and_then(|()| {
            tempfile::Builder::new()
                .prefix(TEMP_PREFIX)
                .tempfile_in(shard)
        });
        match result {
            Ok(temp) => return Ok(temp),
            Err(e) if e.kind() == io::ErrorKind::NotFound && attempt < CREATE_TEMP_ATTEMPTS => {}
            Err(e) => return Err(e),
        }
    }
}

/// Removes completed entries and stale temp files from another build's (or legacy `v1`) shard tree without
/// touching in-flight temp files or non-empty directories belonging to concurrent writers.
fn sweep_build_tree(root: &Path, now: SystemTime) -> io::Result<()> {
    // Only a real directory is a cache tree: a link or a file named `v1` is left alone, never followed.
    if fs::symlink_metadata(root).is_ok_and(|meta| !meta.is_dir()) {
        return Ok(());
    }
    let Some(shards) = read_dir_sorted(root)? else {
        return Ok(());
    };
    for shard in shards {
        let Some(shard_name) = shard.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_shard_name(&shard_name) || !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let shard_path = shard.path();
        let Some(files) = read_dir_sorted(&shard_path)? else {
            continue;
        };
        for file in files {
            let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_entry_name(&name) {
                if file.file_type().is_ok_and(|t| t.is_file()) {
                    remove(&file.path())?;
                }
            } else if name.starts_with(TEMP_PREFIX) {
                let Some(meta) = file.metadata().ok().filter(|m| m.is_file()) else {
                    continue;
                };
                if meta
                    .modified()
                    .ok()
                    .and_then(|written| now.duration_since(written).ok())
                    .is_some_and(|age| age > STALE_TEMP)
                {
                    remove(&file.path())?;
                }
            }
        }
        remove_empty_dir(&shard_path)?;
    }
    remove_empty_dir(root)?;
    Ok(())
}

#[cfg(unix)]
fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    // POSIX specifies `st_blocks` in 512-byte units regardless of filesystem block size.
    let blocks = meta.blocks();
    if blocks == 0 && meta.len() > 0 {
        round_up_block(meta.len())
    } else {
        blocks.saturating_mul(512)
    }
}

#[cfg(not(unix))]
fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    round_up_block(meta.len())
}

fn round_up_block(len: u64) -> u64 {
    len.div_ceil(FALLBACK_BLOCK_BYTES)
        .saturating_mul(FALLBACK_BLOCK_BYTES)
}

fn header(value: &[u8]) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&MAGIC);
    header[4..12].copy_from_slice(&(value.len() as u64).to_le_bytes());
    header[12..].copy_from_slice(blake3::hash(value).as_bytes());
    header
}

/// The value of a whole entry; `None` for a short, long, foreign or altered file.
fn decode(bytes: &[u8]) -> Option<&[u8]> {
    let (head, value) = bytes.split_at_checked(HEADER_LEN)?;
    (head == header(value)).then_some(value)
}

fn is_hex(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_build_dir(name: &str) -> bool {
    is_hex(name, 64)
}

fn is_shard_name(name: &str) -> bool {
    is_hex(name, 2)
}

fn is_entry_name(name: &str) -> bool {
    is_hex(name, 62)
}

/// Sorted directory listing; `None` when the directory does not exist or disappeared concurrently.
fn read_dir_sorted(path: &Path) -> io::Result<Option<Vec<fs::DirEntry>>> {
    match fs::read_dir(path) {
        Ok(entries) => {
            let mut entries: Vec<_> = entries.collect::<io::Result<_>>()?;
            entries.sort_by_key(fs::DirEntry::file_name);
            Ok(Some(entries))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A file another process removed first is gone all the same.
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes a directory only if it is empty; a missing or concurrently populated directory is ignored.
fn remove_empty_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::DirectoryNotEmpty
                    | io::ErrorKind::AlreadyExists
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
        Ok(()) => Ok(()),
    }
}
