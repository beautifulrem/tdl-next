<div align="center">
  <img src="docs/assets/img/logo.png" width="160" alt="tdl-next logo: a crab in a hard hat riding a paper plane">
  <h1>tdl-next</h1>
  <p>A fast, resumable Telegram downloader, uploader and exporter, written in Rust.</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="Latest release"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="License: AGPL-3.0-only"></a>
  </p>
  <p>
    <b>English</b> · <a href="README_zh.md">简体中文</a> · <a href="docs/README.md">Documentation</a> · <a href="CHANGELOG.md">Changelog</a>
  </p>
</div>

**tdl-next** (command: `tdl`) moves files in and out of Telegram from your terminal. It downloads media from links or exported chats, uploads files and albums, forwards messages, and exports chat history, all with resumable transfers over multiple connections. It is a ground-up Rust rewrite of [iyear/tdl](https://github.com/iyear/tdl) that keeps its familiar commands and hardens its defaults.

## Features

- **Fast transfers.** Each file is fetched over several dedicated connections per data center, with concurrency that adapts to rate limits.
- **Resume anywhere.** Progress is saved chunk by chunk, so an interrupted download continues where it stopped, even after a crash.
- **Three ways to work.** Use it in scripts with `--json` / `--jsonl` output and stable exit codes, follow progress inline, or open the full-screen terminal UI with `tdl tui`.
- **Stream before downloading.** `tdl dl --serve` exposes media over a local, token-protected HTTP server that players such as mpv and VLC can seek through.
- **Native filters and safe templates.** Filter media with `--include`, `--exclude`, `--mime`, `--min-size` and `--max-size`, route uploads and forwards to forum `--topic`s, and name files with safe placeholder templates.
- **Safe by default.** Sessions are stored in the OS keychain or an encrypted vault, downloads cannot escape their target directory, and updates are checksum-verified.
- **Familiar commands.** Keeps `dl`, `up`, `fwd`, `chat`, `login`, `backup` and `recover`, with native zstd and `Argon2id`+`ChaCha20-Poly1305` encrypted backups (`.backup.tdl` / `.backup.tdl.enc`).

## Installation

**macOS and Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

The installers verify the SHA-256 checksum before extracting and do not need root or Administrator rights. Pass `--version v0.1.0` (PowerShell: `-Version v0.1.0`) to pin a release.

**npm, pnpm or bun**

```sh
npm install -g tdl-next
```

This installs a prebuilt binary for macOS (arm64, x64), Linux (x64, arm64; glibc) or Windows (x64). To try it without installing, run `npx tdl-next`. Pre-releases are published under the `next` tag: `npm install -g tdl-next@next`.

**Cargo** (Rust 1.96 or newer)

```sh
cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked
```

> `tdl-cli` enables `default = ["tui", "serve"]`. Pass `--no-default-features` (and optionally `--features tui` or `--features serve`) for minimal headless builds.

**Docker**

```sh
docker run --rm -it \
  -v "$HOME/.tdl:/data" \
  -v "$PWD/downloads:/downloads" \
  ghcr.io/beautifulrem/tdl-next:latest doctor
```

Prebuilt archives for every platform are attached to each [GitHub release](https://github.com/beautifulrem/tdl-next/releases). The [installation guide](docs/installation.md) covers provenance verification, proxies and shell completions.

## Quick start

Log in. You can import an existing Telegram Desktop session, or sign in with a QR code:

```sh
tdl login -T desktop
tdl login -T qr
```

Download media from message links into `./downloads`:

```sh
tdl dl -u https://t.me/telegram/458 -d ./downloads --group
```

Export a chat, then download everything in it up to 500 MiB, resuming any earlier run:

```sh
tdl chat export -c @telegram -T last -i 200 -o export.json
tdl dl -f export.json -d ./downloads --max-size 524288000 --continue --skip-same
```

Upload a folder to Saved Messages as albums:

```sh
tdl up -p ./photos -c me --photo --group
```

Forward a message:

```sh
tdl fwd --from https://t.me/telegram/458 --to me
```

Add `-n <name>` to any command to keep several accounts apart, and run `tdl doctor` to check your setup. The [quickstart](docs/quickstart.md) has more recipes, and the [CLI reference](docs/cli.md) lists every command and flag.

## Terminal UI

`tdl tui` opens a full-screen view of transfers, the queue, history, chats, network status and accounts, with Vim-style keys and mouse support.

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

See the [TUI guide](docs/tui.md) for every view and key.

## Performance

Compared with the Go `tdl` it replaces, measured on an Apple M4 against a local mock server with byte-exact SHA-256 checks:

| Workload | tdl-next | Go tdl |
|---|---:|---:|
| 50 small files (64 KiB each) | 309.5 ms | 5,057.7 ms |
| 100 MiB file over multiple connections | 89.0 ms | 247.1 ms |
| 200 progress/state writes | 26.2 ms | 1,636.1 ms |

A 4 GiB download streams at about 1,340 MiB/s with a peak memory use of 23.5 MiB. Methodology and full results are in [docs/benchmarks.md](docs/benchmarks.md).

## Coming from Go `tdl`

`tdl-next` uses SQLite WAL and the OS keychain (or `vault.enc`) natively without legacy Go `bbolt`/`file_kv` stores or `tdl migrate`. To onboard an existing account, import your local Telegram Desktop session or sign in directly:

```sh
tdl login -T desktop   # or: tdl login -T qr / tdl login -T code
```

Use `tdl backup` and `tdl recover` (`.backup.tdl` / `.backup.tdl.enc`) for portable `tdl-next` snapshots. The [migration guide](docs/migration.md) covers transitioning scripts and flags, and the [compatibility notes](docs/compatibility.md) list the intentional differences. The original Go code is preserved on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch.

## Documentation

- [Installation](docs/installation.md) and [Quickstart](docs/quickstart.md)
- [CLI reference](docs/cli.md), [TUI guide](docs/tui.md), [Filters and templates](docs/filtering-and-templates.md)
- [Migration](docs/migration.md) and [Compatibility](docs/compatibility.md)
- [Architecture](docs/architecture.md), [Security design](docs/security.md), [Benchmarks](docs/benchmarks.md), [Testing](docs/testing.md), [Releasing](docs/releasing.md)

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. To report a security issue, follow [SECURITY.md](SECURITY.md) instead of disclosing it publicly.

## Acknowledgements

tdl-next builds on [iyear/tdl](https://github.com/iyear/tdl), which defined the workflows it keeps, on [grammers](https://github.com/Lonami/grammers) for MTProto, and on [ratatui](https://github.com/ratatui/ratatui) for the terminal UI. Third-party notices are in [NOTICE](NOTICE).

## License

[AGPL-3.0-only](LICENSE)
