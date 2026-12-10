use packprune_pack::json::{self, Splice, TokenKind};
use packprune_pack::{FileKind, PhysPath, ResourceId};
use packprune_pass::{Edits, Loss, Pass, PassCx, PassError, Stage};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

use super::kind;
use crate::no_options;

/// Only files the client reads as JSON resources; never lang files, text or `pack.mcmeta`.
const KINDS: [FileKind; 11] = [
    FileKind::ItemDefinition,
    FileKind::Model,
    FileKind::Blockstate,
    FileKind::Atlas,
    FileKind::Equipment,
    FileKind::Font,
    FileKind::SoundsJson,
    FileKind::TextureMeta,
    FileKind::PostEffect,
    FileKind::Particle,
    FileKind::WaypointStyle,
];
const PREFIX: &str = "minecraft:";

/// Every JSON number with a fraction written in its shortest form for the same value (`16.0`
/// becomes `16`), and `minecraft:` dropped from the ids the reference index locates, which the client parses with
/// that default namespace.
pub(crate) struct ShortJson;

impl Pass for ShortJson {
    fn name(&self) -> &'static str {
        "short-json"
    }

    fn stage(&self) -> Stage {
        Stage::Json
    }

    fn loss(&self) -> Loss {
        Loss::Lossless
    }

    fn options_schema(&self) -> schemars::Schema {
        no_options()
    }

    fn run(&self, cx: &PassCx<'_>) -> Result<Edits, PassError> {
        let interner = &cx.run.interner;
        // Each file is scanned once in parallel for both float shortening and default-namespace stripping.
        let rewritten: Vec<Rewrite<'_>> = cx
            .pack
            .files
            .par_iter()
            .filter(|(path, _)| KINDS.contains(&kind(cx, path)))
            .map(|(path, entry)| {
                let bytes: &[u8] = &entry.blob;
                let refs = cx.index.references(path);
                let ref_starts: Vec<usize> = if refs.is_empty() {
                    Vec::new()
                } else {
                    let mut starts: Vec<usize> =
                        refs.iter().map(|r| r.span.start as usize).collect();
                    starts.sort_unstable();
                    starts.dedup();
                    starts
                };
                let mut ref_cursor = 0usize;
                let mut splices: Vec<Splice> = Vec::new();
                let mut numbers = 0usize;
                let mut dropped = 0usize;
                let visited = json::visit_tokens(bytes, |token, _| match token.kind {
                    TokenKind::Float => {
                        if let Some(text) = shortest(&token.text)
                            && text != token.text
                        {
                            splices.push(Splice {
                                range: token.span.clone(),
                                bytes: text.into_bytes(),
                            });
                            numbers += 1;
                        }
                    }
                    TokenKind::String if ref_cursor < ref_starts.len() => {
                        while ref_cursor < ref_starts.len()
                            && ref_starts[ref_cursor] < token.span.start
                        {
                            ref_cursor += 1;
                        }
                        if ref_cursor < ref_starts.len()
                            && ref_starts[ref_cursor] == token.span.start
                        {
                            ref_cursor += 1;
                            if let Some(rest) = token.text.strip_prefix(PREFIX)
                                && ResourceId::parse(interner, rest).is_some_and(|id| {
                                    interner.resolve(id.ns) == "minecraft"
                                        && interner.resolve(id.path) == rest
                                })
                            {
                                splices.push(Splice {
                                    range: token.span.clone(),
                                    bytes: json::quote(rest).into_bytes(),
                                });
                                dropped += 1;
                            }
                        }
                    }
                    _ => {}
                });
                if visited.is_err() {
                    return Rewrite::Unreadable(path);
                }
                let edited = if splices.is_empty() {
                    None
                } else {
                    let out = json::splice(bytes, splices);
                    (out != bytes).then_some(out)
                };
                Rewrite::Read {
                    path,
                    bytes: edited,
                    numbers,
                    dropped,
                }
            })
            .collect();
        let mut edits = Edits::default();
        let mut numbers = 0;
        let mut dropped = 0;
        let mut files = 0;
        let mut unreadable = Vec::new();
        for rewrite in rewritten {
            match rewrite {
                Rewrite::Unreadable(path) => unreadable.push(path.as_str()),
                Rewrite::Read {
                    path,
                    bytes,
                    numbers: shortened,
                    dropped: prefixes,
                } => {
                    numbers += shortened;
                    dropped += prefixes;
                    if let Some(bytes) = bytes {
                        edits.replaced.insert(path.clone(), bytes.into());
                        files += 1;
                    }
                }
            }
        }
        edits.changes.push(format!("{numbers} numbers shortened"));
        edits
            .changes
            .push(format!("{dropped} minecraft: prefixes dropped"));
        edits.changes.push(format!("{files} files rewritten"));
        if !unreadable.is_empty() {
            let shown: Vec<&str> = unreadable.iter().take(5).copied().collect();
            edits.changes.push(format!(
                "{} files left as they are, not strict JSON: {}{}",
                unreadable.len(),
                shown.join(", "),
                if unreadable.len() > 5 { ", ..." } else { "" }
            ));
        }
        Ok(edits)
    }
}

