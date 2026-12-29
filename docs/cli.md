# CLI reference

**English** · [简体中文](zh/cli.md)

Every command, option, environment variable, and exit code of `tdln`. To learn how to do something, read the [user guide](guide.md). For JSON output, read [Automation](automation.md). `tdln <command> --help` prints the options of the version you have installed.

- [Commands](#commands)
- [Global options](#global-options)
- [Environment variables](#environment-variables)
- [Exit codes](#exit-codes)
- [Terminal output](#terminal-output)
- Command details: [login](#tdln-login) · [account](#tdln-account) · [logout](#tdln-logout) · [download](#tdln-download) · [upload](#tdln-upload) · [forward](#tdln-forward) · [chat](#tdln-chat) · [backup, recover](#tdln-backup-and-tdln-recover) · [update](#tdln-update) · [doctor](#tdln-doctor) · [completion](#tdln-completion) · [capabilities](#tdln-capabilities) · [tui](#tdln-tui) · [extension](#tdln-extension) · [version](#tdln-version)

## Commands

| Command | Alias | What it does |
|---|---|---|
| [`login`](#tdln-login) | | Sign in to a Telegram account. |
| [`account`](#tdln-account) | | List accounts, or sign out of one. |
| [`logout`](#tdln-logout) | | Sign out and delete local credentials. |
| [`download`](#tdln-download) | `dl` | Download media from links or exported lists, or stream it. |
| [`upload`](#tdln-upload) | `up` | Upload files and folders. |
| [`forward`](#tdln-forward) | `fwd` | Forward or copy messages between chats. |
| [`chat`](#tdln-chat) | | List chats, export messages, or export members. |
| [`backup`](#tdln-backup-and-tdln-recover) | | Save all accounts to a file. |
| [`recover`](#tdln-backup-and-tdln-recover) | | Restore accounts from a backup. |
| [`update`](#tdln-update) | `upgrade` | Install a new version of `tdln`. |
| [`doctor`](#tdln-doctor) | | Check configuration, storage, and connection. |
| [`completion`](#tdln-completion) | | Print a shell completion script. |
| [`capabilities`](#tdln-capabilities) | `schema` | Describe all commands as JSON. |
| [`skill`](#tdln-skill) | | Print the guide for AI agents. |
| [`mcp`](#tdln-mcp) | | Offer `tdln` to AI agents as an MCP server. |
| [`tui`](#tdln-tui) | | Open the fullscreen interface. |
| [`extension`](#tdln-extension) | `extensions`, `ext` | List or remove old Go `tdl` extensions. |
| [`version`](#tdln-version) | | Print version and build details. |
| `help` | | Print help for `tdln` or a command. |

## Global options

Global options work before or after the command name. A flag wins over its environment variable, and the variable wins over the default. [`tdln mcp`](#tdln-mcp) only accepts `--allow-send` and help flags. Use `TDLN_*` environment variables for its settings.

**Account and connection**

| Option | Variable | Default | Description |
|---|---|---|---|
| `-n`, `--ns <NS>` | `TDLN_NS` | `default` | Account namespace: 1–64 letters, digits, `.`, `_`, or `-`, starting with a letter or digit, without `..`. |
| `--proxy <URL>` | `TDLN_PROXY` | automatic | `socks5://`, `socks5h://`, `http://`, or `https://` URL, or `direct`. See [Connect through a proxy](guide.md#connect-through-a-proxy). |
| `--reconnect-timeout <DURATION>` | `TDLN_RECONNECT_TIMEOUT` | `5m` | How long to try to reconnect, such as `30s` or `1h30m`. `0` turns the limit off. |
| `--ntp <HOST>` | `TDLN_NTP` | off | Measure the clock offset with this SNTP server (`host[:port]`). Nothing is adjusted. If the server does not answer, transfer, preview, and chat commands stop. The offset appears with `--debug`. |
| `--storage <SPEC>` | `TDLN_STORAGE` | `sqlite` | Storage type. Only `sqlite` exists. A `path=` in the value is ignored with a warning; use `TDLN_DATA_DIR`. |

**Transfers**

| Option | Variable | Default | Description |
|---|---|---|---|
| `-l`, `--limit <N>` | `TDLN_LIMIT` | `2` | Files downloaded at the same time, 1–64. Uploads go one file at a time. |
| `-t`, `--threads <N>` | `TDLN_THREADS` | `4` | Chunks per file requested at the same time, 1–64. |
| `--pool <N>` | `TDLN_POOL` | `8` | Media connections per data center, 1–64. |
| `--delay <DURATION>` | `TDLN_DELAY` | `0` | Pause between download starts, such as `500ms`. |
| `-s`, `--size <BYTES>` | `TDLN_SIZE` | `524288` | Chunk size: a multiple of 4096 that divides 1048576, at most 524288. |
| `--template <TEMPLATE>` | `TDLN_TEMPLATE` | [see here](filtering-and-templates.md#file-name-templates) | Template for downloaded file names. |

**Output**

| Option | Variable | Default | Description |
|---|---|---|---|
| `--json` | | off | Print the result as formatted JSON. Conflicts with `--jsonl`. |
| `--jsonl` | | off | Print the result as JSON Lines. Conflicts with `--json`. |
| `--json-errors` | | off | On failure, end `stderr` with a [JSON error](automation.md#handle-errors). |
| `--no-color` | `NO_COLOR` | off | Print without color. `TERM=dumb` does the same. |
| `--disable-progress-ps` | `TDLN_DISABLE_PROGRESS_PS` | off | Hide the memory and CPU line below the progress bars. |
| `--debug`, `--verbose` | `TDLN_DEBUG` | off | Print diagnostic logs on `stderr`. |

`-h`, `--help` prints help, and `-V`, `--version` prints the version number.

**SQLite startup.** Commands that open the database check its version first. A normal WAL with no schema version change needs no temporary copy. A pending rollback journal or a WAL that may change the version requires writable temporary space for the journals and a private database header. The temporary file has the same logical length as the database, so a filesystem without sparse files may need that much free space. On Unix, point `TMPDIR` at a writable directory with enough space. On Windows, use `TEMP` or `TMP`.

## Environment variables

These have no global flag of their own. On/off variables accept `1`, `true`, `yes`, `on` and `0`, `false`, `no`, `off`.

| Variable | Description |
|---|---|
| `TDLN_DATA_DIR` | [Data directory](guide.md#where-tdln-keeps-its-data). Default: `~/.tdl-next`, on Windows `%USERPROFILE%\.tdl-next`. |
| `TDLN_DOWNLOAD_DIR` | Download folder of `dl` and `tui`. Default: `downloads` in the current directory. `-d` overrides it. |
| `TDLN_API_ID`, `TDLN_API_HASH` | Your own Telegram API credentials. Set both. |
| `TDLN_NO_SYSTEM_PROXY` | If on, do not search for a proxy. `--proxy` and `TDLN_PROXY` still apply. |
| `TDLN_PROXY_CA`, `TDLN_PROXY_CA_PEM` | Extra certificate authority for `https://` proxies, as a PEM file or as PEM text. |
| `TDLN_DISABLE_KEYRING` | If on, store new accounts in `vault.enc` and not in the system keychain. Accounts already in the keychain cannot be used while this is on. |
| `TDLN_VAULT_PASSPHRASE` | Passphrase that protects `vault.enc`. [Set it before the first sign-in](guide.md#protect-the-encrypted-file). |
| `TDLN_BACKUP_PASSPHRASE` | Passphrase for `backup` and `recover`. `--passphrase` overrides it. |
| `TDLN_READ_ONLY` | If on, nothing is sent to Telegram: `up` and `fwd` run only with `--dry-run`. See [Limits for scripts and AI agents](security.md#limits-for-scripts-and-ai-agents). |
| `TDLN_ALLOWED_CHATS` | The only chats that commands may read from or send to, as targets of `chat ls`, separated by commas. See [Limits for scripts and AI agents](security.md#limits-for-scripts-and-ai-agents). |
| `TDLN_ALLOWED_DIRS` | The only folders that `up` may send files from and that commands may write files into: absolute paths, separated as in `PATH`. See [Limits for scripts and AI agents](security.md#limits-for-scripts-and-ai-agents). |
| `TDLN_NO_UPDATE_CHECK` | If on, never look for new releases. See [Release notices](#release-notices). |
| `TDLN_UPDATE_BASE_URL` | Address of the GitHub API for `update`. If set, `update` does not search for a proxy. |
| `TDLN_INSTALL_CHANNEL` | How `tdln` was installed: `standalone`, `npm`, `pnpm`, `bun`, `yarn`, `cargo`, `homebrew`, `scoop`, `winget`, `docker`, or `source`. It decides which update command you see. Normally detected. |
| `TDLN_BINARY_PATH` | Binary that the npm launcher runs. |
| `GITHUB_TOKEN` | GitHub token for `update`. Sent only to `api.github.com` over HTTPS. |

## Exit codes

| Code | Category | Typical causes |
|---:|---|---|
| `0` | Success | The command finished, or the program reading its output closed the pipe. |
| `1` | General | Some items of a batch failed, `doctor --strict` found a problem, a saved plan no longer matches, or a blocked `extension` command. |
| `2` | Usage | Invalid option, variable, template, or HTML; missing input in a prompt; `tui` without a terminal; a download that already exists; a request that Telegram rejected as invalid. |
| `3` | Sign-in | Not signed in, wrong code or password, missing credentials, or a session that Telegram ended. |
| `4` | Network | Timeout, proxy or TLS error, rate limit, SNTP failure, or a `--serve` port in use. |
| `5` | Storage | Disk full, file or database error, unsafe path, or missing permission, also in a chat. |
| `6` | Integrity | Checksum mismatch, chat not found, or a transfer in the wrong state. |
| `129`, `130`, `143` | Signal | Stopped by `SIGHUP`, `Ctrl+C` (`SIGINT`), or `SIGTERM`. Progress is saved first. |

Deleted messages and filtered files do not count as failures. If no file could be downloaded, the code describes the first error and not `1`.

## Terminal output

Results go to `stdout`. Prompts, progress, and messages go to `stderr`.

`dl`, `up`, and `fwd` draw up to eight lines of live progress: a summary, and one line per active file with its bar, speed, and time left. Finished files move up into the terminal history.

| Symbol | Without a terminal | Meaning |
|---|---|---|
| `✓` | `done:` | Finished. |
| `✓` | `uploaded:` | The file is on the server. Its message may not be sent yet. |
| `✗` | `failed:` | Failed. |
| `⊘` | `canceled:` | Canceled. |
| `◷ rate-limit` | | Telegram asked for a pause. See [Downloads are slow or keep pausing](troubleshooting.md#downloads-are-slow-or-keep-pausing). |

Colors follow your terminal theme. If `COLORTERM` is `truecolor` or `24bit`, the bars use a color gradient. Without a terminal, output is plain text.

## tdln login

```text
tdln login [-T desktop|code|qr] [OPTIONS]
```

| Option | Description |
|---|---|
| `-T`, `--type <TYPE>` | `desktop` (default), `code`, or `qr`. |
| `-d`, `--desktop <PATH>` | Telegram Desktop folder, its `tdata` folder, or its executable. |
| `-p`, `--passcode <PASSCODE>` | Local passcode of Telegram Desktop. |
| `--account-index <INDEX>` | Desktop account to import, counted from 0. |
| `--user-id <USER_ID>` | Desktop account to import, by user ID. |
| `--logout-desktop` | Delete the local files of the imported Desktop session without asking. |

All options except `-T` need `-T desktop`. The old `--code` flag is deprecated; use `-T code`.

The command stops if the namespace is already signed in. `--logout-desktop` checks the Desktop session again before it deletes files, and stops if the slot now holds another account.

If Telegram rejects a saved session, you can sign in under a new namespace. To reuse the old name, back up the data you need first. `tdln logout <NAMESPACE>` deletes local account data and tasks. Check the logout result to see whether Telegram also ended the remote session.

## tdln account

```text
tdln account ls [-o table|json|jsonl]
tdln account logout [NAMESPACE]
```

`account ls` (or `list`) shows the namespaces that are signed in. `-o`, `--output` defaults to `table`; `--json` and `--jsonl` override it. If a credential store cannot be read, the command lists the accounts it can read and prints a warning.

A backup can contain a namespace without its sign-in. Such a namespace is not listed here, and the TUI marks it `profile`. Sign in under a new name to keep the profile. To reuse its name, back up any data you need before clearing the profile and its tasks with `tdln logout <NAMESPACE>`.

## tdln logout

```text
tdln logout [NAMESPACE]
```

Ends the session on Telegram and deletes its local data. Without `NAMESPACE`, it uses `-n` or `TDLN_NS`. If Telegram cannot be reached, only the local data is deleted, and a warning says so.

Finish or pause transfers in that namespace first, and stop `dl --serve`.

## tdln download

```text
tdln dl (-u <URL> | -f <FILE>)... [OPTIONS]
tdln dl -c <CHAT> [--topic <ID>] [--incremental] [OPTIONS]
```

Options that take a list accept commas or repetition. `--topic`, `--incremental`, and `--watch` require a chat source. Combining any of them with `--url` or `--file` returns exit code `2` before sign-in.

| Option | Description |
|---|---|
| `-u`, `--url <URL>` | Message links. |
| `-f`, `--file <FILE>` | Message lists from `tdln chat export`, or JSON chat exports from Telegram Desktop. |
| `-c`, `--chat <CHAT>` | All media of a [chat](guide.md#name-a-chat). Conflicts with `--url`, `--file`, and `--serve`. |
| `--topic <ID>` | With `--chat`, only one forum topic, or the comments on the channel post with this ID. |
| `--incremental` | With `--chat`, [only new messages](guide.md#keep-a-local-copy-up-to-date) since the last run, and the ones that run did not finish. Turns on `--skip-same`. |
| `--watch <SECONDS>` | With `--incremental`, keep running and look for new messages this often. Conflicts with `--dry-run`, `--expect-plan`, and `--restart`. |
| `-d`, `--dir <DIR>` | Target folder. Default: `downloads` in the current directory, or `TDLN_DOWNLOAD_DIR`. |

**Choose files**

| Option | Description |
|---|---|
| `-i`, `--include <EXT>` | Only these extensions. Conflicts with `--exclude`. |
| `-e`, `--exclude <EXT>` | Not these extensions. Conflicts with `--include`. |
| `--mime <MIME>` | Only these MIME types or prefixes, such as `video/`. |
| `--min-size <BYTES>` | Only files of at least this size. |
| `--max-size <BYTES>` | Only files of at most this size. |
| `--video-quality <QUALITY>` | Prefer [this video quality](guide.md#choose-a-video-quality), such as `720p`. |
| `--group` | Include the whole album of each message. |
| `--desc` | Start with the highest message IDs. |

With a size limit, files of unknown size are left out.

**Existing files**

| Option | Description |
|---|---|
| `--skip-same` | Skip files with the same name and size. Files of unknown size are never skipped. |
| `--overwrite` | Replace existing files. |
| `--continue` | Continue unfinished downloads. This is the default. Conflicts with `--restart`. |
| `--restart` | Discard saved progress and start from zero. It does not replace a finished file; add `--overwrite` for that. With `--incremental`, it starts again from the first message. |
| `--rewrite-ext` | Choose the extension by the detected file type. Repeat this option when you retry. |

With `--rewrite-ext`, `--skip-same` also looks for the names that the option can produce. For example, `file.bin` can match `file.txt`. A file that the run has skipped is also safe from `--overwrite` by another item of the same run.

**Previews, progress, and streaming**

| Option | Description |
|---|---|
| `--dry-run` | Show what would be downloaded. Conflicts with `--takeout` and `--serve`. |
| `--expect-plan <FILE>` | Run only if a new preview matches this [saved plan](automation.md#run-only-a-reviewed-plan). Conflicts with `--dry-run`, `--takeout`, and `--serve`. |
| `--progress-jsonl` | Print [progress events](automation.md#follow-progress-live) on `stderr`. Conflicts with `--dry-run` and `--serve`. |
| `--takeout` | Use a Telegram Takeout session. |
| `--serve` | [Stream the files](guide.md#stream-to-a-media-player) at `127.0.0.1` and do not save them. Works only with `-u`, `-f`, `--port`, and `--takeout`. |
| `--port <PORT>` | Port for `--serve`. Default: `8080`. |

Finished chunks are checked against their recorded checksums before they are reused, and damaged ones are downloaded again. If the file changes on Telegram, the download starts over with the new file. If `tdln` cannot read the unfinished file, it stops and keeps the progress. [Architecture](architecture.md#download-and-resume) describes the process.

## tdln upload

```text
tdln up -p <PATH>... [OPTIONS]
```

| Option | Description |
|---|---|
| `-p`, `--path <PATH>` | Files or folders. Folders are searched recursively, without the hidden working files of `tdln`. |
| `-c`, `--chat <CHAT>` | [Destination chat](guide.md#name-a-chat). Default: Saved Messages. |
| `--topic <ID>` | Forum topic. Needs `--chat`. `1` is the General topic. |
| `-i`, `--include <EXT>` | Only these extensions. Conflicts with `--exclude`. |
| `-e`, `--exclude <EXT>` | Not these extensions. Conflicts with `--include`. |
| `--photo` | Send images as compressed photos, not as documents. Does not apply to WebP. The limit is 10 MiB per image. |
| `--group` | Send albums of up to 10 items. |
| `--caption <TEXT>` | Caption in [Telegram HTML](filtering-and-templates.md#captions-and-telegram-html). |
| `--rm` | [Delete local files](guide.md#delete-local-files-after-the-upload) after confirmed delivery. |
| `--restart` | Forget earlier uploads and progress, and send everything again. |
| `--dry-run` | Show what would be sent and deleted. |
| `--plan` | With `--dry-run`: print a plan for `--expect-plan` that includes a digest of every file. |
| `--expect-plan <FILE>` | Run only if a new preview matches this [saved plan](automation.md#run-only-a-reviewed-plan). Conflicts with `--dry-run`. |
| `--progress-jsonl` | Print [progress events](automation.md#follow-progress-live) on `stderr`. Conflicts with `--dry-run`. |

- Files in the [data directory](guide.md#where-tdln-keeps-its-data) of `tdln` are never uploaded. If the paths and filters select one, the command sends nothing and fails. The exit code is `5`, unless another check of the files fails first.
- An unfinished upload continues if the files and `--size` have not changed.
- Audio is sent with its duration. If the duration cannot be determined, the file is sent as a document.
- An MP4 video can be streamed only if its index (`moov`) comes before the media data.
- If a `.thumb` file is shared by several albums, `--rm` deletes it only if this run confirmed that it sent the same content.

## tdln forward

```text
tdln fwd --from <SOURCE>... [OPTIONS]
```

| Option | Description |
|---|---|
| `--from <SOURCE>` | Message links or message lists. If the name of a file looks like a link, put `./` in front. |
| `--to <PEER>` | [Destination chat](guide.md#name-a-chat). Default: Saved Messages. |
| `--topic <ID>` | Forum topic, or the thread to reply in. |
| `--mode <MODE>` | `direct` (default) or `clone`. See [Forward messages](guide.md#forward-messages). |
| `--edit <TEXT>` | Replace the text with [Telegram HTML](filtering-and-templates.md#captions-and-telegram-html), and use `clone`. A blank value changes nothing. |
| `--single` | Send only the given messages, one by one, without the rest of their albums. |
| `--desc` | Start with the highest message IDs. Albums stay together unless you use `--single`. |
| `--silent` | Send without a notification sound. |
| `--drop-author` | Leave out the original author. |
| `--drop-captions` | Leave out captions. With `direct`, this also needs `--drop-author`. |
| `--dry-run` | Show what would be forwarded. |
| `--expect-plan <FILE>` | Run only if a new preview matches this [saved plan](automation.md#run-only-a-reviewed-plan). Conflicts with `--dry-run`. |
| `--progress-jsonl` | Print [progress events](automation.md#follow-progress-live) on `stderr`. Conflicts with `--dry-run`. |

A message that several sources select is sent once.

## tdln chat

```text
tdln chat ls [--name <TEXT>] [--max <N>] [-o table|json|jsonl]
tdln chat export [-c <CHAT>] [OPTIONS]
tdln chat users -c <CHAT> [-o <FILE>] [--raw]
```

`chat ls` lists chats and forum topics. `--name <TEXT>` lists only the chats whose name or username contains the text, ignoring case. `--max <N>` lists the first N of them. The command requests topics only for forums in the result. If Telegram denies access to a forum's topics, the chat is still listed and a warning is printed.

Options of `chat export`:

| Option | Description |
|---|---|
| `-c`, `--chat <CHAT>` | [Chat](guide.md#name-a-chat) to export. Default: Saved Messages. |
| `-T`, `--type <TYPE>` | Range type: `time` (default), `id`, or `last`. |
| `-i`, `--input <INT>` | `start,end` for `time` (Unix seconds) and `id`, inclusive and in either order. An ID export stops at the lower ID even when the message at that boundary is a service message. For `last`, give a count. Without this option, `time` and `id` export everything. |
| `--topic <ID>` | Only this forum topic or thread. Alias: `--reply`. |
| `-o`, `--output <FILE>` | Default: `tdln-export.json`. `-` prints the export on `stdout` and nothing else. |
| `--all` | Include messages without media. |
| `--with-content` | Add the date and text of each message. |
| `--raw` | Add more message details, such as counters and flags. It is not the complete Telegram object. |
| `--takeout` | Use a Telegram Takeout session. |

The file contains the chat `id` and `type` (`user`, `chat`, or `channel`) and, for each message, `id`, `type`, and `file`.

`chat users` [exports the member list](guide.md#export-a-member-list) to `tdln-users.json`, unless `-o` names another file. `-o -` prints the list on `stdout`. If Telegram withholds a list, the result names it in `skipped_buckets`. With `-o -`, a warning on `stderr` names it. `--raw` adds more details.

Both exports replace an existing file only when the new one is complete.

## tdln backup and tdln recover

```text
tdln backup [-d <FILE|DIR>] [--encrypt | --passphrase <PASSPHRASE>]
tdln recover -f <FILE> [--passphrase <PASSPHRASE>] [--replace-corrupt]
```

| Option | Description |
|---|---|
| `backup -d`, `--dst <FILE\|DIR>` | Target file or folder. By default, the name is the date and time, such as `2026-01-31-08_30_00.backup.tdln`, and never replaces a file. A name that you choose can replace one. |
| `backup --encrypt` | Ask for a passphrase and encrypt the backup. |
| `recover -f`, `--file <FILE>` | Backup to restore. If it is encrypted, `recover` asks for the passphrase. |
| `--passphrase <PASSPHRASE>` | Passphrase as an argument. Other programs can see it, so prefer `--encrypt` or `TDLN_BACKUP_PASSPHRASE`. |
| `recover --replace-corrupt` | Validate the backup, take the transfer lock and move files with confirmed structural damage into `<data_dir>/corrupt-<timestamp>/` before import. This can include `tdln.sqlite` with its sidecars, `vault.enc` and an invalid `vault.key`. |

A backup contains every namespace, compressed. By default, the names of encrypted files end in `.backup.tdln.enc`. If any account's credentials cannot be read, the backup stops.

A wrong backup passphrase stops recovery before local stores are opened. If the local vault cannot be authenticated, check `TDLN_VAULT_PASSPHRASE` and the original key. Even with `--replace-corrupt`, authentication failure alone will leave the vault in place.

Healthy stores stay in place, but the import can replace credentials. Restoring a different account into an existing namespace clears its transfer history. Files already quarantined remain there if import fails or you interrupt recovery. Keep the backup and the reported paths. Check `tdln account ls` before retrying. See [Back up accounts](guide.md#back-up-accounts-or-move-to-another-machine).

## tdln update

```text
tdln update [--dry-run] [-y] [-v <TAG>] [-f]
tdln update --notify on|off
```

| Option | Description |
|---|---|
| `--dry-run` | Look for a new release, but do not install it. |
| `-y`, `--yes` | Install without asking. |
| `-v`, `--version <TAG>` | Install this release, such as `v0.2.4`. The `v` is optional. The oldest supported release is `v0.1.1`. |
| `-f`, `--force` | Install even if the version is the same, or if a package manager installed `tdln`. |
| `--notify <on\|off>` | Turn [release notices](#release-notices) on or off. |

The update is checked against the release checksums and then replaces the running binary. If the swap fails, `tdln` tries to restore the old one. If a package manager installed `tdln`, the command prints that manager's update command and changes nothing. See [Updating](installation.md#updating).

### Release notices

After some commands, `tdln` mentions a new stable release. It asks GitHub at most once a day, in a separate process, so commands do not wait. If you installed `tdln` from a release archive or with the script, it offers to update right away: `y` installs, `n` hides this release for good, and any other answer asks again the next day. Otherwise it prints the command of your package manager. Container images never show a notice.

There is no notice:

- without a terminal, or with JSON output;
- after `update`, `version`, `completion`, `capabilities`, `extension`, `dl --serve`, and every `--dry-run`; the `tui` has [its own banner](tui.md#new-releases);
- if `CI` is set, except to `0`, `false`, `no`, or `off`.

To turn the check off, run `tdln update --notify off` or set `TDLN_NO_UPDATE_CHECK=1`. A notice never changes the result or the exit code of a command, and the check sends no account data.

## tdln doctor

```text
tdln doctor [--strict] [--ntp-probe <HOST>]
```

Checks the configuration, database, credential store, and network, and prints no secrets. With a proxy, it checks only that the proxy answers. It does not check that you are signed in.

If the database or the selected vault requires a newer version, `doctor` reports the version and skips the network checks. Upgrade `tdln` or restore a backup from before the upgrade into an empty data directory. The preflight leaves the original files in place. The [SQLite startup](#global-options) space requirements apply here too. If the vault uses an unknown format, checking which account uses it can also require a full private database copy.

| Option | Description |
|---|---|
| `--strict` | Exit with `1` if there is a problem. Without it, the exit code is `0`. |
| `--ntp-probe <HOST>` | Also measure the clock offset with this server. |

## tdln completion

```text
tdln completion bash|zsh|fish|powershell|elvish
```

Prints a completion script. See [Shell completions](installation.md#shell-completions).

## tdln capabilities

```text
tdln capabilities [COMMAND]... --json
```

Describes the installed commands as JSON, without connecting. See [Discover commands](automation.md#discover-commands).

## tdln skill

```text
tdln skill
```

Prints the guide that the [agent skill](installation.md#ai-agent-skill) sends an AI agent to. The guide is part of the program, so it describes the installed version.

## tdln mcp

```text
tdln mcp [--allow-send]
```

Runs a [Model Context Protocol](https://modelcontextprotocol.io) server on standard input and output, for AI agents that cannot run commands in a shell. Each tool runs one `tdln` command and returns its JSON result.

| Tool | Command | What it does |
|---|---|---|
| `list_chats` | `chat ls` | Lists chats with their targets, 100 by default. |
| `export_messages` | `chat export` | Returns the newest messages of a chat, 20 by default, or only those with a file. |
| `download` | `download` | Downloads files to a local folder, or previews that. |
| `upload` | `upload` | Sends local files, or previews that. Like every `upload`, it also finishes an interrupted `upload --rm`. Only with `--allow-send`. |
| `forward` | `forward` | Forwards messages, or previews that. Only with `--allow-send`. |

Without `--allow-send`, the server has no tool that sends to Telegram. The [limits for scripts and AI agents](security.md#limits-for-scripts-and-ai-agents) apply to every tool.

`download` takes a chat or links to messages, and `forward` takes links to messages. Neither takes an exported file. No value in a list may contain a comma, for example a path for `upload`, and the chat to read from must not be blank. The server refuses such a value as an invalid parameter and does not run a command. If a command fails, the tool returns its [JSON error](automation.md#handle-errors) as `error`, and the JSON that it had printed, or `null`, as `output`. If the command crashed, `error` is a text with its exit status.

If the assistant cancels a call, the command stops as it does after `Ctrl-C`. A cancelled `upload` or `forward` can already have sent some of the files or messages, so the assistant has to look at the chat with `export_messages` before it repeats the call. If a later `upload` reports an incomplete delivery confirmation, it can send a missing file again with `restart` and the same `chat`, `topic` and `caption`.

The server takes no other option. Set `TDLN_NS`, `TDLN_PROXY` and the other [environment variables](#environment-variables) where you start it, and sign in with `tdln login` in a terminal first. [MCP server](installation.md#mcp-server) shows how to add it to an assistant.

## tdln tui

```text
tdln tui [OPTIONS]
```

| Option | Description |
|---|---|
| `--view <VIEW>` | First view: `transfers` (default), `queue`, `history`, `chats`, `network`, or `accounts`. |
| `-d`, `--dir <DIR>` | Download folder. Default: `downloads` in the current directory, or `TDLN_DOWNLOAD_DIR`. |
| `--no-mouse` | Leave the mouse to the terminal, so that you can select text. |
| `--no-animation` | No startup banner and no motion. |
| `--color <MODE>` | `auto` (default), `color`, or `mono`. `auto` uses `mono` if `NO_COLOR` is set. |

See [Fullscreen TUI](tui.md).

## tdln extension

```text
tdln extension list
tdln extension remove <NAME>... [--dry-run]
```

Go `tdl` extensions do not run in `tdln`, because they are unsigned programs that would receive your session. These commands list and delete what is left in `~/.tdl-next/extensions`. `install` and `upgrade` return exit code `1` even with `--dry-run`. A successful preview of `remove` returns `0` and leaves the files in place. See [Migrating from Go `tdl`](migration.md).

## tdln version

```text
tdln version [--no-animation]
```

Prints the version, system, and repository. On a color terminal, a banner comes first, and `--no-animation` shows it without motion.
