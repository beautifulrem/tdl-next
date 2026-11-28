# TDL Next Roadmap

This roadmap tracks TDL Next engineering phases on branch `next` (`beautifulrem/tdl`). The upstream Go baseline (`77cb441be6c41b71335b236155e08cc9f453477a` on `master`) remains preserved and buildable alongside the native Rust workspace.

---

## Completed Engineering Phases

| Phase | Scope | Status | Verified Artifacts |
|---|---|---|---|
| **Baseline & Workspace Foundation** | Go baseline preservation (`77cb441be6`), Go static-audit regression tests, reproducible Go baseline benchmarks (`S1`–`S13`, `F1`–`F4`), Cargo workspace root + `deny.toml` | **DONE** | `Cargo.toml`, `deny.toml`, `benches/go_baseline/`, `docs/baseline-benchmarks.md` |
| **MTProto Protocol & Testkit** | Rust MTProto backend (`grammers 0.12.0`), `tdl-protocol` (`MediaLanePool`, live `PQInnerDataDc` `media_only` DH, `LoopbackSocksBridge`, `CdnClient`, `OriginRef`, `Takeout`, `512 KiB` ceiling), `tdl-testkit` (`17/17` PoCs) | **DONE** | `crates/tdl-protocol/`, `crates/tdl-testkit/`, `docs/adr/0001-protocol-backend.md`, `docs/research.md` |
| **Core Domain & Crash-Safe Storage** | Core domain models, `expr`/`text/template` compatibility, streaming export/URL parsers, `tdata` parser, `SafePath`, SQLite WAL single-writer + `WalReadPool`, `SecretStore` (`keyring` + `0o600` vault), `LegacyMigrator` | **DONE** | `crates/tdl-core/`, `crates/tdl-storage/` |
| **Headless Transfer Engine & Range Server** | `DcPoolCoordinator`, `AdaptiveConcurrencyController`, `TransferKernel`, `BoundedDiskWriter`, `dl`/`up`/`forward`/`chat`/`auth`/`account`/`migrate`/`update`/`doctor` services + localhost Bearer-authenticated HTTP range server | **DONE** | `crates/tdl-engine/`, `crates/tdl-serve/` |
| **CLI, Inline Progress & Fullscreen TUI** | `tdl` CLI (`clap 4.6`), Go aliases + native commands, `TDL_*` envs, `dl --serve --port`, inline progress UI, `ratatui 0.30.2` 6-view TUI (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`), CJK/ZWJ/bidi text safety, PTY signal/panic restore | **DONE** | `crates/tdl-cli/`, `crates/tdl-tui/` |
| **Opaque-Box E2E & Adversarial Hardening** | Requirement-driven `pytest` suite across Tiers 1–5 + harness selftests (`375` collected: `371/371` offline passing + `4/4` live Telegram passing) | **DONE** | `tests/e2e/`, `docs/testing.md` |
| **Comparative Benchmarks & Optimization** | Normalized Rust-vs-Go parity (`S1`–`S13`, `F1`–`F4`), extended workload matrix (`R5-1`–`R5-7`), profiling & throughput/memory optimizations | **DONE** | `benches/rust_baseline/`, `docs/performance.md` |
| **Live Telegram Verification & CI/Release** | Live cross-DC `media_only` downloads, legacy `bbolt` migration, Desktop `tdata` import, `live_telegram` E2E (`4/4`) + `live_poc` (`1/1`), cross-platform CI (`ci.yml`), release workflows (`release.yml`), SHA-256 verified installers (`scripts/install.{sh,ps1}`), and documentation | **DONE** | `.github/workflows/`, `scripts/`, `README.md`, `README_zh.md`, `NOTICE`, `docs/*.md` |
