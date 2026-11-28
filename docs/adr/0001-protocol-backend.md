# ADR 0001: Rust MTProto Protocol Backend & Transfer Transport Architecture

- **Status:** Accepted (Verified offline via `crates/tdl-testkit` and live against Telegram production DCs)
- **Date:** 2026-11-26
- **Scope:** `tdl-protocol`, `tdl-testkit`
- **Supersedes / Replaces:** Legacy Go `gotd/td v0.140.0` transport layer (`Go` archive branch @ `77cb441be6`)

---

## 1. Context

`tdl-next` (`beautifulrem/tdl-next`) implements a pure-Rust, headless-first `tdl-protocol` crate licensed under `AGPL-3.0-only`. The protocol layer must satisfy Telegram's official specifications (`core.telegram.org/api/files`, `api/optimisation`, `api/datacenter`, `api/file-references`, `cdn`, `api/takeout`, `api/errors`) while resolving reliability and security defects present in the legacy Go implementation:

1. **Single DC pool mixing RPC/updates and media** (`core/dcpool/dcpool.go`), ignoring `media_only` DCs.
2. **Non-reentrant `Takeout()` self-deadlock** (`core/dcpool/dcpool.go:113-130`).
3. **Disabled TLS certificate verification** (`InsecureSkipVerify: true` in `core/util/netutil/netutil.go:11-15`) on HTTPS proxies.
4. **Link parsing defects** (`core/util/tutil/tutil.go`), e.g., `/c/<id>/<msg>?comment=<cid>` passing `"c"` instead of the numeric channel ID.
5. **Strict supply-chain and license compliance** (`deny.toml`: `AGPL-3.0-only`, no `openssl-sys`, no `webpki-roots` `CDLA-Permissive-2.0`, no git fork dependencies, `#![forbid(unsafe_code)]`).

---

## 2. Options Considered

### Option A: `Lonami/grammers 0.12.0` (`MIT OR Apache-2.0`) — **SELECTED**
- Pure Rust Edition 2024, `#![deny(unsafe_code)]`, Layer 234 TL schema.
- Mature MTProto 2.0 state machine (`grammers-mtproto`, `grammers-mtsender`, `grammers-crypto`), rolling server salts, acks, 2FA SRP helpers, and `SenderPoolHandle::invoke_in_dc` pipelining.
- `grammers-session` with `default-features = false` compiles pure Rust with zero C `libsql-ffi` dependencies.
- Requires targeted clean-room extensions in `tdl-protocol` (multi-connection `MediaLanePool`, `MediaLaneSession` for `media_only` pinning, `LoopbackSocksBridge` for HTTP/HTTPS CONNECT + strict TLS, `CdnClient`, `OriginRef` refresh, `InvokeWithTakeout`, and `512 KiB` chunk ceiling).

### Option B: `ankit-chaubey/ferogram 0.6.7` (`MIT OR Apache-2.0`) — **REJECTED**
- Audited in `~/.cargo/registry/src/.../ferogram-0.6.7`:
  - `cdn_download.rs:112-130` omits **mandatory SHA-256 `FileHash` verification** (`core.telegram.org/cdn` violation).
  - `ferogram-crypto-0.6.7/src/aes.rs:59-63` computes `ctr_iv_at_offset` using `u128::wrapping_add(block_offset)` instead of replacing `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`, corrupting decryption whenever `encryption_iv[12..16] != [0; 4]`.
  - Lacks HTTP/HTTPS `CONNECT` proxy support and has minimal production track record (38 stars, single author).

### Option C: `TelegramMessenger/mtproto-engine` / `tdlib/td` / Custom MTProto Crypto — **REJECTED**
- `TelegramMessenger/mtproto-engine`: `publish = false` and `GPL-2.0`-only `LICENSE` (incompatible with `AGPL-3.0`).
- `tdlib/td`: C++ library (`BSL-1.0`) requiring C++ FFI and cross-compilation toolchains.
- Custom MTProto 2.0 crypto from scratch: rejected on security grounds in favor of audited cryptographic primitives with verified protocol compliance.

### Option D: Permanent Go Sidecar (`gotd/td`) — **REJECTED**
- Defeats single-binary Rust deployment, memory efficiency, and unified async scheduling.

---

## 3. Architectural Decisions

