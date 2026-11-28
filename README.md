# TDL Next (`beautifulrem/tdl`)

<img align="right" src="docs/assets/img/logo.png" height="240" alt="tdl logo">

> Pure-Rust Telegram Transfer Toolkit — downloader, uploader, forwarder, chat exporter, authenticated HTTP range server, and fullscreen TUI.

English | [简体中文](README_zh.md)

<p>
<img src="https://img.shields.io/badge/rust-1.96%2B%20(Edition%202024)-orange?style=flat-square" alt="Rust 1.96+ Edition 2024">
<img src="https://img.shields.io/github/license/beautifulrem/tdl?style=flat-square" alt="License: AGPL-3.0-only">
<img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl/ci.yml?branch=next&style=flat-square" alt="CI Status">
<img src="https://img.shields.io/github/v/release/beautifulrem/tdl?color=blue&style=flat-square" alt="Latest Release">
</p>

**TDL Next** is a ground-up, clean-room Rust rewrite and architectural modernization of `tdl` (`beautifulrem/tdl`, forked from `iyear/tdl` at Go baseline `77cb441be6`) licensed under `AGPL-3.0-only`. It pairs a headless-first adaptive MTProto transfer engine with a `clig.dev`-compliant CLI, bounded inline progress UI, and a 6-view `ratatui` fullscreen TUI while preserving Go `tdl` CLI compatibility and legacy data migration.

---

## Key Capabilities

- **Headless-First Rust Workspace (`crates/*`)**: Strict separation between MTProto (`tdl-protocol` / `grammers 0.12.0`), pure domain/compatibility (`tdl-core`), SQLite WAL + secrets (`tdl-storage`), transfer kernel (`tdl-engine`), HTTP range server (`tdl-serve`), fullscreen TUI (`tdl-tui`), and CLI (`tdl-cli`). `#![forbid(unsafe_code)]` across workspace crates.
- **Multi-Connection DC Lanes & Protocol Correctness**: Dedicated per-DC `MediaLanePool` sockets (`media_only` preferred, isolated `session_id`s from main RPC/updates), `AIMD` adaptive concurrency + `appConfig` queue hints, origin-tracked `FILE_REFERENCE_EXPIRED` refresh, `FILE_MIGRATE_X`, `invokeWithTakeout`, and AES-256-CTR + mandatory SHA-256 `FileHash` verification for encrypted CDNs.
- **Crash-Consistent Persistence**: Single-writer SQLite WAL (`rusqlite` bundled) with chunk-level resume bitmaps and `.part` atomic finalization (`fsync` + `SafePath` containment checks).
- **Security-by-Default**:
  - OS Keychain (`keyring`) with strict `0o600` `ChaCha20Poly1305` encrypted vault fallback (`vault.enc`, HKDF or `Argon2id` passphrase).
  - `tdl dl --serve` binds `127.0.0.1` by default, requires constant-time SHA-256 Bearer authentication, enforces a strict `(dialog_id, message_id)` allowlist, and sanitizes `Content-Disposition`.
  - Strict TLS verification (`rustls` + `rustls-native-certs`) on HTTPS proxies (`tls_verify = false` rejected).
  - Legacy Go binary extensions (`ext`) are deprecated and unsigned execution is blocked.
  - Self-update (`tdl update`) and install scripts target `beautifulrem/tdl` without requiring root/Admin and verify `tdl_checksums.txt` SHA-256 fail-closed before extraction.
