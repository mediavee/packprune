//! What the 26.3 client reads that the 26.2 one does not: palettes under `textures/palettes/`, `#include` in shaders,
//! equipment `trim_overrides`. Each file is kept for a 26.3 client and the oracle sees it go; a 26.2 client keeps
//! today's behaviour, and a pack that declares both formats keeps what either reads.

use super::*;

const CLIENT_26_3: &str =
    r#"{"id": "26.3", "pack_version": {"resource_major": 97, "resource_minor": 1}}"#;
const META_26_3: &str = r#"{"pack": {"min_format": 97, "max_format": 97, "description": "t"}}"#;
const META_BOTH: &str = r#"{"pack": {"min_format": 88, "max_format": 97, "description": "t"}}"#;

const PALETTE_KEY: &str = "assets/fx/textures/palettes/trim/key.png";
const PALETTE: &str = "assets/fx/textures/palettes/trim/red.png";
const OLD_PALETTE_KEY: &str = "assets/fx/textures/trim/key.png";
const OLD_PALETTE: &str = "assets/fx/textures/trim/red.png";
const INCLUDE: &str = "assets/fx/shaders/include/util.glsl";
const MOJ_IMPORT: &str = "assets/fx/shaders/include/legacy.glsl";
const TRIM_TEXTURE: &str = "assets/fx/textures/trims/entity/humanoid/knight_coast.png";
const TRIM_LEGGINGS: &str = "assets/fx/textures/trims/entity/humanoid_leggings/knight_coast.png";
const TRIM_PALETTE: &str = "assets/fx/textures/palettes/trim/gold.png";

fn client_26_3() -> Fixture {
    Fixture::with_client(&[("version.json", CLIENT_26_3)])
}

/// `files` with `meta`, a file no client reads (so a pass changes the pack and the oracle runs), and `textures` as
/// PNGs.
fn pack(fixture: &Fixture, meta: &str, files: &[(&str, &str)], textures: &[&str]) -> Utf8PathBuf {
    let mut all = vec![("pack.mcmeta", meta), (README, "not read by any client")];
    all.extend_from_slice(files);
    let root = fixture.pack("in", &all);
    let png = packprune_codec::png::encode(&hidden_rgb()).unwrap();
    for texture in textures {
        std::fs::create_dir_all(root.join(texture).parent().unwrap()).unwrap();
        std::fs::write(root.join(texture), &png).unwrap();
    }
    root
}

/// An item drawing the sprite a `paletted_permutations` source of the items atlas builds from `fx:trim/key` and
/// `fx:trim/red`.
fn paletted() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "assets/fx/items/trimmed.json",
            r#"{"model": {"type": "minecraft:model", "model": "fx:item/trimmed"}}"#,
        ),
        (
            "assets/fx/models/item/trimmed.json",
            r#"{"parent": "builtin/generated", "textures": {"layer0": "fx:trim/base_red"}}"#,
        ),
        (
            "assets/minecraft/atlases/items.json",
            r#"{"sources": [{"type": "minecraft:paletted_permutations", "textures": ["fx:trim/base"], "palette_key": "fx:trim/key", "permutations": {"red": "fx:trim/red"}}]}"#,
        ),
    ]
}

/// A core shader that includes one file as 26.3 does and imports another as 26.2 does.
fn shaders() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "assets/minecraft/shaders/core/entity.vsh",
            "#version 330\n#include <fx:util.glsl>\n#moj_import <fx:legacy.glsl>\nvoid main() {}\n",
        ),
        (INCLUDE, "float util() { return 1.0; }\n"),
        (MOJ_IMPORT, "float legacy() { return 1.0; }\n"),
    ]
}

/// An equipment asset with two layers and a trim override naming a texture and a palette.
fn trimmed() -> Vec<(&'static str, &'static str)> {
    vec![(
        "assets/fx/equipment/knight.json",
        r#"{"layers": {"humanoid": [{"texture": "fx:knight"}], "humanoid_leggings": [{"texture": "fx:knight"}]}, "trim_overrides": [{"when": {"pattern": "minecraft:coast"}, "texture": "fx:knight_coast", "palette": "fx:trim/gold"}]}"#,
    )]
}

const TRIM_TEXTURES: [&str; 5] = [
    "assets/fx/textures/entity/equipment/humanoid/knight.png",
    "assets/fx/textures/entity/equipment/humanoid_leggings/knight.png",
    TRIM_TEXTURE,
    TRIM_LEGGINGS,
    TRIM_PALETTE,
];

