# TDL Next — Consolidated Protocol, Ecosystem & Architecture Research

> **Status:** Complete & Verified  
> **Scope:** Telegram Official Specifications (`core.telegram.org`), Rust MTProto Backend Evaluation (`grammers 0.12.0` vs `ferogram 0.6.7` vs `TelegramMessenger/mtproto-engine` vs `tdlib/td`), Go Baseline Audit (`beautifulrem/tdl` @ `77cb441be6`), All 25 Reference Repositories/Specifications, and Rust Systems Architecture for TDL Next.  
> **Verification Policy:** Commit SHAs, tags, dates, SPDX licenses, and protocol behaviors below were directly verified against `core.telegram.org`, `crates.io`, `codeberg.org`, `github.com`, local Cargo registry sources (`grammers-*-0.12.0`, `ferogram-*-0.6.7`), and `/Volumes/Remi/tdl`.

---

## 1. Telegram Official Specifications (`core.telegram.org`)

### 1.1 MTProto 2.0 Transports, Datacenters & Connection Isolation
| Area | Specification & Verified Constraints | Primary Source |
|---|---|---|
| **TCP Transports** | Supports **Abridged** (`0xef` header, 1B/4B length), **Intermediate** (`0xeeeeeeee`, 4B LE length), **Padded Intermediate** (`0xdddddddd`, random padding), and **Full** (`len + seqno + payload + crc32`). Obfuscation2 (`obfuscated2`) wraps headers in AES-256-CTR. Note: unpatched `grammers-mtproto 0.12.0` `Intermediate::unpack` checks `buffer.len() < len` instead of `4 + len`; `Full` (`full.rs:87`) performs exact bounds + CRC32 verification and is therefore required. | `core.telegram.org/mtproto`, `core.telegram.org/mtproto/mtproto-transports` |
| **DC Configuration** | `help.getConfig` returns `dc_options: Vector<DcOption>` with flags `ipv6`, `media_only` (`flags.1`), `tcpo_only` (`flags.2`), `cdn` (`flags.3`), `static` (`flags.4`), `this_port_only` (`flags.5`), plus `this_dc`, `webfile_dc_id`, and `tmp_sessions`. | `core.telegram.org/api/datacenter`, `core.telegram.org/api/config` |
| **Media vs RPC Isolation** | Telegram explicitly specifies running `upload.getFile`, `upload.saveFilePart`, `upload.saveBigFilePart`, and `upload.getWebFile` over **separate `session_id`s and separate TCP sockets** sharing the DC's `auth_key_id` (no updates carried, no separate login needed). When a `DcOption` has `media_only` set for the target `dc_id`, file transfer queries MUST prefer that endpoint. | `core.telegram.org/api/files`, `core.telegram.org/api/optimisation` |
| **Connection Pooling & Pipelining** | Downloads benefit from **multiple parallel TCP connections** per media DC; uploads saturate efficiently when **pipelining >= 2 concurrent in-flight RPCs** per connection. Idle transfer sessions should be closed when transfers finish. | `core.telegram.org/api/optimisation` |
| **Rolling Server Salts** | Server salts expire every **1 hour**. Clients should pre-fetch `get_future_salts` (e.g., 64 salts) and select the active salt with the longest remaining lifespan to prevent `bad_server_salt` stalls. | `core.telegram.org/api/optimisation` |
| **Cross-DC Migrations** | `303` RPC errors: `FILE_MIGRATE_X`, `PHONE_MIGRATE_X`, `NETWORK_MIGRATE_X`, `USER_MIGRATE_X`. Authorization keys are per-DC; transferring user auth to another DC requires `auth.exportAuthorization(dc_id)` on the home DC followed by `auth.importAuthorization` on the target DC (except CDN DCs, which generate their own ephemeral/anonymous keys via RSA+DH). | `core.telegram.org/api/datacenter`, `core.telegram.org/api/errors` |

