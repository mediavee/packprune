use super::*;
use std::fs;
use std::io::Write;

use flate2::{Compression, write::DeflateEncoder};
use rayon::ThreadPoolBuilder;
use sha1::{Digest, Sha1};
use tempfile::tempdir;

struct Member<'a> {
    name: &'a [u8],
    bytes: Vec<u8>,
    size: u32,
    method: u16,
    flags: u16,
    crc: u32,
    extra: Vec<u8>,
    comment: Vec<u8>,
}

impl<'a> Member<'a> {
    fn stored(name: &'a [u8], bytes: &[u8]) -> Self {
        Self {
            name,
            bytes: bytes.to_vec(),
            size: bytes.len() as u32,
            method: 0,
            flags: 0,
            crc: crc32fast::hash(bytes),
            extra: Vec::new(),
            comment: Vec::new(),
        }
    }

    fn deflated(name: &'a [u8], bytes: &[u8]) -> Self {
        let mut member = Self::stored(name, bytes);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        member.bytes = encoder.finish().unwrap();
        member.method = 8;
        member
    }
}

fn u16s(out: &mut Vec<u8>, fields: &[u16]) {
    for field in fields {
        out.extend(field.to_le_bytes());
    }
}

fn u32s(out: &mut Vec<u8>, fields: &[u32]) {
    for field in fields {
        out.extend(field.to_le_bytes());
    }
}

fn fixture(members: &[Member<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets = Vec::new();
    for m in members {
        offsets.push(out.len() as u32);
        u32s(&mut out, &[0x04034b50]);
        u16s(&mut out, &[20, m.flags, m.method, 0, 0x0041]);
        u32s(&mut out, &[m.crc, m.bytes.len() as u32, m.size]);
        u16s(&mut out, &[m.name.len() as u16, 0]);
        out.extend(m.name);
        out.extend(&m.bytes);
    }
    let start = out.len() as u32;
    for (m, offset) in members.iter().zip(offsets) {
        u32s(&mut out, &[0x02014b50]);
        u16s(&mut out, &[20, 20, m.flags, m.method, 0, 0x0041]);
        u32s(&mut out, &[m.crc, m.bytes.len() as u32, m.size]);
        u16s(
            &mut out,
            &[
                m.name.len() as u16,
                m.extra.len() as u16,
                m.comment.len() as u16,
                0,
                0,
            ],
        );
        u32s(&mut out, &[0, offset]);
        out.extend(m.name);
        out.extend(&m.extra);
        out.extend(&m.comment);
    }
    let size = out.len() as u32 - start;
    u32s(&mut out, &[0x06054b50]);
    u16s(
        &mut out,
        &[0, 0, members.len() as u16, members.len() as u16],
    );
    u32s(&mut out, &[size, start]);
    u16s(&mut out, &[0]);
    out
}

fn read_fixture(bytes: &[u8], limits: &Limits) -> Result<BTreeMap<String, Vec<u8>>, ZipError> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("input.zip");
    fs::write(&path, bytes).unwrap();
    read(Utf8Path::from_path(&path).unwrap(), limits)
}

fn refused(bytes: &[u8], limits: &Limits, name: &str, reason: &str) {
    match read_fixture(bytes, limits) {
        Err(ZipError::Refused { entry, why }) => {
            assert_eq!(entry, name);
            assert!(why.contains(reason), "{why:?} does not contain {reason:?}");
        }
        other => panic!("expected named refusal, got {other:?}"),
    }
}

#[test]
fn reads_stored_deflated_utf8_and_directories() {
    let bytes = fixture(&[
        Member::stored(b"assets/", b""),
        Member::stored("assets/été.txt".as_bytes(), b"hello"),
        Member::deflated(b"pack.mcmeta", b"{\"pack\":{}}"),
    ]);
    let files = read_fixture(&bytes, &Limits::default()).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files["assets/été.txt"], b"hello");
    assert_eq!(files["pack.mcmeta"], b"{\"pack\":{}}");
}

#[test]
fn a_selected_read_keeps_only_what_it_selects_yet_checks_every_entry() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("input.zip");
    let path = Utf8Path::from_path(&path).unwrap();
    let assets = |name: &str| name.starts_with("assets/");
    let read = |members: Vec<Member<'_>>, limits: &Limits| {
        fs::write(path, fixture(&members)).unwrap();
        read_selected(path, limits, &assets)
    };
    let kept = || Member::deflated(b"assets/a.txt", b"kept");
    let class = || Member::deflated(b"classes/Liar.class", &[b'a'; 64]);

    let files = read(vec![kept(), class()], &Limits::default()).unwrap();
    assert_eq!(files.keys().collect::<Vec<_>>(), ["assets/a.txt"]);
    assert_eq!(files["assets/a.txt"], b"kept");

    let mut truncated = class();
    truncated.bytes.pop();
    let too_big = Limits {
        max_entry_bytes: 5,
        ..Limits::default()
    };
    for (members, limits, reason) in [
        (vec![kept(), truncated], Limits::default(), "deflate"),
        (vec![kept(), class()], too_big, "entry size"),
    ] {
        match read(members, &limits) {
            Err(ZipError::Refused { entry, why }) => {
                assert_eq!(entry, "classes/Liar.class");
                assert!(why.contains(reason), "{why:?} does not contain {reason:?}");
            }
            other => panic!("expected the unselected entry refused for {reason}, got {other:?}"),
        }
    }
}

#[test]
fn refuses_every_unsafe_path_and_duplicate_by_name() {
    for name in [
        "../escape",
        "a/../escape",
        "a/./b",
        "/absolute",
        "a\\b",
        "a\0b",
        "C:drive",
        "c:/drive",
        "",
        "a//b",
    ] {
        refused(
            &fixture(&[Member::stored(name.as_bytes(), b"")]),
            &Limits::default(),
            name,
            "path",
        );
    }
    refused(
        &fixture(&[Member::stored(b"bad\xff", b"")]),
        &Limits::default(),
        "bad�",
        "UTF-8",
    );
    refused(
        &fixture(&[
            Member::stored(b"same", b"one"),
            Member::stored(b"same", b"two"),
        ]),
        &Limits::default(),
        "same",
        "duplicate",
    );
}

