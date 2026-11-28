# Contributing to tdl-next

Thank you for your interest in contributing to **tdl-next**! This document outlines the workspace structure, local development setup, quality gates, and pull request workflow.

---

## Prerequisites

- **Rust**: `1.96+` (`edition = "2024"`, `rustfmt`, `clippy`)
- **Python & `uv`** *(for end-to-end tests and benchmark scripts)*: Python `3.13+` and [`uv`](https://github.com/astral-sh/uv)
- **Optional Supply-Chain & Lint Tools**: `cargo-deny`, `cargo-audit`, `shellcheck`, `actionlint`

---

## Workspace Layout

```text
crates/
├── tdl-core/       # Pure domain types, SafePath, Go-compatible expr & template engines, tdata parser
├── tdl-protocol/   # MTProto 2.0 client (grammers 0.12), MediaLanePool, CdnClient, proxy & NTP
├── tdl-storage/    # Single-writer SQLite WAL actor, SecretStore (keyring/vault.enc), LegacyMigrator
├── tdl-engine/     # Headless adaptive transfer kernel & application services (zero UI/HTTP deps)
├── tdl-serve/      # Localhost Bearer-authenticated HTTP/1.1 Range server
├── tdl-tui/        # 6-view ratatui fullscreen terminal UI & CJK/bidi-safe text layout
├── tdl-cli/        # `tdl` binary entrypoint, clap CLI, JSON/JSONL output & inline progress
└── tdl-testkit/    # Deterministic loopback MTProto 2.0 cluster & mock proxy/NTP/update servers
benches/
└── rust_baseline/  # `tdl-bench` reproducible benchmark suite
tests/
└── e2e/            # 375-test opaque-box pytest suite (Tiers 1–5, selftests, opt-in live suite)
npm/                # Multi-platform npm distribution wrapper (`tdl-next`)
scripts/            # Verified install scripts (`install.sh`, `install.ps1`) & npm staging helper
```

### Architectural Invariants

1. **`#![forbid(unsafe_code)]`**: Enforced workspace-wide along with `clippy::todo = "deny"` and `clippy::unimplemented = "deny"`.
2. **Headless Core**: `tdl-engine`, `tdl-storage`, `tdl-core`, and `tdl-protocol` must never depend on `clap`, `ratatui`, `crossterm`, or HTTP server crates. Verify with:
   ```sh
   cargo tree -p tdl-engine -e normal
   ```
3. **Protocol Isolation**: `grammers-*` types stay `pub(crate)` inside `tdl-protocol`; downstream crates consume `MtprotoBackend`, `MediaPool`, and domain descriptors.
4. **License & Dependency Hygiene**: Every new Cargo dependency must pass `cargo deny check` (`AGPL-3.0-only` compatible licenses, zero `openssl-sys`, zero git dependencies).

---

## Local Verification Commands

Run these checks before opening a pull request:

```sh
# 1. Formatting and strict Clippy lints
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# 2. Rust unit, integration, property, crash-recovery, and PTY tests
cargo test --workspace --locked

# 3. License and RustSec advisory checks
cargo deny check
cargo audit

# 4. End-to-end test suite (371 offline tests)
cargo build --locked --bin tdl
./tests/e2e/run_e2e.sh -m selftest -v
TDL_BIN="$PWD/target/debug/tdl" ./tests/e2e/run_e2e.sh -m "not live_telegram and not selftest" -v

# 5. Benchmark sanity check (when modifying transfer, storage, template, or expr code)
cargo run --release -p tdl-bench -- --sanity
```

---

## Commit & Pull Request Guidelines

- Target the `main` branch. (The historical Go codebase on the `Go` branch is archived read-only for reference.)
- Write concise, imperative commit subjects (`feat(engine): ...`, `fix(protocol): ...`, `docs: ...`, `test(e2e): ...`).
- Include regression tests for every bug fix and benchmark measurements (`tdl-bench`) for performance claims.
- Never commit Telegram API credentials, session snapshots, phone numbers, or real chat exports.

---

## License

By contributing to `tdl-next`, you agree that your contributions will be licensed under the [GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE).