### 1.2 File Download & Upload Rules (`api/files` & `api/config`)
| Operation | Protocol Invariants & Numeric Limits | Source |
|---|---|---|
| **`upload.getFile` (`precise: false`)** | `offset % 4096 == 0`; `limit % 4096 == 0`; `1_048_576 % limit == 0` (valid sizes: 4 KiB, 8 KiB, 16 KiB, 32 KiB, 64 KiB, 128 KiB, 256 KiB, 512 KiB, 1 MiB). | `core.telegram.org/api/files` |
| **`upload.getFile` (`precise: true`)** | `offset % 1024 == 0`; `limit % 1024 == 0`; `1024 <= limit <= 1_048_576`. | `core.telegram.org/api/files` |
| **Single 1 MiB Boundary Invariant** | In **both** `precise` and non-`precise` modes, a single request cannot span two 1 MiB aligned blocks: `offset / 1_048_576 == (offset + limit - 1) / 1_048_576`. | `core.telegram.org/api/files`, `core.telegram.org/cdn` |
| **`appConfig` Concurrency Hints** | `small_queue_max_active_operations_count = 5` (< 20 MB per DC); `large_queue_max_active_operations_count = 2` (>= 20 MB per DC). | `core.telegram.org/api/files`, `core.telegram.org/api/config` |
| **Webfiles** | `upload.getWebFile` must be routed to `config.webfile_dc_id`. | `core.telegram.org/api/files` |
| **Upload Part Sizing** | `part_size % 1024 == 0` and `524_288 % part_size == 0` (max and optimal `part_size = 524_288` = 512 KiB). Final part may be smaller and unaligned. | `core.telegram.org/api/files` |
| **Small vs Big Upload Threshold** | Total size `> 10_485_760` bytes (`> 10 MiB`) MUST use `upload.saveBigFilePart` + `inputFileBig`; `<= 10 MiB` MUST use `upload.saveFilePart` + `inputFile`. | `core.telegram.org/api/files` |
| **Max File Parts** | `upload_max_fileparts_default = 4000` (~1.95 GiB at 512 KiB parts); `upload_max_fileparts_premium = 8000` (~3.91 GiB at 512 KiB parts). | `core.telegram.org/api/files`, `core.telegram.org/api/config` |

### 1.3 File References, Encrypted CDNs, Takeout, Auth, Errors & ToS
| Topic | Mandatory Protocol Semantics | Source |
|---|---|---|
| **File References** | `document.file_reference` and `photo.file_reference` expire periodically (`400 FILE_REFERENCE_EXPIRED` / `FILE_REFERENCE_*_INVALID`). Clients MUST track the origin context (`OriginRef`: `(peer, message_id)`, profile photo, etc.), re-query `messages.getMessages` / `channels.getMessages`, and retry with the refreshed token. | `core.telegram.org/api/file-references` |
| **Encrypted CDNs** | CDN DCs are **untrusted ("enemy territory")**. On `upload.fileCdnRedirect { dc_id, file_token, encryption_key, encryption_iv, file_hashes }`: (1) Verify CDN RSA key against `help.getCdnConfig` PEM keys; (2) Never send `help.getConfig` or private user metadata or process updates from CDN DCs; (3) Regenerate CDN auth key on `-404`; (4) Fetch via `upload.getCdnFile` respecting 4 KiB/1 MiB alignment; (5) Decrypt with **AES-256-CTR**, **replacing** `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`; (6) **Verify SHA-256** of decrypted plaintext against `FileHash` (`upload.getCdnFileHashes` on master DC if missing); (7) On `upload.cdnFileReuploadNeeded`, invoke `upload.reuploadCdnFile` on master DC; (8) On hash mismatch or `FILE_TOKEN_INVALID`/`REQUEST_TOKEN_INVALID`/`CDN_METHOD_INVALID`, fall back to `upload.getFile` on master DC. | `core.telegram.org/cdn` |
| **Takeout API** | `account.initTakeoutSession` initializes scoped export (`contacts`, `message_*`, `files`, `file_max_size`). Handles `420 TAKEOUT_INIT_DELAY_X`. Export/download RPCs are wrapped in `invokeWithTakeout(takeout_id, query)`, ending with `account.finishTakeoutSession`. | `core.telegram.org/api/takeout` |
| **Authentication** | Supports phone/SMS code (`auth.sendCode` -> `PHONE_MIGRATE_X` -> `auth.signIn` -> `SESSION_PASSWORD_NEEDED` SRP 2FA via `account.getPassword` + `auth.checkPassword`, rejecting unofficial sign-up) and QR login (`auth.exportLoginToken` -> `tg://login?token=...` -> `auth.loginTokenMigrateTo` -> `auth.importLoginToken` + 2FA). | `core.telegram.org/api/auth`, `core.telegram.org/api` |
| **Errors & Rate Limits** | `420 FLOOD_WAIT_X`, `420 FLOOD_PREMIUM_WAIT_X` (free-tier transfer throttling), `420 SLOWMODE_WAIT_X`. `401 AUTH_KEY_DUPLICATED` indicates concurrent session collision and invalidates the auth key. | `core.telegram.org/api/errors` |
| **API Terms** | Developers must use their own `api_id`/`api_hash`, cannot imply official Telegram endorsement in app names/logos, and must respect §1.5 anti-scraping/AI-training restrictions. | `core.telegram.org/api/terms` |

