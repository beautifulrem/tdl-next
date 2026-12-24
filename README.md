<div align="center">
  <img src="docs/assets/img/logo.png" width="120" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p><b>Fast, resumable Telegram media transfers from your terminal.</b><br>
  One binary, <code>tdln</code>, to download, upload, forward, export, and stream. A Rust rewrite of <a href="https://github.com/iyear/tdl">tdl</a>.</p>
  <p>
    <a href="https://github.com/beautifulrem/tdl-next/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/beautifulrem/tdl-next/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"></a>
    <a href="https://github.com/beautifulrem/tdl-next/releases/latest"><img src="https://img.shields.io/github/v/release/beautifulrem/tdl-next?style=flat-square&color=blue" alt="Release"></a>
    <a href="https://www.npmjs.com/package/tdl-next"><img src="https://img.shields.io/npm/v/tdl-next?style=flat-square&color=cb3837" alt="npm"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-green?style=flat-square" alt="License: AGPL-3.0-only"></a>
  </p>
  <p>
    <b>English</b> · <a href="README_zh.md">简体中文</a> · <a href="docs/README.md">Docs</a> · <a href="CHANGELOG.md">Changelog</a> · <a href="https://linux.do">LINUX DO</a>
  </p>
  <img src="docs/assets/demo/tui.gif" width="100%" alt="tdln tui: the startup banner, queueing three wallpapers from the Chats view, live progress in Transfers, the Network throughput chart, Accounts, History, and the keyboard overlay">
  <p><sub>A real <code>tdln tui</code> session, recorded against the offline mock Telegram cluster from the test suite.</sub></p>
</div>

## Highlights

- **Fast.** Every Telegram data center gets its own pool of media connections, and concurrency adapts to Telegram's rate limits.
- **Picks up where it stopped.** Progress is saved chunk by chunk. After a crash or `Ctrl+C`, run the same command again and only the missing parts are fetched.
- **Whole chats, not only links.** Export a chat, [filter](docs/filtering-and-templates.md) it by type and size, and download the result under file names you choose.
- **Stream before you download.** `tdln dl --serve` lets a player such as `mpv` play and seek through a video that is still on Telegram.
- **Made for people and scripts.** Live progress and a [fullscreen TUI](docs/tui.md) at the terminal; [JSON output, previews, and fixed exit codes](docs/automation.md) in a pipeline.
- **Careful with your account.** Session keys stay in the system keychain or an encrypted file, never in the database.

## Installation

On macOS and Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/beautifulrem/tdl-next/main/scripts/install.ps1 | iex
```

With npm (Node.js 22 or later):

```sh
npm install -g tdl-next
```

The scripts check each download against the release checksums and need no root or administrator rights. The [installation guide](docs/installation.md) covers Homebrew, Scoop, Cargo, Docker, prebuilt archives, mirrors, shell completions, and updates.

## Quick start

Sign in by scanning a QR code with your phone, then download a message by its link:

```sh
tdln login -T qr
tdln dl -u https://t.me/telegram/459
```

The file lands in `./downloads`. From there:

```sh
# Download a message with its whole album
tdln dl -u https://t.me/telegram/458 --group

# Export the last 200 media messages of a chat, then download only its videos
tdln chat export -c @telegram -T last -i 200 -o telegram.json
tdln dl -f telegram.json --mime video/ --skip-same

# Watch a video without downloading it first
tdln dl -u https://t.me/telegram/459 --serve

# Upload a folder of photos as albums to Saved Messages
tdln up -p ./photos --photo --group

# Forward a message to Saved Messages
tdln fwd --from https://t.me/telegram/458
```

<img src="docs/assets/demo/cli.gif" width="100%" alt="tdln version drawing its banner, tdln chat ls listing five chats, and tdln dl downloading three files with live progress and a receipt">

New here? The [quickstart](docs/quickstart.md) takes you from sign-in to your first batch download.

## Fullscreen TUI

Run `tdln tui` to watch transfers, browse the media in your chats, and switch accounts. Press `1`–`6` to change views and `?` to see every key.

<table>
  <tr>
    <td width="50%"><img src="docs/assets/demo/chats.png" alt="Chats view: chats on the left, the selected chat's media on the right"></td>
    <td width="50%"><img src="docs/assets/demo/network.png" alt="Network view: throughput chart above the connection pool"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Chats</b>: pick a file and press <code>d</code> to download it</sub></td>
    <td align="center"><sub><b>Network</b>: throughput, connections, proxy, and storage health</sub></td>
  </tr>
</table>

## Documentation

| I want to… | Read |
|---|---|
| Get started | [Installation](docs/installation.md) · [Quickstart](docs/quickstart.md) |
| Get something done | [User guide](docs/guide.md) · [Filters and file names](docs/filtering-and-templates.md) · [Fullscreen TUI](docs/tui.md) |
| Fix a problem | [Troubleshooting and FAQ](docs/troubleshooting.md) |
| Write scripts or drive an AI agent | [Automation](docs/automation.md) · [Agent skill](skills/tdl-next/SKILL.md) |
| Look up a flag or exit code | [CLI reference](docs/cli.md) |
| Switch from Go `tdl` | [Migration guide](docs/migration.md) |
| Understand or change the code | [Architecture](docs/architecture.md) · [Security design](docs/security.md) · [Contributing](CONTRIBUTING.md) |

The [documentation index](docs/README.md) lists every page.

## Performance

<p align="center">
  <a href="docs/benchmarks.md">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/img/benchmark-dark.svg">
      <img src="docs/assets/img/benchmark-light.svg" alt="Speedup of tdln over Go tdl: 200 state writes 62×, 50 small files 16×, warm CLI startup 2.9–4.3×, 100 MiB download 2.8×">
    </picture>
  </a>
</p>

These numbers come from local servers on an Apple M4, so they show the overhead of the tool, not the speed of your connection. Against the real Telegram, your connection and your account's limits usually decide. [Benchmarks](docs/benchmarks.md) has the methods, the full results, and the commands to repeat them.

## Good to know

- **It signs in as you.** `tdln` uses a normal Telegram account, sees only what that account can see, and does not support bot tokens.
- **Telegram sets the speed limit.** Accounts without Premium are slowed down on large transfers. `tdln` waits these pauses out, but no setting removes them.
- **Use it responsibly.** Telegram [watches accounts that use unofficial clients](https://core.telegram.org/api/obtaining_api_id#using-the-api-id) and bans abuse. tdl-next is not affiliated with Telegram.
- **It lives beside Go `tdl`.** The two share no files, settings, or commands, so you can keep both. The original Go code is archived on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch.

## Contributing

Bug reports, ideas, and pull requests are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md), and report vulnerabilities privately as [SECURITY.md](SECURITY.md) describes.

## Acknowledgements

tdl-next grew out of [iyear/tdl](https://github.com/iyear/tdl) and is built on [grammers](https://codeberg.org/Lonami/grammers) and [ratatui](https://github.com/ratatui/ratatui). Thanks to the [LINUX DO](https://linux.do) community for its support.

## License

[AGPL-3.0-only](LICENSE). Third-party notices are in [NOTICE](NOTICE).
