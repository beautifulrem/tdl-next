# Fullscreen TUI

`tdl tui` opens a fullscreen terminal interface for watching transfers, browsing chats, queueing downloads and managing accounts. This page describes its views, keys and terminal behavior.

## Starting the TUI

```sh
tdl tui
```

`tdl tui` requires the `tui` Cargo feature on `tdl-cli` (enabled by default).

| Option | Default | Description |
|---|---|---|
| `--view <VIEW>` | `transfers` | Starting view: `transfers`, `queue`, `history`, `chats`, `network` or `accounts`. |
| `--no-mouse` | | Disable mouse capture, so the terminal's own text selection works. |
| `--color <MODE>` | `auto` | `auto`, `mono`, `ansi16`, `ansi256` or `truecolor`. |

Global options such as `-n`/`--ns` and `--proxy` apply as usual. For example, `tdl -n work tui --view chats` opens the Chats view for the `work` namespace.

The TUI needs an interactive terminal on both stdin and stdout. If either is redirected, `tdl tui` exits with code `2` without drawing anything.

## Views

Press `1` to `6` to switch views, or `Tab` and `Shift+Tab` to cycle through them.

| Key | View | Shows |
|---|---|---|
| `1` | Transfers | Active transfers with progress, speed, ETA and worker count. `Enter` opens a detail pane for the selected transfer. |
| `2` | Queue | Saved, unfinished tasks with their state, progress, attempt count and last error. |
| `3` | History | The 200 most recent finished transfers, whether completed, failed or canceled. |
| `4` | Chats | Your chats on the left and the selected chat's topics and media messages on the right. |
| `5` | Network | Recent throughput, connections per data center, NTP clock offset, proxy and storage status, and rate-limit cooldowns. |
| `6` | Accounts | Your namespaces, with `*` marking the active one, plus login and logout actions. |

### Downloading from the Chats view

1. Press `4` to open Chats.
2. Select a chat with `j`/`k` and press `Enter` to load its media messages.
3. Press `l` (or `Right`) to move to the media list and select a message.
4. Press `d` or `Enter` to queue the download. Follow its progress in Transfers (`1`).

### Managing accounts

In the Accounts view (`6`), select a namespace and press `Enter` to make it active. The other views then show that namespace's data.

| Key | Action |
|---|---|
| `c` | Log in with a phone number and login code, and a 2FA password if one is set. |
| `Q` | Log in with a QR code. Press `Enter` in the dialog to check whether the login completed. |
| `i` | Import an account from Telegram Desktop. See below. |
| `L` | Log out of the selected namespace. |

In the Telegram Desktop import dialog:

| Key | Action |
|---|---|
| `Tab` | Switch between the path and passcode fields. Leave the path empty to use the default location. |
| `F2` or `?` | Inspect the `tdata` directory and list its accounts. |
| `Up` / `Down` | Choose an account from the list. |
| `Enter` | Import the selected account. |
| `Esc` | Close the dialog. |

`Esc` closes any login dialog.

## Keys

| Key | Action |
|---|---|
| `1` to `6` | Switch to that view. |
| `Tab` / `Shift+Tab` | Next / previous view. |
| `j` or `Down`, `k` or `Up` | Move the selection. |
| `h` or `Left`, `l` or `Right` | In Chats, move between the chat list and the media list. |
| `g` or `Home`, `G` or `End` | Jump to the first / last row. |
| `/` | Filter the current list as you type. `Enter` keeps the filter, `Esc` clears it. |
| `Enter` | Transfers and Queue: toggle the detail pane. Chats: load a chat, or queue the selected media. Accounts: switch to the selected namespace. |
| `p` / `r` / `x` | Pause / resume / cancel the selected task in Transfers or Queue. |
| `d` | In Chats, queue a download of the selected media message. |
| `R` | Refresh transfers, queue, history and accounts now. These also refresh automatically about once a second, as does the Network view while it is open. |
| `t` | Cycle the color mode: truecolor, 256 colors, 16 colors, monochrome. |
| `?` | Show or hide the key help. |
| `Esc` | Clear the filter, close the detail pane, or close the help. |
| `q` or `Ctrl+C` | Quit. |

With the mouse you can click the tabs at the top to switch views, click a row to select it, and use the scroll wheel to move through lists. Pass `--no-mouse` to turn this off.

## Colors

With `--color auto`, the TUI picks a color mode from the environment:

| Environment | Mode |
|---|---|
| `NO_COLOR` set to a non-empty value | Monochrome |
| `TERM` is `vt100`, `dumb`, `linux` or `ansi` | 16 colors |
| `COLORTERM` contains `truecolor` or `24bit` | Truecolor |
| `TERM` contains `256color` | 256 colors |
| Anything else | 16 colors |

To force a mode, pass `--color`, or press `t` while the TUI is running.

## Terminal behavior

- The TUI uses the terminal's alternate screen. It restores the screen, cursor and mouse settings when you quit, when it receives `SIGINT` or `SIGTERM` (exiting with `130` or `143`), and if it crashes.
- Network requests, transfers and database queries run in the background, so the interface stays responsive while they are in progress.
- Text is measured by UAX #29 grapheme display width via shared `tdl-core::text` (`unicode-segmentation` + `unicode-width`, re-exported by `tdl-tui::text`), so CJK characters and emoji are never cut in half. Unicode direction-override characters are removed from names to prevent spoofed filenames.

## See also

- [CLI reference](cli.md)
- [Quickstart](quickstart.md)
- [Architecture](architecture.md)
