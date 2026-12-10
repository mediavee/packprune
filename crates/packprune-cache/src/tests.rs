use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};

use super::*;

const WORKER_ENV: &str = "PACKPRUNE_CACHE_TEST_WORKER";
const BUILD: &str = "build-a";
const OTHER_BUILD: &str = "build-b";
const HEADER: usize = HEADER_LEN;

fn store_in(dir: &tempfile::TempDir, max_bytes: u64) -> Store {
    Store {
        dir: Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap(),
        max_bytes,
    }
}

fn entry_files_in(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut files = Vec::new();
    let Ok(shards) = fs::read_dir(root) else {
        return files;
    };
    for shard in shards {
        let shard = shard.unwrap();
        if !shard.file_type().unwrap().is_dir() {
            continue;
        }
        for file in fs::read_dir(shard.path()).unwrap() {
            let file = file.unwrap();
            if is_entry_name(file.file_name().to_str().unwrap()) {
                files.push((file.path(), allocated_bytes(&file.metadata().unwrap())));
            }
        }
    }
    files
}

fn entry_files(store: &Store, build: &str) -> Vec<(PathBuf, u64)> {
    entry_files_in(
        store
            .dir
            .join(VERSION_DIR)
            .join(build_dir(build))
            .as_std_path(),
    )
}

fn set_written(path: &Path, at: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.next() as usize % (max_len + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    fn digest(&mut self) -> [u8; 32] {
        std::array::from_fn(|_| self.next() as u8)
    }
}

#[test]
fn put_then_get_returns_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "step", b"", &[]);
    assert_eq!(store.get(BUILD, &key), None);
    store.put(BUILD, &key, b"value").unwrap();
    assert_eq!(store.get(BUILD, &key).as_deref(), Some(&b"value"[..]));
    store.put(BUILD, &key, b"").unwrap();
    assert_eq!(store.get(BUILD, &key).as_deref(), Some(&b""[..]));
}

#[test]
fn entries_sit_at_v2_build_two_hex_sixty_two_hex() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key([0xab; 32]);
    store.put(BUILD, &key, b"x").unwrap();
    let path = store
        .dir
        .join(format!("v2/{}/ab/{}", build_dir(BUILD), "ab".repeat(31)));
    assert!(path.is_file(), "{path}");
}

#[test]
fn keys_differ_when_any_field_changes() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..500 {
        let version = String::from_utf8_lossy(&rng.bytes(8)).into_owned();
        let step = String::from_utf8_lossy(&rng.bytes(8)).into_owned();
        let options = rng.bytes(16);
        let inputs: Vec<[u8; 32]> = (0..1 + rng.next() % 3).map(|_| rng.digest()).collect();
        let key = Key::derive(&version, &step, &options, &inputs);
        assert_eq!(key, Key::derive(&version, &step, &options, &inputs));

        assert_ne!(
            key,
            Key::derive(&format!("{version}x"), &step, &options, &inputs)
        );
        assert_ne!(
            key,
            Key::derive(&version, &format!("{step}x"), &options, &inputs)
        );
        let mut other = options.clone();
        other.push(0);
        assert_ne!(key, Key::derive(&version, &step, &other, &inputs));
        for i in 0..inputs.len() {
            let mut other = inputs.clone();
            other[i][(rng.next() % 32) as usize] ^= 1 << (rng.next() % 8);
            assert_ne!(key, Key::derive(&version, &step, &options, &other));
        }
        let mut longer = inputs.clone();
        longer.push(inputs[0]);
        assert_ne!(key, Key::derive(&version, &step, &options, &longer));
    }
}

#[test]
fn keys_differ_when_a_byte_moves_between_fields() {
    let base = Key::derive("ab", "c", b"", &[]);
    assert_ne!(base, Key::derive("a", "bc", b"", &[]));
    assert_ne!(base, Key::derive("a", "b", b"c", &[]));
    assert_ne!(
        Key::derive("v", "s", b"o", &[]),
        Key::derive("v", "so", b"", &[])
    );
    let (a, b) = ([1; 32], [2; 32]);
    assert_ne!(
        Key::derive("v", "s", b"", &[a, b]),
        Key::derive("v", "s", b"", &[b, a])
    );
}

