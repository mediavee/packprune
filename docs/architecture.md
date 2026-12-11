# packprune architecture

packprune is a Rust workspace that builds one binary. It reads a Minecraft Java resource pack, drops what the
client never loads, rewrites the rest into fewer bytes, and proves the player sees the same pack. This page
covers what each crate owns, how a run flows, and the rules the code keeps.

## Crates

Every crate lives under `crates/`. Only `packprune-cli` is a binary. The libraries return typed errors and
never print. `scripts/check` enforces the dependency edges below, whatever the dependency kind: a crate may
depend only on the crates listed for it. A new crate needs a row in the edge table of `scripts/check` and one here.

| Crate | Owns | May depend on |
|---|---|---|
| `packprune-zip` | zip reader with input limits, deterministic writer, compression backends, zip layouts | none |
| `packprune-codec` | single-file byte transforms: PNG, audio (Ogg, Vorbis, non-Ogg decode), loss metrics (SSIM, LSD, SNR), JSON, GLSL, lang and mcfunction minifiers, the properties parser, NBT | none |
| `packprune-cache` | content-addressed on-disk store, atomic writes, eviction | none |
| `packprune-config` | `packprune.toml` types and validation, the JSON schema, the PackSquash settings mapping | none |
| `packprune-pack` | `PackInput`, ids, interner, paths, `FileKind`, `pack.mcmeta`, overlays and views, vanilla index, client rules, spanned JSON | `zip` |
| `packprune-graph` | reference tokens and their attachment, reachability per view, usage model and roots, prune plan | `pack` |
| `packprune-sources` | usage sources: `keep`, `configs`, `datapacks`, `nexo` | `graph`, `pack`, `codec` |
| `packprune-oracle` | the equivalence oracle, `Remap`, the cross-run oracle memo | `pack`, `graph`, `codec` |
| `packprune-pass` | the `Pass` and `FileOptimizer` traits, `Edits`, scopes, edit application, the proof harness | `pack`, `graph`, `oracle` |
| `packprune-passes` | every pass and file optimiser, one module per family, and their registry | `pass`, `pack`, `graph`, `codec` |
| `packprune-report` | client cost (atlas GPU and RAM, animation, font and sound memory), `report.json`/`report.md`/`graph.json`, budgets | `pack`, `graph`, `codec` |
| `packprune-engine` | a run: `optimise`, `check`, `report`, `diff`, `self-test`, the drop-in run and its fallbacks, the self-check | every crate above |
| `packprune-cli` | the `packprune` binary: clap, logging, exit codes, the drop-in entry point | `engine`, `config` |

The four leaves know nothing of packs and are tested alone. `fuzz/` holds the cargo-fuzz targets
(not a workspace member), `tests/fixtures/` the shared small packs and vanilla stub, `vendor/` patched
OptiVorbis, saphyr-parser and zopfli. Version-dependent client facts are embedded data in
`crates/packprune-pack/data/` and `crates/packprune-sources/data/`. A client version with no rules gets the newest
ones and a warning.

## Commands

