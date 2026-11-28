# TDL Next Fullscreen TUI Manual (`crates/tdl-tui`)

Launch the fullscreen terminal UI with:

```sh
tdl tui [--view <transfers|queue|history|chats|network|accounts>] [--no-mouse] [--color <auto|mono|ansi16|ansi256|truecolor>]
```

`tdl tui` inherits global flags such as `-n/--ns`, `--proxy`, `--ntp`, and `--no-color`. If `stdin` or `stdout` is not a TTY, `tdl tui` exits immediately with `TuiError::NotATty` (exit code `2`), zero `stdout` output, and zero ANSI escape sequences.

---

## 1. Architecture & Crash-Safe Terminal Restoration

- **Non-Blocking Worker Loop (`worker.rs`)**: UI rendering and input handling stay synchronous on the main thread while `WorkerHandle` runs `EngineHandle`, `EngineEvent` subscriptions, and `WalReadPool` queries asynchronously in the background.
- **Raw-Mode Restoration (`terminal.rs`)**:
  - `TerminalGuard` enables raw mode, alternate screen, and optional mouse capture.
  - Installs a chained panic hook (`PANIC_HOOK_ONCE`) and restores cursor visibility, mouse capture, alternate screen, and raw mode on normal exit, `Drop`, or panic.
  - Handles OS signals cleanly: `SIGINT` exits `130` (`TuiExit::Interrupted { signal: 2 }`) and `SIGTERM` exits `143` (`TuiExit::Interrupted { signal: 15 }`).

---

## 2. Six Interactive Views

| Key | View | Data Source & Features |
|---|---|---|
| `1` | **Transfers** | Active tasks (`Resolving`, `Running`, `WaitingRateLimit`), throughput, ETA, active worker count, collapsible detail pane (shown automatically whenever active transfers are non-empty at `width >= 60 && height >= 12`, or toggled via `Enter` when empty), and `Gauge` progress bar |
| `2` | **Queue** | Persisted non-completed tasks in the active namespace (`WalReadPool`), color-coded states, retry attempt counts, and `last_error` |
| `3` | **History** | Completed/terminal `transfer_history` entries from SQLite (`history_limit = 200` default) |
| `4` | **Chats** | Lazy-loaded dialogs (`ChatsList`) + forum topics + media messages (`MediaList`). Selecting a chat and pressing `Enter` loads media lazily without blocking the UI |
| `5` | **Network** | Throughput `Sparkline` (`MAX_THROUGHPUT_SAMPLES = 60`, `width >= 30 && height >= 12`), `DcPoolTelemetry`, NTP offset, `DoctorReport` summary, per-DC lane counts (`[media_only]`), cooldowns, and rate-limit log (`MAX_RATE_LIMIT_EVENTS = 50`) |
| `6` | **Accounts** | Merged SQLite namespaces + `SecretStore` status, active `*` marker, engine/settings summary (`width >= 48 && height >= 14`), and interactive auth modals |

---

## 3. Keyboard & Mouse Controls (`crates/tdl-tui/src/input.rs`)

### Global Keybindings
| Key(s) | Action |
|---|---|
| `1` – `6` | Jump directly to view `1`–`6` |
| `Tab` / `BackTab` | Next / previous view |
| `j` / `Down`, `k` / `Up` | Move selection down / up |
| `h` / `Left`, `l` / `Right` | Switch pane focus in **Chats** view (`ChatsList` <-> `MediaList`) |
| `g` / `Home`, `G` / `End` | Jump to top / bottom of current list |
| `/` | Open incremental filter bar (`Enter` applies, `Esc` clears) |
| `Enter` | **Transfers/Queue**: toggle `show_transfer_detail` (rendered in the **Transfers** detail pane; **Queue** renders a single-pane list); **Chats**: load chat media (`ChatsList`) or queue download (`MediaList`); **Accounts**: switch active namespace |
| `p` / `r` / `x` | Pause / Resume / Cancel selected task |
| `d` | Download selected media message in **Chats** view |
| `R` | Refresh all views and metrics |
| `t` | Cycle color theme (`TrueColor` -> `Ansi256` -> `Ansi16` -> `Mono`) |
| `?` | Toggle help overlay (`Esc`/`?` closes overlay; `q` quits TUI) |
| `Esc` | Clear active filter or close transfer detail pane |
| `q` or `Ctrl+C` | Quit cleanly |

### Accounts View (`6`) Modals & Actions
| Key | Action |
|---|---|
| `c` | Open phone/SMS code login modal (`AuthModal::PhoneInput`) |
| `Q` | Start QR login modal (`AuthModal::QrLogin`) |
| `i` | Open Telegram Desktop `tdata` import modal (`Tab` switches path/passcode fields, `F2`/`?` inspects, `Enter` imports) |
| `L` | Log out of selected namespace |

### Mouse Controls
- **Left Click**: Click header tabs (`1`–`6`) to switch views, or click rows in primary/secondary panes via `RenderHitboxes`.
- **Scroll Wheel**: Scrolls selection up/down (`--no-mouse` disables mouse capture).

---

## 4. Color Modes, CJK/Unicode Width & Responsive Layout

### Color Detection (`TuiColorMode::detect_from_env`)
1. `NO_COLOR` non-empty (or `--no-color` / `--color mono`) -> `Mono` (zero `.fg`/`.bg` attributes in `TuiTheme::monochrome()`).
2. `TERM` in `{vt100, dumb, linux, ansi}` -> `Ansi16`.
3. `COLORTERM` contains `truecolor` or `24bit` -> `TrueColor`.
4. `TERM` contains `256color` -> `Ansi256`.
5. Fallback -> `Ansi16`.

### Unicode, CJK, ZWJ & Bidi Safety (`crates/tdl-tui/src/text.rs`)
- `sanitize_single_line` strips C0/C1 control characters and Unicode bidirectional formatting characters (`U+061C`, `U+200E`–`U+200F`, `U+202A`–`U+202E`, `U+2066`–`U+2069`) to prevent terminal UI spoofing.
- `truncate_to_width` and `pad_to_width` measure East Asian display width per UAX #29 grapheme cluster (`unicode-segmentation` + `unicode-width`) so multi-column CJK characters and ZWJ emoji sequences are never split mid-grapheme.

### Terminal Resize Breakpoints
- **Tiny terminals (`cols < 4` or `rows < 3`)**: Renders minimal view title without panicking or underflowing `Rect`.
- **Narrow terminals (`cols < 30`)**: Hides chrome/splits; **Chats** renders only the focused pane.
- **Compact Chats (`30 <= cols < 72`)**: Vertical split (`45%` chats / `55%` media); **`cols >= 72`**: Horizontal split (`42%` / `58%`).
- **Short terminals (`rows < 14`)**: Hides footer bar unless the filter bar is active.
