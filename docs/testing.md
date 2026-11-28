# TDL Next Testing & Verification Matrix

This document summarizes the verified test suites, exact reproduction commands, opt-in live Telegram entry points, and platform verification coverage on branch `next`.

---

## 1. Test Suites Overview

### Rust Workspace Suites (`cargo test --workspace`)
Verified passing on `aarch64-apple-darwin` (`276` `#[test]` items via `cargo test --workspace -- --list` = `275` active + `1` `#[ignore]` `live_poc`, plus `1` custom `harness = false` binary executing `7` PTY checks, `0` failed):

| Crate | Coverage | Verified Count |
|---|---|---:|
| `tdl-core` | Domain state transitions, `expr` & `text/template` Go compat, proptests (chunk boundaries, bitmaps, URL/filename parsing), `SafePath`, `tdata`, export streaming | `53` (`51` unit + `2` `core_integration`) |
| `tdl-protocol` | `MediaLanePool`, `LoopbackSocksBridge`, `CdnClient`, `OriginRef`, `Takeout`, `links`, `ntp`, `chunk` invariants, tarpit timeout | `30` (`27` unit + `2` `tier5_tarpit_timeout` + `1` `#[ignore]` `live_poc`) |
| `tdl-storage` | SQLite WAL migrations, single-writer actor, `WalReadPool`, `SecretStore` (`vault.enc` / `Argon2id` / `HKDF`), `SIGKILL`/crash recovery, legacy Go `bbolt`/`file`/`.backup.tdl` | `29` (`2` unit + `7` `crash_recovery` + `7` `regression_tests` + `13` `storage_tests`) |
| `tdl-engine` | DC pool coordinator, `AdaptiveConcurrencyController`, `TransferKernel`, `BoundedDiskWriter`, `dl`/`up`/`forward`/`chat`/`auth`/`account`/`migrate`/`update`/`doctor` services, fault injection, edge-case hardening | `82` (`25` unit + `25` `kernel_integration` + `8` `account_ops_integration` + `3` `serve_stream_regression` + `12` `services_integration` + `9` `tier5_adversarial`) |
| `tdl-serve` | Loopback bind, constant-time Bearer auth, `ServeAllowlist`, `Content-Disposition` sanitization, proptests & RFC 9110 `Range`/`If-Range` streaming | `16` (`6` `serve_integration` + `10` `unit_and_proptest`) |
| `tdl-tui` | All 6 views, keybindings/mouse, CJK/ZWJ/bidi text width, resize, `NO_COLOR`/`Mono`, `TestBackend` snapshots, and `crates/tdl-tui/tests/pty_restore.rs` raw-mode panic/signal PTY checks | `16` standard (`7` unit + `7` `snapshot_tests` + `2` `engine_tui_tests`) + `1` `pty_restore` (`7` PTY checks) |
| `tdl-cli` | `clap` parse parity, exit codes, JSON/JSONL, `dl` partial-failure contract, `Viewport::Inline` progress, Linux `/proc/self/status` `VmRSS` parser, split `stdout=PIPE`/`stderr=PTY` tests, prompt EOF | `29` (`4` unit + `14` `cli_parse_tests` + `4` `inline_progress_tests` + `5` `pty_cli_tests` + `2` `tier5_prompt_eof`) |
| `tdl-testkit` | Offline MTProto 2.0 loopback TCP cluster (`MockTelegramCluster`), mock SOCKS5/HTTP/HTTPS/NTP/Update servers, `17/17` Protocol PoC scenarios, chunk framing bench | `21` (`3` `pool_contracts` + `1` `poc_chunk_bench` + `17` `protocol_poc`) |
| `benches/rust_baseline` (`tdl-bench`) | Normalized Go parity (`S1`–`S13`, `F1`–`F4`), extended workloads (`R5-1`–`R5-7`), and byte-exact SHA-256 / `206` / SQLite / `expr` sanity gate (`tdl-bench --sanity`) | `0` unit tests (`--sanity` verified) |