fn written_by(fixture: &Fixture, input: &Utf8Path) -> BTreeMap<String, Vec<u8>> {
    let request = fixture.request(input, "out.zip");
    optimise(&request).unwrap();
    entries(&request.output)
}

/// The re-prune after the passes also drops `path`: the oracle must refuse the run.
fn refused_without(fixture: &Fixture, input: &Utf8Path, reprune: Reprune) {
    let request = fixture.request(input, "refused.zip");
    let error = execute(&request, &Registry::default(), reprune).unwrap_err();
    let RunError::NotEquivalent { verdict, .. } = &error else {
        panic!("expected the oracle's refusal, got {error}");
    };
    assert!(verdict.differing_keys > 0);
    assert_nothing_written(fixture, &request.output);
}

fn prune_then_drop(
    cx: &Context<'_>,
    state: Analysed,
    path: &str,
) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
    let (state, mut dropped) = cx.prune(state)?;
    let mut pack = state.pack;
    let path = PhysPath::new(path).unwrap();
    assert!(pack.files.remove(&path).is_some(), "{path} was kept");
    dropped.insert(path);
    Ok((cx.analyse(pack)?, dropped))
}

#[test]
fn a_26_3_palette_is_kept_and_the_oracle_sees_it() {
    let fixture = client_26_3();
    let input = pack(
        &fixture,
        META_26_3,
        &paletted(),
        &["assets/fx/textures/trim/base.png", PALETTE_KEY, PALETTE],
    );

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(PALETTE_KEY) && written.contains_key(PALETTE));
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, PALETTE)
    }
    refused_without(&fixture, &input, drop);
}

/// The 26.2 client reads a palette id as `textures/<id>.png`: the `textures/palettes/` copies go, as before.
#[test]
fn a_26_2_client_reads_palettes_where_it_did() {
    let fixture = Fixture::new();
    let textures = [
        "assets/fx/textures/trim/base.png",
        PALETTE_KEY,
        PALETTE,
        OLD_PALETTE_KEY,
        OLD_PALETTE,
    ];
    let input = pack(&fixture, META, &paletted(), &textures);

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(OLD_PALETTE_KEY) && written.contains_key(OLD_PALETTE));
    assert!(!written.contains_key(PALETTE_KEY) && !written.contains_key(PALETTE));
}

/// A pack for both clients keeps both places of a palette, whichever client the run is given: the other format's
/// view may be any client version.
#[test]
fn a_pack_for_26_2_and_26_3_keeps_both_places_of_a_palette() {
    let textures = [
        "assets/fx/textures/trim/base.png",
        PALETTE_KEY,
        PALETTE,
        OLD_PALETTE_KEY,
        OLD_PALETTE,
    ];
    for fixture in [Fixture::new(), client_26_3()] {
        let input = pack(&fixture, META_BOTH, &paletted(), &textures);

        let written = written_by(&fixture, &input);

        for texture in textures {
            assert!(written.contains_key(texture), "{texture}");
        }
    }
}

/// 26.3 compiles shaders with shaderc: `#include` names a file by id, and `#moj_import` is no directive it knows.
#[test]
fn a_26_3_shader_include_is_kept_and_the_oracle_sees_it() {
    let fixture = client_26_3();
    let input = pack(&fixture, META_26_3, &shaders(), &[]);

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(INCLUDE));
    assert!(!written.contains_key(MOJ_IMPORT));
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, INCLUDE)
    }
    refused_without(&fixture, &input, drop);
}

#[test]
fn a_26_2_client_reads_moj_import_and_not_include() {
    let fixture = Fixture::new();
    let input = pack(&fixture, META, &shaders(), &[]);

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(MOJ_IMPORT));
    assert!(!written.contains_key(INCLUDE));
}

#[test]
fn a_26_3_trim_override_is_kept_and_the_oracle_sees_it() {
    let fixture = client_26_3();
    let input = pack(&fixture, META_26_3, &trimmed(), &TRIM_TEXTURES);

    let written = written_by(&fixture, &input);

    for texture in TRIM_TEXTURES {
        assert!(written.contains_key(texture), "{texture}");
    }
    fn drop_texture(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, TRIM_LEGGINGS)
    }
    fn drop_palette(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, TRIM_PALETTE)
    }
    refused_without(&fixture, &input, drop_texture);
    refused_without(&fixture, &input, drop_palette);
}

