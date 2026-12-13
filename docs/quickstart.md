# Quickstart

**English** · [简体中文](zh/quickstart.md)

Common workflows with **`tdln`**. If `tdln` is not installed yet, start with [Installation](installation.md).

![tdln version, tdln chat ls, and tdln dl with inline progress](assets/demo/cli.gif)

- [Authenticate an account](#authenticate-an-account)
- [Download media](#download-media)
- [Export chat history & batch download](#export-chat-history--batch-download)
- [Upload files & albums](#upload-files--albums)
- [Forward or clone messages](#forward-or-clone-messages)
- [Stream media over HTTP](#stream-media-over-http)
- [Automate with JSON](#automate-with-json)

## Authenticate an account

`tdln login` supports three login flows via `-T` / `--type`:

```sh
# Import a local Telegram Desktop session (default).
# Answer N to keep the selected session's files. --logout-desktop deletes them without prompting.
tdln login -T desktop
tdln login -T desktop --account-index 0

# Scan a QR code from Telegram mobile (Settings -> Devices -> Link Desktop Device)
tdln login -T qr

# Sign in with phone number, login code, and optional 2FA password
tdln login -T code
```

Isolate multiple accounts with `-n` / `--ns` (or `TDLN_NS`).

By default, `tdln` looks for a listening proxy in `ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` and then the Windows, macOS or GNOME settings. Any nonempty entry in `NO_PROXY` or `no_proxy`, even just `localhost`, disables automatic detection for all destinations. Use `--proxy` or `TDLN_PROXY` to select a proxy explicitly, or `--proxy direct` to connect directly.

```sh
tdln -n work login -T qr
tdln account ls
TDLN_PROXY="socks5://127.0.0.1:1080" tdln doctor
```

## Download media

`tdln dl` accepts message URLs (`-u`) or exported JSON files (`-f`, comma-separated or repeated) and writes into `./downloads` by default (`-d`):

```sh
# Single message or full media album (--group)
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# Private channel post or discussion comment link
tdln dl -u "https://t.me/c/1234567890/42"
tdln dl -u "https://t.me/channel/100?comment=255"

# Resume interrupted .part files and skip completed files with matching name & size
tdln dl -f tdln-export.json -d ./downloads --continue --skip-same

# Restart from byte 0 and overwrite existing files
tdln dl -u https://t.me/telegram/459 -d ./downloads --restart --overwrite

# Tune concurrency (8 workers/file, 4 concurrent files, 8 media lanes/DC) or use Takeout
tdln -t 8 -l 4 --pool 8 dl -f tdln-export.json -d ./archive --takeout
```

## Export chat history & batch download

```sh
# 1. Inspect accessible chats, numeric IDs, and forum topics
tdln chat ls -o table

# 2. Export the latest 500 media messages (or export by Unix time / message ID range)
tdln chat export -c @telegram -T last -i 500 --with-content -o tdln-export.json
tdln chat export -c @telegram -T time -i 1700000000,1735689600 -o 2024.json
tdln chat export -c @telegram -T id -i 100,460 -o range.json

# 3. Download filtered video formats using a custom filename template
tdln dl -f tdln-export.json -d ./media \
  --include mp4,mkv \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ filenamify .FileName }}'
```

Pass `--all` to `tdln chat export` to include text-only messages without media. See [Filtering and templates](filtering-and-templates.md) for all filter flags and placeholders.

## Upload files & albums

`tdln up` uploads files or directories to Saved Messages by default (`-c me` / `-c self` or omitted `-c`):

```sh
# Upload a directory as documents to Saved Messages
tdln up -p ./videos -c me

# Upload compressed photos grouped into albums (up to 10 items per album)
tdln up -p ./trip-photos -c @my_album_channel --photo --group

# Upload into a forum topic with an HTML caption and remove local files after confirmation
tdln up -p ./backups -c -1001234567890 --topic 12 --rm \
  --caption '<b>Nightly Backup</b>'
```

## Forward or clone messages

`tdln fwd` forwards or clones messages from links or exported JSON files (`--from`):

```sh
# Server-side forward to Saved Messages (falls back to clone when source restricts forwards)
tdln fwd --from https://t.me/telegram/458 --to me

# Clone without "Forwarded from" header into a forum topic with custom HTML text
tdln fwd --from tdln-export.json --to @archive_channel --topic 12 --mode clone \
  --edit '<b>Archived</b>'

# Preview planned operations as JSON without sending anything
tdln fwd --from tdln-export.json --to me --dry-run --json
```

## Stream media over HTTP

`tdln dl --serve` starts a loopback (`127.0.0.1`) HTTP/1.1 byte-range server protected by a Bearer token:

```sh
tdln dl -u https://t.me/telegram/459 --serve --port 8080
```

Pass the printed `Authorization: Bearer <TOKEN>` header to your media player at `/<dialog_id>/<message_id>`:

```sh
mpv --http-header-fields="Authorization: Bearer <TOKEN>" \
  "http://127.0.0.1:8080/<dialog_id>/459"
```

For resumable downloads, save the `ETag` from `HEAD` or `GET`. Send it with `If-Match` and `Range` to get `412` if the media changed, or with `If-Range` to receive the full replacement instead. `HEAD` always ignores ranges. Since replacing an attachment can leave the message date unchanged, `tdln dl --serve` omits `Last-Modified` and ignores date-only conditions.

## Automate with JSON

`--json` and `--jsonl` emit structured payloads on `stdout` while keeping progress and diagnostics on `stderr`:

```sh
# Stream per-file completion records to jq
tdln dl -f tdln-export.json -d ./out --jsonl | jq -c 'select(.destination != null)'

# Export TDLN_BACKUP_PASSPHRASE in the cron job's environment.
: "${TDLN_BACKUP_PASSPHRASE:?Missing backup passphrase}"
tdln backup --encrypt -d ./backups/nightly.backup.tdln.enc --json
```

See [CLI reference](cli.md) for JSON schemas and deterministic exit codes, or [Fullscreen TUI](tui.md) for interactive use.