#[test]
fn truncated_entry_is_a_miss_then_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "s", b"", &[]);
    let value = vec![7u8; 300];
    store.put(BUILD, &key, &value).unwrap();
    let path = store.entry_path(BUILD, &key);
    let whole = fs::read(&path).unwrap();
    for len in 0..whole.len() {
        fs::write(&path, &whole[..len]).unwrap();
        assert_eq!(store.get(BUILD, &key), None, "truncated to {len} bytes");
    }
    store.put(BUILD, &key, b"fresh").unwrap();
    assert_eq!(store.get(BUILD, &key).as_deref(), Some(&b"fresh"[..]));
}

#[test]
fn altered_entry_is_a_miss_then_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "s", b"", &[]);
    store.put(BUILD, &key, &[7u8; 64]).unwrap();
    let path = store.entry_path(BUILD, &key);
    let whole = fs::read(&path).unwrap();
    for at in 0..whole.len() {
        let mut altered = whole.clone();
        altered[at] ^= 0x01;
        fs::write(&path, &altered).unwrap();
        assert_eq!(store.get(BUILD, &key), None, "byte {at} flipped");
    }
    let mut longer = whole;
    longer.push(0);
    fs::write(&path, &longer).unwrap();
    assert_eq!(store.get(BUILD, &key), None, "trailing byte");

    store.put(BUILD, &key, b"fresh").unwrap();
    assert_eq!(store.get(BUILD, &key).as_deref(), Some(&b"fresh"[..]));
}

#[test]
fn eviction_keeps_the_most_recently_written_under_max_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store_in(&dir, u64::MAX);
    let keys: Vec<Key> = (0..10u8)
        .map(|i| Key::derive(BUILD, "s", &[i], &[]))
        .collect();
    // Written out of key order, so the order of the directory listing cannot pass for the order of writes.
    let order = [3, 7, 0, 9, 1, 5, 2, 8, 4, 6];
    for (rank, &i) in order.iter().enumerate() {
        store.put(BUILD, &keys[i], &[i as u8; 100]).unwrap();
        set_written(
            &store.entry_path(BUILD, &keys[i]),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1000 + rank as u64),
        );
    }
    let entry = allocated_bytes(&fs::metadata(store.entry_path(BUILD, &keys[0])).unwrap());
    store.max_bytes = 4 * entry + entry / 2;

    store.evict(BUILD).unwrap();

    let total: u64 = entry_files(&store, BUILD)
        .iter()
        .map(|(_, size)| size)
        .sum();
    assert!(total <= store.max_bytes, "{total} > {}", store.max_bytes);
    for (rank, &i) in order.iter().enumerate() {
        assert_eq!(
            store.get(BUILD, &keys[i]).is_some(),
            rank >= 6,
            "entry written {rank}th"
        );
    }
}

#[test]
fn eviction_counts_allocated_bytes_for_small_entries() {
    let dir = tempfile::tempdir().unwrap();
    // 500 entries of 100 B payload (144 B logical) total ~70 KiB logically, well under 256 KiB,
    // but allocate at least 500 * 4 KiB = 2 MiB on disk.
    let store = store_in(&dir, 256 * 1024);
    for i in 0..500u32 {
        let key = Key::derive(BUILD, "step", &i.to_le_bytes(), &[]);
        store.put(BUILD, &key, &[0xaa; 100]).unwrap();
    }

    store.evict(BUILD).unwrap();

    let remaining = entry_files(&store, BUILD);
    let allocated: u64 = remaining.iter().map(|(_, size)| size).sum();
    assert!(
        allocated <= store.max_bytes,
        "allocated {allocated} > max_bytes {}",
        store.max_bytes
    );
    assert!(
        remaining.len() < 500,
        "small entries must be evicted by allocated size"
    );
    assert!(!remaining.is_empty());
}

