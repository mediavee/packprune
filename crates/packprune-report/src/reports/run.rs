//! What a run measured beyond the analysis: `passes.json` and `run.json`. Wall times are in the log only: these files
//! are a pure function of the inputs.

use serde::{Deserialize, Serialize};

use crate::budgets::Exceeded;
use crate::cost::{AnisotropicCost, Cost, MipLimit, Unplayable, anisotropic_total, findings};

/// `passes.json`: each pass's gain and changes, the oracle's verdict and the lossy passes' loss.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Passes {
    pub passes: Vec<PassLine>,
    /// What the passes left nothing reaching, dropped with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reprune: Vec<String>,
    /// The strict oracle after the lossless passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle: Option<Verdict>,
    /// The oracle after the lossy passes: their measured loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss: Option<Verdict>,
}

impl Passes {
    /// Whether the file says nothing: no pass ran and no verdict was reached.
    pub fn is_empty(&self) -> bool {
        self.passes.is_empty() && self.oracle.is_none() && self.loss.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassLine {
    pub pass: String,
    pub lossless: bool,
    pub files_before: usize,
    pub files_after: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub changed_files: usize,
    pub changes: Vec<String>,
    /// Per file or key, what the pass measured on its lossy edits.
    pub measured: Vec<Measure>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Measure {
    pub key: String,
    pub metric: String,
    pub value: f64,
}

/// One oracle comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    pub views: u32,
    pub keys: u32,
    pub differing_keys: u32,
    pub differences: Vec<String>,
}

/// `run.json`: the output, what was dropped, the file optimisers, the oracle on the zip, client memory and budgets.
/// `C` is the memory model of a view: [`Cost`] when a run writes it, [`CostLine`] when `report.md` is rendered again
/// from the file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", bound(deserialize = "C: Deserialize<'de>"))]
pub struct RunReport<C = Cost> {
    /// The written pack; `None` for a command that writes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Output>,
    /// The files the first prune and the re-prunes left out, per reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<Dropped>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optimisers: Vec<OptimiserLine>,
    /// Lossy file optimisers: what each measured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optimiser_loss: Vec<Measure>,
    /// The strict oracle on the zip as written, for the lossless file optimisers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_zip: Option<Verdict>,
    /// The oracle across the lossy file optimisers: their measured loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zip_loss: Option<Verdict>,
    /// The client's memory for the input and the output, in the view of the client jar's format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<RunCost<C>>,
    /// The budgets the output exceeds; empty when it is within all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceeded: Vec<BudgetLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub files: usize,
    pub bytes: u64,
    pub zip_bytes: u64,
    pub sha1: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    pub reason: String,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimiserLine {
    pub optimiser: String,
    pub files: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunCost<C = Cost> {
    pub input: Option<C>,
    pub output: Option<C>,
}

/// What `report.md` shows of a view's memory, read back from the `Cost` that `run.json` holds.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CostLine {
    atlases: Vec<Atlas>,
    fonts: Vec<Font>,
    #[serde(default)]
    sounds: SoundLine,
    exclusions: Vec<String>,
}

/// A field an older packprune's `run.json` lacks reads as its default; its anisotropic levels and interpolated count
/// then show as unknown.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Atlas {
    #[serde(default)]
    id: String,
    gpu: u64,
    #[serde(default)]
    anisotropic: Vec<AnisotropicCost>,
    #[serde(default)]
    animation_gpu: u64,
    #[serde(default)]
    interpolated: Option<usize>,
    #[serde(default)]
    decoded: u64,
    #[serde(default)]
    mip_limits: Vec<MipLimit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Font {
    total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
struct SoundLine {
    #[serde(default)]
    pcm_bytes: u64,
    #[serde(default)]
    unplayable: Vec<Unplayable>,
}

/// The figures of a view's memory that `report.md` shows.
pub trait Figures {
    fn atlas_gpu_bytes(&self) -> u64;
    /// With anisotropic filtering at `level`x: `Some(None)` when an atlas cannot be stitched at it, `None` when the
    /// file does not say.
    fn atlas_anisotropic_gpu_bytes(&self, level: u32) -> Option<Option<u64>>;
    fn animation_gpu_bytes(&self) -> u64;
    /// Animated sprites redrawn every tick; `None` when the file does not say.
    fn interpolated_animations(&self) -> Option<usize>;
    /// Native RAM of the decoded atlas sprites, kept until the next resource reload.
    fn atlas_native_bytes(&self) -> u64;
    fn font_bytes(&self) -> u64;
    fn sound_pcm_bytes(&self) -> u64;
    /// What the model leaves out; empty when it is complete.
    fn exclusions(&self) -> &[String];
    /// [`Cost::findings`].
    fn findings(&self) -> Vec<(&'static str, String)>;
}

impl Figures for Cost {
    fn atlas_gpu_bytes(&self) -> u64 {
        Cost::atlas_gpu_bytes(self)
    }

    fn atlas_anisotropic_gpu_bytes(&self, level: u32) -> Option<Option<u64>> {
        Some(Cost::anisotropic_atlas_gpu_bytes(self, level))
    }

    fn animation_gpu_bytes(&self) -> u64 {
        Cost::animation_gpu_bytes(self)
    }

    fn interpolated_animations(&self) -> Option<usize> {
        Some(self.atlases.iter().map(|atlas| atlas.interpolated).sum())
    }

    fn atlas_native_bytes(&self) -> u64 {
        Cost::atlas_decoded_bytes(self)
    }

    fn font_bytes(&self) -> u64 {
        Cost::font_bytes(self)
    }

    fn sound_pcm_bytes(&self) -> u64 {
        Cost::sounds_pcm_bytes(self)
    }

    fn exclusions(&self) -> &[String] {
        &self.exclusions
    }

    fn findings(&self) -> Vec<(&'static str, String)> {
        Cost::findings(self)
    }
}

impl Figures for CostLine {
    fn atlas_gpu_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.gpu).sum()
    }

    fn atlas_anisotropic_gpu_bytes(&self, level: u32) -> Option<Option<u64>> {
        let measured = self
            .atlases
            .iter()
            .all(|atlas| !atlas.anisotropic.is_empty());
        measured.then(|| {
            anisotropic_total(
                self.atlases.iter().map(|atlas| &atlas.anisotropic[..]),
                level,
            )
        })
    }

    fn animation_gpu_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.animation_gpu).sum()
    }

    fn interpolated_animations(&self) -> Option<usize> {
        self.atlases.iter().map(|atlas| atlas.interpolated).sum()
    }

    fn atlas_native_bytes(&self) -> u64 {
        self.atlases.iter().map(|atlas| atlas.decoded).sum()
    }

    fn font_bytes(&self) -> u64 {
        self.fonts.iter().map(|font| font.total).sum()
    }

    fn sound_pcm_bytes(&self) -> u64 {
        self.sounds.pcm_bytes
    }

    fn exclusions(&self) -> &[String] {
        &self.exclusions
    }

    fn findings(&self) -> Vec<(&'static str, String)> {
        findings(
            self.atlases
                .iter()
                .map(|atlas| (atlas.id.as_str(), &atlas.mip_limits[..])),
            &self.sounds.unplayable,
        )
    }
}

impl<C> Default for RunCost<C> {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
        }
    }
}

impl<C> Default for RunReport<C> {
    fn default() -> Self {
        Self {
            output: None,
            dropped: Vec::new(),
            optimisers: Vec::new(),
            optimiser_loss: Vec::new(),
            on_zip: None,
            zip_loss: None,
            cost: None,
            exceeded: Vec::new(),
        }
    }
}

/// A budget the output exceeds: `limit` and `measured` are in the budget's own unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLine {
    pub budget: String,
    pub limit: u64,
    pub measured: u64,
}

impl From<&Exceeded> for BudgetLine {
    fn from(exceeded: &Exceeded) -> Self {
        Self {
            budget: exceeded.budget.to_owned(),
            limit: exceeded.limit,
            measured: exceeded.measured,
        }
    }
}
