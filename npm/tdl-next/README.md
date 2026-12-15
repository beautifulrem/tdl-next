<div align="center">
  <img src="https://raw.githubusercontent.com/beautifulrem/tdl-next/main/docs/assets/img/logo.png" width="128" alt="tdl-next logo">
  <h1>tdl-next</h1>
  <p>Fast, resumable Telegram media transfers, chat exports, and streaming in Rust.</p>
</div>

Installs the **`tdln`** CLI (also exposed as `tdl-next`), coexisting cleanly alongside legacy Go `tdl` with isolated storage (`~/.tdl-next`) and `TDLN_*` environment variables.

## Install

Use Node.js 22 or later for the npm launcher. The standalone `tdln` binary has no Node.js dependency.

```sh
npm install -g tdl-next
tdln version
```

Or run without installing globally:

```sh
npx tdl-next doctor
pnpm dlx tdl-next version
bunx tdl-next tui
```

npm downloads only the prebuilt native binary matching your platform via `optionalDependencies` — no compiler or postinstall network script is required:

| Platform | Package |
|---|---|
| macOS (Apple Silicon) | `tdl-next-darwin-arm64` |
| macOS (Intel) | `tdl-next-darwin-x64` |
| Linux x64 (glibc >= 2.28) | `tdl-next-linux-x64-gnu` |
| Linux arm64 (glibc >= 2.28) | `tdl-next-linux-arm64-gnu` |
| Windows x64 | `tdl-next-windows-x64` |

npm publishes tagged stable `vX.Y.Z` releases under `latest`; pre-releases and nightly builds are published on [GitHub Releases](https://github.com/beautifulrem/tdl-next/releases) (`scripts/install.sh --version nightly`).

## Quick start

```sh
tdln login -T qr
tdln dl -u https://t.me/telegram/458 -d ./downloads
```

Upgrade npm installations with `npm update -g tdl-next` rather than `tdln update`.

## Agent skill

This package bundles `skills/tdl-next/SKILL.md` following the [Agent Skills](https://agentskills.io) specification for Claude Code, Codex, Cursor, Pi, and compatible coding agents:

```sh
npx skills add beautifulrem/tdl-next   # install from GitHub (works with global installs)
npx skills sync                        # sync after a project-local npm install tdl-next
```

## Links

- [Documentation and source](https://github.com/beautifulrem/tdl-next)
- [CLI reference](https://github.com/beautifulrem/tdl-next/blob/main/docs/cli.md)
- [Changelog](https://github.com/beautifulrem/tdl-next/blob/main/CHANGELOG.md)
- [Issue tracker](https://github.com/beautifulrem/tdl-next/issues)

Licensed under [AGPL-3.0-only](https://github.com/beautifulrem/tdl-next/blob/main/LICENSE).
