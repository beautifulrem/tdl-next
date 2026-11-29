<div align="center">
  <img src="docs/assets/img/logo.png" width="150" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p>Fast, resumable Telegram media transfers, chat exports, and streaming in Rust.</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="Release"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="License: AGPL-3.0-only"></a>
  </p>
  <p>
    <b>English</b> · <a href="README_zh.md">简体中文</a> · <a href="docs/README.md">Docs</a> · <a href="CHANGELOG.md">Changelog</a>
  </p>
</div>

**tdl-next** ships the **`tdln`** CLI for downloading, uploading, forwarding, streaming, and exporting Telegram media from your terminal. It is a clean-room Rust rewrite inspired by [iyear/tdl](https://github.com/iyear/tdl) and coexists side by side with legacy `tdl` using isolated paths (`~/.tdl-next`) and `TDLN_*` environment variables.

## Features

- **Parallel multi-DC transfers** — Dedicated media connections per data center with adaptive rate-limit control.
- **Crash-safe resume** — Chunk-level progress in SQLite WAL resumes interrupted downloads without re-fetching completed blocks.
- **CLI, JSON, and fullscreen TUI** — Script with `--json` / `--jsonl` and fixed exit codes, watch inline progress, or run `tdln tui`.
- **Authenticated HTTP streaming** — `tdln dl --serve` streams allowlisted media over `127.0.0.1` with byte-range seeking for `mpv` or VLC.
- **Native filters and safe templates** — Filter by extension, MIME prefix, and size; route to forum `--topic`s; format safe output filenames.
- **Hardened secret storage** — Keeps auth keys in the OS keychain or an `Argon2id` + `ChaCha20-Poly1305` vault (`vault.enc`), never in SQLite.

## Installation

**macOS and Linux** (verifies SHA-256 against `tdln_checksums.txt`; no root required):

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows (PowerShell)**:

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

**npm, pnpm, or bun** (installs `tdln` and `tdl-next` prebuilt binaries; or run `npx tdl-next`):

```sh
npm install -g tdl-next
```

**Cargo** (Rust 1.96+; pass `--no-default-features` for minimal headless builds without `tui`/`serve`):

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

**Docker**:

```sh
docker run --rm -it \
  -e TDLN_VAULT_PASSPHRASE="change-me" \
  -v "$HOME/.tdl-next:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

Prebuilt archives, provenance verification, proxies, and shell completions are covered in [docs/installation.md](docs/installation.md).

## Quick start

```sh
# 1. Authenticate (import local Telegram Desktop tdata, scan a QR code, or enter an SMS code)
tdln login -T desktop
tdln login -T qr

# 2. Download media or albums from links
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# 3. Export chat history and batch-download videos up to 500 MiB with resume
tdln chat export -c @telegram -T last -i 200 -o tdln-export.json
tdln dl -f tdln-export.json -d ./downloads --mime video/ --max-size 524288000 --continue --skip-same

# 4. Stream media to a local player without downloading the full file first
tdln dl -u https://t.me/telegram/459 --serve --port 8080

# 5. Upload a folder as photo albums, forward messages, or open the fullscreen TUI
tdln up -p ./photos -c me --photo --group
tdln fwd --from https://t.me/telegram/458 --to me
tdln tui
```

Pass `-n <namespace>` to isolate multiple accounts and run `tdln doctor` to verify connectivity and storage. See the [Quickstart](docs/quickstart.md) and [CLI Reference](docs/cli.md) for all commands and flags.

## Performance

Loopback benchmarks on Apple M4 with byte-exact SHA-256 verification (see [docs/benchmarks.md](docs/benchmarks.md) for methodology):

| Workload | `tdln` (Rust) | Legacy Go `tdl` | Peak RSS (`tdln`) |
|---|---:|---:|---:|
| 50 × 64 KiB small-file batch | 309.5 ms | 5,057.7 ms | 13.9 MiB |
| 100 MiB multi-connection download | 89.0 ms | 247.1 ms | 120.0 MiB |
| 200 state/progress writes | 26.2 ms | 1,636.1 ms | 10.4 MiB |
| 4 GiB streaming download (8,192 chunks) | 3,056.2 ms (1.34 GiB/s) | — | 23.5 MiB |
| CLI cold `--help` startup (`hyperfine`) | 4.6–12.0 ms | 19.7–34.6 ms | 8.9 MiB |

## Coming from Go `tdl`

`tdln` installs alongside `tdl` without touching `~/.tdl`, `TDL_*` variables, or `_tdl` shell completions. Onboard accounts with `tdln login -T desktop|qr|code`, and use `tdln backup` / `tdln recover` (`.backup.tdln` / `.backup.tdln.enc`) for portable snapshots. Flag mappings and intentional security differences are documented in [docs/migration.md](docs/migration.md); the historical Go source is archived on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch.

## Documentation

- **Getting started:** [Installation](docs/installation.md) · [Quickstart](docs/quickstart.md) · [Migrating from Go `tdl`](docs/migration.md)
- **Reference:** [CLI Reference](docs/cli.md) · [Fullscreen TUI](docs/tui.md) · [Filtering & Templates](docs/filtering-and-templates.md)
- **Engineering:** [Architecture](docs/architecture.md) · [ADR 0001](docs/adr/0001-protocol-backend.md) · [Security Design](docs/security.md) · [Benchmarks](docs/benchmarks.md) · [Testing](docs/testing.md) · [Releasing](docs/releasing.md)

## Contributing & Security

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. Report vulnerabilities privately via [SECURITY.md](SECURITY.md).

## Acknowledgements & License

Inspired by [iyear/tdl](https://github.com/iyear/tdl) and built with [grammers](https://codeberg.org/Lonami/grammers) and [ratatui](https://github.com/ratatui/ratatui) ([NOTICE](NOTICE)). Licensed under [AGPL-3.0-only](LICENSE).
