# User guide

**English** · [简体中文](zh/guide.md)

How to do the common jobs with `tdln`. Each section stands on its own, so jump to the one you need. If this is your first time, follow the [quickstart](quickstart.md) instead. For every flag, see the [CLI reference](cli.md).

- [Sign in](#sign-in)
- [Use several accounts](#use-several-accounts)
- [Connect through a proxy](#connect-through-a-proxy)
- [Name a chat](#name-a-chat)
- [Download from links](#download-from-links)
- [Download from a chat's history](#download-from-a-chats-history)
- [Keep a local copy up to date](#keep-a-local-copy-up-to-date)
- [Resume, skip, or overwrite](#resume-skip-or-overwrite)
- [Tune the speed](#tune-the-speed)
- [Upload files](#upload-files)
- [Forward messages](#forward-messages)
- [Stream to a media player](#stream-to-a-media-player)
- [Export a member list](#export-a-member-list)
- [Back up accounts or move to another machine](#back-up-accounts-or-move-to-another-machine)
- [Where tdln keeps its data](#where-tdln-keeps-its-data)

## Sign in

Pick one of three methods:

| Method | Command | Use it when |
|---|---|---|
| QR code | `tdln login -T qr` | Your phone is signed in to Telegram. |
| Login code | `tdln login -T code` | You can receive a code in another Telegram app. |
| Telegram Desktop | `tdln login -T desktop` | Telegram Desktop is signed in on this computer. |

`-T desktop` is the default. It reads the local files of Telegram Desktop, so nothing has to be confirmed on your phone. If it cannot find them, pass their location with `-d <PATH>`. If Desktop holds several accounts, `tdln` asks which one to import; `--account-index` or `--user-id` answers in advance.

> [!IMPORTANT]
> An account imported from Telegram Desktop uses the same Telegram session as Desktop itself. Running `tdln logout` later ends that session for both. To keep the two independent, sign in with `-T qr` or `-T code`.

Before the import, `tdln` asks whether to log out of Desktop. Answer `N` to keep Desktop's local files. Answering `y`, or passing `--logout-desktop`, deletes them.

`tdln logout` ends the session on Telegram's side and deletes its local credentials.

## Use several accounts

Give each account its own namespace with `-n`:

```sh
tdln -n work login -T qr
tdln -n work dl -u https://t.me/telegram/459
tdln account ls
```

Without `-n`, `tdln` uses the namespace `default`. Set `TDLN_NS` to change it for a whole shell session.

## Connect through a proxy

Pass a proxy URL, or set it once in the environment:

```sh
tdln --proxy socks5://127.0.0.1:1080 doctor
export TDLN_PROXY="socks5://127.0.0.1:1080"
```

`socks5://`, `socks5h://`, `http://`, and `https://` work.

Without this setting, `tdln` looks for a proxy by itself. It checks `ALL_PROXY`, `HTTPS_PROXY`, and `HTTP_PROXY`, then the system settings of Windows, macOS, or GNOME, and uses the first one that is listening. To turn the search off, connect with `--proxy direct` or set `TDLN_NO_SYSTEM_PROXY=1`.

> [!NOTE]
> Any entry in `NO_PROXY` also turns the search off for every destination, even an entry like `localhost`. An explicit `--proxy` or `TDLN_PROXY` still applies.

## Name a chat

`tdln chat ls` lists the chats that your account can see. Options such as `--chat` and `--to` accept any of these:

| Form | Example |
|---|---|
| Saved Messages | `me` or `self` |
| Public username | `@telegram` |
| The `Target` column of `tdln chat ls` | `-1001234567890` |
| Link | `https://t.me/telegram` |

A user, a basic group, and a channel can have the same bare number as their ID. If a bare number is ambiguous, copy the value from the `Target` column. For example, `user:7201` is a user, `-7201` a basic group, and `-1000000007201` a channel or supergroup.

> [!TIP]
> In PowerShell, quote usernames: `-c '@telegram'`. A bare `@name` has a special meaning there.

## Download from links

```sh
# One message
tdln dl -u https://t.me/telegram/459

# The whole album that a message belongs to
tdln dl -u https://t.me/telegram/458 --group

# Several links, into another folder
tdln dl -u https://t.me/telegram/458 -u https://t.me/telegram/459 -d ~/Videos
```

Links to private channels and to comments work if your account can open them. Quote links that contain `?`:

```sh
tdln dl -u "https://t.me/c/1234567890/42"
tdln dl -u "https://t.me/channel/100?comment=255"
```

Files go to `./downloads` unless you pass `-d` or set `TDLN_DOWNLOAD_DIR`. To change the file names, see [File name templates](filtering-and-templates.md#file-name-templates).

## Download from a chat's history

`--chat` downloads all media of a chat. Use the [filters](filtering-and-templates.md#filter-downloads) to choose files:

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --skip-same
```

To see the list first, add `--dry-run`.

Add `--topic` for one topic of a forum, or for the comments on a channel post:

```sh
tdln dl -c @channel --topic 100      # comments on https://t.me/channel/100
```

To download only a part of the history, export a list of messages first, then download from the list:

```sh
tdln chat export -c @telegram -T last -i 500 -o telegram.json
tdln dl -f telegram.json -d ./media --include mp4,mkv --skip-same
```

`-T` sets what `-i` means:

| Range | Example |
|---|---|
| The latest messages | `-T last -i 500` |
| Between two message IDs | `-T id -i 100,460` |
| Between two Unix times | `-T time -i 1700000000,1735689600` |

Without `-T` and `-i`, the export covers the whole history. It contains only messages with media unless you add `--all`. Use `--with-content` to include dates and text, and `--topic <ID>` for one topic of a forum.

`tdln dl -f` also reads the `result.json` that Telegram Desktop writes when you export a chat history as JSON.

For large exports, `--takeout` runs the requests in a [Takeout session](https://core.telegram.org/api/takeout), which Telegram provides for exporting your data.

## Keep a local copy up to date

With `--incremental`, `tdln` remembers the last message it saw in a chat. Run the same command again to get only what is new:

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --incremental
```

- The first run takes the whole history. Files that are already in the folder are skipped.
- Files that failed or were interrupted are tried again in the next run.
- If a run has not finished when the next one starts, the next one waits for it.
- You can move, rename, or delete finished files. They are not downloaded again.
- Each chat, topic, and set of filters has its own position. The folder is not part of it: to fill a new folder, add `--restart` once, which starts again from the first message.

Add `--watch` to keep the command running and look for new messages, here every five minutes:

```sh
tdln dl -c @telegram -d ./media --include mp4,mkv --incremental --watch 300
```

It prints a result, or one JSON document with `--json`, only when it downloaded something or a file failed. After a network error it tries again at the next interval. Press `Ctrl+C` to stop. To run at fixed times instead, use `cron`, `systemd`, or the Windows Task Scheduler without `--watch`.

## Choose a video quality

Telegram converts many videos in channels to lower qualities. To save space, ask for one of them:

```sh
tdln dl -c @telegram --mime video/ --video-quality 720p
```

`tdln` takes the best version that is not above this quality. If all are above it, it takes the lowest one. If two files have the same quality, it takes the smaller one. A video without converted versions is downloaded as it was sent.

The file name of a converted version starts with its quality, such as `720p_clip.mp4`. The filters check the version that is downloaded, so `--max-size` compares the smaller size.

## Resume, skip, or overwrite

If a download stops, run the same command again. `tdln` saves progress for each chunk, checks what is already on disk, and fetches only the rest. If Telegram does not report the size of a file, that file starts from the beginning.

A finished file is never replaced unless you say so:

| You want to | Add |
|---|---|
| Skip files that you already have | `--skip-same` |
| Replace files that you already have | `--overwrite` |
| Discard partial progress and start from zero | `--restart` |
| See what would happen, without downloading | `--dry-run` |

`--skip-same` compares names and sizes, not contents. While a download is running, its data is in a hidden file named `.tdln.<id>.part` in the target folder. Finished files carry the date of their message.

## Tune the speed

The defaults suit most connections. These options change how much runs at once:

| Option | Default | Meaning |
|---|---:|---|
| `-l`, `--limit` | 2 | Files downloaded at the same time |
| `-t`, `--threads` | 4 | Chunks of one file requested at the same time |
| `--pool` | 8 | Connections to each data center |
| `--delay` | 0 | Pause before each new download, such as `500ms` |

```sh
tdln dl -f telegram.json -l 4 -t 8
```

Raise `--limit` for many small files and `--threads` for a few large ones. Uploads always go one file at a time. If you see `rate-limit` lines, higher values do not help. See [Downloads are slow or keep pausing](troubleshooting.md#downloads-are-slow-or-keep-pausing).

## Upload files

```sh
# A folder, as documents, to Saved Messages
tdln up -p ./videos

# Photos, compressed and grouped into albums of up to 10
tdln up -p ./trip -c @my_channel --photo --group

# Into a forum topic, with a caption
tdln up -p ./backups -c -1001234567890 --topic 12 --caption '<b>Nightly backup</b>'
```

`-p` takes files and folders. Folders are searched recursively, and `--include` or `--exclude` filters them by extension. Captions use [Telegram HTML](filtering-and-templates.md#captions-and-telegram-html).

`tdln` remembers what it has delivered. If you repeat a command, it skips the files that it already sent. A change to the file, album, caption, or destination counts as a new upload. Use `--restart` to send everything again.

With `--photo`, WebP images are still sent as documents. An image over 10 MiB, an empty file, or a symbolic link stops the command before anything is sent.

### Delete local files after the upload

`--rm` deletes each source file once Telegram has confirmed the message:

```sh
tdln up -p ./recordings -c me --rm --dry-run   # check the list first
tdln up -p ./recordings -c me --rm
```

Before deleting, `tdln` compares the file with the SHA-256 digest of what it sent, and it keeps any file that has changed. If the deletion is interrupted, the next ordinary `tdln up` finishes it.

## Forward messages

```sh
# To Saved Messages
tdln fwd --from https://t.me/telegram/458

# Everything in an export, to a channel, without the "Forwarded from" header
tdln fwd --from telegram.json --to @my_archive --mode clone

# Replace the text, and post into a forum topic
tdln fwd --from telegram.json --to @my_group --topic 7 --edit '<b>Archived</b>'
```

There are two modes:

- **`direct`** (default) asks Telegram to forward the message, so no file passes through your computer. If the source chat restricts forwarding, `tdln` clones the message instead.
- **`clone`** sends a new copy of the message. This may download the files and upload them again.

A link to one item of an album forwards the whole album. To send only that item, add `--single` or put `?single` at the end of the link. When you replace the text of an album with `--edit`, the new text goes on its first item.

> [!WARNING]
> `tdln fwd` does not remember what it has sent. If a large forward stops halfway, repeating it sends the finished messages again. Preview with `--dry-run`, and see [Retry a partial forward](automation.md#retry-a-partial-forward) for a safe way to continue.

## Stream to a media player

`--serve` starts a small web server on your computer instead of saving the file. Players can seek in it.

1. Start the server and leave it running:

   ```sh
   tdln dl -u https://t.me/telegram/459 --serve
   ```

   ```text
   Serving on http://127.0.0.1:8080
   Authorization: Bearer <TOKEN>
     http://127.0.0.1:8080/<dialog_id>/459  video.mp4 (42.50 MB)
   Example: mpv --http-header-fields="Authorization: Bearer <TOKEN>" "http://127.0.0.1:8080/<dialog_id>/459"
   ```

   Up to 20 stream URLs are printed directly; if more are served, fetch `http://127.0.0.1:8080/` with the `Authorization: Bearer <TOKEN>` header for the full list.

2. Run the printed `mpv` command, or open any printed stream URL in a player that can send the `Authorization` header (VLC cannot):

   ```sh
   mpv --http-header-fields="Authorization: Bearer <TOKEN>" \
     "http://127.0.0.1:8080/<dialog_id>/459"
   ```

Press `Ctrl+C` to stop. Only this computer can connect, and only the messages you named are served. The token stays the same for each account. Change the port with `--port`.

If you write your own client, use the `ETag` header to detect changed files. Send it back in `If-Match` to get status `412` after a change, or in `If-Range` to get the full new file. The server sends no `Last-Modified` header and ignores conditions based only on dates.

## Export a member list

```sh
tdln chat users -c @my_group -o members.json
```

The file lists users, administrators, bots, and removed and restricted members. You see only what Telegram shows to your account: basic groups have no list of removed members, and some groups hide their member list.

## Back up accounts or move to another machine

A backup holds every namespace with its sign-in. Encrypt it:

```sh
tdln backup --encrypt -d accounts.backup.tdln.enc
```

Copy the file to the other machine and restore it there:

```sh
tdln recover -f accounts.backup.tdln.enc
```

> [!WARNING]
> Anyone who has an unencrypted backup can use your Telegram accounts. Without `--encrypt` or a passphrase, `tdln backup` writes one.

A backup copies your Telegram session, it does not create a new one. After you move, stop using the old copy: Telegram ends a session that it sees in two places at once. To use an account on both machines, sign in separately on each.

Let transfers finish before you run `tdln recover`. If you restore a different account into a namespace, its old transfer history is cleared. Your files stay.

Use `--replace-corrupt` when `tdln` reports a failed database integrity check or an `invalid vault file`, such as a truncated header.

```sh
tdln recover --replace-corrupt -f accounts.backup.tdln.enc
```

A damaged encrypted body can produce the same authentication error as a wrong passphrase or key. Check `TDLN_VAULT_PASSPHRASE` and the original key. If authentication still fails, `tdln` leaves `vault.enc` in place even with this flag. Keep the original data directory and restore a verified backup into a new, empty `TDLN_DATA_DIR`.

After checking the backup, `tdln` moves files with confirmed structural damage to `<data_dir>/corrupt-<timestamp>/` and prints their paths. On Unix the directory permissions are `0700`. The import can update credentials in healthy stores. If recovery stops after moving files, keep the quarantine directory and your backup until you have verified the restored accounts.

## Where tdln keeps its data

Everything is in `~/.tdl-next`, or `%USERPROFILE%\.tdl-next` on Windows. Set `TDLN_DATA_DIR` to move it.

| Path | Contents |
|---|---|
| `tdln.sqlite` | Accounts, transfer progress, and history. No secrets. |
| `vault.enc`, `vault.key` | Session keys, if the system keychain is not used |
| `staging/` | Temporary files of cloned messages |
| `update-check.json` | The last check for a new release |

Session keys go to the system keychain: macOS Keychain, Windows Credential Manager, or Secret Service on Linux. If it is not available, `tdln` uses the encrypted file `vault.enc`. [Security design](security.md) has the details.

### Protect the encrypted file

To protect `vault.enc` with a passphrase, set `TDLN_VAULT_PASSPHRASE` before the first sign-in, and keep it set for every later command. You cannot add or remove the passphrase of an existing file. To change that, [make a backup](#back-up-accounts-or-move-to-another-machine) and restore it into a new data directory.
