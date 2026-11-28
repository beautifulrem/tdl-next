# Quickstart & Common Workflows

This guide walks through practical day-to-day workflows with **tdl-next**.

---

## 1. First-Time Authentication & Multi-Account Namespaces

`tdl-next` isolates accounts by **namespace** (`-n` / `--ns` or `TDL_NS`, defaulting to `default`).

```sh
# Option A: Import from local Telegram Desktop (read-only; select 'n' to keep Desktop logged in)
tdl login -T desktop

# Non-interactive Desktop import (useful in scripts)
tdl login -T desktop --account-index 0

# Option B: Scan QR code in Telegram mobile app (Settings -> Devices -> Link Desktop Device)
tdl login -T qr

# Option C: Phone number + login code (+ 2FA password if enabled)
tdl login -T code

# Add a second account under namespace "work"
tdl -n work login -T qr

# Inspect all configured namespaces
tdl account ls
tdl doctor
```

### Using a Proxy

Pass `--proxy` or set `TDL_PROXY` (`socks5://`, `socks5h://`, `http://`, or `https://`):

```sh
export TDL_PROXY="socks5://127.0.0.1:1080"
tdl doctor --json
```

---

## 2. Downloading Media (`tdl dl`)

### Single Posts & Media Albums

```sh
# Download a single message or expand its media album (--group)
tdl dl -u https://t.me/telegram/458 -d ./downloads --group

# Download from private channels (/c/<channel_id>/<msg_id>) or forum topic/comment links
tdl dl -u "https://t.me/c/1234567890/42" -d ./downloads
tdl dl -u "https://t.me/channel/100?comment=255" -d ./downloads
```

### Resuming Interrupted Transfers

`tdl-next` persists 512 KiB chunk progress in SQLite WAL alongside `<filename>.part`:

```sh
# Resume incomplete downloads and skip already-completed files matching final size
tdl dl -f export.json -d ./downloads --continue --skip-same

# Force a clean re-download from byte 0
tdl dl -u https://t.me/telegram/459 -d ./downloads --restart --overwrite
```

### Tuning Concurrency & Takeout Sessions

```sh
# 8 per-file workers, 4 concurrent files, 8 per-DC media connections, wrapped in Takeout
tdl -t 8 -l 4 --pool 8 dl -f large-export.json -d ./archive --takeout
```

---

## 3. Exporting Chats & Batch Downloading (`tdl chat`)

```sh
# 1. Find chat IDs, usernames, and forum topic IDs
tdl chat ls --filter 'Type == "channel"' -o table

# 2. Export the last 500 messages (media + text metadata)
tdl chat export -c @telegram -T last -i 500 --with-content -o telegram-500.json

# Export by Unix timestamp range [start, end] or message ID range [min_id, max_id]
tdl chat export -c @telegram -T time -i 1700000000,1735689600 -o 2024.json
tdl chat export -c @telegram -T id -i 100,460 -o range.json

# 3. Feed the exported JSON directly into `tdl dl` with filtering and custom naming
tdl dl -f telegram-500.json -d ./media \
  --include mp4,mkv \
  --template '{{ .DialogID }}_{{ formatDate .MessageDate "2006-01-02" }}_{{ filenamify .FileName }}'
```

---

## 4. Uploading Files & Directories (`tdl up`)

```sh
# Upload files or directories to Saved Messages ("me" / "self", also the default when -c is omitted)
tdl up -p ./videos -c me

# Upload photos grouped into Telegram albums (up to 10 items per album)
tdl up -p ./trip-photos -c @my_album_channel --photo --group

# Upload into a specific forum topic and delete local source files only after server confirmation
tdl up -p ./backups -c -1001234567890 --topic 12 --rm
```

---

## 5. Forwarding & Cloning Messages (`tdl fwd`)

```sh
# Direct server-side forward
tdl fwd --from https://t.me/telegram/458 --to me --mode direct

# Clone messages without "Forwarded from" header and rewrite captions via HTML expression
tdl fwd --from export.json --to @archive_channel --mode clone \
  --edit 'Message + "\n<b>Archived</b>"'

# Preview routing decisions without sending anything
tdl fwd --from export.json --to me --dry-run --json
```

---

## 6. Streaming Media Over HTTP Range (`tdl dl --serve`)

Stream large videos directly to `mpv`, `VLC`, `ffplay`, or `curl` with instant seeking (RFC 9110 `206 Partial Content`) without downloading the entire file to disk first:

```sh
# Terminal 1: Start localhost range server (emits JSON with URL and Bearer token)
tdl dl -u https://t.me/telegram/459 --serve --port 8080 --json
# -> {"url":"http://127.0.0.1:8080","token":"<BEARER_TOKEN>","allowlist_count":1}

# Terminal 2: Play with mpv (supports arbitrary seeking!)
mpv --http-header-fields="Authorization: Bearer <BEARER_TOKEN>" \
  "http://127.0.0.1:8080/1005640892/459"
```

---

## 7. Scripting & AI Agent Integration (`--json` / `--jsonl`)

Every command supports structured machine output on `stdout` while keeping progress and logs on `stderr`:

```sh
# Stream per-file completion events as JSON Lines
tdl dl -f export.json -d ./out --jsonl | jq -c 'select(.destination != null)'

# Export chat list to jq
tdl chat ls --json | jq '.[] | {id, type, visible_name}'

# Encrypted non-interactive backup for cron jobs
tdl backup --passphrase "$TDL_BACKUP_PASS" -d ./backups/nightly.backup.tdl.enc --json
```
