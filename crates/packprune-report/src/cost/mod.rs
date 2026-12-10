//! Atlas GPU and font memory calculator: what the client allocates for a pack, per view.
//!
//! The atlas model is the 26.2 client's `SpriteLoader` and `Stitcher` and the font model its glyph pages and
//! staging copies. The pack's view is stacked over the client jar as the client's resource manager does; the jar's
//! texture sizes and `.mcmeta` files come from [`packprune_pack::VanillaIndex`].

use packprune_pack::meta::{Format, parse_format};
use packprune_pack::{Layout, PackInput, VanillaIndex, View};
use serde::Serialize;

mod atlases;
mod fonts;
mod read;
mod sounds;
mod stack;
mod stitch;
#[cfg(test)]
mod tests;

pub use atlases::{AnisotropicCost, AtlasCost, MAX_TEXTURE_SIZE, MipLimit, SpriteRow};
pub use fonts::{Duplicate, FontCost, PAGE_BYTES};
pub use sounds::{SoundCost, Unplayable};

/// The first format whose client keeps a staging copy of each uploaded font sheet (26.2).
const STAGING_COPY_FORMAT: Format = (88, 0);
/// The first format whose client reads palettes from `textures/palettes/` (26.3).
const PALETTE_DIRECTORY_FORMAT: Format = (97, 1);

#[derive(Debug, thiserror::Error)]
pub enum CostError {
    /// A file the client itself would refuse: `file > field: why`.
    #[error("{0}")]
    Invalid(String),
    #[error("the vanilla index has no client format: it was not built from a client jar")]
    NoClientFormat,
}

/// Client memory of a pack in one view. A part the model cannot size is in `exclusions` and left out of the
/// totals, so the totals are a floor while `complete()` is false.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cost {
    /// The view's name (`base`, or its overlays joined by `+`).
    pub view: String,
    pub format: Format,
    pub atlases: Vec<AtlasCost>,
    pub fonts: Vec<FontCost>,
    pub duplicates: Vec<Duplicate>,
    pub sounds: SoundCost,
    pub exclusions: Vec<String>,
}

impl Cost {
    /// Whether every font provider, sprite source and texture was modelled.
    pub fn complete(&self) -> bool {
        self.exclusions.is_empty()
    }

    /// GPU bytes of every atlas texture, mip levels included (`Measured::atlas_gpu_bytes`).
    pub fn atlas_gpu_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.gpu).sum()
    }

    /// GPU bytes of every atlas with anisotropic filtering at `level`x; `None` when an atlas cannot be stitched at it.
    pub fn anisotropic_atlas_gpu_bytes(&self, level: u32) -> Option<u64> {
        anisotropic_total(
            self.atlases.iter().map(|atlas| &atlas.anisotropic[..]),
            level,
        )
    }

    /// GPU bytes of the animated sprites' frame textures across all atlases.
    pub fn animation_gpu_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.animation_gpu).sum()
    }

    /// Native RAM of the decoded sprite images every atlas keeps until the next resource reload.
    pub fn atlas_decoded_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.decoded).sum()
    }

    /// Client bytes of every font: sheets decoded, staging copies and glyph pages (`Measured::font_bytes`).
    pub fn font_bytes(&self) -> u64 {
        self.fonts.iter().map(|font| font.total).sum()
    }

    /// OpenAL 16-bit PCM RAM held by non-streamed pack sounds.
    pub fn sounds_pcm_bytes(&self) -> u64 {
        self.sounds.pcm_bytes
    }

    /// Bytes decoded again because several providers load the same sheet.
    pub fn redundant_decoded_bytes(&self) -> u64 {
        self.duplicates.iter().map(|d| d.redundant_decoded).sum()
    }

    /// What the client handles worse than the pack intends: sprites that cap an atlas's mip level and sounds it
    /// cannot play. They are findings of `check` and `report`.
    pub fn findings(&self) -> Vec<(&'static str, String)> {
        findings(
            self.atlases
                .iter()
                .map(|atlas| (atlas.id.as_str(), &atlas.mip_limits[..])),
            &self.sounds.unplayable,
        )
    }
}

/// The findings of a cost, `(kind, text)`: [`Cost::findings`] and `report.md` read back from `run.json`.
pub(crate) fn findings<'a>(
    atlases: impl IntoIterator<Item = (&'a str, &'a [MipLimit])>,
    unplayable: &[Unplayable],
) -> Vec<(&'static str, String)> {
    let mut findings = Vec::new();
    for (atlas, limits) in atlases {
        for limit in limits {
            findings.push((
                "mip level limited",
                format!(
                    "{atlas} at {} by `{}` ({}x{}, `{}`); {} once no sprite is at {}",
                    limit.level,
                    limit.sprite,
                    limit.width,
                    limit.height,
                    limit.file,
                    limit.without,
                    limit.level
                ),
            ));
        }
    }
    for sound in unplayable {
        findings.push((
            "unplayable sound",
            format!(
                "`{}` has {} channels, OpenAL plays at most 2",
                sound.file, sound.channels
            ),
        ));
    }
    findings
}

/// The sum of the atlases' GPU bytes at an anisotropic filtering `level`: `None` when an atlas has no texture at it.
pub(crate) fn anisotropic_total<'a>(
    atlases: impl IntoIterator<Item = &'a [AnisotropicCost]>,
    level: u32,
) -> Option<u64> {
    atlases.into_iter().try_fold(0, |total: u64, levels| {
        let gpu = levels.iter().find(|cost| cost.level == level)?.gpu?;
        Some(total + gpu)
    })
}

/// Insertion-ordered, without repeats.
#[derive(Default)]
pub(crate) struct Exclusions(Vec<String>);

impl Exclusions {
    pub(crate) fn add(&mut self, text: String) {
        if !self.0.contains(&text) {
            self.0.push(text);
        }
    }
}

/// The inputs of a cost: the pack and its layout, and the vanilla index of the client jar.
pub struct Calculator<'a> {
    pub pack: &'a PackInput,
    pub layout: &'a Layout,
    pub vanilla: &'a VanillaIndex,
}

impl Calculator<'_> {
    /// The cost in `view`, a view of `self.layout` or of [`Layout::view_at`].
    pub fn view(&self, view: &View) -> Result<Cost, CostError> {
        let format = view.formats.min;
        let mut exclusions = Exclusions::default();
        let filters: Vec<_> = self
            .layout
            .meta
            .filters
            .iter()
            .map(|filter| (filter.namespace.clone(), filter.path.clone()))
            .collect();
        let invalid = |failure: read::Failure| CostError::Invalid(failure.0);
        let stack = stack::Stack::new(self.pack, view, self.vanilla, &filters, &mut exclusions);
        let fonts = fonts::audit(&stack, format >= STAGING_COPY_FORMAT, &mut exclusions)
            .map_err(invalid)?;
        let atlases = atlases::Atlases::new(
            &stack,
            self.vanilla,
            format >= PALETTE_DIRECTORY_FORMAT,
            &mut exclusions,
        )
        .read()
        .map_err(invalid)?;
        let sounds = sounds::audit(&stack);
        Ok(Cost {
            view: view.name.clone(),
            format,
            atlases,
            fonts: fonts.fonts,
            duplicates: fonts.duplicates,
            sounds,
            exclusions: exclusions.0,
        })
    }

    /// The cost for the client of the vanilla index's jar: the view of its format.
    pub fn client_view(&self) -> Result<Cost, CostError> {
        let format = parse_format(&self.vanilla.pack_format).ok_or(CostError::NoClientFormat)?;
        self.view(&self.layout.view_at(format))
    }
}
