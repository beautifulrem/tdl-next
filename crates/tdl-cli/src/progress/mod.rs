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
    cursor: Option<crate::term::CursorHideGuard>,
    last_rendered: Vec<String>,
    log: Vec<LogLine>,
}

impl Drop for ProgressDisplay {
    fn drop(&mut self) {
        // Lift the final frame into scrollback before the guard restores the cursor.
        if !self.last_rendered.is_empty() {
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"\n");
            let _ = err.flush();
        }
    }
}

/// Only grow the terminal area for new rows. Cursor Next Line reuses
/// existing rows without scrolling. Always end on the last line of text
/// so the erase below the frame preserves that line.
fn append_live_rows(out: &mut String, previous: &[String], lines: &[String]) {
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            if idx < previous.len() {
                out.push_str("\x1b[1E");
            } else {
                out.push('\n');
            }
        }
        if idx + 1 < lines.len() && previous.get(idx) == Some(line) {
            continue;
        }
        out.push_str("\x1b[2K");
        out.push_str(line);
    }
    out.push_str("\x1b[J");
}

impl ProgressDisplay {
    fn apply(&mut self, event: tdl_engine::EngineEvent) {
        if self.jsonl {
            jsonl::apply(&mut self.state, event);
        } else if let Some(line) = self.state.apply_event(event, self.opts.debug) {
            if !self.tty_inline {
                let _ = write_plain_stderr(&line.plain());
            } else if line.kind != LogKind::Debug {
                self.log.push(line);
            }
        }
    }

    fn draw(&mut self) {
        if !self.tty_inline {
            return;
        }
        if self.state.tasks.is_empty() {
            if !self.log.is_empty() {
                let width = usize::from(stderr_terminal_size().0);
                for line in self.log.drain(..) {
                    let _ = write_plain_stderr(&line.row(width).render(&self.paint));
                }
            }
            return;
        }
        let (cols, rows) = stderr_terminal_size();
        let area = clamp_inline_area(cols, rows);
        let buf = render_inline_to_buffer(&self.state, area, &self.opts);
        let lines = format_buffer_lines_with(&buf, &self.paint);
        if lines == self.last_rendered && self.log.is_empty() {
            return;
        }

        let mut out = String::new();
        let prev = self.last_rendered.len().min(usize::from(rows.max(1)));
        if prev > 1 {
            out.push_str(&format!("\x1b[{}A\r", prev - 1));
        } else if prev == 1 {
            out.push('\r');
        }

        // Each finished file consumes one of the old live rows before
        // scrolling into history. Reuse only the rows left below the log.
        let retained = self
            .last_rendered
            .get(self.log.len()..prev)
            .unwrap_or_default();
        for line in self.log.drain(..) {
            out.push_str("\x1b[2K");
            out.push_str(&line.row(usize::from(area.width)).render(&self.paint));
            out.push('\n');
        }
        append_live_rows(&mut out, retained, &lines);

        crate::connecting::retire();
        self.cursor
            .get_or_insert_with(crate::term::CursorHideGuard::new);
        let mut err = io::stderr().lock();
        let _ = err.write_all(out.as_bytes());
        let _ = err.flush();
        self.last_rendered = lines;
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
                cursor: None,
                last_rendered: Vec::new(),
                log: Vec::new(),
            };
            let mut last_draw: Option<Instant> = None;
            let tick_dur = Duration::from_millis(100);
            let mut interval = tokio::time::interval(tick_dur);
            let mut lagged = false;

            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    recv = rx.recv() => match recv {
                        Ok(event) => {
                            display.apply(event);
                            // Drain retained notices and completion logs before reconciling,
                            // so an old event cannot revive an evicted row.
                            if lagged && rx.is_empty() {
                                display.resync(&engine).await;
                                lagged = false;
                            }
                            if !tty_inline || last_draw.is_some_and(|d| d.elapsed() < tick_dur) {
                                continue;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            if jsonl {
                                rx = rx.resubscribe();
                                display.resync(&engine).await;
                            } else {
                                lagged = true;
                            }
                            continue;
                        }
                        Err(RecvError::Closed) => break,
                    },
                    _ = interval.tick(), if tty_inline => {
                        if display.state.tasks.is_empty() && display.log.is_empty() {
                            continue;
                        }
                    }
                }
                display.state.frame = display.state.frame.wrapping_add(1);
                display.draw();
                // An event can trigger a draw just before a timer tick.
                // Start a fresh period and discard any missed ticks.
                interval.reset();
                last_draw = Some(Instant::now());
            }
            if display.drain(&mut rx) || lagged {
                display.resync(&engine).await;
            }
            display.state.settled = true;
            display.draw();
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
        if let Some(join) = self.join.take()
            && let Err(err) = join.await
        {
            tracing::debug!(%err, "inline progress task stopped unexpectedly");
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

fn write_plain_stderr(msg: &str) -> io::Result<()> {
    crate::connecting::retire();
    let mut err = io::stderr().lock();
    crate::output::blocking_write(|| {
        writeln!(err, "{msg}")?;
        err.flush()
    })
}

#[cfg(test)]
mod tests {
    use super::append_live_rows;

    #[test]
    fn animation_reuses_live_rows_and_only_appends_new_ones() {
        let mut rows: Vec<String> = (0..8).map(|n| format!("file {n}")).collect();
        let mut out = String::new();
        append_live_rows(&mut out, &[], &rows);
        assert_eq!(out.matches('\n').count(), 7);
        for tick in 0..100 {
            let previous = rows.clone();
            rows[0] = format!("frame {tick}");
            out.clear();
            append_live_rows(&mut out, &previous, &rows);
            assert!(!out.contains('\n'));
            assert_eq!(out.matches("\x1b[1E").count(), 7);
            assert!(!out.contains("file 1"));
            assert!(out.ends_with("file 7\x1b[J"));
        }

        // Two completion messages consumed two lines above the next frame.
        out.clear();
        append_live_rows(&mut out, &rows[2..], &rows);
        assert_eq!(out.matches('\n').count(), 2);

        // A smaller frame still writes its last row before clearing below it.
        out.clear();
        append_live_rows(&mut out, &rows, &rows[..2]);
        assert!(out.ends_with("file 1\x1b[J"));
        assert!(!out.contains('\n'));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stderr_vt_supported_is_true() {
        assert!(crate::style::vt_supported());
    }
}
