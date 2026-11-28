<div align="center">
  <img src="docs/assets/img/logo.png" width="136" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p><strong>An ultra-fast, pure-Rust Telegram transfer toolkit — CLI, authenticated HTTP range server, and fullscreen TUI.</strong></p>

  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI Status"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?include_prereleases&style=flat-square&color=blue" alt="Release"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.96%2B%20(2024)-orange?style=flat-square" alt="Rust 1.96+"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0--only-green?style=flat-square" alt="License: AGPL-3.0-only"></a>
  </p>

  <p>
    <strong>English</strong> · <a href="README_zh.md">简体中文</a> · <a href="docs/README.md">Documentation</a> · <a href="docs/migration.md">Migration Guide</a> · <a href="CHANGELOG.md">Changelog</a>
  </p>
</div>

---

**tdl-next** (invoked as `tdl`) is a standalone, ground-up Rust rewrite of the Telegram transfer toolkit. It combines an adaptive multi-connection MTProto 2.0 transfer engine with a script-friendly CLI, a throttled inline progress display, an authenticated localhost HTTP range server, and a 6-view `ratatui` fullscreen terminal UI.

## Highlights

- **Dedicated Multi-Lane MTProto Engine**: Isolates file transfers onto per-DC `MediaLanePool` TCP connections (`media_only` preferred, independent `session_id`s, `PQInnerDataDc` keyspace support) with AIMD adaptive concurrency, `FILE_REFERENCE_EXPIRED` auto-refresh, `FILE_MIGRATE_X` routing, `invokeWithTakeout`, and AES-256-CTR + SHA-256 `FileHash` verification for encrypted CDNs.
- **Chunk-Level Crash-Safe Resume**: Single-writer SQLite WAL persistence tracks 512 KiB chunk bitmaps alongside `.part` staging files (`pwrite` + `fsync` + atomic rename), recovering cleanly from network drops or `SIGKILL` without restarting large files.
- **Three Ergonomic Terminal Modes**:
  - **Headless / Script CLI**: Clean `stdout`/`stderr` separation (`clig.dev`), `--json` and `--jsonl` output, deterministic exit codes (`0`–`6`, `130`, `143`), `NO_COLOR` compliance, and shell completions.
  - **Inline Progress UI**: Bounded, flicker-free `stderr` progress bars with CJK-safe width clamping.
  - **Fullscreen TUI (`tdl tui`)**: Six interactive views (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`) with Vim keys, mouse support, live throughput sparklines, and panic-safe raw-mode restoration.
- **Security by Default**: OS Keychain integration (`keyring`) with `0o600` `Argon2id`/`ChaCha20Poly1305` encrypted vault fallback (`vault.enc`), strict `SafePath` traversal/symlink protection, strict `rustls` certificate verification on HTTPS proxies, localhost-only Bearer-authenticated `dl --serve`, and SHA-256 fail-closed self-updates.
- **Seamless Legacy Compatibility**: Preserves familiar `dl`, `up`, `fwd`, `chat`, `login`, `backup`, and `recover` workflows, `expr` filters/routers, Go `text/template` naming templates, and one-command migration from legacy Go `bbolt` / `data.kv` / `.backup.tdl` stores.

---

## Installation

### Standalone Installer (Recommended, Zero Dependencies)

Verifies SHA-256 checksums fail-closed before extraction and installs without requiring root/Administrator privileges.

**macOS & Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

> Pass `--version v0.1.0-rc.1` (or `-Version v0.1.0-rc.1` on PowerShell) to install a specific release or pre-release tag.

### npm / pnpm / bun

Installs the precompiled native binary for your platform (`darwin-arm64`, `darwin-x64`, `linux-x64-gnu`, `linux-arm64-gnu`, `win32-x64-msvc`) via `optionalDependencies` with zero compilation:

```sh
npm install -g tdl-next
# Or run directly without global install:
npx tdl-next version
```

### Cargo (Build from Source)

Requires Rust **1.96+** (Edition 2024):

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

### Docker (GHCR)

```sh
docker run --rm -it \
  -v "$HOME/.tdl:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

> `:latest` tracks the newest **stable** release. Until the first stable release ships, use a pre-release tag such as `:v0.1.0-rc.1`.

See [docs/installation.md](docs/installation.md) for checksum/provenance verification (`gh attestation verify`), proxy flags, and shell completions.

---

## Quick Start

### 1. Authenticate an Account

```sh
# Import an existing local Telegram Desktop session (read-only)
tdl login -T desktop

# Or authenticate via QR code or SMS/Telegram code
tdl login -T qr
tdl login -T code

# Manage multiple isolated account namespaces with -n / --ns
tdl -n work login -T qr
tdl account ls
```

### 2. Inspect Chats & Export History

```sh
# List dialogs (table, --json, or --jsonl)
tdl chat ls -o table

# Export the last 200 messages (or filter by time/ID/expression)
tdl chat export -c @telegram -T last -i 200 -o export.json
```

### 3. Download Media

```sh
# Download from message links (with media-group expansion and resumable .part state)
tdl dl -u https://t.me/telegram/458,https://t.me/telegram/459 -d ./downloads --group

# Batch-download from an exported JSON file with expression filtering
tdl dl -f export.json -d ./downloads --filter 'Media.Size < 500 * 1024 * 1024' --continue --skip-same

# Stream media over a localhost Bearer-authenticated HTTP Range server (for mpv / VLC / ffmpeg)
tdl dl -u https://t.me/telegram/459 --serve --port 8080
```

### 4. Upload & Forward

```sh
# Upload a directory as media albums to Saved Messages ("me")
tdl up -p ./photos -c me --photo --group

# Forward or clone messages (including protected-chat fallback when permitted)
tdl fwd --from https://t.me/telegram/458 --to me --mode direct
```

### 5. Launch the Fullscreen TUI or Run Diagnostics

```sh
tdl tui
tdl doctor --json
```

---

## Fullscreen TUI (`tdl tui`)

```text
 1:Transfers* │ 2:Queue │ 3:History │ 4:Chats │ 5:Network │ 6:Accounts          ns:default
┌─ Transfers — Active (2) ─────────────────────────────────────────────────────────────────┐
│ release_demo_4k.mp4                   50%  16/32    28.4 MiB/s ETA:02s    w:4/4          │
│ dataset_shard_02.tar.zst              18%  36/200   41.2 MiB/s ETA:04s    w:4/4          │
└──────────────────────────────────────────────────────────────────────────────────────────┘
┌─ Selected Transfer ──────────────────────────────────────────────────────────────────────┐
│ State: Running  │  8.0 MiB / 16.0 MiB  │  Dest: downloads/release_demo_4k.mp4            │
│ [████████████████████████░░░░░░░░░░░░░░░░░░░░░░░░] 50%                                   │
└──────────────────────────────────────────────────────────────────────────────────────────┘
 j/k:move  p:pause  r:resume  x:cancel  /:filter  1-6/Tab:views  t:theme  ?:help  q:quit
```

---

## Performance Snapshot

Measured on Apple M4 (`aarch64-apple-darwin`, `--release`) under isolated subprocesses with byte-exact SHA-256 verification (full methodology and 51-scenario tables in [docs/benchmarks.md](docs/benchmarks.md)):

| Workload | `tdl-next` (Rust) | Legacy Go `tdl` | Improvement |
|---|---:|---:|---|
| Bare CLI startup (`hyperfine`) | **4.6 – 12.0 ms** (`8.9 MiB` RSS) | 19.7 – 34.6 ms (`24.9 MiB` RSS) | **2x–7x faster**, **-64% RSS** |
| Small-file burst (`50 × 64 KiB` download) | **309.5 ms** (`13.9 MiB` RSS) | 5,057.7 ms (`23.7 MiB` RSS) | **16.3x faster**, **-41% RSS** |
| `100 MiB + tail` multi-lane download | **89.0 ms** (`120.0 MiB` RSS) | 247.1 ms (`244.3 MiB` RSS) | **2.8x faster**, **-51% RSS** |
| Persistence (`200` task/KV writes) | **26.2 ms** (SQLite WAL) | 1,636.1 ms (`bbolt`) | **62x faster**, **-60% RSS** |
| Large-file `4 GiB` streaming download | **1,340 MiB/s** (`23.5 MiB` Peak RSS) | — | Bounded O(1) memory footprint |
| Fullscreen TUI 100-task burst render | **0.147 ms / frame** (`0.37 ms` P95) | — | >100x faster than 60 FPS budget |

---

## Documentation

| Guide | Topics Covered |
|---|---|
| **[Documentation Hub](docs/README.md)** | Reading paths and full documentation map |
| **[Installation & Verification](docs/installation.md)** | Shell, PowerShell, npm, Cargo, Docker, provenance verification, completions |
| **[Quickstart & Recipes](docs/quickstart.md)** | End-to-end download, upload, forward, HTTP streaming, and JSON/AI automation workflows |
| **[CLI Reference](docs/cli.md)** | All commands, flags, `TDL_*` env vars, exit codes, JSON/JSONL schemas, inline progress |
| **[Fullscreen TUI Guide](docs/tui.md)** | Views `1`–`6`, Vim/mouse controls, color modes, CJK/Unicode safety |
| **[Filtering & Naming Templates](docs/filtering-and-templates.md)** | `expr` filter/router syntax (`-` introspection) and `text/template` filename functions |
| **[Migrating from Go `tdl`](docs/migration.md)** | Importing `bbolt`/`data.kv`/`.backup.tdl`, `TDL_STORAGE`, `serve` auth, `ext` posture |
| **[Compatibility Matrix](docs/compatibility.md)** | Parity guarantees, intentional security differences, and fixed legacy defects |
| **[Architecture](docs/architecture.md)** | Crate DAG, `MediaLanePool`, adaptive scheduler, SQLite WAL actor, `tdl-serve` |
| **[Security](docs/security.md)** | `SecretStore` vault, `SafePath`, strict proxy TLS, CDN `FileHash` verification |
| **[Benchmarks](docs/benchmarks.md)** | Reproducible benchmark methodology, profiling notes, and full result tables |
| **[Testing](docs/testing.md)** | Unit, property, crash-recovery, PTY, 371-test E2E, and opt-in live Telegram suites |
| **[Releasing & Packaging](docs/releasing.md)** | SemVer pre-releases/releases, GitHub Actions, GHCR, and npm publishing |

---

## Migrating from `iyear/tdl` (Go)

Already have `~/.tdl/data` (`bbolt`) or a `.backup.tdl` archive from Go `tdl`? `tdl-next` imports your existing namespaces and sessions automatically on first launch or explicitly via:

```sh
tdl migrate --storage type=bolt,path=~/.tdl/data --to sqlite --yes
```

For reference, the historical Go implementation (`77cb441b`) is archived untouched on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch. See [docs/migration.md](docs/migration.md) for details.

---

## Contributing & Security

- Contributions are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- For security vulnerabilities, please follow [SECURITY.md](SECURITY.md) rather than filing a public issue.

## License

Licensed under the [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE). Third-party open-source attributions and upstream baseline notices are documented in [NOTICE](NOTICE).
