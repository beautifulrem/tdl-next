# Migrating from Go `tdl`

**English** · [简体中文](zh/migration.md)

`tdln` is a rewrite of [`iyear/tdl`](https://github.com/iyear/tdl) in Rust. This page shows what changed. The Go code is archived on the [`Go`](https://github.com/beautifulrem/tdl-next/tree/Go) branch.

You can keep both programs installed. They share no files, settings, or commands:

| | Go `tdl` | `tdln` |
|---|---|---|
| Command | `tdl` | `tdln` |
| Data directory | `~/.tdl` | `~/.tdl-next` |
| Environment variables | `TDL_*` | `TDLN_*` |
| Export file | `tdl-export.json` | `tdln-export.json` |
| Backup file | `.backup.tdl` | `.backup.tdln`, `.backup.tdln.enc` |

## Move your accounts

`tdln` cannot read the accounts or backups of Go `tdl`, and there is no `migrate` command. Sign in again:

```sh
tdln login              # import from Telegram Desktop
tdln login -T qr        # or scan a QR code
tdln login -T code      # or use a phone number
```

If you used several namespaces, repeat this with `-n <NAMESPACE>`.

Unfinished downloads of Go `tdl` cannot be continued. Finished files are fine: with the same folder and template, `--skip-same` skips them.

## Update your commands

Most commands and options have the same names. These are different:

| Go `tdl` | `tdln` |
|---|---|
| `dl` replaces existing files | `dl` keeps them and reports an error. Add `--skip-same` or `--overwrite`. |
| `up --to <EXPR>` | `up --chat <CHAT>`, with `--topic <ID>` for forum topics. |
| `up --caption <EXPR>` | `up --caption <TEXT>`, in [Telegram HTML](filtering-and-templates.md#captions-and-telegram-html). There is no default caption. Go `tdl` added the file name and MIME type. |
| `forward --to <EXPR>`, `--edit <EXPR>` | `fwd --to <CHAT>`, `--edit <TEXT>`: plain values, not expressions. |
| `chat ls -f <EXPR>`, `chat export -f <EXPR>` | No expressions. `chat ls --name <TEXT>` finds a chat by name. For the rest, use the [download filters](filtering-and-templates.md#filter-downloads), or [edit the list with `jq`](filtering-and-templates.md#filter-an-exported-list-with-jq). |
| `--template` with Go functions and pipes | The same [fields](filtering-and-templates.md#fields), with one function each: `filenamify`, `lower`, `upper`, or `formatDate`. Dates use `%Y-%m-%d` instead of `2006-01-02`. |
| `--storage type=…,path=…` | SQLite only. Choose the folder with `TDLN_DATA_DIR`. |
| `-s` up to `1048576` | At most `524288`. |
| `--pool 0` for no limit | `1` to `64`. |
| `migrate` | No replacement. |

### Example: replace a filter expression

To get the MP4 files of at least 1 MiB from the last 100 messages in Saved Messages:

```sh
tdln chat export -c me -T last -i 100 -o recent.json
tdln dl -f recent.json --include mp4 --min-size 1048576 --skip-same
```

If the download stops, run only the second command again.

## Update players and scripts that use `dl --serve`

The server now listens only on `127.0.0.1`, serves only the messages you name, and requires a token. Add the header that `tdln` prints at the start to every request:

```sh
curl -H "Authorization: Bearer <TOKEN>" http://127.0.0.1:8080/
```

See [Stream to a media player](guide.md#stream-to-a-media-player).

## Extensions

`tdln` does not run extensions. In Go `tdl`, an extension was an unsigned program that received your session. For your own tools, use the [JSON output](automation.md) of `tdln`.

## What works better

- Small files are much faster, because there is no fixed pause after each one. See the [benchmarks](benchmarks.md).
- `me` and `self` work as names for Saved Messages.
- `--skip-same` also finds files whose extension `--rewrite-ext` changed.
- HTTPS proxies must have a valid certificate.
- Telegram Desktop from Snap is found on Linux.
