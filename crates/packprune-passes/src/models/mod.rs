use std::sync::Arc;

use packprune_pack::json::Node;
use packprune_pack::{FileKind, Layer, LogicalPath, PhysPath};
use packprune_pass::{Pass, PassCx};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

mod defaults;
mod degenerate;
mod identical;
mod identity_rotations;
mod shared;
mod shared_elements;
mod text;

#[cfg(test)]
mod corpus;
#[cfg(test)]
mod tests;

pub use defaults::ModelDefaults;
pub use degenerate::DegenerateFaces;
pub use identical::IdenticalModels;
pub use identity_rotations::IdentityRotations;
pub use shared::SharedDisplay;
pub use shared_elements::SharedElements;

pub fn passes() -> Vec<Box<dyn Pass>> {
    vec![
        Box::new(DegenerateFaces),
        Box::new(IdenticalModels),
        Box::new(IdentityRotations),
        Box::new(ModelDefaults),
        Box::new(SharedDisplay),
        Box::new(SharedElements),
    ]
}

struct Model<'a> {
    physical: &'a PhysPath,
    logical: LogicalPath,
    layer: Layer,
    json: Arc<Node>,
}

/// Every model file that parses as an object, in path order, parsed in parallel through the run memo.
fn models<'a>(cx: &'a PassCx<'_>) -> Vec<Model<'a>> {
    cx.pack
        .files
        .par_iter()
        .filter_map(|(physical, entry)| {
            if cx.layout.kinds.get(physical) != Some(&FileKind::Model) {
                return None;
            }
            let (layer, logical) = cx.layout.split(physical);
            let json = cx.memo.json(entry)?;
            json.is_object().then_some(Model {
                physical,
                logical: logical?,
                layer,
                json,
            })
        })
        .collect()
}

/// A model's `[x, y, z]` as the client reads it, in `f32`.
fn point(node: &Node) -> Option<[f32; 3]> {
    let items = node.items();
    if items.len() != 3 {
        return None;
    }
    Some([
        items[0].double_value()? as f32,
        items[1].double_value()? as f32,
        items[2].double_value()? as f32,
    ])
}
