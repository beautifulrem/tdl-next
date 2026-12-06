use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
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
    active: AtomicBool,
}

impl TerminalGuard {
    /// Installs the chained panic hook, enters raw mode + alternate screen, hides cursor,
    /// optionally enables SGR mouse capture, and constructs the Ratatui [`Terminal`].
    pub fn enter(mouse_enabled: bool) -> Result<Self, TuiError> {
        install_panic_hook_once();
        enable_raw_mode()?;

        let mut stdout = io::stdout();
        let setup_res = (|| -> io::Result<()> {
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
            Ok(())
        })();

        if let Err(err) = setup_res {
            restore_terminal_best_effort(mouse_enabled);
            return Err(TuiError::Io(err));
        }

        let writer = BufWriter::with_capacity(64 * 1024, io::stdout());
        let terminal = match Terminal::new(CrosstermBackend::new(writer)) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_best_effort(mouse_enabled);
                return Err(TuiError::Io(err));
            }
        };

        PANIC_MOUSE_ENABLED.store(mouse_enabled, Ordering::Release);
        PANIC_RESTORE_ACTIVE.store(true, Ordering::Release);

        Ok(Self {
            terminal,
            mouse_enabled,
            active: AtomicBool::new(true),
        })
    }

    /// Mutable access to the underlying Ratatui [`Terminal`].
    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<BufWriter<Stdout>>> {
        &mut self.terminal
    }

    /// Explicitly restores the terminal if still active (idempotent with `Drop`).
    pub fn restore(&mut self) {
        if self.active.swap(false, Ordering::AcqRel)
            && PANIC_RESTORE_ACTIVE.swap(false, Ordering::AcqRel)
        {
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