#[test]
fn refuses_entry_count_including_directory_records() {
    let bytes = fixture(&[
        Member::stored(b"dir/", b""),
        Member::stored(b"second", b"x"),
    ]);
    refused(
        &bytes,
        &Limits {
            max_entries: 1,
            ..Limits::default()
        },
        "second",
        "entry count",
    );
}

#[test]
fn refuses_entry_and_total_sizes_by_name() {
    let bytes = fixture(&[
        Member::stored(b"first", b"123"),
        Member::stored(b"second", b"456"),
    ]);
    refused(
        &bytes,
        &Limits {
            max_entry_bytes: 2,
            ..Limits::default()
        },
        "first",
        "entry size",
    );
    refused(
        &bytes,
        &Limits {
            max_total_bytes: 5,
            ..Limits::default()
        },
        "second",
        "total size",
    );
}

#[test]
fn ratio_threshold_and_limit_are_inclusive() {
    let bytes = fixture(&[Member::deflated(b"bomb", &vec![b'a'; 4096])]);
    refused(
        &bytes,
        &Limits {
            max_ratio: 2,
            ratio_min_entry_bytes: 4095,
            ..Limits::default()
        },
        "bomb",
        "ratio",
    );
    assert!(
        read_fixture(
            &bytes,
            &Limits {
                max_ratio: 0,
                ratio_min_entry_bytes: 4096,
                ..Limits::default()
            }
        )
        .is_ok()
    );
    let stored = fixture(&[Member::stored(b"equal", b"123")]);
    assert!(
        read_fixture(
            &stored,
            &Limits {
                max_entries: 1,
                max_total_bytes: 3,
                max_entry_bytes: 3,
                max_ratio: 1,
                ratio_min_entry_bytes: 0
            }
        )
        .is_ok()
    );
    let mut empty_compressed = Member::stored(b"zero-compressed", b"");
    empty_compressed.size = 2;
    let files = read_fixture(
        &fixture(&[empty_compressed]),
        &Limits {
            ratio_min_entry_bytes: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(files["zero-compressed"], b"");
}

#[test]
fn reads_entries_whatever_their_declared_size_and_crc() {
    // PackSquash's obfuscation writes such sizes and XORs every CRC; ZipFile reads neither.
    let content = vec![b'a'; 8192];
    for deflate in [false, true] {
        for size in [0, 1, 4096 + 17, 8193, 0xFFFF_FF7F] {
            let mut m = if deflate {
                Member::deflated(b"liar", &content)
            } else {
                Member::stored(b"liar", &content)
            };
            m.size = size;
            m.crc ^= 0x5A5A_5A5A;
            let files = read_fixture(&fixture(&[m]), &Limits::default()).unwrap();
            assert_eq!(files["liar"], content, "deflate {deflate}, size {size}");
        }
    }
}

#[test]
fn limits_apply_to_inflated_bytes_whatever_the_declared_size() {
    let mut bomb = Member::deflated(b"bomb", &vec![0; 4 << 20]);
    bomb.size = 1;
    refused(
        &fixture(&[bomb]),
        &Limits {
            max_ratio: 10,
            ratio_min_entry_bytes: 1024,
            ..Limits::default()
        },
        "bomb",
        "ratio",
    );
    let mut large = Member::deflated(b"large", &xorshift_bytes(4096, 7));
    large.size = 1;
    refused(
        &fixture(&[large]),
        &Limits {
            max_entry_bytes: 4095,
            ..Limits::default()
        },
        "large",
        "entry size",
    );
    // Past 16 entries they inflate in parallel; the refusal still names the entry where the in-order total crosses.
    let names: Vec<_> = (0..40).map(|i| format!("e{i:02}")).collect();
    let members: Vec<_> = names
        .iter()
        .map(|name| {
            let mut m = Member::deflated(name.as_bytes(), &[b'x'; 10]);
            m.size = 0;
            m
        })
        .collect();
    let bytes = fixture(&members);
    for _ in 0..8 {
        refused(
            &bytes,
            &Limits {
                max_total_bytes: 105,
                ..Limits::default()
            },
            "e10",
            "total size",
        );
    }
}

#[test]
fn refuses_encryption_and_unknown_methods_by_name() {
    for flags in [1, 0x40] {
        let mut encrypted = Member::stored(b"secret", b"secret");
        encrypted.flags = flags;
        refused(
            &fixture(&[encrypted]),
            &Limits::default(),
            "secret",
            "encrypted",
        );
    }
    for method in [12, 99, 65535] {
        let mut unknown = Member::stored(b"unsupported", b"data");
        unknown.method = method;
        refused(
            &fixture(&[unknown]),
            &Limits::default(),
            "unsupported",
            "method",
        );
    }
}

#[test]
fn malformed_archives_return_refused() {
    for bytes in [b"".as_slice(), b"not a zip", b"PK\x05\x06"] {
        assert!(matches!(
            read_fixture(bytes, &Limits::default()),
            Err(ZipError::Refused { .. })
        ));
    }
}

fn entries() -> BTreeMap<String, (Arc<[u8]>, EntryClass)> {
    BTreeMap::from([
        (
            "a.json".into(),
            (Arc::from(b"{\"value\":123}".repeat(100)), EntryClass::Text),
        ),
        (
            "b.json".into(),
            (Arc::from(b"{\"value\":123}".repeat(100)), EntryClass::Text),
        ),
        ("empty".into(), (Arc::from([]), EntryClass::Other)),
        (
            "été.txt".into(),
            (Arc::from(b"hello".as_slice()), EntryClass::Text),
        ),
    ])
}

#[test]
fn writer_roundtrips_with_fixed_headers_and_sha1() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("out.zip");
    let input = entries();
    let written = write(
        &input,
        &out,
        &WriteOptions {
            effort: 1,
            comment: Some("comment".into()),
            ..WriteOptions::default()
        },
    )
    .unwrap();
    let bytes = fs::read(&out).unwrap();
    assert_eq!(written.bytes, bytes.len() as u64);
    assert_eq!(written.sha1, <[u8; 20]>::from(Sha1::digest(&bytes)));
    assert!(!out.with_extension("zip.partial").exists());
    let actual = read(&out, &Limits::default()).unwrap();
    for (path, (blob, _)) in &input {
        assert_eq!(&actual[path], blob.as_ref());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(archive.comment(), b"comment");
    archive.validate_header_consistency().unwrap();
    assert_eq!(
        archive.file_names_raw().collect::<Vec<_>>(),
        input.keys().map(|s| s.as_bytes()).collect::<Vec<_>>()
    );
    for i in 0..archive.len() {
        let f = archive.by_index(i).unwrap();
        let time = f.last_modified().unwrap();
        assert_eq!(
            (
                time.year(),
                time.month(),
                time.day(),
                time.hour(),
                time.minute(),
                time.second()
            ),
            (1980, 2, 1, 0, 0, 0)
        );
        assert_eq!(f.external_attributes(), 0);
        let central = f.central_header_start() as usize;
        assert_eq!(&bytes[central + 6..central + 8], &20_u16.to_le_bytes());
        assert_eq!(
            f.flags().as_u16(),
            if f.name_raw().is_ascii() { 0 } else { 0x800 }
        );
        assert!(f.extra_data().is_none_or(|b| b.is_empty()));
    }
}

#[test]
fn lean_reuses_only_identical_payloads() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("lean.zip");
    let input = entries();
    write(
        &input,
        &out,
        &WriteOptions {
            mode: ZipMode::Lean,
            effort: 1,
            ..WriteOptions::default()
        },
    )
    .unwrap();
    let files = read(&out, &Limits::default()).unwrap();
    for (path, (blob, _)) in &input {
        assert_eq!(&files[path], blob.as_ref());
    }
    let archive = zip::ZipArchive::new(std::io::Cursor::new(fs::read(&out).unwrap())).unwrap();
    assert_eq!(
        archive.by_index_data(0).unwrap().header_start(),
        archive.by_index_data(1).unwrap().header_start()
    );
    assert_ne!(
        archive.by_index_data(0).unwrap().header_start(),
        archive.by_index_data(2).unwrap().header_start()
    );
}

#[test]
fn two_writes_with_one_and_eight_threads_are_byte_identical() {
    let dir = tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    for mode in [ZipMode::Conformant, ZipMode::Lean] {
        for effort in [0, 1, 255] {
            let mut previous = None;
            for threads in [1, 1, 8, 8] {
                let pool = ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                let out = root.join("deterministic.zip");
                let result = pool
                    .install(|| {
                        write(
                            &entries(),
                            &out,
                            &WriteOptions {
                                mode,
                                effort,
                                ..WriteOptions::default()
                            },
                        )
                    })
                    .unwrap();
                let bytes = fs::read(out).unwrap();
                if let Some((sha1, prior)) = &previous {
                    assert_eq!(&result.sha1, sha1);
                    assert_eq!(&bytes, prior);
                }
                previous = Some((result.sha1, bytes));
            }
        }
    }
}

#[test]
fn writer_refuses_invalid_options_without_replacing_destination() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("out.zip");
    fs::write(&out, b"previous").unwrap();
    let options = WriteOptions {
        comment: Some("x".repeat(65536)),
        ..WriteOptions::default()
    };
    assert!(matches!(
        write(&entries(), &out, &options),
        Err(ZipError::Refused { .. })
    ));
    assert_eq!(fs::read(&out).unwrap(), b"previous");
    let invalid = BTreeMap::from([(
        "../bad".into(),
        (Arc::from(b"data".as_slice()), EntryClass::Other),
    )]);
    assert!(matches!(
        write(&invalid, &out, &WriteOptions::default()),
        Err(ZipError::Refused { .. })
    ));
    assert_eq!(fs::read(&out).unwrap(), b"previous");
}

