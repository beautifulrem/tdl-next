# Testing

This page explains how tdl-next is tested, how to run each suite locally, and what CI checks on every change. It is for contributors who want to run the same checks CI runs before opening a pull request.

There are three layers:

- Rust unit and integration tests in each workspace crate, run with `cargo test`.
- An end-to-end suite in [`tests/e2e`](../tests/e2e) that drives the compiled `tdl` binary against `tdl-mock-dc` from pytest.
- Opt-in tests against the real Telegram network, which are skipped unless you provide credentials.

## Prerequisites

- The Rust toolchain from `rust-version` in `Cargo.toml` (currently 1.96) or newer, with `rustfmt` and `clippy`.
- [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny) and [`cargo-audit`](https://github.com/rustsec/rustsec/tree/main/cargo-audit) for the supply-chain checks.
- Python 3.13 and [uv](https://github.com/astral-sh/uv) for the end-to-end suite. The runner creates its own virtual environment in `tests/e2e/.venv`. To use an existing interpreter instead, set `TDL_E2E_PYTHON=/path/to/python`; it must already have the dependencies from [`tests/e2e/pyproject.toml`](../tests/e2e/pyproject.toml).

## Running the checks

These are the same checks CI runs, in roughly the same order:

```sh
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets -- -D warnings
cargo clippy -p tdl-cli --all-features --all-targets -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings

cargo test --workspace --locked
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked
cargo test -p tdl-cli --all-features --locked

cargo deny check
cargo audit

cargo build --locked --bin tdl --bin tdl-mock-dc
./tests/e2e/run_e2e.sh -m selftest -v
TDL_BIN="$PWD/target/debug/tdl" TDL_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc" ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v
```

To run the tests for one crate, pass `-p`:

```sh
cargo test -p tdl-engine --locked
```

## Rust tests

Each crate has unit tests next to the code and integration tests under `crates/<crate>/tests/`. Several crates also use property tests.

| Crate | What the tests cover |
|---|---|
| `tdl-core` | Domain state transitions, `TemplateRenderer` filename templates, `tdl-core::text` CJK/ZWJ/bidi utilities, property tests for chunk boundaries, bitmaps and URL and filename parsing, `SafePath`, `tdata`, streaming export |
| `tdl-protocol` | `MediaLanePool` (including concurrent lane-acquisition races), `LoopbackSocksBridge`, `CdnClient`, `OriginRef`, Takeout, link parsing, SNTP, chunk invariants, tarpit timeouts, and the ignored `live_poc` test |
| `tdl-storage` | SQLite WAL migrations, the single-writer actor, `WalReadPool`, `SecretStore` (`vault.enc`, Argon2id, HKDF), crash recovery after `SIGKILL` of a subprocess, and native `.backup.tdl` / `.backup.tdl.enc` (`BackupManager`) |
| `tdl-engine` | DC pool coordinator, `AdaptiveConcurrencyController`, `TransferKernel`, `BoundedDiskWriter`, the application services, fault injection and edge cases |
| `tdl-serve` | Loopback binding, constant-time Bearer auth, `ServeAllowlist`, `Content-Disposition` sanitization, RFC 9110 `Range` and `If-Range` streaming, property tests |
| `tdl-tui` | All six views, key bindings and mouse input, shared `tdl-core::text` CJK/ZWJ/bidi width handling, resize breakpoints, `NO_COLOR` and monochrome mode, `TestBackend` snapshots, and terminal restore after signals and panics (`pty_restore`, a custom test harness) |
| `tdl-cli` | `clap` flag and alias parsing, `tui`/`serve` feature gates, exit codes, JSON and JSONL output schemas, the `dl` partial-failure contract, inline progress, split `stdout` pipe and `stderr` PTY tests, prompt EOF handling |
| `tdl-testkit` | Standalone `tdl-mock-dc` binary (sole Mock MTProto server with HTTP/JSON control API for `mock_dc_client.py`), `MockTelegramCluster`, mock SOCKS5, HTTP, HTTPS, NTP and update servers, and protocol proof-of-concept scenarios |

The tests in `tdl-cli`, `tdl-engine`, `tdl-serve` and `tdl-tui`, and the benchmarks, depend on `tdl-testkit`.

## End-to-end tests

The suite in `tests/e2e` treats `tdl` as an opaque box. Each test runs the compiled `tdl` binary in a temporary sandbox and drives `tdl-mock-dc` via `tests/e2e/harness/mock_dc_client.py` alongside mock proxy, NTP and update servers over loopback sockets and PTYs.

Run it through [`tests/e2e/run_e2e.sh`](../tests/e2e/run_e2e.sh). The script sets up the Python environment and passes its arguments to pytest, so select tests with `-m` and `-k`:

```sh
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

The suite tests `TDL_BIN` against `TDL_MOCK_DC_BIN` (falling back to `target/debug/` then `target/release/` for each binary when unset).

Tests are grouped by pytest marker:

| Marker | Directory | Tests | Scope |
|---|---|---:|---|
| `tier1` | `tier1/` | 123 | Core feature contracts: authentication, transfers, chat operations, HTTP serving, storage, CLI, inline progress and TUI |
| `tier2` | `tier2/` | 124 | Boundary, security and fault-injection cases, such as `SIGKILL` mid-download, `ENOSPC`, a tampered CDN `FileHash`, symlink and path traversal, untrusted HTTPS proxy certificates, `FILE_REFERENCE_EXPIRED`, `FILE_MIGRATE_X` and `FLOOD_WAIT_X` |
| `tier3` | `tier3/` | 29 | Pairwise combinations of features |
| `tier4` | `tier4/` | 14 | Multi-step end-to-end user scenarios |
| `tier5` | `tier5/` | 2 | `backup --encrypt` `SIGINT` and `SIGTERM` terminal state restoration in a PTY (other white-box adversarial cases such as prompt EOF, TCP tarpits and flood retries run in Rust integration suites) |
| `selftest` | `harness_selftest/` | 20 | Checks of the harness itself: `tdl-mock-dc` + `mock_dc_client.py`, proxy/NTP/update mocks, `tdata` builders, and the PTY driver |
| `live_telegram` | `live/` | 4 | Tests against the real Telegram network (see below) |

The suite has 316 tests in total. CI runs the 312 that do not need the network: the 20 harness self-tests and the 292 tests in tiers 1 to 5.

## Live Telegram tests

Tests that talk to the real Telegram network are skipped by default, because the repository has no Telegram credentials or test accounts. Run them only with a dedicated test account.

The protocol proof of concept in `tdl-protocol` fetches the DC configuration and a QR login token. It is an ignored test, enabled by `TDL_LIVE_TEST=1`:

```sh
TDL_LIVE_TEST=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture
```

If you also set `TDL_LIVE_LINK` to a message link and `TDL_LIVE_SESSION_JSON` to a saved session file, it resolves that link with the authorized session.

The end-to-end live tests run `doctor`, `account ls`, `chat ls`, a small upload to Saved Messages, an optional download, and an optional `forward --dry-run`. They are enabled by `TDL_LIVE_TESTS=1`:

```sh
TDL_LIVE_TESTS=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
  TDL_LIVE_HOME=/path/to/isolated/home \
  TDL_LIVE_DL_URL=https://t.me/telegram/458 \
  TDL_LIVE_FORWARD_FROM=https://t.me/telegram/458 \
  TDL_BIN="$PWD/target/release/tdl" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

Note that the two suites use different switches: `TDL_LIVE_TEST` for the Rust test and `TDL_LIVE_TESTS` for the end-to-end suite. The [live test README](../tests/e2e/live/README.md) lists all the variables the end-to-end live tests accept.

## Continuous integration

[`.github/workflows/ci.yml`](../.github/workflows/ci.yml) runs on every push to `main` and on every pull request against `main`:

| Job | Runner | What it runs |
|---|---|---|
| Lint & Supply-Chain Policy | `ubuntu-24.04` | `cargo fmt --check` (workspace + `benches/rust_baseline`), `cargo clippy -D warnings` (workspace, 4 `tdl-cli` feature combinations, and `benches/rust_baseline`), `cargo-deny`, `cargo audit`; syntax checks of `scripts/install.sh` (`bash -n`, `sh -n`, `shellcheck`) and `scripts/install.ps1` (PowerShell parser); `stage-npm.py --self-test`; `actionlint` on the workflows |
| Rust Test | `ubuntu-24.04`, `macos-latest`, `windows-latest` | `cargo test --workspace --locked` plus all 4 `tdl-cli` feature combinations (`--no-default-features`, `--features tui`, `--features serve`, `--all-features`) |
| Cross-Check | One job per release target | `cargo check --workspace --all-targets --locked` for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `x86_64-pc-windows-msvc` |
| E2E Offline Suite | `ubuntu-24.04` | Builds `tdl` and `tdl-mock-dc`, then runs the 20 harness self-tests and 292 tests in tiers 1 to 5. Starts after the lint job passes. |

## See also

- [Live Telegram tests](../tests/e2e/live/README.md)
- [Benchmarks](benchmarks.md)
- [Releasing](releasing.md)
- [`CONTRIBUTING.md`](../CONTRIBUTING.md)