#[test]
fn eviction_drops_other_builds_before_current_build() {
    let dir = tempfile::tempdir().unwrap();
    let cur_key = Key::derive(BUILD, "step", b"cur", &[]);
    let old_key = Key::derive(OTHER_BUILD, "step", b"old", &[]);

    // Even when the other build's entry is newer and the cache is over max_bytes, the other build goes first.
    let mut store = store_in(&dir, u64::MAX);
    store.put(BUILD, &cur_key, &[1u8; 10_000]).unwrap();
    set_written(
        &store.entry_path(BUILD, &cur_key),
        SystemTime::UNIX_EPOCH + Duration::from_secs(1000),
    );
    store.put(OTHER_BUILD, &old_key, &[2u8; 10_000]).unwrap();
    set_written(
        &store.entry_path(OTHER_BUILD, &old_key),
        SystemTime::UNIX_EPOCH + Duration::from_secs(2000),
    );
    let cur_alloc = allocated_bytes(&fs::metadata(store.entry_path(BUILD, &cur_key)).unwrap());
    store.max_bytes = cur_alloc;

    store.evict(BUILD).unwrap();

    assert!(store.get(OTHER_BUILD, &old_key).is_none());
    assert!(store.get(BUILD, &cur_key).is_some());
    assert!(
        !store
            .dir
            .join(VERSION_DIR)
            .join(build_dir(OTHER_BUILD))
            .exists(),
        "empty other-build tree should be removed"
    );

    // Other-build entries are also dropped when total size is below max_bytes.
    store.max_bytes = u64::MAX;
    store.put(OTHER_BUILD, &old_key, b"stale").unwrap();
    store.evict(BUILD).unwrap();
    assert!(store.get(OTHER_BUILD, &old_key).is_none());
    assert!(store.get(BUILD, &cur_key).is_some());
}

#[test]
fn eviction_cleans_legacy_v1_cache_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "step", b"legacy", &[]);
    let hex = key.to_hex();
    let (shard, rest) = hex.split_at(2);
    let v1_shard = store.dir.join(LEGACY_VERSION_DIR).join(shard);
    fs::create_dir_all(&v1_shard).unwrap();
    let mut raw = header(b"legacy value").to_vec();
    raw.extend_from_slice(b"legacy value");
    let v1_entry = v1_shard.join(rest);
    fs::write(&v1_entry, &raw).unwrap();
    let v1_stale = v1_shard.join(".tmp-stale");
    let v1_fresh = v1_shard.join(".tmp-fresh");
    fs::write(&v1_stale, b"crashed").unwrap();
    fs::write(&v1_fresh, b"in flight").unwrap();
    set_written(v1_stale.as_std_path(), SystemTime::now() - 2 * STALE_TEMP);

    assert_eq!(store.get(BUILD, &key), None, "v1 must never be read by v2");

    store.evict(BUILD).unwrap();

    assert!(!v1_entry.exists(), "legacy v1 entry should be evicted");
    assert!(!v1_stale.exists(), "stale v1 temp file should be evicted");
    assert!(v1_fresh.exists(), "in-flight v1 temp file must stay");

    fs::remove_file(&v1_fresh).unwrap();
    store.evict(BUILD).unwrap();
    assert!(
        !store.dir.join(LEGACY_VERSION_DIR).exists(),
        "empty legacy v1 tree should be removed"
    );
}

#[test]
fn eviction_preserves_inflight_temp_file_of_other_build() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let old_key = Key::derive(OTHER_BUILD, "step", b"old", &[]);
    store.put(OTHER_BUILD, &old_key, b"done").unwrap();
    let shard = store
        .entry_path(OTHER_BUILD, &old_key)
        .parent()
        .unwrap()
        .to_owned();
    let stale = shard.join(".tmp-stale");
    let fresh = shard.join(".tmp-fresh");
    fs::write(&stale, b"crashed").unwrap();
    fs::write(&fresh, b"in flight").unwrap();
    set_written(&stale, SystemTime::now() - 2 * STALE_TEMP);

    store.evict(BUILD).unwrap();

    assert!(store.get(OTHER_BUILD, &old_key).is_none());
    assert!(!stale.exists());
    assert!(fresh.exists());
}

