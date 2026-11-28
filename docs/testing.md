# Testing & Verification Guide

This document describes the automated test suites, reproduction commands, opt-in live Telegram tests, and cross-platform CI coverage for **tdl-next**.

---

## 1. Rust Workspace Test Suites (`cargo test --workspace --locked`)

| Crate | Scope | Verified Tests |
|---|---|---:|
| `tdl-core` | Domain state transitions, `expr` & `text/template` compatibility, property tests (chunk boundaries, bitmaps, URL/filename parsing), `SafePath`, `tdata`, streaming export | `53` (`51` unit + `2` `core_integration`) |
| `tdl-protocol` | `MediaLanePool`, `LoopbackSocksBridge`, `CdnClient`, `OriginRef`, `Takeout`, link parsing, SNTP, chunk invariants, tarpit timeouts, opt-in `live_poc` | `30` (`27` unit + `2` `tier5_tarpit_timeout` + `1` `#[ignore]` `live_poc`) |
| `tdl-storage` | SQLite WAL migrations, single-writer actor, `WalReadPool`, `SecretStore` (`vault.enc` / `Argon2id` / `HKDF`), subprocess `SIGKILL` crash recovery, `bbolt`/`file`/`.backup.tdl` imports | `29` (`2` unit + `7` `crash_recovery` + `7` `regression_tests` + `13` `storage_tests`) |
| `tdl-engine` | DC pool coordinator, `AdaptiveConcurrencyController`, `TransferKernel`, `BoundedDiskWriter`, all application services, fault injection, edge-case hardening | `82` (`25` unit + `25` `kernel_integration` + `8` `account_ops_integration` + `3` `serve_stream_regression` + `12` `services_integration` + `9` `tier5_adversarial`) |
| `tdl-serve` | Loopback bind, constant-time Bearer auth, `ServeAllowlist`, `Content-Disposition` sanitization, property tests, RFC 9110 `Range`/`If-Range` streaming | `16` (`6` `serve_integration` + `10` `unit_and_proptest`) |
| `tdl-tui` | All 6 views, keybindings/mouse, CJK/ZWJ/bidi text width, terminal resize breakpoints, `NO_COLOR`/`Mono`, `TestBackend` snapshots, and `pty_restore` raw-mode signal/panic checks | `16` standard + `7` PTY checks |
| `tdl-cli` | `clap` flag/alias parsing, deterministic exit codes, JSON/JSONL schemas, `dl` partial-failure contract, inline progress, split `stdout=PIPE`/`stderr=PTY` tests, prompt EOF | `29` |
| `tdl-testkit` | Deterministic multi-DC MTProto 2.0 TCP cluster (`MockTelegramCluster`), mock SOCKS5/HTTP/HTTPS/NTP/Update servers, `17/17` protocol PoC scenarios | `21` |

---

## 2. Opaque-Box End-to-End Suite (`tests/e2e/`)

`tests/e2e/` contains **375** `pytest` tests exercising the compiled `tdl` binary over real loopback sockets, PTYs, and temporary sandboxes:

- **Tier 1 (`tier1`, `130` tests)**: Core feature contracts across authentication, transfers, chat operations, HTTP serving, storage, CLI, inline progress, and TUI.
- **Tier 2 (`tier2`, `139` tests)**: Boundary, security, and fault-injection scenarios (`SIGKILL` mid-download, `ENOSPC` disk full, tampered CDN `FileHash`, symlink/path traversal, untrusted HTTPS proxy certs, `FILE_REFERENCE_EXPIRED`, `FILE_MIGRATE_X`, `FLOOD_WAIT_X`).
- **Tier 3 (`tier3`, `30` tests)**: Cross-feature pairwise integration workflows.
- **Tier 4 (`tier4`, `16` tests)**: Multi-step end-to-end user scenarios and legacy Go compatibility contracts.
- **Tier 5 (`tier5`, `28` tests)**: Adversarial edge cases (closed-pipe EOF prompts, PTY `SIGINT`/`SIGTERM` termios restoration, TCP tarpit timeouts, negative peer IDs, metadata RPC flood retries).
- **Harness Selftests (`selftest`, `28` tests)**: Self-verification of mock MTProto, proxy/update servers, pure-Python `bbolt`/`tdata` builders, and PTY drivers.
- **Live Telegram Suite (`live_telegram`, `4` tests)**: Opt-in production Telegram E2E verification.

---

## 3. Running Offline & Live Suites Locally

### Offline Quality Gates

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo deny check
cargo audit

cargo build --locked --bin tdl
./tests/e2e/run_e2e.sh -m selftest -v
TDL_BIN="$PWD/target/debug/tdl" ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v
```

### Opt-In Live Telegram Suites

Live network tests are skipped by default in unauthenticated CI and enabled explicitly with credentials in an isolated sandbox:

```sh
# 1. Protocol live PoC (DC config + QR login token; optional TDL_LIVE_LINK + TDL_LIVE_SESSION_JSON)
TDL_LIVE_TEST=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
  cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture

# 2. End-to-end live suite (doctor, account ls, chat ls, upload to Saved Messages, cross-DC download, forward --dry-run)
TDL_LIVE_TESTS=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
  TDL_LIVE_HOME=/path/to/isolated/home \
  TDL_LIVE_DL_URL=https://t.me/telegram/458 \
  TDL_LIVE_FORWARD_FROM=https://t.me/telegram/458 \
  TDL_BIN="$PWD/target/release/tdl" \
  ./tests/e2e/run_e2e.sh -m live_telegram -v
```

---

## 4. Continuous Integration Matrix (`.github/workflows/ci.yml`)

Every push and pull request on `main` runs:

1. **Lint & Supply-Chain Policy** (`ubuntu-24.04`): `rustfmt`, `clippy --all-targets -D warnings`, `cargo-deny`, `cargo-audit`, `install.sh` (`sh`/`bash`/`shellcheck`), `install.ps1` PowerShell AST parser, `stage-npm.py --self-test`, and `actionlint`.
2. **Workspace Tests** (`ubuntu-24.04`, `macos-latest`, `windows-latest`): Full `cargo test --workspace --locked`.
3. **Target Cross-Checks**: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`.
4. **E2E Offline Suite** (`ubuntu-24.04`): `28` harness selftests + `343` Tiers 1–5 product E2E tests (`371/371`).
