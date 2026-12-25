# Contributing to tdl-next

**English** · [简体中文](docs/zh/contributing.md)

Thank you for helping. Bug reports, ideas, documentation, and code are all welcome.

## Before you start

| You want to | Do this |
|---|---|
| Report a bug | Read [Troubleshooting](docs/troubleshooting.md), and then [open an issue](https://github.com/beautifulrem/tdl-next/issues/new/choose). |
| Fix a bug, improve the docs, or do a small cleanup | Open a pull request. |
| Add a command or option, or change behavior | [Open an issue](https://github.com/beautifulrem/tdl-next/issues/new/choose) first, so that we agree on the design before you write code. |
| Report a vulnerability | Follow the [security policy](SECURITY.md). Do not post it in public. |

## Set up

You need:

- Rust 1.96 or newer, with `rustfmt` and `clippy`;
- Python 3.13 or newer and [`uv`](https://github.com/astral-sh/uv), for the end-to-end tests.

```sh
git clone https://github.com/beautifulrem/tdl-next.git
cd tdl-next
cargo build --locked --bin tdln
./target/debug/tdln version
```

You do not need a Telegram account. The tests run against `tdl-mock-dc`, a mock of Telegram's servers.

## Find your way around

| Path | Content |
|---|---|
| `crates/tdl-cli` | The `tdln` command: options, output, and exit codes |
| `crates/tdl-tui` | The fullscreen interface |
| `crates/tdl-serve` | The HTTP server for `dl --serve` |
| `crates/tdl-engine` | Transfers and the logic of every command |
| `crates/tdl-storage` | Database, session keys, and backups |
| `crates/tdl-core` | Shared types, safe paths, templates, and text handling |
| `crates/tdl-protocol` | Everything that talks to Telegram |
| `crates/tdl-testkit` | The mock server for tests |
| `crates/workspace-hack` | No code, only a [list of dependency features](docs/architecture.md#shared-dependency-features) |
| `benches/rust_baseline` | Benchmarks, in a workspace of their own |
| `tests/e2e` | End-to-end tests in Python |
| `npm/tdl-next` | The npm package |
| `scripts` | Installers and release tools |
| `docs` | Documentation, with the Chinese version in `docs/zh` |

[Architecture](docs/architecture.md) explains how the crates work together.

## Rules for code

- **No `unsafe`,** and no `todo!()` or `unimplemented!()`. The lints enforce this.
- **Keep the core free of interfaces.** `tdl-core`, `tdl-protocol`, `tdl-storage`, and `tdl-engine` must not depend on `clap`, `ratatui`, `crossterm`, or an HTTP server.
- **Keep `grammers` types inside `tdl-protocol`.**
- **Give a reason when you silence a lint:** `#[expect(lint, reason = "…")]`, not `#[allow(…)]`.
- **Check new dependencies** with `cargo deny check`. They must be compatible with AGPL-3.0-only, come from crates.io, and not need OpenSSL.
- **Run `cargo hakari generate`** after you add, remove, or update a dependency or change its features. It keeps [test builds small](docs/architecture.md#shared-dependency-features).
- **Keep the platform lists in line.** The build matrix in `release.yml` decides, and [other files](docs/releasing.md#add-an-npm-platform-package) must match it.
- **Use made-up test data only.** Never commit real API keys, phone numbers, sessions, or chat exports.

## Check your change

While you work, test one crate at a time:

```sh
cargo test -p tdl-engine --locked
```

Before you open a pull request, run the [full local check suite](docs/testing.md#full-local-check-suite). It contains the commands of CI, except the test of the Windows installer.

If you changed transfers, storage, or drawing in the TUI, also run the benchmark self-check:

```sh
cargo run --release --manifest-path benches/rust_baseline/Cargo.toml --target-dir target -- --sanity
```

## Open a pull request

- Branch from `main`, and keep to one logical change.
- Add a test for every bug fix.
- If users will notice the change, update the documentation and the `[Unreleased]` section of the [changelog](CHANGELOG.md).
- If you change a page in `docs`, change its counterpart in `docs/zh` too.
- Write short, imperative commit subjects, such as `fix(engine): guard duplicate .part targets`.

The `Go` branch is an archive and takes no changes.

## License

By contributing, you agree that your work is licensed under [AGPL-3.0-only](LICENSE).
