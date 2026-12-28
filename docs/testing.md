# Testing

**English** · [简体中文](zh/testing.md)

How to run the tests of `tdln`, and what each suite covers. Apart from the [live tests](#live-tests), nothing here contacts Telegram.

- [Quick checks](#quick-checks)
- [Prerequisites](#prerequisites)
- [Full local check suite](#full-local-check-suite)
- [Rust tests](#rust-tests)
- [End-to-end tests](#end-to-end-tests)
- [Live tests](#live-tests)
- [Continuous integration](#continuous-integration)

## Quick checks

While you work on one crate:

```sh
cargo test -p tdl-engine --locked
cargo clippy -p tdl-engine --all-targets --locked -- -D warnings
cargo fmt --all
```

If you changed what a command does, also run the first tier of the [end-to-end tests](#end-to-end-tests).

## Prerequisites

- Rust 1.96 or newer, with `rustfmt` and `clippy`
- Python 3.13 or newer and [`uv`](https://github.com/astral-sh/uv), for the end-to-end tests
- `python3` in your `PATH`, for the Rust tests that use a terminal (macOS and Linux)

Only the full suite also needs [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny), [`cargo-hakari`](https://github.com/guppy-rs/guppy), [`ruff`](https://github.com/astral-sh/ruff), `shellcheck`, `yq`, PowerShell (`pwsh`), and [`actionlint`](https://github.com/rhysd/actionlint). Optional local hooks use [`pre-commit`](https://pre-commit.com/).

## Full local check suite

These are the commands of [`ci.yml`](../.github/workflows/ci.yml), grouped by job.

**`lint-and-policy`**

```sh
# Format and lints
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features mcp --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings
cargo check -p tdl-cli --locked
cargo check -p tdl-cli --no-default-features --locked
cargo check -p tdl-cli --no-default-features --features tui --locked
cargo check -p tdl-cli --no-default-features --features serve --locked
cargo check -p tdl-cli --no-default-features --features mcp --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# Licenses, sources, known vulnerabilities, and workspace-hack consistency
cargo deny check
cargo hakari generate --diff

# Python E2E lint and formatting (do not pass --config tests/e2e/pyproject.toml from repo root)
ruff check tests/e2e
ruff format --check tests/e2e

# Scripts and workflows
for script in scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh; do
  bash -n "$script" || exit 1
done
sh -n scripts/install.sh
shellcheck scripts/install.sh scripts/npm-bootstrap.sh tests/e2e/run_e2e.sh benches/rust_baseline/run_benchmarks.sh
pwsh -NoProfile -Command '$e = $null; [System.Management.Automation.Language.Parser]::ParseFile("scripts/install.ps1", [ref]$null, [ref]$e) > $null; if ($e.Count -gt 0) { $e; exit 1 }'
python3 scripts/stage-npm.py --self-test
python3 -m unittest discover -s benches/rust_baseline
for workflow in .github/workflows/{release,npm-publish}.yml; do
  yq -e '.concurrency.queue == "max" and .concurrency.cancel-in-progress == false' "$workflow" || exit 1
done
python3 scripts/check-action-pins.py
actionlint -color .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/npm-publish.yml
```

> **Note:** Do not run `cargo hakari manage-deps` (`crates/workspace-hack` is intentionally kept as a dev-dependency); only run `cargo hakari generate` or `cargo hakari generate --diff`.

**Pre-commit hooks**

The repository ships [`.pre-commit-config.yaml`](../.pre-commit-config.yaml) to run `cargo fmt --all -- --check`, `ruff check tests/e2e`, `ruff format --check tests/e2e`, `shellcheck`, and `cargo hakari generate --diff` on relevant changed files:

```sh
pre-commit install
pre-commit run --all-files
```

**`rust-test`** (the last four run only on Linux in CI)

```sh
cargo test --workspace --locked
cargo test --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked
cargo test -p tdl-cli --no-default-features --features mcp --locked
```

**`cross-check`**

Install each target first with `rustup target add <TARGET>`. For Linux on arm64, also set `CC_aarch64_unknown_linux_gnu` and `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` to `aarch64-linux-gnu-gcc`.

```sh
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo check --workspace --all-targets --locked --target aarch64-unknown-linux-gnu
```

**`e2e-offline`**

```sh
cargo build --locked --bin tdln --bin tdl-mock-dc
export TDLN_BIN="$PWD/target/debug/tdln" TDLN_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc"
./tests/e2e/run_e2e.sh -m selftest -v
./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -n auto --dist=worksteal -v
```

## Rust tests

| Crate | Main topics |
|---|---|
| `tdl-core` | Transfer states, templates, text width, safe paths, links, `tdata`, and exported lists. Property tests for chunks, links, and file names. |
| `tdl-protocol` | Media connections, sign-in to other data centers, proxies, CDN checks, Takeout, SNTP, and timeouts. |
| `tdl-storage` | Database writes under load, session keys, recovery after `SIGKILL`, and backups. |
| `tdl-engine` | Scheduling, disk writes, path conflicts, cancellation, and the service of every command. |
| `tdl-serve` | Tokens, the list of allowed messages, ranges, the cache, and headers. |
| `tdl-tui` | Views, keys and mouse, account switching, hidden secrets, snapshots, and restoring the terminal. |
| `tdl-cli` | Options, builds without `tui` or `serve`, exit codes, JSON output, progress, and prompts. |
| `tdl-testkit` | The mock servers themselves. |

Most crates build all their integration tests into one program, `tests/integration/main.rs`, because linking a program for each file is slow. Add a new file there with `mod`. Tests that need their own process stay separate, such as `pty_restore.rs` in `tdl-tui`. The Python scripts that drive the terminal are in `crates/tdl-cli/tests/pty/` and `crates/tdl-tui/tests/pty_restore.py`.

If you change how the TUI reads input, also run this test. It presses `Tab` right after a resize, which has uncovered lost keys:

```sh
./tests/e2e/run_e2e.sh tests/e2e/tier3/test_t3_12_tui_pty_ns_chats_cjk_resize.py
```

## End-to-end tests

The tests in `tests/e2e` run the finished `tdln` program against `tdl-mock-dc`, like a user would, including in a terminal.

```sh
cargo build --locked --bin tdln --bin tdl-mock-dc
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

| Marker | Scope |
|---|---|
| `tier1` | Each command in its normal use. |
| `tier2` | Limits, attacks, and failures: killed processes, full disks, damaged CDN data, path tricks, bad certificates, expired references, rate limits, and signals. |
| `tier3` | Combinations, such as filters with templates or proxies with several accounts. |
| `tier4` | Longer workflows of several commands. |
| `selftest` | The test tools themselves. |
| `live_telegram` | The [live tests](#live-tests). Skipped by default. |

`run_e2e.sh` installs the Python packages from `tests/e2e/uv.lock`. To use another Python, set `TDLN_E2E_PYTHON`.

**Which programs are tested.** `TDLN_BIN` and `TDLN_MOCK_DC_BIN` name them. Without these, the tests look in `target/debug` and then `target/release`.

**Isolation.** Every test has its own home directory. The keychain and the proxy search are off, and `TDLN_*`, proxy, color, and terminal variables of your shell are removed. A test run does not touch your accounts.

**Test data.** Tests create messages through the control server of the mock:

- Name the chat with `peer_user_id`, `peer_chat_id`, or `peer_channel_id`, because chats of different kinds can have the same number. The older `peer_id` prefers a channel.
- `POST /v1/seed/messages` replaces the history of one chat. For example, `{"peer_user_id":42,"messages":[]}` empties it.
- If the peer fields of a message contradict each other, the whole batch is rejected.
- `POST /v1/reset` restores the default test data, so that tests can share one mock server. Send `{"seed_default":false}` for an empty server.

If the test runner dies, its mock servers stop by themselves. A mock server that you start by hand runs until you stop it.

## Live tests

These tests use the real Telegram. Use a separate account that you can afford to lose. CI never runs them.

```sh
# Protocol only (TDLN_LIVE_TEST)
TDLN_LIVE_TEST=1 TDLN_API_ID=<ID> TDLN_API_HASH=<HASH> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture

# The whole program (TDLN_LIVE_TESTS, with an S)
TDLN_LIVE_TESTS=1 TDLN_API_ID=<ID> TDLN_API_HASH=<HASH> \
  TDLN_LIVE_HOME=/path/to/test/home \
  TDLN_BIN="$PWD/target/release/tdln" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

[`tests/e2e/live/README.md`](../tests/e2e/live/README.md) lists all variables.

## Continuous integration

`ci.yml` runs for all pull requests and pushes to `main`.

| Job | Runs on | Checks |
|---|---|---|
| `lint-and-policy` | Linux | Format, Clippy, rustdoc, dependencies, `cargo-hakari`, Ruff (Python E2E), scripts, and workflows |
| `rust-test` | Linux, macOS, Windows | All Rust tests. Feature subsets and benchmarks only on Linux. |
| `cross-check` | macOS, Linux | The code compiles for macOS on Intel and Linux on arm64. |
| `e2e-offline` | Linux | Self-tests, then tiers 1 to 4 in parallel |
