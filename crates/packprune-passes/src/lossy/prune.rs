//! prune-unnamed-sprites: an atlas stitches every sprite its sources load, named or not, and the client holds each in
//! GPU and native memory. This pass removes the `single` sources nothing names, and the pack textures a `directory`
//! source lists when nothing names the sprite they make, so that the listing no longer finds them.

use std::collections::{BTreeMap, BTreeSet};

use packprune_graph::Names;
use packprune_graph::atlases::{Sprite, ViewAtlases};
use packprune_graph::stitch::{self, Item, Stitched};
use packprune_pack::json::{self, Splice};
use packprune_pack::{LogicalPath, PhysPath, ResourceId, TextureSize, View, ViewId, ViewSet};
use packprune_pass::{Edits, Loss, LossRecord, Pass, PassCx, PassError, Stage};

use super::{Atlases, resource_file};

const MAX_TEXTURE_SIZE: i64 = 16384;
const UNBOUNDED: i64 = 1 << 24;
const BLOCKS: &str = "minecraft:blocks";
/// The client's default Mipmap Levels, which only the blocks atlas applies.
const BLOCKS_MIP: u32 = 4;

pub(super) struct PruneUnnamedSprites;

struct Single {
    file: PhysPath,
    index: usize,
    atlas: ResourceId,
    sprite: ResourceId,
    texture: LogicalPath,
    views: ViewSet,
}

