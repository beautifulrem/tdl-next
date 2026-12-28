#![forbid(unsafe_code)]

//! Fullscreen Ratatui + Crossterm TUI for TDL Next.
//!
//! Provides a non-blocking, crash-safe terminal interface over [`tdl_engine::EngineHandle`]
//! and [`tdl_storage::StorageHandle`] with 6 views (`Transfers`, `Queue`, `History`,
//! `Chats`, `Network`, `Accounts`), CJK-safe Unicode width handling, `NO_COLOR`/low-color
//! theme support, Vim/arrow keyboard navigation, and SGR mouse support.

mod config;
mod error;
mod fx;
mod input;
mod state;
mod terminal;
mod theme;
mod ui;
mod worker;

use tdl_core::text;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind, MouseEventKind};
use tdl_engine::{CancelToken, EngineHandle};
use tdl_protocol::GrammersBackend;
use zeroize::Zeroizing;

pub use config::{TuiColorMode, TuiConfig, TuiView};
pub use error::{TuiError, TuiExit};
pub use state::{
    AccountState, AuthModal, AuthState, ChatEntry, ChatState, ChatsPaneFocus, NetworkState,
    RateLimitRecord, Redacted, SignInIntent, StatusBanner, TransferListState, TuiApp, UiCommand,
    UpdateOffer, UpdatePhase, UpdateState, WorkerUpdate,
};
pub use terminal::{TerminalGuard, ensure_tty};
pub use theme::TuiTheme;
pub use ui::render;
pub use worker::{WorkerHandle, spawn_worker, spawn_worker_with_backend};

/// Launches the fullscreen TUI over `engine` and its storage.
///
/// Checks that stdin/stdout are interactive TTYs (`Err(TuiError::NotATty)` otherwise),
/// enters raw mode & alternate screen via [`TerminalGuard`], installs a chained panic hook,
/// handles `SIGINT`/`SIGTERM`/`SIGHUP` cleanly, and restores terminal state before returning.
/// The worker takes over `initial_backend`'s lifecycle and keeps `ntp_server` across
/// account switches.
pub async fn run_tui_with_backend(
    engine: Arc<EngineHandle>,
    initial_backend: Option<Arc<GrammersBackend>>,
    ntp_server: Option<String>,
    config: TuiConfig,
    cancel: CancelToken,
) -> Result<TuiExit, TuiError> {
    ensure_tty()?;
    let signals = EventSignals::os()?;
    if cancel.is_cancelled() {
        return Ok(TuiExit::Clean);
    }

    let theme = TuiTheme::from_mode(config.color_mode)
        .with_truecolor(tdl_core::brand::truecolor(
            std::env::var("COLORTERM").ok().as_deref(),
        ))
        .with_background(std::env::var("COLORFGBG").ok().as_deref());
    let mut guard = TerminalGuard::enter(config.mouse_enabled)?;
    let mut app = TuiApp::new(config.clone(), theme);
    if app.active_view == TuiView::Chats {
        app.chats.dialogs_loading = true;
    }
    let size = guard.terminal_mut().size()?;
    if config.animations {
        app.enable_effects();
        if fx::splash_fits(ratatui::layout::Rect::new(0, 0, size.width, size.height)) {
            app.start_splash(concat!("v", env!("CARGO_PKG_VERSION")));
        }
    }

    let (input, events) = terminal::InputThread::start()?;
    let worker_cancel = cancel.child_token();
    let storage = engine.storage().clone();
    let mut worker = spawn_worker_with_backend(
        engine,
        initial_backend,
        ntp_server,
        storage,
        config,
        worker_cancel.clone(),
    );

    // Dropping the receiver wakes a blocked input sender before we restore the TTY.
    let exit = run_event_loop_with_terminal(
        guard.terminal_mut(),
        &mut app,
        &mut worker,
        &cancel,
        events,
        signals,
    )
    .await;
    let input_result = input.join().await;
    guard.restore();
    let worker_result = shutdown_worker_handle(&worker_cancel, worker).await;
    let exit = exit?;
    input_result?;
    worker_result?;
    Ok(exit)
}

/// How long quitting waits for the worker: its exit drain plus room to flush storage and
/// close its connections before the task is aborted.
const WORKER_SHUTDOWN: Duration = worker::EXIT_DRAIN.saturating_add(Duration::from_millis(200));

async fn shutdown_worker_handle(
    worker_cancel: &CancelToken,
    worker: WorkerHandle,
) -> std::io::Result<()> {
    let WorkerHandle {
        cmd_tx,
        update_rx,
        mut join_handle,
    } = worker;
    drop(cmd_tx);
    drop(update_rx);
    shutdown_worker(worker_cancel, &mut join_handle).await
}

