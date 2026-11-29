# Changelog

All notable changes to **tdl-next** (`tdln`) are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Refused QR and SMS-code login (CLI and TUI) on namespaces that are already signed in, so no `auth.exportLoginToken` / `auth.sendCode` is ever sent over an authorized session.
- Required `y` confirmation before TUI logout (`L`), made `Enter` on the already-active namespace a no-op, and stopped TUI resume of upload/forward tasks from re-sending to Saved Messages.
- Rendered a scannable QR code with countdown and automatic polling in the TUI QR modal, showed full message IDs in the Chats media list, and derived speed/ETA for transfers owned by other processes.
- Uploaded album items via `messages.uploadMedia` before `messages.sendMultiMedia` (fixes `MEDIA_INVALID` for `up --group`), rejected unclosed/mismatched HTML in `--caption`/`--edit` with exit `2`, and persisted peers resolved during a run so `fwd --from`/`dl -f` exports resolve in later processes.
- Returned exit `130`/`143` when `dl --serve` is interrupted after startup.

## [0.1.1] - 2026-11-29

### Changed

- **Side-by-side coexistence with Go `tdl`**: Renamed the CLI binary and npm command to `tdln` (`bin`: `tdln` and `tdl-next`), moved default state to `~/.tdl-next` (`tdln.sqlite`, `vault.enc`, `tdln.transfer.lock`), prefixed all environment variables with `TDLN_*`, and updated release/export/backup filenames (`tdln_<OS>_<ARCH>`, `tdln_checksums.txt`, `tdln-export.json`, `tdln-users.json`, `.backup.tdln`, `.backup.tdln.enc`).
- **Focused native CLI and template engine**: Standardized `dl` on explicit filter flags (`--include`, `--exclude`, `--mime`, `--min-size`, `--max-size`), added `--topic` routing on `up` and `fwd` with literal Telegram HTML `--caption`/`--edit`, and scoped `--template` to safe single-helper placeholders (`.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate` with `filenamify`, `lower`, `upper`, and `{{- ... -}}`).
- **Workspace & build hardening**: Enabled thin LTO, symbol stripping, and single codegen unit in `[profile.release]`; built Linux release binaries against glibc 2.28 via `cargo-zigbuild` with GHCR `:smoke` verification; gated `tui` and `serve` behind optional `tdl-cli` Cargo features (`default = ["tui", "serve"]`); and isolated `benches/rust_baseline` as a standalone workspace.
- **Documentation & testkit consolidation**: Rewrote `README.md`, `README_zh.md`, CLI reference, user guides, and architecture/ops docs for `tdln`; unified mock MTProto, SOCKS5/HTTP(S) proxy, SNTP, and update servers in `tdl-testkit` (`tdl-mock-dc` HTTP control API) with `/v1/reset` fixture pooling and locked `uv` execution.

### Fixed

- Authorized foreign master DCs through the media connection pool before CDN `GetCdnFileHashes`, `ReuploadCdnFile`, and fallback `GetFile` calls, added LRU CDN hash caching and overlap merge, and fixed `MediaLanePool` acquire races.
- Enforced exact media ID matching on `FILE_REFERENCE_EXPIRED` refreshes, active/case-folded `.part` destination collision guards, download history deduplication, chunk bound clamping, and bounded streaming/write probes during self-update.
- Hardened SQLite WAL shutdown sequencing (close WAL readers before writer, serialize `StorageHandle::shutdown`, exit writer on flush errors, unlock `flock` before close), writer error backoff, `WalReadPool` autocommit checks, namespace-scoped peer caches, and HTTP Range singleflight caching.
- Hardened TUI namespace isolation, worker shutdown/rebind cancellation, coalesced `RefreshTasks` polling, `--no-color`/TTY/signal handling, secret redaction, and offloaded blocking I/O (2FA SRP, native certs, `SecretStore`, `tdata` inspection, export fsync) off async workers.
- Hardened CI/packaging scripts (`shellcheck`, pinned `actionlint`, WoW64 arch detection in `install.ps1`, and bounded archive extraction in `stage-npm.py`).

### Removed

- Removed legacy Go `bbolt`/`file_kv` migration (`migrate`), the embedded expression interpreter (`--filter`), and multi-function template VM helpers in favor of native SQLite WAL, `.backup.tdln` snapshots, and explicit CLI flags.

## [0.1.0] - 2026-11-28

Initial stable Rust release of **tdl-next**, replacing the archived Go codebase (`Go` branch) with an eight-crate Rust Edition 2024 workspace (`#![forbid(unsafe_code)]`).

### Added

- **MTProto & media transport (`tdl-protocol`)**: Multi-connection per-DC media pool preferring `media_only` endpoints, foreign-DC `PQInnerDataDc` authorization, CDN AES-256-CTR + SHA-256 `FileHash` verification, `OriginRef` auto-refresh, Takeout sessions, SNTP clock probing, and SOCKS5/HTTP/HTTPS proxies verified with `rustls`.
- **SQLite WAL & secret store (`tdl-storage`)**: Single-writer SQLite WAL persistence with 512 KiB chunk bitmaps, startup `.part` crash reconciliation, OS keychain + encrypted `vault.enc` (`Argon2id`/`HKDF` + `ChaCha20-Poly1305`), and zstd JSON backups.
- **Transfer engine & HTTP Range server (`tdl-engine`, `tdl-serve`)**: AIMD adaptive concurrency, per-DC `FLOOD_WAIT` cooldowns, `login` (`desktop`, `code`, `qr`), `dl`, `up`, `fwd`, `chat` (`ls`, `export`, `users`), `backup`, `recover`, `update`, `doctor`, and loopback `127.0.0.1` Bearer-authenticated Range streaming (`dl --serve`).
- **CLI & fullscreen TUI (`tdl-cli`, `tdl-tui`)**: `--json` / `--jsonl` output, deterministic exit codes (`0`–`6`, `130`, `143`), bounded stderr progress, shell completions (`bash`, `zsh`, `fish`, `powershell`, `elvish`), and a 6-view `ratatui` interface.
- **Trusted multi-channel distribution**: GitHub Releases with SHA-256 checksums and SLSA build provenance attestations, non-root POSIX `sh` and PowerShell installers, multi-arch GHCR images, and OIDC-published npm packages (`tdl-next`).
