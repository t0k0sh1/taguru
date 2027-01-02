# Contributing

## Building and testing

Every change must pass the same checks CI's `check` job runs,
in order:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo nextest run --no-run --locked
scripts/test_leaves_no_scratch.sh cargo nextest run --locked
cargo test --doc --locked
```

`--all-targets` reaches the examples too (`cargo test` alone never
builds them); `-D warnings` holds the tree at its current zero-warning
baseline. `cargo nextest run --locked` runs the unit tests (lib,
server, MCP bridge), the HTTP integration tests (which spawn the real
binary on a free port), and the QA recall floor — all against the
committed `Cargo.lock`, in one parallel pool with per-test process
isolation and a stall-killing slow timeout (`.config/nextest.toml`);
plain `cargo test --locked` runs the same tests serially if you don't
have nextest installed (`cargo install cargo-nextest`). The script
around it runs the tests with an empty temp directory and fails when
they leave anything in it; the build comes first, so that nothing the
compiler writes there is mistaken for a test's. The doctest
step exists because nextest never runs doctests — the tree has none
that execute today, but the step keeps a future one from silently
dropping out of CI.

Two mutation-testing gates also watch changes: per-PR,
[.github/workflows/mutants-diff.yml](.github/workflows/mutants-diff.yml)
counts the mutants your diff generates and (within its budget) runs
them, reporting missed mutants as a sticky PR comment. A missed or
timed-out mutant fails the check: add the missing test. Bigger ground
is covered by dispatched module sweeps
([.github/workflows/mutants-sweep.yml](.github/workflows/mutants-sweep.yml)).
Running the same diff-scoped check locally before pushing turns the
CI job into confirmation — CI's own conditions are
`cargo mutants --profile=mutants --in-diff <diff> --jobs 3`; locally,
add `CARGO_INCREMENTAL=1` (the profile disables incremental for CI's
disk budget, at 4× per-mutant rebuild cost on a dev machine) and raise
`--jobs` to 4 — CI's 3 is sized for its own 4-vCPU runner
(issue #518), not a local machine.

## SDK surface parity

`taguru` ships one identical client surface in Python and TypeScript,
specified once in [sdk/spec/surface.yaml](sdk/spec/surface.yaml) and
checked mechanically so the two languages cannot drift apart:

```sh
python sdk/python/scripts/check_surface.py       # Python vs. the spec
npm run check:surface --workspace=taguru         # from sdk/: TypeScript vs. the spec
python sdk/spec/check_versions.py                # SDK package versions vs. the server's Cargo.toml
python sdk/spec/check_surface_completeness.py    # the spec vs. src/main.rs's HTTP router
```

All four run in CI ([.github/workflows/sdk.yml](.github/workflows/sdk.yml),
[.github/workflows/ci.yml](.github/workflows/ci.yml)); a change that
adds or renames a public SDK method, or a route in `fn routes()`,
updates `surface.yaml` in the same commit — or, for a route
deliberately excluded from the SDK surface, adds a reasoned entry to
`check_surface_completeness.py`'s own `ALLOWLIST`.

## Wire-contract fixtures

`http_contract: 2`/`mcp_contract: 2`'s public shape — every enveloped
HTTP response/request/error and the MCP-specific envelope, including
#216's evidence-assembly package — is pinned as golden fixtures in
[tests/fixtures/wire/](tests/fixtures/wire/), generated from a live
server and read identically by Rust, Python, and TypeScript:

```sh
TAGURU_UPDATE_WIRE_FIXTURES=1 cargo test --test http_api contract  # regenerate + Rust check
python sdk/spec/check_contract.py --check                          # fixtures <-> shapes.json
python sdk/spec/check_contract.py --base origin/main                # breaking-change guard
```

All three run in CI (`check` and the new `contract-guard` job in
[.github/workflows/ci.yml](.github/workflows/ci.yml)); a change to a
pinned shape updates the fixtures in the same commit, classified per
[tests/fixtures/wire/README.md](tests/fixtures/wire/README.md) — see
that file before regenerating.

## Running the examples

[examples/](examples/) holds library-level examples that drive
`taguru::context::Context` directly, no server required. Run them in
the order [examples/README.md](examples/README.md) suggests —
`network_retrieval` → `accurate_retrieval` → `paragraph_corpus` — with
`cargo run --example <name>`.

[examples/langchain/](examples/langchain/) is different: it exercises
the SDK packages against a real, spawned server binary and doubles as
their end-to-end smoke test (deterministic fake chat models stand in
for the LLM, so it still runs offline). CI runs every one of them
after the SDK test suites; see the `python`/`typescript` jobs in
`sdk.yml` for the exact invocation.

## Design decisions

Cross-cutting design decisions are recorded as numbered ADRs in
[adr/](adr/), alongside the evidence (fixtures, harness, results) each
decision was made on.

## Changelog

[CHANGELOG.md](CHANGELOG.md) follows [Keep a
Changelog](https://keepachangelog.com/en/1.1.0/): user-visible changes
go under `[Unreleased]`, in the matching `### Added` / `### Changed` /
`### Fixed` / `### Security` subsection, as part of the same PR that
makes the change. Note any on-disk format or response-shape change
explicitly, the way existing entries do.
[.github/workflows/release.yml](.github/workflows/release.yml) enforces
this at tag time — it fails the release outright if the version being
tagged has no `## [x.y.z]` section in CHANGELOG.md yet, so promote
`[Unreleased]` to a versioned section (and bump `Cargo.toml`) as part
of cutting the release, not after.

## Platform support

CI builds and tests on `ubuntu-latest` and `ubuntu-24.04-arm` only,
and that is what's verified. Three call sites are unix-specific:
`shutdown_signal` in [src/main.rs](src/main.rs) (SIGTERM, beside
Ctrl-C, triggers graceful shutdown), and in
[src/registry.rs](src/registry.rs), `stage_bytes` (creates private
files — e.g. the OAuth grant store — mode 0600 at open time, so no
readable window exists between create and the secret write) and
`fsync_parent_dir` (fsyncs the parent directory after an atomic
rename, for durability against power loss, not just crash safety).
Each falls back on non-unix targets behind `#[cfg(not(unix))]`: no
SIGTERM handling (Ctrl-C still works), no enforced 0600 mode, no
parent-directory fsync — the server still runs, with weaker
guarantees. macOS takes the unix code path but is not covered by CI.
Windows binaries are not published; see [README.md's "Running in
production"](README.md#running-in-production).
