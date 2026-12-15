//! Coalesced inline progress rendering for `stderr` (`F27`): event state in `state`,
//! offscreen rendering in `render`, platform probes in `sys`, and the live draw loop
//! here.

mod jsonl;
mod render;
mod state;
mod sys;

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use tokio::sync::broadcast::error::RecvError;

use tdl_engine::EngineHandle;

use crate::output::OutputConfig;
use crate::style::Paint;

use render::format_buffer_lines_with;
pub use render::{
    InlineArea, InlineBuffer, clamp_inline_area, format_buffer_lines, render_inline_to_buffer,
};
pub use state::InlineProgressState;
use state::{LogKind, LogLine};
pub(crate) use sys::stderr_terminal_size;

/// Options controlling `F27` inline progress rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineRenderOptions {
    pub color: bool,
    pub debug: bool,
    pub disable_progress_ps: bool,
}

/// RAII cursor-hide guard for TTY inline progress on `stderr`: wraps the shared
/// terminal guard and adds the newline that lifts the final frame into scrollback.
struct InlineCursorGuard {
    tty_enabled: bool,
    cursor: Option<crate::term::CursorHideGuard>,
    drawn_lines: usize,
}

impl InlineCursorGuard {
    fn new(tty_enabled: bool) -> Self {
        Self {
            tty_enabled,
            cursor: None,
            drawn_lines: 0,
        }
    }

    fn ensure_cursor_hidden(&mut self) {
        if self.tty_enabled && self.cursor.is_none() {
            self.cursor = Some(crate::term::CursorHideGuard::new(true));
        }
    }

    fn finish(&mut self) {
        if self.drawn_lines > 0 {
            self.drawn_lines = 0;
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"\n");
            let _ = err.flush();
        }
        if let Some(cursor) = self.cursor.as_mut() {
            cursor.show();
        }
    }
}

impl Drop for InlineCursorGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Background inline progress consumer subscribed to `EngineHandle::subscribe()`.
#[derive(Debug)]
pub(crate) struct InlineProgressTask {
    tty_inline: bool,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

struct ProgressDisplay {
    state: InlineProgressState,
    opts: InlineRenderOptions,
    tty_inline: bool,
    jsonl: bool,
    paint: Paint,
    cursor: InlineCursorGuard,
    last_rendered: Vec<String>,
    log: Vec<LogLine>,
}

impl ProgressDisplay {
    fn apply(&mut self, event: tdl_engine::EngineEvent) {
        if self.jsonl {
            jsonl::apply(&mut self.state, event);
        } else if let Some(line) = self.state.apply_event(event, self.opts.debug) {
            emit(line, self.tty_inline, &mut self.log);
        }
    }

    fn draw(&mut self) {
        draw_or_flush(
            &self.state,
            &self.opts,
            &self.paint,
            &mut self.cursor,
            &mut self.last_rendered,
            &mut self.log,
        );
    }

    async fn resync(&mut self, engine: &EngineHandle) {
        let snap = engine.snapshot().await;
        if self.jsonl {
            self.state.replace_snapshot(snap.tasks, snap.pool);
            jsonl::resync(&self.state);
        } else {
            self.state.reconcile_snapshot(snap.tasks, snap.pool);
        }
    }

