# Documentation

**English** · [简体中文](zh/README.md)

Documentation for **tdl-next**, the Rust Telegram transfer toolkit (CLI binary **`tdln`**). All of it is also available in [Simplified Chinese](zh/README.md).

## Getting started

- [Installation](installation.md) — Install `tdln` via shell scripts, npm, Cargo, Docker, or release archives, verify provenance, and set up shell completions.
- [Quickstart](quickstart.md) — Authenticate accounts and run downloads, chat exports, uploads, forwards, and local HTTP streaming.
- [Migrating from Go `tdl`](migration.md) — Side-by-side coexistence with `iyear/tdl`, onboarding accounts, flag mappings, and intentional security differences.

## Reference

- [CLI reference](cli.md) — Complete subcommand, flag, `TDLN_*` environment variable, JSON/JSONL output, and exit-code specification.
- [Fullscreen TUI](tui.md) — Interactive six-view terminal UI (`tdln tui`), keybindings, account management, and color modes, with a recorded session.
- [Filtering and templates](filtering-and-templates.md) — Media filter flags, forum `--topic` routing, Telegram HTML captions, and safe `--template` placeholders.

## Internals & engineering

- [Architecture](architecture.md) — Cargo workspace crates, dependency boundaries, multi-lane MTProto pool, SQLite WAL, and scheduler design.
- [ADR 0001: protocol backend](adr/0001-protocol-backend.md) — Why `tdl-protocol` wraps `grammers` 0.12 and standardizes on a 512 KiB download chunk ceiling.
- [Security design](security.md) — Credential isolation (`vault.enc` / OS keychain), `SafePath` containment, CDN verification, and `--serve` controls.
- [Benchmarks](benchmarks.md) — Reproducible benchmark harness (`tdl-bench`) and throughput/memory measurements.
- [Testing](testing.md) — Unit, integration, offline `tdl-mock-dc` E2E, and opt-in live Telegram test suites.
- [Releasing](releasing.md) — Tagging, Linux glibc 2.28 builds, GHCR multi-arch images, SLSA attestations, and OIDC npm publishing.

## For AI agents

- [Agent skill](../skills/tdl-next/SKILL.md) — An [Agent Skills](https://agentskills.io) `SKILL.md` (English only) for Claude Code, Codex, Cursor, Pi, and compatible coding agents with JSON-first `tdln` workflows, safety guardrails, and troubleshooting. Install directly via `npx skills add beautifulrem/tdl-next` (or `npx skills sync` after a project-local `npm install tdl-next`).

## Project policies

- [Contributing](../CONTRIBUTING.md) · [Security policy](../SECURITY.md) · [Changelog](../CHANGELOG.md) · [English README](../README.md) · [简体中文 README](../README_zh.md)
