//! Reads a zip as the client's `java.util.zip.ZipFile` (OpenJDK 25, `ZipFile.Source`) does: the end record and the
//! central directory decide everything, and the fields Java never reads (disk numbers, entry counts, CRCs, declared
//! sizes, local header contents) may hold anything. What Java refuses is refused, and the input limits apply to the
//! bytes actually inflated.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};

use camino::Utf8Path;
use flate2::{Decompress, FlushDecompress, Status};
use rayon::prelude::*;

use crate::{Limits, ZipError, refuse, validate_path};

const END_HEADER: usize = 22;
const CENTRAL_HEADER: usize = 46;
const LOCAL_HEADER: usize = 30;
const ZIP64_END_HEADER: usize = 56;
const ZIP64_LOCATOR: usize = 20;

struct Job {
    name: String,
    header_start: u64,
    compressed_size: u64,
    declared_size: u64,
    deflated: bool,
    keep: bool,
    directory: bool,
}

enum Failure {
    Refused(ZipError),
    /// The archive inflates past `max_total_bytes`; which entry crosses it is found again in order.
    Budget,
}

impl From<ZipError> for Failure {
    fn from(error: ZipError) -> Self {
        Self::Refused(error)
    }
}

/// `inflated` counts every byte extracted, through both passes.
pub(crate) fn read(
    path: &Utf8Path,
    limits: &Limits,
    select: &dyn Fn(&str) -> bool,
    verify_unselected: bool,
    inflated: &AtomicU64,
) -> Result<BTreeMap<String, Vec<u8>>, ZipError> {
    let file = File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Err(refuse(path.as_str(), "empty zip archive"));
    }
    // SAFETY: the mapping is read-only and stays alive until every entry has been copied out.
    let mapped = unsafe { memmap2::Mmap::map(&file)? };
    let raw: &[u8] = &mapped[..];
    let (central, local_start) =
        central_directory(raw).map_err(|why| refuse(path.as_str(), why))?;

    let mut names = BTreeSet::new();
    let mut jobs = Vec::new();
    let mut count = 0_u64;
    let mut position = 0;
    while position + CENTRAL_HEADER <= central.len() {
        let header = &central[position..position + CENTRAL_HEADER];
        if header[..4] != *b"PK\x01\x02" {
            return Err(refuse(
                path.as_str(),
                "invalid central directory header signature",
            ));
        }
        let flags = u16_at(header, 8);
        let method = u16_at(header, 10);
        let name_len = usize::from(u16_at(header, 28));
        let extra_len = usize::from(u16_at(header, 30));
        let comment_len = usize::from(u16_at(header, 32));
        let record_len = CENTRAL_HEADER + name_len + extra_len + comment_len;
        if record_len > 0xFFFF || record_len > central.len() - position {
            return Err(refuse(path.as_str(), "truncated central directory"));
        }
        let record = &central[position..position + record_len];
        position += record_len;
        let raw_name = &record[CENTRAL_HEADER..CENTRAL_HEADER + name_len];
        let name = std::str::from_utf8(raw_name)
            .map_err(|_| refuse(&String::from_utf8_lossy(raw_name), "path is not UTF-8"))?;
        validate_path(name)?;
        count += 1;
        if count > u64::from(limits.max_entries) {
            return Err(refuse(name, "entry count limit exceeded"));
        }
        if !names.insert(name) {
            return Err(refuse(name, "duplicate path"));
        }
        if flags & 0x41 != 0 {
            return Err(refuse(name, "encrypted entry"));
        }
        let deflated = match method {
            0 => false,
            8 => true,
            _ => return Err(refuse(name, "unsupported compression method")),
        };
        let extra = &record[CENTRAL_HEADER + name_len..CENTRAL_HEADER + name_len + extra_len];
        let [declared_size, compressed_size, offset] =
            zip64_fields(extra, header).map_err(|why| refuse(name, why))?;
        if std::str::from_utf8(&record[CENTRAL_HEADER + name_len + extra_len..]).is_err() {
            return Err(refuse(name, "entry comment is not UTF-8"));
        }
        let directory = name.ends_with('/');
        let keep = !directory && select(name);
        if keep || directory || verify_unselected {
            jobs.push(Job {
                name: name.to_owned(),
                header_start: local_start
                    .checked_add(offset)
                    .ok_or_else(|| refuse(name, "invalid local header offset"))?,
                compressed_size,
                declared_size,
                deflated,
                keep,
                directory,
            });
        }
    }
    if position != central.len() {
        return Err(refuse(path.as_str(), "truncated central directory"));
    }

    let used = AtomicU64::new(0);
    let budget = Budget {
        used: &used,
        max: limits.max_total_bytes,
        inflated,
    };
    let extract_one = |job: &Job| extract(raw, job, limits, &budget, job.keep);
    let results: Vec<_> = if jobs.len() >= 16 {
        jobs.par_iter().map(extract_one).collect()
    } else {
        jobs.iter().map(extract_one).collect()
    };
    if results
        .iter()
        .any(|result| matches!(result, Err(Failure::Budget)))
    {
        drop(results);
        return Err(first_failure(raw, &jobs, limits, inflated));
    }

    let mut files = BTreeMap::new();
    for (job, result) in jobs.iter().zip(results) {
        match result {
            Ok((_, Some(bytes))) => {
                files.insert(job.name.clone(), bytes);
            }
            Ok((_, None)) => {}
            Err(Failure::Refused(error)) => return Err(error),
            Err(Failure::Budget) => unreachable!("a budget failure is located above"),
        }
    }
    Ok(files)
}