/// The 26.2 client ignores `trim_overrides`: their files go, as before, unless a 26.3 view may read them.
#[test]
fn trim_overrides_are_read_only_where_a_26_3_client_may_be() {
    let fixture = Fixture::new();
    let input = pack(&fixture, META, &trimmed(), &TRIM_TEXTURES);

    let written = written_by(&fixture, &input);

    for texture in [TRIM_TEXTURE, TRIM_LEGGINGS, TRIM_PALETTE] {
        assert!(!written.contains_key(texture), "{texture}");
    }

    let fixture = Fixture::new();
    let input = pack(&fixture, META_BOTH, &trimmed(), &TRIM_TEXTURES);

    let written = written_by(&fixture, &input);

    for texture in TRIM_TEXTURES {
        assert!(written.contains_key(texture), "{texture}");
    }
}

const POST_EFFECT: &str = "assets/fx/post_effect/glitch.json";
const POST_TEXTURE: &str = "assets/fx/textures/effect/noise.png";

/// A post effect nothing in the pack names, with its shaders and the texture a pass samples.
fn post_effect() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            POST_EFFECT,
            r#"{"passes": [{"vertex_shader": "fx:post/glitch", "fragment_shader": "fx:post/glitch", "inputs": [{"sampler_name": "Noise", "location": "fx:noise"}], "output": "minecraft:main"}]}"#,
        ),
        ("assets/fx/shaders/post/glitch.vsh", "void main() {}\n"),
        ("assets/fx/shaders/post/glitch.fsh", "void main() {}\n"),
    ]
}

/// The 26.3 server turns on any post effect by id (`/posteffect`): each is kept, with what it reads.
#[test]
fn a_26_3_post_effect_is_kept_and_the_oracle_sees_it() {
    let fixture = client_26_3();
    let input = pack(&fixture, META_26_3, &post_effect(), &[POST_TEXTURE]);

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(POST_EFFECT) && written.contains_key(POST_TEXTURE));
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, POST_EFFECT)
    }
    fn drop_texture(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, POST_TEXTURE)
    }
    refused_without(&fixture, &input, drop);
    refused_without(&fixture, &input, drop_texture);
}

#[test]
fn a_26_2_client_loads_no_post_effect_by_id() {
    let fixture = Fixture::new();
    let input = pack(&fixture, META, &post_effect(), &[POST_TEXTURE]);

    let written = written_by(&fixture, &input);

    assert!(!written.contains_key(POST_EFFECT) && !written.contains_key(POST_TEXTURE));
}

const TRIM_PATTERN: &str = "assets/minecraft/textures/trims/entity/humanoid/bolt.png";
const BASE_PALETTE: &str = "assets/fx/textures/palettes/my_base.png";

/// A pack overriding a vanilla trim texture whose `.mcmeta` maps its pixels from the pack's own base palette.
fn base_palette() -> Vec<(&'static str, &'static str)> {
    vec![(
        "assets/minecraft/textures/trims/entity/humanoid/bolt.png.mcmeta",
        r#"{"palette": {"base_palette": "fx:my_base"}}"#,
    )]
}

#[test]
fn a_26_3_base_palette_is_kept_and_the_oracle_sees_it() {
    let fixture = Fixture::with_client(&[("version.json", CLIENT_26_3), (TRIM_PATTERN, "")]);
    let input = pack(
        &fixture,
        META_26_3,
        &base_palette(),
        &[TRIM_PATTERN, BASE_PALETTE],
    );

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(BASE_PALETTE));
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, BASE_PALETTE)
    }
    refused_without(&fixture, &input, drop);
}

#[test]
fn a_26_2_client_reads_no_base_palette() {
    let fixture = Fixture::with_client(&[(TRIM_PATTERN, "")]);
    let input = pack(
        &fixture,
        META,
        &base_palette(),
        &[TRIM_PATTERN, BASE_PALETTE],
    );

    let written = written_by(&fixture, &input);

    assert!(written.contains_key(TRIM_PATTERN) && !written.contains_key(BASE_PALETTE));
}

const SHADED: &str = "assets/fx/models/item/box.json";

/// A pack whose item draws a cube with `shade` as written, in `meta`.
fn shaded(fixture: &Fixture, name: &str, meta: &str, shade: &str) -> Utf8PathBuf {
    let model = format!(
        r##"{{"textures": {{"all": "minecraft:block/stone"}}, "elements": [{{"from": [0, 0, 0], "to": [16, 16, 16]{shade}, "faces": {{"up": {{"texture": "#all"}}}}}}]}}"##
    );
    fixture.pack(
        name,
        &[
            ("pack.mcmeta", meta),
            (
                ITEM,
                r#"{"model": {"type": "minecraft:model", "model": "fx:item/box"}}"#,
            ),
            (SHADED, &model),
        ],
    )
}

