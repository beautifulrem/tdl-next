# Fullscreen TUI

**English** · [简体中文](zh/tui.md)

`tdln tui` launches an interactive six-view terminal UI for monitoring transfers, browsing chat media, inspecting DC pools, and switching accounts.

![tdln tui: startup banner, queueing downloads from Chats, live Transfers, the Network chart, Accounts, History, and the keyboard overlay](assets/demo/tui.gif)

## Launching

```sh
tdln tui
tdln -n work tui --view chats --color mono
```

Requires an interactive terminal on both `stdin` and `stdout` (exits with code `2` if redirected) and the default `tui` Cargo feature on `tdl-cli`.

| Option | Default | Description |
|---|---|---|
| `--view <VIEW>` | `transfers` | Initial view: `transfers`, `queue`, `history`, `chats`, `network`, or `accounts`. |
| `--no-mouse` | | Disable mouse capture so native terminal selection stays active. |
| `-d`, `--dir <DIR>` | `downloads` | Where downloads queued from Chats land, relative to the current directory unless absolute. Also read from `TDLN_DOWNLOAD_DIR`. |
| `--no-animation` | | Skip the startup banner and other motion. |
| `--color <MODE>` | `auto` | `color`, `mono`, or `auto` (`mono` when `NO_COLOR` is set). `ansi16`, `ansi256`, and `truecolor` are accepted as aliases for `color`. |

## Startup banner

On terminals at least 60×14, `tdln tui` opens with a 1.6-second banner while the first data loads. The TDL-NEXT letters start as dim noise. A laser then crosses them, forging each column white-hot and throwing sparks. A light band sweeps over the finished word as the Telegram-blue-to-Rust-orange gradient settles, and the screen dissolves into the UI. Any key or click skips it and still does its job. `--no-animation` turns it off.

## Motion and light

- **View switch:** a scanline sweeps down the new view, decrypting it row by row, while a light band crosses the header wordmark.
- **Toasts:** confirmations and errors type themselves in.
- **Queue drained:** fireworks burst over empty space when the last running transfer finishes.
- **Empty views:** a slow plasma texture keeps drifting behind the message.
- **Truecolor terminals:** focused borders, keys, the active tab, and progress bars share one blue-to-orange gradient across the screen (progress bars take a lighter tone of it, so they stand out from the borders), and the Network throughput chart takes the same gradient.

Effects draw only into blank cells and never paint backgrounds. They run on their own 33 ms frame clock and stop when finished, so an idle screen costs nothing. `--no-animation` turns all motion off.

## Layout

- The header lists the six views (led by a gradient TDL-NEXT wordmark from 112 columns), the combined transfer speed, and the active namespace. Narrow terminals keep only the current view's name, then drop the speed.
- The footer shows the keys that act on the current view, with `? help` on the right. Confirmations replace the hints for about five seconds and errors stay until replaced; a kept `/` filter stays visible beside them.
- Neighboring panels (a list and its Details, the two Chats panes, Throughput and Connections) share one rounded frame joined with `├ ┤ ┬ ┴`, and content sits one column in from every border. Every border carries the accent (the brand gradient on truecolor terminals), so a list and the panel stacked under it read as one evenly lit frame. The two Chats panes show which one has focus: its outline is lit, and on truecolor terminals the other pane's border fades from that brightness at the shared joint to nearly dark far away (elsewhere it is dimmed).
- Lists share one layout: a dim column header, a state glyph (spinner while running, `○` queued, `‖` paused, `◷` waiting on a rate limit, `✓` done, `✗` failed, `⊘` canceled), and reverse-video selection.

## Views

Press `1`–`6` or `Tab` / `Shift+Tab` (or click the header tabs) to switch views:

| Key | View | Contents |
|---|---|---|
| `1` | **Transfers** | Live transfers with progress bar, size, speed, and ETA; `Enter` toggles the Details panel (bytes done, workers). |
| `2` | **Queue** | Persisted tasks in creation order with state, progress, retry count, and last error. |
| `3` | **History** | Up to 200 recent completed, failed, or canceled transfers. `Took` measures the most recent run, including rate-limit waits. Resuming or restarting a transfer starts a new timer. |
| `4` | **Chats** | Split pane: accessible dialogs on the left (`h`/`Left`) and forum topics/media messages on the right (`l`/`Right`). |
| `5` | **Network** | Throughput trace (one dot per 100 ms sample) with current and peak speed, connection pool, clock offset, proxy, storage, per-DC lanes, and flood-wait cooldowns. |
| `6` | **Accounts** | Stored namespaces (`profile` means saved details without credentials, `●` marks active), account switching (`Enter`), login modals (`c`, `Q`, `i`), and logout (`L`). |

![Transfers view with two running downloads and the Details panel](assets/demo/transfers.png)

### Queueing downloads from Chats (`4`)

![Chats view with the media pane focused](assets/demo/chats.png)

1. Select a dialog with `j`/`k` and press `Enter` to load its media list.
2. Press `l` (or `Right`) to focus the media pane, select a message, and press `d` or `Enter` to start the download. Files land in `downloads/` under the working directory, the same default as `tdln dl`; pick another folder with `--dir` or `TDLN_DOWNLOAD_DIR`.

**Browse older files.** In either pane, `PageUp` and `PageDown` move one screen at a time. In the media pane, scroll down with the wheel, `j` or `↓` to load older messages automatically. Each request reads up to 50 messages. The status line shows how many messages were checked, including those without files. The list stays usable while loading. If a request fails, press `↓` at the bottom to retry. `R` reloads from the newest messages.