### 3.1 Crate Boundary & Zero `grammers-*` Leakage
- `crates/tdl-protocol` keeps **all `grammers-*` types strictly `pub(crate)`**.
- Downstream crates (`tdl-engine`, `tdl-testkit`, `tdl-cli`, `tdl-tui`) interact exclusively through `MtprotoBackend`, `MediaPool`, `TdlSession` / `SessionSnapshot`, `ProxyConfig`, `ProtocolError`, and pure-domain descriptors (`FileLocation`, `OriginRef`, `CdnRedirectInfo`, `ParsedLink`).
- `TdlSession` wraps an internal `GrammersSessionAdapter` so even the `grammers_session::Session` trait is never exposed on public structs.

### 3.2 Multi-Connection DC Lanes (`MediaLanePool`) & `media_only` Isolation
- `grammers-mtsender`'s `SenderPool` maintains at most 1 TCP connection per DC (`sender_pool.rs:334`) and `update_config` strips `media_only` and `cdn` DCs (`sender_pool.rs:480`).
- **Decision:** `tdl-protocol` separates the **main RPC/updates `SenderPool`** from **`MediaLanePool`**, which spawns up to `max_lanes_per_dc` (default 4) isolated `SenderPool`s per DC:
  - Each lane creates a separate TCP socket and an independent random `session_id` (via `mtp::Encrypted::build().finish(auth_key)`), sharing only the immutable DC `auth_key` (avoiding `AUTH_KEY_DUPLICATED`).
  - Each lane uses `MediaLaneSession`, pinning the DC's `media_only` `SocketAddr` (falling back to primary if absent) and ignoring `update_config` IP overwrites while still persisting newly generated `auth_key`s.
  - Foreign-DC authorization (`auth.exportAuthorization` + `auth.importAuthorization`) is serialized per target `dc_id` via `auth_locks[dc_id]` without blocking other DCs.
  - Leases are RAII (`LaneLease` with `AtomicUsize` `in_flight`), ensuring cancellation drops in-flight counts cleanly to `0`.
  - Multiple requests (`>= 2`) pipeline concurrently over a single socket via `SenderPoolHandle::invoke_in_dc`.
- **Transport Safety:** Enforces `transport::Full::new()` across all connections rather than `Intermediate` (which has an unpatched `buffer.len() < len` vs `4 + len` frame-length check in `grammers-mtproto 0.12.0/src/transport/intermediate.rs:62`).

### 3.3 `512 KiB` vs `1 MiB` Chunk Ceiling (Measured PoC Evidence)
- Unpatched `grammers-mtproto 0.12.0` defines `MAX_REQUEST_SIZE = 1_044_368` (`Message::MAX_BODY_SIZE` in `manual_tl.rs:53`) and executes `assert!(len < Message::MAX_BODY_SIZE)` during `Message::deserialize`.
- **Measured Framing Check (`cargo test -p tdl-testkit --test poc_chunk_bench`):**
  - `grammers_mtproto::MAX_REQUEST_SIZE` = **`1,044,368` bytes**
  - Serialized `1 MiB` (`1,048,576`-byte) `upload.file` TL body = **`1,048,592` bytes**
  - Serialized `rpc_result` envelope (`12 + 1,048,592`) = **`1,048,604` bytes**
  - **Overflow:** **`+4,236` bytes** above `Message::MAX_BODY_SIZE`, causing a guaranteed runtime panic on full 1 MiB download responses in unpatched `grammers-mtproto 0.12.0`.
- **Measured Multi-Lane Loopback TCP Throughput (`16 MiB = 32 x 512 KiB` chunks, encrypted MTProto 2.0 + `Full` CRC32):**
  - **Release (`--release`):**
    - `lanes = 1`: `60.69 ms` (`263.63 MiB/s`)
    - `lanes = 2`: `59.78 ms` (`267.65 MiB/s`)
    - `lanes = 4`: `60.00 ms` (`266.67 MiB/s`)
    - `lanes = 8`: `60.81 ms` (`263.13 MiB/s`)
  - **Debug (unoptimized software AES-IGE):** `lanes = 1`: `3,213 ms` (`4.98 MiB/s`), `lanes = 2`: `1,856 ms` (`8.62 MiB/s`), `lanes = 4`: `1,884 ms` (`8.49 MiB/s`), `lanes = 8`: `2,164 ms` (`7.40 MiB/s`) (CPU-bound in `opt-level = 0` AES-IGE).
  - **Constrained Latency (`poc_1`, `60 ms` simulated chunk latency, `4` lanes):** `4 x 512 KiB` completes concurrently across 4 TCP sockets (`max_concurrent_connections >= 4`, `distinct_session_ids >= 4`), achieving near-`4x` latency concurrency.
