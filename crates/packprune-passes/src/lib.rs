//! Every pass, one module per family, and their registry.

pub mod crop;
pub mod encode;
pub mod fonts;
pub mod json;
pub mod lossy;
pub mod models;
pub mod names;
pub mod overlays;
pub mod sounds;
pub mod textures;

use packprune_pass::{FileOptimizer, Pass};

/// Every graph pass; the engine sorts them by loss, stage and name.
pub fn passes() -> Vec<Box<dyn Pass>> {
    [
        models::passes(),
        textures::passes(),
        crop::passes(),
        fonts::passes(),
        overlays::passes(),
        names::passes(),
        json::passes(),
        encode::passes(),
        lossy::passes(),
        sounds::passes(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The options of a pass that has none.
pub(crate) fn no_options() -> schemars::Schema {
    schemars::json_schema!({"type": "object", "additionalProperties": false})
}

/// `options` read as `T`: what the config is checked with when it is loaded, and what the pass runs with.
pub(crate) fn read_options<T: serde::de::DeserializeOwned>(
    options: &toml::Table,
) -> Result<T, String> {
    options
        .clone()
        .try_into()
        .map_err(|error: toml::de::Error| error.to_string())
}

/// Every file optimiser.
pub fn optimisers() -> Vec<Box<dyn FileOptimizer>> {
    [encode::optimisers(), lossy::optimisers()]
        .into_iter()
        .flatten()
        .collect()
}
