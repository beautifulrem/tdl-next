# TDL Next Architecture

TDL Next (`beautifulrem/tdl`, branch `next`) is structured as a 9-member Rust Edition 2024 Cargo workspace (`8` crates under `crates/*` plus `benches/rust_baseline` [`tdl-bench`], `rust-version = "1.96"`, `AGPL-3.0-only`, `#![forbid(unsafe_code)]`) designed around **headless-first decoupling**, **multi-connection DC/media isolation**, **protocol-compliant chunk scheduling**, **transactional SQLite WAL persistence**, and **security-by-default**.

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
     │   tdl-testkit   │  │    tdl-bench    │  benches/rust_baseline: normalized Go parity
     │ dev/test mocks  │  │  (benchmark)    │  (S1-S13, F1-F4) + R5 extended suite
     └─────────────────┘  └─────────────────┘
```

### Headless Boundary Verification
- `tdl-engine`, `tdl-storage`, `tdl-core`, and `tdl-protocol` contain **zero** terminal/UI crates (`clap`, `ratatui`, `crossterm`), **zero** direct HTTP server crates (`axum`, `hyper/server`; `reqwest` pulls `hyper` HTTP client features transitively for `update`), **zero** `libsql-ffi`, and **zero** `openssl`/`openssl-sys` (enforced by `deny.toml`).
- `cargo tree -p tdl-engine -e normal` confirms no UI or HTTP server dependencies exist in the engine graph.
- `grammers-*` crates (`0.12.0`) are confined to `tdl-protocol` and kept strictly `pub(crate)`. Downstream crates depend only on `MtprotoBackend`, `MediaPool`, `TdlSession`, `ProtocolError`, and pure-domain descriptors.

---

## 2. Protocol Layer (`crates/tdl-protocol`)

Formalized in [ADR 0001](adr/0001-protocol-backend.md):

1. **Multi-Connection Isolation (`MediaLanePool` & `MediaLaneSession`)**:
   - Main RPC and update traffic runs on the primary `SenderPool`.
   - File transfers acquire RAII `LaneLease`s from `MediaLanePool`, which manages up to `max_lanes_per_dc` (default `4` in `MediaLaneConfig`, default `8` via `AppConfig::default().pool_size` / `--pool`) separate TCP sockets per DC, each with its own random `session_id` sharing the DC's immutable `auth_key`.
   - `MediaLaneSession` pins `media_only` `DcOption` endpoints when present, generates dedicated `PQInnerDataDc` (`dc = -|dc_id|`) `auth_key`s for live foreign `media_only` DCs (with automatic fallback to primary DC lanes), and ignores primary-IP overwrites from `SenderPoolRunner::update_config`.
   - Foreign-DC authorization (`auth.exportAuthorization` / `auth.importAuthorization`) is serialized per target `dc_id` without blocking other DCs.
   - Transport framing enforces `transport::Full::new()` (CRC32-checked) rather than `Intermediate` (see [ADR 0001 §3.2](adr/0001-protocol-backend.md#32-multi-connection-dc-lanes-medialanepool--media_only-isolation)).
2. **Protocol Chunk Rules (`tdl-protocol/src/chunk.rs`)**:
   - Download chunks enforce Telegram's 4 KiB / 1 MiB alignment (`offset % 4096 == 0`, `limit % 4096 == 0`, `1_048_576 % limit == 0`) and single-1 MiB-boundary invariant (`offset / 1_048_576 == (offset + limit - 1) / 1_048_576`).
   - Download chunk upper bound is `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (`512 KiB`) to stay safely below `grammers_mtproto::Message::MAX_BODY_SIZE` (`1_044_368`) without forking `grammers` (ADR 0001 §3.3).
   - Uploads switch automatically from `upload.saveFilePart` to `upload.saveBigFilePart` above `BIG_FILE_THRESHOLD` (`10 MiB`), using `MAX_UPLOAD_PART_SIZE = 524_288`.
