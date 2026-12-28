# Fullscreen TUI

**English** · [简体中文](zh/tui.md)

`tdln tui` opens a fullscreen interface where you can watch transfers, browse chats, download files, and manage accounts.

![A tour of the TUI: queueing downloads from Chats, live Transfers, the Network chart, Accounts, History, and the keyboard help](assets/demo/tui.gif)

- [Start it](#start-it)
- [The screen](#the-screen)
- [Views](#views)
- [Download from a chat](#download-from-a-chat)
- [Search a chat](#search-a-chat)
- [Manage transfers](#manage-transfers)
- [Manage accounts](#manage-accounts)
- [New releases](#new-releases)
- [Keys](#keys)
- [Colors and animation](#colors-and-animation)

## Start it

```sh
tdln tui
tdln tui --view chats
tdln -n work tui
```

You do not need to be signed in: you can [sign in from the TUI](#manage-accounts). The options are listed in the [CLI reference](cli.md#tdln-tui).

Press `1` to `6` to switch views, `?` for all keys, and `q` to quit. The mouse works too: click tabs and rows, and scroll lists. To select text with the mouse, start with `--no-mouse`.

## The screen

- **Top:** the six views, the total transfer speed, and the active account. A narrow terminal shows only the current view.
- **Bottom:** the keys that work in the current view. Errors also appear here and stay until something replaces them.

Every list marks the state of a transfer with a symbol:

| Symbol | State |
|---|---|
| spinner | Running |
| `○` | Queued |
| `‖` | Paused |
| `◷` | Waiting because of a rate limit |
| `✓` | Finished |
| `✗` | Failed |
| `⊘` | Canceled |

## Views

| Key | View | Shows |
|---|---|---|
| `1` | Transfers | Running transfers with progress, size, speed, and time left. `Enter` opens or closes the details. |
| `2` | Queue | Saved transfers with their state, progress, retries, and last error. |
| `3` | History | The last 200 finished, failed, or canceled transfers. `Took` is the time of the last run, including rate-limit waits. |
| `4` | Chats | Your chats on the left, and their topics and files on the right. |
| `5` | Network | Current and peak speed, connections per data center, rate-limit waits, clock offset, proxy, and storage. |
| `6` | Accounts | Your accounts. `●` marks the active one. `profile` marks an account without its sign-in. |

![Transfers view with two running downloads and the details panel](assets/demo/transfers.png)

![Network view with the speed chart above the connections](assets/demo/network.png)

The speed chart has one dot for every 100 ms, with the newest on the right.

## Download from a chat

![Chats view with the file list in focus](assets/demo/chats.png)

1. Press `4`, select a chat, and press `Enter`.
2. Press `l` or `→` to move to the file list.
3. Select a file and press `d` or `Enter`.

Files go to `downloads` in the folder where you started `tdln`. Choose another folder with `--dir` or `TDLN_DOWNLOAD_DIR`. The TUI never replaces an existing file, even when it resumes a download that was started with `--overwrite`.

Older files load as you scroll down, up to 50 messages at a time. The status line shows how many messages were checked, including those without files. If loading fails, press `↓` at the end of the list to try again. `R` starts over with the newest messages.

## Search a chat

1. In the file list, press `/`.
2. Type part of a file name, or a message ID such as `#1234`. The files that are already loaded are filtered as you type.
3. Press `Enter` to search older messages too. The search stops when the screen is full. Scroll down for more.

`Esc` clears the search. The chat list has its own `/` filter.

## Manage transfers

In Transfers or Queue, select a transfer:

- `p` pauses it.
- `r` in Queue resumes a download. To resume an upload or a forward, run the original `tdln up` or `tdln fwd` command again.
- `x` cancels it. If you cancel a download, its unfinished file is deleted.

If a transfer is running in another `tdln` process, control it there. When you start it again with `--restart`, the TUI shows the new run even if it has the same transfer ID.

## Manage accounts

Press `6` to see your accounts. You can use `c`, `Q`, or `i` from any view. If you are signed in, enter a new namespace to add another account. If the active profile has no saved credentials, the TUI asks before deleting its local data and starting sign-in. Press `Esc` to cancel or `y` to confirm deletion. This clears the local profile and its tasks, leaving the saved serve token intact. Finish or pause transfers before adding an account or clearing a profile. A busy account keeps its current session and transfer controls. If the TUI cannot verify the profile, refresh the list and confirm again. If the session changes or the TUI asks you to reopen the account, press `Enter`. Sign-in starts only after the refreshed list confirms that the account is still available.

| Key | Action |
|---|---|
| `Enter` | Switch to the selected account. |
| `c` | Sign in with a phone number and code, and your two-step verification password if you have one. |
| `Q` | Sign in with a QR code. The TUI notices the scan after a few seconds. `Enter` checks right away. |
| `i` | Import an account from Telegram Desktop. `Tab` switches between path and passcode, `F2` lists the accounts found there, `↑` and `↓` select one, and `Enter` imports it. |
| `L` | Sign out of the selected account and delete its local data. Press `y` to confirm. |
| `Esc` | Close the dialog. |

If another `tdln` process replaces or removes the account that is open, the TUI shows **Session changed**. Press `Enter` to load it again, or `q` to quit.

## New releases

A line above the footer tells you when a new stable release is out:

- `u` opens the update dialog. If you installed `tdln` from an archive or with the script, `Enter` installs the update while your transfers continue. Restart `tdln` to use it. Otherwise, the dialog shows the update command of your package manager.
- `s` in the dialog skips this release. Wait for the confirmation in the footer before you quit.
- `U` hides the line until the next start.

The [rules for release notices](cli.md#release-notices) apply here too, including how to turn them off. In a terminal with fewer than 14 rows, the line is hidden, but `u` still works.

## Keys

| Key | Action |
|---|---|
| `1`–`6`, `Tab`, `Shift+Tab` | Switch views. |
| `j` or `↓`, `k` or `↑` | Move the selection. |
| `g` or `Home`, `G` or `End` | Go to the first or last loaded row. |
| `PageUp`, `PageDown` | Move by one screen in Chats. |
| `h` or `←`, `l` or `→` | Move between the two lists in Chats. |
| `Enter` | Open the details, a chat, or an account, or download a file. |
| `d` | Download the selected file in Chats. |
| `/` | Filter the list. `Enter` keeps the filter, and `Esc` clears it. |
| `p`, `r`, `x` | Pause, resume, or cancel a transfer. |
| `R` | Refresh the view. In Network, run the checks again. |
| `c`, `Q`, `i`, `L` | [Manage accounts](#manage-accounts). |
| `u`, `U` | Open the update dialog, or hide the update line. |
| `t` | Switch between color and monochrome. |
| `?` | Show or hide the help. |
| `q`, `Ctrl+C` | Quit. |

## Colors and animation

The TUI uses the colors of your terminal theme and never changes the background. If `COLORTERM` is `truecolor` or `24bit`, borders, bars, and charts get a color gradient. `NO_COLOR` or `--color mono` removes all color.

`--no-animation` turns off the startup banner and every other effect. You can also press any key to skip the banner.

`tdln` restores the terminal when it quits, also after a crash or a signal.
