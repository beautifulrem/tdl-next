# tdl-next Documentation

Welcome to the **tdl-next** documentation suite. Choose the guide that matches what you want to accomplish:

## Getting Started

- **[Installation & Verification](installation.md)** — Install via standalone shell/PowerShell scripts, npm/pnpm/bun, Cargo, or Docker; verify SHA-256 checksums and SLSA provenance attestations; enable shell completions.
- **[Quickstart & Common Recipes](quickstart.md)** — Authenticate accounts, manage namespaces, download/upload/forward media, stream to media players via HTTP Range, and integrate with scripts or AI agents.
- **[Migrating from Go `tdl`](migration.md)** — Upgrade seamlessly from `iyear/tdl` (`bbolt`, `data.kv`, `.backup.tdl`) and adapt scripts to `tdl-next` security defaults.

## User & Reference Manuals

- **[CLI Reference](cli.md)** — Complete reference for every command, flag, `TDL_*` environment variable, deterministic exit code (`0`–`6`, `130`, `143`), JSON/JSONL schema, and inline progress UI.
- **[Fullscreen TUI Guide](tui.md)** — Interactive manual for all 6 views (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`), Vim/mouse bindings, color modes, and CJK/Unicode handling.
- **[Filtering & Naming Templates](filtering-and-templates.md)** — Write `--filter`, `--to`, `--edit`, and `--caption` expressions (`expr`) and customize `--template` filenames (`text/template` + `tplfunc`).
- **[Compatibility Matrix](compatibility.md)** — Detailed parity table against Go `tdl`, intentional security/protocol differences, and fixed upstream bugs.

## Architecture, Security & Engineering

- **[Systems Architecture](architecture.md)** — Cargo workspace dependency graph, headless `tdl-engine` boundary, `MediaLanePool` + `PQInnerDataDc` `media_only` isolation, AIMD concurrency, and SQLite WAL single-writer persistence.
- **[Protocol Backend ADR 0001](adr/0001-protocol-backend.md)** — Architectural decision record for `grammers 0.12.0`, multi-lane transport framing, and the `512 KiB` chunk ceiling.
- **[Security Architecture](security.md)** — `SecretStore` keychain/vault split, `SafePath` containment, localhost HTTP range server auth, strict proxy TLS, and CDN `FileHash` verification.
- **[Benchmarks & Performance](benchmarks.md)** — Reproducible benchmark methodology, profiling/optimization history, and full 51-scenario latency/throughput/RSS tables.
- **[Testing & Verification](testing.md)** — Unit, property, `SIGKILL` crash-recovery, PTY, 371-test opaque-box E2E, and opt-in live Telegram test suites.
- **[Releasing & Packaging](releasing.md)** — SemVer pre-release (`-rc.*`) and stable release workflows, GitHub Releases, GHCR multi-arch containers, and npm multi-platform publishing.