/// Locates the central directory and the start of the first local header, as `ZipFile.Source.findEND` and
/// `initCEN` do. Disk numbers and the entry count are never compared with the directory.
fn central_directory(raw: &[u8]) -> Result<(&[u8], u64), &'static str> {
    let end = find_end(raw)?;
    if end.position == 0 {
        return Ok((&[], 0));
    }
    let central_start = end
        .position
        .checked_sub(end.size)
        .ok_or("invalid end record: central directory size exceeds its position")?;
    let local_start = central_start
        .checked_sub(end.offset)
        .ok_or("invalid end record: central directory offset exceeds its position")?;
    if end.size > i32::MAX as u64 - 8 {
        return Err("invalid end record: central directory size too large");
    }
    if end.total > end.size / CENTRAL_HEADER as u64 {
        return Err("invalid end record: entry count exceeds the central directory");
    }
    // Both bounds are at most the end record's position, which lies inside `raw`.
    let central = &raw[central_start as usize..end.position as usize];
    Ok((central, local_start))
}

struct End {
    position: u64,
    total: u64,
    size: u64,
    offset: u64,
}

fn find_end(raw: &[u8]) -> Result<End, &'static str> {
    const NOT_FOUND: &str = "end of central directory record not found";
    let mut position = raw.len().checked_sub(END_HEADER).ok_or(NOT_FOUND)?;
    let lowest = raw.len().saturating_sub(END_HEADER + 0xFFFF);
    loop {
        if raw[position..position + 4] == *b"PK\x05\x06" {
            let record = &raw[position..position + END_HEADER];
            let mut end = End {
                position: position as u64,
                total: u64::from(u16_at(record, 10)),
                size: u64::from(u32_at(record, 12)),
                offset: u64::from(u32_at(record, 16)),
            };
            let comment_end = position + END_HEADER + usize::from(u16_at(record, 20));
            // A comment length that does not reach the end of the file is accepted only when the record points
            // at a central and a local header; a comment past the end of the file then fails to read.
            if comment_end != raw.len() {
                let located = (position as u64)
                    .checked_sub(end.size)
                    .and_then(|central| Some((central, central.checked_sub(end.offset)?)))
                    .is_some_and(|(central, local)| {
                        raw[central as usize..].starts_with(b"PK\x01\x02")
                            && raw[local as usize..].starts_with(b"PK\x03\x04")
                    });
                if located && comment_end > raw.len() {
                    return Err("zip comment exceeds the file");
                }
                if !located {
                    if position == lowest {
                        return Err(NOT_FOUND);
                    }
                    position -= 1;
                    continue;
                }
            }
            zip64_end(raw, &mut end);
            return Ok(end);
        }
        if position == lowest {
            return Err(NOT_FOUND);
        }
        position -= 1;
    }
}

/// Replaces the end record's values with the ZIP64 record's when a locator points at one that agrees with every
/// value not set to its ZIP64 marker; anything else keeps the plain record, as Java does.
fn zip64_end(raw: &[u8], end: &mut End) {
    let Some(locator_start) = (end.position as usize).checked_sub(ZIP64_LOCATOR) else {
        return;
    };
    let locator = &raw[locator_start..locator_start + ZIP64_LOCATOR];
    if locator[..4] != *b"PK\x06\x07" {
        return;
    }
    let Some(record) = usize::try_from(u64_at(locator, 8))
        .ok()
        .and_then(|start| raw.get(start..start.checked_add(ZIP64_END_HEADER)?))
        .filter(|record| record.starts_with(b"PK\x06\x06"))
    else {
        return;
    };
    let (total, size, offset) = (u64_at(record, 32), u64_at(record, 40), u64_at(record, 48));
    if (size != end.size && end.size != u64::from(u32::MAX))
        || (offset != end.offset && end.offset != u64::from(u32::MAX))
        || (total != end.total && end.total != u64::from(u16::MAX))
    {
        return;
    }
    *end = End {
        position: u64_at(locator, 8),
        total,
        size,
        offset,
    };
}

