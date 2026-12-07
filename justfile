# Every check, by name. CI runs these same recipes (.github/workflows), so a
# green `just verify` locally predicts a green PR. Tools come from `nix develop`.
#
#   just verify   before every commit: formatting, lints, tests  (~1 min)
#   just ci       everything CI runs, including formal models and builds

set shell := ["bash", "-euo", "pipefail", "-c"]

published := "-p dictum -p dictum-syntax -p dictum-check -p dictum-derive"

# List recipes.
default:
    @just --list

# Before every commit.
verify: fmt lint test

# Everything CI runs.
ci: fmt lint deny conformance-go test msrv nostd wasm bench-build fuzz-build lean tla drt

# rustfmt and taplo, check only.
fmt:
    cargo fmt --all --check
    taplo fmt --check

# Apply formatting.
fmt-fix:
    cargo fmt --all
    taplo fmt

# clippy for each feature set, rustdoc, typos, workflow files.
lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo clippy --workspace --all-targets --no-default-features -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
    typos
    actionlint

# Licenses, advisories, sources.
deny:
    cargo deny check

# Unit, property, conformance (e2e), API e2e, trybuild and doc tests.
test:
    cargo nextest run --workspace --all-features --no-fail-fast
    cargo nextest run --workspace --no-default-features --no-fail-fast
    cargo test --workspace --all-features --doc
    cargo run -p dictum --example quickstart

# Lines added since BASE that put off a fix or switch off a check, and the
# script's own tests. Only added lines are read.
hatches base="origin/main":
    scripts/test-check-escape-hatches.sh
    scripts/check-escape-hatches.sh {{base}}

# Tests that are ignored where they run (CI writes this into the job summary).
pending:
    @echo "MILESTONE = $(just milestone)"
    @cargo nextest list --workspace --all-features --run-ignored only 2>/dev/null | wc -l | xargs echo "ignored tests:"

# The last completed milestone (dictum_testkit::MILESTONE), for `just fuzz`.
milestone:
    @grep -oE 'MILESTONE: u8 = [0-9]+' crates/dictum-testkit/src/lib.rs | grep -oE '[0-9]+$'

# The published crates build on the MSRV.
msrv:
    cargo +1.85.1 check {{published}} --all-features --target-dir target/msrv
    cargo +1.85.1 check -p dictum --no-default-features --target-dir target/msrv

# dictum builds without std for a bare-metal target.
nostd:
    cargo build -p dictum --no-default-features --target thumbv7em-none-eabihf
    cargo build -p dictum --no-default-features --features decimal --target thumbv7em-none-eabihf
    cargo build -p dictum --no-default-features --features tzdb --target thumbv7em-none-eabihf

# The tests on wasm32-wasip1 (a 32-bit target), run by wasmtime. Test files are read
# by the paths compiled in, so the repository is mapped into the guest at the same
# path; insta is told where the workspace is, since it cannot ask cargo. WASI has no
# threads or processes: tests run one at a time, and the ones that need a thread or a
# process (trybuild, the Lean oracle) report themselves as ignored.
wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    export CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime run --dir={{justfile_directory()}} --env INSTA_WORKSPACE_ROOT={{justfile_directory()}} --env INSTA_UPDATE=no"
    cargo test --workspace --all-features --target wasm32-wasip1 -- --test-threads=1
    cargo test --workspace --no-default-features --target wasm32-wasip1 -- --test-threads=1

# Benchmarks compile.
bench-build:
    cargo bench -p dictum --no-run

# dictum and Go's expr on the same rules and facts (docs/benchmarks.md).
bench:
    cargo bench -p dictum --bench eval
    cd crates/dictum/benches/go && go test -run TestRules -bench . -benchmem

# The conformance cases against Go's expr (tests/conformance/README.md).
conformance-go:
    cd crates/dictum/benches/go && go test -run TestConformance

# The host triple. cargo-fuzz otherwise builds for the triple it was itself built
# for, which is musl for the prebuilt binary CI installs, and ASan cannot link that.
host := `rustc -vV | sed -n 's/^host: //p'`

# Fuzz targets compile (nightly + cargo-fuzz).
fuzz-build:
    cargo +nightly fuzz build --target {{host}}

# Fuzz one target for `seconds`, if its milestone is reached.
fuzz target seconds="60":
    #!/usr/bin/env bash
    set -euo pipefail
    need=$(grep -B3 '^name = "{{target}}"' fuzz/Cargo.toml | grep -oE '^# M[0-9]+' | grep -oE '[0-9]+')
    have=$(just milestone)
    if (( have < need )); then echo "{{target}}: pending M$need (MILESTONE = $have)"; exit 0; fi
    # ASan stores the stack of every allocation, and the parser's recursion makes a new
    # stack at each depth, so full stacks grew RSS past the limit over a long run while
    # the live heap stayed under 100 MB. Eight frames still name the caller.
    export ASAN_OPTIONS="malloc_context_size=8${ASAN_OPTIONS:+:$ASAN_OPTIONS}"
    cargo +nightly fuzz run --target {{host}} {{target}} -- -max_total_time={{seconds}} -rss_limit_mb=2048

# Lean proofs and the dictum-oracle executable (a `sorry` or any warning fails the build).
lean:
    cd formal/lean && lake build

oracle := justfile_directory() / "formal/lean/.lake/build/bin/dictum-oracle"

# Differential tests against the Lean definitions: the parser against the reference
# parser, the checker against `Dictum.infer`, evaluation against `Dictum.eval`. With
# DICTUM_ORACLE set, a missing oracle fails instead of skipping.
drt: lean
    DICTUM_ORACLE={{oracle}} cargo test -p dictum-syntax --test drt
    DICTUM_ORACLE={{oracle}} cargo test -p dictum-check --test drt
    DICTUM_ORACLE={{oracle}} cargo test -p dictum --test drt_eval

# TLA+ models, the seeded mutants that must be caught, and trace validation.
tla:
    formal/tla/check.sh
