# Security Architecture

`tdl-next` enforces **security-by-default** across credential storage, filesystem writes, MTProto networking, local HTTP range streaming, backup/migration, self-updates, and dependency hygiene.

---

## 1. Credential & Session Isolation (`SecretStore`, `crates/tdl-storage`)

- **Zero-Secret SQLite Split**: `SessionSnapshot` strips all authentication keys and tokens before writing metadata to SQLite (`schema.sql` stores zero `auth_key` or bearer secret material).
- **OS Keychain Primary Backend**: Uses pure-Rust platform credential stores via `keyring` (`apple-native-keyring-store` on macOS, `windows-native-keyring-store` on Windows, `zbus-secret-service-keyring-store` on Linux D-Bus Secret Service).
- **Encrypted `0o600` Vault Fallback (`vault.enc`)**:
  - Activated automatically in headless environments without D-Bus/Keychain or when `TDL_DISABLE_KEYRING=1`.
  - Stored inside a `0o700` directory with `0o600` file permissions and `vault.lock` advisory locking.
  - Encrypted with `ChaCha20Poly1305` using either `vault.key` (`0o600`) + `HKDF-SHA256`, or a user-supplied `TDL_VAULT_PASSPHRASE` derived via `Argon2id` (`m = 19456 KiB, t = 2, p = 1`).
  - Rejects symlinks and group/world-accessible file modes (`mode & 0o077 != 0`) before reading or writing.
  - Sensitive buffers in memory are wiped via `zeroize`.

---

## 2. Filesystem & Path Containment (`SafePath`, `crates/tdl-core/src/path.rs`)

Every downloaded file, rendered `--template` path, and `.part` staging file passes through `SafePath::resolve_contained(base_dir, relative_path)`:

- Canonicalizes `base_dir` and verifies strict directory containment across every path component.
- Rejects `..` traversal, absolute paths, Windows drive prefixes (`C:\`), UNC paths (`\\server\share`), embedded backslashes, and NUL bytes.
- Rejects symlinks and dangling symlinks along target paths and re-verifies immediately before opening or finalizing `.part` files (TOCTOU mitigation).
- Neutralizes control characters, path separators, trailing dots/spaces, and Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`).

---

## 3. Authenticated Localhost HTTP Range Server (`crates/tdl-serve`)

`tdl dl --serve --port <PORT>` eliminates unauthenticated LAN exposure and IDOR risks:

- **Loopback Binding**: Binds `127.0.0.1:<port>` by default (`allow_non_loopback: false`).
- **Constant-Time Bearer Authentication**: Generates a random cryptographic per-session token and verifies `Authorization: Bearer <token>` via constant-time SHA-256 comparison (`subtle`) prior to route or allowlist evaluation.
- **Explicit Message Allowlist**: Streams only `(dialog_id, message_id)` pairs resolved from `-u`/`-f` inputs at startup (`ServeAllowlist`).
- **Response Header Sanitization**: Sanitizes `Content-Type` and `Content-Disposition` (ASCII fallback + RFC 5987 `filename*=` + Unicode Bidi control stripping).
- **Bounded Memory & Timeouts**: Caps chunk cache at `16 MiB`, concurrent connections at `128`, in-flight requests at `64`, header size at `16 KiB`, multipart ranges at `16`, and enforces strict read/fetch/idle timeouts.

---

## 4. Transport TLS & Untrusted CDN Verification (`crates/tdl-protocol`)

- **Strict Proxy TLS (`proxy.rs`)**: `https://` proxies verify server certificates and hostnames via `tokio-rustls` (`ring`) + `rustls-native-certs` (or `TDL_PROXY_CA` / `TDL_PROXY_CA_PEM`). Disabling verification (`tls_verify = false`) is rejected. Ephemeral loopback SOCKS5 bridges use random per-instance 128-bit credentials.
- **Encrypted CDN Verification (`cdn.rs`)**: Treats Telegram CDN nodes as untrusted:
  1. Verifies CDN RSA public key fingerprints against `help.getCdnConfig`.
  2. Performs anonymous DH key exchange without sending user RPCs or `help.getConfig` to CDN nodes.
  3. Decrypts AES-256-CTR with `iv[12..16] = ((offset / 16) as u32).to_be_bytes()`.
  4. Enforces mandatory SHA-256 `FileHash` verification on every block before returning plaintext.
  5. Fails closed and falls back to master-DC `upload.getFile` on any hash or token mismatch.

---

## 5. Backups, Self-Update & Supply-Chain Controls

- **Bounded Archive Decompression**: `tdl recover` caps uncompressed zstd payloads at `64 MiB` (`MAX_BACKUP_UNCOMPRESSED_BYTES`) to prevent decompression bombs, and `tdl backup --encrypt` produces `0o600` `Argon2id` + `ChaCha20Poly1305` `.backup.tdl.enc` archives.
- **Legacy Extension Execution Block**: Unsigned third-party binary extensions (`tdl ext install` / `upgrade`) and `/tmp` session dumps are disabled.
- **Fail-Closed Self-Update & Installers**: `tdl update` and `scripts/install.{sh,ps1}` target `beautifulrem/tdl-next`, never forward `GITHUB_TOKEN` to custom hosts, verify `tdl_checksums.txt` SHA-256 digests (plus optional Ed25519 `.sig`/`.asc`) **before** extraction, reject symlinks/traversal inside archives, and roll back atomically on swap failure.
- **Compiler & Dependency Gates**: `#![forbid(unsafe_code)]`, `deny.toml` license/ban enforcement (`openssl`/`openssl-sys` banned), `cargo-audit` in CI, and GitHub SLSA build provenance attestations (`actions/attest-build-provenance@v2`) on all release artifacts.
