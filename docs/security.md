# Security design

This page describes how tdl-next protects credentials, files on disk, the local HTTP server, network traffic and its own updates. It is for contributors and security reviewers. To report a vulnerability, follow the [security policy](../SECURITY.md) instead.

## Credentials and sessions

Code: `crates/tdl-storage` (`secrets.rs`, `fs_sec.rs`, `schema.sql`).

### What goes where

Session state is split before it is stored. `split_session_snapshot` removes auth keys and other secrets from a `SessionSnapshot`. The rest (account metadata and DC options, for example) goes into SQLite, alongside non-secret data such as transfer state. The SQLite schema has no column for auth keys or tokens.

Secrets go into a `SecretStore`, which uses one of two backends:

| Backend | When it is used |
|---|---|
| OS keychain, through the `keyring` crate: the native store on macOS and Windows, D-Bus Secret Service on Linux | Default, when a keychain is reachable |
| Encrypted vault file, `vault.enc` | When no keychain is reachable (common on headless Linux and in containers), or when `TDL_DISABLE_KEYRING=1` is set |

### The vault

The vault lives in the data directory (`$TDL_DATA_DIR`, default `~/.tdl`) with two companion files:

| File | Purpose |
|---|---|
| `vault.enc` | Secrets, encrypted with ChaCha20-Poly1305 |
| `vault.key` | Random key material, used when no passphrase is set |
| `vault.lock` | Shared and exclusive file locks so that several `tdl` processes do not corrupt the vault |

The encryption key comes from one of two sources:

- By default, from `vault.key` through HKDF-SHA256.
- If `TDL_VAULT_PASSPHRASE` is set, from the passphrase through Argon2id (`m = 19456 KiB`, `t = 2`, `p = 1`). Such a vault cannot be opened without the passphrase.

The vault directory is created as `0700` and the files as `0600`. Before reading or writing, tdl-next refuses symlinks and any file that is group- or world-accessible (`mode & 0o077 != 0`). Key material and decrypted secrets are held in `zeroize` buffers and wiped when dropped.

## Files written to disk

Code: `crates/tdl-core/src/path.rs` (`SafePath`), `crates/tdl-core/src/text.rs`, `crates/tdl-engine/src/disk.rs`.

Every output path, including paths rendered from `--template` and the `.part` files used while downloading, goes through `SafePath::resolve_contained(base_dir, relative_path)`. It:

1. canonicalizes `base_dir` and checks that every component of the result stays inside it;
2. rejects `..`, absolute paths, Windows drive prefixes (`C:\`), UNC paths (`\\server\share`), backslash tricks, NUL or control characters, Unicode bidirectional override/isolate characters (`U+061C`, `U+200E`, `U+200F`, `U+202A`–`U+202E`, `U+2066`–`U+2069`), Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`, `LPT1` to `LPT9`), and segments with trailing dots or spaces;
3. rejects symlinks, including dangling ones, anywhere under `base_dir`.

`SafePath::create_parent_dirs_checked` then creates missing parent directories one at a time, checking each for a symlink swap.

Where a filename is built directly from Telegram data (for example in `forward --mode clone`, `filenamify`, and TUI downloads), it is first cleaned with `sanitize_filename_component`, which strips Unicode bidi controls, replaces characters that are illegal on Windows, trims trailing dots and spaces, and prefixes reserved device names with `_` (so `CON.txt` becomes `_CON.txt`).

Downloads are written to a `.part` file. A new `.part` file is created with `O_CREAT | O_EXCL`, so an existing file or symlink at that path is never followed. A resumed download reopens its `.part` file only after checking that it is a regular file and not a symlink. Before the final rename, the path is checked again (`reverify`) to catch symlinks swapped in during the download. The file is then synced and atomically renamed into place.

## Local HTTP server (`dl --serve`)

Code: `crates/tdl-serve`.

`tdl dl --serve` streams media to local players over HTTP. It is built to avoid exposing the account on the network or letting a client fetch arbitrary messages.

The CLI always binds `127.0.0.1:<port>`. The library refuses non-loopback addresses unless `allow_non_loopback` is set, and the CLI never sets it.

Each request must carry `Authorization: Bearer <token>`. The token is 256 random bits. It is generated on first use, stored in the `SecretStore` for the namespace, and reused on later runs. The server compares SHA-256 digests of the presented and expected tokens in constant time (`subtle`). This check runs before the method, route or allowlist are looked at.

After authentication:

- Only `GET` and `HEAD` are accepted. Other methods return `405`.
- Only the `(dialog_id, message_id)` pairs resolved from `-u`/`-f` at startup can be fetched. Any other path returns `403` or `404`.
- `Content-Type` falls back to `application/octet-stream` if the MIME type is not safe.
- `Content-Disposition` contains no CR, LF or NUL bytes and no Unicode bidi controls. It uses an ASCII fallback name plus an RFC 5987 `filename*=` value for non-ASCII names.

