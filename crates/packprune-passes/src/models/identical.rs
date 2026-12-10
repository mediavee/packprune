use std::collections::BTreeMap;

use packprune_pack::Digest;
use packprune_pack::json;
use packprune_pass::{Edits, Loss, Pass, PassCx, PassError, Stage};
use rayon::iter::{IntoParallelIterator, ParallelIterator};

use super::{Model, models};

pub struct IdenticalModels;

impl Pass for IdenticalModels {
    fn name(&self) -> &'static str {
        "identical-models"
    }

    fn stage(&self) -> Stage {
        Stage::Models
    }

    fn loss(&self) -> Loss {
        Loss::Lossless
    }

    fn options_schema(&self) -> schemars::Schema {
        schemars::json_schema!({"type": "object", "additionalProperties": false})
    }

    fn run(&self, cx: &PassCx<'_>) -> Result<Edits, PassError> {
        let mut holders = BTreeMap::new();
        for path in cx.pack.files.keys() {
            if let Some(logical) = cx.layout.split(path).1 {
                *holders.entry(logical).or_insert(0) += 1;
            }
        }
        let keyed: Vec<(Digest, Model<'_>)> = models(cx)
            .into_par_iter()
            .filter(|model| holders[&model.logical] == 1)
            .map(|model| (json::canonical_digest(&model.json), model))
            .collect();
        let mut by_digest: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (digest, model) in keyed {
            by_digest
                .entry((model.layer.clone(), digest))
                .or_default()
                .push(model);
        }
        // Order groups by first canonical path rather than digest so iteration stays hash-independent.
        let mut groups: Vec<Vec<Model<'_>>> = by_digest
            .into_values()
            .filter(|group| group.len() >= 2)
            .collect();
        groups.sort_by(|a, b| a[0].physical.cmp(b[0].physical));
        let mut edits = Edits::default();
        let (mut merged, mut kept, mut bytes) = (0, 0, 0);
        for group in &groups {
            let target = group
                .iter()
                .min_by_key(|model| {
                    let logical = model.logical.as_str();
                    (!stays(cx, model), logical.encode_utf16().count(), logical)
                })
                .expect("a group has at least two models");
            for model in group {
                if model.physical == target.physical {
                    continue;
                }
                if stays(cx, model) {
                    kept += 1;
                    continue;
                }
                edits.removed.insert(model.physical.clone());
                edits
                    .file_remaps
                    .insert(model.logical.clone(), target.logical.clone());
                bytes += cx.pack.files[model.physical].blob.len();
                merged += 1;
            }
        }
        edits.changes = vec![
            format!("{merged} identical models merged into another, {bytes} B of files removed"),
            format!("{kept} identical models left, their names stay"),
        ];
        Ok(edits)
    }
}

fn stays(cx: &PassCx<'_>, model: &Model<'_>) -> bool {
    cx.kept_names.contains(&model.logical) || cx.vanilla.has(model.logical.as_str())
}
