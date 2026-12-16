use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::error::TuiError;

static PANIC_HOOK_ONCE: Once = Once::new();
static PANIC_RESTORE_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);

type Events = tokio::sync::mpsc::Receiver<io::Result<Event>>;

pub(super) struct InputThread(Option<std::thread::JoinHandle<()>>);

// A dead TTY can leave crossterm blocked in poll even when given a timeout.
// Detach only in that case, so terminal restoration cannot hang on exit.
const JOIN_LIMIT: Duration = Duration::from_millis(250);
const JOIN_POLL: Duration = Duration::from_millis(2);

impl InputThread {
    pub(super) fn start() -> io::Result<(Self, Events)> {
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        let handle = std::thread::Builder::new()
            .name("tdln-tui-input".into())
            .spawn(move || {
                while !tx.is_closed() {
                    let event = match crossterm::event::poll(Duration::from_millis(25)) {
                        Ok(false) => continue,
                        Ok(true) => crossterm::event::read(),
                        Err(err) => Err(err),
                    };
                    if event
                        .as_ref()
                        .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted)
                    {
                        continue;
                    }
                    let failed = event.is_err();
                    if tx.blocking_send(event).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok((Self(Some(handle)), rx))
    }

    fn try_join(&mut self, deadline: Instant) -> io::Result<bool> {
        let Some(handle) = self.0.take() else {
            return Ok(true);
        };
        if handle.is_finished() {
            handle
                .join()
                .map_err(|_| io::Error::other("TUI input thread panicked"))?;
        } else if Instant::now() < deadline {
            self.0 = Some(handle);
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) async fn join(mut self) -> io::Result<()> {
        let deadline = Instant::now() + JOIN_LIMIT;
        while !self.try_join(deadline)? {
            tokio::time::sleep(JOIN_POLL).await;
        }
        Ok(())
    }
}

impl Drop for InputThread {
    fn drop(&mut self) {
        let deadline = Instant::now() + JOIN_LIMIT;
        while let Ok(false) = self.try_join(deadline) {
            std::thread::sleep(JOIN_POLL);
        }
    }
}

/// Verifies that both stdin and stdout are attached to an interactive terminal.
pub fn ensure_tty() -> Result<(), TuiError> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        Ok(())
    } else {
        Err(TuiError::NotATty)
    }
}

/// Restores terminal state best-effort without returning errors (used in `Drop` and panic hook).
pub(crate) fn restore_terminal_best_effort(mouse_enabled: bool) {
    let mut stdout = io::stdout();
    if mouse_enabled {
        let _ = execute!(stdout, DisableMouseCapture);
    }
    let _ = execute!(
        stdout,
        DisableBracketedPaste,
        crossterm::cursor::Show,
        LeaveAlternateScreen
    );
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}

fn install_panic_hook_once() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if PANIC_RESTORE_ACTIVE.swap(false, Ordering::AcqRel) {
                let mouse = PANIC_MOUSE_ENABLED.load(Ordering::Acquire);
                restore_terminal_best_effort(mouse);
            }
            prev(info);
        }));
    });
}

/// Crash-safe RAII guard managing raw mode, alternate screen, bracketed paste, cursor
/// visibility, optional mouse capture, and chained panic-hook restoration.
#[derive(Debug)]
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<BufWriter<Stdout>>>,
    mouse_enabled: bool,
    active: bool,
}

impl TerminalGuard {
    /// Installs the chained panic hook, enters raw mode + alternate screen, hides cursor,
    /// optionally enables SGR mouse capture, and constructs the Ratatui [`Terminal`].
    pub fn enter(mouse_enabled: bool) -> Result<Self, TuiError> {
        install_panic_hook_once();
        enable_raw_mode()?;

        let terminal = (|| {
            let mut stdout = io::stdout();
            execute!(
                stdout,
                EnterAlternateScreen,
                EnableBracketedPaste,
                crossterm::cursor::Hide
            )?;
            if mouse_enabled {
                execute!(stdout, EnableMouseCapture)?;
            }
            stdout.flush()?;
            let writer = BufWriter::with_capacity(64 * 1024, stdout);
            Terminal::new(CrosstermBackend::new(writer))
        })()
        .inspect_err(|_| restore_terminal_best_effort(mouse_enabled))?;

        PANIC_MOUSE_ENABLED.store(mouse_enabled, Ordering::Release);
        PANIC_RESTORE_ACTIVE.store(true, Ordering::Release);

        Ok(Self {
            terminal,
            mouse_enabled,
            active: true,
        })
    }

    /// Mutable access to the underlying Ratatui [`Terminal`].
    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<BufWriter<Stdout>>> {
        &mut self.terminal
    }

    /// Explicitly restores the terminal if still active (idempotent with `Drop`).
    pub fn restore(&mut self) {
        if std::mem::take(&mut self.active) && PANIC_RESTORE_ACTIVE.swap(false, Ordering::AcqRel) {
            let _ = self.terminal.backend_mut().flush();
            restore_terminal_best_effort(self.mouse_enabled);
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}