**Search across pages.** Press `/` in the media pane and type a filename fragment or message ID such as `#1234`. Typing filters loaded files. Press `Enter` to continue through older history until there are enough matches for a screen or the history ends. Scroll down for more matches. `Esc` clears the search and stops requesting pages. A page already in flight can still arrive.

### Managing accounts (`6`)

`c`, `Q` and `i` work from every view: they open the Accounts view with the sign-in flow ready.

Pressing `Enter` on a namespace rebinds the background transfer engine to that account and refreshes all views cleanly without leaking dialogs from the previous namespace.

If another process replaces or removes the open session, the TUI clears the account view and shows **Session changed**. Press `Enter` to reopen the current namespace from storage, or `q` to quit. Pending responses from the old account are discarded.

| Key | Action |
|---|---|
| `Enter` | Switch active namespace. |
| `c` | Sign in with phone number, SMS/app code, and optional 2FA password. |
| `Q` | Sign in via QR code (`Enter` polls token status). |
| `i` | Import Telegram Desktop `tdata` (`Tab` toggles path/passcode, `F2` inspects accounts, `Up`/`Down` selects, `Enter` imports). After inspection, import uses that directory and verifies the selected account again. |
| `L` | Ask for confirmation, then log out of the selected visible namespace and purge local credentials (`y` confirms; any other key cancels). If the filter hides every account, `L` does nothing. If the session changed after the row was displayed, review the refreshed account list and confirm again. |
| `Esc` | Dismiss any active modal. |

### Network (`5`)

The throughput chart is a photon trace: a one-dot braille curve with one dot column per 100 ms sample, newest on the right, where the live dot burns a little brighter. A sparse afterglow of particles fades out below the curve and the rest of the panel stays empty. The curve takes the frame's gradient across the screen, and idle stretches show a faint dotted baseline.

![Network view with the throughput chart above the connection pool](assets/demo/network.png)

## New releases

When the TUI starts it looks for a newer stable release in the background, at most once a day like the CLI's [release notices](cli.md#release-notices). When one is out, a banner row above the footer reads `↑ tdln X.Y.Z is available · you have A.B.C`:

- `u` opens the **Update tdln** dialog. For a release-archive install, `Enter` downloads, verifies, and installs that release while transfers keep running. The banner then reads `✓ tdln X.Y.Z installed · restart tdln to use it`. A copy installed by npm, Cargo, Homebrew, or a similar tool shows that tool's update command. `Esc` closes the dialog.
- Press `s` in the dialog to skip that release. Wait for the footer to confirm the choice before quitting. If saving fails, press `u` to reopen the offer and try again.
- `U` hides the banner for this session.

Terminals shorter than 14 rows skip the banner row; `u` still opens the dialog. `TDLN_NO_UPDATE_CHECK`, `CI`, and `tdln update --notify off` turn the check off, and container images never show it. Without a release on offer the screen is unchanged.

## Keyboard & mouse reference

| Key | Action |
|---|---|
| `1`–`6`, `Tab` / `Shift+Tab` | Jump or cycle between views. |
| `j` / `Down`, `k` / `Up` | Move selection (mouse wheel also scrolls). |
| `g` / `Home`, `G` / `End` | Jump to the first or last loaded row. |
| `PageUp` / `PageDown` | Move one screen in the focused Chats pane. |
| `/` | Filter the active list as you type. In Chats, the dialog list and media list have separate filters. Search media by filename or message ID. `Enter` keeps the active filter, `Esc` clears it, and switching views clears both. |
| `p` / `x` | Pause or cancel the selected task in Transfers or Queue. Canceling a download removes its `.part` file. Control a task running in another process from that process. |
| `r` | Resume an ordinary download from Queue. For a saved file with sync pending, retry sync and verify the file without overwriting it. A directory sync warning after completion means the file was verified and synced, but a power loss can still cause its name to disappear. For a checked download, follow the [CLI recovery steps](cli.md#checking-a-saved-plan) to review and resume with `tdln dl --expect-plan FILE`. For interrupted checked `up --rm` cleanup, [review a fresh cleanup plan](cli.md#recovering-upload-cleanup). Forward retries can send duplicates. [Check the destination](cli.md#handling-errors-and-partial-results) and preview only the remaining sources. Use `--single` for individual album members. |
| `R` | Refresh the focused chat list or media pane in Chats, rerun diagnostics in Network, or refresh tasks, history and accounts in the other views. Tasks and history refresh about once per second, as do metrics while Network is open. |
| `t` | Toggle between color and mono. |
| `u` / `U` | Open the update dialog / hide the update banner (while a [new release](#new-releases) is offered). |
| `?` | Toggle the Keyboard overlay. |
| `q` / `Ctrl+C` | Quit cleanly. |

## Color & terminal safety

- Color mode uses the terminal's named ANSI colors and never paints a background, so the UI follows your dark or light terminal theme. Secondary text is dimmed rather than gray. `NO_COLOR` switches `--color auto` to `mono`, which keeps bold, dim, and reverse video but emits no color codes. When `COLORTERM` is `truecolor` or `24bit`, the brand gradient (banner, progress bars) uses 24-bit color; otherwise it falls back to cyan, blue, magenta, and red.
- Alternate screen, raw mode, cursor visibility, and mouse capture are restored by RAII drop guards, panic hooks, and `SIGHUP`/`SIGINT`/`SIGTERM` handlers (`129`/`130`/`143`).
- Display widths use UAX #29 grapheme segmentation (`tdl-core::text`) so CJK characters and ZWJ emoji never tear borders, and Unicode bidi overrides are stripped.