fn differing_keys(fixture: &Fixture, before: &Utf8Path, after: &Utf8Path) -> u32 {
    let request = DiffRequest {
        before: before.to_owned(),
        after: after.to_owned(),
        vanilla: fixture.request(before, "unused.zip").vanilla,
        limits: Default::default(),
    };
    diff(&request).unwrap().verdict.differing_keys
}

/// 26.3 shades a face by `shade_direction_override` and ignores `shade`; 26.2 the other way round.
#[test]
fn the_oracle_shades_faces_as_each_client() {
    let up = r#", "shade_direction_override": "up""#;
    let down = r#", "shade_direction_override": "down""#;
    let unshaded = r#", "shade": false"#;
    for (fixture, meta, read, ignored) in [
        (client_26_3(), META_26_3, (up, down), ("", unshaded)),
        (Fixture::new(), META, ("", unshaded), (up, down)),
    ] {
        let pair = |name: &str, (a, b): (&str, &str)| {
            (
                shaded(&fixture, &format!("{name}-a"), meta, a),
                shaded(&fixture, &format!("{name}-b"), meta, b),
            )
        };
        let (a, b) = pair("read", read);
        assert!(differing_keys(&fixture, &a, &b) > 0, "{meta}: {read:?}");
        let (a, b) = pair("ignored", ignored);
        assert_eq!(differing_keys(&fixture, &a, &b), 0, "{meta}: {ignored:?}");
    }
}

const PALETTES: [&str; 5] = [
    "assets/fx/textures/trim/base.png",
    PALETTE_KEY,
    PALETTE,
    OLD_PALETTE_KEY,
    OLD_PALETTE,
];

// A pack for 26.2 and 26.3 has a view per client even where no overlay bounds them: given either jar, the oracle
// compares what the other client reads too.

#[test]
fn given_the_26_2_jar_the_oracle_sees_a_26_3_palette() {
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, PALETTE)
    }
    let fixture = Fixture::new();
    let input = pack(&fixture, META_BOTH, &paletted(), &PALETTES);
    refused_without(&fixture, &input, drop);
}

#[test]
fn given_the_26_2_jar_the_oracle_sees_a_trim_override() {
    fn drop_texture(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, TRIM_LEGGINGS)
    }
    fn drop_palette(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, TRIM_PALETTE)
    }
    for drop in [drop_texture as Reprune, drop_palette] {
        let fixture = Fixture::new();
        let input = pack(&fixture, META_BOTH, &trimmed(), &TRIM_TEXTURES);
        refused_without(&fixture, &input, drop);
    }
}

#[test]
fn given_the_26_2_jar_the_oracle_sees_a_base_palette() {
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, BASE_PALETTE)
    }
    let fixture = Fixture::with_client(&[(TRIM_PATTERN, "")]);
    let input = pack(
        &fixture,
        META_BOTH,
        &base_palette(),
        &[TRIM_PATTERN, BASE_PALETTE],
    );
    refused_without(&fixture, &input, drop);
}

#[test]
fn given_the_26_2_jar_the_oracle_sees_a_shade_direction_override() {
    let fixture = Fixture::new();
    let a = shaded(
        &fixture,
        "a",
        META_BOTH,
        r#", "shade_direction_override": "up""#,
    );
    let b = shaded(
        &fixture,
        "b",
        META_BOTH,
        r#", "shade_direction_override": "down""#,
    );
    assert!(differing_keys(&fixture, &a, &b) > 0);
}

