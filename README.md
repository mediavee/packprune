<p align="center">
  <img src="docs/assets/logo.svg" width="120" alt="">
</p>

<h1 align="center">packprune</h1>

<p align="center"><b>Smaller Minecraft Java resource packs that look and sound the same.</b></p>

<p align="center">
  <a href="https://github.com/mediavee/packprune/actions/workflows/ci.yml"><img src="https://github.com/mediavee/packprune/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/mediavee/packprune/releases/latest"><img src="https://img.shields.io/github/v/release/mediavee/packprune" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#results">Results</a> ·
  <a href="docs/nexo.md">Nexo</a> ·
  <a href="#documentation">Docs</a>
</p>

packprune optimises a resource pack before you ship it. It drops the files no client loads, rewrites the rest
into fewer bytes, then reads the result the way the Minecraft client does and stops if a player would see or hear
a difference. On a server, it also reads your plugin configs, Nexo and data packs, so it can remove the textures,
models and sounds nothing names any more.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-dark.svg">
    <img src="docs/assets/bench-light.svg" width="720" alt="Faithful 32x, lossless: PackSquash 238.6 s, packprune 47.4 s, packprune cached 0.7 s">
  </picture>
</p>

<p align="center"><i>Faithful 32x, lossless, both tools at their strongest settings (<a href="docs/benchmarks.md">benchmarks</a>).</i></p>

- **Lossless by default, and checked.** Every change is compared with the input as the client decodes it.
- **Lossy only where you ask**, on the files you pick, with quality thresholds: PNG quantisation, downscaling,
  Vorbis transcoding.
- **Fast.** 2 to 9× faster than PackSquash on a first run of the benchmark packs, and under 2 s from the cache
  when nothing changed.
- **Reproducible.** Same input, same zip, byte for byte, whatever the thread count.
- **Drop-in for PackSquash** in Nexo: change one path.

## Install

Download the binary for Linux, macOS or Windows from the
[latest release](https://github.com/mediavee/packprune/releases/latest) and check it against `SHA256SUMS`
([how](docs/install.md)). Or build it with Rust 1.99 or later:

```sh
cargo install --locked --git https://github.com/mediavee/packprune packprune-cli
```

## Quick start

```sh
packprune optimise ./pack -o pack.zip --client-jar client-26.2.jar
packprune check ./pack --client-jar client-26.2.jar          # missing references, orphans, budgets
packprune diff ./pack pack.zip --client-jar client-26.2.jar  # what changes for the player
```

The pack is a folder or a zip, and `--client-jar` is the vanilla client jar of its Minecraft version. Lossy
passes, server sources and budgets go in a [`packprune.toml`](docs/configuration.md).

> [!NOTE]
> `optimise` writes the smallest zip layout, `lean`, by default. Minecraft loads it, but `unzip`, 7-Zip and
> Python refuse it. Set `zip = { mode = "conformant" }` in the profile when another tool reads the zip
> ([zip layout](docs/configuration.md#zip-layout)).

Each run ends with what it kept, what it changed and the check, here on Guns++ (trimmed):

```text
kept 948 files, 13505120 B: guns.zip (sha1 8116218d9f6a0ed95a64c992048c53cf4b8557cc, 6020471 B)
dropped 2 files, 12839 B
pass shared-elements (lossless): 182 files changed, -6597716 B raw, 1543 -> 1601 files; 58 elements parents added; …
pass drop-unread (lossless): 643 files changed, -892455 B raw, 1591 -> 948 files; 643 files no client reads dropped; …
oracle: 1 views, 1223 keys, the same for the player (2255 ms)
self-check: nothing left to drop, nothing newly broken; …
```

## Results

Zip size in MB against PackSquash 0.4.1 on public packs, both tools at their strongest settings: a conformant zip
without loss, each tool's smallest zip layout with loss.

| Pack | PackSquash | packprune | PackSquash lossy | packprune lossy |
|---|---:|---:|---:|---:|
| Faithful 32x | 8.02 | **7.98** | 5.08 | **4.75** |
| Faithful 64x | fails | **13.72** | fails | **8.17** |
| Guns++ | 6.71 | **6.02** | fails | **4.12** |
| CTM Overhaul | 0.487 | **0.485** | 0.45 | **0.38** |
| Enhanced Audio | **17.21** | 17.22 | **8.76** | 9.83 |

Public packs ship to everyone, so nearly every file has a use. Server packs are where pruning pays: on two
production Nexo packs pruned with their plugin folder, packprune 2.0.0 made zips 15 to 28 % smaller than
PackSquash. Method, times and how to reproduce: [benchmarks](docs/benchmarks.md).

## For scripts and agents

- `packprune <command> --help` documents every flag; `packprune schema` prints the JSON schema of `packprune.toml`.
- Exit codes: `0` success, `1` findings, a budget exceeded or a `diff` difference, `2` input or config refused,
  `3` processing failure.
- `optimise` writes `<output>.report/`: `report.md` to read, `report.json` (orphans, missing references,
  warnings), `graph.json` (why each file is kept), `passes.json` (what each pass changed, measured loss) and
  `run.json` (output, removals by reason, client memory). Read them rather than the logs.
- `--expect-report report.json` refuses a run whose inputs or removals differ from a report you reviewed.

## Documentation

- [Install](docs/install.md): release assets, checksums, building from source.
- [Nexo](docs/nexo.md): replace PackSquash in three steps, failure behaviour.
- [Configuration](docs/configuration.md): profiles, lossy passes, server sources, zip layouts, reports.
- [Benchmarks](docs/benchmarks.md): method, full tables, how to reproduce.
- [Architecture](docs/architecture.md): crates, the pipeline, every pass.

## Contributing

`scripts/check` runs the checks CI runs on every pull request. It needs `cargo-deny`, `unzip` and Perl;
[Gate](docs/architecture.md#gate) lists its steps.

## License

[GPL-3.0-or-later](LICENSE). Vendored crates in `vendor/` keep their own licences; release binaries ship with
`THIRD-PARTY-LICENSES.txt`.
