use std::ops::Range;

use packprune_pack::json::{self, Node, Splice, Value};
use packprune_pack::{FileKind, PhysPath};
use packprune_pass::{Edits, Loss, Pass, PassCx, PassError, Stage};
use rayon::prelude::*;

use super::kind;
use crate::no_options;

/// `CuboidModel$Deserializer` (26.2) reads only `parent`, `elements`, `textures`, `ambientocclusion`, `display` and
/// `gui_light` at the root, older clients also `overrides`. `credit` and `groups` are Blockbench's, `__comment` the
/// vanilla models'; other unread keys may be a mod's (`render_type`) and stay.
const KEYS: [&str; 3] = ["credit", "groups", "__comment"];

/// Root only: deeper, a key is a texture slot or a face direction to the client.
pub(crate) struct BloatKeys;

impl Pass for BloatKeys {
    fn name(&self) -> &'static str {
        "bloat-keys"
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
        let rewritten: Vec<(PhysPath, Vec<u8>, usize)> = cx
            .pack
            .files
            .par_iter()
            .filter_map(|(path, entry)| {
                if kind(cx, path) != FileKind::Model {
                    return None;
                }
                let root = cx.memo.json(entry)?;
                let (debloated, removed) = debloat_node(&entry.blob, &root)?;
                Some((path.clone(), debloated, removed))
            })
            .collect();
        let mut edits = Edits::default();
        let mut keys = 0;
        for (path, debloated, removed) in rewritten {
            keys += removed;
            edits.replaced.insert(path, debloated.into());
        }
        edits.changes.push(format!(
            "{keys} keys removed from {} models",
            edits.replaced.len()
        ));
        Ok(edits)
    }
}

#[cfg(test)]
pub(crate) fn debloat(json: &[u8]) -> Option<(Vec<u8>, usize)> {
    let root = json::parse(json).ok()?;
    debloat_node(json, &root)
}

fn debloat_node(json: &[u8], root: &Node) -> Option<(Vec<u8>, usize)> {
    let Value::Object(members) = &root.value else {
        return None;
    };
    if !members.iter().any(|member| KEYS.contains(&&*member.name)) {
        return None;
    }
    let spans: Vec<Range<usize>> = members
        .iter()
        .map(|member| member.name_span.start as usize..member.node.span.end as usize)
        .collect();
    let whole = members.iter().all(|member| {
        json[member.name_span.end as usize..member.node.span.start as usize]
            .trim_ascii()
            .eq(b":")
    });
    let bloat: Vec<bool> = members
        .iter()
        .map(|member| KEYS.contains(&&*member.name))
        .collect();
    let removed = bloat.iter().filter(|&&bloat| bloat).count();
    if removed == 0 || !whole {
        return None;
    }
    let mut splices = Vec::new();
    let last_kept = bloat.iter().rposition(|&bloat| !bloat);
    for (index, span) in spans.iter().enumerate() {
        if !bloat[index] {
            continue;
        }
        let range = match last_kept {
            Some(kept) if index < kept => span.start..spans[index + 1].start,
            Some(kept) if index == kept + 1 => spans[kept].end..spans.last().expect("a member").end,
            Some(_) => continue,
            None if index == 0 => span.start..spans.last().expect("a member").end,
            None => continue,
        };
        splices.push(Splice {
            range,
            bytes: Vec::new(),
        });
    }
    Some((json::splice(json, splices), removed))
}