#[test]
fn given_the_26_3_jar_the_oracle_sees_what_26_2_reads() {
    fn drop(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        prune_then_drop(cx, state, OLD_PALETTE)
    }
    let fixture = client_26_3();
    let input = pack(&fixture, META_BOTH, &paletted(), &PALETTES);
    refused_without(&fixture, &input, drop);
    let a = shaded(&fixture, "a", META_BOTH, "");
    let b = shaded(&fixture, "b", META_BOTH, r#", "shade": false"#);
    assert!(differing_keys(&fixture, &a, &b) > 0);
}

/// A pack's `armor_trims` atlas, which a 26.2 client runs and the 26.3 jar does not have, with its palette where 26.2
/// reads it.
fn trim_atlas() -> Vec<(&'static str, &'static str)> {
    vec![(
        "assets/minecraft/atlases/armor_trims.json",
        r#"{"sources": [{"type": "minecraft:paletted_permutations", "textures": ["fx:trim/base"], "palette_key": "fx:trim/key", "permutations": {"red": "fx:trim/red"}}]}"#,
    )]
}

/// Given the 26.3 jar, the 26.2 view of a pack still runs the atlases only 26.2 has.
#[test]
fn an_atlas_the_jar_lacks_runs_in_a_view_of_another_client() {
    let fixture = client_26_3();
    let textures = [
        "assets/fx/textures/trim/base.png",
        OLD_PALETTE_KEY,
        OLD_PALETTE,
    ];
    let input = pack(&fixture, META_BOTH, &trim_atlas(), &textures);

    let written = written_by(&fixture, &input);

    for texture in textures {
        assert!(written.contains_key(texture), "{texture}");
    }
}

/// The lossless passes keep `shade_direction_override`: the oracle proves the run.
#[test]
fn the_lossless_passes_keep_a_shade_direction_override() {
    let fixture = client_26_3();
    let input = shaded(
        &fixture,
        "in",
        META_26_3,
        r#", "shade": true, "shade_direction_override": "up""#,
    );
    let request = fixture.request(&input, "out.zip");

    let summary = optimise(&request).unwrap();

    assert_eq!(summary.proof.map(|proof| proof.differing_keys), Some(0));
    let model = String::from_utf8(entries(&request.output)[SHADED].clone()).unwrap();
    assert!(
        model.contains(r#""shade_direction_override":"up""#),
        "{model}"
    );
}

const OVERLAY_TRIM: &str = "ov/assets/fx/textures/trims/entity/humanoid_leggings/knight_coast.png";

/// A pack for 88.1 alone, given the 26.2 jar (88.0): no jar client loads it, overlay or not. A memo warmed on the
/// pack without overlay still sees the overlay's trim override texture change.
#[test]
fn a_warm_memo_sees_a_trim_override_at_a_minor_of_the_jar() {
    fn corrupt(
        cx: &Context<'_>,
        state: Analysed,
    ) -> Result<(Analysed, BTreeSet<PhysPath>), packprune_pass::RunError> {
        let (state, dropped) = cx.prune(state)?;
        let mut pack = state.pack;
        let mut image = hidden_rgb();
        image.rgba[0] ^= 0xFF;
        let bytes = packprune_codec::png::encode(&image).unwrap();
        let entry = pack
            .files
            .get_mut(&PhysPath::new(OVERLAY_TRIM).unwrap())
            .expect("the overlay's trim texture is kept");
        *entry = packprune_pack::Entry {
            digest: packprune_pack::Digest(*blake3::hash(&bytes).as_bytes()),
            blob: bytes.into(),
        };
        Ok((cx.analyse(pack)?, dropped))
    }
    let fixture = Fixture::new();
    let cache = || {
        Some(CacheAt {
            dir: path(&fixture.dir, "cache"),
            max_bytes: DEFAULT_CACHE_BYTES,
        })
    };
    let minor = r#"{"pack": {"min_format": [88, 1], "max_format": [88, 1], "description": "t"}}"#;
    let mut warm = fixture.request(
        &pack(&fixture, minor, &trimmed(), &TRIM_TEXTURES),
        "warm.zip",
    );
    warm.cache = cache();
    optimise(&warm).unwrap();

    let with_overlay = r#"{"pack": {"min_format": [88, 1], "max_format": [88, 1], "description": "t"}, "overlays": {"entries": [{"directory": "ov", "min_format": [88, 1], "max_format": [88, 1]}]}}"#;
    let root = path(&fixture.dir, "overlaid");
    for (file, text) in [
        ("pack.mcmeta", with_overlay),
        (README, "not read by any client"),
    ]
    .into_iter()
    .chain(trimmed())
    {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), text).unwrap();
    }
    let png = packprune_codec::png::encode(&hidden_rgb()).unwrap();
    for texture in TRIM_TEXTURES.into_iter().chain([OVERLAY_TRIM]) {
        std::fs::create_dir_all(root.join(texture).parent().unwrap()).unwrap();
        std::fs::write(root.join(texture), &png).unwrap();
    }
    let refused = |cache: Option<CacheAt>| {
        let mut request = fixture.request(&root, "refused.zip");
        request.cache = cache;
        matches!(
            execute(&request, &Registry::default(), corrupt),
            Err(RunError::NotEquivalent { .. })
        )
    };

    assert!(refused(None), "the oracle refuses without a memo");
    assert!(refused(cache()), "the warm memo reuses no stale digest");
}
