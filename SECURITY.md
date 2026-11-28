# Security Policy

## Supported versions

Security fixes go into the latest release. Please upgrade before reporting.

| Version | Supported |
|---|---|
| 0.1.x | Yes |
| Pre-releases older than the latest release | No |
| Go `tdl` (the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch) | No |

## Reporting a vulnerability

Please do not report security issues in public issues, discussions or pull requests.

Report them privately through GitHub instead: [open a private advisory](https://github.com/beautifulrem/tdl-next/security/advisories/new).

A useful report includes:

- the tdl-next version (`tdl version`) and your operating system;
- steps to reproduce, ideally with synthetic data or the mock servers in `tdl-testkit`;
- what an attacker could achieve, for example reading session keys, writing outside the download directory or bypassing the `--serve` token.

Never include real Telegram credentials, session files or phone numbers in a report.

We aim to acknowledge reports within 72 hours, and to agree on a fix and a disclosure date with you before anything is made public. We are happy to credit you in the advisory.

## How tdl-next protects your data

- Session keys are kept in the OS keychain or in an encrypted vault file (Argon2id and ChaCha20-Poly1305), never in the SQLite database.
- Every output path is checked so that file names and naming templates cannot write outside the target directory.
- `tdl dl --serve` listens on `127.0.0.1` by default, requires a bearer token and only serves the messages you selected.
- HTTPS proxies always verify certificates, and files from Telegram's CDN are checked against the hashes from the main data center.
- Release archives carry SHA-256 checksums and GitHub build provenance. The install scripts and `tdl update` refuse to install an archive whose checksum does not match.

[docs/security.md](docs/security.md) describes the threat model and each of these protections in detail.
