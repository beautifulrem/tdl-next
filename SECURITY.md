# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `0.1.x` (`main` / latest release & release candidates) | Yes |
| Legacy Go baseline (`Go` branch) | No (archived reference only) |

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues, discussions, or pull requests.

Instead, report vulnerabilities privately via **GitHub Private Vulnerability Reporting**:

- **Report URL**: <https://github.com/beautifulrem/tdl-next/security/advisories/new>

Please include:
1. Affected version / commit SHA and operating system.
2. Minimal reproduction steps or proof-of-concept (using synthetic/mock data — never include real Telegram credentials or session keys).
3. Impact assessment (e.g., credential disclosure, path traversal, authentication bypass, integrity bypass).

We aim to acknowledge reports within **72 hours** and coordinate a fix and advisory prior to public disclosure.

## Security Architecture Summary

`tdl-next` is designed around **security-by-default**:

- **Credential Isolation**: SQLite stores zero secret material; session auth keys live in OS Keychain (`keyring`) or a `0o600` `Argon2id`/`HKDF` + `ChaCha20Poly1305` encrypted vault (`vault.enc`).
- **Filesystem Containment**: All output paths and rendered templates are validated by `SafePath` against `..` traversal, symlinks, TOCTOU swaps, NUL/control bytes, and Windows reserved device names.
- **Localhost Range Server**: `tdl dl --serve` binds `127.0.0.1` exclusively by default, requires constant-time Bearer token authentication, and enforces an explicit `(dialog_id, message_id)` allowlist.
- **Strict Transport & CDN Verification**: HTTPS proxies enforce `rustls` certificate verification (`tls_verify = false` is rejected), and encrypted Telegram CDN transfers verify every block against master-DC SHA-256 `FileHash` digests before returning plaintext.
- **Verified Updates & Supply Chain**: `#![forbid(unsafe_code)]`, `cargo-deny` + `cargo-audit` in CI, fail-closed SHA-256 verification (`tdl_checksums.txt`) in `tdl update` and install scripts, and GitHub SLSA build provenance attestations on release artifacts.

For full implementation details, see [docs/security.md](docs/security.md).
