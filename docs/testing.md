# Testing

How **tdl-next** (`tdln`) is tested across unit, integration, offline E2E, and opt-in live Telegram suites, matching [`.github/workflows/ci.yml`](../.github/workflows/ci.yml).

## Prerequisites

- **Rust 1.96+** with `rustfmt` and `clippy`
- **Python 3.13+** and [`uv`](https://github.com/astral-sh/uv) (`tests/e2e/run_e2e.sh` provisions from locked `tests/e2e/uv.lock`, or uses `TDLN_E2E_PYTHON` when set)
- Optional policy & script linters: [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny), `shellcheck`, `ruff`, and `actionlint`

## Full local check suite

```sh
# Formatting & Clippy (workspace, CLI feature permutations, benchmark workspace)
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings

# Rust unit/integration tests & supply-chain policy (licenses, bans, RustSec advisories)
cargo test --workspace --locked
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked
cargo deny check

# Offline E2E harness selftests & Tiers 1-5
cargo build --locked --bin tdln --bin tdl-mock-dc
TDLN_BIN="$PWD/target/debug/tdln" TDL_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc" \
  ./tests/e2e/run_e2e.sh -m selftest -v
TDLN_BIN="$PWD/target/debug/tdln" TDL_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc" \
  ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v
```

Target a single crate with `cargo test -p <crate> --locked` (for example `cargo test -p tdl-engine --locked`).

`tdl-cli`, `tdl-engine`, `tdl-serve`, `tdl-storage`, and `tdl-testkit` each aggregate their integration tests into a single `tests/integration/main.rs` binary (one `mod` file per suite) so test builds link the dependency tree once per crate instead of once per file. Harness-isolated or opt-in suites keep their own binaries: `tdl-tui/tests/pty_restore.rs` (`harness = false`), `tdl-protocol/tests/live_poc.rs` and `tarpit_timeout.rs`, and the `tdl-core`, `tdl-tui` test files.

## Rust crate suites

| Crate | Coverage focus |
|---|---|
| `tdl-core` | State transitions, `TemplateRenderer`, CJK/ZWJ/bidi display widths, property tests for chunk boundaries/bitmaps/links/filenames, `SafePath`, `tdata`, streaming export JSON. |
| `tdl-protocol` | `MediaLanePool` concurrency & foreign-DC auth, `LoopbackSocksBridge`, `CdnClient` (`FileHash` & `CdnHashCache`), `OriginRef`, Takeout, SNTP, tarpit timeouts, opt-in `live_poc`. |
| `tdl-storage` | SQLite WAL writer backoff, `WalReadPool` autocommit checks, `SecretStore` (`vault.enc` / keyring), `SIGKILL` `.part` crash recovery, `.backup.tdln` / `.backup.tdln.enc` snapshots. |
| `tdl-engine` | Adaptive concurrency, `TransferKernel`, `BoundedDiskWriter`, `.part` collision guards, cancel safety, download/upload/forward/chat/auth/update/doctor services. |
| `tdl-serve` | Loopback binding, constant-time Bearer auth, allowlists, singleflight chunk cache, RFC 9110 `Range`/`If-Range` bounds, `Content-Disposition` & `nosniff` headers. |
| `tdl-tui` | Six views, Vim/mouse input, live namespace switching, secret redaction, `NO_COLOR`/monochrome rendering, `TestBackend` snapshots, and `pty_restore` signal/panic recovery. |
| `tdl-cli` | `clap` flags/aliases, `tui`/`serve` feature gates, exit codes (`0`–`6`, `130`, `143`), JSON/JSONL contracts, `stderr` progress & TTY prompt handling. |
| `tdl-testkit` | Multi-DC `MockTelegramCluster`, `tdl-mock-dc` HTTP control server (`/v1/reset`, `/v1/net/{proxy,ntp,update}`), fault scripts, and protocol PoC suites. |

## Offline end-to-end suite (`tests/e2e`)

`tests/e2e` tests the compiled `tdln` binary as an opaque process inside isolated temporary sandboxes, driving `tdl-mock-dc` over loopback TCP and PTYs while pooling mock clusters across tests via `POST /v1/reset`.

```sh
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

| Pytest marker | Directory | Scope |
|---|---|---|
| `tier1` | `tier1/` | Happy-path contracts across login, transfers, chat export, `--serve`, backups, CLI JSON, and TUI. |
| `tier2` | `tier2/` | Boundary, security, and fault injection (`SIGKILL` resume, `ENOSPC`, tampered CDN `FileHash`, symlink/path traversal, untrusted proxy TLS, `FILE_REFERENCE_EXPIRED`, `FLOOD_WAIT`). |
| `tier3` | `tier3/` | Pairwise feature combinations (filters, templates, proxies, namespaces, Takeout). |
| `tier4` | `tier4/` | Multi-step real-world workflows and self-update/extension posture. |
| `tier5` | `tier5/` | Encrypted backup PTY signal (`SIGINT` / `SIGTERM`) terminal-state restoration. |
| `selftest` | `harness_selftest/` | Self-tests for `tdl-mock-dc` control endpoints, `tdata` builders, and PTY driver. |
| `live_telegram` | `live/` | Opt-in tests against production Telegram DCs (skipped unless enabled). |

## Live Telegram tests (opt-in)

Live suites are skipped in CI and require a dedicated test account:

```sh
# 1. Rust protocol PoC (uses singular TDLN_LIVE_TEST=1)
TDLN_LIVE_TEST=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture

# 2. End-to-end live suite (uses plural TDLN_LIVE_TESTS=1)
TDLN_LIVE_TESTS=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> \
  TDLN_LIVE_HOME=/path/to/test/home \
  TDLN_BIN="$PWD/target/release/tdln" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

Full live environment variable reference: [`tests/e2e/live/README.md`](../tests/e2e/live/README.md).

## Continuous integration

`ci.yml` runs on code changes to `main` and pull requests (`docs/**`, `*.md`, `LICENSE`, and `NOTICE` are skipped via `paths-ignore`):

| Job | Runner(s) | Checks |
|---|---|---|
| `lint-and-policy` | `ubuntu-24.04` | `cargo fmt --check`, `cargo clippy --locked -D warnings` (workspace, CLI feature subsets, `benches/rust_baseline`), `cargo-deny`, `shellcheck`, PowerShell AST parse, `stage-npm.py --self-test`, `actionlint`. |
| `rust-test` | `ubuntu-24.04`, `macos-latest`, `windows-latest` | `cargo test --workspace --locked`, plus `tdl-cli` feature-subset tests on Linux. |
| `cross-check` | `macos-latest`, `ubuntu-24.04` | `cargo check --workspace --all-targets --locked` for cross targets `x86_64-apple-darwin` and `aarch64-unknown-linux-gnu`. |
| `e2e-offline` | `ubuntu-24.04` | Parallel build of `tdln` + `tdl-mock-dc`, followed by locked `uv` pytest runs of `selftest` and offline Tiers 1–5. |
