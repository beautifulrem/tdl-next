# Troubleshooting and FAQ

**English** · [简体中文](zh/troubleshooting.md)

Start with the built-in check. It tests storage, credentials, and the network, and it prints no secrets:

```sh
tdln doctor
```

With a proxy, it checks only that the proxy answers, not that Telegram can be reached through it. It also does not check that you are signed in; `tdln account ls` shows that.

**Problems**

- [The shell cannot find tdln](#the-shell-cannot-find-tdln)
- [Cannot connect to Telegram](#cannot-connect-to-telegram)
- [Sign-in problems](#sign-in-problems)
- [Downloads are slow or keep pausing](#downloads-are-slow-or-keep-pausing)
- [A download fails or finds no files](#a-download-fails-or-finds-no-files)
- [An upload refuses to run again](#an-upload-refuses-to-run-again)
- [Hidden files are left behind](#hidden-files-are-left-behind)
- [Corrupted local database or encrypted vault](#corrupted-local-database-or-encrypted-vault)
- [Problems on Linux servers and in containers](#problems-on-linux-servers-and-in-containers)
- [The screen looks wrong](#the-screen-looks-wrong)

**Questions**

- [Can Telegram ban my account for using this?](#can-telegram-ban-my-account-for-using-this)
- [Is it faster than the official apps?](#is-it-faster-than-the-official-apps)
- [Can it download from a chat I am not in?](#can-it-download-from-a-chat-i-am-not-in)
- [Can I sign in as a bot?](#can-i-sign-in-as-a-bot)
- [What does it send, and where?](#what-does-it-send-and-where)

[Report a bug](#report-a-bug)

## The shell cannot find tdln

Open a new terminal window, so that the shell reads the updated `PATH`. If that does not help, the install folder is not in your `PATH`. The [installation guide](installation.md#install-script) lists the default folder for each system.

## Cannot connect to Telegram

`tdln` shows `Connecting to Telegram…` or `Retrying Telegram…` for a long time, or fails with exit code `4`. The message says which route it used:

| The message says | What to do |
|---|---|
| `direct connection` or `directly` | If your network blocks Telegram, [set a proxy](guide.md#connect-through-a-proxy). |
| `via proxy …, detected from …` or `via … (…)` | `tdln` found this proxy by itself. If it is the wrong one, name the right one with `--proxy`, or connect with `--proxy direct`. |
| `via proxy …` | The proxy that you set does not answer. Check the address and that the proxy is running. |

If your proxy is ignored, look at `NO_PROXY`. Any entry in it turns off the automatic search.

If an `https://` proxy uses a private certificate, point `TDLN_PROXY_CA` to its CA file.

## Sign-in problems

**`not logged in for namespace '…'`**
You signed in under another name, or not at all. `tdln account ls` lists your accounts. Choose one with `-n <name>`, or run `tdln login`.

**`namespace '…' is already signed in`**
Each namespace holds one account. Add another with `tdln -n <new-name> login`, or run `tdln logout` first.

**`no Telegram Desktop tdata directory found`**
Telegram Desktop is not installed, or it keeps its data in an unusual place. Pass the folder with `tdln login -T desktop -d <PATH>`, or sign in with `-T qr`. The separate native app "Telegram for macOS" cannot be imported.

**`auth key duplicated`**
Telegram saw the same session from two places at once and ended it. This happens if two machines use copies of one session, for example after restoring a backup. Run `tdln logout`, then sign in again. On every machine, use a separate `tdln login -T qr`.

**`secret store unavailable`**
The system keychain is locked or cannot be reached. Unlock it and try again. Setting `TDLN_DISABLE_KEYRING=1` does not help here: it does not move existing accounts, and those in the keychain cannot be used while it is set.

## Downloads are slow or keep pausing

Look at the `rate-limit` lines:

- **`FloodPremiumWait`** is Telegram's speed limit for accounts without Premium. `tdln` waits and continues by itself, however often it happens. Higher `--threads` or `--limit` values do not make it faster.
- **`FloodWait`** means too many requests in a short time. `tdln` waits and retries a few times, and then the transfer fails. Lower `--limit` and `--pool`, add `--delay 1s`, and run the command again later.

Without such lines, see [Tune the speed](guide.md#tune-the-speed).

## A download fails or finds no files

**`already exists; pass --skip-same … or --overwrite`**
The file is there from an earlier run. `--skip-same` skips it, `--overwrite` replaces it.

**`Downloaded 0 files · N filtered out`**
Your filters excluded everything. Files with an unknown size are also excluded when you use `--min-size` or `--max-size`.

**`deleted in Telegram`**
The message is gone. If you copied the link by hand, check the message ID.

**`bare peer … cannot be downloaded directly`**
You named a chat, not a message. To download a whole chat, use [`--chat`](guide.md#download-from-a-chats-history) instead of `--url`.

**An album gives only one file**
Add `--group`.

**PowerShell reports an error at `@name`**
Quote it: `-c '@name'`.

**`path safety violation`**
The [file name template](filtering-and-templates.md#file-name-templates) produced a path outside the target folder, or a name that the system does not allow. Wrap the names in `filenamify`.

## An upload refuses to run again

`tdln` saves a note before it sends a message, and confirms it when Telegram answers. If the connection breaks in between, nobody can tell whether the message arrived. Then `tdln` refuses to send the files again and keeps them on disk.

The message names the file, or the first file of an album. Look in the destination chat which files arrived, and name only the missing ones with `-p`. If the file from the message is one of them, add `--restart`, which sends every named file again.

If the message says `source cleanup is pending`, the files did arrive, but `--rm` could not delete the local copies. Fix the cause, such as missing permissions, and run the command again. With `--restart`, you would send the files twice.

## Hidden files are left behind

| File | What it is | What to do |
|---|---|---|
| `.tdln.<id>.part`, in old versions `<filename>.part` | An unfinished download | Run the same `tdln dl` command again to finish it, or cancel it in the [TUI](tui.md). |
| `.tdln-rm-<id>.tmp` | A file that `up --rm` was deleting when it was interrupted. It can be the only copy. | Do not delete it. Run any `tdln up` to finish the cleanup. If that fails, the message names the file. |

## Corrupted local database or encrypted vault

If `tdln` fails with exit code `5` and reports `database integrity check failed`, `file is not a database`, `invalid vault file`, or `secret vault corrupted or authentication failed`, follow these steps.

1. **Check `TDLN_VAULT_PASSPHRASE` first.** A mistyped passphrase on a healthy `vault.enc` also reports `vault AEAD authentication failed`. Check the original key too. A damaged encrypted body can cause the same error. If authentication still fails, preserve the data directory and restore a verified backup into an empty `TDLN_DATA_DIR`.
2. **Use `--replace-corrupt` for confirmed structural damage.** For example, the command below can quarantine a vault with an incomplete header.

```sh
tdln recover --replace-corrupt -f accounts.backup.tdln.enc
```

A backup that fails validation leaves the local stores untouched. After validation, `tdln` holds the exclusive transfer lock while it moves damaged files and imports the backup. A vault authentication error alone never triggers a move. When the database is quarantined, its `-wal`, `-shm` and `-journal` files go with it.

If recovery fails after a move, check the paths in the error and preserve the entire `corrupt-<timestamp>` folder. Verify the accounts with `tdln account ls` before retrying. Recovery can update a healthy store and clear old transfer history when a namespace changes accounts.

## Problems on Linux servers and in containers

**A message about a missing `GLIBC` version, or `not found` on Alpine Linux**
The prebuilt binaries need glibc 2.28 or later. On other systems, use the [Docker image](installation.md#docker) or [build with Cargo](installation.md#cargo).

**No keychain on a server**
`tdln` then uses the encrypted file `vault.enc`. To choose it yourself, set `TDLN_DISABLE_KEYRING=1` before you sign in, and protect it with `TDLN_VAULT_PASSPHRASE`. Set the passphrase before the first sign-in. Every later run needs the same one, and you [cannot add or remove it later](guide.md#protect-the-encrypted-file).

**`permission denied` in Docker, or files owned by the wrong user**
Create the folders yourself and run the container with your own user ID, as in the [Docker example](installation.md#docker).

**`not an interactive terminal`**
`tdln tui` and sign-in prompts need a terminal. With Docker, add `-it`. With SSH, use `ssh -t`.

## The screen looks wrong

- To remove colors, use `--no-color` or set `NO_COLOR=1`. In the TUI, press `t`.
- To stop motion in the TUI, use `tdln tui --no-animation`.
- To select text with the mouse in the TUI, start it with `--no-mouse`.
- If a log file is full of progress lines, use `--json` and redirect `stderr`.

## Can Telegram ban my account for using this?

Telegram allows third-party apps, and it [states](https://core.telegram.org/api/obtaining_api_id#using-the-api-id) that all accounts which use unofficial clients are under observation to prevent abuse. Spam, flooding, and faked counters lead to bans. Nobody but Telegram can promise that an account is safe.

To lower the risk, keep the default settings, do not send unwanted messages, and avoid large jobs on an account that you created recently.

## Is it faster than the official apps?

It opens several connections at once, which can use more of your bandwidth, but it cannot go beyond the limits of your account. This project has no measured comparison with the official apps. The [benchmarks](benchmarks.md) compare it only with Go `tdl`.

## Can it download from a chat I am not in?

Only if your account can open the message, as with a public channel. `tdln` has the same rights as you have in the official apps.

## Can I sign in as a bot?

No. Bot tokens are not supported.

## What does it send, and where?

`tdln` talks to Telegram. At most once a day it also asks GitHub whether there is a new release, and [you can turn that off](cli.md#release-notices). It has no telemetry. If you set `--ntp`, it also contacts that time server.

## Report a bug

[Search the open issues](https://github.com/beautifulrem/tdl-next/issues?q=is%3Aissue), and if yours is new, [open one](https://github.com/beautifulrem/tdl-next/issues/new/choose). Include:

- the output of `tdln version` and `tdln doctor`,
- the exact command and the full error message,
- the output of the same command with `--debug`.

Before you post, remove phone numbers, chat names, private links, and local paths. Never share session files, backups, or your data directory. Report [security problems](../SECURITY.md) privately.
