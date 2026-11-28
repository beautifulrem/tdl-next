# ADR 0001: Rust MTProto protocol backend and transfer transport

- **Status:** Accepted. Verified offline with `crates/tdl-testkit` and live against Telegram production DCs.
- **Date:** 2026-11-26
- **Scope:** `tdl-protocol`, `tdl-testkit`
- **Supersedes:** the Go `gotd/td v0.140.0` transport layer (`Go` archive branch, commit `77cb441be6`)

## Context

tdl-next needs a pure-Rust, headless `tdl-protocol` crate, licensed `AGPL-3.0-only`. It must follow Telegram's published specifications (`core.telegram.org/api/files`, `api/optimisation`, `api/datacenter`, `api/file-references`, `cdn`, `api/takeout`, `api/errors`) and fix the following problems in the Go implementation:

1. One DC pool carried RPCs, updates and media together (`core/dcpool/dcpool.go`) and ignored `media_only` DCs.
2. `Takeout()` was not reentrant and could deadlock itself (`core/dcpool/dcpool.go:113-130`).
3. TLS certificate verification was disabled for HTTPS proxies (`InsecureSkipVerify: true` in `core/util/netutil/netutil.go:11-15`).
4. Link parsing was wrong in places (`core/util/tutil/tutil.go`). For example, `/c/<id>/<msg>?comment=<cid>` passed `"c"` instead of the numeric channel ID.

The choice is also constrained by supply-chain and license policy (`deny.toml`): the project is `AGPL-3.0-only`, `openssl-sys` is not allowed, `webpki-roots` (`CDLA-Permissive-2.0`) is not on the license allowlist, git dependencies and forks are not allowed, and `unsafe` code is forbidden.

## Options considered

### Option A: `Lonami/grammers 0.12.0` (`MIT OR Apache-2.0`). Selected.

- Pure Rust, edition 2024, `#![deny(unsafe_code)]`, TL schema layer 234.
- A mature MTProto 2.0 implementation (`grammers-mtproto`, `grammers-mtsender`, `grammers-crypto`) with rolling server salts, acks, 2FA SRP helpers, and request pipelining through `SenderPoolHandle::invoke_in_dc`.
- `grammers-session` with `default-features = false` builds without the C `libsql-ffi` dependency.
- Needs clean-room additions in `tdl-protocol`: multiple connections per DC (`MediaLanePool`), `media_only` pinning (`MediaLaneSession`), HTTP/HTTPS `CONNECT` proxies with strict TLS (`LoopbackSocksBridge`), `CdnClient`, `OriginRef` refresh, `InvokeWithTakeout`, and a 512 KiB chunk ceiling.

### Option B: `ankit-chaubey/ferogram 0.6.7` (`MIT OR Apache-2.0`). Rejected.

An audit of `ferogram-0.6.7` from the local Cargo registry found:

- `cdn_download.rs:112-130` skips the mandatory SHA-256 `FileHash` check, which violates `core.telegram.org/cdn`.
- `ferogram-crypto-0.6.7/src/aes.rs:59-63` computes `ctr_iv_at_offset` with `u128::wrapping_add(block_offset)` instead of replacing `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`. This corrupts decryption whenever `encryption_iv[12..16] != [0; 4]`.
- No HTTP/HTTPS `CONNECT` proxy support, and little production use (38 stars, one author).

### Option C: `TelegramMessenger/mtproto-engine`, `tdlib/td`, or custom MTProto crypto. Rejected.

- `TelegramMessenger/mtproto-engine` is `publish = false` and licensed `GPL-2.0` only, which is incompatible with `AGPL-3.0`.
- `tdlib/td` is a C++ library (`BSL-1.0`) and would need C++ FFI and cross-compilation toolchains.
- Writing MTProto 2.0 crypto from scratch was rejected on security grounds in favor of audited primitives with verified protocol behavior.

### Option D: a permanent Go sidecar (`gotd/td`). Rejected.

It would give up single-binary deployment, memory efficiency, and a single async scheduler.

## Decision

Use `grammers 0.12.0` behind a `tdl-protocol` crate boundary, with the extensions below.

### Crate boundary: no `grammers-*` leakage

