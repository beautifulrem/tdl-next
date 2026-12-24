# Quickstart

**English** · [简体中文](zh/quickstart.md)

This tutorial takes about five minutes. You sign in, download one message, and then download every video from the recent history of a chat. You need a Telegram account, your phone, and [`tdln` installed](installation.md).

## 1. Check the installation

```sh
tdln version
```

If the shell cannot find `tdln`, open a new terminal window so that it reads the updated `PATH`.

## 2. Sign in

```sh
tdln login -T qr
```

`tdln` draws a QR code. On your phone, open Telegram, go to **Settings → Devices → Link Desktop Device**, and scan it. If your account has a two-step verification password, `tdln` asks for it next.

No phone at hand? Use `tdln login -T code` to get a login code in Telegram, or `tdln login -T desktop` to [import an account from Telegram Desktop](guide.md#sign-in).

Confirm that you are signed in:

```sh
tdln account ls
```

```text
NAMESPACE        APP        USER_ID        USERNAME         HOME_DC
--------------------------------------------------------------------
default          builtin    1001           alex_demo        1
```

If `tdln` keeps saying that it is connecting to Telegram, your network may need a proxy. See [Cannot connect to Telegram](troubleshooting.md#cannot-connect-to-telegram).

## 3. Download one message

Messages in channels and groups have links. In a Telegram app, right-click or long-press a message and choose the option that copies its link. This one is a short video from Telegram's own channel:

```sh
tdln dl -u https://t.me/telegram/459
```

A progress bar shows the speed and the time left. The command ends with a one-line summary, and the file is in the `downloads` folder of your current directory. Its name starts with the chat ID and the message ID, so two files with the same name do not collide.

Run the same command again. It refuses to touch the finished file:

```text
error: … already exists; pass --skip-same to skip matching files or --overwrite to replace it
```

Add `--skip-same` whenever you expect to run a command more than once.

## 4. Find a chat

```sh
tdln chat ls
```

```text
ID           Type     VisibleName          Username             Target               Topics
2001         channel  Wallpapers 4K        walls                -1000000002001       -
2002         channel  Lecture Recordings   lectures             -1000000002002       -
2004         group    Team Files           team_files           -1000000002004       -
```

Use the `Target` column wherever a command asks for a chat. A public `@username` works too.

## 5. Download from a chat's history

First export a list of recent messages that contain media. This saves only the list, not the files:

```sh
tdln chat export -c @telegram -T last -i 200 -o telegram.json
```

Next, preview what a download would do:

```sh
tdln dl -f telegram.json --mime video/ --dry-run
```

If the list looks right, start the real download:

```sh
tdln dl -f telegram.json --mime video/ --skip-same
```

Press `Ctrl+C` partway through, then run the command again. Finished files are skipped, and unfinished ones continue where they stopped.

## Next steps

- Browse chats and pick files on screen: run `tdln tui`, or read about the [fullscreen TUI](tui.md).
- Upload, forward, stream, or use several accounts: [user guide](guide.md).
- Choose which files to download and how to name them: [filters and file names](filtering-and-templates.md).
- Run `tdln` from a script: [automation](automation.md).