impl Pass for PruneUnnamedSprites {
    fn name(&self) -> &'static str {
        "prune-unnamed-sprites"
    }
    fn stage(&self) -> Stage {
        Stage::Lossy
    }
    fn loss(&self) -> Loss {
        Loss::Lossy
    }
    fn options_schema(&self) -> schemars::Schema {
        schemars::schema_for!(Options)
    }

    fn run(&self, cx: &PassCx<'_>) -> Result<Edits, PassError> {
        let _: Options = cx
            .options
            .clone()
            .try_into()
            .map_err(|e| PassError::Refused {
                pass: self.name(),
                why: format!("{e}"),
            })?;
        let atlases = Atlases::build(cx, self.name())?;
        let mut named = BTreeSet::new();
        let mut file_users = BTreeMap::new();
        let mut singles: BTreeMap<String, Single> = BTreeMap::new();
        for reference in cx.index.all().values().flatten() {
            match &reference.names {
                Names::Sprite {
                    sprite, atlases, ..
                } => {
                    for view in reference.views.iter() {
                        for atlas in atlases {
                            named.insert((view, *atlas, *sprite));
                        }
                    }
                    // A client without atlas files (format < 12) stitches `textures/<path>.png` for the name itself,
                    // whatever the newer views' atlases list.
                    if let Some(texture) = resource_file(cx, *sprite, "textures", ".png") {
                        file_users
                            .entry(texture)
                            .or_insert_with(|| format!("a sprite name ({})", reference.reason.0));
                    }
                }
                Names::File { logical, .. } if !reference.reason.0.starts_with("atlas.") => {
                    file_users
                        .entry(logical.clone())
                        .or_insert_with(|| reference.reason.0.to_string());
                }
                Names::SpriteName { atlas, sprite, .. } if cx.scope.contains(&reference.file) => {
                    let Some(at) = reference.pointer.0.strip_prefix("/sources/") else {
                        continue;
                    };
                    let at = at.strip_suffix("/sprite").unwrap_or(at);
                    let Ok(index) = at.parse::<usize>() else {
                        continue;
                    };
                    let Ok(tree) = json::parse(&cx.pack.files[&reference.file].blob) else {
                        continue;
                    };
                    let Some(source) = tree.path("sources").item(index) else {
                        continue;
                    };
                    let kind = source.path("type").as_string("");
                    if kind.strip_prefix("minecraft:").unwrap_or(&kind) != "single" {
                        continue;
                    }
                    let Some(resource) =
                        ResourceId::parse(&cx.run.interner, &source.path("resource").as_string(""))
                    else {
                        continue;
                    };
                    let Some(texture) = resource_file(cx, resource, "textures", ".png") else {
                        continue;
                    };
                    let key = format!("{} {index}", reference.file);
                    singles
                        .entry(key)
                        .and_modify(|single| single.views.union_with(&reference.views))
                        .or_insert_with(|| Single {
                            file: reference.file.clone(),
                            index,
                            atlas: *atlas,
                            sprite: *sprite,
                            texture,
                            views: reference.views.clone(),
                        });
                }
                _ => {}
            }
        }
        let mut kept = BTreeMap::<&str, usize>::new();
        let mut dropped = Vec::new();
        for single in singles.into_values() {
            let atlas = single.atlas.display(&cx.run.interner).to_string();
            let why = if single
                .views
                .iter()
                .any(|view| named.contains(&(view, single.atlas, single.sprite)))
            {
                Some("a reference of the pack names it")
            } else if cx.kept_names.contains(&single.texture)
                || cx.vanilla.has(single.texture.as_str())
            {
                Some("its texture is a name that stays")
            } else if atlases.vanilla.sprite(&atlas, single.sprite).is_some() {
                Some("vanilla's sprite")
            } else if !cx
                .layout
                .views
                .iter()
                .any(|view| view.files.contains_key(&single.texture))
            {
                Some("its texture is not in the pack")
            } else {
                None
            };
            if let Some(why) = why {
                *kept.entry(why).or_default() += 1;
            } else {
                dropped.push(single);
            }
        }
        let interner = &cx.run.interner;
        let dropped_keys: BTreeSet<_> = dropped
            .iter()
            .flat_map(|single| {
                single.views.iter().map(move |view| {
                    (
                        view,
                        single.atlas.display(interner).to_string(),
                        single.sprite.display(interner).to_string(),
                    )
                })
            })
            .collect();
        // Sprites a directory source lists from a pack texture and nothing names, by texture; the textures another
        // sprite still needs.
        let mut listed: BTreeMap<LogicalPath, BTreeSet<(ViewId, String, String)>> = BTreeMap::new();
        let mut kept_listed = BTreeMap::<&str, BTreeSet<(String, String)>>::new();
        let mut held = BTreeSet::new();
        for view in &cx.layout.views {
            let view_atlases = &atlases.views[&view.id];
            for atlas in view_atlases.atlas_ids() {
                let atlas_id = ResourceId::parse(interner, atlas);
                for (id, sprite) in view_atlases.sprites(atlas, interner) {
                    let key = (view.id, atlas.to_owned(), id);
                    if let Some(texture) = listing(view, sprite) {
                        let sprite_id = ResourceId::parse(interner, &key.2);
                        let why = match (atlas_id, sprite_id) {
                            (Some(atlas_id), Some(sprite_id))
                                if named.contains(&(view.id, atlas_id, sprite_id)) =>
                            {
                                Some("a reference of the pack names it")
                            }
                            (_, Some(sprite_id))
                                if atlases.vanilla.sprite(atlas, sprite_id).is_some() =>
                            {
                                Some("vanilla's sprite")
                            }
                            (Some(_), Some(_)) => stays(cx, &texture),
                            _ => Some("its id does not parse"),
                        };
                        match why {
                            Some(why) => {
                                kept_listed.entry(why).or_default().insert((key.1, key.2));
                                held.insert(texture);
                            }
                            None => {
                                listed.entry(texture).or_default().insert(key);
                            }
                        }
                        continue;
                    }
                    for input in &sprite.inputs {
                        if input.reason == "atlas.single" && dropped_keys.contains(&key) {
                            continue;
                        }
                        if let Ok(logical) = LogicalPath::new(&input.logical) {
                            held.insert(logical);
                        }
                    }
                }
            }
        }
        let mut by_file: BTreeMap<PhysPath, Vec<&Single>> = BTreeMap::new();
        for single in &dropped {
            by_file.entry(single.file.clone()).or_default().push(single);
        }
        let mut edits = Edits::default();
        for (file, singles) in by_file {
            let input = &cx.pack.files[&file].blob;
            let tree = json::parse(input).expect("the index read this atlas");
            let sources = tree.path("sources");
            let mut array = Vec::from(b"[");
            for (index, source) in sources.items().iter().enumerate() {
                if singles.iter().any(|single| single.index == index) {
                    continue;
                }
                if array.len() > 1 {
                    array.push(b',');
                }
                array.extend_from_slice(
                    &input[source.span.start as usize..source.span.end as usize],
                );
            }
            array.push(b']');
            let rewritten = json::splice(
                input,
                vec![Splice {
                    range: sources.span.start as usize..sources.span.end as usize,
                    bytes: array,
                }],
            );
            let compact =
                packprune_codec::minify::json(&rewritten).map_err(|e| PassError::Failed {
                    pass: self.name(),
                    why: format!("{file}: {e}"),
                })?;
            edits.replaced.insert(file.clone(), compact.into());
            for single in singles {
                edits.changes.push(format!(
                    "{file}: removed {} of {}",
                    single.sprite.display(interner),
                    single.atlas.display(interner)
                ));
            }
        }
        let textures: BTreeSet<_> = dropped
            .iter()
            .map(|single| single.texture.clone())
            .chain(listed.keys().cloned())
            .collect();
        let (mut bytes, mut files, mut held_files) = (0, 0, 0);
        // Every sprite removed, by view and atlas.
        let mut removed: BTreeMap<(ViewId, String), BTreeSet<String>> = BTreeMap::new();
        for (view, atlas, sprite) in &dropped_keys {
            removed
                .entry((*view, atlas.clone()))
                .or_default()
                .insert(sprite.clone());
        }
        let mut removed_listed = BTreeSet::new();
        for texture in textures {
            let physicals: BTreeSet<_> = cx
                .layout
                .views
                .iter()
                .filter_map(|view| view.files.get(&texture))
                .collect();
            let why = file_users
                .get(&texture)
                .map(String::as_str)
                .or_else(|| held.contains(&texture).then_some("another sprite"))
                .or_else(|| {
                    (cx.kept_names.contains(&texture) || cx.vanilla.has(texture.as_str()))
                        .then_some("a name that stays")
                });
            if let Some(why) = why {
                held_files += 1;
                edits.changes.push(format!("kept {texture}: used as {why}"));
                continue;
            }
            let metadata: Vec<PhysPath> = physicals
                .iter()
                .map(|physical| {
                    PhysPath::new(&format!("{physical}.mcmeta")).expect("metadata path")
                })
                .collect();
            if physicals
                .iter()
                .copied()
                .chain(&metadata)
                .any(|path| cx.pinned.contains(path))
            {
                held_files += 1;
                edits
                    .changes
                    .push(format!("kept {texture}: a source pins it or its metadata"));
                continue;
            }
            let sprites = listed.get(&texture);
            // A listed sprite goes only with its texture: a copy the globs leave keeps it.
            if sprites.is_some() && !physicals.iter().all(|path| cx.scope.contains(path)) {
                held_files += 1;
                edits
                    .changes
                    .push(format!("kept {texture}: outside the pass's globs"));
                continue;
            }
            for physical in physicals {
                for path in [
                    physical.clone(),
                    PhysPath::new(&format!("{physical}.mcmeta")).expect("metadata path"),
                ] {
                    if let Some(entry) = cx.pack.files.get(&path)
                        && cx.scope.contains(&path)
                        && edits.removed.insert(path)
                    {
                        bytes += entry.blob.len();
                        files += 1;
                    }
                }
            }
            for (view, atlas, sprite) in sprites.into_iter().flatten() {
                removed
                    .entry((*view, atlas.clone()))
                    .or_default()
                    .insert(sprite.clone());
                if removed_listed.insert((atlas.clone(), sprite.clone())) {
                    edits
                        .changes
                        .push(format!("{texture}: removed {sprite} of {atlas}"));
                }
            }
        }
        if dropped.is_empty() && kept.is_empty() && listed.is_empty() && kept_listed.is_empty() {
            edits
                .changes
                .push("no single atlas source or directory-listed sprite in scope".into());
            return Ok(edits);
        }
        for (why, count) in kept {
            edits
                .changes
                .push(format!("kept {count} sprite{}: {why}", plural(count)));
        }
        for (why, sprites) in kept_listed {
            let count = sprites.len();
            edits.changes.push(format!(
                "kept {count} listed sprite{}: {why}",
                plural(count)
            ));
        }
        let count = dropped.len() + removed_listed.len();
        edits.changes.push(format!(
            "{count} sprite{} removed, {files} file{} removed ({bytes} B), {held_files} file{} kept as used otherwise",
            plural(count),
            plural(files),
            plural(held_files)
        ));
        if let Some(view) = measured_view(&cx.layout.views) {
            let view_atlases = &atlases.views[&view.id];
            for ((at, atlas), sprites) in &removed {
                if *at == view.id {
                    report(cx, view, view_atlases, atlas, sprites, &mut edits);
                }
            }
        }
        Ok(edits)
    }
}

