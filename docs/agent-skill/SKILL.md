---
name: tdl-next
description: Drive the tdln CLI for Telegram media work — download a message URL or a whole album, export a chat to JSON and batch-download it by file type and size, upload files and photo albums, forward or clone posts, stream media to a local player with dl --serve, and browse chats in the fullscreen TUI, including login, account namespaces, and encrypted backup. Use when someone asks to download Telegram files, export a tg channel, pull a video out of Telegram, upload files to Telegram, forward Telegram messages, or stream Telegram media.
---

# tdl-next (`tdln`)

`tdln` is the Rust rewrite of Go `tdl`. The two coexist: `tdln` never touches `~/.tdl`, `TDL_*` variables, or `_tdl` completions. Its own state lives in `~/.tdl-next` under `TDLN_*`, with chunk-level resume in SQLite and credentials in the OS keychain or an `Argon2id` vault.

## Check the ground first

Two commands, neither interactive:

```sh
tdln doctor
tdln account ls
```

Done when `doctor` prints `Status: OK` with `Secrets: keyring_ok=true`, and `account ls` shows a data row (`NAMESPACE`, `USER_ID`, `HOME_DC`). A bare header means that namespace has no session yet — go to Login.

`tdln doctor` also reports the detected proxy, the SQLite integrity check, and which data centers answered. It is the first thing to read when a transfer will not start.

## Flag placement

Global flags go **before** the subcommand. `-t`, `-l`, `--pool`, `--delay`, `--template`, `--proxy`, `--ntp` and `-n` written after `dl`, `up`, or `fwd` are parsed as subcommand flags and rejected.

```sh
tdln -t 8 -l 4 --pool 8 --delay 500ms dl -f out.json -d ./archive
```

- `-t` transfer workers per item (1–64)
- `-l` concurrent transfer tasks (1–64)
- `--pool` media connections per data center (1–64)
- `--delay` gap between tasks, e.g. `500ms`, `1s`

The same settings exist as environment variables: `TDLN_THREADS`, `TDLN_LIMIT`, `TDLN_POOL`, `TDLN_DELAY`, `TDLN_PROXY`, `TDLN_NS`, `TDLN_DOWNLOAD_DIR`, `TDLN_TEMPLATE`. A flag wins over its variable.

## Login

This needs a QR scan or an SMS code, so hand it to the user instead of scripting it:

```sh
tdln login -T desktop   # import a local Telegram Desktop session; read-only unless --logout-desktop
tdln login -T qr        # scan from mobile: Settings → Devices → Link Desktop Device
tdln login -T code      # phone number + login code + optional 2FA password
```

A proxy the machine already uses is picked up automatically (`ALL_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`, then the Windows, macOS or GNOME system proxy, used only when its port is listening). Force one with `--proxy socks5://127.0.0.1:1080`; skip detection entirely with `--proxy direct`.

Keep accounts apart with a namespace:

```sh
tdln -n work login -T qr
tdln -n work dl -u https://t.me/telegram/458
```

Done when `tdln account ls` lists the namespace.

## Download

`dl` is the alias of `download`. Input is a message URL (`-u`) or an exported JSON file (`-f`); output goes to `-d`, defaulting to `./downloads`.

```sh
# one message; --group expands the whole album attached to it
tdln dl -u https://t.me/telegram/458 -d ./downloads --group

# private channel post, or a comment thread inside a channel
tdln dl -u "https://t.me/c/1234567890/42"
tdln dl -u "https://t.me/channel/100?comment=255"

# resume interrupted .part files and skip destinations that already match name and size
tdln dl -f out.json -d ./media --continue --skip-same

# videos only, capped at 500 MiB
tdln dl -f out.json -d ./media --mime video/ --max-size 524288000
```

Filters: `-i mp4,mkv` allowlist, `-e` denylist, `--mime video/` prefix, `--min-size`, `--max-size`, `--desc` for descending message order.
Names: `--template '{{ .DialogID }}_{{ .MessageDate }}_{{ filenamify .FileName }}'`; template output cannot escape the target directory.
Overwrite behaviour: `--continue` resumes, `--restart` starts over, `--overwrite` replaces existing files.