async fn shutdown_worker(
    worker_cancel: &CancelToken,
    join_handle: &mut tokio::task::JoinHandle<()>,
) -> std::io::Result<()> {
    worker_cancel.cancel();
    let result = match tokio::time::timeout(WORKER_SHUTDOWN, &mut *join_handle).await {
        Ok(result) => result,
        Err(_) => {
            join_handle.abort();
            match join_handle.await {
                Err(e) if e.is_cancelled() => return Ok(()),
                result => result,
            }
        }
    };
    result.map_err(|_| std::io::Error::other("TUI worker terminated unexpectedly"))
}

struct EventSignals {
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sighup: Option<tokio::signal::unix::Signal>,
    #[cfg(not(unix))]
    ctrl_c: bool,
}

impl EventSignals {
    fn os() -> Result<Self, TuiError> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                sigint: Some(signal(SignalKind::interrupt())?),
                sigterm: Some(signal(SignalKind::terminate())?),
                sighup: Some(signal(SignalKind::hangup())?),
            })
        }
        #[cfg(not(unix))]
        Ok(Self { ctrl_c: true })
    }

    #[cfg(test)]
    fn none() -> Self {
        Self {
            #[cfg(unix)]
            sigint: None,
            #[cfg(unix)]
            sigterm: None,
            #[cfg(unix)]
            sighup: None,
            #[cfg(not(unix))]
            ctrl_c: false,
        }
    }

    async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        {
            tokio::select! {
                () = recv_signal(self.sigint.as_mut()) => 2,
                () = recv_signal(self.sigterm.as_mut()) => 15,
                () = recv_signal(self.sighup.as_mut()) => 1,
            }
        }
        #[cfg(not(unix))]
        {
            if self.ctrl_c {
                let _ = tokio::signal::ctrl_c().await;
                2
            } else {
                std::future::pending().await
            }
        }
    }
}

#[cfg(unix)]
async fn recv_signal(sig: Option<&mut tokio::signal::unix::Signal>) {
    match sig {
        Some(sig) => {
            sig.recv().await;
        }
        None => std::future::pending().await,
    }
}

struct FrameState {
    pending_updates: Vec<WorkerUpdate>,
    dirty: bool,
    worker_closed: bool,
    updates_drained: bool,
    last_draw: Instant,
    last_fx: Instant,
    last_qr_poll: Option<Instant>,
    last_qr_redraw: Option<Instant>,
}

impl FrameState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            pending_updates: Vec::new(),
            dirty: true,
            worker_closed: false,
            updates_drained: false,
            last_draw: now,
            last_fx: now,
            last_qr_poll: None,
            last_qr_redraw: None,
        }
    }

    async fn apply_updates(&mut self, app: &mut TuiApp, worker: &WorkerHandle) {
        // A completion already in the queue must not start a new sign-in
        // after the worker that would handle it has disconnected.
        self.worker_closed |= worker.cmd_tx.is_closed();
        let canceled = self.worker_closed && app.auth.pending_sign_in.take().is_some();
        for update in self.pending_updates.drain(..) {
            app.apply_worker_update(update);
        }
        // Dispatch even on disconnect so command_not_sent clears pending QR requests.
        if let Some(cmd) = app.take_pending_auth_command() {
            dispatch_user_command(worker, app, &mut self.worker_closed, cmd).await;
            self.dirty = true;
        }
        if canceled {
            app.set_status(true, "Worker disconnected. Restart the TUI to retry.");
            self.dirty = true;
        }
    }

    async fn tick(&mut self, app: &mut TuiApp, worker: &mut WorkerHandle) -> bool {
        self.dirty |= app.on_tick();
        if !self.worker_closed
            && let Some(cmd) = app.next_media_page()
        {
            dispatch_user_command(worker, app, &mut self.worker_closed, cmd).await;
            self.dirty = true;
        }
        if !app.fx.is_live() {
            self.last_fx = Instant::now();
        }
        maybe_poll_qr(
            app,
            worker,
            self.worker_closed,
            &mut self.last_qr_poll,
            &mut self.last_qr_redraw,
        ) || self.dirty
            || app.active_view == TuiView::Network
            || app.is_animating()
    }

    fn draw<B: ratatui::backend::Backend>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
        app: &mut TuiApp,
    ) -> Result<(), TuiError>
    where
        B::Error: std::fmt::Display,
    {
        terminal
            .draw(|f| render(f, app))
            .map_err(|err| TuiError::Io(std::io::Error::other(err.to_string())))?;
        self.dirty = false;
        self.last_draw = Instant::now();
        Ok(())
    }
}

