# Contributing to tdl-next

**English** · [简体中文](docs/zh/contributing.md)

Thanks for contributing to **tdl-next** (`tdln`). This guide covers prerequisites, workspace boundaries, and the local verification suite to run before opening a pull request.

## Before you start

- Bug fixes, documentation improvements, and small refactors can go straight to a pull request.
- For new commands, flags, or behavioral changes, [open an issue](https://github.com/beautifulrem/tdl-next/issues/new/choose) first to align on design.
- Report security vulnerabilities privately via [SECURITY.md](SECURITY.md), never in public issues or pull requests.

## Prerequisites

- **Rust 1.96+** with `rustfmt` and `clippy`
- **Python 3.13+** and [`uv`](https://github.com/astral-sh/uv) (for `tests/e2e` and benchmark scripts)
- The policy and script linters CI runs, listed in [docs/testing.md](docs/testing.md#prerequisites)

Build and smoke-test the CLI:

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --locked --bin tdln
./target/debug/tdln version
```

## Workspace layout

```text
crates/
  tdl-core/       Domain types, SafePath, safe templates, CJK/ZWJ/bidi text utils, tdata reader
  tdl-protocol/   MTProto backend (grammers), per-DC media pool, CDN client, proxies, SNTP
  tdl-storage/    SQLite WAL state, OS keychain / vault.enc secrets, .backup.tdln archives
  tdl-engine/     Headless transfer scheduler, disk I/O, and application services
  tdl-serve/      Loopback HTTP/1.1 byte-range server for `tdln dl --serve`
  tdl-tui/        Fullscreen terminal UI (ratatui + crossterm)
  tdl-cli/        `tdln` binary: clap CLI, JSON/JSONL output, progress UI (`tui`/`serve` features)
  tdl-testkit/    `tdl-mock-dc` MTProto/proxy/SNTP/update mock server for integration & E2E tests
benches/rust_baseline/   Standalone benchmark workspace (`tdl-bench`, excluded from root workspace)
tests/e2e/               Opaque-box pytest E2E suite driving `tdln` against `tdl-mock-dc`
npm/tdl-next/            npm launcher package (`tdln` and `tdl-next` bins)
scripts/                 Installers (`install.sh`, `install.ps1`), Docker release file, npm stager
docs/                    User guides, CLI reference, architecture, and operations docs
```

See [docs/architecture.md](docs/architecture.md) for crate boundaries and data flow.

## Architectural rules

- **Zero `unsafe`.** Every crate enforces `unsafe_code = "forbid"`, and Clippy denies `todo!()` and `unimplemented!()`.
- **Headless core.** `tdl-core`, `tdl-protocol`, `tdl-storage`, and `tdl-engine` must never depend on `clap`, `ratatui`, `crossterm`, or an HTTP server crate.
- **Encapsulated protocol.** `grammers-*` types stay `pub(crate)` inside `tdl-protocol`.
- **Supply-chain discipline.** New dependencies must pass `cargo deny check` (`AGPL-3.0-only` compatibility, `rustls` instead of `openssl-sys`, crates.io sources only).
- **Synthetic test fixtures only.** Never commit real Telegram API keys, phone numbers, sessions, or chat exports.
- **Lint overrides carry a reason.** Use `#[expect(lint, reason = "...")]` rather than `#[allow(...)]` so overrides cannot silently outlive the code they were written for (enforced by `clippy::allow_attributes`).
- **Release platforms have one source of truth.** The `release.yml` build matrix defines the published archives; unit tests keep the self-update service and the mock update server in sync with it.

## Local verification

Before opening a pull request, run the checks CI runs. [docs/testing.md](docs/testing.md#full-local-check-suite) lists them job by job, from formatting and Clippy to the offline E2E suite (which never contacts live Telegram), and explains how to select single crates, tiers, or tests.

If you touch transfer, storage, or TUI rendering paths, also run `cargo run --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target -- --sanity`.

## Pull request guidelines

- Branch from `main` and keep each pull request focused on a single logical change. (The `Go` branch is a read-only historical archive.)
- Include regression tests for bug fixes and update documentation + `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for user-visible changes.
- Use concise imperative commit subjects (`fix(engine): guard duplicate .part targets`, `docs: clarify --serve auth`).

## License

By contributing, you agree that your contributions are licensed under [AGPL-3.0-only](LICENSE).