Done when the target directory holds the files and the receipt line reports their byte counts. Kill the process and rerun with `--continue` and the `.part` files pick up at the chunk that was interrupted.

## Export a chat, then batch-download it

Two steps, so you can see what exists before narrowing it:

```sh
tdln chat ls -o table                                     # chats, numeric IDs, forum topics
tdln chat export -c '@telegram' -T last -i 500 -o out.json
```

`-T` picks the range: `last` (most recent N), `time` (Unix timestamp bounds, `-i 1700000000,1735689600`), `id` (message ID bounds, `-i 100,460`).
`--all` includes text-only messages, `--with-content` carries message text, `--raw` carries raw message metadata, `--takeout` routes through a Telegram Takeout session.

On PowerShell, `-c @channel` is parsed as splatting; quote the value: `-c '@channel'`.

Done when `out.json` exists and a record in it resolves back to a URL that `dl -f` accepts.

## Upload

```sh
tdln up -p ./videos -c me                                # omitted -c is Saved Messages
tdln up -p ./photos -c '@my_channel' --photo --group     # compressed photos, 10 per album
tdln up -p ./backup -c -1001234567890 --topic 12 --rm --caption '<b>Nightly</b>'
```

`--rm` deletes the local source only after the server confirms the send. `--caption` accepts Telegram HTML. `--topic` targets a forum topic.

Done when the destination chat shows the messages, and with `--rm` the local files are gone.

## Forward or clone

```sh
tdln fwd --from https://t.me/telegram/458 --to me
tdln fwd --from out.json --to '@archive' --mode clone --drop-author
tdln fwd --from out.json --to me --dry-run --json
```

`direct` forwards server-side with the "forwarded from" header; a source that restricts forwarding falls back to `clone`. Run `--dry-run --json` before a batch and compare its plan with the source message count.

## Stream without downloading

```sh
tdln dl -u https://t.me/telegram/459 --serve --port 8080
```

Starts an HTTP/1.1 server on `127.0.0.1` only, behind a Bearer token, with byte-range seeking. Paths are `/<dialog_id>/<message_id>`; pass the printed token to the player:

```sh
mpv --http-header-fields="Authorization: Bearer <TOKEN>" "http://127.0.0.1:8080/<dialog_id>/459"
```

Done when the player starts and can seek, and `doctor` reports a non-zero `media_dcs`.

## Fullscreen TUI

```sh
tdln tui
```

Six views, `1`–`6` to move, `?` for every key, `d` downloads the selected item in Chats. It needs a real terminal: launched under a pipe it exits instead of drawing.

## Backup and migration

```sh
tdln backup --passphrase '...' -d ./nightly.enc   # every namespace, zstd + encryption
tdln recover -f ./nightly.enc                    # restore on another machine
```

Credentials live in the OS keychain, so moving machines means either a backup or a fresh login.

## Automation

`--json` and `--jsonl` put structured data on stdout and leave progress and diagnostics on stderr:

```sh
tdln dl -f out.json -d ./out --jsonl | jq -c 'select(.destination != null)'
```

## Troubleshooting

| Symptom | Fix |
|---|---|
| `tdln version` unknown flag | There is no `--version` or `-V`; the subcommand is `tdln version` |
| `tdln` not found after install | The release installer adds its directory to the user PATH; restart the shell, or use `npx tdl-next` |
| `@channel` rejected with a splatting error | PowerShell feature: quote the value, `-c '@channel'` |
| Will not connect to a data center | `tdln doctor` and read `Reach proxy`; retry with an explicit `--proxy` or `--proxy direct` |
| Clock-skew error | `--ntp pool.ntp.org` |
| `FLOOD_WAIT` / `FLOOD_PREMIUM_WAIT` | Add `--delay 1s` and lower `-l` and `--pool`; premium-account waits are expected to be slow |
| Download died halfway | Rerun the same command with `--continue`, never `--restart` |
| `tdln update` hangs | It reaches the GitHub API; prefer the package manager that installed `tdln` |

`tdln <command> --help` is authoritative for every flag. Full reference: [`docs/cli.md`](../cli.md).