/// What one file came to: not strict JSON, or read, with its shorter bytes when they differ.
enum Rewrite<'a> {
    Unreadable(&'a PhysPath),
    Read {
        path: &'a PhysPath,
        bytes: Option<Vec<u8>>,
        numbers: usize,
        dropped: usize,
    },
}

/// The shortest text of the same double that also parses to the same float, as the client reads most numbers;
/// `None` when `text` is already that. A negative zero is left as written: compared bit for bit, `0` is another
/// value, and `-0` an integer to most readers, which drop its sign.
pub(crate) fn shortest(text: &str) -> Option<String> {
    // Plain decimals of <=14 digits without a trailing zero or `0.00...` prefix already round-trip uniquely
    // through f64 at their shortest length (ULP < 0.03 of the last digit's place, and scientific form is no shorter).
    let abs = text.strip_prefix('-').unwrap_or(text);
    if abs.len() <= 15
        && !abs.ends_with('0')
        && !abs.starts_with("0.00")
        && !abs.as_bytes().iter().any(|&b| b == b'e' || b == b'E')
    {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    let mut candidates = Vec::new();
    if value == value.round_ties_even() && value.abs() < 1e15 {
        candidates.push((value as i64).to_string());
    }
    if value != 0.0 {
        let (negative, digits, scale) = decimal(&json::java_double(value));
        let sign = if negative { "-" } else { "" };
        candidates.push(format!("{sign}{}", plain(&digits, scale)));
        if scale != 0 {
            candidates.push(format!("{sign}{digits}e{}", -scale));
        }
    }
    let single: f32 = text.parse().ok()?;
    let mut best = text;
    for candidate in &candidates {
        if candidate.len() < best.len()
            && candidate.parse::<f64>().ok().map(f64::to_bits) == Some(value.to_bits())
            && candidate.parse::<f32>().ok().map(f32::to_bits) == Some(single.to_bits())
        {
            best = candidate;
        }
    }
    (best != text).then(|| best.to_owned())
}

/// The sign, unscaled digits without trailing zeros and scale of a non-zero `Double.toString` text.
fn decimal(text: &str) -> (bool, String, i64) {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = text
        .split_once('E')
        .map_or((text, 0), |(m, e)| (m, e.parse().expect("Double.toString")));
    let (int, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits: String = format!("{int}{fraction}").trim_start_matches('0').into();
    let mut scale = fraction.len() as i64 - exponent;
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
        scale -= 1;
    }
    (negative, digits, scale)
}

/// Unscaled `digits` at `scale` as a plain decimal, without its sign.
fn plain(digits: &str, scale: i64) -> String {
    if scale <= 0 {
        format!("{digits}{}", "0".repeat(-scale as usize))
    } else if digits.len() as i64 > scale {
        let point = digits.len() - scale as usize;
        format!("{}.{}", &digits[..point], &digits[point..])
    } else {
        format!("0.{}{digits}", "0".repeat(scale as usize - digits.len()))
    }
}
