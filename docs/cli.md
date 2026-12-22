# CLI reference

**English** · [简体中文](zh/cli.md)

Complete specification for **`tdln`**: options, `TDLN_*` environment variables, subcommands, JSON output shapes, and exit codes. Run `tdln <command> --help` for built-in terminal help.

- [Conventions](#conventions)
- [Global options](#global-options)
- [Additional environment variables](#additional-environment-variables)
- [Commands](#commands)
- [JSON output](#json-output)
- [Exit codes](#exit-codes)
- [Inline progress](#inline-progress)

## Conventions

`tdln` follows [clig.dev](https://clig.dev/):

- **`stdout`** carries command payloads only: tables, `--json` / `--jsonl` documents, shell completions, `version`, and `--help`.
- **`stderr`** carries interactive prompts, QR codes, bounded progress bars, `--debug` traces, and `error: ...` diagnostics.
- **Precedence:** command-line flags override `TDLN_*` environment variables, which override built-in defaults.
- **Version:** `tdln --version` / `-V` prints `tdln <version>`; `tdln version` prints full build metadata (and supports `--json` / `--jsonl`). `update -v` / `--version <TAG>` keeps its own subcommand flag.
- **Look:** on a color terminal the CLI shares the TUI's palette: named ANSI colors, dim secondary text, no backgrounds, and the blue-to-orange brand gradient in 24-bit color when `COLORTERM` is `truecolor` or `24bit`. Results print as one receipt line, a status glyph, a bold headline, and dim details such as `✓ Downloaded 4 files · 6.50 MB · 1 already downloaded`. Pipes, `NO_COLOR`, `--no-color`, and `TERM=dumb` get the same wording without glyphs or escape codes, and `--json` / `--jsonl` output never changes.

## Global options

Global flags may appear before or after the subcommand name.

| Flag | Environment variable | Default | Description |
|---|---|---|---|
| `-n`, `--ns <NS>` | `TDLN_NS` | `default` | Account namespace (`1..=64` ASCII chars `[A-Za-z0-9._-]`, starting alphanumeric, no `..`). |
| `--storage <SPEC>` | `TDLN_STORAGE` | `sqlite` | Storage backend: `sqlite`, the only one. `type=sqlite,path=<PATH>` is still accepted, but `path` is ignored with a warning: the database is always `tdln.sqlite` in the data directory (`TDLN_DATA_DIR`). |
| `--proxy <URL>` | `TDLN_PROXY` | auto | Set a proxy (`socks5://`, `socks5h://`, `http://`, `https://`) or choose `direct`. By default, `tdln` checks `ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` and then the OS proxy for a listening port. `TDLN_NO_SYSTEM_PROXY=1` or any nonempty entry in `NO_PROXY` / `no_proxy` disables all automatic detection. Explicit proxy settings still apply. |
| `--ntp <HOST>` | `TDLN_NTP` | none | Measure and cache the clock offset from an SNTP server (`host[:port]`). Transfers, previews and chat commands require a successful probe when configured. Use `--debug` to see the offset in milliseconds. The measurement leaves the system and Telegram protocol clocks unchanged. |
| `--reconnect-timeout <DURATION>` | `TDLN_RECONNECT_TIMEOUT` | `5m` | Reconnect timeout (`30s`, `5m`, `1h30m`; `0` disables). |
| `-t`, `--threads <N>` | `TDLN_THREADS` | `4` | Concurrent chunk workers per transfer (`1..=64`). |
| `-l`, `--limit <N>` | `TDLN_LIMIT` | `2` | Concurrent transfer tasks (`1..=64`). |
| `--pool <N>` | `TDLN_POOL` | `8` | Media TCP connections per data center (`1..=64`). |
| `--delay <DURATION>` | `TDLN_DELAY` | `0` | Delay between download starts in a batch (`500ms`, `2s`, etc.). |
| `-s`, `--size <BYTES>` | `TDLN_SIZE` | `524288` | Transfer chunk size (`4096` multiple dividing `1048576`, max `524288`). |
| `--template <TEMPLATE>` | `TDLN_TEMPLATE` | see below | Download filename template ([Filtering and templates](filtering-and-templates.md#filename-templates)). |
| `--debug` / `--verbose` | `TDLN_DEBUG` | off | Emit diagnostic logs and verbose progress stats on `stderr`. |
| `--disable-progress-ps` | `TDLN_DISABLE_PROGRESS_PS` | off | Hide the process RSS/CPU line in inline progress. |
| `--json` | | off | Emit pretty-printed JSON on `stdout` (conflicts with `--jsonl`). |
| `--jsonl` | | off | Emit compact JSON Lines on `stdout` (conflicts with `--json`). |
| `--json-errors` | | off | On failure, append one structured JSON error record as the last `stderr` line while `stdout` and the exit code stay unchanged. |
| `--no-color` | `NO_COLOR` | off | Disable ANSI color (also disabled when `NO_COLOR` is non-empty or `TERM=dumb`). |

An empty `--template` falls back to the default. Default `--template`:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

The default template clamps the file-name portion to 100 characters while keeping the rendered path within 255 bytes total after prepending the numeric IDs (extension preserved on a best-effort basis — an overlong extension may itself be too long to keep); custom templates are validated per component instead.

Boolean `TDLN_*` variables accept `1`/`true`/`yes`/`on` and `0`/`false`/`no`/`off`.

## Additional environment variables

| Variable | Description |
|---|---|
| `TDLN_DATA_DIR` | State directory (default `~/.tdl-next`, or `%USERPROFILE%\.tdl-next` on Windows). |
| `TDLN_API_ID`, `TDLN_API_HASH` | Custom Telegram API credentials (must be set together). |
| `TDLN_PROXY_CA` / `TDLN_PROXY_CA_PEM` | Custom PEM CA bundle trusted for `https://` `CONNECT` proxies. |
| `TDLN_NO_SYSTEM_PROXY` | Boolean; when true, skip system proxy detection and connect directly unless `--proxy` / `TDLN_PROXY` names a proxy. |
| `TDLN_DOWNLOAD_DIR` | Default download directory for `tdln dl` and `tdln tui` (`downloads` under the current directory when unset); `-d` / `--dir` overrides it. |
| `TDLN_DISABLE_KEYRING` | Set to `1` to use `vault.enc` for new logins or recovery. Existing keychain accounts require keychain access. This setting does not migrate them. |
| `TDLN_VAULT_PASSPHRASE` | Derive the `vault.enc` encryption key from this passphrase via Argon2id. |
| `TDLN_BACKUP_PASSPHRASE` | Passphrase for `tdln backup` and `tdln recover` without exposing it in command-line arguments (overridden by `--passphrase`). |
| `TDLN_UPDATE_BASE_URL` | Override GitHub API base URL for `tdln update`; that command then skips system proxy detection. |
| `TDLN_NO_UPDATE_CHECK` | Boolean; when true, never check for or mention new releases ([Release notices](#release-notices)). A set `CI` has the same effect. |
| `TDLN_INSTALL_CHANNEL` | How this copy was installed: `standalone`, `npm`, `pnpm`, `bun`, `yarn`, `cargo`, `homebrew`, `docker`, or `source`. Release notices and `tdln update` use it to name the right update command. For a bundled binary the Node launcher respects an explicit `npm`, `pnpm`, `bun` or `yarn` choice and otherwise infers the manager from the path. Container images set `docker`. |
| `TDLN_BINARY_PATH` | Override native binary path resolved by the `tdl-next` npm launcher. |
| `GITHUB_TOKEN` | Authenticated GitHub API token for `tdln update` (sent only over HTTPS to `api.github.com`). |

## Commands

| Command | Aliases | Summary |
|---|---|---|
| [`login`](#tdln-login) | | Authenticate a Telegram account (`desktop`, `code`, `qr`). |
| [`account ls`](#tdln-account) | `account list` | List authenticated account namespaces. |
| [`logout`, `account logout`](#tdln-logout) | | Log out of a namespace and purge local session secrets. |
| [`download`](#tdln-download) | `dl` | Download media from links or exported JSON, or stream via `--serve`. |
| [`upload`](#tdln-upload) | `up` | Upload local files or directories to Telegram. |
| [`forward`](#tdln-forward) | `fwd` | Forward or clone messages between chats. |
| [`chat ls`, `chat export`, `chat users`](#tdln-chat) | | Inspect chats, export message history, or export participants. |
| [`backup`, `recover`](#tdln-backup-and-tdln-recover) | | Export or restore `.backup.tdln` / `.backup.tdln.enc` archives. |
| [`update`](#tdln-update) | `upgrade` | Verify and apply binary updates from GitHub Releases. |
| [`doctor`](#tdln-doctor) | | Run secret-free configuration, storage, and DC diagnostics. |
| [`capabilities`](#tdln-capabilities) | `schema` | Describe the compiled command tree as versioned JSON without connecting. |
| [`completion`](#tdln-completion) | | Generate shell completion scripts. |
| [`tui`](#tdln-tui) | | Launch the fullscreen terminal UI (`tui` feature, enabled by default). |
| [`extension`](#tdln-extension) | `extensions`, `ext` | Inspect or remove legacy extension directories (execution blocked). |
| `version` | | Print version and target metadata; on a color terminal, after the TDL-NEXT banner with a short laser reveal (`--no-animation` skips the reveal). |
| `help` | | Print global or subcommand help. |

### tdln login

```text
tdln login [-T desktop|code|qr] [OPTIONS]
```

| Option | Description |
|---|---|
| `-T`, `--type <TYPE>` | Choose `desktop` (default), `code`, or `qr`. Replace the deprecated `--code` alias with `-T code` in scripts. |
| `-d`, `--desktop <PATH>` | Telegram Desktop root directory, `tdata` directory, or executable path. |
| `-p`, `--passcode <PASSCODE>` | Telegram Desktop local passcode. |
| `--account-index <INDEX>` | Non-interactive 0-based `tdata` account index. |
| `--user-id <USER_ID>` | Non-interactive `tdata` user ID selector. |
| `--logout-desktop` | Delete the selected Telegram Desktop account's local session files after import without prompting. Without this flag, answering yes to the Desktop logout prompt has the same effect. If the selected slot now belongs to another user, import stops. Cleanup rechecks the selected Desktop session before deleting files. |

All login methods (`desktop`/`tdata` import, `code`, `qr`) refuse to run when the active namespace is already signed in. This includes restored sessions with a home data center key and no saved user ID. Use `-n <other-namespace>` or `tdln logout` first. Completing an older prompt cannot replace an account saved or restored while the prompt was open.

### tdln account

```text
tdln account ls [-o table|json|jsonl]
```

Lists namespaces with a stored authorization key for their home data center. `-o` / `--output` defaults to `table`. Global `--json` / `--jsonl` override it.

If a credential store is unavailable, `account ls` lists the accounts it can read and warns on `stderr` about the others. Backups still require access to every bound account.

An application configuration restored without a home data center key stays available for backup and does not count toward `sessions_imported`. If there is no saved user ID, you can sign in normally. A saved user profile without that key is omitted from `account ls` and marked `profile` in the TUI. Its namespace stays reserved. Restore the full session, use another namespace, or explicitly clear the profile with `tdln logout <namespace>` before signing in again.

### tdln logout

```text
tdln logout [NAMESPACE]
tdln account logout [NAMESPACE]
```

Logs out of `NAMESPACE` (defaulting to `-n` / `TDLN_NS`) and deletes its session snapshot and secret-store credentials. Logout revokes the session on Telegram (`auth.logOut`) and falls back to local purge with a warning if the remote revocation fails. Finish or pause transfers in that namespace and stop any `dl --serve` session first. If another process replaces the session, reopen the account before starting another transfer or logging out.

### tdln download

```text
tdln dl (-u URL | -f FILE)... [OPTIONS]
```

| Option | Default | Description |
|---|---|---|
| `-u`, `--url <URL>` | | Telegram message URL(s), comma-separated or repeated. |
| `-f`, `--file <FILE>` | | Exported chat JSON file(s), comma-separated or repeated. Exports with a root `"type"` resolve by chat kind — supported Telegram Desktop chat types map to `user`/`chat`/`channel` — so a same-numbered peer of another kind never matches; older untyped exports keep the previous lookup. |
| `-d`, `--dir <DIR>` | `downloads` | Destination directory, relative to the current directory unless absolute (env `TDLN_DOWNLOAD_DIR`). |
| `-i`, `--include <EXT>` | | Include only these extensions (conflicts with `--exclude`). |
| `-e`, `--exclude <EXT>` | | Exclude these extensions (conflicts with `--include`). |
| `--mime <MIME>` | | Match MIME type prefixes (for example `image/`, `video/mp4`). |
| `--min-size <BYTES>` | | Minimum media size in bytes (inclusive). |
| `--max-size <BYTES>` | | Maximum media size in bytes (inclusive). |
| `--rewrite-ext` | | Derive the extension from the detected MIME type. A name conflict preserves the existing file and staged bytes for a known-size retry. Repeat `--rewrite-ext` on CLI retries. The TUI remembers this flag but never overwrites existing files. |
| `--skip-same` | | Skip files with matching names and byte sizes. With `--rewrite-ext`, also consider possible rewritten names: `file.bin` may become `file.txt` but not `file.log`. This check does not compare file contents. A path this batch already skipped is reserved: `--overwrite` cannot replace it through another item's planned or rewritten destination. |
| `--desc` | | Schedule downloads in descending message ID order across chats. Concurrent downloads may finish in a different order. |
| `--takeout` | | Wrap download calls in a Telegram Takeout session. |
| `--group` | | Expand grouped media albums automatically. |
| `--continue` | | Resume incomplete `.part` downloads — automatic by default (conflicts with `--restart`). |
| `--restart` | | Discard saved progress and restart from byte 0 (conflicts with `--continue`). An already-completed destination remains overwrite-protected; use `--overwrite` to replace it. |
| `--overwrite` | | Overwrite existing destination files. |
| `--dry-run` | | Preview resolved destinations and conflicts without downloading anything (conflicts with `--takeout` and `--serve`). |
| `--expect-plan FILE` | | Check a saved JSON download preview before transferring. Conflicts with `--dry-run`, `--takeout` and `--serve`. |
| `--progress-jsonl` | | Stream JSON Lines progress and errors on `stderr` (conflicts with `--dry-run` and `--serve`; defaults `stdout` to `--jsonl`). |
| `--serve` | | Serve allowlisted media over HTTP on `127.0.0.1` instead of saving (`serve` feature; conflicts with download-only filter, grouping, and overwrite flags). |
| `--port <PORT>` | `8080` | Loopback TCP port for `--serve` (`serve` feature). |

If the remote size is unknown, `--min-size` and `--max-size` exclude the file, and `--skip-same` alone never skips it by name.

For a known-size file, `resumed_bytes` counts previously completed bytes accepted for reuse, not bytes received this run. `--restart` reports zero. Standard downloads split interior gaps to avoid fetching whole completed 4 KiB blocks again; unaligned edges may overlap. When a file reference refresh supplies a size for a stream, the final length must match before publication. If SQLite cannot save a refreshed file reference, a DC migration, or a rate-limit state change, the download fails before publication (exit `5` for a single file). If a `.part` staging file cannot be read (permissions or an I/O error), the resume fails and keeps the recorded progress instead of discarding it — fix the file and retry. With `--jsonl`, read completed items and the final summary from stdout and diagnostics from stderr; check the exit code even when no summary is printed.

Before resuming a known-size download, `tdln` reads back chunks with recorded CRC32 checksums. Damaged chunks are downloaded again and excluded from `resumed_bytes`. This adds local reads for large partial files. Ordinary downloads retain length and header checks for older partial files. A checked download requires checksums for all saved ranges. If any are missing, either finish the ordinary transfer or preview and execute a new plan with `--restart`.

If a refresh changes the size or content of a known-size file, `tdln` saves the replacement metadata and clears the old progress and checksums in one transaction. It resizes the staging file only after the transaction commits. If the transaction fails, the previous progress and staging file remain available for retry. The first chunk of a replacement file downloads before the remaining chunks run in parallel.

When canceling a paused download, `tdln` checks the staging path saved in the cancellation transaction. If another process moved the task, the previous path is left alone.

Legacy `<filename>.part` files can share a name with an unrelated download. To reuse or remove one, `tdln` requires a complete header with a matching recorded checksum and checks for other owners. If ownership cannot be verified, it leaves the old file in place. A new attempt starts from zero under a task-specific name.

### tdln upload

```text
tdln up -p PATH... [OPTIONS]
```

For `--chat` and `--to`, a positive numeric ID must identify a single peer type. When user, basic group and channel IDs overlap, use a username or an explicit type. For raw ID `7201`, use `user:7201` for the user, `-7201` for the basic group or `-1000000007201` for the channel or supergroup.

| Option | Description |
|---|---|
| `-p`, `--path <PATH>` | Local file or directory path(s), comma-separated or repeated. Recursive traversal skips internal staging artifacts (`.tdln.<id>.part`, `.tdln-rm-<id>.tmp`, and `.tdln-rm-<id>.stage` directories). You can still name a file explicitly. |
| `-c`, `--chat <CHAT>` | Target peer (`me`/`self`, `@username`, numeric ID, or URL; defaults to Saved Messages). |
| `--topic <ID>` | Destination forum topic or thread ID (`>= 0`). Requires `--chat`. Since v0.2.0, `--topic 1` (General) and omitting `--topic` share an upload receipt. Older clients can use separate receipts. Check the chat before retrying across that version boundary. |
| `-i`, `--include <EXT>` | Upload only matching extensions (conflicts with `--exclude`). |
| `-e`, `--exclude <EXT>` | Skip matching extensions (conflicts with `--include`). |
| `--photo` | Upload images as compressed photos rather than documents. |
| `--group` | Batch uploads into albums of up to 10 items. |
| `--rm` | Delete local sources only after confirmed delivery. Uploads hash sources with SHA-256, verify each part before sending, and recheck the file before deletion. A `.thumb` sidecar shared by several batches is deleted only when this run confirmed sending the same bytes. Older receipts still prevent duplicate sends, but neither receipts nor recovery journals without digests authorize deletion. Ordinary cleanup stages files in the private data directory. If the source is on a different mount or the mount cannot be verified, it uses a private subdirectory beside the source. Finish interrupted cleanup with the current version before downgrading, even without `--expect-plan`. Older clients leave these local records pending. Keep those directories private. Omit `--rm` if other writers can change their contents. Uploads interrupted before upgrading or changing part size may restart from zero. |
| `--restart` | Ignore cached upload resume state and re-upload from scratch. |
| `--caption <TEXT>` | Literal caption string parsed as Telegram HTML. |
| `--dry-run` | Preview planned upload batches without uploading, sending, or removing files. |
| `--plan` | With `--dry-run`, read file and thumbnail contents to produce a reusable JSON plan. The default listing skips full hashing for fresh inputs and cannot authorize `--expect-plan`. |
| `--expect-plan FILE` | Check all batches and planned removals before uploading. Conflicts with `--dry-run`. |
| `--progress-jsonl` | Stream JSON Lines progress and errors on `stderr` (conflicts with `--dry-run`; defaults `stdout` to `--jsonl`). |

Audio uploads include the duration rounded to the nearest second, with a minimum of one second. If the duration is unknown, `tdln` sends the file as a document. MP4 uploads advertise streaming only when the movie metadata (`moov`) precedes the first media payload (`mdat`).

Uploads and forwards require a distinct positive message ID for each item in the batch. An upload writes a pending receipt before sending. A confirmed rejection restores the previous receipt, if any. If a newer receipt has already been written, it stays in place.

If confirmation is incomplete or saving, reading or restoring a receipt fails, check the destination chat before retrying. An unresolved pending receipt blocks automatic resending and keeps local files in place. Use `--restart` only if you intend to resend the whole batch.

### tdln forward

```text
tdln fwd --from SOURCE... [OPTIONS]
```

| Option | Default | Description |
|---|---|---|
| `--from <SOURCE>` | | Source message URL(s) or exported JSON file(s), comma-separated or repeated. Non-link values are literal file paths — name whitespace is preserved; prefix a path that resembles a link with `./` so it reads as a file. |
| `--to <PEER>` | Saved Messages | Destination peer (`me`/`self`, `@username`, numeric ID, or URL). |
| `--topic <ID>` | | Destination forum topic / reply thread ID (`>= 0`). |
| `--edit <TEXT>` | | Replace the caption or message with Telegram HTML and use `clone`. If the parsed text is blank (including empty tags), the original text and selected mode stay in effect. |
| `--mode <MODE>` | `direct` | `direct` (server forward; auto-clones if restricted) or `clone` (headerless copy). Clone files in `data_dir/staging/clone_*` cannot be resumed. After an interruption, startup cancels the recorded staging tasks and removes identifiable temporary files. Re-run `tdln fwd` to retry. |
| `--silent` | | Deliver silently without notification sound. |
| `--dry-run` | | Preview planned forward actions without sending. |
| `--expect-plan FILE` | | Check a saved JSON preview and require the planned delivery route. Conflicts with `--dry-run`. |
| `--single` | | Send only the messages specified by the sources, each separately. One link to an album sends just that item. To send every item separately, supply each link. |
| `--desc` | | Forward in descending message ID order across chats. Unless `--single` is set, each album stays together and sorts by its highest included ID. |
| `--drop-author` | | Strip original author header. |
| `--drop-captions` | | Strip original media captions. Direct forwarding also requires `--drop-author`. Use `--mode clone` to send a copy. When the combination is invalid, the whole batch stops before sending. |
| `--progress-jsonl` | | Stream JSON Lines progress and errors on `stderr` (conflicts with `--dry-run`; defaults `stdout` to `--jsonl`). |

A link ending in `?single` selects only that message. A regular link to the same album still selects the whole album unless you use `--single`. Overlapping selections are sent once, even with `--desc`.

### tdln chat

```text
tdln chat ls [-o table|json|jsonl]
tdln chat export [-c CHAT] [OPTIONS]
tdln chat users -c CHAT [OPTIONS]
```

- **`chat ls`**: Lists accessible dialogs and forum topics (`-o table|json|jsonl`). Copy `Target` into `--chat` or `--to` to select the right dialog even when raw IDs overlap. The same value is `target` in JSON and JSONL.
- **`chat export`**: Exports message history atomically for `tdln dl -f` and `tdln fwd --from`:
  - `-c, --chat <CHAT>` (default Saved Messages), `-T, --type <time|id|last>` (default `time`), `-i, --input <INT>` (`start,end` for `time`/`id`, in either order; `count` for `last`), `--topic <ID>` (alias `--reply <ID>`), `-o, --output <FILE>` (default `tdln-export.json`), `--with-content`, `--raw`, `--all`, `--takeout`.
  - Each exported message record always contains `id`, `type`, and `file`; `--with-content` adds `date` (unix timestamp) and `text`; `--raw` adds selected message metadata (IDs, timestamps, text, counters and flags), not the full Telegram object, media descriptors or formatting entities. The root object carries `"id"` plus a `"type"` of `user`, `chat`, or `channel` (the linked discussion group's kind for `--topic`), which `tdln dl -f`/`fwd --from` honor on re-import.
- **`chat users`**: Exports participant buckets (`users`, `admins`, `kicked`, `banned`, `bots`) to `-o, --output <FILE>` (default `tdln-users.json`), with optional `--raw`. For basic groups, the export lists members, administrators (including the creator) and bots. Telegram does not provide kicked or banned lists for these groups. If Telegram withholds a basic group’s member list, the command reports `users`, `admins` and `bots` in `skipped_buckets`. A visible group with no bots has `bots_count` zero and its bot list is complete.

`chat export` and `chat users` write a temporary file beside the destination. If the final check detects cancellation after flushing the data, any existing output stays in place.

### tdln backup and tdln recover

```text
tdln backup [-d FILE|DIR] [--passphrase PASSPHRASE | --encrypt]
tdln recover -f FILE [--passphrase PASSPHRASE]
```

`backup` writes all namespaces into a zstd-compressed JSON snapshot (`YYYY-MM-DD-HH_MM_SS.backup.tdln` by default or when `-d` names an existing directory, or `.backup.tdln.enc` encrypted with `Argon2id` + `ChaCha20-Poly1305` when `--passphrase`, `TDLN_BACKUP_PASSPHRASE`, or interactive `--encrypt` is used). `recover` restores a `.backup.tdln` or `.backup.tdln.enc` archive atomically (prompting interactively on a TTY when the archive is encrypted and neither `--passphrase` nor `TDLN_BACKUP_PASSPHRASE` is set). Prefer `--encrypt` / interactive prompting or `TDLN_BACKUP_PASSPHRASE` over passing `--passphrase` on the command line.

If an automatic name already exists, `backup` appends a sequence number before the archive suffix, such as `-1.backup.tdln.enc`. An explicitly named file may be replaced. JSON output reports the actual `output_path`.

Finish or pause transfers before running `recover`. Restoring a different account into a namespace clears that namespace's old transfer records, history and resume metadata. Files on disk stay in place. Restoring the same account keeps its tasks and history.

If recovery fails after changing stored credentials, `tdln` attempts to restore them in reverse order. If that rollback also fails, keep the backup and check the affected accounts with `tdln account ls` before retrying.

### tdln update

```text
tdln update [--dry-run] [-y] [-v TAG] [-f]
tdln update --notify on|off
```

Checks or installs verified releases from `beautifulrem/tdl-next` (`--dry-run`, `-y`/`--yes`, `-v`/`--version <TAG>`, `-f`/`--force`). A copy installed by npm, pnpm, Bun, Yarn, Cargo, Homebrew, or Docker uses its own update procedure. `tdln update` prints the command unless you use `--force` to replace the binary. An explicit `-v` selects the matching Docker tag. For a pinned Homebrew version or an npm prerelease, use the release archive. `--notify off` turns [release notices](#release-notices) off for the data directory and `--notify on` turns them back on (`--json` prints `{"notify": true|false}`). The earliest supported `tdln` tag is `v0.1.1`. See the [installation guide](installation.md#install-script) for legacy `tdl` releases.

The updater rejects draft releases and verifies that the returned tag matches the version you selected before downloading any assets. A leading `v` is optional. Prereleases are not published to npm. Container users can pull the exact `v`-prefixed prerelease tag.

The updater requires a single matching checksum for the selected archive. Canceling during extraction leaves the installed executable in place. Once replacement starts, the updater finishes the swap or attempts to restore the old executable.

#### Release notices

After a command that leaves a result to read (`login`, `account`, `logout`, `dl`, `up`, `fwd`, `chat`, `backup`, `recover`, `doctor`), tdln mentions a newer stable release when one is out. It asks GitHub at most once a day (an hour after a failed check) from a separate background process, so no command waits on the network, and the next command shows the answer. Only the latest stable release counts, never drafts or pre-releases. What the notice offers depends on how tdln was installed:

| Installed with | Notice |
|---|---|
| Release archive or install script | Asks `Update now? [y/N]`. `y` installs that release with the same checks as `tdln update`, `n` stops asking about that release, and anything else asks again the next day. |
| npm, pnpm, Bun, Yarn | Prints the tool's command, for example `npm install -g tdl-next@X.Y.Z`. |
| Cargo | Prints `cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag vX.Y.Z tdl-cli`. |
| Homebrew | Prints `brew upgrade <formula>`. |
| Source build (`target/release`) | Prints `git pull && cargo build --release --locked --bin tdln`. |
| Container image | Nothing; pull a newer image instead. |

The same release is mentioned at most once a day. Nothing is shown or checked when:

- stdin, stdout, or stderr is not a terminal, or the output is JSON (`--json`, `--jsonl`, `ls -o json|jsonl`);
- the command is `update`, `version`, `completion`, `extension`, `tui` (which has [its own banner](tui.md#new-releases)), or `dl --serve`;
- `TDLN_NO_UPDATE_CHECK` is true, `CI` is set to anything but `0`/`false`/`no`/`off`, or `tdln update --notify off` was run.

A notice never changes a command's output or exit code. The check uses the command's proxy and CA settings and `TDLN_UPDATE_BASE_URL`, sends nothing from your accounts, and keeps its state in `update-check.json` in the data directory.

### tdln doctor

```text
tdln doctor [--ntp-probe HOST] [--strict]
```

Runs secret-free health checks across configuration, SQLite WAL, secret store, media pool, proxy, DC reachability, and optional `--ntp-probe <HOST>`. Exits `0` by default even when degraded; pass `--strict` to exit `1` when `healthy` is `false` (while still writing the full text or JSON report to `stdout`).

### tdln completion

```text
tdln completion bash|zsh|fish|powershell|elvish
```

Writes completion scripts for `tdln` to `stdout`. See [Shell completions](installation.md#shell-completions).

### tdln tui

```text
tdln tui [--view VIEW] [-d DIR] [--no-mouse] [--no-animation] [--color MODE]
```

Opens the fullscreen terminal UI (`--view transfers|queue|history|chats|network|accounts`, `-d`/`--dir` for where its downloads land, `--no-mouse`, `--no-animation`, `--color auto|color|mono`). Requires an interactive TTY and the `tui` Cargo feature. See [Fullscreen TUI](tui.md).

### tdln extension

```text
tdln extension list
tdln extension remove NAME... [--dry-run]
```

Unsigned binary extensions are blocked for security. `list` (`ls`) inspects `~/.tdl-next/extensions` without executing binaries, and `remove` deletes entries (`--dry-run` previews). `install` and `upgrade` exit with code `1`; unknown external subcommands exit with code `2`. See [Migrating from Go `tdl`](migration.md).

### tdln capabilities

`tdln capabilities --json` (alias `schema`) inspects the compiled command tree locally. `schema_version: 1` includes `features`, `output_modes`, `exit_codes`, and `cli`. Use `tdln schema up` or `tdln capabilities chat export --json` to return just one subtree in `cli`, including inherited flags on its root. Aliases resolve to canonical names. Unknown paths exit `2`. In the full tree global flags appear once where declared. Defaults are declared values, not current environment or configuration. Runtime checks still apply. `side_effects` lists possible user-visible actions, including forwarding's clone fallback. An empty list means select a subcommand. `up` includes `delete` because any real upload may finish previously authorized `--rm` cleanup. Only `--rm` requests new deletions. `effects_by_flag` replaces the list by long option name. `--dry-run` takes precedence and means `read_only`. These labels exclude incidental cache/session maintenance and are not authorization.

`requires` and `conflicts` refer to argument IDs, not flag spellings. For example, `up --topic` requires `chat` and `dl --port` requires `serve` in builds with HTTP serving. `requires` covers unconditional Clap dependencies, not value-dependent runtime checks.

```sh
tdln dl -f out.json -d ./media --continue --skip-same --dry-run --json --json-errors > plan.json
tdln up -p ./videos -c me --group --dry-run --plan --json > upload-plan.json
# Run separately after a successful preview and review
tdln dl -f out.json -d ./media --continue --skip-same --expect-plan plan.json --progress-jsonl > receipts.jsonl 2> events.jsonl
```

- `dl`/`up --dry-run` requires login and may query Telegram metadata and open local storage. It neither transfers media nor creates download destinations, changes transfer tasks, sends messages, or removes sources (even with `--rm`). It returns one plan with `dry_run_count`, `dry_run_items`, and skip counts in either JSON mode. Download items show peer/message, size (`null` if unknown), and destination before content-based `--rewrite-ext`. Check `failed` for collisions. No `--takeout` or `--serve`. Upload items show source, target, `kind`, and 1-based `batch`; `skipped_idempotent` counts prior sends. Check `would_remove_count` and `would_remove_files` even when `dry_run_count` is zero. With `--rm` a prior confirmed upload can still remove a matching source. The list covers this batch and assumes successful delivery; file identity, including the recorded SHA-256 digest, is rechecked when removing. The plan takes no locks or reservations; permissions, resume state, and targets are rechecked during actual execution.
- Upload plans and receipts pair `target_peer_id` with `target_peer_kind` (`user`, `chat` or `channel`). Forwarding plans include `from_peer_kind` and `to_peer_kind` alongside the numeric IDs.
- Global `--json-errors` preserves `stdout` and exit status. On failure, parse only the final `stderr` line: `{"schema_version":1,"type":"error","category":"usage","code":"usage","exit_code":2,"retryable":false,"message":"Invalid arguments; see --help for usage"}`. Use `code`, not `message` (for example `batch_failed` or `unhealthy`). Other diagnostics may precede it. `retryable` is a hint for protocol errors, rate limits and transient HTTP responses, not partial batches. `retry_after` is an optional delay in seconds (Telegram waits or a valid HTTP `Retry-After` on retryable responses). It is a hint about the failure, not permission to replay a send or deletion; check receipts first.
- `dl`/`up`/`fwd --progress-jsonl` streams compact JSON on `stderr`, implies `--json-errors`, suppresses debug logging, and defaults `stdout` to `--jsonl` unless `--json` is explicit. Incompatible with `--dry-run` and `--serve`. Drain both pipes concurrently. Use `type:progress` keyed by `task_id` (`kind`, `state`, `bytes_done`, `total_bytes`, `chunks_done`, `total_chunks`, `bytes_per_sec`, `eta_seconds`, `active_workers`, `target_workers`, `updated_at_ms`). Total `0` may mean unknown; timestamps may be `0` while queued. Download chunk counters track this attempt; a fully reused file can complete with 0/0 chunks. A task that finished staging but failed to publish can report `bytes_done` equal to `total_bytes` alongside `state:"failed"`. For a resumed download or upload `bytes_done` includes validated resumed bytes before the first successful new chunk or part. When a mid-transfer refresh shrinks, replaces, or resets the payload the task republishes a zeroed `bytes_done` snapshot carrying the new `total_bytes`/`total_chunks` before any replacement bytes, and a pending coalesced update is flushed ahead of a state change so `failed`/`paused` never carry stale counts. Snapshots can repeat or coalesce. Handle `rate_limit`, `resync` (snapshot replay after lag), `warning`, and `error`. A skipped item or server-side forward may emit no progress. Task completion does not confirm delivery: rely on the final receipt and exit status, including `resumed_bytes` in download receipts. After `resync` replace the previous task view; old finished tasks can be evicted. Use `stdout` for complete receipts.

### Checking a saved plan

Use `--dry-run --json` or `--dry-run --jsonl` for downloads and forwards. For uploads add `--plan`. Save the complete stdout of a successful preview in a regular file up to 64 MiB, outside the input and destination trees. Preserve the original bytes, especially 64-bit IDs. Repeat the operation with the same inputs and `--expect-plan FILE` in place of `--dry-run` and `--plan`. Keep the plan private. It contains account IDs, paths and fingerprints. Only the current command supplies execution arguments.

- The engine checks `plan_id` for edits, then checks the account and namespace before resolving sources. Use a trusted plan file. Anyone with write access can recompute the ID.
- Download plans include typed peers, media identities, destination metadata and each skip decision. A dynamic `.DownloadDate` template can change the path on every run. Checked downloads stop if a refreshed file reference changes the selected media or size. This also applies to staged clones.
- Reuse the original `tdln dl --expect-plan FILE` command only if the resolved work is unchanged. If some files have finished or the plan has changed, preview the remaining work with `--dry-run --json`, review it and pass the new plan to `--expect-plan`. The TUI and older clients without plan support cannot resume these tasks. Use `--restart` on a plan-aware client to discard progress and start over.
- Before downgrading, finish pending checked downloads and upload cleanup with a plan-aware client. Older clients cannot complete, resume or cancel a protected download. Use the same data directory and namespace (`-n`) throughout.
  1. Stop other transfers and repair any storage errors. In the final JSON or JSONL summary, collect every `task_id` from `completed[]` with `sync_pending: true` and from `outcomes[]` with a `warning`. A failure to record completion can produce a warning without `sync_pending`.
     - **Also list protected tasks across all namespaces**, even with an empty or incomplete receipt. An interrupted task can lack a `task_id` in the output. Save the IDs and paths returned by `sqlite3 -readonly "/path/to/tdln.sqlite" "SELECT t.id, t.namespace, t.state, t.destination FROM tasks t JOIN app_metadata m ON m.key='download_rewrite:'||t.id WHERE t.kind='download' AND json_extract(m.value_json,'$.requires_plan')=1;"` using the database in your data directory.
     - Startup recovery can verify an already published file. To finish a partial download, use the current client in the listed namespace. Preview only the unfinished inputs with the original destination and options plus `--dry-run --json`. Review the paths and replace `--dry-run` with `--expect-plan FILE` using the saved preview. Omit `--restart` to retain progress.
  2. Retry sync and verification using either method. A preview (`--dry-run`) skips this step.
     - With a terminal and TUI support, start `tdln tui --view history` and leave it running. Run the query in step 3 from another terminal. History can refresh before startup recovery finishes, shows only the latest 200 entries and omits task IDs.
     - On a headless host, make an encrypted pre-downgrade backup only if you can securely store credentials for all namespaces. Supply a nonempty `TDLN_BACKUP_PASSPHRASE` through your secret manager and run `tdln backup --encrypt -d "/existing/private/directory/" --json`. Use an existing private directory outside the transfer trees and protect the archive. Check that `encrypted` is `true`. A successful backup does not confirm download completion.
  3. **Verify every pending task by ID**. Use the database in your data directory and substitute each ID for `TASK_ID` in `sqlite3 -readonly "/path/to/tdln.sqlite" "SELECT state, destination FROM tasks WHERE kind='download' AND id='TASK_ID';"`.
     - For ordinary paths, match `destination` to the expected path in the receipt or reviewed plan. For a non-UTF-8 path, the display text loses information. Select `hex(destination)` in place of `destination` and decode the hex. If the bytes start with NUL followed by `tdln-path-v1:`, decode the remaining ASCII hex again. Compare the result with the original filesystem path as raw bytes on Unix or big-endian UTF-16 code units on Windows.
     - During startup recovery, repeat the query until every task returns `completed` with the expected path. Then press `q` if using the TUI. Repeat the protected-task query in step 1. Downgrade only if it returns no rows and all ID and path checks pass. If recovery stalls, keep the current version and investigate.
- A checked download publishes only to a free name. With `--overwrite`, it first moves the existing file into a new `.tdln-rm-<id>.stage` directory beside the destination and compares the moved file's identity and metadata with the plan. A mismatch stops publication. The client tries to restore the file without overwriting a new arrival.
- If restoration fails, check the preserved file at `changes[].recovery_path`. After a forced stop, look for the original filename in the staging directory. Keep both files if the destination is occupied. If the name is free, verify the saved file and move it back before retrying. Leave the download's `.part` file in place.
- If a checked download saved a file but stopped before recording completion, preview the same inputs again without `--restart`. This also works when `--rewrite-ext` changed the name. An item with `verify_task_id` names the actual destination and the task to verify. A matching plan retries directory sync and checks the saved bytes. This takes precedence over `--skip-same`. Even with `--overwrite`, this item cannot fetch media or replace the file. If the file or its checksums cannot be verified, keep it and investigate before retrying.
- Only `up --dry-run --plan` creates a reusable upload plan. Ordinary previews may still read files to check existing deliveries or pending cleanup. Checked uploads verify every batch before sending, recheck receipts under each batch lock and leave unrelated cleanup journals alone. For General, conflicting delivery records block retries and removal regardless of timestamps. Check the chat before using `--restart`. This sends another copy and, on confirmation, supersedes only the legacy record seen at send time. Check `would_remove_files` even for a fully skipped batch.
- Checked `up --rm` moves each confirmed source into the private data directory before the final content check and deletion. If this check fails or is canceled, the staged file stays there for the next checked preview. Keep that directory private to `tdln`. Both paths must be on the same mount, including on Linux systems with bind mounts. If the mount differs or cannot be verified, preview and run without `--rm`.
- Forward preflight compares text, formatting, photo and document metadata, locations (including live updates), albums, target, edits and delivery mode. The plan stores a content fingerprint without the coordinates. Direct forwarding sends message IDs to Telegram. A source edit after preflight can reach the destination because this request cannot require a specific revision. A checked direct forward stops if the server requires cloning. A checked server-side copy stops if staging becomes necessary.

#### Recovering upload cleanup

If a checked `up --rm` stops during cleanup after delivery, repeat the same command with `--dry-run --plan --json` in place of `--expect-plan FILE`. A plan with `cleanup_id` covers only pending cleanup for that account and invocation. Review `would_remove_files` and pass this fresh plan to `--expect-plan`. It sends nothing and leaves other cleanup records alone. When a cleanup path differs from the original upload path, `cleanup_sources` maps the path in `would_remove_files` or `removed_files` back to that original path. Preview again for any remaining uploads. Without `--plan`, `up --dry-run` previews the ordinary upload and excludes checked cleanup. Ordinary uploads automatically recover only ordinary cleanup records.

Upload deduplication uses the canonical path. Distinct hard links are separate inputs, so retry with the original paths after an uncertain delivery.

A pending cleanup counts as a delivery only for the same chat, topic, original `--caption` and media type. Changing the caption or switching between photo and document sends a new message unless a matching receipt already exists. If an older cleanup record lacks the caption fingerprint, finish the original cleanup before retrying. While cleanup is pending, a retry checks the original albums and the remaining files under both settings of `--group`. If new files changed the grouping, the retry uses stored file identities to reconstruct earlier albums and verifies their full receipts. If hard links or overlapping receipts make that ambiguous, check the destination and retry with the original inputs. A changed album can also leave an unchanged member without a matching batch receipt. If the client stops, check the chat and preview only the files that still need sending. Keep the original paths and order when checking older receipts. A v0.1.x album receipt has no file identities. If cleanup is pending and a later send is unconfirmed, the retry can stop before the earliest possible member of that album. It keeps shared thumbnails that these pending files still reference. If deleting a member shared by two confirmed albums would hide the receipt for other files, the command stops before transferring or removing anything. Retry without `--rm` and verify the destination before cleaning up manually. These skips count toward `skipped_idempotent`. For one account, namespace, chat and topic, a grouped upload waits for other uploads and runs alone. Ungrouped uploads can run together. Older clients do not share this lock. A new or changed thumbnail makes the upload eligible again. A missing thumbnail alone does not trigger a resend because another confirmed `--rm` batch may have removed a shared thumbnail. You can still send the files to another destination. Finish the cleanup with a plan-aware version before switching to an older client, which may block the same files for all destinations.

Recovery previews and receipts distinguish earlier deletions from this run's `removed_files`. A file verified in private storage and deleted before the journal was cleared appears under `previously_removed_files`. If the source disappeared or changed without a verified staged copy, the receipt includes `unconfirmed_removals` and sets `partial` to `true` even when cleanup exits successfully. Both lists use the original upload paths.

After an interrupted v0.2.4 `up --rm`, retry the original files, directory or multiple `-p` inputs. Keep `--group` for an album. An ordinary retry skips documents with matching delivery receipts and can remove a verified staging link without touching other hard links. Fresh files still upload with `--rm`. The retry skips restored directories and their contents. If a new upload would use a just-restored `.thumb`, the command stops before sending that file. The partial receipt uses the canonical path for a restored thumbnail outside the requested inputs. Review the thumbnail and any staging cleanup error before retrying. Matching missing documents requires the original destination, topic and caption and excludes photos, thumbnails, filters and `--restart`.

Older journals lack the parent directory identity. A moved directory can leave a copy at the same path. For a missing source, the ordinary retry keeps any uncertain journal and reports `partial: true` with `blocked_restorations` or `unconfirmed_removals`. Check delivery and put the original directory back before approving recovery. Stop other uploads and keep both copies if uncertain.

Use the same inputs with `--rm --dry-run --plan --json`. Save the preview outside the input directories. A recovery plan sends no files. If the same command also has pending checked removals, the preview lists them in `would_remove_files` alongside independent legacy recoveries. Review both sets of paths. A staging entry rejected as unsafe, such as an empty rename reservation, stays blocked while other approved operations finish. If all selected legacy entries are unsafe and no checked work remains, the preview returns the original error. An I/O error reading staged data stops the preview. Resolve the read error before retrying. Naming `clip.bin` also selects pending cleanup for `clip.thumb` and `clip.bin.thumb`. A filtered directory can match `clip.bin.thumb` by the `bin` extension even after the media file disappears. A short name like `clip.thumb` can use the extension of a matching document or its remaining journal. If neither remains, name the document explicitly. Naming a thumbnail in addition to its directory does not disable a directory match. An ordinary retry can report a blocked thumbnail even when the missing document still causes an error. A thumbnail never counts as a separate delivery. Check every `restorations` mapping and `unconfirmed_removals` entry before replacing the preview flags with `--expect-plan FILE --json`. Recovery rechecks the directories and staged files, restores only to vacant names and acknowledges the reviewed records. Preview fresh uploads separately.

If a replacement reached private storage just before an interruption, review `restorations` in the new plan. It maps each staged entry to its original path. Execution requires a vacant name in the original directory and rechecks regular file contents. If the original directory is missing, replaced or redirected before restoration, the command keeps the journal and skips the move. A rename already in progress can finish in the moved original directory. An adjacent v0.2.4 staging name stays bound to that directory, even if a new file appears at the old path. If verification fails afterward, check that directory and the staging path before retrying.

A preview with other work lists blocked paths under `blocked_restorations`. For an explicit file, this includes a missing or redirected parent or a file in place of the parent. The report keeps your input spelling, including `..`. The preview creates no directories. Independent cleanup can finish. Restore the original directory and preview again before retrying the blocked file.

Linux and macOS first try an atomic no-replace rename. Directories require this operation. For other entries Unix can also create a hard link without following symlinks. If the filesystem cannot safely return the entry, inspect both paths and restore it manually. A partial receipt lists replacements returned during cleanup under `restorations`, even on `plan_changed`. The next preview and receipt list files restored before journal cleanup under `previously_restored_files`. When both names remain, cleanup verifies that they refer to the same restored file before removing the private link.

If another file occupies a pending restoration's destination, the plan and the failed retry list both paths under `blocked_restorations`. This also applies to v0.2.4 records before the first approval when a staged entry remains. Executing a plan with a blocked path keeps both entries and the journal, finishes independent cleanup, reports `partial: true` and exits with code 5. Check the paths, move the occupying entry to safety and preview again. A conflict that appears or clears invalidates the old plan. If a name becomes occupied during execution, the command preserves both paths. Check the receipt for completed work before retrying.

If restoration succeeded but removing the staging link failed, `restorations` lists the restored file. For a v0.2.4 recovery, an ordinary retry or a new recovery plan can verify both names and retire the staging link without sending the replacement. A new plan lists the file in `previously_restored_files`.

#### Handling errors and partial results

With `--json-errors`, an invalid, unsupported or failed preview returns `invalid_plan` (exit 2). A mismatch returns `plan_changed` (exit 1, `retryable: false`) with `changes` keyed by field and zero-based index. Each array reports up to 32 differences and an `omitted` count for the rest. Check `phase` before retrying.

- `preflight` means no transfers, sends or removals started. Review a fresh preview.
- `execution` means a runtime check stopped the operation. Check for partial delivery before retrying. Completed actions are not rolled back.

For a partial checked download, `partial` is `true`. Inspect `completed` and `outcomes` for published files and individual failures. For both ordinary and checked downloads, `sync_pending: true` on a JSON or JSONL file item means the file is visible but sync is unfinished. The field is absent after a successful sync. If a signal interrupts sync after a rename, both modes report the saved path and task ID. Checked receipts also include a warning. The task keeps its retry ID until completion. Checked download outcomes include `task_id` and `warning` if syncing or recording completion fails.

After approval, checked downloads create missing output directories, including those in the `-d` path. On Unix, each new entry is synced in its parent, up to and including the first existing ancestor. A later checked run using that directory retries an interrupted sync. Previewing creates no directories.

On Windows, the client flushes file data before renaming. It skips directory sync. A successful receipt on Windows cannot guarantee that a new directory entry survives a power loss.

On Unix, only checked downloads test directory sync before fetching file data. If this fails, repair the destination and reuse the plan if its inputs still match. Ordinary downloads sync the file before renaming it and try directory sync afterward. Temporary clones sync the file before upload and skip both directory operations.

A disk I/O error or full disk during directory sync after rename fails the task in both modes. The command exits with code 5 and returns a partial receipt with the saved path. If recording the task state also fails, the error reports both failures. On systems that publish by hard link, a cleanup error can leave the staging name linked to the saved file. Editing either name changes the same file. During recovery, the client tries to unlink the staging name after verification. A replacement, a name still used by another task or an unlink failure can leave it in place.

Free space or repair the filesystem first. Startup recovery retries sync and verifies the file. If the directory still reports a storage error, the task stays unfinished. Checked downloads always require directory sync on Unix.

For an ordinary download that is still pending, press `r` in the TUI queue or retry the same media and destination with `--overwrite`. Keep the original `--rewrite-ext` setting. If directory sync still reports an I/O error or a full disk, an explicit retry can finish only after verifying every byte against recorded chunk checksums and syncing the file itself. The CLI warns and sets `file_only_sync: true` on the completed item. The name may be lost on power failure. If you require directory durability, repair the storage and verify the file again. Use `--restart` only to discard progress. Once the task completes, `--overwrite` starts a new transfer.

On Unix, if directory sync is denied or unsupported after rename, an ordinary download immediately retries sync and verifies the saved file through the original open handle. Only a later retry needs to reopen the file for reading. It reports success only after recording completion. If only the file could be synced, the CLI warns on stderr and sets `file_only_sync: true`. A power loss can still remove the directory entry. If verification or recording fails, the command returns a partial receipt and a nonzero status. Checked downloads still require directory sync. On Linux, restore read access to the parent directory if needed. Recovery syncs only the affected file and directory.

If cancellation finishes before the timeout, a batch with published files returns its receipt. A blocked pipe can leave it incomplete. Transfer, shutdown and output errors such as a full disk take precedence over the signal exit code. If shutdown fails after a checked transfer, the receipt flags the known outcomes as partial. Items that never started have no outcome. If an ordinary or checked upload fails after a confirmed batch or removal, its JSON or JSONL summary includes `partial: true`, the recorded deliveries and the files already removed. The command still exits with the original error. A lost delivery confirmation or an interrupted process can leave no receipt. Check the destination before resending, especially with `--restart`.

If a checked forward fails after a confirmed send, the JSON or JSONL receipt sets `partial: true` and lists confirmed `sent_message_ids`. The original error still determines the exit code. For a partly delivered clone unit, pair `source_message_ids` with `sent_message_ids` in the same outcome by position. Only confirmed sends appear in `staged`. Forwarding does not deduplicate retries. Check the destination for unconfirmed messages and preview only the remaining sources. Use `--single` to avoid expanding one message back into the whole album.

Use `tdln schema dl --json` (also `up` or `fwd`) for `cli.plan_version`, `cli.receipt_version` and `cli.transfer_schema` ([JSON Schema](transfer.schema.json)). Checked summaries carry the same `plan_id` as the approved preview. Join each `outcomes[].plan_index` to `dry_run_items` and task IDs to progress events. Forward indices identify units, which can contain an album. Staged clones report both download and upload task IDs. Calls without `--expect-plan` retain the ordinary receipt format.

## JSON output

`--json` prints a single pretty-printed JSON payload; `--jsonl` prints one compact JSON object per line (`completion` and `tui` are interactive/script-text only).

| Command | Output fields |
|---|---|
| `login` | `namespace`, `user_id`, `username`, `home_dc`, `method` |
| `account ls` | Array (`--json`) or per-row objects (`--jsonl`): `namespace`, `app_kind`, `api_id`, `home_dc`, `user_id`, `username`, `first_name`, `last_name`, `is_bot`, `updated_at_ms` |
| `logout` | `namespace`, `remote_logged_out`, `local_purged` |
| `dl` | `completed` (`task_id`, `destination`, `total_bytes`, `resumed_bytes`), `skipped_existing`, `skipped_filtered`, `skipped_deleted`, `deleted_ids`, `failed` (`source`, `error`); `--jsonl` emits each completed item followed by the summary object |
| `dl --serve` | Single startup line: `url`, `token`, `allowlist_count` |
| `up` | `uploaded` (`source_path`, `thumb_path`, `target_peer_id`, `target_peer_kind`, `sent_message_ids`), `skipped_idempotent`, `removed_files` |
| `fwd` | `forwarded_count`, `cloned_count`, `dry_run_count`, `skipped_deleted`, `deleted_ids`, `sent_message_ids`, optional `dry_run_items` |
| `chat ls` | Array of `id`, `target`, `type`, `visible_name`, optional `username` and `topics`. If a forum's topics are inaccessible, the dialog stays in the list with `topics_error` and the CLI prints a warning to stderr. |
| `chat export` | `chat_id`, `output_path`, `exported_count` |
| `chat users` | `chat_id`, `output_path`, `users_count`, `admins_count`, `kicked_count`, `banned_count`, `bots_count`, `skipped_buckets` |
| `backup` / `recover` | `output_path`, `encrypted`, `namespaces_exported`, `bytes_written` / `namespaces_imported`, `sessions_imported`, `peers_imported` |
| `update` | A check, up-to-date result, managed install or declined update returns `current_version`, `latest_version`, `asset_name`, `asset_url`, `checksum_url`, `signature_url`, `update_available` and `forced`. An installation receipt contains `check`, `updated`, `binary_path`, `sha256_hex` and `signature_verified`. If a standalone installation is already current, `--yes` returns both sets of fields with `updated: false`. `--notify` returns `notify`. |
| `doctor` | `version`, `healthy`, `config`, `storage`, `secrets`, `pool`, `ntp`, `connectivity`, `network_probe` |
| `extension list` | `deprecated`, `execution_blocked`, `extensions_dir`, `legacy_entries`, `guidance` |
| `version` | `name` (`"tdln"`), `version`, `os`, `arch`, `repository` |

## Exit codes

| Code | Category | Typical causes |
|---:|---|---|
| `0` | Success | Clean completion, `--help`, `version`, or closed downstream stdout pipe (`EPIPE`). |
| `1` | General failure | Partial failure in batch `dl`; unhealthy `doctor --strict`; blocked `extension install` / `extension upgrade`. |
| `2` | Usage / config | Invalid flags or `TDLN_*` values, invalid template/HTML syntax, prompt EOF, `tdln tui` on non-TTY, unknown subcommand, input rejected by the server (unclassified HTTP 400 RPC errors). |
| `3` | Authentication | Unauthenticated namespace, missing secret-store entry, invalid login code or 2FA password, `AUTH_KEY_DUPLICATED`. |
| `4` | Network | Connection/RPC timeout, proxy or TLS error, SNTP failure, `--serve` bind failure. |
| `5` | Storage / permission | SQLite or filesystem I/O error, disk full, `SafePath` rejection, `PermissionDenied`, restricted chat forwards. |
| `6` | Integrity | SHA-256/CRC mismatch, missing message or peer (`NotFound`), invalid transfer state. |
| `129` | `SIGHUP` | Terminated via `SIGHUP`. |
| `130` | `SIGINT` | Interrupted via `Ctrl+C` (flushes state within bounded shutdown budget). |
| `143` | `SIGTERM` | Terminated via `SIGTERM`. |

## Inline progress

![tdln version, tdln chat ls, and tdln dl with inline progress](assets/demo/cli.gif)

Transfer commands (`dl`, `up`, `fwd`) render an ANSI progress block of at most 8 lines on `stderr` (~100 ms refresh, UAX #29 CJK/emoji display-width truncation, automatic plain-line fallback on non-TTY or `TERM=dumb`, and guaranteed cursor restoration on exit).

- The first row is the summary: a spinner, finished/total files, an overall `━╸─` bar (gradient fill on truecolor, accent otherwise, with a band of light sweeping along it while transfers run), percent, combined speed, and time left. Each active transfer follows with the TUI's state glyph, its name, a bar from 64 columns, percent, speed, and ETA; columns drop as the terminal narrows.
- Finished, failed, and canceled files and rate-limit notices scroll up above the block as `✓` / `✗` / `⊘` / `◷` lines, so they stay in the terminal history. On a pipe they print as plain `done:`, `failed:`, and `canceled:` lines instead.
- `◷ rate-limit FloodPremiumWait` means Telegram is capping the transfer speed of an account without Premium. tdln pauses that data center, halves its concurrency, and continues when the wait ends, however often it repeats; a higher `--threads` or `--limit` will not make it faster. `FloodWait` is an ordinary flood wait, retried a few times per chunk before the transfer fails.
- When every transfer settles, the block collapses to the summary row with the total size.