| Command | Does |
|---|---|
| `optimise <pack> -o <zip>` (alias `optimize`) | the run below; reports go to `<zip>.report/` |
| `check <pack>` | lint: missing references, orphans, broken models, budgets, and the client findings of [Client memory](#client-memory) |
| `report <pack> --out <dir>` | `report.json`, `report.md`, `graph.json` |
| `diff <a> <b>` | the oracle as a tool: what changes for the player between two packs |
| `self-test` | the graph over the client's own assets |
| `squash <settings.toml>` | the PackSquash drop-in, explicit form (see [Drop-in mode](#drop-in-mode)) |
| `schema` | prints the config JSON schema (`docs/packprune.schema.json`) |

Exit codes: 0 clean; 1 findings (lint findings, a budget exceeded, `diff` differences); 2 refused (unsafe
or invalid input, config, source or limits); 3 error (a pass failure, an oracle refusal, a self-check failure,
I/O). Logs go to stderr through `tracing` (`-v`, `-q`, `PACKPRUNE_LOG`), and results go to stdout.

## Pipeline

`packprune_engine::run::optimise` runs one pack through these steps. Each state is dropped once no later
step reads it, and a failed step writes nothing.

1. **Input.** `PackInput::open` reads a directory or a zip, and every other reader goes through it too
   (self-check, drop-in, `diff`). The pack becomes a `BTreeMap<PhysPath, Entry>`, and each entry carries its
   blake3 digest. The client jar and the launcher asset index are read in parallel into the vanilla index,
   and so are the usage sources. The output path must not be the input, inside it, or around it.
2. **Layout.** `PackMeta` reads the pack's format range and its overlay entries. A `View` is one format
   interval with its ordered layers. Inside a view, a logical path (`assets/...`) resolves to the file of the
   highest layer that has it. A view whose format the given client jar matches is *verified*: it reads as
   the jar's version in `client-rules.json`. An unverified view keeps every `minecraft:` file and every shader
   rather than guess, except a `minecraft:` file whose name is a UUID (an obfuscated name), which no client
   version ships, and reads what any version there reads (both palette folders, `#moj_import` and `#include`,
   trim overrides, base palettes, the pack's `minecraft:` atlases the jar lacks).
3. **Reference graph.** Every file is tokenized into its reference-bearing tokens (`tokenize`, a pure
   function of the bytes and the kind, memoised across runs on the content digest). Each token is then
   attached to what it names in each view: namespace, folder, shader import context. Reachability runs per
   view from the roots: vanilla paths, root kinds (item definitions, fonts, `sounds.json`, equipment, lang,
   shaders, texts, waypoint styles, and post effects where the client may be 26.3, whose server enables
   them by id) and usages. Model texture references resolve through atlas sources only, as the client draws
   them. A file reached in any view is kept.
4. **Usage sources.** Server-side data names items, models, sprites, sounds and paths that no pack file
   references. `keep` (a YAML keep-list), `configs` (plugin YAML, JSON and properties files), `datapacks` and
   `nexo` turn that data into `Usage`s, which become roots. A weak usage, a name the server reads only to build pack
   files that name the target themselves, roots its file only in a view where no other root reaches it: elsewhere a
   pass may rename the file. `prune_unused` turns declared items into roots only when a source uses them. A config
   file no parser reads is scanned as text, every id-like word a quiet usage under every rule, with one warning per
   file. Past 50,000 distinct words, the file is refused. Sources never read the run's own cache or report folders.
   `--expect-report` refuses the run when this analysis differs from a report an operator reviewed.
5. **Prune.** Orphans, dead block states and unused items are dropped.
6. **Lossless passes.** These run on every path, sorted by `(stage, name)`. The framework applies each
   pass's edits in place, updates the layout and the reference index incrementally, and rewrites every
   reference that a remap names by splicing bytes. A pass never edits a reference itself. If any pass changed
   something, the pack is re-pruned and the **strict oracle** compares the pruned pack with the result. One
   differing key refuses the run (`RunError::NotEquivalent`, exit 3).
7. **Lossy passes.** These run only when the profile enables them, each on its globs, after every lossless
   pass. Each glob is matched against the file's input path, followed through earlier renames. Ogg selections
   are merged so that each sound is decoded and encoded once. The pack is then re-pruned, and the oracle's
   differences are reported as the measured loss, never as a refusal.
8. **File optimisers.** Lossless optimisers run per file, in parallel, through the content cache, with
   options from the profile's per-glob overrides. Then the lossy optimisers run on their globs. Each optimiser
   checks its own output on the canonical form of its kind (pixels, PCM, JSON tokens, GLSL tokens, properties
   entries, NBT payload). Client quirks come from the formats of the views that show the file.
9. **Write.** Entries are compressed in parallel, through the cache, and the zip is staged beside the
   output.
10. **Read-back.** The staged zip is read again through `PackInput`. Three checks run at once:
    - the **self-check** analyses the written pack again: no file still removable, no reference or sprite newly
      broken, no file newly unreadable, and every path with the exact bytes the writer was given;
    - the **oracle on the zip** compares the pack the optimisers were given with what the lossless optimisers
      made of it, and any difference refuses the run. A second comparison across the lossy optimisers
      reports their loss;
    - the client **cost** of the output is computed.
11. **Report and publish.** Budgets are checked. The report files are written first: `report.json`,
    `report.md`, `graph.json`, `passes.json` and `run.json`. Then the zip is renamed over the output. The token
    and oracle memos are saved, and the cache is evicted down to `cache.max_bytes`.

## Oracle

`packprune-oracle` decides whether two packs are the same for the player. In every view that either pack
declares (the formats where either pack's overlays change, and the jar's own, as `PackMeta::views` splits them),
it enumerates keys and resolves each one, pack over vanilla, to a descriptor. `item`, `blockstate`
and `equipment` keys resolve to baked models: parent chain, elements, display, texture slots, per-face texels
by animation frame, tint and cull. The other keys are `model` (a model a source names), `font` and `glyph`,
`sound` (files as decoded audio), `sprite` (pixels), `file` (a file read by path, compared by what its reader
keeps: pixels, samples, lang entries, GLSL tokens, JSON tokens or bytes; a post effect with the pixels its passes
sample), `pack icon` and `pack description`.
Each view resolves as its client reads it: the jar's version in a verified view, every version of
`client-rules.json` in an unverified one (palette folders, trim overrides, base palettes, element shading).

Renames compare under their new names through `Remap`. Only a 128-bit digest per key and view is kept, and
differing keys are resolved again so the difference can be located (the first 50 are located). The cross-run
memo (`oracle::memo`) is keyed on the resolution's queries, including lookups that found nothing, and on its
view's format, whether that view's client is the jar's, and the vanilla client. A digest is reused only when
every query gives the same answer in the new pack.

## Client memory

`packprune_report::cost` models what the 26.2 client allocates for the pack stacked over its jar, in the view of
the jar's format. `run.json` holds it under `cost`, and `report.md` sums it. Each atlas (`atlases[]`) has:

| Field | What the client holds |
|---|---|
| `gpu` | the atlas texture over its mip levels, with the default texture filtering (not anisotropic) |
| `anisotropic` | the same texture with Texture Filtering set to Anisotropic, per Anisotropic Filtering `level` (2, 4 by default, 8): `Stitcher` pads each sprite by `(1 << mip) << clamp(bit - 1, 0, 4)`, so 2x pads as much as no anisotropy. `gpu` is `null` when the atlas fits no 16384 px texture, and the client then fails to load the pack |
| `decoded` | native RAM of the decoded sprite images and their mip levels, which the atlas keeps until the next resource reload |
| `animation_gpu` | one GPU texture per distinct frame an animated sprite plays, over the atlas's mip levels |
| `animated`, `interpolated` | sprites with more than one frame, and those with `interpolate`, which are redrawn into the atlas every tick |
| `mip_limits` | sprites whose size lowers the atlas's mip level: `SpriteLoader` takes the lowest power of two dividing every sprite's width and height, so one 165 px sprite drops the blocks atlas from 4 levels to none, vanilla blocks included. Each has the `level` it allows and the level the atlas gets once no sprite is at that level (`without`) |

Fonts stack as `FontManager` loads them: each font id of the pack and of the jar, the pack's providers before the
jar's, and each sheet the pack's PNG else the jar's. A vanilla font whose sheet the pack replaces is counted at the
pack's size. The asset index's `include/unifont.json` (Unifont, a `unihex` provider whose glyphs are drawn on
demand) is not read: the model takes the jar's, which is empty. Sounds stack as `SoundManager` registers them:
vanilla's events, from the asset index's `sounds.json` when its objects are beside it, then the pack's, where
`replace` drops vanilla's sounds of an event. A pack `.ogg` counts when an event plays it, so one that replaces a vanilla sound counts with vanilla's
`stream` flag. `sounds.unplayable` lists the pack sounds an event plays that have more than 2 channels:
`OpenAlUtil.audioFormatToOpenAl` throws for them, so the client never plays them.

`mip_limits` and `sounds.unplayable` are findings: `check` and `report` list them, and `report.md` under "Client
findings". Like the other findings, they set exit code 1 only when the pack declares a view at the jar's format.

## Passes

The registry is `packprune_passes::passes()` (graph passes) and `packprune_passes::optimisers()` (file
optimisers). `passes = "lossless"` (the default) enables every lossless pass and optimiser, `disable` removes
names from that set, and a lossy pass runs only when its `lossy.<name>` table and globs exist. The stages, in
order: `Models`, `Textures`, `Fonts`, `Overlays`, `Names`, `Json`, `Lossy`.

Lossless graph passes:

| Pass | Stage | Does |
|---|---|---|
| `degenerate-faces` | Models | removes zero-area model faces, and elements left with none |
| `identical-models` | Models | keeps one of several models with identical content; references follow |
| `identity-rotations` | Models | strips zero-angle single-axis and 26.2 Euler element rotations whose vertex coordinates stay bit-identical, plus default `rescale: false` and zero Euler axes |
| `model-defaults` | Models | removes Blockbench editor keys inside elements (`name`, `color`), redundant model/face/display defaults, identical `*_lefthand` transforms, and empty item `tints: []` |
| `shared-display` | Models | moves repeated `display` blocks into shared generated parent models |
| `shared-elements` | Models | moves repeated `elements` arrays into shared generated parent models |
| `identical-sprites` | Textures | keeps one of several textures with the same pixels and `.mcmeta`; models follow |
| `identical-sounds` | Textures | keeps one of several `.ogg` sounds with identical decoded PCM; `sounds.json` follows |
| `animation-frames` | Textures | rewrites animated strips with each distinct frame once, merges consecutive repeats, and collapses 1-frame static strips |
| `uv-crop` | Textures | crops textures to the texels their model faces sample, every mip level unchanged |
| `uv-repack` | Textures | repacks disjoint model-face UV islands into a smaller mip-aligned power-of-two texture |
| `font-dedupe` | Fonts | merges bitmap font PNGs with bit-identical RGBA pixels (including RGB under alpha 0); shader-safe |
| `font-pack` | Fonts | packs same-cell/height/ascent single- and small multi-glyph bitmap providers into grid PNG sheets; shader-safe |
| `font-trim` | Fonts | trims empty transparent borders/rows from bitmap font sheets (updating `height`/`ascent`) and drops shadowed providers |
| `overlay-merge` | Overlays | removes redundant overlay copies, merges overlays, drops those left empty |
| `short-names` | Names | renames UUID-named (or with `mode = "all"`, all safe custom-namespace) models, textures and sounds to short ids in a free namespace |
| `atlas-directory` | Json | turns runs of `single` atlas sources into `directory` sources |
| `short-json` | Json | writes numbers in their shortest exact form and drops a redundant `minecraft:` from ids |
| `bloat-keys` | Json | removes the root keys of a model that Blockbench or the vanilla models write and no client reads (`credit`, `groups`, `__comment`) |
| `drop-unread` | Json | removes files no client of a declared view reads: outside the declared layers' `assets/`, hidden or system files no client can name, Blockbench projects, backups, `.jsonc` sources |

Lossless file optimisers (their names are also the override kinds in `[[profiles.<p>.override]]`):

| Optimiser | Does |
|---|---|
| `json` | strips whitespace between JSON tokens of `.json` and `.mcmeta`; every token's bytes kept |
| `png` | oxipng, output decoded and compared to the input pixels; for stb_image clients, wrong chunk CRCs are ignored and rewritten, as stb_image skips them |
| `audio` | OptiVorbis remux, and silent sounds replaced by the smallest stream of the same length; PCM compared |
| `shader` | removes GLSL comments and spaces, keeps line breaks and preprocessor lines byte for byte |
| `properties` | removes comments and blank lines; enabled only with `keep_mod_files = ["optifine"]` |
| `legacy_lang` | removes comment and blank lines, and the UTF-8 BOM, from legacy `.lang` files |
| `mcfunction` | removes comment and blank lines |
| `nbt` | recompresses gzip NBT with Zopfli, payload compared |

Lossy graph passes:

| Pass | Stage | Does |
|---|---|---|
| `uv-crop-particles` | Textures | `uv-crop` that also crops the textures models use as their particle |
| `uv-repack-particles` | Textures | `uv-repack` that also repacks the textures models use as their particle |
| `overlay-floor` | Overlays | drops overlay entries below `oldest_format`, and their files; `oldest_format` in the profile enables it on every path |
| `atlas-budget` | Lossy | simulates Minecraft's atlas stitcher and downscales the largest sprites until each atlas drops to the target GPU memory tier |
| `font-downscale` | Lossy | downscales oversized bitmap font sheets so glyphs pack into far fewer 256×256 GPU glyph pages |
| `prune-unnamed-sprites` | Lossy | removes atlas sprites nothing names (`single` sources, and the pack textures `directory` sources list) and reports the atlas GPU and native memory each saves |
| `texel-downscale` | Lossy | downscales textures whose tightest face exceeds `ceiling` texels per model unit |
| `stream-sounds` | Lossy | marks sounds longer than `seconds` (or above `max_pcm_bytes`) as streamed |
| `sound-mono` | Lossy | downmixes stereo sounds to mono |
| `sound-rate` | Lossy | resamples sounds above `cap` Hz |
| `ogg-transcode` | Lossy | re-encodes Ogg Vorbis at `quality`, kept only when smaller |
| `audio-to-ogg` | Lossy | converts `.aac`, `.flac`, `.m4a`, `.mp3`, `.wav` and `.wave` sounds to `.ogg`; references follow |

Lossy file optimisers:

| Optimiser | Does |
|---|---|
| `png-alpha` | rewrites the RGB of fully transparent texels (shaders can read it) |
| `png-quantize` | palette quantisation with imagequant, kept only when it beats the lossless result |
| `png-single-color` | downsizes single-colour textures and exact `k×k` nearest-neighbour upscales, keeping the mip levels the original size allowed |

Each pass checks its options at config load with the reader it runs with; `packprune schema` lists them.

## Invariants

- **Determinism.** The same input, config and packprune build give a byte-identical zip and report. Every
  collection that reaches output is a `BTreeMap`/`BTreeSet` or is sorted. `clippy-determinism.toml`, linked as
  `clippy.toml` in `packprune-zip`, `packprune-passes`, `packprune-report` and `packprune-engine`, bans
  `std::collections::HashMap` and `HashSet` there. Parallel results are gathered by key, and a pass's edits
  are applied in order, so the thread count never shows in the output. Zip entries are sorted with fixed
  times. Ogg stream serials are fixed (OptiVorbis with `randomize_stream_serials = false`, the Vorbis
  encoder through `new_with_serial`). No clock, host data or random number reaches the output.
- **Lossless by default.** The default profile enables only lossless work. Every graph change is proved
  by the strict oracle before anything is written, and every optimiser and writer change is proved on the
  zip as written, on all four channels of every texel. The framework refuses the run when a pass touches what
  it must not: it remaps a kept name or a file a shader imports by text, edits outside its scope, or
  removes, moves or renames a pinned path (named by a source or by `force_include`).
- **Lossy is opt-in and measured.** Lossy work needs an explicit `lossy.<name>` table with globs (or
  `oldest_format` for `overlay-floor`). The PackSquash settings mapping never enables it. Thresholds
  (`min_ssim`, `max_delta` for images; `max_lsd`, `min_snr` for sounds) keep the original file when they are
  exceeded, and the oracle reports what changed for the player.
- **Content-addressed cache.** Keys are `blake3(build, step, canonical options, input digests)`, where
  `build` is the blake3 of the running executable, so a rebuild never reads another build's entries. Entries
  live under `v2/<build digest>/<2 hex>/<62 hex>`, written to a temporary file and renamed. Cached steps: file
  optimiser outputs (content, path, kind, quirks, options), zip entry compression (content, class, effort),
  the vanilla index (jar digest), per-file usages of the configs source, the token memo and the oracle memo.
  Whole-pack passes always rerun. A corrupt entry is a miss, and a failed write is logged without failing
  the run. Eviction drops other builds' trees (and any legacy `v1/` tree from earlier versions) first,
  leaving in-flight temporary files alone, then evicts the current build's least-recently-written entries
  down to `cache.max_bytes` counted by on-disk allocated size (`st_blocks * 512` on Unix, 4 KiB-rounded
  length elsewhere). The location is `PACKPRUNE_CACHE`, else `[cache] dir`, else `.packprune-cache` beside
  the config; without a config or the variable, there is no cache.
- **Input limits.** Defaults: 262 144 entries, 2 GiB in total, 512 MiB per entry, and an inflated/compressed
  ratio of at most 1 000 for entries over 1 MiB, measured on the inflated bytes. Paths must be
  UTF-8, `/`-separated and relative, with no `\`, NUL, drive prefix, or `.`/`..` segment. Duplicate paths,
  encrypted entries, methods other than stored and deflate, directory entries with content, and symlinks in a
  directory input are refused. Each refusal names the entry and exits 2. `[input.limits]` raises a limit.
- **Zips as the client reads them.** A zip is read as `java.util.zip.ZipFile` (Java 25) reads it: the end
  record's size, offset and comment length, then the central directory. Fields Java never reads may hold
  anything, as "protected" packs (PackSquash's `disregard`) set them: disk numbers, entry counts, CRCs,
  declared sizes, and local headers apart from their signature and lengths. An archive Java refuses is refused.
- **Panics are bugs.** User input never panics (the fuzz targets check it); the drop-in catches a panic and
  falls back as for any failure of that step.

## Zip layouts

`zip.mode` picks the layout. `conformant` follows APPNOTE and any zip tool reads it. `lean` is the default
for `optimise`: entries with identical method, CRC, size and payload share one local record, and local
headers carry an empty name. The central directory stays complete and exact, which is all
`java.util.zip.ZipFile`, the client's reader, uses. Effort 0 stores entries, 1-254 uses libdeflate level
12, and 255 also tries Zopfli where libdeflate saves over 1 %, with fewer iterations as the entry grows. The
smallest encoding wins. ZIP64 entry counts are written, but entry sizes and offsets must stay below 4 GiB. The
writer stages `<out>.partial`, syncs it, and renames it.

## Drop-in mode

Nexo runs `<executable_path> <settings_path>` in place of PackSquash. packprune runs the drop-in when it
gets one argument that is an existing file and not a subcommand name, or through `packprune squash`. It
reads the PackSquash 0.4.1 settings file (`packprune_config::packsquash`): `pack_directory` and
`output_file_path` are the input and output, lossless options map to packprune keys, and lossy options are
reported and never applied. packprune's own config is `PACKPRUNE_CONFIG`, else `packprune.toml` beside the
executable with symlinks resolved. That config supplies what the settings cannot say: the vanilla client,
the sources, the lossy tables, the cache and `[report] dir`. Its profile overrides the mapped settings.
`zip_spec_conformance_level = "balanced"` maps to `lean` only when `zip.allow` contains `lean`. The
`java8_zip_parsing` quirk forces `conformant`.

Output lines carry the PackSquash marks Nexo logs (`!` error, `*` warning, `-` information). Once the
settings and the input are accepted, a pack always ships, and never one that packprune could not prove:

| Failure | Artefact |
|---|---|
| invalid settings, or input refused by `PackInput::open` | none, exit 2 |
| own config absent or invalid, a source refused, client jar unreadable, analysis error | the validated input, written as it is (`conformant`) |
| pass error or panic, oracle difference, optimiser error, self-check failure | the pruned pack (no pass, no optimiser), self-checked; else the original |
| write or compression error | none, exit 3 |

The report of the last run goes to `latest/` in `[report] dir` (default `reports` beside the config). Its
files are replaced by name, and nothing else in that folder is touched. See [Nexo](nexo.md) for the
setup.

## Gate

`scripts/check` is the gate. CI's `gate` job runs it on every pull request, and the required check `ci-ok`
fails unless it passes. Its steps: `cargo fmt --check`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`,
`cargo deny` (advisories, bans, licences, sources), the crate-edge check, the golden outputs of
[`tests/golden/`](../tests/golden/README.md), and the config schema drift check against
`docs/packprune.schema.json`. Pushes to `main` also run:

- `scripts/fuzz-smoke`: every target that `cargo fuzz list` names in `fuzz/`, 60 seconds each, on a pinned
  nightly;
- `scripts/determinism`: every fixture pack optimised four times, cold and warm on its own cache with
  `--threads 1` and `--threads 8`. All four runs must succeed and the zips must be byte-identical.
  `scripts/determinism <pack> <optimise args>` runs the same proof on any pack.

The `bench` workflow (pushes to `main` that touch `crates/`, `bench/` or the workflow, and `workflow_dispatch`) also
runs the corpus tests: the `#[ignore]`d tests that read a real pack, the client jar or `java`, each on every pack of
`bench/packs.tsv` with the inputs and outputs `bench/run` leaves in its work dir. Their module docs name the
variables; the `Corpus tests` step of `.github/workflows/bench.yml` sets them all. To replay it locally, run
`bench/run "$RUNNER_TEMP/bench" "$PACK"`, then that step's `run` script, with `RUNNER_TEMP` (a fresh directory per
pack: the graph test reads every zip in `out/`) and `PACK` (a slug of `bench/packs.tsv`) exported.