#[test]
fn stored_and_compressed_file_policies_are_honoured() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("policy.zip");
    let data: Arc<[u8]> = Arc::from(b"hello hello hello hello\n".repeat(100));
    let entries = BTreeMap::from([
        ("text.json".into(), (Arc::clone(&data), EntryClass::Text)),
        (
            "image.png".into(),
            (Arc::clone(&data), EntryClass::Compressed),
        ),
        ("audio.ogg".into(), (data, EntryClass::Compressed)),
    ]);
    for (effort, recompress, methods) in [
        (0, true, [0, 0, 0]),
        (20, false, [0, 0, 8]),
        (255, false, [0, 0, 8]),
        (20, true, [8, 8, 8]),
    ] {
        write(
            &entries,
            &out,
            &WriteOptions {
                effort,
                recompress_compressed: recompress,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let archive = zip::ZipArchive::new(std::io::Cursor::new(fs::read(&out).unwrap())).unwrap();
        for (i, expected) in methods.iter().enumerate() {
            let entry = archive.by_index_data(i).unwrap();
            assert_eq!(
                match entry.compression() {
                    zip::CompressionMethod::Stored => 0,
                    zip::CompressionMethod::Deflated => 8,
                    _ => panic!("unexpected method"),
                },
                *expected
            );
        }
    }
}

#[test]
fn zip64_entry_count_roundtrips_without_entry_extra_fields() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("many.zip");
    let entries = (0..65536)
        .map(|i| (format!("{i:05}"), (Arc::from([]), EntryClass::Other)))
        .collect();
    write(
        &entries,
        &out,
        &WriteOptions {
            effort: 0,
            ..WriteOptions::default()
        },
    )
    .unwrap();
    assert_eq!(read(&out, &Limits::default()).unwrap().len(), 65536);
}

#[test]
fn stale_partial_is_replaced_and_removed_on_publication_failure() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("out.zip");
    let partial = out.with_extension("zip.partial");
    fs::write(&partial, b"interrupted write").unwrap();
    write(&entries(), &out, &WriteOptions::default()).unwrap();
    assert!(!partial.exists());
    assert_eq!(read(&out, &Limits::default()).unwrap().len(), 4);
    fs::remove_file(&out).unwrap();
    fs::create_dir(&out).unwrap();
    assert!(matches!(
        write(&entries(), &out, &WriteOptions::default()),
        Err(ZipError::Io(_))
    ));
    assert!(out.is_dir());
    assert!(!partial.exists());
}