---

## 2. Rust MTProto Backend Evaluation (`grammers 0.12.0` vs `ferogram 0.6.7`)

### 2.1 `Lonami/grammers 0.12.0` (Verified Selected Backend)
Directly audited from crates.io `0.12.0` (`MIT OR Apache-2.0`, Rust Edition 2024, Layer 234, `#![deny(unsafe_code)]`):
- **Strengths:** Battle-tested MTProto 2.0 encrypted framing, containerization, rolling salts, acks, `AutoSleep` retry policy, SRP 2FA helpers (`grammers_crypto::two_factor_auth`), public `Sender::connect_with_auth` and `SenderPoolHandle::invoke_in_dc` request pipelining, and pure-Rust `grammers-session` when `default-features = false` (avoids pulling C `libsql-ffi`!).
- **Verified Gaps & TDL Next Mitigations (Implemented in `crates/tdl-protocol`):**
  1. **1 TCP Connection per DC in `SenderPool`:** `grammers-mtsender/src/sender_pool.rs:334` finds a single connection per `dc_id`, and `grammers-client`'s `download_media_concurrent` runs 4 tasks over that single socket. **Mitigation:** `MediaLanePool` spawns `N` isolated `SenderPool`s per DC (separate TCP sockets + separate random `session_id`s sharing the DC `auth_key`), completely isolated from the main RPC/updates `SenderPool`.
  2. **`media_only` DC Ignored & Overwritten:** `SenderPoolRunner::update_config` (`sender_pool.rs:480`) filters `!option.media_only` and overwrites `session.dc_option` with primary static IPs. **Mitigation:** `TdlSession` parses `media_only` and `cdn` `DcOption`s directly, and `MediaLaneSession` pins the `media_only` `SocketAddr` while ignoring IP overwrites from `update_config`.
  3. **`1 MiB` Response Panic (`Message::MAX_BODY_SIZE = 1_044_368`):** `grammers-mtproto/src/manual_tl.rs:53,91` asserts `len < 1_044_368`, panicking on full 1 MiB (`1_048_576`-byte) `upload.getFile` responses (`1_048_604` serialized bytes, `+4,236 B` overflow — measured in `tdl-testkit`). **Mitigation:** `tdl-protocol` enforces `MAX_DOWNLOAD_CHUNK_SIZE = 524_288` (`512 KiB`) pre-flight without forking `grammers-mtproto`, keeping `deny.toml` `allow-git = []` strict.
  4. **`NetStream` `socks5`-only Proxy:** `grammers-mtsender/src/net/tcp.rs:86` rejects `http://`, `https://`, and `socks5h://`. **Mitigation:** `LoopbackSocksBridge` binds an authenticated ephemeral `127.0.0.1:0` SOCKS5 listener (random 128-bit per-instance credentials) tunneling upstream over `socks5://`, `socks5h://`, `http://`, or `https://` (`tokio-rustls` + `rustls-native-certs`, strict certificate & hostname verification).
  5. **Missing CDN, FileRef Refresh & Takeout Helpers:** `grammers-client` panics on `CdnRedirect` and has `// TODO handle FILEREF_UPGRADE_NEEDED`. **Mitigation:** Implemented `CdnClient` (`help.getCdnConfig` PEM RSA + 3-step DH + AES-256-CTR + SHA-256 `FileHash` + `reuploadCdnFile` + master-DC fallback), `OriginRef` refresh, and `InvokeWithTakeout` wrappers.

