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
            restore_raw_mode();
            if restore_cursor_if_hidden() {
                let _ = writeln!(io::stderr());
            }
            prev(info);
        }));
    });
}

/// RAII guard that disables raw mode unconditionally on drop and panic.
pub(crate) struct RawModeGuard(());

impl RawModeGuard {
    pub(crate) fn enter() -> std::io::Result<Self> {
        install_panic_hook();
        terminal::enable_raw_mode()?;
        RAW_ACTIVE.store(true, Ordering::Release);
        Ok(Self(()))
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        restore_raw_mode();
    }
}

fn restore_raw_mode() {
    if RAW_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = terminal::disable_raw_mode();
    }
}

/// RAII guard that hides the terminal cursor on `stderr` and restores it on drop and panic.
#[derive(Debug)]
pub(crate) struct CursorHideGuard(());

impl CursorHideGuard {
    pub(crate) fn new() -> Self {
        install_panic_hook();
        CURSOR_HIDDEN.store(true, Ordering::Release);
        let mut err = io::stderr().lock();
        let _ = crossterm::execute!(err, crossterm::cursor::Hide);
        Self(())
    }
}

impl Drop for CursorHideGuard {
    fn drop(&mut self) {
        restore_cursor_if_hidden();
    }
}

/// Returns whether a hidden cursor needed restoring.
pub(crate) fn restore_cursor_if_hidden() -> bool {
    let hidden = CURSOR_HIDDEN.swap(false, Ordering::AcqRel);
    if hidden {
        let mut err = io::stderr().lock();
        let _ = crossterm::execute!(err, crossterm::cursor::Show);
    }
    hidden
}
