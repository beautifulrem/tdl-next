# Architecture

This page explains how tdl-next is organized: the crates in the Cargo workspace, what each one owns, and the rules that keep them apart. It is for contributors and reviewers who need to find their way around the code.

## Workspace overview

tdl-next is organized as an eight-crate Cargo workspace under `crates/`, plus a standalone benchmark workspace under `benches/rust_baseline` (`exclude = ["benches/rust_baseline"]` in root `Cargo.toml`). All packages use Rust edition 2024, require Rust 1.96 or later, are licensed `AGPL-3.0-only`, and forbid `unsafe` code through workspace lints.

| Crate | Role |
|---|---|
| `tdl-cli` | The `tdl` binary: argument parsing (`clap`), text, JSON and JSON Lines output, exit codes, inline progress on stderr, and optional `tui` and `serve` features (`default = ["tui", "serve"]`). |
| `tdl-tui` | The fullscreen terminal UI (`ratatui`, `crossterm`), sharing `tdl-core::text` width utilities. |
| `tdl-serve` | The local HTTP range server behind `dl --serve` (`hyper`, HTTP/1.1). |
| `tdl-engine` | The headless core: transfer scheduling, disk I/O, events, and the services behind each command (download, upload, forward, chat, auth, backup, update, doctor). |
| `tdl-storage` | SQLite persistence, crash recovery, the secret store (keychain or vault), and native `.backup.tdl` / `.backup.tdl.enc` backup/recovery (`BackupManager`). |
| `tdl-core` | Shared domain types and pure logic: safe filename templates, CJK/ZWJ/bidi text display utilities, link and export parsing, Telegram Desktop `tdata` reading, and `SafePath`. |
| `tdl-protocol` | The MTProto layer, built on `grammers` 0.12: sessions, media connection lanes, chunk rules, CDN downloads, file references, takeout, proxies and NTP. |
| `tdl-testkit` | `tdl-mock-dc` binary (sole Mock MTProto server with HTTP/JSON control API) and mock proxy, NTP and update servers. |
| `tdl-bench` (`benches/rust_baseline`) | Standalone Cargo workspace for synthetic, fault-injection and transfer/TUI benchmarks. See [Benchmarks](benchmarks.md). |

## Dependency graph

Each crate depends only on crates below it. Arrows show the main path; a crate may also use any crate further down (for example, `tdl-cli` uses `tdl-storage` and `tdl-core` directly).

```text
                 tdl-cli  (binary: tdl; optional features: tui, serve)
               /    |     \
         tdl-tui    |    tdl-serve
               \    |     /
                tdl-engine
                    |
                tdl-storage
                    |
                 tdl-core
                    |
               tdl-protocol ---> grammers-* (crate-private)
```

`tdl-testkit` depends on `tdl-protocol`, `grammers-crypto` and `grammers-tl-types` directly (with `grammers-mtproto` as a dev-dependency) to build `tdl-mock-dc` and its in-process mock cluster. `tdl-engine`, `tdl-serve`, `tdl-tui` and `tdl-cli` use it as a dev-dependency. `tdl-bench` depends on every workspace crate except `tdl-cli`.

### Boundaries

These rules keep the core reusable and the dependency tree small:

- `tdl-engine`, `tdl-storage`, `tdl-core` and `tdl-protocol` do not depend on terminal or UI crates (`clap`, `ratatui`, `crossterm`) or on an HTTP server crate. Everything user-facing lives in `tdl-cli`, `tdl-tui` and `tdl-serve`.
- `grammers-*` types stay `pub(crate)` inside `tdl-protocol`. Other crates use its own API: the `MtprotoBackend` and `MediaPool` traits, `TdlSession` and `SessionSnapshot`, `ProxyConfig`, `ProtocolError`, and plain data types such as `FileLocation` and `OriginRef`.
- `grammers-session` is built with `default-features = false`, which avoids its `libsql` dependency.
- `openssl` and `openssl-sys` are banned in `deny.toml`. TLS uses `rustls`.

## Protocol layer (`tdl-protocol`)

The reasons behind this design are in [ADR 0001](adr/0001-protocol-backend.md).

### Connections

Control RPCs and updates run on the main `grammers` `SenderPool`. File transfers use a separate `MediaLanePool`:

