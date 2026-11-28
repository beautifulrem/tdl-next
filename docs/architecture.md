# Systems Architecture

`tdl-next` (`beautifulrem/tdl-next`) is structured as a 9-member Rust Edition 2024 Cargo workspace (`8` crates under `crates/*` plus `benches/rust_baseline` [`tdl-bench`], `rust-version = "1.96"`, `AGPL-3.0-only`, `#![forbid(unsafe_code)]`) built around **headless-first decoupling**, **multi-connection DC/media isolation**, **protocol-compliant chunk scheduling**, **transactional SQLite WAL persistence**, and **security-by-default**.

---

## 1. Workspace Crate Dependency Graph

```text
                        ┌──────────────────────┐
                        │       tdl-cli        │  clap 4.6, inline progress (stderr),
                        │   (binary: `tdl`)    │  JSON/JSONL, exit codes, TUI launcher
                        └──────────┬───────────┘
                                   │
              ┌────────────────────┼────────────────────┐
              ▼                    ▼                    ▼
     ┌─────────────────┐  ┌─────────────────┐  ┌─────────────────┐
     │     tdl-tui     │  │    tdl-serve    │  │                 │
     │ ratatui 0.30.2  │  │ hyper 1 / http1 │  │                 │
     │ crossterm 0.29  │  │ localhost range │  │                 │
     └────────┬────────┘  └────────┬────────┘  │                 │
              │                    │           │                 │
              └────────────────────┴──────────►│   tdl-engine    │
                                               │ (headless core) │
                                               └────────┬────────┘
                                                        │
                              ┌─────────────────────────┼─────────────────────────┐
                              ▼                         ▼                         ▼
                     ┌─────────────────┐       ┌─────────────────┐       ┌─────────────────┐
                     │   tdl-storage   │──────►│    tdl-core     │──────►│  tdl-protocol   │
                     │ SQLite WAL,     │       │ domain models,  │       │ grammers 0.12.0 │
                     │ keyring/vault,  │       │ expr/template,  │       │ (pub(crate)),   │
                     │ LegacyMigrator  │       │ SafePath, tdata │       │ MediaLanePool   │
                     └────────┬────────┘       └─────────────────┘       └─────────────────┘
                              │                                                   ▲
                              └───────────────────────────────────────────────────┘

     ┌─────────────────┐  ┌─────────────────┐
     │   tdl-testkit   │  │    tdl-bench    │  Reproducible synthetic, fault-injection,
     │ dev/test mocks  │  │  (benchmark)    │  and extended transfer/TUI benchmarks
     └─────────────────┘  └─────────────────┘
```

### Headless & Supply-Chain Boundaries

- `tdl-engine`, `tdl-storage`, `tdl-core`, and `tdl-protocol` have **zero** terminal/UI dependencies (`clap`, `ratatui`, `crossterm`), **zero** HTTP server crates, **zero** `libsql-ffi`, and **zero** `openssl`/`openssl-sys` (enforced by `deny.toml`).
- `grammers-*` crates (`0.12.0`) are encapsulated strictly `pub(crate)` inside `tdl-protocol`; downstream crates interact solely with `MtprotoBackend`, `MediaPool`, `TdlSession`, and pure-domain descriptors.

---

## 2. Protocol Layer (`crates/tdl-protocol`)

Formalized in [ADR 0001](adr/0001-protocol-backend.md):

1. **Multi-Connection Isolation (`MediaLanePool` & `MediaLaneSession`)**:
   - Control-plane RPCs and update handling run on the main `SenderPool`.
   - File transfers acquire RAII `LaneLease`s from `MediaLanePool`, managing up to `max_lanes_per_dc` (default `8` via `--pool`) separate TCP sockets per DC, each with its own random `session_id`.
   - `MediaLaneSession` pins `media_only` `DcOption` endpoints when available, performs dedicated `PQInnerDataDc` (`dc = -|dc_id|`) DH key generation + `ImportAuthorization` for live foreign `media_only` DCs (with bounded 10s automatic fallback to primary DC lanes), and ignores primary-IP overwrites from `SenderPoolRunner::update_config`.
   - Transport framing uses CRC32-verified `transport::Full::new()`.