#[test]
fn eviction_below_the_limit_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "s", b"", &[]);
    store.put(BUILD, &key, b"v").unwrap();
    store.evict(BUILD).unwrap();
    assert!(store.get(BUILD, &key).is_some());
    store_in(&tempfile::tempdir().unwrap(), 0)
        .evict(BUILD)
        .unwrap();
}

#[test]
fn eviction_removes_stale_temporary_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "s", b"", &[]);
    store.put(BUILD, &key, b"v").unwrap();
    let shard = store.entry_path(BUILD, &key).parent().unwrap().to_owned();
    let (stale, fresh) = (shard.join(".tmp-stale"), shard.join(".tmp-fresh"));
    fs::write(&stale, b"crashed").unwrap();
    fs::write(&fresh, b"in flight").unwrap();
    set_written(&stale, SystemTime::now() - 2 * STALE_TEMP);

    store.evict(BUILD).unwrap();

    assert!(!stale.exists());
    assert!(fresh.exists());
    assert!(store.get(BUILD, &key).is_some());
}

#[test]
fn round_up_block_matches_four_kib_granularity() {
    assert_eq!(round_up_block(0), 0);
    assert_eq!(round_up_block(1), 4096);
    assert_eq!(round_up_block(4096), 4096);
    assert_eq!(round_up_block(4097), 8192);
    assert_eq!(round_up_block(u64::MAX), u64::MAX);
}

/// 1..=255, so a value is told from any other writer's by its first byte.
fn pattern(writer: u8) -> Vec<u8> {
    vec![writer; 128 * 1024 + writer as usize * 1000]
}

fn is_whole(value: &[u8]) -> bool {
    value.first().is_some_and(|&w| value == pattern(w))
}

fn hammer(store: &Store, build: &str, key: &Key, writers: std::ops::Range<u8>, rounds: usize) {
    thread::scope(|s| {
        for writer in writers {
            s.spawn(move || {
                let value = pattern(writer);
                for _ in 0..rounds {
                    store.put(build, key, &value).unwrap();
                }
            });
        }
    });
}

/// The re-executed test binary of a writer process; a plain run of the suite skips it.
#[test]
fn concurrent_worker() {
    let Some(setup) = std::env::var_os(WORKER_ENV) else {
        return;
    };
    let setup = setup.into_string().unwrap();
    let (dir, first) = setup.rsplit_once('|').unwrap();
    let first: u8 = first.parse().unwrap();
    let store = Store {
        dir: Utf8Path::new(dir).to_owned(),
        max_bytes: u64::MAX,
    };
    hammer(
        &store,
        BUILD,
        &Key::derive(BUILD, "shared", b"", &[]),
        first..first + 3,
        30,
    );
}

#[test]
fn concurrent_processes_and_threads_leave_one_whole_entry() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, u64::MAX);
    let key = Key::derive(BUILD, "shared", b"", &[]);
    let done = AtomicBool::new(false);

    thread::scope(|s| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let mut seen = false;
                    while !done.load(Ordering::Acquire) {
                        match store.get(BUILD, &key) {
                            Some(value) => {
                                assert!(
                                    is_whole(&value),
                                    "a partial entry of {} bytes",
                                    value.len()
                                );
                                seen = true;
                            }
                            None => assert!(
                                !seen,
                                "a miss after a hit: the entry was not replaced atomically"
                            ),
                        }
                    }
                })
            })
            .collect();

        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..3u8)
            .map(|i| {
                Command::new(&exe)
                    .args(["--exact", "tests::concurrent_worker", "--nocapture"])
                    .env(WORKER_ENV, format!("{}|{}", store.dir, 10 + 10 * i))
                    .spawn()
                    .unwrap()
            })
            .collect();
        hammer(&store, BUILD, &key, 1..4, 30);
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        done.store(true, Ordering::Release);
        for reader in readers {
            reader.join().unwrap();
        }
    });

    assert!(is_whole(
        &store.get(BUILD, &key).expect("an entry after the writers")
    ));
    let shard = store.entry_path(BUILD, &key).parent().unwrap().to_owned();
    assert_eq!(
        fs::read_dir(shard).unwrap().count(),
        1,
        "a temporary file was left behind"
    );
}