#[test]
fn takes_the_central_name_and_ignores_unicode_path_extra_fields_as_java_does() {
    let mut member = Member::stored(b"safe", b"bytes");
    let mut value = vec![1];
    value.extend(crc32fast::hash(b"safe").to_le_bytes());
    value.extend(b"../unsafe");
    u16s(&mut member.extra, &[0x7075, value.len() as u16]);
    member.extra.extend(value);
    let files = read_fixture(&fixture(&[member]), &Limits::default()).unwrap();
    assert_eq!(files.keys().collect::<Vec<_>>(), ["safe"]);
}

/// The end record's offset in a fixture, which has no archive comment.
fn end_of(bytes: &[u8]) -> usize {
    bytes.len() - 22
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn two_files() -> Vec<u8> {
    fixture(&[
        Member::stored(b"first", b"1"),
        Member::deflated(b"second", b"two two two"),
    ])
}

fn assert_two_files(bytes: &[u8]) {
    let files = read_fixture(bytes, &Limits::default()).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files["first"], b"1");
    assert_eq!(files["second"], b"two two two");
}

#[test]
fn reads_end_records_whatever_their_disk_numbers_and_entry_counts() {
    // ZipFile reads only the end record's size, offset and comment length, and bounds the count by the size.
    for (at, value) in [(4, 0xFFFF), (6, 0xFFFF), (4, 1), (6, 7)] {
        let mut bytes = two_files();
        let end = end_of(&bytes);
        put16(&mut bytes, end + at, value);
        assert_two_files(&bytes);
    }
    for count in [0, 1] {
        let mut bytes = two_files();
        let end = end_of(&bytes);
        put16(&mut bytes, end + 8, count);
        put16(&mut bytes, end + 10, count);
        assert_two_files(&bytes);
    }
    // A count above the records is accepted up to the directory size over 46 bytes.
    let name = "n".repeat(100);
    let mut more = fixture(&[Member::stored(name.as_bytes(), b"x")]);
    let end = end_of(&more);
    put16(&mut more, end + 8, 3);
    put16(&mut more, end + 10, 3);
    assert_eq!(
        read_fixture(&more, &Limits::default()).unwrap()[&name],
        b"x"
    );
}

#[test]
fn reads_a_prefix_before_the_first_local_header_and_bytes_after_the_end_record() {
    let mut prefixed = b"PK\x05\x06".to_vec();
    prefixed.extend(two_files());
    assert_two_files(&prefixed);

    // A comment length short of the file's end is accepted once the record points at real headers.
    let mut trailing = two_files();
    trailing.extend(b"trailing bytes");
    assert_two_files(&trailing);
    let mut short_comment = two_files();
    let end = end_of(&short_comment);
    put16(&mut short_comment, end + 20, 3);
    short_comment.extend(b"comment and more");
    assert_two_files(&short_comment);
}

#[test]
fn refuses_end_records_java_refuses() {
    let refused_archive = |bytes: &[u8], reason: &str| match read_fixture(bytes, &Limits::default())
    {
        Err(ZipError::Refused { why, .. }) => {
            assert!(why.contains(reason), "{why:?} does not contain {reason:?}");
        }
        other => panic!("expected a refusal for {reason}, got {other:?}"),
    };
    let mut long_comment = two_files();
    let end = end_of(&long_comment);
    put16(&mut long_comment, end + 20, 64);
    long_comment.extend(b"short");
    refused_archive(&long_comment, "comment");

    let base = two_files();
    let end = end_of(&base);
    let size = u32::from_le_bytes(base[end + 12..end + 16].try_into().unwrap());
    let offset = u32::from_le_bytes(base[end + 16..end + 20].try_into().unwrap());
    for (at, value, reason) in [(12, end as u32 + 1, "size"), (16, offset + 1, "offset")] {
        let mut bytes = base.clone();
        put32(&mut bytes, end + at, value);
        refused_archive(&bytes, reason);
    }
    let mut count = base.clone();
    put16(&mut count, end + 10, (size / 46 + 1) as u16);
    refused_archive(&count, "count");
    // The central directory must end exactly where its size says.
    let mut padded = base[..end].to_vec();
    padded.extend([0; 4]);
    padded.extend(&base[end..]);
    put32(&mut padded, end + 4 + 12, size + 4);
    refused_archive(&padded, "truncated central directory");
    let mut signature = base;
    signature[offset as usize] = b'X';
    refused_archive(&signature, "signature");
}

#[test]
fn reads_entries_whatever_their_local_header_holds() {
    // Only the local header's signature, name length and extra length are read.
    let mut bytes = two_files();
    for local in [0, 30 + 5 + 1] {
        put16(&mut bytes, local + 4, 0);
        put16(&mut bytes, local + 6, 1);
        put16(&mut bytes, local + 8, 99);
        put32(&mut bytes, local + 14, 0xDEAD_BEEF);
        put32(&mut bytes, local + 18, 0);
        put32(&mut bytes, local + 22, 0xFFFF_FF7F);
        bytes[local + 30] = b'X';
    }
    assert_two_files(&bytes);
    let mut signature = two_files();
    signature[0] = b'X';
    refused(&signature, &Limits::default(), "first", "local file header");
}

#[test]
fn checks_central_disk_numbers_and_zip64_fields_as_java_does() {
    let central = |bytes: &[u8]| {
        let end = end_of(bytes);
        u32::from_le_bytes(bytes[end + 16..end + 20].try_into().unwrap()) as usize
    };
    let mut disk = two_files();
    let at = central(&disk);
    put16(&mut disk, at + 34, 0xFFFE);
    assert_two_files(&disk);
    put16(&mut disk, at + 34, 0xFFFF);
    refused(&disk, &Limits::default(), "first", "ZIP64");

    let zip64 = |extra: &[u8]| {
        let mut m = Member::stored(b"big", b"zip64 sizes");
        m.size = u32::MAX;
        m.extra = extra.to_vec();
        fixture(&[m])
    };
    let mut extra = Vec::new();
    u16s(&mut extra, &[1, 8]);
    extra.extend(11_u64.to_le_bytes());
    let files = read_fixture(&zip64(&extra), &Limits::default()).unwrap();
    assert_eq!(files["big"], b"zip64 sizes");
    let mut wrong = Vec::new();
    u16s(&mut wrong, &[1, 16]);
    wrong.extend([0; 16]);
    refused(&zip64(&wrong), &Limits::default(), "big", "ZIP64");
    refused(&zip64(&[]), &Limits::default(), "big", "ZIP64");
    let mut overrun = Vec::new();
    u16s(&mut overrun, &[0x5455, 9]);
    refused(&zip64(&overrun), &Limits::default(), "big", "extra field");
}

