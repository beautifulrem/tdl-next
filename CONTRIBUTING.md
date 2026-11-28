# Contributing to tdl-next

Thanks for taking the time to contribute. This guide covers how the repository is laid out, the rules the code follows, and the checks to run before you open a pull request.

## Before you start

- Bug fixes, documentation fixes and small improvements can go straight to a pull request.
- For a new command, a new flag or a change in behavior, [open an issue](https://github.com/beautifulrem/tdl-next/issues/new/choose) first so we can agree on the design before you write the code.
- Do not report security issues in public. See [SECURITY.md](SECURITY.md).

## Development setup

You need:

- Rust 1.96 or newer, with `rustfmt` and `clippy`
- Python 3.13 or newer and [uv](https://github.com/astral-sh/uv), for the end-to-end tests and benchmark scripts
- Optionally `cargo-deny`, `cargo-audit`, `shellcheck` and `actionlint`, which CI also runs

Build and run the CLI:

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --locked --bin tdl
./target/debug/tdl version
```

## Repository layout

```text
crates/
  tdl-core/       Domain types, SafePath, filename templates, CJK/ZWJ/bidi text utils, tdata reader
  tdl-protocol/   MTProto client, media connection pool, CDN downloads, proxies, NTP
  tdl-storage/    SQLite (WAL) state, secret store, native .backup.tdl/.backup.tdl.enc backups
  tdl-engine/     Transfer engine and application services, with no UI dependencies
  tdl-serve/      Local HTTP range server used by `tdl dl --serve`
  tdl-tui/        Full-screen terminal UI (shares `tdl-core::text` width utilities)
  tdl-cli/        The `tdl` binary: argument parsing, output formats, inline progress, optional `tui`/`serve` features
  tdl-testkit/    `tdl-mock-dc` binary (sole Mock MTProto server) and local proxy/NTP/update mocks
benches/rust_baseline/   Standalone Cargo workspace (`tdl-bench`, excluded from root workspace)
tests/e2e/               End-to-end tests that run `tdl` against `tdl-mock-dc` (316 pytest tests)
npm/                     npm launcher package
scripts/                 Install scripts and release helpers
docs/                    User and design documentation
```

[docs/architecture.md](docs/architecture.md) explains how the crates fit together.

## Ground rules for the code

- **No `unsafe`.** Every crate has `#![forbid(unsafe_code)]`. Clippy denies `todo!()` and `unimplemented!()`.
- **Keep the core headless.** `tdl-core`, `tdl-protocol`, `tdl-storage` and `tdl-engine` must not depend on `clap`, `ratatui`, `crossterm` or an HTTP server. `cargo tree -p tdl-engine -e normal` should show none of them.
- **Keep grammers inside `tdl-protocol`.** Its types stay `pub(crate)`; other crates use the interfaces `tdl-protocol` exports.
- **Mind new dependencies.** Each one must pass `cargo deny check`: licenses compatible with AGPL-3.0-only, no `openssl-sys`, no git dependencies.
- **Never commit real Telegram data.** No API credentials, session files, phone numbers or chat exports, in tests or in bug reports. Use the mock servers in `tdl-testkit`.

## Checks to run before a pull request

CI runs all of these on Linux, macOS and Windows. Running them locally first saves a round trip.

```sh
# Formatting and lints (workspace, CLI feature matrix, standalone benchmark workspace)
cargo fmt --all -- --check
cargo fmt --manifest-path benches/rust_baseline/Cargo.toml -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features tui --all-targets -- -D warnings
cargo clippy -p tdl-cli --no-default-features --features serve --all-targets -- -D warnings
cargo clippy -p tdl-cli --all-features --all-targets -- -D warnings
cargo clippy --manifest-path benches/rust_baseline/Cargo.toml --locked --target-dir target --all-targets -- -D warnings

# Rust tests (workspace and CLI feature matrix)
cargo test --workspace --locked
cargo test -p tdl-cli --no-default-features --locked
cargo test -p tdl-cli --no-default-features --features tui --locked
cargo test -p tdl-cli --no-default-features --features serve --locked
cargo test -p tdl-cli --all-features --locked

# Licenses and security advisories
cargo deny check
cargo audit
```

The end-to-end tests run the debug binary against `tdl-mock-dc` and local mock servers and never contact Telegram:

```sh
cargo build --locked --bin tdl --bin tdl-mock-dc
./tests/e2e/run_e2e.sh -m selftest -v
TDL_BIN="$PWD/target/debug/tdl" TDL_MOCK_DC_BIN="$PWD/target/debug/tdl-mock-dc" ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v
```

If you change transfer, storage or template code, also run the benchmark sanity check:

```sh
cargo run --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target -- --sanity
```

[docs/testing.md](docs/testing.md) describes the test suites in more detail, including the opt-in tests against a real Telegram account.

## Pull requests

- Branch from `main` and target `main`. The `Go` branch keeps the original Go code for reference and does not take changes.
- Keep each pull request to one topic. Small pull requests get reviewed faster.
- Add a test that fails without your fix. Back performance claims with `tdl-bench` numbers.
- When you change a command, a flag or other user-visible behavior, update the docs and add an entry under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md).
- Write commit subjects in the imperative, with a scope when it helps: `fix(engine): retry after FILE_MIGRATE`, `docs: explain --continue`.

## License

By contributing, you agree that your contributions are licensed under the [GNU Affero General Public License v3.0 only](LICENSE).