3. **CDN, File References, Takeout, Proxy & NTP**:
   - `cdn.rs`: Validates CDN RSA keys against `help.getCdnConfig`, runs ephemeral DH over `Sender::connect(Full, Plain)` without sending user RPCs to CDN DCs, decrypts AES-256-CTR with `iv[12..16] = ((offset / 16) as u32).to_be_bytes()`, enforces SHA-256 `FileHash` checks, handles `reuploadCdnFile`, and falls back to master DC `upload.getFile` on hash/token failure.
   - `fileref.rs`: Tracks `OriginRef` for `FILE_REFERENCE_EXPIRED` refresh via `messages.getMessages` / `channels.getMessages`.
   - `takeout.rs`: Implements `init_takeout`, `invoke_with_takeout`, and `finish_takeout` without holding mutexes across RPCs (eliminating Go's `Takeout()` deadlock).
   - `proxy.rs`: `LoopbackSocksBridge` binds an ephemeral `127.0.0.1:0` SOCKS5 listener with random 128-bit credentials and tunnels upstream over `socks5://`, `socks5h://`, `http://`, or `https://` (`tokio-rustls` + `rustls-native-certs`; `tls_verify = false` is rejected).
   - `ntp.rs`: SNTP offset probe (`--ntp`) adjusts MTProto message IDs for skewed system clocks.

---

## 3. Core Domain & Compatibility (`crates/tdl-core`)

- **Task State Machine (`domain.rs`)**: `TransferTask` transitions through `Queued`, `Resolving`, `Running`, `Paused`, `WaitingRateLimit`, `Completed`, `Failed`, and `Canceled`.
- **Compatibility Evaluators**:
  - `expr.rs`: Clean-room Go `expr-lang/expr` AST/evaluator supporting `EnvMessage`, `UploadEnv`, `ForwardEnv`, and `ChatDialog` introspection (`-`).
  - `template.rs`: Clean-room Go `text/template` + `tplfunc` renderer (`filenamify`, `replace`, `snakecase`, `kebabcase`, `camelcase`, `format_binary_bytes`, `format_go_date`).
- **Parsers & Path Safety**:
  - `links.rs`: Parses `t.me/*`, `telegram.me/*`, `telegram.dog/*`, `tg://resolve`, `tg://privatepost`, `?comment=`, `?thread=`, and `/c/<id>/<msg>` links.
  - `export.rs`: Streaming parser for Telegram Desktop `result.json` and `tdl chat export` JSON files.
  - `tdata.rs`: Reads Telegram Desktop `tdata` (`key_data` / `D877...` / `MtpAuthorization` / `MtpConfig`), including Linux snap path expansion.
  - `path.rs`: `SafePath::resolve_contained` enforces canonical directory containment, symlink/dangling-symlink rejection, Windows reserved DOS name rejection, and filename sanitization.

---

## 4. Storage & Secrets (`crates/tdl-storage`)

- **Single-Writer SQLite WAL (`writer.rs`, `pool.rs`, `migrations.rs`)**:
  - Pragmas: `journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`.
  - All writes serialize through a bounded single-writer actor thread (`spawn_blocking` + `mpsc`), while CLI/TUI reads use concurrent `WalReadPool` connections.
  - Persists namespaces, non-secret `SessionSnapshot` metadata, `DcEndpointRecord`, `TransferTask` rows, chunk-level `ChunkBitmap` progress, and `transfer_history`.
  - `reconcile.rs`: Reconciles orphaned `.part` staging files vs SQLite state on startup.
- **Zero-Secret SQLite Split (`secrets.rs`, `fs_sec.rs`)**:
  - `SessionSnapshot` splits out `auth_key` material before writing to SQLite (`schema.sql` holds zero secrets).
  - `SecretStore` uses OS keychain (`keyring 4.2` pure-Rust stores: `apple-native-keyring-store`, `windows-native-keyring-store`, `zbus-secret-service-keyring-store`) with automatic fallback to `0o600` `ChaCha20Poly1305` `vault.enc` (`0o700` dir, `vault.lock` flock, `vault.key` + HKDF or `TDL_VAULT_PASSPHRASE` + `Argon2id`).
- **Legacy Importer (`legacy/`)**: Reads Go `bbolt` databases, `file` JSON KV, legacy `data.kv`, and `.backup.tdl` / `.backup.tdl.enc` archives (capped at `64 MiB` uncompressed zstd).

---

## 5. Transfer Engine & HTTP Range Server (`crates/tdl-engine`, `crates/tdl-serve`)

- **Hierarchical & Adaptive Concurrency (`pool.rs`, `adaptive.rs`, `rate_limit.rs`)**:
  - Enforces global task concurrency (`--limit`), per-DC media lane quotas (`--pool`), per-file worker concurrency (`--threads`), and `appConfig` queue gates (`small_queue_max_active_operations_count`, `large_queue_max_active_operations_count`).
  - `AdaptiveConcurrencyController` adjusts per-file in-flight windows using RTT and server feedback (`FLOOD_WAIT_X`, `FLOOD_PREMIUM_WAIT_X`, `CooldownRegistry`).
- **Chunk Scheduler & Bounded Disk I/O (`scheduler.rs`, `disk.rs`)**:
  - `plan_gap_chunks` resumes only missing chunks from persisted bitmaps.
  - `BoundedDiskWriter` / `BoundedDiskReader` bound buffered writes, verify `.part` header CRC32 (`compute_part_header_crc32`), `fsync`, and atomically rename to the `SafePath`-verified final path.
- **Application Services (`services/*.rs`)**: `auth`, `account`, `dl`, `up`, `forward`, `chat`, `migrate`, `update`, `doctor`, `mime`, `html`.
- **Event Bus (`events.rs`)**: Emits coalesced `EngineEvent`s (`TaskAdded`, `TaskStateChanged`, `TransferProgress`, `RateLimitWait`, `DcPoolMetrics`, `LogNotice`, `Error`) over a bounded `broadcast` channel plus `EngineSnapshot` pulls.
- **HTTP Range Server (`tdl-serve`)**: Consumes `EngineHandle` (`ServeMediaRangeReader`), `ServeAllowlist`, and `ServeAuthToken` over `127.0.0.1` using `hyper` HTTP/1.1, bounded `16 MiB` `ServerChunkCache`, RFC 9110 single/multipart `Range` + `If-Range`, and strict connection/header/idle timeouts.

---

## 6. Presentation Layers (`crates/tdl-cli`, `crates/tdl-tui`)

- **`tdl-cli`**: Built on `clap 4.6`, strictly separating primary/machine output (`stdout`) from interactive prompts, QR rendering, `tracing` logs, and `Viewport::Inline` progress (`stderr`). See [CLI Reference](cli.md).
- **`tdl-tui`**: Built on `ratatui 0.30.2` + `crossterm 0.29.0`, running a background `WorkerHandle` so UI frames stay responsive across all 6 views (`Transfers`, `Queue`, `History`, `Chats`, `Network`, `Accounts`) with panic/signal raw-mode cleanup. See [Fullscreen TUI](tui.md).