#[test]
fn refuses_broken_deflate_streams_and_comments_java_cannot_read() {
    let mut truncated = Member::deflated(b"cut", &xorshift_bytes(4096, 3));
    truncated.bytes.truncate(truncated.bytes.len() / 2);
    refused(&fixture(&[truncated]), &Limits::default(), "cut", "deflate");
    let mut corrupt = Member::deflated(b"corrupt", b"hello");
    corrupt.bytes = vec![0xFF; 8];
    refused(
        &fixture(&[corrupt]),
        &Limits::default(),
        "corrupt",
        "deflate",
    );
    // Bytes after the stream's last block are never read.
    let mut padded = Member::deflated(b"padded", b"hello");
    padded.bytes.extend(b"padding");
    let files = read_fixture(&fixture(&[padded]), &Limits::default()).unwrap();
    assert_eq!(files["padded"], b"hello");
    let mut comment = Member::stored(b"commented", b"x");
    comment.comment = b"bad\xff".to_vec();
    refused(
        &fixture(&[comment]),
        &Limits::default(),
        "commented",
        "comment",
    );
}

#[test]
fn refuses_directory_entries_with_content() {
    // ZipFile.getEntry("a.png") falls back to "a.png/", which the client's listing skips: no pack file can say that.
    refused(
        &fixture(&[Member::stored(b"a.png/", b"png")]),
        &Limits::default(),
        "a.png/",
        "directory entry has content",
    );
    let empty_deflate = fixture(&[Member::deflated(b"dir/", b"")]);
    assert!(
        read_fixture(&empty_deflate, &Limits::default())
            .unwrap()
            .is_empty()
    );
}

fn testdata(name: &str) -> Vec<u8> {
    fs::read(
        Utf8Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name),
    )
    .unwrap()
}

#[test]
fn reads_packsquash_obfuscated_zips_as_java_does() {
    // PackSquash 0.4.1 on one pack: zip_spec_conformance_level 'high', then 'disregard' (disk 0xFFFF, entry counts
    // off, XORed CRCs, false sizes, scrambled local headers), then 'disregard' with size_increasing_zip_obfuscation.
    let high = read_fixture(&testdata("packsquash-high.zip"), &Limits::default()).unwrap();
    assert_eq!(high.len(), 19);
    let disregard =
        read_fixture(&testdata("packsquash-disregard.zip"), &Limits::default()).unwrap();
    assert_eq!(disregard, high);
    refused(
        &testdata("packsquash-disregard-concealed.zip"),
        &Limits::default(),
        "pack.mcmeta/",
        "directory entry has content",
    );
}

#[test]
fn default_options_deflate_every_eligible_entry() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("default.zip");
    let entries = BTreeMap::from([(
        "image.png".into(),
        (
            Arc::from(b"hello hello hello".repeat(100)),
            EntryClass::Compressed,
        ),
    )]);
    write(&entries, &out, &WriteOptions::default()).unwrap();
    let archive = zip::ZipArchive::new(std::io::Cursor::new(fs::read(&out).unwrap())).unwrap();
    assert_eq!(
        archive.by_index_data(0).unwrap().compression(),
        zip::CompressionMethod::Deflated
    );
}

#[test]
fn reader_does_not_double_declared_entry_allocation() {
    let files = read_fixture(
        &fixture(&[Member::deflated(b"one-mib", &vec![b'a'; 1 << 20])]),
        &Limits::default(),
    )
    .unwrap();
    let bytes = &files["one-mib"];
    assert_eq!(bytes.len(), 1 << 20);
    assert_eq!(bytes.capacity(), bytes.len());
}

#[cfg(unix)]
#[test]
fn stale_partial_symlink_does_not_touch_its_target() {
    let dir = tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    let out = root.join("out.zip");
    let target = root.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, out.with_extension("zip.partial")).unwrap();
    write(&entries(), &out, &WriteOptions::default()).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert_eq!(read(&out, &Limits::default()).unwrap().len(), 4);
}

#[test]
fn compression_policy_uses_explicit_class_for_any_name() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path())
        .unwrap()
        .join("classified.zip");
    let bytes: Arc<[u8]> = Arc::from(b"hello hello hello".repeat(100));
    let entries = BTreeMap::from([
        ("X.PNG".into(), (Arc::clone(&bytes), EntryClass::Compressed)),
        (
            "no-extension".into(),
            (Arc::clone(&bytes), EntryClass::Compressed),
        ),
        ("text.PNG".into(), (bytes, EntryClass::Text)),
    ]);
    write(
        &entries,
        &out,
        &WriteOptions {
            recompress_compressed: false,
            ..WriteOptions::default()
        },
    )
    .unwrap();
    let archive = zip::ZipArchive::new(std::io::Cursor::new(fs::read(&out).unwrap())).unwrap();
    for (index, method) in [
        zip::CompressionMethod::Stored,
        zip::CompressionMethod::Stored,
        zip::CompressionMethod::Deflated,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(archive.by_index_data(index).unwrap().compression(), method);
    }
}