Resource limits (defaults in `ServeLimits` and `ServeTimeouts`):

| Limit | Default |
|---|---|
| Concurrent connections | 128 |
| Concurrent in-flight requests | 64 |
| Request header size | 16 KiB |
| Ranges per request | 16 |
| Chunk cache, across all files | 16 MiB |
| Header read timeout | 10 s |
| Chunk fetch timeout | 30 s |
| Idle connection timeout | 60 s |

## Network traffic

Code: `crates/tdl-protocol` (`proxy.rs`, `cdn.rs`).

### Proxies

`--proxy` accepts `socks5://`, `socks5h://`, `http://` and `https://` URLs.

- For `https://` proxies, the server certificate and hostname are always verified, using `tokio-rustls` (with `ring`) and the OS root store (`rustls-native-certs`). Extra CA certificates can be added with `TDL_PROXY_CA` or `TDL_PROXY_CA_PEM`. A configuration with verification turned off (`tls_verify = false`) is rejected.
- The MTProto library only speaks SOCKS5, so tdl-next runs a local SOCKS5 bridge (`LoopbackSocksBridge`) on an ephemeral `127.0.0.1` port and forwards through the real proxy. The bridge requires a username and password, each 128 random bits, generated for every bridge instance.
- Proxy passwords are redacted from debug output.

### Telegram CDN

Telegram can redirect file downloads to CDN servers. tdl-next treats CDN servers as untrusted:

1. It checks the CDN's RSA public key fingerprint against the keys returned by `help.getCdnConfig`.
2. It performs the key exchange with the CDN without sending any user RPC, and without calling `help.getConfig` there.
3. It decrypts AES-256-CTR data by replacing `iv[12..16]` with `((offset / 16) as u32).to_be_bytes()`.
4. It checks every block against the SHA-256 `FileHash` values from Telegram's origin (non-CDN) DC (fetching them with `upload.getCdnFileHashes` if needed) before returning any plaintext.
5. On a hash mismatch or token error, it stops using the CDN and downloads from the main DC with `upload.getFile`.

## Backups

Code: `crates/tdl-storage/src/backup.rs`.

- `tdl recover` caps decompressed archive size at 64 MiB (`MAX_BACKUP_UNCOMPRESSED_BYTES`) so a crafted archive cannot exhaust memory, and rolls back `SecretStore` changes if SQLite import fails.
- `tdl backup` writes native zstd JSON snapshot archives atomically with mode `0600`. With `--encrypt` or `--passphrase`, the archive is encrypted with ChaCha20-Poly1305 under an Argon2id-derived key (`.backup.tdl.enc`).

## Extensions

Go tdl extensions were unsigned binaries that received session data through `/tmp`. tdl-next blocks `tdl ext install`, `tdl ext upgrade` and running extension binaries. Only `tdl ext ls` and `tdl ext remove` remain, for cleanup.

## Updates and installers

Code: `crates/tdl-engine/src/services/update.rs`, `scripts/install.sh`, `scripts/install.ps1`.

`tdl update` fetches releases from `beautifulrem/tdl-next` and fails closed:

- `GITHUB_TOKEN`, if set, is only sent over HTTPS to `api.github.com`.
- The release archive's SHA-256 is checked against `tdl_checksums.txt` before anything is extracted.
- Archive entries that are symlinks, hard links or path traversals are rejected.
- The new binary is swapped in atomically. If the swap fails, the previous binary is restored.

The update code can also verify an Ed25519 signature over `tdl_checksums.txt` (`.sig` or `.asc`), but `tdl` does not ship with a signing key configured, so in practice `tdl update` relies on the SHA-256 check.

The install scripts (`install.sh`, `install.ps1`) download `tdl_checksums.txt` and check the archive's SHA-256 before installing.

## Build and supply chain

- `unsafe` code is forbidden across the workspace (`unsafe_code = "forbid"` in the workspace lints).
- `cargo-deny` runs in CI with `deny.toml`. It allows only licenses compatible with AGPL-3.0, bans `openssl` and `openssl-sys`, denies yanked crates, and only accepts crates from crates.io (no git sources).
- `cargo audit` runs in CI against the RustSec advisory database.
- Release artifacts get GitHub build provenance attestations (`actions/attest-build-provenance`). [Installation](installation.md) shows how to verify them.

## See also

- [Security policy](../SECURITY.md): supported versions and how to report a vulnerability
- [Architecture](architecture.md)
- [ADR 0001: protocol backend](adr/0001-protocol-backend.md)
- [Migration guide](migration.md)
