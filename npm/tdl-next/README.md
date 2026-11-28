<div align="center">
  <img src="https://raw.githubusercontent.com/beautifulrem/tdl-next/main/docs/assets/img/logo.png" width="128" alt="tdl-next logo: a crab in a hard hat riding a paper plane">
  <h1>tdl-next</h1>
  <p>A fast, resumable Telegram downloader, uploader and exporter, written in Rust.</p>
</div>

This package installs the `tdl` command (also available as `tdl-next`). It downloads media from Telegram links or exported chats, uploads files and albums, forwards messages and exports chat history, with resumable transfers over multiple connections.

## Install

```sh
npm install -g tdl-next
tdl version
```

Or run it without installing:

```sh
npx tdl-next doctor
pnpm dlx tdl-next version
bunx tdl-next tui
```

npm installs only the prebuilt binary for your platform, through one of these optional dependencies. Nothing is compiled and no install scripts run.

| Platform | Package |
|---|---|
| macOS, Apple Silicon | `tdl-next-darwin-arm64` |
| macOS, Intel | `tdl-next-darwin-x64` |
| Linux x64 (glibc) | `tdl-next-linux-x64-gnu` |
| Linux arm64 (glibc) | `tdl-next-linux-arm64-gnu` |
| Windows x64 | `tdl-next-windows-x64` |

The `latest` tag always points to a stable release. Release candidates are published under `next`:

```sh
npm install -g tdl-next@next
```

## Quick start

```sh
tdl login -T qr
tdl dl -u https://t.me/telegram/458 -d ./downloads
```

Update tdl-next with npm (`npm update -g tdl-next`), not with `tdl update`.

## Links

- [Documentation and source](https://github.com/beautifulrem/tdl-next)
- [Changelog](https://github.com/beautifulrem/tdl-next/blob/main/CHANGELOG.md)
- [Report an issue](https://github.com/beautifulrem/tdl-next/issues)

Licensed under [AGPL-3.0-only](https://github.com/beautifulrem/tdl-next/blob/main/LICENSE).