#[test]
fn cached_encodings_match_parallel_write_for_every_class() {
    let dir = tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    let bytes: Arc<[u8]> = Arc::from(b"{\"value\":123}".repeat(100));
    let input: BTreeMap<String, (Arc<[u8]>, EntryClass)> = BTreeMap::from([
        (
            "compressed".into(),
            (Arc::clone(&bytes), EntryClass::Compressed),
        ),
        ("other".into(), (Arc::clone(&bytes), EntryClass::Other)),
        ("text".into(), (bytes, EntryClass::Text)),
    ]);
    for mode in [ZipMode::Conformant, ZipMode::Lean] {
        for effort in [0, 20, 255] {
            let compression = CompressOptions {
                effort,
                recompress_compressed: false,
            };
            let encoded: BTreeMap<_, _> = input
                .iter()
                .map(|(name, (bytes, class))| (name.clone(), encode(bytes, *class, &compression)))
                .collect();
            let cached = encoded.clone();
            let layout = LayoutOptions {
                mode,
                comment: Some("cache".into()),
            };
            let cached_out = root.join("cached.zip");
            let expected = assemble(&cached, &cached_out, &layout).unwrap();
            let expected_bytes = fs::read(&cached_out).unwrap();
            for threads in [1, 8] {
                let pool = ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                let out = root.join("fresh.zip");
                let actual = pool
                    .install(|| {
                        write(
                            &input,
                            &out,
                            &WriteOptions {
                                mode,
                                effort,
                                recompress_compressed: false,
                                comment: layout.comment.clone(),
                            },
                        )
                    })
                    .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(fs::read(&out).unwrap(), expected_bytes);
            }
            let actual = read(&cached_out, &Limits::default()).unwrap();
            for (name, (bytes, _)) in &input {
                assert_eq!(&actual[name], bytes.as_ref());
            }
        }
    }
}

#[test]
fn assembler_refuses_invalid_cached_metadata_before_publication() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("out.zip");
    fs::write(&out, b"previous").unwrap();
    let stored = encode(
        b"hello",
        EntryClass::Other,
        &CompressOptions {
            effort: 0,
            ..CompressOptions::default()
        },
    );
    for (bad, reason) in [
        (
            Encoded {
                method: 99,
                ..stored.clone()
            },
            "method",
        ),
        (
            Encoded {
                size: 6,
                ..stored.clone()
            },
            "length",
        ),
        (
            Encoded {
                method: 8,
                payload: Arc::from([]),
                ..stored.clone()
            },
            "length",
        ),
        (
            Encoded {
                size: u64::from(u32::MAX),
                ..stored
            },
            "ZIP64",
        ),
    ] {
        match assemble(
            &BTreeMap::from([("cached".into(), bad)]),
            &out,
            &LayoutOptions::default(),
        ) {
            Err(ZipError::Refused { entry, why }) => {
                assert_eq!(entry, "cached");
                assert!(why.contains(reason), "{why}");
            }
            other => panic!("expected named refusal, got {other:?}"),
        }
        assert_eq!(fs::read(&out).unwrap(), b"previous");
        assert!(!out.with_extension("zip.partial").exists());
    }
}

#[test]
fn partial_io_errors_name_the_path() {
    let dir = tempdir().unwrap();
    let out = Utf8Path::from_path(dir.path()).unwrap().join("out.zip");
    let partial = out.with_extension("zip.partial");
    fs::create_dir(&partial).unwrap();
    let error = write(&entries(), &out, &WriteOptions::default()).unwrap_err();
    assert!(matches!(error, ZipError::Io(_)));
    assert!(error.to_string().contains(partial.as_str()), "{error}");
    assert!(partial.is_dir());
}

#[test]
fn encoder_tries_zopfli_on_compressible_entries_at_maximum_effort() {
    let bytes = b"{\"value\":123}".repeat(100);
    let fast_options = CompressOptions::default();
    let max_options = CompressOptions {
        effort: 255,
        ..fast_options
    };
    let fast = encode(&bytes, EntryClass::Text, &fast_options);
    let max = encode(&bytes, EntryClass::Text, &max_options);
    assert!(
        max.payload.len() < fast.payload.len(),
        "Zopfli fixture must beat libdeflate"
    );
    assert_eq!(max.method, 8);
    assert_eq!(max.size, bytes.len() as u64);
    assert_eq!(max.crc, crc32fast::hash(&bytes));
    for class in [EntryClass::Other, EntryClass::Compressed] {
        assert_eq!(encode(&bytes, class, &max_options), max);
    }
    // Barely compressible data, as PNG is, keeps libdeflate's output.
    let mut seed = 7u32;
    let mut noisy: Vec<u8> = (0..8192)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    // Zopfli saves 23 bytes here, but libdeflate only 0.18 % of the entry.
    noisy.extend(b"{\"value\":123}".repeat(6));
    assert_eq!(
        encode(&noisy, EntryClass::Compressed, &max_options),
        encode(&noisy, EntryClass::Compressed, &fast_options)
    );
}

