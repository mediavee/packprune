//! Nexo 1.29+ obfuscation renames textures, models and sounds and records each rename in
//! `pack/.deobfCachedPacks/<hash>.mappings.json`. The hash names the pack before obfuscation, and Nexo hands the
//! optimiser a folder of the same name.

use std::collections::BTreeMap;

use camino::{Utf8Path, Utf8PathBuf};
use packprune_graph::{IdGlob, SourceError, Usage, UsageKind};
use packprune_pack::PackInput;
use serde_json::Value;

pub(super) const CACHE: &str = "pack/.deobfCachedPacks";
const SUFFIX: &str = ".mappings.json";

/// Nexo's `equipment` section renames the layer textures of equipment assets whose own ids stay, which no Nexo
/// usage names.
const SECTIONS: [(&str, &str); 3] = [("textures", ""), ("models", ".json"), ("sounds", ".ogg")];

pub(super) struct Mapping {
    file: String,
    sections: [BTreeMap<String, String>; 3],
}

impl Mapping {
    fn parse(file: &str, bytes: &[u8]) -> Result<Self, String> {
        let root: Value = serde_json::from_slice(bytes).map_err(|e| format!("{file}: {e}"))?;
        let root = root
            .as_object()
            .ok_or_else(|| format!("{file}: not a JSON object"))?;
        let mut sections: [BTreeMap<String, String>; 3] = Default::default();
        for ((name, _), out) in SECTIONS.iter().zip(&mut sections) {
            let Some(section) = root.get(*name) else {
                continue;
            };
            for (from, to) in section
                .as_object()
                .ok_or_else(|| format!("{file}: {name} is not an object"))?
            {
                let to = to
                    .as_str()
                    .ok_or_else(|| format!("{file}: {name} {from} is not a string"))?;
                out.insert(from.clone(), to.to_owned());
            }
        }
        Ok(Self {
            file: file.to_owned(),
            sections,
        })
    }

    fn matches(&self, pack: &PackInput) -> bool {
        let mut any = false;
        for ((folder, extension), section) in SECTIONS.iter().zip(&self.sections) {
            for to in section.values() {
                any = true;
                let Some(path) = asset(folder, to, extension) else {
                    return false;
                };
                if !pack.files.contains_key(path.as_str()) {
                    return false;
                }
            }
        }
        any
    }

    /// Each usage of a renamed texture, model or sound file now names its obfuscated file; the original stays,
    /// quiet, so a file Nexo left under its name is still kept and one it renamed is not reported as missing.
    pub(super) fn translate(&self, usages: Vec<Usage>) -> Vec<Usage> {
        let mut out = Vec::with_capacity(usages.len());
        for mut usage in usages {
            if let Some(id) = self.obfuscated(&usage) {
                let mut renamed = usage.clone();
                renamed.id = IdGlob(id.into());
                renamed.reason = Some(format!(
                    "{}, obfuscated by Nexo from {} ({})",
                    usage.reason.as_deref().unwrap_or("used"),
                    usage.id.0,
                    self.file
                ));
                out.push(renamed);
                usage.quiet = true;
            }
            out.push(usage);
        }
        out
    }

    fn obfuscated(&self, usage: &Usage) -> Option<String> {
        if usage
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("unresolvable"))
        {
            return None;
        }
        let [textures, models, sounds] = &self.sections;
        let id = usage.id.0.as_ref();
        match usage.kind {
            UsageKind::Model => models.get(id).cloned(),
            UsageKind::Sprite => textures
                .get(&format!("{id}.png"))
                .and_then(|to| to.strip_suffix(".png"))
                .map(str::to_owned),
            UsageKind::Path => {
                let (ns, path) = id.strip_prefix("assets/")?.split_once("/sounds/")?;
                let to = sounds.get(&format!("{ns}:{}", path.strip_suffix(".ogg")?))?;
                asset("sounds", to, ".ogg")
            }
            _ => None,
        }
    }
}

fn asset(folder: &str, id: &str, extension: &str) -> Option<String> {
    let (ns, path) = id.split_once(':')?;
    Some(format!("assets/{ns}/{folder}/{path}{extension}"))
}

pub(super) fn files(dir: &Utf8Path) -> Result<Vec<Utf8PathBuf>, SourceError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    Ok(crate::files(dir, &|_| false)?
        .into_iter()
        .filter(|p| p.parent() == Some(dir) && p.as_str().ends_with(SUFFIX))
        .collect())
}

pub(super) fn select(dir: &Utf8Path, pack: &PackInput) -> (Option<Mapping>, Option<String>) {
    let names: Vec<String> = match files(dir) {
        Ok(files) => files
            .iter()
            .filter_map(|p| p.file_name().map(str::to_owned))
            .collect(),
        Err(error) => {
            return (
                None,
                Some(format!("Nexo mappings in {CACHE} unreadable: {error}")),
            );
        }
    };
    if names.is_empty() {
        return (None, None);
    }
    let read = |name: &str| {
        std::fs::read(dir.join(name))
            .map_err(|e| format!("{name}: {e}"))
            .and_then(|bytes| Mapping::parse(name, &bytes))
    };
    // Nexo renames a texture a model names even when the pack lacks it, so its own mappings may not match.
    let stem = pack.name.strip_suffix(".zip").unwrap_or(&pack.name);
    if let Some(name) = names.iter().find(|n| n.strip_suffix(SUFFIX) == Some(stem)) {
        return match read(name) {
            Ok(mapping) => (Some(mapping), None),
            Err(why) => (
                None,
                Some(format!(
                    "Nexo mappings of the input pack unreadable: {why}: Nexo usages keep their original names"
                )),
            ),
        };
    }
    let mut skipped = Vec::new();
    let mut matching = Vec::new();
    for name in &names {
        match read(name) {
            Ok(mapping) if mapping.matches(pack) => matching.push(mapping),
            Ok(_) => {}
            Err(why) => skipped.push(why),
        }
    }
    let skipped = if skipped.is_empty() {
        String::new()
    } else {
        format!("; unreadable: {}", skipped.join("; "))
    };
    match matching.len() {
        1 => (
            matching.pop(),
            (!skipped.is_empty()).then(|| format!("Nexo mappings in {CACHE} skipped{skipped}")),
        ),
        0 => (
            None,
            Some(format!(
                "none of the {} Nexo mappings files in {CACHE} names only files of the input pack: Nexo usages keep their original names{skipped}",
                names.len()
            )),
        ),
        n => (
            None,
            Some(format!(
                "{n} Nexo mappings files in {CACHE} match the input pack ({}): Nexo usages keep their original names{skipped}",
                matching
                    .iter()
                    .map(|m| m.file.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        ),
    }
}
