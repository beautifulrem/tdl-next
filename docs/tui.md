# Fullscreen TUI Guide

Launch the interactive terminal interface with:

```sh
tdl tui [--view <transfers|queue|history|chats|network|accounts>] [--no-mouse] [--color <auto|mono|ansi16|ansi256|truecolor>]
```

`tdl tui` honors global flags including `-n/--ns`, `--proxy`, `--ntp`, and `--no-color`. When invoked without an interactive TTY on `stdin`/`stdout`, it exits immediately with exit code `2` and emits zero ANSI escape codes.

---

## 1. Interactive Views (`1` – `6`)

| Key | View | Capabilities |
|---|---|---|
| `1` | **Transfers** | Live progress bars, per-item speed & ETA, active chunk worker counts, and a toggleable transfer detail inspector |
| `2` | **Queue** | Persisted non-terminal tasks in SQLite (`WalReadPool`) with state badges, retry counters, and last error diagnostics |
| `3` | **History** | Completed, canceled, and failed transfer history records (`200` most recent by default) |
| `4` | **Chats** | Dual-pane dialog & forum-topic browser (`ChatsList`) paired with lazy-loaded media messages (`MediaList`) for one-keystroke queuing (`d` / `Enter`) |
| `5` | **Network** | Real-time 60-sample throughput `Sparkline`, per-DC lane counts (`[media_only]` indicators), NTP clock offset, and rate-limit cooldown log |
| `6` | **Accounts** | Namespace switcher (`*` marks active namespace) with interactive modals for SMS code login, QR login, and Telegram Desktop `tdata` import |

---

## 2. Keyboard & Mouse Reference

### Navigation & Task Controls

| Key(s) | Action |
|---|---|
| `1` – `6` | Switch directly to view `1`–`6` |
| `Tab` / `Shift+Tab` | Cycle to next / previous view |
| `j` / `Down`, `k` / `Up` | Move selection down / up |
| `h` / `Left`, `l` / `Right` | Switch pane focus in **Chats** (`ChatsList` <-> `MediaList`) |
| `g` / `Home`, `G` / `End` | Jump to first / last row |
| `/` | Filter current list incrementally (`Enter` applies, `Esc` clears) |
| `Enter` | Toggle detail pane (**Transfers**), load chat media (**Chats** left pane), queue media download (**Chats** right pane), or activate namespace (**Accounts**) |
| `p` / `r` / `x` | Pause / Resume / Cancel selected transfer |
| `d` | Queue download for selected media message in **Chats** |
| `R` | Refresh dialogs, queue snapshots, and network telemetry |
| `t` | Cycle color mode (`TrueColor` -> `Ansi256` -> `Ansi16` -> `Mono`) |
| `?` | Toggle keyboard shortcut help overlay |
| `Esc` | Clear filter or close modal / detail pane |
| `q` or `Ctrl+C` | Exit cleanly |

### Account Modals (View `6`)

| Key | Action |
|---|---|
| `c` | Authenticate via phone number + login code (+ 2FA SRP password if enabled) |
| `Q` | Authenticate via live QR login token |
| `i` | Import local Telegram Desktop `tdata` directory (`Tab` switches path/passcode inputs) |
| `L` | Log out of selected namespace |

### Mouse Support

- **Left Click**: Switch views via top tab bar or select rows in primary/secondary panes.
- **Scroll Wheel**: Scroll lists up/down (pass `--no-mouse` to disable mouse capture for native terminal text selection).

---

## 3. Terminal Safety, Color Adaptation & Unicode Handling

- **Non-Blocking UI Loop**: Rendering and input run on a dedicated UI loop while all MTProto RPCs, transfers, and SQLite queries execute on a background `WorkerHandle` (median render time `0.15 ms/frame`).
- **Crash-Safe Raw-Mode Recovery**: `TerminalGuard` restores alternate screen, mouse capture, cursor visibility, and raw mode on normal exit, `SIGINT` (`130`), `SIGTERM` (`143`), and panics.
- **Automatic Color Degradation**: Respects `NO_COLOR` (`Mono` mode with zero `.fg`/`.bg` color attributes), `COLORTERM=truecolor`, `256color`, and 16-color terminals.
- **CJK, ZWJ & Bidi Safety**: Measures UAX #29 grapheme display widths (`unicode-segmentation` + `unicode-width`) so CJK characters and multi-codepoint emoji never split mid-cell, and strips Unicode bidirectional override characters to prevent filename spoofing.
