//! The published schema against the registry and against what the config load accepts.

use camino::{Utf8Path, Utf8PathBuf};
use packprune_pass::Loss;
use serde_json::Value;

use super::*;

fn schema() -> Value {
    Registry::default().config_schema().to_value()
}

fn validator() -> jsonschema::Validator {
    jsonschema::validator_for(&schema()).expect("the published schema compiles")
}

/// The schema's verdict on a config, with its errors when it refuses.
fn schema_verdict(validator: &jsonschema::Validator, text: &str) -> Result<(), String> {
    let table: toml::Table = toml::from_str(text).expect("valid TOML");
    let instance = serde_json::to_value(table).expect("TOML is JSON");
    let errors: Vec<String> = validator
        .iter_errors(&instance)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn load_verdict(text: &str) -> Result<(), String> {
    packprune_config::parse_with(text, Utf8Path::new("packprune.toml"), &Registry::default())
        .map(drop)
        .map_err(|error| error.to_string())
}

fn repo() -> Utf8PathBuf {
    Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn every_pass_and_optimiser_has_its_table() {
    let schema = schema();
    let defs = &schema["$defs"];
    let lossy = &defs["Profile"]["properties"]["lossy"]["properties"];
    let kinds = &defs["Override"]["properties"];
    let registry = Registry::default();
    for pass in &registry.passes {
        let name = pass.name();
        match pass.loss() {
            Loss::Lossy => assert!(lossy[name].is_object(), "no lossy.{name} entry"),
            // The run gives lossless graph passes no options, and the config has no table for them.
            Loss::Lossless => assert!(lossy.get(name).is_none() && kinds.get(name).is_none()),
        }
    }
    for optimiser in &registry.optimisers {
        let name = optimiser.name();
        let entry = match optimiser.loss() {
            Loss::Lossy => &lossy[name],
            Loss::Lossless => &kinds[name],
        };
        assert!(entry.is_object(), "no entry for optimiser {name}");
    }
    assert!(kinds["custom"].is_object(), "no entry for the custom kind");
}

#[test]
fn accepts_every_bench_and_fixture_config() {
    let validator = validator();
    let mut checked = 0;
    for dir in ["bench", "tests/golden/configs"] {
        let mut paths: Vec<_> = std::fs::read_dir(repo().join(dir))
            .unwrap()
            .map(|entry| Utf8PathBuf::try_from(entry.unwrap().path()).unwrap())
            .filter(|path| path.extension() == Some("toml"))
            .collect();
        paths.sort();
        for path in paths {
            let text = std::fs::read_to_string(&path).unwrap();
            load_verdict(&text).unwrap_or_else(|why| panic!("{path} does not load: {why}"));
            schema_verdict(&validator, &text)
                .unwrap_or_else(|why| panic!("the schema refuses {path}: {why}"));
            checked += 1;
        }
    }
    assert!(checked >= 12, "only {checked} configs found");
}

/// Each table is judged the same by the schema and by the config load, which reads it with the code that runs it.
#[test]
fn agrees_with_the_config_load() {
    const HEAD: &str = "version = 2\n";
    let cases: &[(&str, bool)] = &[
        (
            "[profiles.p.lossy.png-quantize]\nglobs = ['**']\nmax_colors = 128\nmin_ssim = 0.98\n",
            true,
        ),
        (
            "[profiles.p.lossy.overlay-floor]\nglobs = ['**']\noldest_format = 46\n",
            true,
        ),
        ("[profiles.p.lossy.overlay-floor]\nglobs = ['**']\n", false),
        (
            "[profiles.p.lossy.texel-downscale]\nglobs = ['**']\nbogus = 1\n",
            false,
        ),
        (
            "[profiles.p.lossy.texel-downscale]\nglobs = ['**']\nmax_loss = { ssim_min = 0.9 }\n",
            false,
        ),
        ("[profiles.p.lossy.no-such-pass]\nglobs = ['**']\n", false),
        ("[profiles.p.lossy.uv-crop]\nglobs = ['**']\n", false),
        (
            "[[profiles.p.override]]\nglob = '**'\npng = { effort = 3, alpha = 'keep' }\naudio = { optimize_ogg = false }\nlegacy_lang = { strip_bom = true }\ncustom = { force_include = true }\n",
            true,
        ),
        (
            "[[profiles.p.override]]\nglob = '**'\npng = { bogus = true }\n",
            false,
        ),
        (
            "[[profiles.p.override]]\nglob = '**'\npng = { alpha = 'rewrite' }\n",
            false,
        ),
        (
            "[[profiles.p.override]]\nglob = '**'\ncustom = { bogus = true }\n",
            false,
        ),
        (
            "[[profiles.p.override]]\nglob = '**'\nno-such-kind = {}\n",
            false,
        ),
    ];
    let validator = validator();
    for (table, accepted) in cases {
        let text = format!("{HEAD}{table}");
        let load = load_verdict(&text);
        assert_eq!(load.is_ok(), *accepted, "config load on {table}: {load:?}");
        let schema = schema_verdict(&validator, &text);
        assert_eq!(schema.is_ok(), *accepted, "schema on {table}: {schema:?}");
    }
}
