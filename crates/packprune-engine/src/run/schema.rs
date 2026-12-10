//! The published config schema: the config's own, with each pass's and optimiser's options at the table that
//! carries them.

use std::collections::BTreeMap;

use packprune_pass::Loss;
use serde_json::{Value, json};

use super::options::{CUSTOM, Custom, Registry};

impl Registry {
    /// `packprune_config::schema()` with every `lossy.<name>` and override `<kind>` table described by its owner.
    /// Other names stay refused, as the config load refuses them.
    pub fn config_schema(&self) -> schemars::Schema {
        let mut schema = packprune_config::schema();
        let defs = &mut schema.ensure_object()["$defs"];
        let base = defs
            .as_object_mut()
            .and_then(|defs| defs.remove("Lossy"))
            .expect("the config schema defines Lossy");

        // A pass before an optimiser of the same name, as the config load reads them.
        let passes = self.passes.iter().filter(|pass| pass.loss() == Loss::Lossy);
        let optimisers = self.optimisers.iter().filter(|o| o.loss() == Loss::Lossy);
        let mut lossy = BTreeMap::new();
        for (name, options) in passes
            .map(|pass| (pass.name(), pass.options_schema()))
            .chain(optimisers.map(|o| (o.name(), o.options_schema())))
        {
            lossy.entry(name).or_insert(options);
        }
        let tables = &mut defs["Profile"]["properties"]["lossy"];
        tables["properties"] = lossy
            .into_iter()
            .map(|(name, options)| (name.to_owned(), lossy_table(&base, options.to_value())))
            .collect();
        tables["additionalProperties"] = json!(false);

        let rule = &mut defs["Override"];
        let optimisers = self
            .optimisers
            .iter()
            .filter(|o| o.loss() == Loss::Lossless);
        for optimiser in optimisers {
            rule["properties"][optimiser.name()] = embedded(optimiser.options_schema().to_value());
        }
        rule["properties"][CUSTOM] = embedded(schemars::schema_for!(Custom).to_value());
        rule["additionalProperties"] = json!(false);
        schema
    }
}

/// A `lossy.<name>` table: the config's `globs` and the owner's options, closed as the owner closes them.
fn lossy_table(base: &Value, options: Value) -> Value {
    let mut table = embedded(options);
    table["description"] = base["description"].clone();
    table["properties"]["globs"] = base["properties"]["globs"].clone();
    let required = table
        .as_object_mut()
        .expect("an options schema is an object")
        .entry("required")
        .or_insert_with(|| json!([]));
    required
        .as_array_mut()
        .expect("`required` is an array")
        .insert(0, json!("globs"));
    table
}

/// A root schema made a subschema; its definitions would not resolve where it is placed.
fn embedded(mut schema: Value) -> Value {
    let object = schema
        .as_object_mut()
        .expect("an options schema is an object");
    assert!(
        !object.contains_key("$defs"),
        "an options schema with definitions"
    );
    object.remove("$schema");
    object.remove("title");
    schema
}

#[cfg(test)]
mod tests;