- `crates/tdl-protocol` keeps all `grammers-*` types `pub(crate)`.
- `tdl-engine`, `tdl-cli` and `tdl-tui` use only `tdl-protocol`'s own API: `MtprotoBackend`, `MediaPool`, `TdlSession`/`SessionSnapshot`, `ProxyConfig`, `ProtocolError`, and plain data types (`FileLocation`, `OriginRef`, `CdnRedirectInfo`, `ParsedLink`). `tdl-testkit` also uses `tdl-protocol`'s API, but depends on `grammers-mtproto`, `grammers-crypto` and `grammers-tl-types` directly to implement its mock servers.
- `TdlSession` wraps an internal `GrammersSessionAdapter`, so the `grammers_session::Session` trait never appears on a public type.

### Multiple connections per DC and `media_only` isolation

`grammers-mtsender`'s `SenderPool` keeps at most one TCP connection per DC (`sender_pool.rs:334`), and `update_config` drops `media_only` and `cdn` DCs (`sender_pool.rs:480`).

`tdl-protocol` therefore separates the main RPC/updates `SenderPool` from a `MediaLanePool`, which runs up to `max_lanes_per_dc` isolated `SenderPool`s per DC. The library default is 4; the CLI sets it from `--pool`, whose default is 8.

- Each lane opens its own TCP socket with an independent random `session_id` (through `mtp::Encrypted::build().finish(auth_key)`). Lanes share only the DC's immutable `auth_key`, which avoids `AUTH_KEY_DUPLICATED`.
- Each lane uses a `MediaLaneSession`. It pins the DC's `media_only` `SocketAddr` (or the primary address if there is none) and ignores IP overwrites from `update_config`, while still persisting newly generated `auth_key`s.
- Foreign-DC authorization (`auth.exportAuthorization` and `auth.importAuthorization`) is serialized per target DC through `auth_locks[dc_id]`, without blocking other DCs.
- Leases are RAII (`LaneLease`, with an `AtomicUsize` `in_flight` counter), so cancellation always returns the count to 0.
- Two or more requests can be pipelined over one socket with `SenderPoolHandle::invoke_in_dc`.

All connections use `transport::Full::new()`, not `Intermediate`. In `grammers-mtproto 0.12.0`, `Intermediate` has an unpatched frame-length check (`buffer.len() < len` instead of `4 + len`, `src/transport/intermediate.rs:62`).

### 512 KiB chunk ceiling instead of 1 MiB

Unpatched `grammers-mtproto 0.12.0` defines `MAX_REQUEST_SIZE = 1_044_368` (`Message::MAX_BODY_SIZE` in `manual_tl.rs:53`) and runs `assert!(len < Message::MAX_BODY_SIZE)` in `Message::deserialize`.

Framing measured with `cargo test -p tdl-testkit --test poc_chunk_bench`:

| Quantity | Bytes |
|---|---|
| `grammers_mtproto::MAX_REQUEST_SIZE` | 1,044,368 |
| Serialized `upload.file` TL body for a 1 MiB (1,048,576-byte) chunk | 1,048,592 |
| Serialized `rpc_result` envelope (`12 + 1,048,592`) | 1,048,604 |
| Overflow above `Message::MAX_BODY_SIZE` | +4,236 |

A full 1 MiB download response therefore always panics in unpatched `grammers-mtproto 0.12.0`.

Multi-lane loopback TCP throughput, 16 MiB as 32 × 512 KiB chunks, encrypted MTProto 2.0 with `Full` CRC32 framing:

| Lanes | Release build | Debug build |
|---|---|---|
| 1 | 60.69 ms (263.63 MiB/s) | 3,213 ms (4.98 MiB/s) |
| 2 | 59.78 ms (267.65 MiB/s) | 1,856 ms (8.62 MiB/s) |
| 4 | 60.00 ms (266.67 MiB/s) | 1,884 ms (8.49 MiB/s) |
| 8 | 60.81 ms (263.13 MiB/s) | 2,164 ms (7.40 MiB/s) |

The debug build is CPU-bound in unoptimized (`opt-level = 0`) software AES-IGE.

With 60 ms of simulated latency per chunk and 4 lanes (`poc_1`), 4 × 512 KiB chunks complete concurrently over 4 TCP sockets (`max_concurrent_connections >= 4`, `distinct_session_ids >= 4`), giving close to 4× concurrency on latency.