### Opaque-Box E2E Suite (`tests/e2e/`)
Requirement-driven `pytest` suite (`375` collected tests with `0` collection errors/warnings):
- **Tier 1 (`tier1`, `130` tests)**: Isolated happy-path coverage across core features (`>= 5` per feature).
- **Tier 2 (`tier2`, `139` tests)**: Boundary, security, and fault-injection scenarios (`SIGKILL`, disk full, tampered CDN `FileHash`, symlink/traversal, invalid HTTPS proxy cert, `FILE_REFERENCE_EXPIRED`, `FILE_MIGRATE_X`, `FLOOD_WAIT_X`).
- **Tier 3 (`tier3`, `30` tests)**: Pairwise cross-feature interaction combinations.
- **Tier 4 (`tier4`, `16` tests)**: 15 multi-step real-world workflows + Go-vs-Rust CLI parity.
- **Tier 5 (`tier5`, `28` tests)**: Edge-case and adversarial hardening (prompt EOF, PTY `SIGINT`/`SIGTERM`, tarpit timeouts, peer resolution/flood retries, negative peer IDs).
- **Harness Selftests (`selftest`, `28` tests)**: Verified **`28/28 PASS`** under `-W error`.
- **Execution status**: **`371/371` offline passing** (`343/343` `tier1`–`tier5` product tests + `28/28` `selftest`, `0` failed) and **`4/4` `live_telegram` passing** against production Telegram DCs when credentials are provided.

---

## 2. Live Telegram Tests (Opt-In)

No Telegram `API_ID`, `API_HASH`, or authenticated account session is bundled in this repository, so live Telegram network tests are skipped (`Not Run / Blocked`) in unauthenticated CI and enabled explicitly via environment variables. Both suites have been verified end-to-end against production Telegram DCs (`1/1` `live_poc` + `4/4` `live_telegram`, including cross-DC `media_only` downloads, upload to `me`, `doctor`, `chat ls`, and `forward --dry-run`):

1. **Protocol Live PoC (`crates/tdl-protocol/tests/live_poc.rs`)**:
   ```sh
   TDL_LIVE_TEST=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
     cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture
   ```
2. **E2E Live Suite (`tests/e2e/live/test_live_telegram.py`, `4` tests)**:
   ```sh
   TDL_LIVE_TESTS=1 TDL_API_ID=<id> TDL_API_HASH=<hash> \
     TDL_BIN="$PWD/target/release/tdl" \
     ./tests/e2e/run_e2e.sh -m live_telegram -v
   ```

---

## 3. Exact Reproduction Commands

```sh
# 1. Rust formatting, clippy, workspace tests, and supply-chain gates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo deny check
cargo audit

# 2. Verify tdl-engine headless boundary (zero clap/ratatui/crossterm)
cargo tree -p tdl-engine -e normal -f "{p} {f}"

# 3. Preserved Go baseline build & tests + benchmark sanity checks
go build -o /dev/null .
go list ./... | grep -v '/test' | xargs go test -v
go test ./benches/go_baseline -run TestBenchSanity
cargo run --release -p tdl-bench -- --sanity

# 4. Installer & GitHub workflow validation
bash -n scripts/install.sh && sh -n scripts/install.sh && shellcheck scripts/install.sh
pwsh -NoProfile -Command '$e=$null; [System.Management.Automation.Language.Parser]::ParseFile("scripts/install.ps1",[ref]$null,[ref]$e) > $null; if($e.Count -gt 0){$e; exit 1}'
actionlint .github/workflows/ci.yml .github/workflows/release.yml .github/workflows/docker.yml .github/workflows/docs.yml

# 5. E2E suite (selftests, full offline Tiers 1-5, and Go parity)
./tests/e2e/run_e2e.sh -m selftest -v
cargo build --bin tdl
TDL_BIN="$PWD/target/debug/tdl" ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v
```

---

## 4. Platform Verification Matrix

| Target Triple | Scope & Coverage |
|---|---|
| `aarch64-apple-darwin` | Full local + CI verification (`cargo fmt`, `cargo clippy`, `cargo test --workspace`, `cargo deny`, `cargo audit`, `go build`/`go test`, `tdl-bench --sanity`, `pty_restore`, installer smoke, `371/371` offline E2E, `4/4` live Telegram E2E, `1/1` `live_poc`, and Go parity benchmarks) |
| `x86_64-apple-darwin` | Verified in GitHub Actions CI (`ci.yml` `cross-check`) and `release.yml` |
| `x86_64-unknown-linux-gnu` | Verified in GitHub Actions CI (`ci.yml` `lint-and-policy`, `rust-test`, `cross-check`, `go-baseline`, `e2e-offline`) and `release.yml` |
| `aarch64-unknown-linux-gnu` | Verified in GitHub Actions CI (`ci.yml` `cross-check` with `gcc-aarch64-linux-gnu`) and `release.yml` |
| `x86_64-pc-windows-msvc` | Verified in GitHub Actions CI (`ci.yml` `rust-test`, `cross-check`) and `release.yml` |
