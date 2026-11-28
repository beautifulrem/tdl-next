# Documentation

This is the documentation for tdl-next, a Telegram transfer CLI written in Rust (binary `tdl`). Start with installation and the quickstart if you are new; the other pages are reference material.

## Getting started

- [Installation](installation.md): install `tdl` with the install scripts, npm, Cargo or Docker, and verify what you downloaded.
- [Quickstart](quickstart.md): log in and run your first downloads, uploads and forwards.

## Using tdl

- [CLI reference](cli.md): every command, flag, environment variable, exit code and JSON output format.
- [TUI guide](tui.md): the fullscreen terminal interface, its views and key bindings.
- [Filtering and templates](filtering-and-templates.md): filter media with native CLI flags, route topics, format HTML captions and customize output filenames.

## Coming from Go tdl

- [Migration guide](migration.md): transition accounts, backups and scripts from `iyear/tdl` to tdl-next.
- [Compatibility](compatibility.md): what behaves the same as Go tdl, what changed on purpose, and which Go bugs are fixed.

## Internals

- [Architecture](architecture.md): how the Cargo workspace is split into crates and how data moves between them.
- [Security design](security.md): how tdl-next protects credentials, files on disk, the local HTTP server and network traffic.
- [ADR 0001: protocol backend](adr/0001-protocol-backend.md): why tdl-next builds on `grammers` and caps download chunks at 512 KiB.

## Project

- [Testing](testing.md): the test suites and how to run them.
- [Benchmarks](benchmarks.md): benchmark method and results against Go tdl.
- [Releasing](releasing.md): how releases are cut and published.
- [Contributing](../CONTRIBUTING.md): how to set up a development environment and send changes.
- [Security policy](../SECURITY.md): supported versions and how to report a vulnerability.
- [Changelog](../CHANGELOG.md): what changed in each release.

## See also

- [Project README](../README.md): what tdl-next is and a short tour of its features.