Decision: standardize on `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (512 KiB) in `tdl-protocol::chunk`. This matches Telegram's 512 KiB upload part limit and stays under 1,044,368 bytes without vendoring or forking `grammers-mtproto`. Telegram's 4 KiB / 1 MiB alignment rules and the single-1-MiB-boundary rule (`offset / 1_048_576 == (offset + limit - 1) / 1_048_576`) are enforced as well.

### Proxy tunneling and strict TLS

`grammers-mtsender 0.12.0` (`NetStream`) supports only `socks5://`.

- `LoopbackSocksBridge` listens on an ephemeral `127.0.0.1:0` RFC 1928/1929 SOCKS5 port, protected by a random 128-bit hex username and password per instance, and forwards upstream over `socks5://`, `socks5h://`, `http://` or `https://`.
- TLS uses `tokio-rustls` (`ring`) with `rustls-native-certs`. This respects the OS certificate store and passes `deny.toml` without the `CDLA-Permissive-2.0` exception that `webpki-roots` would need. `tls_verify = false` is rejected. An optional `custom_ca_pem` supports enterprise or test CAs without turning verification off.

### CDN downloads, takeout and file references

- `CdnClient` fetches the PEM RSA keys from `help.getCdnConfig` and checks PKCS#1/SPKI `(n, e)` fingerprints. It runs the 3-step DH exchange directly over `Sender::connect(Full, Plain)` and `Sender::connect_with_auth`, and never sends `help.getConfig` or user information to CDN DCs. It decrypts AES-256-CTR by replacing `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`, verifies SHA-256 `FileHash`es (fetching them with `upload.getCdnFileHashes` if they are missing), handles `cdnFileReuploadNeeded` with `upload.reuploadCdnFile`, and falls back to `upload.getFile` on the main DC on `CdnHashMismatch` or token errors.
- Takeout: `init_takeout_session`, `InvokeWithTakeout` and `finish_takeout_session` run without holding a mutex across network I/O.
- File references: an `OriginRef` is stored with each `MediaSummary`, so `FILE_REFERENCE_EXPIRED` triggers a `messages.getMessages` or `channels.getMessages` refresh before the retry.

## Consequences

- Download chunks are capped at 512 KiB, so `-s`/`--size` cannot be raised to 1 MiB. Revisit this only if live WAN profiling shows the ceiling is a bottleneck that justifies carrying an audited `grammers-mtproto` patch.
- `tdl-protocol` owns and maintains the extensions listed under Option A on top of `grammers`. Upgrading `grammers` means re-checking them, along with the `SenderPool` and `Intermediate` transport limitations they work around.
- Because `grammers-*` types do not leave `tdl-protocol`, the backend can be patched or replaced without changing `tdl-engine`, `tdl-cli` or `tdl-tui`.
- No Go code remains in the build. The application is a single Rust binary with one async runtime.

## Verification

| Tier | Result | Evidence |
|---|---|---|
| Offline protocol PoC (`crates/tdl-testkit`) | Pass: 17/17 PoC scenarios, plus property and unit suites | A real loopback MTProto 2.0 TCP cluster (`MockTelegramCluster`) and mock SOCKS5/HTTP/HTTPS proxies (`rcgen`). Covers multiple connections to one DC (at least 4 sockets and 4 `session_id`s), `media_only` routing, `FILE_MIGRATE_2`, 512 KiB alignment and 1 MiB rejection, pipelined `saveFilePart`/`saveBigFilePart`, media groups, strict TLS proxy rejection and acceptance, cancel and resume, `FILE_REFERENCE_EXPIRED`, `FLOOD_WAIT`/`FLOOD_PREMIUM_WAIT`, `invokeWithTakeout`, and the CDN path (RSA and DH, AES-256-CTR, `FileHash` tamper detection, main-DC fallback). |
| Live Telegram PoC (`crates/tdl-protocol/tests/live_poc.rs`, `tests/e2e/live/test_live_telegram.py`) | Pass: 1/1 `live_poc`, 4/4 `live_telegram` E2E | Run against production Telegram DCs: home DC 5, plus cross-DC `media_only` DC 1 through a `PQInnerDataDc` (`dc = -dc_id`) DH handshake and `ImportAuthorization`. These tests are opt-in (`#[ignore]`, `TDL_LIVE_TESTS=1`) so CI runs without credentials stay deterministic. |
