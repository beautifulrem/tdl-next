//! Coalesced inline progress rendering for `stderr` (`F27`): event state in `state`,
//! offscreen rendering in `render`, platform probes in `sys`, and the live draw loop
//! here.

mod jsonl;
mod render;
mod state;
mod sys;

use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::sync::broadcast::error::RecvError;

use tdl_engine::{CancelToken, EngineHandle};

use crate::cancel::{spawn_writer, wait_for_writer};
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
    // A blocked renderer must not keep the engine's SQLite writer alive.
    _engine: Arc<EngineHandle>,
    tty_inline: bool,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::sync::oneshot::Receiver<()>>,
}

struct ProgressDisplay {
    engine: Weak<EngineHandle>,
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
        if !self.last_rendered.is_empty()
            && let Some(mut err) = progress_stderr(&self.engine)
        {
            let _ = err.write_all(b"\n");
            let _ = err.flush();
        }
    }
}

impl ProgressDisplay {
    fn apply(&mut self, event: tdl_engine::EngineEvent) {
        if self.jsonl {
            if let Some(line) = jsonl::apply(&mut self.state, event) {
                let _ = write_plain_stderr(&self.engine, &line);
            }
        } else if let Some(line) = self.state.apply_event(event, self.opts.debug) {
            if !self.tty_inline {
                let _ = write_plain_stderr(&self.engine, &line.plain());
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
                    let _ = write_plain_stderr(&self.engine, &line.row(width).render(&self.paint));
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
        let prev = self.last_rendered.len();
        if prev > 1 {
            out.push_str(&format!("\x1b[{}A\r", prev - 1));
        } else if prev == 1 {
            out.push('\r');
        }

        // Finished files scroll up above the live rows, so they stay in the terminal history.
        for line in self.log.drain(..) {
            out.push_str("\x1b[2K");
            out.push_str(&line.row(usize::from(area.width)).render(&self.paint));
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

        let Some(mut err) = progress_stderr(&self.engine) else {
            return;
        };
        crate::connecting::retire();
        self.cursor
            .get_or_insert_with(crate::term::CursorHideGuard::new);
        let _ = err.write_all(out.as_bytes());
        let _ = err.flush();
        self.last_rendered = lines;
    }

    async fn resync(&mut self) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        let snap = engine.snapshot().await;
        drop(engine);
        if self.jsonl {
            self.state.replace_snapshot(snap.tasks, snap.pool);
            for line in jsonl::resync(&self.state) {
                let _ = write_plain_stderr(&self.engine, &line);
            }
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
        let mut rx = engine.subscribe();
        let owner = Arc::new(engine);
        let engine = Arc::downgrade(&owner);

        let render = async move {
            let mut display = ProgressDisplay {
                engine,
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
                                display.resync().await;
                                lagged = false;
                            }
                            if !tty_inline || last_draw.is_some_and(|d| d.elapsed() < tick_dur) {
                                continue;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            if jsonl {
                                rx = rx.resubscribe();
                                display.resync().await;
                            } else {
                                lagged = true;
                            }
                            continue;
                        }
                        Err(RecvError::Closed) => break,
                    },
                    _ = interval.tick(), if tty_inline => {
                        display.state.frame = display.state.frame.wrapping_add(1);
                        if display.state.tasks.is_empty() && display.log.is_empty() {
                            continue;
                        }
                    }
                }
                display.draw();
                last_draw = Some(Instant::now());
            }
            if display.drain(&mut rx) || lagged {
                display.resync().await;
            }
            display.state.settled = true;
            display.draw();
        };
        let runtime = tokio::runtime::Handle::current();
        let join = spawn_writer(move || runtime.block_on(render)).ok();

        Self {
            _engine: owner,
            tty_inline,
            stop_tx: Some(stop_tx),
            join,
        }
    }

    pub(crate) async fn finish(mut self, cancel: &CancelToken) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take()
            && wait_for_writer(join, cancel).await.is_none()
            && !cancel.is_cancelled()
        {
            tracing::debug!("inline progress task stopped unexpectedly");
        }
    }
}

impl Drop for InlineProgressTask {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        // The renderer may still be waiting on a snapshot after a timeout.
        if self.tty_inline {
            crate::term::restore_cursor_if_hidden();
        }
    }
}

fn progress_stderr(owner: &Weak<EngineHandle>) -> Option<io::StderrLock<'static>> {
    // finish() drops the owner before reporting the final error. Check under
    // the same lock so a delayed progress write cannot follow that record.
    let err = io::stderr().lock();
    (owner.strong_count() != 0).then_some(err)
}

fn write_plain_stderr(owner: &Weak<EngineHandle>, msg: &str) -> io::Result<()> {
    let Some(mut err) = progress_stderr(owner) else {
        return Ok(());
    };
    crate::connecting::retire();
    writeln!(err, "{msg}")?;
    err.flush()
}

#[cfg(test)]
mod tests {
    #[test]
    fn detached_progress_cannot_write_another_frame_or_line() {
        let owner = super::Weak::new();
        assert!(super::progress_stderr(&owner).is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stderr_vt_supported_is_true() {
        assert!(crate::style::vt_supported());
    }
}
