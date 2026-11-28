# TDL Next Security Architecture

TDL Next enforces **security-by-default** across credential storage, filesystem writes, MTProto networking, local HTTP range streaming, backup/migration, updates, and dependency hygiene.

---

## 1. Credential & Session Storage (`SecretStore`, `crates/tdl-storage`)

- **Zero-Secret SQLite Split**: `SessionSnapshot` splits out authentication keys and tokens before persisting session metadata into SQLite (`schema.sql` stores zero `auth_key` or bearer secret material).
- **OS Keychain Primary Backend**: `SecretStore` uses `keyring 4.2` (`features = ["v1"]`) with pure-Rust platform backends (`apple-native-keyring-store` on macOS, `windows-native-keyring-store` on Windows, `zbus-secret-service-keyring-store` on Linux D-Bus Secret Service).
- **Encrypted `0o600` File Fallback (`vault.enc`)**:
  - Automatically activated when no OS keyring/D-Bus session is available (`DBUS_SESSION_BUS_ADDRESS=""`) or when `TDL_DISABLE_KEYRING=1`.
  - Stored inside a `0o700` directory with `0o600` file permissions under `vault.lock` (`flock`) concurrency protection.
  - Encrypted with `ChaCha20Poly1305` using either `vault.key` (`0o600`) + `HKDF-SHA256`, or a user-supplied `TDL_VAULT_PASSPHRASE` derived via `Argon2id` (`m=19456, t=2, p=1`).
  - Rejects symlinks and overly permissive file modes (`mode & 0o077 != 0`) before reading or writing (`fs_sec.rs`).

---

## 2. Path Traversal, Symlink & Filename Safety (`SafePath`, `crates/tdl-core/src/path.rs`)

All downloaded files, rendered `--template` paths, and staging operations pass through `SafePath::resolve_contained(base_dir, relative_path)`:
- Canonicalizes `base_dir` and verifies containment for every path segment.
- Rejects `..` traversal, absolute paths, Windows drive prefixes (`C:\`), UNC paths (`\\server\share`), embedded backslashes, and NUL bytes.
- Rejects symlinks and dangling symlinks along target paths and re-verifies before opening or finalizing `.part` files (TOCTOU mitigation).
- `sanitize_filename_component` neutralizes control characters, path separators, trailing dots/spaces, and Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`).

---

## 3. Authenticated Localhost HTTP Range Server (`crates/tdl-serve`)

`tdl dl --serve --port <PORT>` fixes the Go baseline's unauthenticated `0.0.0.0` exposure and IDOR vulnerabilities:
- **Loopback Default**: Binds `127.0.0.1:<port>` (`allow_non_loopback: false`).
- **Mandatory Bearer Authentication**: Generates a cryptographic per-session `ServeAuthToken` and validates `Authorization: Bearer <token>` via constant-time SHA-256 comparison (`subtle`) **before** route, HTTP method, or allowlist evaluation (`auth.rs:38-64`).
- **Strict Allowlist (Anti-IDOR)**: Only `(dialog_id, message_id)` pairs explicitly resolved from `-u`/`-f` inputs at startup (`ServeAllowlist`) can be streamed.
- **Header & Bidi Hardening (`headers.rs`)**: Sanitizes `Content-Type` and `Content-Disposition` (ASCII fallback + RFC 5987 `filename*=` + Unicode Bidi control stripping).
- **Bounded Resources**: `ServerChunkCache` caps cached chunks at `16 MiB`; `ServeLimits` caps concurrent connections (`128`), in-flight requests (`64`), header size (`16 KiB`), and multipart ranges (`16`); `ServeTimeouts` enforces `10s` header read, `30s` chunk fetch, `60s` idle, and `5s` graceful shutdown.

---

## 4. Network, Proxy TLS & Encrypted CDN Security (`crates/tdl-protocol`)

- **Strict HTTPS Proxy TLS (`proxy.rs`)**: `LoopbackSocksBridge` tunnels through `tokio-rustls` (`ring`) + `rustls-native-certs` (or `TDL_PROXY_CA` / `TDL_PROXY_CA_PEM` for custom CAs). Disabling certificate verification (`tls_verify = false`) is strictly rejected. Local loopback SOCKS5 bridge credentials are randomly generated 128-bit hex secrets per instance.
- **Encrypted CDN Verification (`cdn.rs`)**: Treats CDN datacenters as untrusted ("enemy territory"):
  1. Verifies CDN RSA public key fingerprints against `help.getCdnConfig` PEM keys.
  2. Executes anonymous DH key exchange without sending user metadata or `help.getConfig` to CDN DCs.
  3. Decrypts AES-256-CTR with exact block counter `iv[12..16] = ((offset / 16) as u32).to_be_bytes()`.
  4. Enforces mandatory SHA-256 `FileHash` verification (fetching `upload.getCdnFileHashes` from the master DC if omitted).
  5. Falls back to master-DC `upload.getFile` on hash mismatch or token errors.

---

## 5. Backups, Legacy Migration & Extension Blocking

- **Bounded Zstd Decompression (`crates/tdl-storage/src/legacy/mod.rs`)**: `tdl recover` caps uncompressed archive size at `MAX_BACKUP_UNCOMPRESSED_BYTES = 64 MiB` to prevent decompression bombs.
- **Encrypted Backups**: `tdl backup --encrypt` / `--passphrase` writes `.backup.tdl.enc` encrypted with `Argon2id` + `ChaCha20Poly1305` and enforces `0o600` file permissions. Legacy `SecretStore` imports roll back atomically if SQLite commit fails.
- **Legacy Extension Blocking (`F25`)**: `tdl ext install`, `upgrade`, and external binary dispatch are blocked (`crates/tdl-cli/src/commands/extension.rs`), preventing arbitrary unsigned code execution and `/tmp` session dumps.

---

## 6. Self-Update, Installers & Supply-Chain Hygiene

- **Verified Self-Update (`crates/tdl-engine/src/services/update.rs`)**:
  - Targets `https://api.github.com/repos/beautifulrem/tdl/releases/...` (`GITHUB_TOKEN` is never forwarded to non-`api.github.com` custom URLs).
  - Checks parent directory writability without requiring root/Admin and refuses Homebrew `/Cellar/` paths.
  - Verifies archive SHA-256 against `tdl_checksums.txt` in constant time (plus optional Ed25519 `.sig`/`.asc`) before extraction, enforces a `256 MiB` size ceiling, and rejects archive symlinks, hardlinks, `..`, backslashes, and nested paths (`normal_segments.len() == 1`).
- **Fail-Closed Install Scripts (`scripts/install.sh`, `scripts/install.ps1`)**: Stage in isolated temp directories with cleanup traps and verify `tdl_checksums.txt` SHA-256 **before** extracting `tar` or `Expand-Archive`.
- **Release Provenance**: `.github/workflows/release.yml` attaches `actions/attest-build-provenance@v2` attestations to release archives and `tdl_checksums.txt`.
- **Workspace Compiler & Dependency Policy**: `#![forbid(unsafe_code)]`, `clippy::todo = "deny"`, `clippy::unimplemented = "deny"`, `deny.toml` (`openssl`/`openssl-sys` banned, `AGPL-3.0-only` compatible allowlist, `wildcards = "deny"`, `unknown-git = "deny"`), and `cargo-audit` in CI. Zero secrets are logged or committed to Git.