/// The entry's uncompressed size, compressed size and local header offset, from its ZIP64 extra field when the
/// central header holds the marker. The extra fields are checked as `ZipFile.Source.checkExtraFields` does.
fn zip64_fields(extra: &[u8], header: &[u8]) -> Result<[u64; 3], &'static str> {
    let fields = [u32_at(header, 24), u32_at(header, 20), u32_at(header, 42)];
    let marked = fields.map(|field| field == u32::MAX);
    let disk_marked = u16_at(header, 34) == u16::MAX;
    let mut values = fields.map(u64::from);
    let any_marked = marked.contains(&true) || disk_marked;
    if extra.is_empty() && any_marked {
        return Err("ZIP64 marker without a ZIP64 extra field");
    }
    let mut first = true;
    let mut position = 0;
    while position + 4 <= extra.len() {
        let tag = u16_at(extra, position);
        let len = usize::from(u16_at(extra, position + 2));
        position += 4;
        let block = extra
            .get(position..position + len)
            .ok_or("extra field exceeds its record")?;
        position += len;
        if tag != 1 {
            continue;
        }
        if len == 0 {
            if any_marked {
                return Err("invalid ZIP64 extra field size");
            }
            first = false;
            continue;
        }
        let expected =
            8 * marked.iter().filter(|&&marked| marked).count() + 4 * usize::from(disk_marked);
        if len != expected {
            return Err("invalid ZIP64 extra field size");
        }
        let mut at = 0;
        for (value, marked) in values.iter_mut().zip(marked) {
            if marked {
                let field = u64_at(block, at);
                if field > i64::MAX as u64 {
                    return Err("negative ZIP64 extra field value");
                }
                if first {
                    *value = field;
                }
                at += 8;
            }
        }
        first = false;
    }
    Ok(values)
}

struct Budget<'a> {
    used: &'a AtomicU64,
    max: u64,
    inflated: &'a AtomicU64,
}

impl Budget<'_> {
    fn take(&self, bytes: u64) -> Result<(), Failure> {
        self.inflated.fetch_add(bytes, Ordering::Relaxed);
        let before = self.used.fetch_add(bytes, Ordering::Relaxed);
        if before.saturating_add(bytes) > self.max {
            return Err(Failure::Budget);
        }
        Ok(())
    }

    fn remaining(&self) -> Result<u64, Failure> {
        self.max
            .checked_sub(self.used.load(Ordering::Relaxed))
            .ok_or(Failure::Budget)
    }
}

/// The refusal a sequential, in-order read meets first: the same entry whatever the thread timing. It stops at the
/// entry that crosses the total, so it inflates at most the total limit again.
fn first_failure(raw: &[u8], jobs: &[Job], limits: &Limits, inflated: &AtomicU64) -> ZipError {
    let used = AtomicU64::new(0);
    let budget = Budget {
        used: &used,
        max: limits.max_total_bytes,
        inflated,
    };
    for job in jobs {
        match extract(raw, job, limits, &budget, false) {
            Ok(_) => {}
            Err(Failure::Refused(error)) => return error,
            Err(Failure::Budget) => return refuse(&job.name, "total size limit exceeded"),
        }
    }
    refuse("<archive>", "total size limit exceeded")
}