- **Three Terminal Modes**:
  1. **Standard CLI**: Go-compatible flags/aliases (`dl`, `up`, `fwd`, `chat`, `login`, `backup`, `recover`, `migrate`), `--json` / `--jsonl` on `stdout`, deterministic exit codes (`0`–`6`, `130`, `143`), `NO_COLOR` / non-TTY safety, `doctor`, and shell `completion`.
  2. **Inline Progress UI**: Throttled, terminal-width-aware `stderr` progress (`--debug` diagnostics, `--disable-progress-ps`, CJK width clamping).
  3. **Fullscreen TUI (`tdl tui`)**: 6 views (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`) with Vim + arrow keys, mouse support, live resize, theme/mono modes, and panic/signal raw-mode recovery.

---

## Installation

### Prebuilt Install Scripts (SHA-256 Verified, Non-Root by Default)

**Linux & macOS (POSIX `sh`):**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl/next/scripts/install.sh | sh
```

Optional flags: `--version <TAG>`, `--dir <PATH>`, `--proxy [URL]`. Defaults to `/usr/local/bin` if root or writable, otherwise `${XDG_BIN_HOME:-$HOME/.local/bin}`.

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl/next/scripts/install.ps1 | iex
```

Supports `-Version <TAG>`, `-InstallDir <PATH>`, `-Proxy $True`, and `-ProxyUrl <URL>`. Defaults to `$Env:LOCALAPPDATA\Programs\tdl` for standard users or `$Env:ProgramFiles\tdl` when elevated.

### Build from Source (Rust `1.96+`, Edition 2024)

```sh
git clone https://github.com/beautifulrem/tdl.git
cd tdl
cargo build --release --locked --bin tdl
./target/release/tdl version
```

---

## Quick Start

```sh
# 1. Authenticate (Telegram Desktop tdata, SMS code, or QR)
tdl login -T desktop
tdl login -T code
tdl login -T qr

# 2. List chats and export message history
tdl chat ls -o table
tdl chat export -c @channel_or_id -T last -i 100 -o tdl-export.json

# 3. Download media (with optional takeout, album expansion, or HTTP range serve)
tdl dl -u https://t.me/channel/123 -d downloads --group
tdl dl -f tdl-export.json --continue --skip-same
tdl dl -u https://t.me/channel/123 --serve --port 8080

# 4. Upload or forward messages
tdl up -p ./media_dir -c me --group
tdl fwd --from tdl-export.json --to @target_chat --mode direct

# 5. Launch fullscreen TUI or inspect system health
tdl tui
tdl doctor --json
```

---

## Documentation

| Document | Description |
|---|---|
| [Architecture](docs/architecture.md) | 9-member workspace DAG (`8` crates + `tdl-bench`), `MediaLanePool`, adaptive scheduler, SQLite WAL actor, `tdl-serve` |
| [CLI Reference](docs/cli.md) | Every command, alias, flag, `TDL_*` env var, exit code, JSON/JSONL schema, inline progress |
| [Fullscreen TUI](docs/tui.md) | All 6 views, keybindings/mouse, color modes, CJK/ZWJ/bidi handling, resize & raw-mode recovery |
| [Compatibility](docs/compatibility.md) | Go `tdl` parity matrix, verified behavioral differences, `ext` deprecation posture |
| [Migration Guide](docs/migration.md) | Migrating Go `bbolt`/`file`/`data.kv`/`.backup.tdl`, `TDL_STORAGE`, `serve`, and `ext` workflows |
| [Security](docs/security.md) | `SecretStore` vault, `SafePath`, `tdl-serve` auth/allowlist, strict proxy TLS, self-update verification |
| [Testing & Verification](docs/testing.md) | Rust unit/integration/PTY suites, E2E Tiers 1–5 (`375` collected: `371` offline + `4` live verified), platform matrix |
| [Performance](docs/performance.md) | Rust-vs-Go parity (`S1`–`S13`, `F1`–`F4`), extended workload matrix, profiling, and optimizations |
| [Roadmap](docs/roadmap.md) | Completed architecture, engine, CLI/TUI, testing, and live verification milestones |
| [Protocol ADR 0001](docs/adr/0001-protocol-backend.md) | Formal selection of `grammers 0.12.0` (`MIT OR Apache-2.0`) and transport design |
| [Protocol & Ecosystem Research](docs/research.md) | `core.telegram.org` invariants, backend audit, and 25-target SPDX license survey |
| [Go Baseline Benchmarks](docs/baseline-benchmarks.md) | Reproducible Go baseline (`77cb441be6`) measurements and methodology |

---

## License & Attribution

Licensed under the [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE).
Upstream Go baseline (`iyear/tdl`, preserved on `master` at `77cb441be6c41b71335b236155e08cc9f453477a`) and third-party dependency attributions (`Lonami/grammers`, `ratatui`, etc.) are recorded in [`NOTICE`](NOTICE).
Third-party dependency licenses and advisories are continuously checked via [`deny.toml`](deny.toml) and `cargo-audit`.
Cross-platform builds and tests run across macOS, Linux, and Windows in CI ([`ci.yml`](.github/workflows/ci.yml), [`release.yml`](.github/workflows/release.yml)); live Telegram network suites are opt-in when authorized credentials are supplied.