2. **Protocol Chunk Invariants (`chunk.rs`)**:
   - Enforces Telegram's 4 KiB / 1 MiB alignment (`offset % 4096 == 0`, `limit % 4096 == 0`, `1_048_576 % limit == 0`) and single-1 MiB-boundary rule (`offset / 1_048_576 == (offset + limit - 1) / 1_048_576`) with `MAX_DOWNLOAD_CHUNK_SIZE = 524_288`.
   - Uploads switch automatically from `upload.saveFilePart` to `upload.saveBigFilePart` above `10 MiB`.
3. **CDN, File References, Takeout, Proxy & NTP**:
   - `cdn.rs`: Verifies CDN RSA keys against `help.getCdnConfig`, runs anonymous DH without leaking user RPCs, decrypts AES-256-CTR (`iv[12..16] = ((offset / 16) as u32).to_be_bytes()`), verifies SHA-256 `FileHash` digests, handles `reuploadCdnFile`, and falls back to master-DC `upload.getFile` on mismatch.
   - `fileref.rs`: Tracks `OriginRef` to refresh expired file references transparently.
   - `takeout.rs`: Lock-free `init_takeout`, `invoke_with_takeout`, and `finish_takeout`.
   - `proxy.rs`: Ephemeral `127.0.0.1:0` authenticated SOCKS5 bridge tunneling over `socks5://`, `socks5h://`, `http://`, or `https://` (`tokio-rustls` + `rustls-native-certs`).
   - `ntp.rs`: SNTP clock-skew probe (`--ntp`).

---

## 3. Core Domain & Compatibility (`crates/tdl-core`)

- **Task State Machine (`domain.rs`)**: `Queued`, `Resolving`, `Running`, `Paused`, `WaitingRateLimit`, `Completed`, `Failed`, `Canceled`.
- **Evaluators (`expr.rs`, `template.rs`)**: Iterative-drop Go-compatible `expr` AST/evaluator and `text/template` + `tplfunc` renderer with output-size and recursion caps.
- **Parsers & Containment (`links.rs`, `export.rs`, `tdata.rs`, `path.rs`)**: Streaming JSON export parser, Telegram link parser (`t.me`, `tg://`, `/c/`, `?comment=`, `?thread=`), Telegram Desktop `tdata` reader, and `SafePath` canonical directory containment.

---

## 4. Storage & Secrets (`crates/tdl-storage`)

- **Single-Writer SQLite WAL (`writer.rs`, `pool.rs`)**: Serializes writes through a bounded background actor (`journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`) while serving concurrent CLI/TUI reads via `WalReadPool`.
- **Startup Reconciliation (`reconcile.rs`)**: Verifies `.part` files and header CRC32 checksums against persisted `ChunkBitmap` records on startup.
- **Zero-Secret Split (`secrets.rs`)**: Stores auth keys in OS Keychain (`keyring`) or a `0o600` `ChaCha20Poly1305` `vault.enc` (`HKDF` or `Argon2id`).
- **Legacy Importer (`legacy/`)**: Clean-room `bbolt` v2 reader, JSON `file` KV reader, and bounded zstd `.backup.tdl` / `.backup.tdl.enc` archive handler.

---

## 5. Transfer Engine, Range Server & UI (`tdl-engine`, `tdl-serve`, `tdl-cli`, `tdl-tui`)

- **Adaptive Scheduling (`pool.rs`, `adaptive.rs`, `scheduler.rs`, `disk.rs`)**: Combines global task limits (`--limit`), per-DC lane pools (`--pool`), `appConfig` active-operation caps, AIMD window sizing, `CooldownRegistry` (`FLOOD_WAIT_X`), gap-only resume scheduling (`plan_gap_chunks`), and bounded disk I/O (`pwrite` + `fsync` + atomic rename).
- **Event Bus (`events.rs`)**: Coalesced `EngineEvent` broadcast stream + `EngineSnapshot` pulls driving CLI, inline progress, and TUI consumers identically.
- **HTTP Range Server (`tdl-serve`)**: `127.0.0.1` HTTP/1.1 range server with `16 MiB` bounded chunk cache, Bearer auth, and `(dialog_id, message_id)` allowlist.
- **CLI & TUI (`tdl-cli`, `tdl-tui`)**: Strict `stdout`/`stderr` separation for automation and a 6-view non-blocking `ratatui` interface with panic/signal terminal restoration.