- Each DC gets up to `max_lanes_per_dc` lanes. Each lane is its own TCP connection with its own random MTProto `session_id`, sharing the DC's auth key. The CLI sets the limit from `--pool` (default 8); the library default is 4.
- Transfers borrow a lane through an RAII `LaneLease` reserved atomically under the pool lock, so concurrent callers never race onto the same idle lane and cancelling a transfer always releases it.
- `MediaLaneSession` pins lanes to the DC's `media_only` endpoint when one exists, and ignores the primary-IP overwrite that `SenderPoolRunner::update_config` would otherwise apply.
- The first time a lane connects to a `media_only` endpoint of a foreign DC (not the account's home DC), it creates a separate auth key for it with a `PQInnerDataDc` handshake (`dc = -dc_id`) and imports the account's authorization. If the handshake fails or takes more than 10 seconds, the pool falls back to the DC's primary endpoints.
- All connections use the CRC32-checked `transport::Full` framing.

### Chunk rules (`chunk.rs`)

Downloads follow Telegram's rules for `upload.getFile`:

- `offset % 4096 == 0`, `limit % 4096 == 0` and `1_048_576 % limit == 0`;
- a request never crosses a 1 MiB boundary: `offset / 1_048_576 == (offset + limit - 1) / 1_048_576`;
- `limit` is at most `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (512 KiB).

Uploads use `upload.saveFilePart`, and switch to `upload.saveBigFilePart` for files larger than 10 MiB.

### Other modules

| Module | Purpose |
|---|---|
| `cdn.rs` | Downloads from Telegram CDN servers with key fingerprint checks, AES-256-CTR decryption, SHA-256 `FileHash` verification, `upload.reuploadCdnFile` handling, and fallback to the main DC. See [Security design](security.md#telegram-cdn). |
| `fileref.rs` | Keeps an `OriginRef` for each file so an expired file reference can be refreshed and the request retried. |
| `takeout.rs` | `init_takeout_session`, `wrap_with_takeout` and `finish_takeout_session`. No lock is held across network calls. |
| `proxy.rs` | `socks5://`, `socks5h://`, `http://` and `https://` proxies through a local authenticated SOCKS5 bridge. |
| `ntp.rs` | SNTP clock-offset check for `--ntp`. |

## Core types and logic (`tdl-core`)

- `domain.rs` defines the transfer state machine: `Queued`, `Resolving`, `Running`, `Paused`, `WaitingRateLimit`, `Completed`, `Failed`, `Canceled`.
- `template.rs` renders safe filename templates (`TemplateRenderer`) with `.DialogID`, `.MessageID`, `.MessageDate`, `.FileName`, `.FileCaption`, `.FileSize`, `.DownloadDate`, single-level `filenamify`/`lower`/`upper` helpers, and `{{- ... -}}` trimming.
- `text.rs` provides shared CJK, ZWJ emoji and Unicode bidi-safe terminal display width, truncation and sanitization helpers (re-exported by `tdl-tui::text`).
- `links.rs` parses Telegram links (`t.me`, `tg://`, `/c/` private channels, `?comment=`, `?thread=`). `export.rs` is a streaming parser for exported chat JSON. `tdata.rs` reads Telegram Desktop `tdata` folders.
- `path.rs` contains `SafePath`, which keeps every output path inside its base directory and rejects or strips Unicode bidirectional control characters. See [Security design](security.md#files-written-to-disk).

## Storage (`tdl-storage`)

All writes go through a single background writer task with a bounded queue. The connection uses `journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON` and `busy_timeout = 5000`. Reads from the CLI and TUI use a separate pool of read connections (`WalReadPool`), so they do not wait on writes.

| Module | Purpose |
|---|---|
| `writer.rs`, `pool.rs` | The single writer and the read pool described above. |
| `reconcile.rs` | Crash recovery at startup. For each unfinished download, compares the `.part` file and its header CRC32 with the stored `ChunkBitmap`, then keeps, resets or completes the task. |
| `secrets.rs` | Keeps secrets out of SQLite, in the OS keychain or the encrypted vault. See [Security design](security.md#credentials-and-sessions). |
| `backup.rs` | Native `.backup.tdl` and encrypted `.backup.tdl.enc` zstd JSON snapshot bundles (`BackupManager`) with a 64 MiB uncompressed size cap and atomic `SecretStore` rollback. |

## Engine (`tdl-engine`)

### Scheduling

Several limits apply at once:

- `--limit`: concurrent tasks;
- `--threads`: concurrent chunks per task;
- `--pool`: media lanes per DC;
- the active-operation limits Telegram publishes in `appConfig`.

Within those limits, an AIMD controller (`adaptive.rs`) with Q8 fixed-point EWMA RTT tracking grows the number of in-flight chunks while requests succeed and halves it on sustained congestion spikes without false drops on sub-4 ms loopback jitter. `CooldownRegistry` (`rate_limit.rs`) records `FLOOD_WAIT_X` cooldowns per DC and per peer, so later requests wait them out. When a download resumes, `plan_gap_chunks` (`scheduler.rs`) requests only the byte ranges that are missing.

### Disk I/O

`disk.rs` writes chunks at their offsets in a `.part` file, then syncs it, re-checks the path, and renames it into place.

### Events

`events.rs` publishes `EngineEvent`s on a bounded broadcast bus, with progress updates coalesced per task. Consumers that fall behind can recover from an `EngineSnapshot`. The CLI output, inline progress and TUI all read the same stream.

## Front ends

- `tdl-cli` writes results to stdout and progress and logs to stderr, so scripts can parse stdout safely. It maps errors to fixed exit codes and gates `tui` and `serve` behind optional Cargo features (`default = ["tui", "serve"]`).
- `tdl-tui` has six views (Transfers, Queue, History, Chats, Network, Accounts). It never blocks on the engine, shares `tdl-core::text` width utilities, and restores the terminal on exit, including after a panic.
- `tdl-serve` serves allowlisted media over HTTP/1.1 on `127.0.0.1` with Bearer authentication and a bounded chunk cache. See [Security design](security.md#local-http-server-dl---serve).

## See also

- [ADR 0001: protocol backend](adr/0001-protocol-backend.md)
- [Security design](security.md)
- [Testing](testing.md)
- [Benchmarks](benchmarks.md)
