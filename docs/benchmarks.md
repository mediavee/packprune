# Benchmarks

packprune against [PackSquash](https://github.com/ComunidadAylas/PackSquash) 0.4.1, both at their strongest
settings, on five public packs and two server packs.

## Public packs

packprune 2.2.0, [`bench` workflow](../.github/workflows/bench.yml) run
[48796484935](https://github.com/mediavee/packprune/actions/runs/48796484935): one 4-vCPU GitHub-hosted runner per
pack, one command at a time. The time is the wall clock of the whole command, zip written. Hosted runners vary in
speed from one run to the next, so compare times within a row, not across runs.

### Lossless

Conformant zip on both sides: PackSquash `zip_spec_conformance_level = 'high'`, packprune `mode = "conformant"`.

| Pack | Input | PackSquash | packprune | vs PackSquash | PackSquash time | packprune time | cached |
|---|---:|---:|---:|---:|---:|---:|---:|
| Faithful 32x | 13,116,019 | 8,020,863 | **7,978,928** | −0.52 % | 238.6 s | **47.4 s** | 0.7 s |
| Faithful 64x | 19,411,638 | fails¹ | **13,719,407** | | | 81.5 s | 0.9 s |
| Guns++ | 25,568,422 | 6,711,839 | **6,020,471** | −10.30 % | 132.3 s | **33.1 s** | 1.6 s |
| CTM Overhaul | 40,806,610 | 486,867 | **485,097** | −0.36 % | 21.8 s | **2.4 s** | 0.7 s |
| Enhanced Audio | 18,977,120 | **17,214,967** | 17,223,314 | +0.05 % | 17.3 s | **7.9 s** | 0.5 s |

### Lossy

PNG quantisation, transparent-colour clearing and Vorbis transcoding on every texture and sound, without loss
thresholds. Each tool's smallest zip layout: PackSquash `balanced`, packprune `lean`. The audio settings differ:
see [below](#where-the-gap-comes-from).

| Pack | PackSquash | packprune | vs PackSquash | PackSquash time | packprune time | cached |
|---|---:|---:|---:|---:|---:|---:|
| Faithful 32x | 5,078,016 | **4,746,523** | −6.53 % | 207.5 s | **44.8 s** | 0.8 s |
| Faithful 64x | fails¹ | **8,174,620** | | | 87.4 s | 0.9 s |
| Guns++ | fails² | **4,118,627** | | | 37.0 s | 1.9 s |
| CTM Overhaul | 446,722 | **375,749** | −15.89 % | 22.1 s | **2.2 s** | 0.7 s |
| Enhanced Audio | **8,757,004** | 9,829,616 | +12.25 % | 20.4 s | **17.3 s** | 1.0 s |

1. `background_dark.png.mcmeta: JSON error: trailing characters`.
2. `blasterpistol_shoot.ogg: Unknown or invalid channel count`.

Sizes are in bytes. *Cached* is a second packprune run on the same input with the first run's cache.

## Server packs

Two Nexo packs from production servers, pruned with their server's plugin folder (`nexo`, `configs` and
`datapacks` sources). Neither pack is public. Measured with packprune 2.0.0 on a 16-core Linux host, one run at a
time; they have not been measured again since.

| Pack | Input | PackSquash | packprune | vs PackSquash | PackSquash time | packprune time | cached |
|---|---:|---:|---:|---:|---:|---:|---:|
| Server A, lossless | 14,790,783 | 11,721,172 | **8,468,845** | −27.7 % | 98.5 s | **74.0 s** | 9.2 s |
| Server B, lossless | 7,784,827 | 5,825,949 | **4,929,429** | −15.4 % | 77.2 s | **58.4 s** | 6.5 s |
| Server A, lossy | | 9,174,963 | **6,996,835** | −23.7 % | | | |
| Server B, lossy | | 5,118,262 | **4,276,945** | −16.4 % | | | |

Same settings as the public packs, with each pack's own PackSquash options.

## Where the gap comes from

- **Pruning.** Public packs ship to everyone, so nearly every file has a use. A server pack accumulates textures,
  models and sounds that no item, glyph or config names any more: that is where most of the gap with PackSquash
  is.
- **Models.** Lossless passes drop default fields and zero-angle rotations and let models share repeated elements
  through a parent. On Guns++, a pack of detailed item models, they remove 8.4 MB of model JSON before compression.
- **Zip.** Zopfli on both sides; packprune skips it on entries libdeflate barely shrinks.
- **PNG.** Clients from 1.13 decode textures with stb_image, which ignores ancillary chunks and chunk CRCs and
  keeps the high byte of 16-bit samples: packprune drops the chunks and the low bytes, and optimises a PNG whose
  CRC is wrong.
- **Lossy audio.** PackSquash's defaults transcode at quality 0.25 (stereo) or 0.0 (mono) and resample to
  40.05 or 32 kHz. packprune's `ogg-transcode` keeps the rate at quality 0.6, so its Enhanced Audio zip is larger,
  at a higher quality.

## Reproduce

```sh
cargo build --release --locked -p packprune-cli
PACKSQUASH=/path/to/packsquash PACKPRUNE=target/release/packprune bench/run /tmp/bench
bench/summary /tmp/bench/results.tsv
```

`bench/run` downloads the packs listed in [`bench/packs.tsv`](../bench/packs.tsv), the vanilla 26.2 client and
its asset index, and checks their hashes. Settings: [`bench/packsquash/`](../bench/packsquash) and
[`bench/packprune-*.toml`](../bench). `bench/summary --svg docs/assets` redraws the README chart.