#[test]
fn put_and_evict_race_without_error_or_partial_entry() {
    let dir = tempfile::tempdir().unwrap();
    let entry = round_up_block((HEADER + pattern(1).len()) as u64);
    let store = store_in(&dir, 3 * entry);
    let keys: Vec<Key> = (0..12u8)
        .map(|i| Key::derive(BUILD, "s", &[i], &[]))
        .collect();
    let other_keys: Vec<Key> = (0..12u8)
        .map(|i| Key::derive(OTHER_BUILD, "s", &[i], &[]))
        .collect();
    let done = AtomicBool::new(false);

    thread::scope(|s| {
        let others: Vec<_> = [
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    store.evict(BUILD).unwrap();
                }
            }),
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    for key in &keys {
                        if let Some(value) = store.get(BUILD, key) {
                            assert!(is_whole(&value));
                        }
                    }
                    for key in &other_keys {
                        if let Some(value) = store.get(OTHER_BUILD, key) {
                            assert!(is_whole(&value));
                        }
                    }
                }
            }),
        ]
        .into();
        thread::scope(|writers| {
            for t in 0..3 {
                let (store, keys, other_keys) = (&store, &keys, &other_keys);
                writers.spawn(move || {
                    for round in 0..20 {
                        let i = (round * 3 + t) % keys.len();
                        store.put(BUILD, &keys[i], &pattern(1 + i as u8)).unwrap();
                        store
                            .put(OTHER_BUILD, &other_keys[i], &pattern(1 + i as u8))
                            .unwrap();
                    }
                });
            }
        });
        done.store(true, Ordering::Release);
        for other in others {
            other.join().unwrap();
        }
    });

    store.evict(BUILD).unwrap();
    let total: u64 = entry_files(&store, BUILD)
        .iter()
        .map(|(_, size)| size)
        .sum();
    assert!(total <= store.max_bytes);
    assert!(entry_files(&store, OTHER_BUILD).is_empty());
}

#[test]
fn an_unset_or_empty_variable_is_no_override() {
    use crate::location::parse_override;
    assert_eq!(parse_override(None).unwrap(), None);
    assert_eq!(parse_override(Some("".into())).unwrap(), None);
    assert_eq!(
        parse_override(Some("/tmp/c".into())).unwrap().as_deref(),
        Some(Utf8Path::new("/tmp/c"))
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_old_tree_does_not_stop_the_current_eviction() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store = store_in(&dir, 256 * 1024);
    for i in 0..500u32 {
        let key = Key::derive(BUILD, "step", &i.to_le_bytes(), &[]);
        store.put(BUILD, &key, &[0xaa; 100]).unwrap();
    }
    let legacy = dir.path().join(LEGACY_VERSION_DIR);
    fs::create_dir_all(legacy.join("ab")).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o000)).unwrap();
    let privileged = fs::read_dir(&legacy).is_ok();

    let result = store.evict(BUILD);
    // A privileged sweep removes the empty tree, so there may be nothing left to restore.
    let _ = fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755));

    // A privileged user reads the tree anyway: then only the current eviction is checked.
    assert!(
        privileged || result.is_err(),
        "the sweep error is still reported"
    );
    let remaining = entry_files(&store, BUILD);
    let allocated: u64 = remaining.iter().map(|(_, size)| size).sum();
    assert!(
        allocated <= store.max_bytes,
        "allocated {allocated} > max_bytes {}",
        store.max_bytes
    );
}

#[cfg(unix)]
#[test]
fn a_linked_legacy_tree_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("ab").join("c".repeat(62));
    fs::create_dir_all(victim.parent().unwrap()).unwrap();
    fs::write(&victim, b"not a cache entry").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join(LEGACY_VERSION_DIR)).unwrap();

    store_in(&dir, u64::MAX).evict(BUILD).unwrap();

    assert!(victim.exists());
}
