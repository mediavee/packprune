use super::read::Key;

pub(super) use packprune_graph::stitch::{Stitched, mip_chain_bytes};

/// A sprite to stitch: its frame size, and its name for the order ties.
pub(super) struct Item<'a> {
    pub width: i64,
    pub height: i64,
    pub name: &'a Key,
}

/// The mip level `SpriteLoader.stitch` allows for one sprite alone: the atlas takes the lowest of its sprites'.
pub(super) fn sprite_mip_level(sprite: &Item<'_>, max_mip: u32) -> u32 {
    packprune_graph::stitch::mip_level(&graph_items(std::slice::from_ref(sprite)), max_mip)
}

pub(super) fn stitch(sprites: &[Item<'_>], max_mip: u32, max_size: i64) -> Option<Stitched> {
    stitch_with_aniso(sprites, max_mip, max_size, 0)
}

pub(super) fn stitch_with_aniso(
    sprites: &[Item<'_>],
    max_mip: u32,
    max_size: i64,
    anisotropy_bit: u32,
) -> Option<Stitched> {
    packprune_graph::stitch::stitch_with_aniso(
        &graph_items(sprites),
        max_mip,
        max_size,
        anisotropy_bit,
    )
}

fn graph_items<'a>(sprites: &'a [Item<'_>]) -> Vec<packprune_graph::stitch::Item<'a>> {
    sprites
        .iter()
        .map(|s| packprune_graph::stitch::Item {
            width: s.width,
            height: s.height,
            namespace: &s.name.namespace,
            value: &s.name.value,
        })
        .collect()
}
