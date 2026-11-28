# TDL Next CLI Reference

TDL Next (`tdl`) follows [`clig.dev`](https://clig.dev/) conventions:
- **`stdout`**: Primary command output, `--json` / `--jsonl` payloads, `completion` scripts, `version`, and `--help`.
- **`stderr`**: Interactive prompts, QR login codes, `Viewport::Inline` progress (`F27`), `tracing` logs (`--debug`), and `error: ...` diagnostics.
- **Configuration precedence**: `CLI flags > TDL_* environment variables > defaults`.

---

## 1. Global Flags & Environment Variables

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `-n, --ns <NS>` | `TDL_NS` | `default` | Account/storage namespace (`[A-Za-z0-9][A-Za-z0-9._-]{0,63}`, no `..`) |
| `--storage <SPEC>` | `TDL_STORAGE` | `sqlite` | Storage spec: `sqlite`, `bolt`/`bbolt`, `file`, or `type=...,path=...` |
| `--proxy <URL>` | `TDL_PROXY` | Direct | Proxy URL (`socks5://`, `socks5h://`, `http://`, `https://`) |
| `--ntp <HOST>` | `TDL_NTP` | None | SNTP server `host[:port]` for clock skew correction |
| `--reconnect-timeout <DURATION>` | `TDL_RECONNECT_TIMEOUT` | `5m` | Go duration (`0` disables timeout) |
| `-t, --threads <N>` | `TDL_THREADS` | `4` | Max per-item transfer workers (`1..=64`) |
| `-l, --limit <N>` | `TDL_LIMIT` | `2` | Max concurrent transfer tasks (`1..=64`) |
| `--pool <N>` | `TDL_POOL` | `8` | DC media connection pool size (`0` = unlimited) |
| `--delay <DURATION>` | `TDL_DELAY` | `0` | Delay between tasks (Go duration string) |
| `-s, --size <BYTES>` | `TDL_SIZE` | `524288` | Transfer chunk size (`<= 524288` for downloads; 4 KiB divisor of 1 MiB) |
| `--template <TEMPLATE>` | `TDL_TEMPLATE` | `{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}` | Output filename template |
| `--debug`, `--verbose` | `TDL_DEBUG` | `false` | Diagnostic `stderr` tracing logs + detailed inline progress row |
| `--disable-progress-ps` | `TDL_DISABLE_PROGRESS_PS` | `false` | Hide `RSS:` / `CPU:` process stats line in inline progress |
| `--json` | — | `false` | Pretty JSON output on `stdout` (conflicts with `--jsonl`) |
| `--jsonl` | — | `false` | Compact single-line JSON Lines on `stdout` (conflicts with `--json`) |
| `--no-color` | `NO_COLOR`, `TERM=dumb` | auto | Disable ANSI color output (`NO_COLOR` overrides force-color envs) |

### Additional Environment Variables
- `TDL_DATA_DIR`: Data root directory (default `$HOME/.tdl` on Unix, `%USERPROFILE%\.tdl` on Windows).
- `TDL_API_ID` & `TDL_API_HASH`: Override built-in app credentials (both must be set and valid, `api_id > 0`; partial config exits `2`).
- `TDL_PROXY_CA` / `TDL_PROXY_CA_PEM`: Path to custom PEM CA certificate for `https://` proxies.
- `TDL_DISABLE_KEYRING`: `1`/`true`/`yes` forces `0o600` `vault.enc` instead of OS keychain.
- `TDL_VAULT_PASSPHRASE`: Derives `vault.enc` key via `Argon2id` instead of `vault.key` + HKDF.
- `TDL_UPDATE_BASE_URL`: Override GitHub API base URL for `tdl update` (testing/mirroring; `GITHUB_TOKEN` is only sent to `https://api.github.com`).
- `TDL_MTPROTO_ENDPOINT`, `TDL_TEST_DC_PUBKEY`, `TDL_TEST_CDN_PUBKEY`: Offline mock MTProto harness overrides.

---

## 2. Subcommands & Flags

### Authentication & Accounts
- **`tdl login`**
  - `-T, --type <desktop|code|qr>` (default `desktop`, case-insensitive; hidden deprecated `--code` alias)
  - `-d, --desktop <PATH>`: Telegram Desktop root, `tdata` dir, or executable
  - `-p, --passcode <PASSCODE>`: Telegram Desktop local passcode
  - `--account-index <INDEX>` / `--user-id <USER_ID>`: Non-interactive `tdata` selection
  - `--logout-desktop`: Log out Desktop client after import without prompting
- **`tdl account ls`** (alias `list`): `-o, --output <table|json|jsonl>`
- **`tdl account logout [NAMESPACE]`** / **`tdl logout [NAMESPACE]`**

### Transfers (`dl`, `up`, `fwd`)
- **`tdl download`** (alias **`dl`**)
  - `-u, --url <URL>` (comma-delimited), `-f, --file <FILE>` (comma-delimited)
  - `-d, --dir <DIR>` (default `downloads`)
  - `-i, --include <EXT>` / `-e, --exclude <EXT>` (mutually exclusive)
  - `--mime <MIME>`, `--min-size <BYTES>`, `--max-size <BYTES>`, `--filter <EXPR>` (`-` prints `EnvMessage` fields)
  - `--rewrite-ext`, `--skip-same`, `--desc`, `--takeout`, `--group`
  - `--continue` / `--restart` (mutually exclusive), `--overwrite`
  - `--serve`, `--port <PORT>` (default `8080`, binds `127.0.0.1`)
- **`tdl upload`** (alias **`up`**)
  - `-p, --path <PATH>` (comma-delimited; required unless `--to -` or `--caption -`)
  - `-c, --chat <CHAT>` (default Saved Messages), `--topic <ID>` (requires `--chat`), `--to <EXPR>` (`-` prints `UploadEnv` fields)
  - `-i, --include <EXT>` / `-e, --exclude <EXT>`
  - `--photo`, `--group` (<= 10 per album), `--rm` (post-confirm delete), `--restart`, `--caption <EXPR>` (`-` prints `UploadEnv` fields)
- **`tdl forward`** (alias **`fwd`**)
  - `--from <SOURCE>` (comma-delimited URLs or export JSONs)
  - `--to <EXPR>` (`-` prints `ForwardEnv` fields), `--edit <EXPR>` (`-` prints `ForwardEnv` fields)
  - `--mode <direct|clone>` (default `direct`)
  - `--silent`, `--dry-run`, `--single`, `--desc`, `--drop-author`, `--drop-captions`

### Chats (`chat`)
- **`tdl chat ls`**: `-o, --output <table|json|jsonl>`, `-f, --filter <EXPR>` (`-` prints `ChatDialog` fields)
- **`tdl chat export`**: `-c, --chat <CHAT>`, `-T, --type <time|id|last>` (default `time`), `--topic <ID>` / `--reply <ID>`, `-i, --input <INT>` (comma-delimited), `-f, --filter <EXPR>` (`-` prints `EnvMessage` fields), `-o, --output <FILE>` (default `tdl-export.json`), `--with-content`, `--raw`, `--all`, `--takeout`
- **`tdl chat users`**: `-c, --chat <CHAT>`, `-o, --output <FILE>` (default `tdl-users.json`), `--raw`

### Storage, Updates, Diagnostics, TUI & Utilities
- **`tdl backup`**: `-d, --dst <FILE>`, `--passphrase <PASSPHRASE>`, `--encrypt`
- **`tdl recover`**: `-f, --file <FILE>` (required), `--passphrase <PASSPHRASE>`
- **`tdl migrate`**: `--to <SPEC>` (`sqlite`), `--passphrase <PASSPHRASE>`, `-y, --yes`
- **`tdl update`** (alias **`upgrade`**): `-y, --yes`, `--dry-run`, `-v, --version <TAG>`, `-f, --force`
- **`tdl extension`** (aliases **`extensions`**, **`ext`**): global `--dry-run`; subcommands `list` (`ls`), `install [--force] <TARGET>...`, `upgrade [NAME]...`, `remove <NAME>...`
- **`tdl doctor`**: `--ntp-probe <HOST>`
- **`tdl completion <SHELL>`**: `bash`, `zsh`, `fish`, `powershell`, `elvish`
- **`tdl tui`**: `--view <transfers|queue|history|chats|network|accounts>`, `--no-mouse`, `--color <auto|mono|ansi16|ansi256|truecolor>`
- **`tdl version`** & **`tdl help`**

---

## 3. Deterministic Exit Codes (`crates/tdl-cli/src/exit_code.rs`)

| Code | Variant | Meaning |
|---:|---|---|
| `0` | `Ok` | Success, `--help`, `version`, or `BrokenPipe` (silent exit) |
| `1` | `General` | General runtime error, `dl` mixed partial-batch failure (`completed` and `failed` both non-empty; total/single failure returns typed `EngineError` code `2`/`4`/`5`/`6`), blocked `ext install`/`upgrade` |
| `2` | `Usage` | Invalid CLI args/flags, invalid `TDL_*` env, `expr`/template syntax error, `TuiError::NotATty`, unknown subcommand |
| `3` | `Auth` | Unauthenticated namespace, `SecretNotFound`, `AuthKeyDuplicated`, invalid code/2FA password, `ServeError::Auth` |
| `4` | `Network` | `ProtocolError` transport/RPC/proxy/NTP errors, rate limit failure, `ServeError::{Bind,Io,Http}` |
| `5` | `Storage` | `StorageError`, `DiskFull`, `Io`, `UnsafePath`, `InvalidFilename`, `PermissionDenied`, `ForwardsRestricted`, `DropAuthorForbidden` |
| `6` | `Integrity` | `EngineError::{Integrity,NotFound,InvalidState}`, `ProtocolError::NotFound` |
| `130` | `SigInt` | Interrupted by `SIGINT` (`2`) |
| `143` | `SigTerm` | Terminated by `SIGTERM` (`15`) |

---

## 4. JSON / JSONL Output Schemas

| Command | `--json` / `--jsonl` Payload Fields |
|---|---|
| `login` | `{ namespace, user_id, username, home_dc, method }` |
| `account ls` | Array (`--json`) or lines (`--jsonl`) of `AccountSummary` |
| `logout` | `LogoutSummary` |
| `dl` | `DlSummaryJson { completed: [{ task_id, destination, total_bytes, resumed_bytes }], skipped_existing, skipped_filtered, skipped_deleted, deleted_ids, failed: [{ source, error }] }` (`--jsonl` emits each `DlItemJson` line then `DlSummaryJson`; mixed partial-batch failure emits `completed` + `failed` and exits `1`, while total/single-item failure exits `2`/`4`/`5`/`6` on `stderr`) |
| `dl --serve` | Single-line `{ url, token, allowlist_count }` (both `--json` and `--jsonl`) |
| `up` | `UpSummaryJson { uploaded: [{ source_path, thumb_path, target_peer_id, sent_message_ids }], skipped_idempotent, removed_files }` (`--jsonl` emits each item then summary) |
| `forward` | `{ forwarded_count, cloned_count, dry_run_count, skipped_deleted, deleted_ids, sent_message_ids, dry_run_items? }` (`dry_run_items`: `[{ from_peer_id, message_ids, to_peer_id, to_peer_label, topic_id?, mode, silent }]` when `--dry-run` is active) |
| `chat ls` | `ChatDialogRecord` list (`id`, `type`, `visible_name`, `username`, `topics`) |
| `chat export` | `{ chat_id, output_path, exported_count }` |
| `chat users` | `{ chat_id, output_path, users_count, admins_count, kicked_count, banned_count, bots_count, skipped_buckets }` |
| `backup` | `{ output_path, encrypted, namespaces_exported, bytes_written }` |
| `recover` / `migrate` | `MigrationReport` |
| `update` | `UpdateCheckResult` (`--dry-run` / up-to-date) or `UpdateApplyResult` |
| `ext ls` | `{ deprecated: true, execution_blocked: true, extensions_dir, legacy_entries, guidance }` |
| `doctor` | `DoctorReport` + `network_probe: { mtproto_endpoint, proxy_endpoint }` |
| `version` | `{ name, version, os, arch, repository }` |

---

## 5. Inline Progress UI (`F27`, `crates/tdl-cli/src/progress.rs`)

- Renders exclusively to **`stderr`**, leaving `stdout` clean for `--json`/`--jsonl` and pipes (verified with split `stdout=PIPE` + `stderr=PTY`).
- Uses `terminal_size_of(io::stderr())` and clamps height to `rows.saturating_sub(2).clamp(1, 8)` rows with CJK/grapheme width truncation (`tdl_tui::text`).
- Coalesces `EngineEvent`s on a `140 ms` tick, recovers from `broadcast::RecvError::Lagged` via `engine.snapshot()`, and restores the cursor (`\x1b[?25h`) via RAII `Drop` and a panic hook.
- **Normal mode**: Displays active tasks, progress bars, speed/ETA, and `... +{hidden} more` overflow summaries.
- **Diagnostic mode (`--debug`)**: Adds internal details (`debug: chunk=... workers=... rate=... latency=...ms`).
- **`--disable-progress-ps`**: Suppresses the process footer (`RSS: ...` via `/proc/self/status` `VmRSS` on Linux, `CPU: active` elsewhere).
- **Non-TTY / `TERM=dumb`**: Emits plain text event lines without ANSI cursor control sequences.
