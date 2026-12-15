# Architecture

**English** · [简体中文](zh/architecture.md)

How **tdl-next** (`tdln`) is structured across its Cargo workspace, what each crate owns, and the invariants keeping the transfer engine headless and testable.

## Workspace overview

The repository contains an eight-crate Cargo workspace under `crates/`, plus an excluded standalone benchmark workspace under `benches/rust_baseline` (`exclude = ["benches/rust_baseline"]`). Every crate targets Rust Edition 2024 (`rust-version = "1.96"`), is licensed `AGPL-3.0-only`, forbids `unsafe` code (`unsafe_code = "forbid"`), and builds release binaries with `lto = "thin"`, `strip = "symbols"`, and `codegen-units = 1`.

| Crate | Responsibility |
|---|---|
| `tdl-cli` | `tdln` binary: `clap` CLI, `--json` / `--jsonl` output, exit codes, bounded `stderr` progress, and optional `tui` / `serve` features (`default = ["tui", "serve"]`). |
| `tdl-tui` | Six-view fullscreen terminal UI (`ratatui`, `crossterm`), sharing `tdl-core::text` width utilities. |
| `tdl-serve` | Loopback HTTP/1.1 byte-range server (`hyper`) backing `tdln dl --serve`. |
| `tdl-engine` | Headless core: adaptive chunk scheduler, `.part` disk I/O, event bus, and command services (`dl`, `up`, `fwd`, `chat`, `auth`, `backup`, `update`, `doctor`). |
| `tdl-storage` | Single-writer SQLite WAL persistence (`tdln.sqlite`), crash reconciliation, `SecretStore` (OS keychain or `vault.enc`), and `.backup.tdln` archives. |
| `tdl-core` | Pure domain types: state machine, `SafePath`, safe `TemplateRenderer`, CJK/ZWJ/bidi display widths, Telegram link/export parsers, and `tdata` reader. |
| `tdl-protocol` | MTProto 2.0 layer over `grammers` 0.12: sessions, per-DC media connection pools, CDN client, file-reference refresh, Takeout, proxies, and SNTP. |
| `tdl-testkit` | `tdl-mock-dc` binary and in-process MTProto, proxy, SNTP, and update mock servers controlled via HTTP/JSON (`/v1/*`). |
| `tdl-bench` (`benches/rust_baseline`) | Standalone benchmark harness covering throughput, memory footprint, fault recovery, and TUI frame budgets ([Benchmarks](benchmarks.md)). |

## Dependency graph & boundaries

```text
                  tdl-cli  (binary: tdln; optional features: tui, serve)
                /    |     \
          tdl-tui    |    tdl-serve
                \    |     /
                 tdl-engine
                     |
                 tdl-storage
                     |
                  tdl-core
                     |
                tdl-protocol ---> grammers-* (pub(crate))
```

The chain is a layering: each crate may depend on any crate below it, not just the next one down. `tdl-core` re-exports `tdl-protocol`'s wire-level value types, so it links the protocol stack, while `grammers-*` types stay private to `tdl-protocol`.

- **Headless core:** `tdl-protocol`, `tdl-core`, `tdl-storage`, and `tdl-engine` never depend on `clap`, `ratatui`, `crossterm`, or an HTTP server crate. Building `tdl-cli` with `--no-default-features` drops `tdl-tui`, `tdl-serve`, and `ratatui` completely.
- **No `grammers-*` leakage:** Upstream `grammers-*` types stay `pub(crate)` inside `tdl-protocol`; downstream crates program against `MtprotoBackend`, `MediaPool`, `TdlSession`, `SessionSnapshot`, `ProxyConfig`, and domain DTOs.
- **Pure-Rust TLS & SQLite:** `openssl` / `openssl-sys` are banned in `deny.toml` (`rustls` + `ring` + `rustls-native-certs` handle TLS; `grammers-session` disables `default-features` to omit `libsql`).

## Protocol layer (`tdl-protocol`)

`MtprotoBackend` combines `ConnectionBackend`, `ChatBackend`, `MessageSender`, `AuthBackend` and `TakeoutBackend`. Consumers that only need a subset can use the corresponding trait directly.

Design rationale and framing measurements live in [ADR 0001](adr/0001-protocol-backend.md).