### 2.2 `ankit-chaubey/ferogram 0.6.7` (Evaluated & Rejected)
Directly audited from `crates.io` / GitHub `c7b03b58a0` (`MIT OR Apache-2.0`, Rust Edition 2024, Layer 234):
- **Verified Cryptographic & Feature Deficiencies:**
  1. `ferogram-0.6.7/src/cdn_download.rs:112-130` implements `upload.getCdnFile` without **any `FileHash` SHA-256 verification** (`core.telegram.org/cdn` violation).
  2. `ferogram-crypto-0.6.7/src/aes.rs:59-63` computes `ctr_iv_at_offset` using `u128::from_be_bytes(*base_iv).wrapping_add(block_offset as u128)`, which corrupts decryption whenever `encryption_iv[12..16] != [0; 4]` (Telegram requires **replacing** `iv[12..16]` with `(offset / 16) as u32` BE).
  3. `ferogram-connect` lacks HTTP/HTTPS `CONNECT` proxy support, and the ecosystem maturity (38 stars, single author, experimental JSON checkpoints) is substantially lower than `grammers`.

---

## 3. Go `tdl` (`77cb441be6`) Baseline Defects Fixed by TDL Next

| Defect in Go `tdl` | Exact Location | TDL Next Fix |
|---|---|---|
| `Takeout()` self-deadlock (acquires non-reentrant `p.mu` then calls `p.Client`) | `core/dcpool/dcpool.go:113-130` | `takeout.rs` holds zero locks across network RPCs (`init_takeout_session` / `finish_takeout_session`). |
| HTTPS proxy disables TLS certificate verification (`InsecureSkipVerify: true`) | `core/util/netutil/netutil.go:11-15` | `proxy.rs` enforces strict `rustls` + `rustls-native-certs` verification by default and rejects `tls_verify = false`. |
| `ParseMessageLink` passes `"c"` as peer for `t.me/c/<id>/<msg>?comment=<cid>` and fails on trailing `/` or schemeless `t.me/...` | `core/util/tutil/tutil.go:35-65` | `links.rs` handles all `t.me/*`, `telegram.me/*`, `telegram.dog/*`, schemeless URLs, trailing slashes, `tg://resolve`, `tg://privatepost`, and resolves `ChannelId` properly with `?comment=`. |
| Single DC pool mixes RPC/updates with media transfers and ignores `media_only` | `core/dcpool/dcpool.go:36,97-99` | `MediaLanePool` isolates RPC/updates from N per-DC media sockets (`media_only` preferred). |
| Artificial `200ms` sleep on chunks `< 1 MiB` (`5,039 ms` for `50 x 64 KiB`) + silent error swallowing | `core/downloader/{progress.go:49,downloader.go:47}` | Eliminated artificial sleeps; all errors surface as typed `ProtocolError`. |
| `serve` binds `0.0.0.0` unauthenticated with IDOR; `kv/file` `0644`/`0777` & race | `app/serve/`, `pkg/kv/file.go` | Fixed in `tdl-storage` (SQLite WAL + `keyring`/`0600` vault) and `tdl-serve` (`127.0.0.1` + bearer token + allowlist). |

---

## 4. Complete Ecosystem Reference Survey (All 25 Targets)

