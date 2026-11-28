# CLI reference

This page lists every `tdl` command, option, environment variable, JSON output shape and exit code. For a guided tour, start with the [Quickstart](quickstart.md). Run `tdl <command> --help` for the same information in your terminal.

- [Conventions](#conventions)
- [Global options](#global-options)
- [Other environment variables](#other-environment-variables)
- [Commands](#commands)
- [JSON output](#json-output)
- [Exit codes](#exit-codes)
- [Inline progress](#inline-progress)

## Conventions

`tdl` follows the [Command Line Interface Guidelines](https://clig.dev/):

- stdout carries results only: command output, `--json`/`--jsonl` payloads, completion scripts, `version` and `--help`.
- stderr carries everything else: prompts, QR codes, progress, `--debug` logs and `error: ...` messages.
- Settings are resolved in this order: command-line flags, then `TDL_*` environment variables, then built-in defaults.

There is no `--version` flag; use `tdl version`.

## Global options

Global options can appear before or after the subcommand.

| Flag | Environment variable | Default | Description |
|---|---|---|---|
| `-n`, `--ns <NS>` | `TDL_NS` | `default` | Account namespace. 1 to 64 characters from `A-Z a-z 0-9 . _ -`, starting with a letter or digit, without `..`. |
| `--storage <SPEC>` | `TDL_STORAGE` | `sqlite` | Storage backend. Legacy Go specs (`bolt`, `file`, `type=bolt,path=...`) select the source for `tdl migrate`. |
| `--proxy <URL>` | `TDL_PROXY` | none | Proxy URL: `socks5://`, `socks5h://`, `http://` or `https://`. |
| `--ntp <HOST>` | `TDL_NTP` | none | SNTP server (`host[:port]`) used to correct clock skew. |
| `--reconnect-timeout <DURATION>` | `TDL_RECONNECT_TIMEOUT` | `5m` | Reconnect timeout, for example `30s` or `5m`. `0` disables it. |
| `-t`, `--threads <N>` | `TDL_THREADS` | `4` | Workers per file, `1` to `64`. |
| `-l`, `--limit <N>` | `TDL_LIMIT` | `2` | Files transferred at the same time, `1` to `64`. |
| `--pool <N>` | `TDL_POOL` | `8` | Media connections per data center. `0` means unlimited. |
| `--delay <DURATION>` | `TDL_DELAY` | `0` | Pause between tasks, for example `500ms` or `2s`. |
| `-s`, `--size <BYTES>` | `TDL_SIZE` | `524288` | Chunk size. Must be a multiple of 4096 that divides 1 MiB, at most 524288. |
| `--template <TEMPLATE>` | `TDL_TEMPLATE` | see below | Download filename template. See [Filtering and templates](filtering-and-templates.md#filename-templates). |
| `--debug` | `TDL_DEBUG` | off | Print diagnostic logs to stderr and show more detail in progress output. |
| `--verbose` | | off | Same as `--debug`. |
| `--disable-progress-ps` | `TDL_DISABLE_PROGRESS_PS` | off | Hide the process stats line (RSS, CPU) in progress output. |
| `--json` | | off | Print results as pretty-printed JSON. Cannot be combined with `--jsonl`. |
| `--jsonl` | | off | Print results as JSON Lines, one object per line. Cannot be combined with `--json`. |
| `--no-color` | | off | Disable colored output. Color is also off when `NO_COLOR` is set to a non-empty value or `TERM=dumb`. |

The default template is:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

Boolean environment variables accept `1`, `true`, `yes`, `on` and `0`, `false`, `no`, `off`.

## Other environment variables

| Variable | Description |
|---|---|
| `TDL_DATA_DIR` | Data directory. Defaults to `~/.tdl` (`%USERPROFILE%\.tdl` on Windows). |
| `TDL_API_ID`, `TDL_API_HASH` | Use your own Telegram API credentials. Set both or neither. |
| `TDL_PROXY_CA` (or `TDL_PROXY_CA_PEM`) | Path to a PEM CA certificate to trust for an `https://` proxy. |
| `TDL_DISABLE_KEYRING` | Set to `1`, `true` or `yes` to store secrets in an encrypted vault file instead of the OS keychain. |
| `TDL_VAULT_PASSPHRASE` | Derive the vault file's key from this passphrase instead of a key file. |
| `TDL_UPDATE_BASE_URL` | GitHub API base URL used by `tdl update`. |
| `GITHUB_TOKEN` | Token for `tdl update` requests. Only sent to `https://api.github.com`. |

## Commands

| Command | Alias | Description |
|---|---|---|
| [`login`](#tdl-login) | | Log in to a Telegram account. |
| [`account ls`](#tdl-account) | `account list` | List logged-in namespaces. |
| [`account logout`, `logout`](#tdl-logout) | | Log out and delete local session data. |
| [`download`](#tdl-download) | `dl` | Download media from message links or exported JSON. |
| [`upload`](#tdl-upload) | `up` | Upload files or directories. |
| [`forward`](#tdl-forward) | `fwd` | Forward or copy messages. |
| [`chat ls`, `chat export`, `chat users`](#tdl-chat) | | List chats, export message history, export members. |
| [`backup`, `recover`](#tdl-backup-and-tdl-recover) | | Back up and restore all namespaces. |
| [`migrate`](#tdl-migrate) | | Import data from Go tdl. |
| [`update`](#tdl-update) | `upgrade` | Update the `tdl` binary. |
| [`doctor`](#tdl-doctor) | | Run diagnostics. |
| [`completion`](#tdl-completion) | | Print a shell completion script. |
| [`tui`](#tdl-tui) | | Open the fullscreen terminal UI. |
| [`extension`](#tdl-extension) | `extensions`, `ext` | Inspect or remove legacy Go tdl extensions. |
| `version` | | Print version information. |
| `help` | | Print help for a command. |

### tdl login

```text
tdl login [-T desktop|code|qr] [OPTIONS]
```

| Option | Description |
|---|---|
| `-T`, `--type <TYPE>` | `desktop` (default), `code` or `qr`. |
| `-d`, `--desktop <PATH>` | Telegram Desktop root directory, `tdata` directory or executable. |
| `-p`, `--passcode <PASSCODE>` | Telegram Desktop local passcode. |
| `--account-index <INDEX>` | Import this `tdata` account (0-based) without prompting. |
| `--user-id <USER_ID>` | Import the `tdata` account with this user ID without prompting. |
| `--logout-desktop` | Log Telegram Desktop out after importing, without prompting. |

`--code` is accepted as a hidden alias for `-T code`.

### tdl account

```text
tdl account ls [-o table|json|jsonl]
```

`-o`, `--output` selects the format (default `table`). The global `--json` and `--jsonl` flags override it.

### tdl logout

```text
tdl logout [NAMESPACE]
tdl account logout [NAMESPACE]
```

Logs out of `NAMESPACE` (default: the active namespace from `-n`) and deletes its local session and credentials.

### tdl download

```text
tdl dl (-u URL | -f FILE)... [OPTIONS]
```

| Option | Default | Description |
|---|---|---|
| `-u`, `--url <URL>` | | Message link. Repeat or comma-separate for several. |
| `-f`, `--file <FILE>` | | Exported chat JSON file. Repeat or comma-separate for several. |
| `-d`, `--dir <DIR>` | `downloads` | Output directory. |
| `-i`, `--include <EXT>` | | Only download these extensions. Conflicts with `--exclude`. |
| `-e`, `--exclude <EXT>` | | Skip these extensions. Conflicts with `--include`. |
| `--mime <MIME>` | | Only download these MIME type prefixes, for example `image/` or `video/mp4`. |
| `--min-size <BYTES>` | | Skip media smaller than this. |
| `--max-size <BYTES>` | | Skip media larger than this. |
| `--filter <EXPR>` | | Filter expression. `-` prints the available fields. |
| `--rewrite-ext` | | Fix the file extension based on the detected content type. |
| `--skip-same` | | Skip files that already exist with the same name and size. |
| `--desc` | | Download newest messages first. |
| `--takeout` | | Use a Telegram Takeout session. |
| `--group` | | Expand media albums to all their items. |
| `--continue` | | Resume unfinished downloads. Conflicts with `--restart`. |
| `--restart` | | Start unfinished downloads over. Conflicts with `--continue`. |
| `--overwrite` | | Overwrite existing files. |
| `--serve` | | Serve the media over HTTP on `127.0.0.1` instead of downloading. |
| `--port <PORT>` | `8080` | Port for `--serve`. |

With `--serve`, every request needs the `Authorization: Bearer <token>` header that `tdl` prints at startup, and media is available at `/<dialog_id>/<message_id>`. See [Stream media to a player](quickstart.md#stream-media-to-a-player).

### tdl upload

```text
tdl up -p PATH... [OPTIONS]
```

| Option | Description |
|---|---|
| `-p`, `--path <PATH>` | File or directory. Repeat or comma-separate for several. |
| `-c`, `--chat <CHAT>` | Target chat: `me`/`self`, `@username`, numeric ID or link. Defaults to Saved Messages. Conflicts with `--to`. |
| `--topic <ID>` | Forum topic ID. Requires `--chat`. |
| `--to <EXPR>` | Target chat, or an expression that picks one per file. `-` prints the available fields. Conflicts with `--chat` and `--topic`. |
| `-i`, `--include <EXT>` | Only upload these extensions. Conflicts with `--exclude`. |
| `-e`, `--exclude <EXT>` | Skip these extensions. Conflicts with `--include`. |
| `--photo` | Send images as compressed photos instead of documents. |
| `--group` | Send files as albums of up to 10 items. |
| `--rm` | Delete each local file after Telegram confirms the upload. |
| `--restart` | Ignore saved upload state and upload everything again. |
| `--caption <EXPR>` | Caption expression producing HTML. `-` prints the available fields. |

### tdl forward

```text
tdl fwd --from SOURCE... [OPTIONS]
```

| Option | Default | Description |
|---|---|---|
| `--from <SOURCE>` | | Message link or exported JSON file. Repeat or comma-separate for several. |
| `--to <EXPR>` | Saved Messages | Target chat, or an expression that picks one for each message or album. `-` prints the available fields. |
| `--edit <EXPR>` | | Caption expression producing HTML. Implies `--mode clone`. `-` prints the available fields. |
| `--mode <MODE>` | `direct` | `direct` forwards on the server; `clone` sends a copy without the "Forwarded from" header. |
| `--silent` | | Send without a notification sound. |
| `--dry-run` | | Show what would be sent without sending. |
| `--single` | | Forward album items one by one. |
| `--desc` | | Forward newest messages first. |
| `--drop-author` | | Hide the original author. |
| `--drop-captions` | | Remove media captions. |

In `direct` mode, messages from chats that do not allow forwarding are copied instead.

### tdl chat

```text
tdl chat ls [-o table|json|jsonl] [-f EXPR]
tdl chat export -c CHAT [OPTIONS]
tdl chat users -c CHAT [OPTIONS]
```

`chat ls` lists your chats and forum topics.

| Option | Default | Description |
|---|---|---|
| `-o`, `--output <FORMAT>` | `table` | `table`, `json` or `jsonl`. |
| `-f`, `--filter <EXPR>` | | Filter expression. `-` prints the available fields. |

`chat export` writes message history to a JSON file that `tdl dl -f` and `tdl fwd --from` accept.

| Option | Default | Description |
|---|---|---|
| `-c`, `--chat <CHAT>` | Saved Messages | Chat username, numeric ID or link. |
| `-T`, `--type <TYPE>` | `time` | Range type: `time`, `id` or `last`. |
| `-i`, `--input <INT>` | | Range. `time` and `id` take `start,end` (or nothing for everything); `last` takes a count. |
| `--topic <ID>` | | Only export this forum topic or reply thread. |
| `--reply <ID>` | | Same as `--topic`. |
| `-f`, `--filter <EXPR>` | | Filter expression. `-` prints the available fields. |
| `-o`, `--output <FILE>` | `tdl-export.json` | Output file. |
| `--with-content` | | Include message text. |
| `--raw` | | Include raw message data. |
| `--all` | | Include messages without media. |
| `--takeout` | | Use a Telegram Takeout session. |

`chat users` exports a chat's members to a JSON file.

| Option | Default | Description |
|---|---|---|
| `-c`, `--chat <CHAT>` | | Chat username, numeric ID or link. Required. |
| `-o`, `--output <FILE>` | `tdl-users.json` | Output file. |
| `--raw` | | Include raw user data. |

### tdl backup and tdl recover

```text
tdl backup [-d FILE] [--passphrase PASSPHRASE | --encrypt]
tdl recover -f FILE [--passphrase PASSPHRASE]
```

`backup` writes all namespaces to a compressed archive. Without `-d`/`--dst`, the file is named `YYYY-MM-DD-HH_MM_SS.backup.tdl`. `--passphrase` encrypts the archive (`.backup.tdl.enc`); `--encrypt` prompts for the passphrase instead.

`recover` restores a `.backup.tdl` or `.backup.tdl.enc` archive given with `-f`/`--file`.

### tdl migrate

```text
tdl migrate [--to sqlite] [--passphrase PASSPHRASE] [-y]
```

Imports Go tdl storage into tdl-next. By default it looks for Go tdl data in the data directory. To read from somewhere else, pass the global `--storage` option, for example `--storage "type=bolt,path=$HOME/.tdl/data"`. `--to` only accepts `sqlite`. `-y`, `--yes` skips the confirmation prompt. See [Migrating from Go tdl](migration.md).

### tdl update

```text
tdl update [--dry-run] [-y] [-v TAG] [-f]
```

| Option | Description |
|---|---|
| `--dry-run` | Show the current and latest version without changing anything. |
| `-y`, `--yes` | Update without asking for confirmation. |
| `-v`, `--version <TAG>` | Install this release tag instead of the latest stable release. |
| `-f`, `--force` | Reinstall even if the version is already current. |

See [Updating](installation.md#updating).

### tdl doctor

```text
tdl doctor [--ntp-probe HOST]
```

Checks configuration, storage, secrets, proxy, NTP and data center connectivity without printing secrets. `--ntp-probe` queries an SNTP server (`host[:port]`) as part of the check.

### tdl completion

```text
tdl completion bash|zsh|fish|powershell|elvish
```

Prints a completion script to stdout. See [Shell completions](installation.md#shell-completions).

### tdl tui

```text
tdl tui [--view VIEW] [--no-mouse] [--color MODE]
```

| Option | Default | Description |
|---|---|---|
| `--view <VIEW>` | `transfers` | Starting view: `transfers`, `queue`, `history`, `chats`, `network` or `accounts`. |
| `--no-mouse` | | Disable mouse capture. |
| `--color <MODE>` | `auto` | `auto`, `mono`, `ansi16`, `ansi256` or `truecolor`. |

See [Fullscreen TUI](tui.md).

### tdl extension

```text
tdl extension list
tdl extension remove NAME... [--dry-run]
```

Go tdl's binary extensions are not supported. `list` (alias `ls`) shows legacy extension directories without running them, and `remove` deletes them; `--dry-run` previews the removal. `install` and `upgrade` exist only to explain that extensions are blocked, and exit with code 1. Running a legacy extension as `tdl <name>` fails with exit code 2. See [Compatibility](compatibility.md) for alternatives.

## JSON output

With `--json`, commands print one pretty-printed JSON document. With `--jsonl`, they print compact JSON, one object per line. `completion` and `tui` do not produce JSON.

| Command | Fields |
|---|---|
| `login` | `namespace`, `user_id`, `username`, `home_dc`, `method` |
| `account ls` | Array (`--json`) or one line per account (`--jsonl`) of `namespace`, `app_kind`, `api_id`, `home_dc`, `user_id`, `username`, `first_name`, `last_name`, `is_bot`, `updated_at_ms` |
| `logout`, `account logout` | `namespace`, `remote_logged_out`, `local_purged` |
| `dl` | `completed` (items with `task_id`, `destination`, `total_bytes`, `resumed_bytes`), `skipped_existing`, `skipped_filtered`, `skipped_deleted`, `deleted_ids`, `failed` (items with `source`, `error`) |
| `dl --serve` | `url`, `token`, `allowlist_count` (a single line, also with `--json`) |
| `up` | `uploaded` (items with `source_path`, `thumb_path`, `target_peer_id`, `sent_message_ids`), `skipped_idempotent`, `removed_files` |
| `fwd` | `forwarded_count`, `cloned_count`, `dry_run_count`, `skipped_deleted`, `deleted_ids`, `sent_message_ids`, and `dry_run_items` when `--dry-run` produced any |
| `chat ls` | Array of `id`, `type`, `visible_name`, `username`, `topics`. Empty fields are omitted. |
| `chat export` | `chat_id`, `output_path`, `exported_count` |
| `chat users` | `chat_id`, `output_path`, `users_count`, `admins_count`, `kicked_count`, `banned_count`, `bots_count`, `skipped_buckets` |
| `backup` | `output_path`, `encrypted`, `namespaces_exported`, `bytes_written` |
| `recover`, `migrate` | `namespaces_imported`, `sessions_imported`, `peers_imported`, `resume_entries_imported`, `extras_imported` |
| `update --dry-run` | `current_version`, `latest_version`, `asset_name`, `asset_url`, `checksum_url`, `signature_url`, `update_available`, `forced` |
| `update` | `check` (the object above), `updated`, `binary_path`, `sha256_hex`, `signature_verified` |
| `doctor` | `version`, `healthy`, `config`, `storage`, `secrets`, `legacy_sources`, `pool`, `ntp`, `connectivity`, `network_probe` |
| `extension list` | `deprecated`, `execution_blocked`, `extensions_dir`, `legacy_entries`, `guidance` |
| `version` | `name`, `version`, `os`, `arch`, `repository` |

With `dl --jsonl`, each completed file is printed as its own line, followed by the summary line. These lines are written when the run finishes.

## Exit codes

| Code | Meaning | Typical causes |
|---:|---|---|
| `0` | Success | Also returned for `--help`, `version`, and when stdout is closed early (for example piping into `head`). |
| `1` | General failure | One or more files in a `dl` run failed; `extension install` or `extension upgrade`. |
| `2` | Usage error | Invalid arguments or `TDL_*` values, invalid expression or template, end of input at a prompt, `tdl tui` without a terminal, running a legacy extension. |
| `3` | Authentication | Namespace not logged in, missing stored credentials, wrong login code or 2FA password, `AUTH_KEY_DUPLICATED`. |
| `4` | Network | Connection or request timeout, proxy or TLS failure, `--serve` could not bind its port. |
| `5` | Storage or permission | Database or disk errors, disk full, an unsafe path rejected, permission denied, forwarding restricted by the source chat. |
| `6` | Integrity | Checksum mismatch, message or chat not found, invalid task state. |
| `130` | Interrupted | Stopped with `SIGINT` (`Ctrl+C`). |
| `143` | Terminated | Stopped with `SIGTERM`. |

## Inline progress

Commands that transfer files (`dl`, `up`, `fwd`) draw a progress display on stderr, so stdout stays clean for `--json` and `--jsonl`.

- It uses at most 8 lines. Extra transfers are summarized as `... +N more`.
- Long filenames, including CJK text and emoji, are truncated by display width.
- It redraws about every 140 ms and restores the cursor on exit, including after a crash.
- When stderr is not a terminal, or `TERM=dumb`, it prints plain status lines instead.
- `--debug` adds detail; `--disable-progress-ps` hides the process stats line.

## See also

- [Quickstart](quickstart.md)
- [Filtering and templates](filtering-and-templates.md)
- [Fullscreen TUI](tui.md)
- [Compatibility with Go tdl](compatibility.md)