    fn drain(
        &mut self,
        rx: &mut tokio::sync::broadcast::Receiver<tdl_engine::EngineEvent>,
    ) -> bool {
        use tokio::sync::broadcast::error::TryRecvError;
        let mut lagged = false;
        loop {
            match rx.try_recv() {
                Ok(event) => self.apply(event),
                Err(TryRecvError::Lagged(_)) => lagged = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => return lagged,
            }
        }
    }
}

impl InlineProgressTask {
    pub(crate) fn spawn(
        engine: EngineHandle,
        output: OutputConfig,
        opts: InlineRenderOptions,
        jsonl: bool,
    ) -> Self {
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let tty_inline = !jsonl
            && io::stderr().is_terminal()
            && !output.term_dumb
            && crate::style::vt_supported();
        let rx = engine.subscribe();

        let join = tokio::spawn(async move {
            let mut rx = rx;
            let mut display = ProgressDisplay {
                state: InlineProgressState::default(),
                paint: Paint::new(opts.color),
                opts,
                tty_inline,
                jsonl,
                cursor: InlineCursorGuard::new(tty_inline),
                last_rendered: Vec::new(),
                log: Vec::new(),
            };
            let mut last_draw: Option<Instant> = None;
            let tick_dur = Duration::from_millis(100);
            let mut interval = tokio::time::interval(tick_dur);
            let mut dirty = false;
            let mut lagged = false;

            loop {
                tokio::select! {
                                    biased;
                                    _ = &mut stop_rx => {
                if display.drain(&mut rx) || lagged {
                display.resync(&engine).await;
                }
                                        break;
                                    }
                                    recv = rx.recv() => {
                                        match recv {
                                            Ok(ev) => {
                display.apply(ev);
                                                // Drain retained notices and completion logs before
                                                // reconciling, so an old event cannot revive an evicted row.
                                                if lagged && rx.is_empty() {
                display.resync(&engine).await;
                                                    lagged = false;
                                                }
                                                dirty = true;
                                                if tty_inline
                                                    && last_draw.is_none_or(|d| d.elapsed() >= tick_dur)
                                                {
                display.draw();
                                                    dirty = false;
                                                    last_draw = Some(Instant::now());
                                                }
                                            }
                                            Err(RecvError::Lagged(_)) => {
                                                if jsonl {
                                                    rx = rx.resubscribe();
                display.resync(&engine).await;
                                                } else {
                                                    lagged = true;
                                                }
                                                dirty = true;
                                            }
                Err(RecvError::Closed) => break,
                                        }
                                    }
                                    _ = interval.tick() => {
                display.state.frame=display.state.frame.wrapping_add(1);
                if tty_inline && (dirty || !display.state.tasks.is_empty() || !display.log.is_empty()) {
                display.draw();
                                            dirty = false;
                                            last_draw = Some(Instant::now());
                                        }
                                    }
                                }
            }
            display.state.settled = true;
            if tty_inline {
                display.draw();
            }
            display.cursor.finish();
        });

        Self {
            tty_inline,
            stop_tx: Some(stop_tx),
            join: Some(join),
        }
    }

    pub(crate) async fn finish(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for InlineProgressTask {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
            if self.tty_inline {
                crate::term::restore_cursor_if_hidden();
            }
        }
    }
}

fn draw_tty_frame(
    state: &InlineProgressState,
    opts: &InlineRenderOptions,
    paint: &Paint,
    guard: &mut InlineCursorGuard,
    last_rendered: &mut Vec<String>,
    log: &mut Vec<LogLine>,
) {
    let (cols, rows) = stderr_terminal_size();
    let area = clamp_inline_area(cols, rows);
    let buf = render_inline_to_buffer(state, area, opts);
    let lines = format_buffer_lines_with(&buf, paint);
    if &lines == last_rendered && log.is_empty() {
        return;
    }

    let mut out = String::new();
    let prev = guard.drawn_lines;
    if prev > 1 {
        out.push_str(&format!("\x1b[{}A\r", prev - 1));
    } else if prev == 1 {
        out.push('\r');
    }

    // Finished files scroll up above the live rows, so they stay in the terminal history.
    for line in log.drain(..) {
        out.push_str("\x1b[2K");
        out.push_str(&line.row(usize::from(area.width)).render(paint));
        out.push('\n');
    }
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("\x1b[2K");
        out.push_str(line);
    }
    out.push_str("\x1b[J");

    crate::connecting::retire();
    guard.ensure_cursor_hidden();
    let mut err = io::stderr().lock();
    let _ = err.write_all(out.as_bytes());
    let _ = err.flush();

    guard.drawn_lines = lines.len();
    *last_rendered = lines;
}

/// Draws the progress rows, or with no transfers yet just prints the queued log lines.
fn draw_or_flush(
    state: &InlineProgressState,
    opts: &InlineRenderOptions,
    paint: &Paint,
    guard: &mut InlineCursorGuard,
    last_rendered: &mut Vec<String>,
    log: &mut Vec<LogLine>,
) {
    if !state.tasks.is_empty() {
        draw_tty_frame(state, opts, paint, guard, last_rendered, log);
    } else if !log.is_empty() {
        let width = usize::from(stderr_terminal_size().0);
        for line in log.drain(..) {
            let _ = write_plain_stderr(&line.row(width).render(paint));
        }
    }
}

/// Prints `line` plainly when stderr is not a live terminal, or queues it to scroll up
/// above the progress rows. Debug notices stay in the progress footer on a terminal.
fn emit(line: LogLine, tty_inline: bool, log: &mut Vec<LogLine>) {
    if !tty_inline {
        let _ = write_plain_stderr(&line.plain());
    } else if line.kind != LogKind::Debug {
        log.push(line);
    }
}

fn write_plain_stderr(msg: &str) -> io::Result<()> {
    crate::connecting::retire();
    let mut err = io::stderr().lock();
    writeln!(err, "{msg}")?;
    err.flush()
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    #[test]
    fn non_windows_stderr_vt_supported_is_true() {
        assert!(crate::style::vt_supported());
    }
}
