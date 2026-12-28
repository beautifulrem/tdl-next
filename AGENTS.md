# Repository Agent & Local Parity Guide

This file documents the exact local verification commands matching the `lint-and-policy` job in `.github/workflows/ci.yml`, along with repository-specific guardrails.

## `lint-and-policy` Local Parity Commands

Run these commands from the repository root to mirror `.github/workflows/ci.yml`:

```sh
# Rust formatting
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check

# Clippy (workspace, feature subsets, and benchmarks)
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features mcp --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings

# Feature-subset compilation checks (without --all-targets)
cargo check -p tdl-cli --locked
cargo check -p tdl-cli --no-default-features --locked
cargo check -p tdl-cli --no-default-features --features tui --locked
cargo check -p tdl-cli --no-default-features --features serve --locked
cargo check -p tdl-cli --no-default-features --features mcp --locked

# Rustdoc
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# Supply-chain & workspace-hack checks
cargo deny check
cargo hakari generate --diff

# Python E2E lint & formatting
ruff check tests/e2e
ruff format --check tests/e2e

# Benchmark report tests
python3 -m unittest discover -s benches/rust_baseline

# Install scripts, npm stager, and GitHub workflow validation
for script in scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh; do
  bash -n "$script" || exit 1
done
sh -n scripts/install.sh
shellcheck scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh
pwsh -NoProfile -Command '$e = $null; [System.Management.Automation.Language.Parser]::ParseFile("scripts/install.ps1", [ref]$null, [ref]$e) > $null; if ($e.Count -gt 0) { $e; exit 1 }'
python3 scripts/stage-npm.py --self-test
for workflow in .github/workflows/{release,npm-publish}.yml; do
  yq -e '.concurrency.queue == "max" and .concurrency.cancel-in-progress == false' "$workflow" || exit 1
done
python3 scripts/check-action-pins.py
actionlint -color .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/npm-publish.yml
```

## Pre-commit Hooks

The repository includes `.pre-commit-config.yaml` covering `cargo fmt --all -- --check`, `ruff check tests/e2e`, `ruff format --check tests/e2e`, `shellcheck`, and `cargo hakari generate --diff`:

```sh
pre-commit install
pre-commit run --all-files
```

## Important Rules & Edge Cases

- **Ruff invocation:** Do **not** pass `--config tests/e2e/pyproject.toml` when running `ruff` from the repository root. Because `tests/e2e/pyproject.toml` sets `src = ["."]`, passing `--config` resolves `.` against the repository root and triggers false `I001` import-order errors. Run `ruff check tests/e2e` and `ruff format --check tests/e2e` without `--config` (or run inside `tests/e2e`).
- **`cargo-hakari` usage:** Do **not** run `cargo hakari manage-deps`. `crates/workspace-hack` is intentionally listed as a `dev-dependency` so release binaries only build the features they need. Only run `cargo hakari generate` (to update) or `cargo hakari generate --diff` (to verify).
- **Documentation parity:** When updating any page under `docs/`, update its Chinese counterpart under `docs/zh/` as well.
- **Additional contributor rules:** Follow `CONTRIBUTING.md` (no `unsafe`, no `todo!()`/`unimplemented!()`, `#[expect(lint, reason = "...")]` instead of `#[allow(...)]`, keep `grammers` types inside `tdl-protocol`, and keep core crates free of CLI/TUI/HTTP dependencies).
