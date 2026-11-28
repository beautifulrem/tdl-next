# Quickstart

This guide walks through the common tasks: logging in, downloading, exporting chats, uploading, forwarding and streaming. It assumes `tdl` is already installed; see [Installation](installation.md) if not.

- [Log in](#log-in)
- [Download media](#download-media)
- [Export a chat, then download from the export](#export-a-chat-then-download-from-the-export)
- [Upload files](#upload-files)
- [Forward messages](#forward-messages)
- [Stream media to a player](#stream-media-to-a-player)
- [Use tdl in scripts](#use-tdl-in-scripts)

## Log in

`tdl login` supports three methods, chosen with `-T`/`--type`:

```sh
# Import an account from Telegram Desktop on this machine (the default)
tdl login -T desktop

# Scan a QR code with the Telegram app (Settings > Devices > Link Desktop Device)
tdl login -T qr

# Phone number and login code, plus your 2FA password if you have one
tdl login -T code
```

Desktop import reads Telegram Desktop's `tdata` directory and asks which account to import; pass `--account-index` or `--user-id` to choose without a prompt. It also asks whether to log the Desktop client out afterwards. Answer `n` to keep it logged in, or pass `--logout-desktop` to log it out without asking.

```sh
tdl login -T desktop --account-index 0
```

### Multiple accounts

Each account lives in its own namespace. The default namespace is `default`; select another with `-n`/`--ns` or `TDL_NS`:

```sh
# Log a second account into the "work" namespace
tdl -n work login -T qr

# List logged-in namespaces
tdl account ls

# Check configuration, storage, secrets and connectivity
tdl doctor
```

### Using a proxy

Pass `--proxy` or set `TDL_PROXY`. Supported schemes are `socks5://`, `socks5h://`, `http://` and `https://`.

```sh
export TDL_PROXY="socks5://127.0.0.1:1080"
tdl doctor
```

## Download media

`tdl dl` (short for `tdl download`) takes message links with `-u` or exported JSON files with `-f`. Files go to `./downloads` unless you pass `-d`.

```sh
# One message
tdl dl -u https://t.me/telegram/458 -d ./downloads

# The whole album the message belongs to
tdl dl -u https://t.me/telegram/458 -d ./downloads --group

# A private channel, or a comment on a channel post
tdl dl -u "https://t.me/c/1234567890/42"
tdl dl -u "https://t.me/channel/100?comment=255"
```

Both `-u` and `-f` accept several values, comma-separated or by repeating the flag.

### Resume or restart

Downloads are written to `<filename>.part` and renamed when complete. Progress is saved as the download runs, so an interrupted download can pick up where it stopped:

```sh
# Resume unfinished downloads and skip files that already exist with the same size
tdl dl -f export.json -d ./downloads --continue --skip-same

# Start over from the beginning and replace existing files
tdl dl -u https://t.me/telegram/459 -d ./downloads --restart --overwrite
```

### Concurrency

Three global options control parallelism:

```sh
# 8 workers per file, 4 files at a time, up to 8 media connections per data center
tdl -t 8 -l 4 --pool 8 dl -f large-export.json -d ./archive

# Run a large export inside a Telegram Takeout session
tdl dl -f large-export.json -d ./archive --takeout
```

See [Global options](cli.md#global-options) for limits and defaults.

## Export a chat, then download from the export

```sh
# 1. Find chat IDs, usernames and forum topic IDs
tdl chat ls -o table
# Or filter channel dialogs with jq:
tdl chat ls --json | jq '.[] | select(.type == "channel")'

# 2. Export the last 500 media messages, including their text
tdl chat export -c @telegram -T last -i 500 --with-content -o telegram-500.json

# Export by Unix time range, or by message ID range
tdl chat export -c @telegram -T time -i 1700000000,1735689600 -o 2024.json
tdl chat export -c @telegram -T id -i 100,460 -o range.json

# 3. Download from the export, keeping only videos, with dated filenames
tdl dl -f telegram-500.json -d ./media \
  --include mp4,mkv \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ filenamify .FileName }}'
```

`chat export` only includes messages with media unless you pass `--all`. See [Filtering and templates](filtering-and-templates.md) for filter flags and `--template` syntax.

## Upload files

`tdl up` (short for `tdl upload`) sends files or whole directories. Without `-c`, it uploads to Saved Messages.

```sh
# Upload a directory to Saved Messages ("me" and "self" also mean Saved Messages)
tdl up -p ./videos -c me

# Send images as compressed photos, grouped into albums of up to 10
tdl up -p ./trip-photos -c @my_album_channel --photo --group

# Upload into a forum topic, then delete local files once Telegram confirms each upload
tdl up -p ./backups -c -1001234567890 --topic 12 --rm
```

## Forward messages

`tdl fwd` (short for `tdl forward`) takes message links or exported JSON files with `--from`.

```sh
# Forward to Saved Messages
tdl fwd --from https://t.me/telegram/458 --to me

# Copy messages without the "Forwarded from" header into a forum topic with an HTML caption
tdl fwd --from export.json --to @archive_channel --topic 12 --mode clone \
  --edit '<b>Archived</b>'

# Show what would be sent without sending anything
tdl fwd --from export.json --to me --dry-run --json
```

`--mode direct` (the default) forwards on the server. If the source chat does not allow forwarding, `tdl` copies the messages instead. Passing `--edit` always copies.

## Stream media to a player

`tdl dl --serve` starts an HTTP server on `127.0.0.1` instead of downloading. It supports range requests, so players such as `mpv` or VLC can seek without fetching the whole file first. Every request needs the bearer token that `tdl` prints at startup.

```sh
tdl dl -u https://t.me/telegram/459 --serve --port 8080
```

```text
Serving on http://127.0.0.1:8080
Authorization: Bearer <TOKEN>
```

In another terminal, request `/<dialog_id>/<message_id>`, where `<dialog_id>` is the chat's numeric ID (as shown by `tdl chat ls`):

```sh
mpv --http-header-fields="Authorization: Bearer <TOKEN>" \
  "http://127.0.0.1:8080/<dialog_id>/459"
```

With `--json`, the startup message is a single JSON object, `{"url": ..., "token": ..., "allowlist_count": ...}`. Only the messages you passed are served. Press `Ctrl+C` to stop the server.

## Use tdl in scripts

With `--json` or `--jsonl`, commands write machine-readable results to stdout. Progress, prompts and logs go to stderr, so piping stays clean.

```sh
# One line per downloaded file, then a summary line, printed when the run finishes
tdl dl -f export.json -d ./out --jsonl | jq -c 'select(.destination != null)'

# Chat list as JSON
tdl chat ls --json | jq '.[] | {id, type, visible_name}'

# Encrypted backup of all namespaces, for a cron job
tdl backup --passphrase "$TDL_BACKUP_PASS" -d ./backups/nightly.backup.tdl.enc --json
```

Exit codes tell you what kind of failure happened; see [Exit codes](cli.md#exit-codes).

## See also

- [CLI reference](cli.md)
- [Filtering and templates](filtering-and-templates.md)
- [Fullscreen TUI](tui.md)
- [Migrating from Go tdl](migration.md)