/// Reads one entry's data as `ZipFile.getInputStream` does: from the local header the central directory points
/// at, skipping its name and extra field, over the compressed size; a deflate stream ends where its last block
/// ends. Returns the inflated size, and the bytes when `keep`.
fn extract(
    raw: &[u8],
    job: &Job,
    limits: &Limits,
    budget: &Budget<'_>,
    keep: bool,
) -> Result<(u64, Option<Vec<u8>>), Failure> {
    budget.remaining()?;
    let header_start = usize::try_from(job.header_start)
        .map_err(|_| refuse(&job.name, "invalid local header offset"))?;
    let header = raw
        .get(header_start..header_start.saturating_add(LOCAL_HEADER))
        .ok_or_else(|| refuse(&job.name, "truncated local file header"))?;
    if header[..4] != *b"PK\x03\x04" {
        return Err(refuse(&job.name, "invalid local file header signature").into());
    }
    let data_start = header_start
        + LOCAL_HEADER
        + usize::from(u16_at(header, 26))
        + usize::from(u16_at(header, 28));
    let payload = usize::try_from(job.compressed_size)
        .ok()
        .and_then(|size| raw.get(data_start..data_start.checked_add(size)?))
        .ok_or_else(|| refuse(&job.name, "truncated entry payload"))?;

    // The most this entry may inflate to: past it, the entry or ratio limit refuses it.
    let ratio_cap = (u128::from(job.compressed_size) * u128::from(limits.max_ratio))
        .max(u128::from(limits.ratio_min_entry_bytes));
    let cap = u64::try_from(ratio_cap.min(u128::from(limits.max_entry_bytes))).unwrap_or(u64::MAX);
    let over = || {
        if u128::from(limits.max_entry_bytes) <= ratio_cap {
            refuse(&job.name, "entry size limit exceeded")
        } else {
            refuse(&job.name, "compression ratio limit exceeded")
        }
    };

    let (size, bytes) = if job.deflated {
        inflate(payload, job, cap, &over, budget, keep)?
    } else {
        let size = payload.len() as u64;
        if size > cap {
            return Err(over().into());
        }
        budget.take(size)?;
        (size, keep.then(|| payload.to_vec()))
    };
    if job.directory && size > 0 {
        return Err(refuse(
            &job.name,
            "directory entry has content: the client reads it as an unlisted file",
        )
        .into());
    }
    Ok((size, bytes))
}

/// Inflates at most `CHUNK` bytes per step and charges each step to the budget, so an archive past its total stops
/// within a step per thread, whatever sizes it declares.
fn inflate(
    payload: &[u8],
    job: &Job,
    cap: u64,
    over: &dyn Fn() -> ZipError,
    budget: &Budget<'_>,
    keep: bool,
) -> Result<(u64, Option<Vec<u8>>), Failure> {
    const CHUNK: usize = 64 << 10;
    const MAX_HINT: u64 = 4 << 20;
    let mut inflater = Decompress::new(false);
    // The declared size is only a capacity hint, since the client never reads it: bounded, and only when the entry
    // may reach it.
    let hint = if !keep {
        CHUNK as u64
    } else if job.declared_size <= cap {
        job.declared_size.min(MAX_HINT).min(budget.remaining()?)
    } else {
        CHUNK as u64
    };
    let mut out = Vec::with_capacity(hint as usize);
    let mut probe = [0_u8; 64];
    let mut size = 0_u64;
    loop {
        let consumed = inflater.total_in() as usize;
        let produced_before = inflater.total_out();
        let input = &payload[consumed..];
        let status = if !keep {
            out.resize(CHUNK, 0);
            inflater.decompress(input, &mut out, FlushDecompress::None)
        } else if out.len() < out.capacity() {
            let len = out.len();
            out.resize(len + (out.capacity() - len).min(CHUNK), 0);
            let status = inflater.decompress(input, &mut out[len..], FlushDecompress::None);
            out.truncate(len + (inflater.total_out() - produced_before) as usize);
            status
        } else {
            // Look for the stream end before growing, so an exact hint never reallocates.
            let status = inflater.decompress(input, &mut probe, FlushDecompress::None);
            let probed = (inflater.total_out() - produced_before) as usize;
            if probed > 0 {
                let room = (cap.saturating_add(1) - out.len() as u64)
                    .min(budget.remaining()?.saturating_add(CHUNK as u64))
                    .min(out.len().max(CHUNK) as u64)
                    .max(probed as u64);
                out.reserve_exact(room as usize);
                out.extend_from_slice(&probe[..probed]);
            }
            status
        }
        .map_err(|_| refuse(&job.name, "invalid deflate stream"))?;
        let produced = inflater.total_out() - produced_before;
        size += produced;
        if size > cap {
            return Err(over().into());
        }
        budget.take(produced)?;
        match status {
            Status::StreamEnd => break,
            _ if produced == 0 && inflater.total_in() as usize == consumed => {
                return Err(refuse(&job.name, "truncated deflate stream").into());
            }
            _ => {}
        }
    }
    if !keep {
        return Ok((size, None));
    }
    out.shrink_to_fit();
    Ok((size, Some(out)))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}