#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Options {}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The pack texture `view` shows that a directory source lists as this sprite alone.
fn listing(view: &View, sprite: &Sprite) -> Option<LogicalPath> {
    let [input] = sprite.inputs.as_slice() else {
        return None;
    };
    if input.reason != "atlas.directory" {
        return None;
    }
    LogicalPath::new(&input.logical)
        .ok()
        .filter(|logical| view.files.contains_key(logical))
}

/// Why a texture keeps its name whatever names its sprite: a usage source or a root names it, it replaces a vanilla
/// file, or the client's code loads that path.
fn stays(cx: &PassCx<'_>, texture: &LogicalPath) -> Option<&'static str> {
    if cx.kept_names.contains(texture) || cx.vanilla.has(texture.as_str()) {
        Some("its texture is a name that stays")
    } else if cx
        .rules
        .code_loaded
        .iter()
        .any(|glob| glob.matches(texture.as_str()))
    {
        Some("the client's code loads its texture by name")
    } else {
        None
    }
}

/// The view the client cost is measured in: the jar's, else the newest.
fn measured_view(views: &[View]) -> Option<&View> {
    views
        .iter()
        .find(|view| view.verified)
        .or_else(|| views.iter().max_by_key(|view| view.formats.max))
}

/// A sprite as the stitcher and native memory see it.
struct Entry {
    namespace: String,
    value: String,
    frame: (i64, i64),
    image: (i64, i64),
}

/// The atlas before and after, and what each removed sprite alone saves, ranked by GPU then native bytes.
fn report(
    cx: &PassCx<'_>,
    view: &View,
    atlases: &ViewAtlases,
    atlas: &str,
    removed: &BTreeSet<String>,
    edits: &mut Edits,
) {
    let mut entries = vec![(
        "minecraft:missingno".to_owned(),
        Entry {
            namespace: "minecraft".into(),
            value: "missingno".into(),
            frame: (16, 16),
            image: (16, 16),
        },
    )];
    let mut unknown = 0;
    for (id, sprite) in atlases.sprites(atlas, &cx.run.interner) {
        match size(cx, view, sprite) {
            Some((frame, image)) => {
                let (namespace, value) = id.split_once(':').unwrap_or(("minecraft", &id));
                let entry = Entry {
                    namespace: namespace.into(),
                    value: value.into(),
                    frame,
                    image,
                };
                entries.push((id, entry));
            }
            // The client skips a pack PNG it cannot read; a client sprite has a size once a jar is given.
            None => {
                let in_pack = sprite
                    .inputs
                    .first()
                    .and_then(|input| LogicalPath::new(&input.logical).ok())
                    .is_some_and(|logical| view.files.contains_key(&logical));
                unknown += usize::from(!in_pack);
            }
        }
    }
    let label = format!("{atlas} in view {}", view.name);
    if unknown > 0 {
        edits.changes.push(format!(
            "{label}: memory not measured: the size of {unknown} client sprite{} is unknown",
            plural(unknown)
        ));
        return;
    }
    let max_mip = if atlas == BLOCKS { BLOCKS_MIP } else { 0 };
    let cost = |without: &dyn Fn(&str) -> bool| {
        let kept: Vec<&Entry> = entries
            .iter()
            .filter(|(id, _)| !without(id))
            .map(|(_, entry)| entry)
            .collect();
        let items: Vec<Item<'_>> = kept
            .iter()
            .map(|entry| Item {
                width: entry.frame.0,
                height: entry.frame.1,
                namespace: &entry.namespace,
                value: &entry.value,
            })
            .collect();
        let mip = stitch::mip_level(&items, max_mip);
        let native: u64 = kept
            .iter()
            .map(|entry| stitch::mip_chain_bytes(entry.image.0, entry.image.1, mip))
            .sum();
        // Unbounded, so an atlas the client cannot allocate still has a size to compare.
        (stitch::stitch(&items, max_mip, UNBOUNDED), native)
    };
    let gpu = |stitched: Option<Stitched>| stitched.map_or(0, |stitched| stitched.gpu_bytes());
    let (before, native_before) = cost(&|_| false);
    let (after, native_after) = cost(&|id| removed.contains(id));
    edits.changes.push(format!(
        "{label}: {} to {} GPU, {} to {} native",
        describe(before),
        describe(after),
        mib(native_before),
        mib(native_after)
    ));
    let mut savings: Vec<(u64, u64, &String)> = removed
        .iter()
        .map(|sprite| {
            let (alone, native) = cost(&|id| id == sprite);
            (
                gpu(before).saturating_sub(gpu(alone)),
                native_before.saturating_sub(native),
                sprite,
            )
        })
        .collect();
    savings.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
    for (gpu, native, sprite) in savings {
        edits.changes.push(format!(
            "{atlas} {sprite}: removing it alone saves {} GPU and {} native",
            mib(gpu),
            mib(native)
        ));
        for (metric, value) in [("gpu_bytes_saved", gpu), ("native_bytes_saved", native)] {
            edits.loss.push(LossRecord {
                key: format!("{atlas} {sprite}"),
                metric: metric.into(),
                value: value as f64,
            });
        }
    }
    edits.changes.push(format!("memory: the client's atlas stitcher, with {BLOCKS_MIP} mip levels on {BLOCKS}, none elsewhere, and no anisotropic filtering; native is the decoded sprite images and their mip levels"));
}

/// A sprite's frame and decoded image in `view`: the pack's file when the view shows one, else the client's, and
/// metadata from the pack at or above the texture as `FallbackResourceManager` reads it. `None` when unknown.
fn size(cx: &PassCx<'_>, view: &View, sprite: &Sprite) -> Option<((i64, i64), (i64, i64))> {
    let input = sprite.inputs.first()?;
    let logical = LogicalPath::new(&input.logical).ok()?;
    let physical = view.files.get(&logical);
    let size = match physical {
        Some(physical) => TextureSize::of_png(&cx.pack.files.get(physical)?.blob)?,
        None => *cx.vanilla.textures.get(&*input.logical)?,
    };
    let image = (i64::from(size.width), i64::from(size.height));
    if !sprite.region.is_empty() {
        let frame = region(&sprite.region, image)?;
        return Some((frame, frame));
    }
    if sprite.inputs.len() > 1 {
        return Some((image, image));
    }
    let meta = format!("{}.mcmeta", input.logical);
    let bytes = match LogicalPath::new(&meta)
        .ok()
        .and_then(|meta| view.files.get(&meta))
    {
        Some(path) => Some(&*cx.pack.files.get(path)?.blob),
        None if physical.is_none() => cx.vanilla.texture_meta.get(&meta).map(Vec::as_slice),
        None => None,
    };
    let frame = match bytes {
        Some(bytes) => animation(bytes, image)?.unwrap_or(image),
        None => image,
    };
    Some((frame, image))
}

/// The frame of an `animation` section (`AnimationMetadataSection`), `Some(None)` without one.
fn animation(bytes: &[u8], (width, height): (i64, i64)) -> Option<Option<(i64, i64)>> {
    let tree = json::parse(bytes).ok()?;
    let Some(animation) = tree.get("animation") else {
        return Some(None);
    };
    let field = |name: &str| animation.get(name).map(|node| i64::from(node.as_int(0)));
    let frame = match (field("width"), field("height")) {
        (Some(frame_width), frame_height) => (frame_width, frame_height.unwrap_or(height)),
        (None, Some(frame_height)) => (width, frame_height),
        (None, None) => (width.min(height), width.min(height)),
    };
    (frame.0 > 0 && frame.1 > 0).then_some(Some(frame))
}

/// The size of an unstitch region, `"<divisor_x>,<divisor_y> <x>,<y>,<width>,<height>"` as the graph writes it, in
/// the client's `floor(width * image_width / divisor_x)`.
fn region(region: &str, (width, height): (i64, i64)) -> Option<(i64, i64)> {
    let number = |text: &str, default: Option<f64>| {
        let text = text.trim();
        if text.is_empty() {
            default
        } else {
            text.parse::<f64>().ok()
        }
    };
    let (divisors, fields) = region.split_once(' ')?;
    let (divisor_x, divisor_y) = divisors.split_once(',')?;
    let (divisor_x, divisor_y) = (number(divisor_x, Some(1.0))?, number(divisor_y, Some(1.0))?);
    if !(divisor_x > 0.0 && divisor_y > 0.0) {
        return None;
    }
    let fields: Vec<&str> = fields.split(',').collect();
    let [_, _, region_width, region_height] = fields.as_slice() else {
        return None;
    };
    let w = (number(region_width, None)? * (width as f64 / divisor_x)).floor() as i64;
    let h = (number(region_height, None)? * (height as f64 / divisor_y)).floor() as i64;
    (w > 0 && h > 0 && w <= UNBOUNDED && h <= UNBOUNDED).then_some((w, h))
}

fn describe(stitched: Option<Stitched>) -> String {
    let Some(stitched) = stitched else {
        return format!("over {UNBOUNDED} px");
    };
    let over = if stitched.width.max(stitched.height) > MAX_TEXTURE_SIZE {
        format!(" (over {MAX_TEXTURE_SIZE} px: the client fails to load it)")
    } else {
        String::new()
    };
    format!(
        "{}x{} at mip {}, {}{over}",
        stitched.width,
        stitched.height,
        stitched.mip_level,
        mib(stitched.gpu_bytes())
    )
}

fn mib(bytes: u64) -> String {
    let text = format!("{:.2}", bytes as f64 / (1024.0 * 1024.0));
    format!("{} MiB", text.trim_end_matches('0').trim_end_matches('.'))
}
