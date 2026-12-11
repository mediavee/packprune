# packprune

packprune is a Rust workspace (`crates/`) that builds the `packprune` binary. `docs/architecture.md` describes
the crates and their allowed dependency edges, the `optimise` pipeline, the passes, the invariants and the gate.

## Gates

Run `scripts/check` before opening a PR. CI runs it on every pull request, and the required check `ci-ok` fails
unless it passes. `scripts/determinism` and `scripts/fuzz-smoke` run only on pushes to main. Run them yourself
before merging a change that can alter output bytes or how input is parsed.
