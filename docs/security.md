# Security design

**English** · [简体中文](zh/security.md)

How `tdln` protects your account, your files, and its connections, and what it cannot protect. To report a vulnerability, follow the [security policy](../SECURITY.md).

- [What it protects against](#what-it-protects-against)
- [Session keys](#session-keys)
- [Files written to disk](#files-written-to-disk)
- [Limits for scripts and AI agents](#limits-for-scripts-and-ai-agents)
- [Local streaming server](#local-streaming-server)
- [Network](#network)
- [Backups](#backups)
- [Updates and releases](#updates-and-releases)
- [Extensions](#extensions)

## What it protects against

Whoever has your session key can use your Telegram account without a password. Most of the design follows from that.

| Threat | Protection |
|---|---|
| Someone copies the database. | It contains no session keys. It does contain names, phone numbers, chats, and file paths, so do not share it. |
| A file on Telegram has a name such as `../../.ssh/config`. | Files cannot leave the download folder. |
| A script or an AI agent is told to upload your session files. | `tdln up` refuses every file in its [data directory](guide.md#where-tdln-keeps-its-data). A copy of these files in another place is not protected. |
| Another program or website on your computer calls the streaming server. | Every request needs a random token. |
| A proxy or CDN server changes data. | Telegram traffic is encrypted between `tdln` and Telegram, the certificates of `https://` proxies are verified, and CDN blocks are compared with checksums. |
| An update is damaged or replaced. | Checksums find damage. Against a manipulated release or mirror, check the [build provenance](#updates-and-releases). |

`tdln` cannot protect you from a program that runs under your own user account with full access, or from anyone who has an unencrypted backup.

## Session keys

*Code: `crates/tdl-storage/src/secrets/`*

Session keys and streaming tokens never go into the database `tdln.sqlite`. They are kept in one of two places:

| Place | Used when |
|---|---|
| **System keychain:** macOS Keychain, Windows Credential Manager, or Linux Secret Service | A test entry can be written before the first sign-in. The entry has a random name and no account data, and is deleted right away. Look for the service name `tdl-next` to find the entries. |
| **Encrypted file:** `vault.enc` in the data directory | The keychain is missing or fails the test, or `TDLN_DISABLE_KEYRING=1` is set. |

If every account in a data directory uses the file, new ones do too, even if the keychain works again later.

Accounts in one directory can use different places, and each account stays where it was created. If the credentials of an account are missing, or belong to another directory or user, `tdln` reports an error and does not fall back to an older session. To move an account, use a [backup](guide.md#back-up-accounts-or-move-to-another-machine).

### The encrypted file

- The content is encrypted and authenticated with ChaCha20-Poly1305.
- With `TDLN_VAULT_PASSPHRASE`, the key comes from Argon2id (19 MiB of memory, 2 passes, 1 lane).
- Without a passphrase, the key comes from the random file `vault.key` in the same directory, through HKDF-SHA256. This protects you if only `vault.enc` leaks, but not if someone copies the whole directory. On servers, [set a passphrase](guide.md#protect-the-encrypted-file) before the first sign-in.

### In files and memory

On Unix, directories are created with mode `0700` and secret files with `0600`. `tdln` refuses secret files that are symbolic links or that other users can access. `tdln` wipes its own copies of keys, passphrases, and sign-in input from memory after use, but copies in libraries, command-line arguments, and environment variables can remain. Debug output shows `[REDACTED]` in their place.

## Files written to disk

*Code: `crates/tdl-core/src/path.rs`, `crates/tdl-engine/src/disk/`*

File names on Telegram come from strangers. The default template replaces unsafe characters and names first. Every resulting path is then checked against the download folder. `tdln` rejects:

- `..`, absolute paths, and Windows drive or network paths;
- symbolic links below the download folder, including broken ones;
- control characters, and Unicode characters that change the text direction and can disguise an extension;
- names that Windows reserves, such as `CON` or `LPT1`, names with characters that Windows forbids, names that end in a dot or space, and names that are too long.

New folders are checked again after they are created, in case someone replaced them with a link.

Downloads are written to a hidden file, `.tdln.<task-id>.part`. A new download refuses to use a file that already exists, and a resumed one continues its own. When all data is there, `tdln` syncs the file, checks the path, the file's identity, and its length, and then renames it. Half-finished data never appears under the final name. On FAT and exFAT disks, an empty file can hold the name for a moment.

## Limits for scripts and AI agents

An AI agent reads text that other people wrote, such as chat names, captions and messages. That text can contain instructions, and the agent may follow them. You can limit what `tdln` does, whoever starts it:

| Setting | Effect |
|---|---|
| `TDLN_READ_ONLY=1` | Nothing is sent to Telegram. `up` and `fwd` run only with `--dry-run`. Without it they fail with exit code `5`, and the [JSON error](automation.md#handle-errors) has the code `policy`. Downloads and exports still work. |
| `TDLN_ALLOWED_CHATS=<TARGET>,…` | Commands work only with the chats in the list, as a source and as a destination. `chat ls` and the fullscreen interface show only these chats. Any other chat fails with exit code `5` and the code `policy`. |
| `TDLN_ALLOWED_DIRS=<DIR>:…` | `up` sends only files from the folders in the list. `dl`, `chat export`, `chat users`, `backup` and the fullscreen interface write files only into them. Any other path fails with exit code `5` and the code `policy`. |

A chat in `TDLN_ALLOWED_CHATS` is the value in the `Target` column of `tdln chat ls`: a negative number for a group or channel, and `user:<ID>` for a user. Saved Messages is `user:` and your own ID. Names are not accepted, because a chat can change its name. A value that names no chat is an error and does not turn the limit off. With `--topic`, the comments of a channel post belong to the channel. A link to a single comment needs the discussion group of the channel in the list too. So does an export of comments that `dl -f` or `forward --from` reads, and so does the fullscreen interface to resume a download of comments. To continue such a download without the group in the list, run the `dl --topic` command again.

The folders in `TDLN_ALLOWED_DIRS` are absolute paths, separated as in `PATH`: with `:` on Linux and macOS, and with `;` on Windows. A value that names no folder is an error. Their subfolders are included, and a symbolic link counts as the place that it points to. Files that `tdln` only reads are not limited: an export for `dl -f`, a saved preview for `--expect-plan`, and a backup for `recover`. The folder `staging` in the data directory is always allowed, because a `fwd --mode clone` keeps files there for a short time. `up` never sends a file from the data directory.

Set these variables where the agent cannot change them, for example in the configuration that starts the agent. A program that has its own shell can remove a variable. The limits stop mistakes and instructions hidden in a chat. They do not stop a program that works against you.

The [MCP server](cli.md#tdln-mcp) has no tool that sends unless you start it with `--allow-send`, and these limits apply to its tools too.

`login`, `logout`, `recover` and `update` are not limited, and `backup` is limited only in where it writes. An interrupted `up --rm` is finished by the next real `up`, so it waits until `TDLN_READ_ONLY` is off and `TDLN_ALLOWED_DIRS`, if set, includes the folder of the file.

## Local streaming server

*Code: `crates/tdl-serve/`*

`tdln dl --serve` is built for one user on one computer:

- It listens only on `127.0.0.1`.
- Every request needs the header `Authorization: Bearer <token>`. The token has 256 random bits, is stored with the session keys, and is compared in constant time.
- It serves only the messages that you named, and accepts only `GET` and `HEAD`.
- MIME types and file names from Telegram are checked before they go into headers, and responses carry `X-Content-Type-Options: nosniff`.
- Limits stop a client from using up memory or bandwidth: 128 connections, 16 ranges per request, a 16 MiB cache, and at most twice the file size (or 16 MiB, if that is more) over all ranges of a request. A connection ends after 10 seconds without complete headers or 60 seconds without activity, and a chunk that does not arrive from Telegram within 30 seconds counts as failed.

## Network

*Code: `crates/tdl-protocol/src/`*

- **Proxies.** For `https://` proxies, the certificate and host name are always verified. You can add a certificate authority with `TDLN_PROXY_CA`, but you cannot turn the check off. The internal bridge to a proxy listens on `127.0.0.1` with random credentials.
- **Telegram CDN.** Telegram serves some popular files from CDN servers, which `tdln` treats as untrusted. It checks their key and compares every block with a SHA-256 digest from Telegram's own servers. If a block does not match, it downloads that part from Telegram directly. CDN servers receive the token of the file, the API ID, and basic app details, but no account data.
- **Time servers.** SNTP answers count only if they match a random value in the request and the server says that its clock is synchronized.

## Backups

*Code: `crates/tdl-storage/src/backup/`*

A backup contains the session keys of all accounts. With a passphrase, it is encrypted with ChaCha20-Poly1305 and a key from Argon2id. **Without one, it is not encrypted**, and anyone who has the file can use your accounts. On Unix, files are created with mode `0600`.

`tdln recover` limits the unpacked size to 64 MiB, and restores the old credentials if the import fails.

## Updates and releases

- The install scripts and `tdln update` compare every archive with `tdln_checksums.txt` before they unpack it. The checksums come from the same release or mirror as the archive, so they find damage but not a manipulated source.
- `tdln update` rejects archives with links or with paths that lead outside. It never follows a redirect from HTTPS to HTTP and, with the default server, none to `localhost` or to a private IP address. It sends `GITHUB_TOKEN` only to `api.github.com` over HTTPS.
- Release archives have a signed build provenance. The scripts and `tdln update` do not check it, but you can [verify it yourself](installation.md#release-archive). npm packages are published with provenance too, without stored npm tokens.
- The Rust code forbids `unsafe`. CI checks every dependency of `tdln` for known vulnerabilities, license, and source, and bans OpenSSL.

## Extensions

Go `tdl` could run extensions: unsigned programs that received the session through a temporary file. `tdln` blocks them. `tdln extension` can only list and remove old ones.