#[test]
fn conformant_bytes_are_unchanged_by_the_modes() {
    let dir = tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    // Golden SHA-1s: the conformant layout stays byte for byte.
    for (effort, bytes, sha1) in [
        (0, 2984, "aa735a5017842a0022cd184893a6abd6aaec9935"),
        (20, 436, "c2bd161fbe4eefd57001dfa61866dc5c2d28556b"),
    ] {
        let out = root.join("conformant.zip");
        let written = write(
            &entries(),
            &out,
            &WriteOptions {
                effort,
                comment: Some("c".into()),
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let hex: String = written.sha1.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!((written.bytes, hex.as_str()), (bytes, sha1));
    }
}

#[test]
fn lean_shares_data_and_empties_local_names_with_an_exact_directory() {
    let dir = tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    let input = entries();
    let mut sizes = Vec::new();
    for mode in [ZipMode::Conformant, ZipMode::Lean] {
        let out = root.join(format!("{mode:?}.zip"));
        let options = WriteOptions {
            mode,
            effort: 0,
            ..WriteOptions::default()
        };
        sizes.push(write(&input, &out, &options).unwrap().bytes);
        let actual = read(&out, &Limits::default()).unwrap();
        assert_eq!(actual.len(), input.len());
        for (path, (blob, _)) in &input {
            assert_eq!(&actual[path], blob.as_ref());
        }
        if mode != ZipMode::Lean {
            continue;
        }
        let bytes = fs::read(&out).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
        assert_eq!(
            archive.file_names_raw().collect::<Vec<_>>(),
            input.keys().map(|s| s.as_bytes()).collect::<Vec<_>>()
        );
        let starts: Vec<_> = (0..archive.len())
            .map(|i| archive.by_index_data(i).unwrap().header_start())
            .collect();
        // a.json and b.json are identical: one local record; empty and été.txt have their own.
        assert_eq!(starts[0], starts[1]);
        assert_ne!(starts[1], starts[2]);
        assert_ne!(starts[2], starts[3]);
        for (i, (name, (blob, _))) in input.iter().enumerate() {
            let entry = archive.by_index(i).unwrap();
            assert_eq!(entry.crc32(), crc32fast::hash(blob));
            assert_eq!(entry.size(), blob.len() as u64);
            assert_eq!(
                entry.flags().as_u16(),
                if name.is_ascii() { 0 } else { 0x800 }
            );
            let local = starts[i] as usize;
            assert_eq!(&bytes[local..local + 4], b"PK\x03\x04");
            assert_eq!(&bytes[local + 6..local + 8], &0_u16.to_le_bytes());
            assert_eq!(
                &bytes[local + 14..local + 18],
                &crc32fast::hash(blob).to_le_bytes()
            );
            assert_eq!(&bytes[local + 26..local + 30], &[0; 4]);
        }
    }
    // Lean drops b.json's local record (30 B header, 6 B name, 1300 B stored data) and the three names left
    // (a.json 6 B, empty 5 B, été.txt 9 B).
    assert_eq!(sizes[0] - sizes[1], 30 + 6 + 1300 + 6 + 5 + 9);
}

fn xorshift_bytes(len: usize, mut seed: u32) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

fn minecraft_model_json(elements: usize) -> Vec<u8> {
    let mut out = String::from(
        r##"{"parent":"minecraft:block/block","textures":{"0":"demo:block/body","1":"demo:block/trim","particle":"#0"},"elements":["##,
    );
    for i in 0..elements {
        if i > 0 {
            out.push(',');
        }
        let x0 = (i * 3) % 14;
        let y0 = (i * 5) % 14;
        let z0 = (i * 7) % 14;
        let tex = if i % 3 == 0 { "#0" } else { "#1" };
        out.push_str(&format!(
            r#"{{"from":[{x0},{y0},{z0}],"to":[{},{},{}],"faces":{{"north":{{"uv":[0,0,16,16],"texture":"{tex}"}},"south":{{"uv":[0,0,16,16],"texture":"{tex}"}},"east":{{"uv":[0,0,8,8],"texture":"{tex}"}},"west":{{"uv":[0,0,8,8],"texture":"{tex}"}},"up":{{"uv":[0,0,16,16],"texture":"{tex}"}},"down":{{"uv":[0,0,16,16],"texture":"{tex}"}}}}}}"#,
            x0 + 2,
            y0 + 2,
            z0 + 2
        ));
    }
    out.push_str("]}");
    out.into_bytes()
}

fn png_like_scanlines(width: usize, height: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(height * (1 + width * 4));
    for y in 0..height {
        // Sub-filtered RGBA scanline of a tiled pixel-art sprite: mostly small residuals with edges.
        out.push(1);
        for x in 0..width {
            let tile_x = x % 16;
            let tile_y = y % 16;
            let edge = tile_x == 0 || tile_y == 0;
            let dr = if edge { ((x / 16) & 7) as u8 } else { 0 };
            let dg = if tile_x == 8 { 2 } else { 0 };
            let db = if tile_y == 8 { 254 } else { 1 };
            let da = if tile_x == 15 && tile_y == 15 { 128 } else { 0 };
            out.extend_from_slice(&[dr, dg, db, da]);
        }
    }
    out
}

#[test]
fn zopfli_round_trips_and_is_deterministic_across_diverse_inputs() {
    use std::io::Read;

    let mut rle_mixed = Vec::new();
    rle_mixed.extend(std::iter::repeat_n(0xAAu8, 2048));
    rle_mixed.extend_from_slice(b"boundary-marker-1234567890");
    rle_mixed.extend(std::iter::repeat_n(0x00u8, 4096));
    rle_mixed.extend_from_slice(b"tail");

    // 1 MiB structured payload exercises master-block splitting (`ZOPFLI_MASTER_BLOCK_SIZE = 1_000_000`).
    let mut one_mib = Vec::with_capacity(1024 * 1024);
    let chunk = minecraft_model_json(16);
    while one_mib.len() < 1024 * 1024 {
        let take = (1024 * 1024 - one_mib.len()).min(chunk.len());
        one_mib.extend_from_slice(&chunk[..take]);
    }

    // Window-boundary copy: repeated 128 B motif spaced across the 32 KiB DEFLATE window edge.
    let motif = xorshift_bytes(128, 0xDEAD_BEEF);
    let mut window_edge = Vec::with_capacity(34 * 1024);
    window_edge.extend_from_slice(&motif);
    window_edge.extend_from_slice(&xorshift_bytes(32 * 1024 - 128, 0x1357_2468));
    window_edge.extend_from_slice(&motif);
    window_edge.extend_from_slice(&xorshift_bytes(1024, 0x2468_1357));

    // Skewed geometric alphabet forcing 15-bit length-limited package-merge fallback.
    let mut skewed = Vec::new();
    for sym in 0u8..24 {
        let count = 1usize << (23 - sym).min(14);
        skewed.extend(std::iter::repeat_n(sym, count));
    }

    let cases: [(&str, Vec<u8>); 12] = [
        ("empty", Vec::new()),
        ("1B", vec![b'x']),
        (
            "64B",
            b"{\"parent\":\"minecraft:block/cube_all\",\"textures\":{\"all\":\"a\"}}".to_vec(),
        ),
        ("1KB", minecraft_model_json(4)),
        ("64KB", png_like_scanlines(128, 128)),
        ("1MB", one_mib),
        ("random-16KB", xorshift_bytes(16 * 1024, 0xCAFE_BABE)),
        ("rle-64KB", vec![0x55u8; 64 * 1024]),
        ("rle-mixed", rle_mixed),
        ("mc-json-200", minecraft_model_json(200)),
        ("window-edge-34KB", window_edge),
        ("skewed-huffman", skewed),
    ];

    for (label, input) in &cases {
        let c1 = compression::zopfli(input).expect("below 16 MiB budget");
        let c2 = compression::zopfli(input).expect("below 16 MiB budget");
        assert_eq!(
            c1, c2,
            "{label}: Zopfli output must be deterministic across reused scratch"
        );

        let mut inflated = Vec::new();
        flate2::read::DeflateDecoder::new(c1.as_slice())
            .read_to_end(&mut inflated)
            .expect("valid raw deflate stream");
        assert_eq!(&inflated, input, "{label}: deflate round-trip mismatch");
    }

    // Verify zlib and gzip wrappers round-trip and stay deterministic on PNG-like scanlines.
    let sample = png_like_scanlines(64, 64);
    let opts = zopfli::Options {
        iteration_count: std::num::NonZeroU64::new(5).expect("non-zero"),
        ..zopfli::Options::default()
    };
    let mut zlib1 = Vec::new();
    let mut zlib2 = Vec::new();
    zopfli::compress(opts, zopfli::Format::Zlib, sample.as_slice(), &mut zlib1).expect("zlib1");
    zopfli::compress(opts, zopfli::Format::Zlib, sample.as_slice(), &mut zlib2).expect("zlib2");
    assert_eq!(zlib1, zlib2, "zlib output must be deterministic");
    let mut inflated = Vec::new();
    flate2::read::ZlibDecoder::new(zlib1.as_slice())
        .read_to_end(&mut inflated)
        .expect("valid zlib");
    assert_eq!(inflated, sample);

    let mut gzip1 = Vec::new();
    zopfli::compress(opts, zopfli::Format::Gzip, sample.as_slice(), &mut gzip1).expect("gzip1");
    inflated.clear();
    flate2::read::GzDecoder::new(gzip1.as_slice())
        .read_to_end(&mut inflated)
        .expect("valid gzip");
    assert_eq!(inflated, sample);
}

#[test]
fn zopfli_beats_libdeflate_and_round_trips_compressible_payloads() {
    use std::io::Read;

    let json = minecraft_model_json(250);
    let png_rows = png_like_scanlines(128, 128);
    let text = b"minecraft:assets/minecraft/models/block/oak_planks.json\n"
        .iter()
        .copied()
        .cycle()
        .take(32 * 1024)
        .enumerate()
        .map(|(i, b)| {
            if i % 97 == 0 {
                b.wrapping_add((i / 97) as u8)
            } else {
                b
            }
        })
        .collect::<Vec<u8>>();

    for (label, input) in [
        ("mc-json", json.as_slice()),
        ("png-scanlines", png_rows.as_slice()),
        ("text", text.as_slice()),
    ] {
        let fast = compression::libdeflate(input);
        let slow1 = compression::zopfli(input).expect("below budget");
        let slow2 = compression::zopfli(input).expect("below budget");
        assert_eq!(slow1, slow2, "{label}: Zopfli output must be deterministic");
        assert!(
            slow1.len() < fast.len(),
            "{label}: expected Zopfli ({}) to beat libdeflate ({})",
            slow1.len(),
            fast.len()
        );
        let mut inflated = Vec::new();
        flate2::read::DeflateDecoder::new(slow1.as_slice())
            .read_to_end(&mut inflated)
            .expect("valid raw deflate stream");
        assert_eq!(inflated, input, "{label}: round-trip mismatch");
    }
}

/// One local record of `len` deflated zeros that `entries` central records all point at, each declaring `declared`.
fn overlapping(entries: usize, len: usize, declared: u32) -> Vec<u8> {
    let member = Member::deflated(b"b", &vec![0; len]);
    let mut out = Vec::new();
    u32s(&mut out, &[0x04034b50]);
    u16s(&mut out, &[20, 0, 8, 0, 0x0041]);
    u32s(
        &mut out,
        &[member.crc, member.bytes.len() as u32, len as u32],
    );
    u16s(&mut out, &[1, 0]);
    out.extend(b"b");
    out.extend(&member.bytes);
    let start = out.len() as u32;
    for i in 0..entries {
        let name = format!("e{i:04}");
        u32s(&mut out, &[0x02014b50]);
        u16s(&mut out, &[20, 20, 0, 8, 0, 0x0041]);
        u32s(&mut out, &[member.crc, member.bytes.len() as u32, declared]);
        u16s(&mut out, &[name.len() as u16, 0, 0, 0, 0]);
        u32s(&mut out, &[0, 0]);
        out.extend(name.as_bytes());
    }
    let size = out.len() as u32 - start;
    u32s(&mut out, &[0x06054b50]);
    u16s(&mut out, &[0, 0, entries as u16, entries as u16]);
    u32s(&mut out, &[size, start]);
    u16s(&mut out, &[0]);
    out
}

#[test]
fn overlapping_entries_stop_inflating_at_the_total_limit() {
    const MIB: u64 = 1 << 20;
    let limits = Limits {
        max_total_bytes: 4 * MIB,
        max_entry_bytes: 8 * MIB,
        max_ratio: u32::MAX,
        ..Limits::default()
    };
    let dir = tempdir().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap().join("bomb.zip");
    // Each thread may finish the 64 KiB step it is in; the in-order pass then stops at the total again.
    let bound =
        2 * limits.max_total_bytes + 2 * (rayon::current_num_threads() as u64 + 1) * (64 << 10);
    for declared in [8 * MIB as u32, 0] {
        fs::write(&path, overlapping(64, 8 * MIB as usize, declared)).unwrap();
        for keep in [true, false] {
            let inflated = std::sync::atomic::AtomicU64::new(0);
            let result = reader::read(&path, &limits, &|_| keep, true, &inflated);
            match result {
                Err(ZipError::Refused { entry, why }) => {
                    assert_eq!(entry, "e0000");
                    assert!(why.contains("total size"), "{why}");
                }
                other => panic!("expected the total refused, got {other:?}"),
            }
            let inflated = inflated.into_inner();
            assert!(
                inflated <= bound,
                "declared {declared}, keep {keep}: inflated {inflated} bytes, bound {bound}"
            );
        }
    }
}
