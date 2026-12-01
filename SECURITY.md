# Security Policy

**English** · [简体中文](docs/zh/security-policy.md)

## Supported versions

Security fixes ship in the latest stable release on `main`. Please upgrade before reporting.

| Version | Supported |
|---|---|
| `0.1.x` (`tdln`) | Yes |
| Older pre-releases | No |
| Archived Go `tdl` ([`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch) | No |

## Reporting a vulnerability

Do **not** open public GitHub issues, discussions, or pull requests for security vulnerabilities.

Report vulnerabilities privately via [GitHub Security Advisories](https://github.com/beautifulrem/tdl-next/security/advisories/new) and include:

- `tdln version` output and operating system;
- minimal reproduction steps using synthetic inputs or `tdl-testkit` (`tdl-mock-dc`);
- concrete impact (for example credential disclosure, `SafePath` directory escape, or `dl --serve` authentication bypass).

Never attach real Telegram credentials, `tdata` folders, `.backup.tdln` archives, or phone numbers. We aim to acknowledge reports within 72 hours and coordinate disclosure once a fix is released.

## Built-in security controls

- **Zero-secret SQLite:** Auth keys and bearer tokens live in the OS keychain or an `0600` encrypted vault (`~/.tdl-next/vault.enc` using `Argon2id`/`HKDF` + `ChaCha20-Poly1305`), never in `tdln.sqlite`.
- **Contained disk writes:** `SafePath` blocks path traversal, symlink swaps, reserved Windows device names, and Unicode bidirectional spoofing across downloads and templates.
- **Authenticated loopback streaming:** `tdln dl --serve` binds `127.0.0.1`, requires constant-time `Authorization: Bearer <token>` checks, and serves only allowlisted `(dialog_id, message_id)` items.
- **Verified transport & updates:** HTTPS proxies enforce `rustls` certificate validation, CDN blocks verify SHA-256 `FileHash` digests from the origin DC, and installers/`tdln update` verify SHA-256 digests against `tdln_checksums.txt`.

Full threat model and implementation details: [docs/security.md](docs/security.md).