async fn run_event_loop_with_terminal<B>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut TuiApp,
    worker: &mut WorkerHandle,
    cancel: &CancelToken,
    mut ev_rx: tokio::sync::mpsc::Receiver<std::io::Result<Event>>,
    mut signals: EventSignals,
) -> Result<TuiExit, TuiError>
where
    B: ratatui::backend::Backend,
    B::Error: std::fmt::Display,
{
    let (mut tick_interval, mut metrics_interval, tick_dur) = validated_intervals(
        app.config.tick_rate.max(Duration::from_millis(16)),
        app.config.metrics_poll_rate.max(Duration::from_millis(200)),
    )?;
    // The first tick fires at once and paints the first frame inside the loop, so a failing
    // draw returns through the caller's worker shutdown.
    // Keep key and mouse actions bound to the last frame. Changing selection
    // indices or update offers between draws can silently retarget a command.
    const UPDATE_BATCH: usize = 64;
    let mut frame = FrameState::new();
    // Effects get their own frame clock so the 100 ms tick that feeds throughput history
    // and toasts keeps its pace.
    let mut frame_interval = tokio::time::interval(fx::FRAME);
    frame_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let batch_space = UPDATE_BATCH - frame.pending_updates.len();
        let mut draw_now = false;
        let mut tick = false;
        let was_live = app.fx.is_live();
        let was_splash = app.fx.splash_showing();

        tokio::select! {
            signal = signals.recv() => return Ok(TuiExit::Interrupted { signal }),
            _ = cancel.cancelled() => return Ok(TuiExit::Clean),
            maybe_ev = ev_rx.recv() => {
                let Some(result) = maybe_ev else { return Ok(TuiExit::Clean) };
                match handle_terminal_event(
                    terminal, app, worker, &mut frame.worker_closed, result?,
                ).await {
                    EventOutcome::Exit(exit) => return Ok(exit),
                    EventOutcome::Draw => draw_now = true,
                    EventOutcome::Idle => {}
                }
            }
            count = worker.update_rx.recv_many(&mut frame.pending_updates, batch_space),
                if !frame.updates_drained => {
                if count == 0 {
                    frame.updates_drained = true;
                    frame.worker_closed = true;
                } else {
                    frame.dirty = true;
                    draw_now = frame.pending_updates.len() == UPDATE_BATCH
                        || frame.last_draw.elapsed() >= tick_dur;
                }
            }
            _ = frame_interval.tick(), if app.fx.is_live() => {
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(frame.last_fx);
                app.advance_effects(elapsed.min(Duration::from_millis(100)));
                frame.last_fx = now;
                draw_now = true;
            }
            _ = tick_interval.tick() => tick = true,
            _ = metrics_interval.tick(), if !frame.worker_closed => {
                let cmd = match app.active_view {
                    TuiView::Network => UiCommand::RefreshNetworkMetrics,
                    _ => UiCommand::RefreshTasks,
                };
                let _ = worker.cmd_tx.try_send(cmd);
            }
        }

        // No input can run between applying these updates and drawing them.
        // A tick samples the latest transfer and authentication state.
        if draw_now || tick {
            frame.apply_updates(app, worker).await;
        }
        if tick {
            draw_now = frame.tick(app, worker).await;
        }
        if !was_live && app.fx.is_live() {
            frame.last_fx = Instant::now();
            frame_interval.reset();
        }
        if (was_live && !app.fx.is_live()) || (was_splash && !app.fx.splash_showing()) {
            // Repaint everything once so the UI lands whole rather than in dissolve-sized
            // pieces.
            clear_fullscreen(terminal);
            draw_now = true;
        }
        if draw_now {
            frame.draw(terminal, app)?;
        }
    }
}

fn validated_intervals(
    tick_dur: Duration,
    metrics_dur: Duration,
) -> Result<(tokio::time::Interval, tokio::time::Interval, Duration), TuiError> {
    let start = tokio::time::Instant::now();
    let invalid_period = |name| {
        TuiError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{name} exceeds the monotonic clock range"),
        ))
    };
    // Tokio schedules the following tick while delivering the current one.
    start
        .checked_add(tick_dur)
        .and_then(|next| next.checked_add(Duration::from_millis(5)))
        .ok_or_else(|| invalid_period("tick_rate"))?;
    let metrics_start = start
        .checked_add(metrics_dur)
        .filter(|first| {
            first
                .checked_add(metrics_dur)
                .and_then(|next| next.checked_add(Duration::from_millis(5)))
                .is_some()
        })
        .ok_or_else(|| invalid_period("metrics_poll_rate"))?;
    Ok((
        tokio::time::interval_at(start, tick_dur),
        tokio::time::interval_at(metrics_start, metrics_dur),
        tick_dur,
    ))
}

fn qr_seconds_remaining(expires_unix: i32) -> u64 {
    let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return 0;
    };
    (expires_unix.max(0) as u64).saturating_sub(elapsed.as_secs())
}

