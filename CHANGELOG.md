# Changelog

All notable changes to **tdl-next** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- Unified on `tdl-testkit` (`tdl-mock-dc` binary with HTTP/JSON control API) as the sole Mock MTProto server in the repository; `tests/e2e/` drives `tdl-mock-dc` via `tests/e2e/harness/mock_dc_client.py`.
- Simplified `tdl-core::template` (`TemplateRenderer`) to safe placeholder interpolation (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate`) with `filenamify`, `lower`, `upper`, and `{{- ... -}}` whitespace trimming; added `--topic <ID>` routing on `tdl forward` alongside `tdl up --topic`.
- Extracted native `.backup.tdl` / `.backup.tdl.enc` zstd JSON snapshot bundles into `tdl-storage/src/backup.rs` (`tdl backup` / `tdl recover`).
- Moved shared CJK/ZWJ/bidi text display utilities to `tdl-core::text` (re-exported by `tdl-tui::text`), gated `tdl-cli` `tui` and `serve` capabilities behind Cargo features (`default = ["tui", "serve"]`), and moved `benches/rust_baseline` (`tdl-bench`) into an excluded standalone Cargo workspace (`exclude = ["benches/rust_baseline"]`).

### Removed

- Removed the duplicate Python Mock MTProto server (`tests/e2e/harness/mock_mtproto.py` and `test_mock_mtproto_selftest.py`).
- Removed the Go `expr` interpreter (`crates/tdl-core/src/expr.rs`, `--filter`, `-` schema introspection, expression evaluation on `--to`/`--edit`/`--caption`) and Go `text/template` VM functions (`formatDate`, `replace`, `snakecase`, `kebabcase`, `camelcase`, `repeat`, `trim`, `substr`) in favor of native CLI filters (`--include`, `--exclude`, `--mime`, `--min-size`, `--max-size`) and literal HTML strings.
- Removed the legacy Go `bbolt`/`file_kv`/`gotd` `.backup.tdl` importer (`crates/tdl-storage/src/legacy/`) and `tdl migrate` command; `--storage` / `TDL_STORAGE` now supports only `sqlite` (`type=sqlite,path=<PATH>`).

## [0.1.0] - 2026-11-28

The first stable release. It contains everything from the release candidates below, plus:

### Changed

- npm: the `latest` dist-tag now only ever points to a stable release. Pre-releases are published under `next` (`npm install -g tdl-next@next`).
- New project logo, and rewritten README, contributing guide, security policy and documentation.
- The issue templates, code owners and npm package description now describe tdl-next instead of Go `tdl`.

## [0.1.0-rc.2] - 2026-11-28

### Changed

- The binary now reports its full pre-release version (`0.1.0-rc.2` instead of `0.1.0`), so `tdl update` can offer later release candidates.
- npm packages are published on npmjs.org: `tdl-next` plus platform packages `tdl-next-darwin-arm64`, `tdl-next-darwin-x64`, `tdl-next-linux-x64-gnu`, `tdl-next-linux-arm64-gnu`, and `tdl-next-windows-x64` (renamed from `tdl-next-win32-x64-msvc`, which npm's spam filter rejects).
- npm publishing moved to a dedicated `npm-publish.yml` workflow using npm trusted publishing (GitHub OIDC, no stored token). It builds packages from a GitHub Release's checksum-verified assets, is dispatched automatically after each `v*` release, can be run manually to backfill, skips versions already on the registry, and gives pre-releases the `latest` dist-tag while no stable version exists. `scripts/npm-bootstrap.sh` performs the one-time first publish and `npm trust` setup.

### Fixed

- `install.sh`, `install.ps1`, and `tdl update` no longer fail with HTTP 404 when only pre-releases exist: when GitHub's `/releases/latest` has no stable release, they fall back to the newest published (non-draft) pre-release. An explicit `--version` tag is never substituted.

## [0.1.0-rc.1] - 2026-11-28

### Added

- **Pure-Rust Workspace Architecture**: Ground-up Rust Edition 2024 workspace (`tdl-core`, `tdl-protocol`, `tdl-storage`, `tdl-engine`, `tdl-serve`, `tdl-tui`, `tdl-cli`, `tdl-testkit`, `tdl-bench`) with `#![forbid(unsafe_code)]`.
- **Multi-Connection MTProto Media Pool (`tdl-protocol`)**:
  - Dedicated per-DC `MediaLanePool` TCP connections (`media_only` preferred, independent `session_id`s isolated from main RPC/update traffic).
  - Live `PQInnerDataDc` (`dc = -|dc_id|`) DH handshake for foreign `media_only` DCs with automatic primary-DC fallback.
  - Encrypted CDN support (`CdnClient`) with RSA key verification against `help.getCdnConfig`, AES-256-CTR decryption, mandatory SHA-256 `FileHash` verification, and master-DC fallback.
  - `OriginRef`-driven `FILE_REFERENCE_EXPIRED` auto-refresh, `FILE_MIGRATE_X` handling, `invokeWithTakeout` session management, SNTP clock skew probing (`--ntp`), and `LoopbackSocksBridge` (`socks5://`, `socks5h://`, `http://`, `https://` with strict `rustls` verification).
- **Crash-Safe SQLite WAL Persistence & Secret Vault (`tdl-storage`)**:
  - Single-writer SQLite WAL actor + concurrent `WalReadPool` tracking 512 KiB chunk-level resume bitmaps (`ChunkBitmap`) and startup `.part` reconciliation.
  - Zero-secret SQLite split backed by OS Keychain (`keyring`) or `0o600` `Argon2id`/`HKDF` + `ChaCha20Poly1305` encrypted vault (`vault.enc`).
  - Clean-room `LegacyMigrator` supporting Go `bbolt` directories, `data.kv`, JSON `file` KV stores, `.backup.tdl`, and encrypted `.backup.tdl.enc` archives.
- **Headless Adaptive Transfer Engine (`tdl-engine`)**:
  - AIMD adaptive concurrency controller respecting `appConfig` queue limits and per-DC `FLOOD_WAIT` / `FLOOD_PREMIUM_WAIT` cooldowns.
  - Complete `download` (`dl`), `upload` (`up`), `forward` (`fwd`), `chat` (`ls`, `export`, `users`), `login` (`desktop`, `code`, `qr`), `account`, `backup`, `recover`, `migrate`, `update`, and `doctor` services, including `me`/`self` Saved Messages peer resolution.
- **Authenticated Localhost HTTP Range Server (`tdl-serve`)**:
  - Loopback-bound (`127.0.0.1`) HTTP/1.1 range server with constant-time Bearer token authentication, strict `(dialog_id, message_id)` allowlist, RFC 9110 single/multipart `Range` + `If-Range`, and `Content-Disposition` sanitization.
- **Modern CLI, Inline Progress & Fullscreen TUI (`tdl-cli`, `tdl-tui`)**:
  - `clig.dev`-compliant CLI with `--json` / `--jsonl` output, deterministic exit codes (`0`–`6`, `130`, `143`), `NO_COLOR`, and `bash`/`zsh`/`fish`/`powershell`/`elvish` completions.
  - Bounded `stderr` inline progress renderer and 6-view `ratatui` fullscreen TUI (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`) with CJK/ZWJ/bidi text safety and panic/signal raw-mode recovery.
- **Multi-Channel Packaging**:
  - Cross-platform GitHub Releases with SHA-256 `tdl_checksums.txt` and SLSA provenance attestations, non-root POSIX `sh` & PowerShell installers, multi-arch GHCR container images, and multi-platform npm `optionalDependencies` packages (`tdl-next`).

### Changed (from Legacy Go `tdl`)

- `dl --serve` binds `127.0.0.1` by default, requires `Authorization: Bearer <token>`, and restricts streaming to explicitly allowlisted messages.
- Legacy unsigned binary extensions (`tdl ext install` / `upgrade` and arbitrary subcommand execution) are deprecated and blocked for security; `ext ls` and `ext remove` remain available for inspection and cleanup.
- `TDL_STORAGE` uses flag-style spec syntax (`sqlite` or `type=bolt,path=...`) matching `--storage`.
- `-s, --size` enforces a `512 KiB` (`524288`) download chunk ceiling.