- **Isolated media pool (`lanes.rs`, `grammers_backend/media_pool.rs`):** Control RPCs run on the main `SenderPool`, while file chunks lease dedicated TCP connections (`LaneLease`) from `MediaLanePool` (`1..=64` lanes per DC via `--pool`, default `8`). Each lane uses its own MTProto `session_id` over CRC32-checked `transport::Full` framing and pins `media_only` endpoints when available, running a `PQInnerDataDc` (`dc = -|dc_id|`) handshake and `exportAuthorization` / `importAuthorization` on foreign DCs. The control backend and the media pool share one per-DC lock map (`DcLocks`), so a DC's auth key is created once even when a lane and a control RPC reach a new DC at the same time.
- **512 KiB chunk discipline (`chunk.rs`):** `upload.getFile` enforces `4096`-byte alignment, single `1 MiB` boundary containment, and `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (512 KiB). Uploads switch from `upload.saveFilePart` to `upload.saveBigFilePart` above 10 MiB.
- **CDN, proxies, and resilience (`cdn/`, `proxy/`, `fileref.rs`, `takeout.rs`, `ntp.rs`):** `cdn/` verifies RSA fingerprints from `help.getCdnConfig`, decrypts AES-256-CTR in place, caches and verifies SHA-256 `FileHash` blocks via authorized primary-DC lanes, and falls back to `upload.getFile` on mismatch. `proxy/` bridges `socks5://`, `socks5h://`, `http://`, and `https://` (`rustls`-verified) through an authenticated `127.0.0.1:0` SOCKS5 listener.

## Domain & storage (`tdl-core`, `tdl-storage`)

- **`tdl-core`:** Defines transfer lifecycle states, `TemplateRenderer` (`template.rs`), UAX #29 display-width truncation (`text.rs`), Telegram link parsing (`links.rs`), message-id collection from Desktop export files (`export.rs`), bounded `tdata/` readers, and symlink-safe path containment (`path.rs`).
- **`tdl-storage`:** Routes writes through a single background WAL writer actor (`writer/`, `journal_mode = WAL`, `synchronous = NORMAL`, `busy_timeout = 5000`) with cached prepared statements (`queries.rs`) and concurrent readers (`WalReadPool`). `reconcile.rs` validates unfinished `.part` files and 4 KiB header CRC32s against stored `ChunkBitmap`s on startup. `secrets/` isolates auth keys in the OS keychain or `vault.enc`, and `backup/mod.rs` manages `.backup.tdln` / `.backup.tdln.enc` snapshots.

## Transfer engine & front ends (`tdl-engine`, `tdl-serve`, `tdl-tui`, `tdl-cli`)

- **Adaptive scheduling (`scheduler/`, `adaptive.rs`, `rate_limit.rs`):** Enforces `--limit`, `--threads`, `--pool`, and Telegram `appConfig` caps simultaneously. An AIMD controller adjusts per-DC concurrency using EWMA RTT tracking, `CooldownRegistry` tracks per-DC/peer `FLOOD_WAIT` windows (a chunk gives up after a few `FLOOD_WAIT`s, while `FLOOD_PREMIUM_WAIT`, the non-Premium speed limit, is always waited out), and `plan_gap_chunks` fetches only missing byte ranges on resume.
- **Bounded disk I/O (`disk/`, `transfer_lock.rs`):** Coordinates single-instance transfer locks (`tdln.transfer.lock`), writes chunks positionally (`pwrite` on Unix, `seek` + `write_all` on Windows) into a task-specific `.tdln.<32-hex-digit-task-id>.part` (resuming older downloads also supports `<filename>.part`), prevents duplicate target path collisions across batch runs, `fsync`s, checks `SafePath`, file identity and length, and atomically renames into place. Known-size downloads store a CRC32 for each received chunk in the same SQLite transaction as the bitmap. Before reuse, the engine rereads those ranges and requests damaged chunks again. Startup recovery also checks a renamed file before marking the task complete. Legacy ranges without chunk checksums retain the length and header checks. Only the finished file is synced, so a power loss can still cost progress.
- **Upload resumption** — The kernel stores a SHA-256 digest of the ordered part hashes alongside the remote file ID and part size. It reuses completed parts only when this digest, size, layout and source metadata match. Legacy uploads without a digest start again. `tdln up` supplies the hashes from its existing source scan.
- **Event bus & UIs (`events.rs`):** Broadcasts coalesced `EngineEvent` updates to `tdl-cli` inline progress and `tdl-tui` (`state/`, `worker/`), while `tdl-serve` (`server.rs`, `stream.rs`, `cache.rs`) streams allowlisted media with per-block singleflight coalescing.
- **TUI state** — `TuiApp` checks session and namespace ownership before dispatching worker updates. `state/views.rs` groups sign-in, account, chat, transfer list and network state. Switching accounts resets account-specific data and preserves the request sequence so late sign-in replies can be rejected.

## See also

- [ADR 0001: protocol backend](adr/0001-protocol-backend.md) · [Security design](security.md) · [Benchmarks](benchmarks.md) · [Testing](testing.md)
