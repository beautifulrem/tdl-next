# ADR 0001: Rust MTProto protocol backend and transfer transport

**English** · [简体中文](../zh/adr/0001-protocol-backend.md)

- **Status:** Accepted
- **Date:** 2026-11-26
- **Scope:** `tdl-protocol`, `tdl-testkit`
- **Supersedes:** Go `gotd/td v0.140.0` transport (`Go` archive branch, commit `77cb441be6`)

## Context

`tdl-next` (`tdln`) requires a pure-Rust, headless `tdl-protocol` crate compatible with `AGPL-3.0-only` and `unsafe_code = "forbid"`. It must satisfy Telegram's transfer specifications (`core.telegram.org/api/files`, `api/optimisation`, `api/datacenter`, `api/file-references`, `cdn`, `api/takeout`) while resolving architectural limitations of the legacy Go client:

1. Control RPCs, updates, and media transfers shared a single connection pool per DC and ignored `media_only` endpoints.
2. `Takeout()` held locks across network calls and could deadlock on fallback paths.
3. HTTPS proxy transport disabled TLS verification (`InsecureSkipVerify: true`).
4. Private channel comment links (`/c/<id>/<msg>?comment=<cid>`) misparsed `"c"` as a public username.

Supply-chain policy (`deny.toml`) additionally bans `openssl-sys`, disallows `CDLA-Permissive-2.0` (`webpki-roots`), and restricts dependencies to published crates.io releases.

## Options considered

### Option A: `grammers 0.12.0` (`MIT OR Apache-2.0`) — Selected

- Pure Rust, Edition 2024, `#![deny(unsafe_code)]`, TL layer 234.
- Mature MTProto 2.0 transport (`grammers-mtproto`, `grammers-mtsender`, `grammers-crypto`) with server-salt rotation, message acknowledgements, 2FA SRP-6a helpers, and request pipelining.
- `grammers-session` with `default-features = false` omits C `libsql` bindings.
- Requires clean-room extensions inside `tdl-protocol` for multi-connection media pools, `media_only` endpoint pinning, HTTP/HTTPS `CONNECT` proxies, CDN verification, `OriginRef` refresh, `InvokeWithTakeout`, and a 512 KiB download chunk ceiling.

### Option B: Alternative crates.io MTProto libraries — Rejected

Other pure-Rust MTProto crates evaluated at design time lacked required security and transport invariants:

- Missing mandatory SHA-256 `FileHash` verification on CDN responses (`core.telegram.org/cdn`).
- Non-conformant AES-256-CTR offset counter derivation (wrapping 128-bit integer addition instead of replacing `iv[12..16]` with big-endian `((offset / 16) as u32)`), corrupting chunks whenever `encryption_iv[12..16]` is non-zero.
- No HTTP or HTTPS `CONNECT` proxy support.

### Option C: `mtproto-engine`, `tdlib`, or custom MTProto cryptography — Rejected

- `TelegramMessenger/mtproto-engine` is unpublished and `GPL-2.0`-only (incompatible with `AGPL-3.0-only`).
- `tdlib` (`C++`, `BSL-1.0`) introduces heavy C++ FFI and cross-compilation complexity.
- Implementing custom MTProto 2.0 cryptography from scratch was rejected in favor of audited primitives.

### Option D: Go sidecar (`gotd/td`) — Rejected

Forfeits single-binary distribution, unified async cancellation, and low memory overhead.

## Decision

Wrap `grammers 0.12.0` behind an opaque `tdl-protocol` boundary with the extensions below.

### 1. Strict crate encapsulation

All `grammers-*` types remain `pub(crate)` inside `tdl-protocol`. Downstream crates (`tdl-core`, `tdl-storage`, `tdl-engine`, `tdl-serve`, `tdl-tui`, `tdl-cli`) interact exclusively with `MtprotoBackend`, `MediaPool`, `TdlSession`, `SessionSnapshot`, `ProxyConfig`, and protocol-neutral structs (`FileLocation`, `OriginRef`, `CdnRedirectInfo`, `ParsedLink`).

### 2. Multi-connection `MediaLanePool` & `media_only` isolation

Because `grammers-mtsender`'s `SenderPool` maintains one TCP socket per DC and strips `media_only` / `cdn` flags during config updates, `tdl-protocol` pairs a control `SenderPool` with a dedicated `MediaLanePool` (`1..=64` lanes per DC via `--pool`, default `8`):

- Each lane opens an independent TCP connection and random MTProto `session_id` over `transport::Full` (avoiding an upstream frame-length check issue in `transport::Intermediate` 0.12.0) while sharing the DC's `auth_key`.
- `MediaLaneSession` pins `media_only` endpoints (preserving dual-stack IPv4/IPv6 endpoint tables across snapshots) and authorizes foreign DCs via serialized per-DC `PQInnerDataDc` (`dc = -|dc_id|`) + `exportAuthorization` / `importAuthorization`.
- `LaneLease` uses RAII drop guards so canceled transfers never leak active lane counts.

### 3. 512 KiB download chunk ceiling

`grammers-mtproto 0.12.0` enforces `Message::MAX_BODY_SIZE = 1_044_368` bytes during deserialization:

| Quantity | Bytes |
|---|---:|
| `grammers_mtproto::MAX_REQUEST_SIZE` (`Message::MAX_BODY_SIZE`) | 1,044,368 |
| Serialized `upload.file` TL body for a 1 MiB (`1,048,576`-byte) chunk | 1,048,592 |
| Serialized `rpc_result` envelope (`12 + 1,048,592`) | 1,048,604 |
| Overflow above `Message::MAX_BODY_SIZE` | +4,236 |

`tdl-protocol::chunk` therefore standardizes on `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (512 KiB), matching Telegram's 512 KiB upload part limit while enforcing `4096`-byte alignment and single-`1 MiB`-boundary rules without patching `grammers-mtproto`.

### 4. Verified proxy bridge, CDN client, Takeout, and `OriginRef`

- **Proxies:** `LoopbackSocksBridge` exposes a per-instance authenticated `127.0.0.1:0` SOCKS5 endpoint and tunnels upstream over `socks5://`, `socks5h://`, `http://`, or `https://` (`tokio-rustls` + `rustls-native-certs`, failing closed on empty root stores or `tls_verify = false`).
- **CDN (`cdn/`):** Validates RSA public key fingerprints against `help.getCdnConfig`, runs a dedicated 3-step DH exchange without user RPCs, decrypts AES-256-CTR (`iv[12..16]`), verifies every block against SHA-256 `FileHash` digests fetched via authorized primary-DC lanes, and falls back to `upload.getFile` on mismatch.
- **Takeout & `OriginRef`:** `Takeout` wrappers hold no lock across I/O, and `OriginRef` refreshes expired file references via `messages.getMessages` / `channels.getMessages`.

## Consequences & verification

- `-s` / `--size` (`TDLN_SIZE`) is capped at `524288` bytes (512 KiB).
- Upgrading `grammers` is localized to `crates/tdl-protocol` and `crates/tdl-testkit`.
- Verified continuously by `tdl-testkit` loopback MTProto/CDN/proxy suites (`cargo test -p tdl-testkit --locked`), offline `tdl-mock-dc` E2E tiers, and opt-in live Telegram suites (`TDLN_LIVE_TEST=1` and `TDLN_LIVE_TESTS=1`).
