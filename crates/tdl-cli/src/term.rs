//! One terminal-restore mechanism for the CLI: a single panic hook that puts the
//! terminal back however it was left (raw mode, hidden cursor), plus the RAII guards
//! that register state with it. `progress` and `prompt` both build on these so a panic
//! can never strand the terminal no matter which of them was active.

use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::terminal;

static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INIT: Once = Once::new();

fn install_panic_hook() {
    PANIC_HOOK_INIT.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if RAW_ACTIVE.swap(false, Ordering::AcqRel) {
                let _ = terminal::disable_raw_mode();
            }
            if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
                let mut err = io::stderr().lock();
                let _ = crossterm::execute!(err, crossterm::cursor::Show);
                let _ = err.write_all(b"\n");
                let _ = err.flush();
            }
            prev(info);
        }));
    });
}

/// RAII guard that disables raw mode unconditionally on drop and panic.
pub(crate) struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    pub(crate) fn enter() -> std::io::Result<Self> {
        install_panic_hook();
        terminal::enable_raw_mode()?;
        RAW_ACTIVE.store(true, Ordering::Release);
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            RAW_ACTIVE.store(false, Ordering::Release);
            let _ = terminal::disable_raw_mode();
        }
    }
}

/// RAII guard that hides the terminal cursor on `stderr` and restores it on drop and panic.
#[derive(Debug)]
pub(crate) struct CursorHideGuard {
    active: bool,
}

impl CursorHideGuard {
    pub(crate) fn new(is_tty: bool) -> Self {
        if is_tty {
            install_panic_hook();
            CURSOR_HIDDEN.store(true, Ordering::Release);
            let mut err = io::stderr().lock();
            let _ = crossterm::execute!(err, crossterm::cursor::Hide);
            let _ = err.flush();
        }
        Self { active: is_tty }
    }

    /// Shows the cursor again; idempotent, and `Drop` calls it for anything left active.
    pub(crate) fn show(&mut self) {
        if self.active {
            self.active = false;
            CURSOR_HIDDEN.store(false, Ordering::Release);
            let mut err = io::stderr().lock();
            let _ = crossterm::execute!(err, crossterm::cursor::Show);
            let _ = err.flush();
        }
    }
}

impl Drop for CursorHideGuard {
    fn drop(&mut self) {
        self.show();
    }
}

/// Restores the cursor on `stderr` only if a [`CursorHideGuard`] actually hid it.
pub(crate) fn restore_cursor_if_hidden() {
    if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
        let mut err = io::stderr().lock();
        let _ = crossterm::execute!(err, crossterm::cursor::Show);
        let _ = err.flush();
    }
}