fn maybe_poll_qr(
    app: &mut TuiApp,
    worker: &WorkerHandle,
    worker_closed: bool,
    last_qr_poll: &mut Option<Instant>,
    last_qr_redraw: &mut Option<Instant>,
) -> bool {
    let qr_ready = matches!(
        &app.auth.modal,
        Some(AuthModal::QrLogin { login_url, expires_unix, .. })
            if !login_url.is_empty() && qr_seconds_remaining(*expires_unix) > 0
    );
    if !qr_ready {
        *last_qr_poll = None;
        // Paint the final zero once even if no other view needs a redraw.
        return last_qr_redraw.take().is_some();
    }
    let now = Instant::now();
    let mut redraw = false;
    if last_qr_redraw.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1)) {
        *last_qr_redraw = Some(now);
        redraw = true;
    }
    if !app.auth_pending()
        && app.auth.qr_poll_token != 0
        && last_qr_poll.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(3))
        && !worker_closed
    {
        if worker
            .cmd_tx
            .try_send(UiCommand::LoginQrStep {
                req_id: app.auth.qr_poll_token,
                background: true,
            })
            .is_ok()
        {
            // Keep Enter from replacing the token while this reply is
            // in flight or buffered until the next frame.
            app.auth.pending = Some(app.auth.qr_poll_token);
            *last_qr_poll = Some(now);
        }
        return true;
    }
    redraw
}

/// Clears the screen and resets both ratatui buffers without calling `Terminal::clear()`,
/// which would query the cursor position via DSR (`\x1b[6n]`) and race stdin against the
/// background `tdln-tui-input` reader thread.
fn clear_fullscreen<B>(terminal: &mut ratatui::Terminal<B>)
where
    B: ratatui::backend::Backend,
{
    let _ = terminal
        .backend_mut()
        .clear_region(ratatui::backend::ClearType::All);
    terminal.swap_buffers();
    terminal.swap_buffers();
}

/// What a terminal event leaves the event loop doing next.
enum EventOutcome {
    Idle,
    Draw,
    Exit(TuiExit),
}

/// Handles one terminal event: app input dispatch, ctrl-l repaint, and resize/paste redraws.
async fn handle_terminal_event<B>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut TuiApp,
    worker: &mut WorkerHandle,
    worker_closed: &mut bool,
    ev: Event,
) -> EventOutcome
where
    B: ratatui::backend::Backend,
    B::Error: std::fmt::Display,
{
    let cmd = match ev {
        Event::Key(key) => {
            if key.kind == KeyEventKind::Release {
                return EventOutcome::Idle;
            }
            if key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
                && matches!(key.code, crossterm::event::KeyCode::Char('l' | 'L'))
            {
                clear_fullscreen(terminal);
                return EventOutcome::Draw;
            }
            app.handle_key(key)
        }
        Event::Mouse(mouse) => {
            if matches!(mouse.kind, MouseEventKind::Moved) {
                return EventOutcome::Idle;
            }
            app.handle_mouse(mouse)
        }
        Event::Resize(..) => return EventOutcome::Draw,
        Event::Paste(text) => {
            let text = Zeroizing::new(text);
            return if app.handle_paste(&text) {
                EventOutcome::Draw
            } else {
                EventOutcome::Idle
            };
        }
        Event::FocusGained | Event::FocusLost => return EventOutcome::Idle,
    };
    if let Some(cmd) = cmd {
        if matches!(cmd, UiCommand::Quit) {
            return EventOutcome::Exit(TuiExit::Clean);
        }
        dispatch_user_command(worker, app, worker_closed, cmd).await;
    }
    EventOutcome::Draw
}

async fn dispatch_user_command(
    worker: &WorkerHandle,
    app: &mut TuiApp,
    worker_closed: &mut bool,
    cmd: UiCommand,
) {
    use tokio::sync::mpsc::error::{SendTimeoutError, TrySendError};

    let unsent = if *worker_closed {
        cmd
    } else {
        match worker.cmd_tx.try_send(cmd) {
            Ok(()) => return,
            Err(TrySendError::Full(cmd)) => match worker
                .cmd_tx
                .send_timeout(cmd, Duration::from_millis(100))
                .await
            {
                Ok(()) => return,
                Err(SendTimeoutError::Timeout(cmd)) => cmd,
                Err(SendTimeoutError::Closed(cmd)) => {
                    *worker_closed = true;
                    cmd
                }
            },
            Err(TrySendError::Closed(cmd)) => {
                *worker_closed = true;
                cmd
            }
        }
    };
    app.command_not_sent(unsent, *worker_closed);
}

#[cfg(test)]
mod tests;
