<div align="center">
  <img src="https://raw.githubusercontent.com/beautifulrem/tdl-next/main/docs/assets/img/logo.png" width="128" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p>Fast, resumable Telegram media transfers from your terminal.</p>
</div>

This package installs **`tdln`**, a command-line tool to download, upload, forward, export, and stream Telegram media.

## Install

You need Node.js 22 or newer.

```sh
npm install -g tdl-next
```

Or try it without installing:

```sh
npx tdl-next version
```

`tdl-next` is a second name for the same command.

## Quick start

```sh
tdln login -T qr                          # sign in with a QR code
tdln dl -u https://t.me/telegram/459      # download a message
tdln tui                                  # open the fullscreen interface
```

The [Quickstart](https://github.com/beautifulrem/tdl-next/blob/main/docs/quickstart.md) continues from here.

## Supported systems

npm downloads one ready-made binary for your system. Nothing is compiled, and there is no install script.

| System | Package |
|---|---|
| macOS (Apple Silicon) | `tdl-next-darwin-arm64` |
| macOS (Intel) | `tdl-next-darwin-x64` |
| Linux x86-64 (glibc 2.28 or newer) | `tdl-next-linux-x64-gnu` |
| Linux arm64 (glibc 2.28 or newer) | `tdl-next-linux-arm64-gnu` |
| Windows x86-64 | `tdl-next-windows-x64` |

To use your own `tdln` binary, set `TDLN_BINARY_PATH`. For other systems, pre-releases, and Docker, see the [installation guide](https://github.com/beautifulrem/tdl-next/blob/main/docs/installation.md).

## Update

```sh
npm install -g tdl-next@latest
```

## Agent skill

The package contains an [Agent Skill](https://agentskills.io) for Claude Code, Codex, Cursor, Pi, and similar assistants:

```sh
npx skills add beautifulrem/tdl-next   # from GitHub
npx skills sync                        # if tdl-next is a dependency of your project
```

## Links

- [Documentation](https://github.com/beautifulrem/tdl-next/blob/main/docs/README.md)
- [CLI reference](https://github.com/beautifulrem/tdl-next/blob/main/docs/cli.md)
- [Changelog](https://github.com/beautifulrem/tdl-next/blob/main/CHANGELOG.md)
- [Issues](https://github.com/beautifulrem/tdl-next/issues)

Licensed under [AGPL-3.0-only](https://github.com/beautifulrem/tdl-next/blob/main/LICENSE).