| # | Repository / Spec | Verified Version / SHA (Date) | License (SPDX) | AGPL-3.0 Compat & Attribution / Boundary | Verified Architectural & Engineering Takeaways |
|---|---|---|---|---|---|
| 1 | `beautifulrem/tdl` | `77cb441be6` (2026-11-25), no releases | `AGPL-3.0` | **Self / Target Fork** (Direct rewrite base) | Identical to `iyear/tdl` `master` (`ahead=0, behind=0`); Go 1.25.8/1.27.1, `gotd/td v0.140.0`, `bbolt`, `cobra`, `expr`. |
| 2 | `iyear/tdl` | `v0.20.4` / `77cb441be6` (2026-11-25) | `AGPL-3.0` | **Baseline Reference** (Compatible; clean-room Rust rewrite) | CLI commands (`dl`, `up`, `forward`, `chat`, `login`, `backup`, `migrate`, `serve`, `extension`, `upgrade`), `expr` filters, templates; upstream issues `#1388`, `#1147`, `#576`, `#1081` inform resume/stall/`doctor` improvements. |
| 3 | `gotd/td` | `v0.166.1` / `958b9f6707` (2026-11-16) | `MIT` | **Compatible** (Design reference only; Go) | Reference `telegram/dcs` pool, `cdn_state_machine.go`, `cdn_verify.go`, `scheduler.go`, `fileref/`, `resume_window_test.go`. |
| 4 | `haiyewei/tdlr` | `v0.2.7` / `8006f38922` (2026-08-08) | **NONE (`NO LICENSE`)** | **INCOMPATIBLE — ZERO CODE REUSE** | Rust CLI (`grammers 0.10.0`, `clap`, `mp4parse`); observed feature ideas only, strictly no code copied. |
| 5 | `dgrr/tgcli` | `v0.3.7` / `f7686add1d` (2026-03-21) | `MIT` | **Compatible** (MIT notice if reused; clean-room here) | Pure-Rust `grammers 0.8` CLI (`clap`, `clap_complete`, local FTS5 checkpointed sync). |
| 6 | `YaserZarifi/telewire` | `c38897c003` (2026-08-02), no release | **NONE (`NO LICENSE`)** | **INCOMPATIBLE — ZERO CODE REUSE** | Static HTML/docs only (`index.html`, `docs.html`); no transfer source code. |
| 7 | `JIH4DHoss4in/tgdl` | `v0.1.1` / `976c913532` (2026-10-12) | `MIT` | **Compatible** (Design inspiration; clean-room Rust implementation) | Demonstrated `LanePool` pattern (isolated `SenderPool`s per DC), HTTP/SOCKS5 bridging, `.part` atomic finalization, 1 MiB patch trade-off. |
| 8 | `botnick/telegram-media-downloader` | `v3.5.3` / `56674c364c` (2026-11-24) | `MIT` | **Compatible** (Design reference; Go) | Server mode (`tgdl-server`), auto-forward, disk rotation, sidecar previews. |
| 9 | `aria2/aria2` | `release-1.37.0` / `9e7273583f` (2026-06-25) | `GPL-2.0` (+OpenSSL exc.) | **INCOMPATIBLE (`GPL-2.0` only) — ZERO CODE REUSE** | Clean-room design reference for segmented piece selection, `.aria2` bitmap checkpointing, and bounded disk write caching. |
| 10 | `yt-dlp/yt-dlp` | `2026.11.23` / `da452a569f` (2026-11-24) | `Unlicense` | **Compatible** (Public Domain; Python) | CLI UX patterns: output templates, `--no-overwrites`, `.part` resume, `--print`/JSON, exit codes, archive idempotency. |
| 11 | `Lonami/grammers` | `0.12.0` / `11e13a989a` (2026-11-26, Codeberg) | `MIT OR Apache-2.0` | **Compatible (Selected MTProto Dependency)** — Retain MIT/Apache-2.0 attribution | Pure Rust Edition 2024, Layer 234, `#![deny(unsafe_code)]`; wrapped by `tdl-protocol` (`MediaLanePool`, `LoopbackSocksBridge`, `CdnClient`, 512 KiB ceiling). |
| 12 | `TelegramMessenger/mtproto-engine` | `a7e8d217d6` (2026-11-25), `publish=false` | `GPL-2.0` (`LICENSE`) / `GPL-2.0-or-later` (`Cargo.toml`) | **INCOMPATIBLE / DO NOT REUSE CODE** — Spec/design reference only | Sans-IO `mtproto-core`, dedicated media reactor threads, `get_future_salts`, `mtproto-testserver` & `mtproto-netsim` fault-injection concepts. |
| 13 | `tdlib/td` | `v1.8.0` / `e7ac61dd69` (2026-11-26) | `BSL-1.0` | **Compatible** (C++; design reference only) | Authoritative reference for `FileManager` small/large queue priorities, CDN/file-reference state machines, DC session isolation. |
| 14 | `ankit-chaubey/ferogram` | `v0.6.7` / `c7b03b58a0` (2026-11-25) | `MIT OR Apache-2.0` | **Compatible** (Evaluated & rejected as primary backend) | `DcPool`, MTProxy (`dd`/`ee`), AES-256-CTR CDN; rejected due to missing `FileHash` SHA-256 verification and `ctr_iv_at_offset` bug. |
| 15 | `sxyazi/yazi` | `v26.9.1` / `af6850648e` (2026-11-22) | `MIT` | **Compatible** (Design reference; Rust) | Edition 2024 `ratatui`, micro/macro priority task queues, non-blocking UI loop, CJK/Unicode layout, Vim keybindings. |
| 16 | `aristocratos/btop` | `v1.4.8` / `fdf7fba467` (2026-11-25) | `Apache-2.0` | **Compatible** (Design reference; C++) | High-density live diagnostics TUI, sparklines, bounded refresh rates, theme/low-color fallbacks. |
| 17 | `jesseduffield/lazygit` | `v0.66.3` / `10f045b8f9` (2026-11-23) | `MIT` | **Compatible** (Design reference; Go) | Multi-panel keyboard-first TUI, Vim navigation, contextual `?` help footer, non-blocking background execution. |
| 18 | `atuinsh/atuin` | `v18.25.1` / `21cf3b8ea9` (2026-11-26) | `MIT` | **Compatible** (Design reference; Rust) | SQLite WAL persistence, daemon/client separation, self-update pattern. |
| 19 | `astral-sh/uv` | `0.13.10` / `9bf01bef71` (2026-11-26) | `MIT OR Apache-2.0` | **Compatible** (Design reference; Rust) | Modular Edition 2024 Cargo workspace (`crates/*`), `stdout`/`stderr` console separation, deterministic exit codes & JSON output. |
| 20 | `alexpasmantier/television` | `0.15.9` / `d91ab5b6e0` (2026-11-15) | `MIT` | **Compatible** (Design reference; Rust) | `ratatui 0.30` + `unicode-width`, panic/signal hooks, responsive async fuzzy filtering & preview panes. |
| 21 | `FedericoBruzzone/tgt` | `v1.0.0-rc1` / `88c13248b7` (2026-11-10) | `MIT OR Apache-2.0` | **Compatible** (Design reference; Rust) | `ratatui 0.30.1` + `crossterm`, chat/message list layout & media preview patterns. |
| 22 | `peymanAzad/ario` | `v0.2.4` / `da9ef00e5a` (2026-11-13) | `MIT` | **Compatible** (Design reference; Rust) | Edition 2024 + `ratatui 0.30` + `rusqlite` + `axum` download manager: queue scheduling, proxy diagnostics, NerdFont/ASCII icon fallbacks. |
| 23 | `sumoduduk/terminusdm` | `v1.0.2` / `682aebac90` (2024-08-22) | `GPL-3.0-or-later` | **Compatible** (`GPL-3.0-or-later` -> `AGPL-3.0`; design ref only) | Multi-part downloader TUI layout, download history, segmented progress display. |
| 24 | `ratatui/ratatui` | `ratatui-v0.30.2` / `87417f360e` (2026-11-25) | `MIT` | **Compatible (Selected Primary TUI Crate)** | Edition 2024 modular crates, `ratatui::init()`/`restore()` panic-safe raw mode, `Viewport::Inline(height)` for inline progress, `TestBackend` snapshot testing. |
| 25 | `clig.dev` | Current web guidelines | N/A (Specification) | **Authoritative CLI Standard** | `stdout` for primary/JSON output, `stderr` for progress/diagnostics, non-zero exit codes, `NO_COLOR` / `TERM=dumb` / TTY detection, clean signal teardown. |

---

## 5. Dependency License & Security Policy Summary

- **Project License:** `AGPL-3.0-only` (`LICENSE`).
- **Workspace Lints:** `unsafe_code = "forbid"`, `clippy::todo = "deny"`, `clippy::unimplemented = "deny"`, `clippy::all = "warn"`, `clippy::unwrap_used = "warn"`.
- **TLS Root Store Selection:** Selected `rustls-native-certs` (`Apache-2.0 OR ISC OR MIT`) instead of `webpki-roots` (`CDLA-Permissive-2.0`), preserving strict `deny.toml` license compliance without relaxing `[licenses].allow` or pulling OpenSSL (`openssl`/`openssl-sys` remain banned).
- **SQLite Storage Avoidance in Protocol Layer:** `grammers-session` is configured with `default-features = false` so C `libsql-ffi` is never compiled; `tdl-storage` uses `rusqlite` (bundled) behind a bounded single-writer WAL actor plus `keyring` with `0600` encrypted fallback.
