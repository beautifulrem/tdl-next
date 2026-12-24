# Testing

**English** · [简体中文](zh/testing.md)

How **tdl-next** (`tdln`) is tested across unit, integration, offline E2E, and opt-in live Telegram suites, matching [`.github/workflows/ci.yml`](../.github/workflows/ci.yml).

## Prerequisites

- **Rust 1.96+** with `rustfmt` and `clippy`
- **Python 3.13+** and [`uv`](https://github.com/astral-sh/uv) (`tests/e2e/run_e2e.sh` provisions from locked `tests/e2e/uv.lock`, or uses `TDLN_E2E_PYTHON` when set)
- For the policy and script checks: [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny), `shellcheck`, PowerShell (`pwsh`), and [`actionlint`](https://github.com/rhysd/actionlint)

## Full local check suite

These are the commands `ci.yml` runs, grouped by job:

```sh
# lint-and-policy: formatting, Clippy (workspace, CLI feature subsets, benchmark workspace), rustdoc
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets --locked -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets --locked -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# lint-and-policy: supply-chain policy (licenses, bans, RustSec advisories)
cargo deny check

# lint-and-policy: install scripts, npm stager, and workflows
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
actionlint -color .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/npm-publish.yml

# rust-test: workspace tests (Linux, macOS, Windows), then the tdl-cli feature subsets (Linux only)
cargo test --workspace --locked
cargo test --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked

# cross-check: needs the target installed (`rustup target add <target>`) and, for
# aarch64-unknown-linux-gnu, CC_aarch64_unknown_linux_gnu and
# CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER set to aarch64-linux-gnu-gcc
cargo check --workspace --all-targets --locked --target x86_64-apple-darwin
cargo check --workspace --all-targets --locked --target aarch64-unknown-linux-gnu

# e2e-offline: harness selftests, then Tiers 1-4
cargo build --locked --bin tdln --bin tdl-mock-dc
export TDLN_BIN="$PWD/target/debug/tdln" TDLN_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc"
./tests/e2e/run_e2e.sh -m selftest -v
./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -n auto --dist=worksteal -v
```

Target a single crate with `cargo test -p <crate> --locked` (for example `cargo test -p tdl-engine --locked`).

`tdl-cli`, `tdl-core`, `tdl-engine`, `tdl-serve`, `tdl-storage`, `tdl-testkit`, and `tdl-tui` each aggregate their integration tests into a single `tests/integration/main.rs` binary (one `mod` file per suite) so test builds link the dependency tree once per crate instead of once per file. Harness-isolated or opt-in suites keep their own binaries: `tdl-tui/tests/pty_restore.rs` (`harness = false`), and `tdl-protocol/tests/live_poc.rs` and `tarpit_timeout.rs`.

On Unix, the Rust terminal tests run `python3 -E -B` with the drivers under `crates/tdl-cli/tests/pty/` and `crates/tdl-tui/tests/pty_restore.py`. Keep `python3` on `PATH` when running these tests.

When changing terminal input handling, run `tests/e2e/run_e2e.sh tests/e2e/tier3/test_t3_12_tui_pty_ns_chats_cjk_resize.py`. The test sends Tab immediately after resizing and waits for the new view. A delay between those actions can hide a missed keystroke.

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
The harness holds a pipe open to each mock server started with `--exit-on-stdin-eof`. If the runner dies, closing the pipe shuts down the server. Standalone servers still wait for a shutdown signal by default.

When seeding a message through `POST /v1/seed/message`, use `peer_user_id`, `peer_chat_id` or `peer_channel_id` to distinguish peers with the same numeric ID. The legacy `peer_id` uses the registered peer type, preferring a channel over a basic group or user. A batch sent to `POST /v1/seed/messages` replaces one history. To clear just the user history for ID 42, send `{"peer_user_id":42,"messages":[]}`. Conflicting peer fields reject the entire batch.

`TDLN_BIN` and `TDLN_MOCK_DC_BIN` name the binaries under test; when unset, the harness uses `target/debug`, then `target/release`. Each sandbox gets its own `HOME` and XDG directories and runs `tdln` with `TDLN_DISABLE_KEYRING=1` and `TDLN_NO_SYSTEM_PROXY=1`, with the host's `TDLN_*`, proxy, color and terminal-size variables removed, so a run never touches the OS keychain and does not depend on the host's settings.

```sh
./tests/e2e/run_e2e.sh -m tier1 -v
./tests/e2e/run_e2e.sh -m tier2 -k download -v
```

| Pytest marker | Directory | Scope |
|---|---|---|
| `tier1` | `tier1/` | Happy-path contracts across login, transfers, chat export, `--serve`, backups, CLI JSON, and TUI. |
| `tier2` | `tier2/` | Boundary, security, and fault injection (`SIGKILL` resume, `ENOSPC`, tampered CDN `FileHash`, symlink/path traversal, untrusted proxy TLS, `FILE_REFERENCE_EXPIRED`, `FLOOD_WAIT`, `SIGINT`/`SIGTERM` during an encrypted `backup` prompt). |
| `tier3` | `tier3/` | Pairwise feature combinations (filters, templates, proxies, namespaces, Takeout). |
| `tier4` | `tier4/` | Multi-step real-world workflows. |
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
| `lint-and-policy` | `ubuntu-24.04` | `cargo fmt --check`, `cargo clippy --locked -D warnings` (workspace, CLI feature subsets, `benches/rust_baseline`), `cargo doc` with `-D warnings`, `cargo-deny`, `bash -n`/`sh -n`, `shellcheck`, PowerShell AST parse, benchmark report tests, `stage-npm.py --self-test`, `actionlint`. |
| `rust-test` | `ubuntu-24.04`, `macos-latest`, `windows-latest` | `cargo test --workspace --locked`, plus benchmark workspace tests and `tdl-cli` feature-subset tests on Linux. |
| `cross-check` | `macos-latest`, `ubuntu-24.04` | `cargo check --workspace --all-targets --locked` for cross targets `x86_64-apple-darwin` and `aarch64-unknown-linux-gnu`. |
| `e2e-offline` | `ubuntu-24.04` | Parallel build of `tdln` + `tdl-mock-dc`, followed by locked `uv` pytest runs of `selftest` and, with one `pytest-xdist` worker per CPU, offline Tiers 1–4. |