- **Decision:** Standardize on **`MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (`512 KiB`)** in `tdl-protocol::chunk` (matching Telegram's `512 KiB` upload part limit and staying cleanly under `1,044,368` without vendoring or forking `grammers-mtproto`), while enforcing Telegram's 4 KiB / 1 MiB alignment rules and single-1 MiB-boundary invariant (`offset / 1_048_576 == (offset + limit - 1) / 1_048_576`). Revisit only if live WAN profiling later proves a bottleneck that justifies carrying an audited `grammers-mtproto` patch.

### 3.4 Proxy Tunneling (`LoopbackSocksBridge`) & Strict TLS
- `grammers-mtsender 0.12.0` (`NetStream`) supports only `socks5://`.
- **Decision:** `LoopbackSocksBridge` binds an ephemeral `127.0.0.1:0` RFC 1928/1929 SOCKS5 listener protected by random per-instance 128-bit hex `username:password` credentials, forwarding upstream over `socks5://`, `socks5h://`, `http://`, or `https://`.
- **TLS Root Store:** Uses `tokio-rustls` (`ring`) + `rustls-native-certs` (respecting OS certificate stores and passing `deny.toml` without `CDLA-Permissive-2.0` exceptions required by `webpki-roots`). `tls_verify = false` is rejected; optional `custom_ca_pem` is supported for enterprise/test CAs without disabling verification.

### 3.5 Encrypted CDN Verification, Takeout & File References
- **`CdnClient`:** Fetches `help.getCdnConfig` PEM RSA keys, verifies PKCS#1/SPKI `(n, e)` fingerprints, executes 3-step DH directly over `Sender::connect(Full, Plain)` + `Sender::connect_with_auth` (never sending `help.getConfig` or user info to CDN DCs), decrypts AES-256-CTR by replacing `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`, verifies SHA-256 `FileHash`es (`upload.getCdnFileHashes` if absent), handles `cdnFileReuploadNeeded` -> `upload.reuploadCdnFile`, and falls back automatically to master-DC `upload.getFile` on `CdnHashMismatch` or token errors.
- **`Takeout`:** `init_takeout_session`, `InvokeWithTakeout`, and `finish_takeout_session` execute without holding mutexes across network I/O.
- **`OriginRef`:** Stored alongside `MediaSummary` so `FILE_REFERENCE_EXPIRED` triggers `messages.getMessages` / `channels.getMessages` refresh before retrying.

---

## 4. Verification Status

| Tier | Status | Evidence |
|---|---|---|
| **Offline Protocol PoC (`crates/tdl-testkit`)** | **PASS (17/17 PoC scenarios + property & unit suites)** | Real loopback MTProto 2.0 TCP cluster (`MockTelegramCluster`) + mock SOCKS5/HTTP/HTTPS (`rcgen`) proxies verifying multi-conn same-DC (`>= 4` sockets & `session_id`s), `media_only` routing, `FILE_MIGRATE_2`, `512 KiB` alignment & 1 MiB rejection, pipelined `saveFilePart`/`saveBigFilePart`, media groups, strict TLS proxy rejection/acceptance, cancellation/resume, `FILE_REFERENCE_EXPIRED`, `FLOOD_WAIT`/`FLOOD_PREMIUM_WAIT`, `invokeWithTakeout`, and CDN RSA+DH + AES-256-CTR + `FileHash` tamper detection + master-DC fallback. |
| **Live Telegram Network PoC (`crates/tdl-protocol/tests/live_poc.rs` & `tests/e2e/live/test_live_telegram.py`)** | **PASS (`1/1` `live_poc` + `4/4` `live_telegram` E2E)** | Verified against production Telegram DCs (`home_dc = 5` + cross-DC `media_only` DC 1 via `PQInnerDataDc` `dc = -|dc_id|` DH handshake + `ImportAuthorization`). Kept opt-in (`#[ignore]` / `TDL_LIVE_TESTS=1`) so unauthenticated CI runs deterministically. |
