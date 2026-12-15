# Security design

**English** · [简体中文](zh/security.md)

How **tdl-next** (`tdln`) protects credentials, disk paths, local HTTP streaming, network transport, backups, and binary updates. To report a vulnerability, follow [SECURITY.md](../SECURITY.md).

## Credential isolation & secret storage

Code: `crates/tdl-storage/src/secrets/` (`mod.rs`, `store.rs`, `vault.rs`, `snapshot.rs`), `fs_sec.rs`, `schema.sql`.

`split_session_snapshot` strips MTProto `auth_key` material and tokens before writing session metadata to `$TDLN_DATA_DIR/tdln.sqlite` (default `~/.tdl-next/tdln.sqlite`). The SQLite schema contains no columns for keys or bearer tokens.

Secrets are stored in `SecretStore` using one of two backends:

| Backend | Selection rule |
|---|---|
| **OS keychain** (`keyring`, service `tdl-next`: macOS Keychain, Windows Credential Manager, Linux Secret Service) | Before the first login, `tdln` reads the account index, then creates and deletes a randomly named test item containing no account data. |
| **Encrypted vault** (`~/.tdl-next/vault.enc`) | Used when the keychain is unavailable or fails the write check, including Linux systems without a default Secret Service collection. Set `TDLN_DISABLE_KEYRING=1` to select it explicitly for a new account. |

If all accounts in a data directory use the vault, new logins use it too, even when the keychain becomes available again.

Accounts in one directory may use different backends. The account list includes readable sessions. Switching accounts in the TUI selects the target account’s backend. Backups read both stores under one lock and stop if a bound credential is missing, unavailable, or belongs to a different directory or user. Use the original store or restore a backup with `tdln recover` when moving a session. A profile restored without credentials stays signed out even if another store contains an older session under the same name.

### Encrypted vault (`vault.enc`)

- **Cipher:** Authenticated `ChaCha20-Poly1305` with atomic writes coordinated via `vault.lock`.
- **Key derivation:** Derived via `Argon2id` (`m = 19456 KiB`, `t = 2`, `p = 1`) when `TDLN_VAULT_PASSPHRASE` is set, or `HKDF-SHA256` from a `0600` local `vault.key` file otherwise.
- **Filesystem & memory hygiene:** Directories are created `0700` and secret files `0600`; symlinks and group/world-accessible files (`mode & 0o077 != 0`) are rejected before I/O. Decrypted keys, passphrases, and TUI auth inputs live in `zeroize` buffers with custom `[REDACTED]` `Debug` formatting.

## Contained filesystem writes (`SafePath`)

Code: `crates/tdl-core/src/path.rs`, `crates/tdl-core/src/text.rs`, `crates/tdl-engine/src/disk/mod.rs`, `crates/tdl-engine/src/scheduler/`.

Every output path — including rendered `--template` paths and staging `.part` files — passes through `SafePath::resolve_contained(base_dir, relative_path)`:

1. Canonicalizes `base_dir` and verifies every resolved segment stays strictly inside `base_dir`.
2. Rejects `..`, absolute paths, Windows drive/UNC prefixes, NUL/control bytes, Unicode bidirectional overrides/isolates (`U+061C`, `U+200E`, `U+200F`, `U+202A`–`U+202E`, `U+2066`–`U+2069`), reserved Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), and trailing dots or spaces.
3. Rejects symlinks (including dangling symlinks) anywhere beneath `base_dir`, and checks each created parent directory against symlink swaps.

New downloads use `.tdln.<32-hex-digit-task-id>.part` in the destination directory. Older tasks can resume from `<filename>.part`. New staging files are created exclusively. Downloads check for duplicate paths within a batch and verify media IDs when refreshing expired file references. Before the atomic rename, the writer syncs the file and checks the path, file identity and length.

## Local HTTP Range server (`tdln dl --serve`)

Code: `crates/tdl-serve/` (`server.rs`, `stream.rs`, `idle_io.rs`, `auth.rs`, `range.rs`, `headers.rs`, `cache.rs`).

- **Loopback only:** The CLI binds `127.0.0.1:<port>` exclusively.
- **Constant-time Bearer auth:** Every request must present `Authorization: Bearer <token>` (256-bit random token stored in `SecretStore`). SHA-256 digests of the presented and expected tokens are compared in constant time (`subtle`) before routing.
- **Allowlist & method gating:** Accepts only `GET` and `HEAD`, and serves only the `(dialog_id, message_id)` pairs resolved from `-u` / `-f` at startup.
- **Header & Range hardening:** Validates RFC 9110 MIME tokens (falling back to `application/octet-stream`), caps `Content-Disposition` filenames to 255 bytes with RFC 5987 encoding and bidi/CRLF stripping, emits `X-Content-Type-Options: nosniff`, coalesces cold-cache block fetches via singleflight watches, and limits the sum of requested ranges to `max(2 × file size, 16 MiB)`. Defaults include 16 ranges per request, `16 MiB` total cache, `128` max connections, `10 s` header / `30 s` chunk / `60 s` idle timeouts.

## Network, proxy, and CDN verification

Code: `crates/tdl-protocol/src/proxy/`, `crates/tdl-protocol/src/cdn/`, `crates/tdl-protocol/src/ntp.rs`.

- **Proxies:** `https://` `CONNECT` proxies verify certificates and SANs via `tokio-rustls` (`ring` + `rustls-native-certs`, plus optional `TDLN_PROXY_CA` / `TDLN_PROXY_CA_PEM`), failing closed if the root store is empty or `tls_verify = false`. `LoopbackSocksBridge` requires random 128-bit credentials per instance and aborts active tunnel tasks on drop.
- **Telegram CDN:** Treats CDN edges as untrusted — verifies RSA key fingerprints against `help.getCdnConfig`, sends zero user RPCs to CDN DCs, decrypts AES-256-CTR, and checks every block against origin-DC SHA-256 `FileHash` digests before returning plaintext (falling back to `upload.getFile` on mismatch).
- **SNTP:** Uses random 64-bit transmit nonces and rejects unsynchronized (`LI == 3`), Kiss-o'-Death (`stratum == 0`), or nonce-mismatched replies.

## Backups, extensions, updates, and supply chain

- **Backups (`crates/tdl-storage/src/backup/mod.rs`):** `.backup.tdln` and `Argon2id` + `ChaCha20-Poly1305` `.backup.tdln.enc` archives are written `0600`; `tdln recover` enforces a 64 MiB decompressed cap and rolls back `SecretStore` writes if SQLite import fails.
- **Legacy extensions blocked:** `tdln ext install`, `upgrade`, and external binary execution are blocked so unsigned binaries never receive session secrets via `/tmp`.
- **Verified updates (`crates/tdl-engine/src/services/update/`):** `tdln update` and `scripts/install.{sh,ps1}` verify archive SHA-256 digests against `tdln_checksums.txt` before extraction. The Rust self-updater also rejects archive symlinks, hard links, and path traversal, uses a 30 s read timeout, caps redirects at 10, blocks HTTPS downgrades and (with the default update endpoint) redirects to loopback or private hosts, and sends `GITHUB_TOKEN` only over HTTPS to `api.github.com`.
- **Supply chain:** Workspace lints forbid `unsafe`; `cargo-deny` (`deny.toml`, `all-features = true`) enforces `AGPL-3.0`-compatible licenses, RustSec advisory checks, `openssl-sys` bans, and crates.io-only sources; GitHub Releases include SLSA provenance attestations (`actions/attest-build-provenance`) and OIDC npm provenance.
