# CLI Reference

`tdl-next` (`tdl`) follows the [Command Line Interface Guidelines (`clig.dev`)](https://clig.dev/):

- **`stdout`**: Primary command output, `--json` / `--jsonl` machine payloads, shell `completion` scripts, `version`, and `--help`.
- **`stderr`**: Interactive prompts, QR login codes, bounded inline progress UI, `--debug` diagnostics, and `error: ...` messages.
- **Configuration precedence**: `CLI flags > TDL_* environment variables > defaults`.

---

## 1. Global Options & Environment Variables

| Flag | Environment Variable | Default | Description |
|---|---|---|---|
| `-n, --ns <NS>` | `TDL_NS` | `default` | Account/storage namespace (`[A-Za-z0-9][A-Za-z0-9._-]{0,63}`, no `..`) |
| `--storage <SPEC>` | `TDL_STORAGE` | `sqlite` | Storage spec: `sqlite`, or legacy `bolt`/`file`/`type=...,path=...` for migration |
| `--proxy <URL>` | `TDL_PROXY` | Direct | Outbound proxy (`socks5://`, `socks5h://`, `http://`, `https://`) |
| `--ntp <HOST>` | `TDL_NTP` | None | SNTP server `host[:port]` for MTProto clock-skew adjustment |
| `--reconnect-timeout <DUR>` | `TDL_RECONNECT_TIMEOUT` | `5m` | Reconnect/RPC timeout (`30s`, `5m`, or `0` to disable) |
| `-t, --threads <N>` | `TDL_THREADS` | `4` | Max concurrent chunk workers per transfer item (`1..=64`) |
| `-l, --limit <N>` | `TDL_LIMIT` | `2` | Max concurrent transfer tasks (`1..=64`) |
| `--pool <N>` | `TDL_POOL` | `8` | Per-DC media connection pool size (`0` = unbounded) |
| `--delay <DUR>` | `TDL_DELAY` | `0` | Inter-task delay (e.g. `500ms`, `2s`) |
| `-s, --size <BYTES>` | `TDL_SIZE` | `524288` | Chunk size (`4096..=524288`; must be a 4 KiB divisor of `1 MiB`) |
| `--template <TPL>` | `TDL_TEMPLATE` | `{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}` | Output filename template |
| `--debug`, `--verbose` | `TDL_DEBUG` | `false` | Emit diagnostic `stderr` logs and detailed inline progress metrics |
| `--disable-progress-ps` | `TDL_DISABLE_PROGRESS_PS` | `false` | Hide `RSS:` / `CPU:` process telemetry footer in inline progress |
| `--json` | — | `false` | Pretty-printed JSON output on `stdout` (conflicts with `--jsonl`) |
| `--jsonl` | — | `false` | Newline-delimited JSON Lines on `stdout` (conflicts with `--json`) |
| `--no-color` | `NO_COLOR`, `TERM=dumb` | auto | Disable ANSI color sequences (`NO_COLOR` overrides force-color envs) |

### Additional Runtime Environment Variables

| Variable | Purpose |
|---|---|
| `TDL_DATA_DIR` | Data directory (default `$HOME/.tdl` on Unix, `%USERPROFILE%\.tdl` on Windows) |
| `TDL_API_ID` & `TDL_API_HASH` | Override built-in Telegram API credentials (both must be set together) |
| `TDL_PROXY_CA` / `TDL_PROXY_CA_PEM` | Custom PEM CA certificate path for `https://` proxies |
| `TDL_DISABLE_KEYRING` | Set `1`/`true` to use encrypted `0o600` `vault.enc` instead of OS Keychain |
| `TDL_VAULT_PASSPHRASE` | Derive `vault.enc` encryption key via `Argon2id` instead of `vault.key` + HKDF |
| `TDL_UPDATE_BASE_URL` | Custom GitHub Releases API base URL (`GITHUB_TOKEN` is only sent to `api.github.com`) |

---

## 2. Commands

### Authentication & Accounts

- **`tdl login`**
  - `-T, --type <desktop|code|qr>`: Login flow (default `desktop`; hidden `--code` compatibility alias)
  - `-d, --desktop <PATH>`: Custom Telegram Desktop root or `tdata` directory
  - `-p, --passcode <PASSCODE>`: Telegram Desktop local passcode
  - `--account-index <INDEX>` / `--user-id <USER_ID>`: Non-interactive `tdata` account selector
  - `--logout-desktop`: Log out Desktop client after import without interactive prompt
- **`tdl account ls`** (alias `list`): `-o, --output <table|json|jsonl>`
- **`tdl account logout [NAMESPACE]`** / **`tdl logout [NAMESPACE]`**

### Media Transfers

- **`tdl download`** (alias **`dl`**)
  - `-u, --url <URL>` (comma-delimited Telegram message URLs)
  - `-f, --file <FILE>` (comma-delimited JSON export files)
  - `-d, --dir <DIR>` (default `downloads`)
  - `-i, --include <EXT>` / `-e, --exclude <EXT>` (mutually exclusive extension filters)
  - `--mime <MIME>`, `--min-size <BYTES>`, `--max-size <BYTES>`
  - `--filter <EXPR>`: Filter messages via `expr` (`-` prints `EnvMessage` schema)
  - `--rewrite-ext`: Adjust file extension from detected MIME magic bytes
  - `--skip-same`: Skip existing files matching post-rewrite filename and byte size
  - `--desc`: Reverse download order (newest first)
  - `--takeout`: Wrap history/media RPCs in a Telegram Takeout session
  - `--group`: Automatically expand media albums (`grouped_id`)
  - `--continue` / `--restart` (mutually exclusive), `--overwrite`
  - `--serve`, `--port <PORT>` (default `8080`, binds `127.0.0.1` with Bearer token auth)
- **`tdl upload`** (alias **`up`**)
  - `-p, --path <PATH>` (comma-delimited files or directories)
  - `-c, --chat <CHAT>`: Target chat (`me` / `self` / `@username` / numeric ID / URL; defaults to Saved Messages)
  - `--topic <ID>`: Target forum topic ID (requires `--chat`)
  - `--to <EXPR>`: Dynamic destination router (`-` prints `UploadEnv` schema)
  - `-i, --include <EXT>` / `-e, --exclude <EXT>`
  - `--photo`: Upload images as compressed Telegram photos instead of documents
  - `--group`: Bundle uploads into media albums (up to 10 items per album)
  - `--rm`: Remove local source files only after server confirmation
  - `--restart`: Bypass upload idempotency cache
  - `--caption <EXPR>`: Dynamic HTML caption expression (`-` prints `UploadEnv` schema)
- **`tdl forward`** (alias **`fwd`**)
  - `--from <SOURCE>`: Comma-delimited message URLs or exported JSON files
  - `--to <EXPR>`: Target chat or router expression (`me` / `@chat` / `expr`; `-` prints `ForwardEnv` schema)
  - `--edit <EXPR>`: Dynamic HTML caption rewrite expression (`-` prints `ForwardEnv` schema)
  - `--mode <direct|clone>` (default `direct`; automatically clones when source restricts forwarding if permitted)
  - `--silent`, `--dry-run`, `--single`, `--desc`, `--drop-author`, `--drop-captions`

### Chat Inspection & Export

- **`tdl chat ls`**: `-o, --output <table|json|jsonl>`, `-f, --filter <EXPR>` (`-` prints `ChatDialog` schema)
- **`tdl chat export`**: `-c, --chat <CHAT>`, `-T, --type <time|id|last>` (default `time`), `--topic <ID>` / `--reply <ID>`, `-i, --input <INT>` (comma-delimited), `-f, --filter <EXPR>`, `-o, --output <FILE>` (default `tdl-export.json`), `--with-content`, `--raw`, `--all`, `--takeout`
- **`tdl chat users`**: `-c, --chat <CHAT>`, `-o, --output <FILE>` (default `tdl-users.json`), `--raw`

### Persistence, Maintenance & UI

- **`tdl backup`**: `-d, --dst <FILE>`, `--passphrase <PASSPHRASE>`, `--encrypt`
- **`tdl recover`**: `-f, --file <FILE>`, `--passphrase <PASSPHRASE>`
- **`tdl migrate`**: `--to sqlite`, `--passphrase <PASSPHRASE>`, `-y, --yes`
- **`tdl update`** (alias **`upgrade`**): `-y, --yes`, `--dry-run`, `-v, --version <TAG>`, `-f, --force`
- **`tdl extension`** (aliases **`extensions`**, **`ext`**): `list` (`ls`), `remove <NAME>...` (`install`/`upgrade` blocked for security)
- **`tdl doctor`**: `--ntp-probe <HOST>`
- **`tdl completion <SHELL>`**: `bash`, `zsh`, `fish`, `powershell`, `elvish`
- **`tdl tui`**: `--view <transfers|queue|history|chats|network|accounts>`, `--no-mouse`, `--color <auto|mono|ansi16|ansi256|truecolor>`
- **`tdl version`** & **`tdl help`**

---

## 3. Deterministic Exit Codes

| Code | Category | Trigger Conditions |
|---:|---|---|
| `0` | `Ok` | Command succeeded (`--help`, `version`, or clean `BrokenPipe`) |
| `1` | `General` | Partial batch failure in `dl` (both `completed` and `failed` non-empty) or blocked legacy `ext` install |
| `2` | `Usage` | Invalid CLI arguments, malformed `TDL_*` env, invalid `expr`/template syntax, prompt EOF, or `tdl tui` on non-TTY |
| `3` | `Auth` | Unauthenticated namespace, missing/corrupt secret vault, `AUTH_KEY_DUPLICATED`, invalid 2FA/code, or `401` in `serve` |
| `4` | `Network` | MTProto transport/RPC timeout, proxy/TLS failure, SNTP failure, or HTTP server bind/IO error |
| `5` | `Storage` | SQLite error, `ENOSPC` disk full, `SafePath` traversal/symlink rejection, `PermissionDenied`, or `noforwards` restriction |
| `6` | `Integrity` | Checksum / `FileHash` mismatch, target peer/message `NotFound`, or invalid task state transition |
| `130` | `SigInt` | Interrupted cleanly via `SIGINT` (`Ctrl+C`) |
| `143` | `SigTerm` | Terminated cleanly via `SIGTERM` |

---

## 4. Machine-Readable Output (`--json` & `--jsonl`)

| Command | Output Schema Summary |
|---|---|
| `login` | `{ namespace, user_id, username, home_dc, method }` |
| `account ls` | Array (`--json`) or stream (`--jsonl`) of `{ namespace, user_id, username, home_dc, has_secret }` |
| `dl` | `DlSummaryJson { completed, skipped_existing, skipped_filtered, skipped_deleted, deleted_ids, failed }` (`--jsonl` streams each item before the final summary) |
| `dl --serve` | `{ url, token, allowlist_count }` |
| `up` | `UpSummaryJson { uploaded, skipped_idempotent, removed_files }` |
| `forward` | `{ forwarded_count, cloned_count, dry_run_count, skipped_deleted, deleted_ids, sent_message_ids, dry_run_items? }` |
| `chat ls` | List of `{ id, type, visible_name, username, topics }` |
| `chat export` | `{ chat_id, output_path, exported_count }` |
| `chat users` | `{ chat_id, output_path, users_count, admins_count, kicked_count, banned_count, bots_count, skipped_buckets }` |
| `backup` | `{ output_path, encrypted, namespaces_exported, bytes_written }` |
| `recover` / `migrate` | `{ namespaces_imported, sessions_imported, peers_imported, resume_entries_imported, extras_imported }` |
| `update` | `UpdateCheckResult` or `UpdateApplyResult` |
| `doctor` | `DoctorReport` + `network_probe` |
| `version` | `{ name, version, os, arch, repository }` |

---

## 5. Inline Progress UI

- Writes exclusively to **`stderr`**, keeping `stdout` clean when piping `--json` / `--jsonl` to `jq` or scripts.
- Clamps height to at most **8 rows** (`rows.saturating_sub(2).clamp(1, 8)`), summarizing overflow tasks as `... +N more` and truncating filenames on grapheme/CJK display width boundaries.
- Updates at a bounded `140 ms` cadence and restores cursor visibility (`\x1b[?25h`) via RAII `Drop` and panic hooks.
- Degrades automatically to plain line-oriented status messages when `stderr` is not a TTY or `TERM=dumb`.
