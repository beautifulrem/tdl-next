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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind, MouseEventKind};
use tdl_engine::{CancelToken, EngineHandle};
use tdl_protocol::GrammersBackend;
use zeroize::Zeroizing;

pub use config::{TuiColorMode, TuiConfig, TuiView};
pub use error::{TuiError, TuiExit};
pub use state::{
    AuthModal, ChatEntry, ChatsPaneFocus, RateLimitRecord, Redacted, StatusBanner, TuiApp,
    UiCommand, UpdateOffer, UpdatePhase, UpdateState, WorkerUpdate,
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
        app.dialogs_loading = true;
    }
    let size = guard.terminal_mut().size()?;
    if config.animations {
        app.enable_effects();
        if fx::splash_fits(ratatui::layout::Rect::new(0, 0, size.width, size.height)) {
            app.start_splash(concat!("v", env!("CARGO_PKG_VERSION")));
        }
    }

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

    let exit = run_event_loop(&mut guard, &mut app, &mut worker, &cancel, signals).await;

    guard.restore();
    shutdown_worker_handle(&worker_cancel, worker).await;
    exit
}

/// How long quitting waits for the worker: its exit drain plus room to flush storage and
/// close its connections before the task is aborted.
const WORKER_SHUTDOWN: Duration = worker::EXIT_DRAIN.saturating_add(Duration::from_millis(200));

async fn shutdown_worker_handle(worker_cancel: &CancelToken, worker: WorkerHandle) {
    let WorkerHandle {
        cmd_tx,
        update_rx,
        mut join_handle,
    } = worker;
    drop(cmd_tx);
    drop(update_rx);
    shutdown_worker(worker_cancel, &mut join_handle).await;
}

async fn shutdown_worker(
    worker_cancel: &CancelToken,
    join_handle: &mut tokio::task::JoinHandle<()>,
) {
    worker_cancel.cancel();
    if tokio::time::timeout(WORKER_SHUTDOWN, &mut *join_handle)
        .await
        .is_err()
    {
        join_handle.abort();
        let _ = join_handle.await;
    }
}

async fn run_event_loop(
    guard: &mut TerminalGuard,
    app: &mut TuiApp,
    worker: &mut WorkerHandle,
    cancel: &CancelToken,
    signals: EventSignals,
) -> Result<TuiExit, TuiError> {
    let input_stop = Arc::new(AtomicBool::new(false));
    struct StopOnDrop {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl StopOnDrop {
        async fn join_async(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                // crossterm 0.29 never returns from `poll` once the tty fd hits EOF/EIO
                // (dead terminal), so join only briefly; a stuck input thread is detached
                // and dies with the process instead of blocking exit forever.
                let deadline = Instant::now() + Duration::from_millis(250);
                while !handle.is_finished() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }

        fn join_now(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let deadline = Instant::now() + Duration::from_millis(250);
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.join_now();
        }
    }
    // Declared before `run_event_loop_with_terminal` consumes `ev_rx`, so `ev_rx`
    // drops first (unblocking any `blocking_send`), then `stop_guard` joins the
    // input thread (bounded wait, see `join_now`) before the caller restores the terminal.
    let mut stop_guard = StopOnDrop {
        stop: Arc::clone(&input_stop),
        handle: None,
    };

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel::<std::io::Result<Event>>(128);
    let input_stop_thread = Arc::clone(&input_stop);
    let input_thread = std::thread::Builder::new()
        .name("tdln-tui-input".to_string())
        .spawn(move || {
            while !input_stop_thread.load(Ordering::Acquire) {
                match crossterm::event::poll(Duration::from_millis(25)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(ev) => {
                            if ev_tx.blocking_send(Ok(ev)).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(err) => {
                            let _ = ev_tx.blocking_send(Err(err));
                            break;
                        }
                    },
                    Ok(false) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        let _ = ev_tx.blocking_send(Err(err));
                        break;
                    }
                }
            }
        })?;
    stop_guard.handle = Some(input_thread);

    let exit =
        run_event_loop_with_terminal(guard.terminal_mut(), app, worker, cancel, ev_rx, signals)
            .await;
    stop_guard.join_async().await;
    exit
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
    let mut pending_updates = Vec::new();
    let mut dirty = true;
    let mut worker_closed = false;
    let mut last_draw = Instant::now();
    let mut last_qr_poll: Option<Instant> = None;
    let mut last_qr_redraw: Option<Instant> = None;
    // Effects get their own frame clock so the 100 ms tick that feeds throughput history
    // and toasts keeps its pace.
    let mut frame_interval = tokio::time::interval(fx::FRAME);
    frame_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_fx = Instant::now();

    loop {
        let batch_space = UPDATE_BATCH - pending_updates.len();
        let mut draw_now = false;
        let mut tick = false;
        let was_live = app.fx.is_live();
        let was_splash = app.fx.splash_showing();

        tokio::select! {
            signal = signals.recv() => {
                return Ok(TuiExit::Interrupted { signal });
            }
            _ = cancel.cancelled() => {
                return Ok(TuiExit::Clean);
            }
            maybe_ev = ev_rx.recv() => {
                match maybe_ev {
                    Some(Ok(ev)) => {
                        match handle_terminal_event(terminal, app, worker, &mut worker_closed, ev).await {
                            EventOutcome::Exit(exit) => return Ok(exit),
                            EventOutcome::Draw => draw_now = true,
                            EventOutcome::Idle => {}
                        }
                    }
                    Some(Err(err)) => return Err(TuiError::Io(err)),
                    None => return Ok(TuiExit::Clean),
                }
            }
            count = worker.update_rx.recv_many(&mut pending_updates, batch_space), if !worker_closed => {
                if count == 0 {
                    worker_closed = true;
                } else {
                    dirty = true;
                    draw_now = pending_updates.len() == UPDATE_BATCH || last_draw.elapsed() >= tick_dur;
                }
            }
            _ = frame_interval.tick(), if app.fx.is_live() => {
                let now = Instant::now();
                app.advance_effects(now.saturating_duration_since(last_fx).min(Duration::from_millis(100)));
                last_fx = now;
                draw_now = true;
            }
            _ = tick_interval.tick() => tick = true,
            _ = metrics_interval.tick(), if !worker_closed => {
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
            for update in pending_updates.drain(..) {
                app.apply_worker_update(update);
            }
        }
        if tick {
            dirty |= app.on_tick();
            if !worker_closed && let Some(cmd) = app.next_media_page() {
                dispatch_user_command(worker, app, &mut worker_closed, cmd).await;
                dirty = true;
            }
            if !app.fx.is_live() {
                last_fx = Instant::now();
            }
            draw_now = maybe_poll_qr(
                app,
                worker,
                worker_closed,
                &mut last_qr_poll,
                &mut last_qr_redraw,
            ) || dirty
                || app.active_view == TuiView::Network
                || app.is_animating();
        }
        if !was_live && app.fx.is_live() {
            last_fx = Instant::now();
            frame_interval.reset();
        }
        if (was_live && !app.fx.is_live()) || (was_splash && !app.fx.splash_showing()) {
            // Repaint everything once so the UI lands whole rather than in dissolve-sized
            // pieces.
            clear_fullscreen(terminal);
            draw_now = true;
        }
        if draw_now {
            terminal
                .draw(|f| render(f, app))
                .map_err(|err| TuiError::Io(std::io::Error::other(err.to_string())))?;
            dirty = false;
            last_draw = Instant::now();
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

fn maybe_poll_qr(
    app: &mut TuiApp,
    worker: &WorkerHandle,
    worker_closed: bool,
    last_qr_poll: &mut Option<Instant>,
    last_qr_redraw: &mut Option<Instant>,
) -> bool {
    let qr_ready = match app.auth_modal.as_ref() {
        Some(AuthModal::QrLogin {
            login_url,
            expires_unix,
            ..
        }) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
                .unwrap_or(i64::MAX);
            !login_url.is_empty() && i64::from(*expires_unix) > now
        }
        _ => false,
    };
    if !qr_ready {
        *last_qr_poll = None;
        *last_qr_redraw = None;
        return false;
    }
    let now = Instant::now();
    let mut redraw = false;
    if last_qr_redraw.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1)) {
        *last_qr_redraw = Some(now);
        redraw = true;
    }
    if !app.auth_pending()
        && app.qr_poll_token != 0
        && last_qr_poll.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(3))
        && !worker_closed
    {
        if worker
            .cmd_tx
            .try_send(UiCommand::LoginQrStep {
                req_id: app.qr_poll_token,
                background: true,
            })
            .is_ok()
        {
            // Keep Enter from replacing the token while this reply is
            // in flight or buffered until the next frame.
            app.auth_req = Some(app.qr_poll_token);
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
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// Deliver a worker update after the first frame, then type before the
    /// next periodic draw. The single-slot channel synchronizes receipt.
    async fn command_between_frames(mut app: TuiApp, update: WorkerUpdate, key: char) -> UiCommand {
        app.config.tick_rate = Duration::from_secs(60);
        app.config.metrics_poll_rate = Duration::from_millis(200);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(8);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(1);
        let mut worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };
        let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(1);
        let cancel = CancelToken::new();
        let driver = async {
            assert!(matches!(cmd_rx.recv().await, Some(UiCommand::RefreshTasks)));
            update_tx.send(update).await.expect("worker update");
            let _slot = update_tx.reserve().await.expect("update received");
            let key = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
            ev_tx.send(Ok(Event::Key(key))).await.expect("key");
            loop {
                let command = cmd_rx.recv().await.expect("command");
                if !matches!(command, UiCommand::RefreshTasks) {
                    cancel.cancel();
                    return command;
                }
            }
        };
        let ui = run_event_loop_with_terminal(
            &mut terminal,
            &mut app,
            &mut worker,
            &cancel,
            ev_rx,
            EventSignals::none(),
        );
        let (exit, command) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(ui, driver) })
                .await
                .expect("event loop stalled");
        assert!(matches!(exit, Ok(TuiExit::Clean)));
        command
    }

    #[tokio::test]
    async fn cancel_between_frames_targets_the_displayed_transfer() {
        use tdl_core::{Namespace, TransferKind, TransferState, TransferTask};

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let task = |created| {
            let mut t =
                TransferTask::new(Namespace::default(), TransferKind::Download, 1024, created);
            t.state = TransferState::Running;
            t
        };
        let first = task(1);
        let displayed = first.id;
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks: vec![first, task(2)],
        });
        assert_eq!(app.selected_task_id(), Some(displayed));
        let update =
            WorkerUpdate::EngineEvent(Box::new(tdl_engine::EngineEvent::TaskStateChanged {
                task_id: displayed,
                from: Some(TransferState::Running),
                to: TransferState::Completed,
                reason: None,
                at_ms: 3,
            }));
        let cmd = command_between_frames(app, update, 'x').await;
        assert!(
            matches!(cmd, UiCommand::CancelTask(id) if id == displayed),
            "{cmd:?}"
        );
    }

    #[tokio::test]
    async fn update_keys_between_frames_apply_to_the_displayed_version() {
        let offer = |version: &str| {
            WorkerUpdate::UpdateAvailable(UpdateOffer {
                current: "0.1.6".into(),
                latest: version.into(),
                release_url: String::new(),
                installed_with: "release binary".into(),
                command: None,
            })
        };
        for key in ['y', 's'] {
            let mut app = TuiApp::new(
                TuiConfig::default(),
                TuiTheme::from_mode(TuiColorMode::Mono),
            );
            app.apply_worker_update(offer("0.1.7"));
            app.show_update = true;
            let cmd = command_between_frames(app, offer("0.1.8"), key).await;
            assert!(
                matches!((key, &cmd),
                    ('y', UiCommand::InstallUpdate {version}) | ('s', UiCommand::SkipUpdate {version})
                    if version == "0.1.7"
                ),
                "{cmd:?}"
            );
        }
    }

    #[tokio::test]
    async fn qr_auto_poll_respects_expiry_and_keeps_success_until_the_next_frame() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::QrLogin {
            login_url: Redacted::new("tg://login?token=expired".to_string()),
            expires_unix: 1,
            status: "Waiting for scan".to_string(),
        });
        app.qr_poll_token = 7;
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
        let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
        let worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };
        let mut last_poll = None;
        let mut last_redraw = None;

        assert!(!maybe_poll_qr(
            &mut app,
            &worker,
            false,
            &mut last_poll,
            &mut last_redraw,
        ));
        assert!(cmd_rx.try_recv().is_err(), "expired QR must not be polled");

        app.auth_modal = Some(AuthModal::QrLogin {
            login_url: Redacted::new("tg://login?token=fresh".to_string()),
            expires_unix: i32::MAX,
            status: "Waiting for scan".to_string(),
        });
        worker
            .cmd_tx
            .try_send(UiCommand::RefreshTasks)
            .expect("fill queue");
        maybe_poll_qr(&mut app, &worker, false, &mut last_poll, &mut last_redraw);
        assert!(!app.auth_pending(), "unsent poll must be retried");
        assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
        assert!(maybe_poll_qr(
            &mut app,
            &worker,
            false,
            &mut last_poll,
            &mut last_redraw,
        ));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(UiCommand::LoginQrStep {
                req_id: 7,
                background: true
            })
        ));
        // Success may already have been persisted and buffered for drawing.
        // Enter must not issue another login and invalidate this reply.
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .is_none()
        );
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: app.active_namespace.clone(),
            req_id: 7,
            step: tdl_engine::QrStepOutcome::Success(tdl_engine::AuthSessionInfo {
                namespace: app.active_namespace.clone(),
                user_id: 123,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                home_dc: 1,
            }),
        });
        assert!(app.auth_modal.is_none());
        assert!(!app.auth_pending());
        assert!(
            app.status
                .is_some_and(|s| !s.is_error && s.message.contains("succeeded"))
        );
    }

    #[tokio::test]
    async fn event_loop_handles_closed_worker_channel_without_spinning_and_processes_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let cfg = TuiConfig {
            tick_rate: Duration::from_millis(20),
            metrics_poll_rate: Duration::from_millis(200),
            ..TuiConfig::default()
        };
        let mut app = TuiApp::new(cfg.clone(), TuiTheme::from_mode(TuiColorMode::Mono));
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(8);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(8);
        drop(update_tx);
        let mut worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };

        let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
        let cancel = CancelToken::new();
        let ev_tx_bg = ev_tx.clone();

        let driver = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = ev_tx_bg
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('2'),
                    KeyModifiers::NONE,
                ))))
                .await;
            let _ = ev_tx_bg
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                ))))
                .await;
        });

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_terminal(
                &mut terminal,
                &mut app,
                &mut worker,
                &cancel,
                ev_rx,
                EventSignals::none(),
            ),
        )
        .await??;

        assert!(driver.await.is_ok());
        assert!(matches!(res, TuiExit::Clean));
        assert_eq!(app.active_view, TuiView::Queue);
        // After `worker_closed` is set, metrics_interval stops dispatching refreshes.
        assert!(cmd_rx.try_recv().is_err());
        drop(ev_tx);
        Ok(())
    }

    /// The loop paints the first frame itself, so a failing first draw ends the loop and
    /// still reaches the worker shutdown after it.
    #[tokio::test]
    async fn event_loop_paints_the_first_frame_without_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let cfg = TuiConfig {
            tick_rate: Duration::from_millis(20),
            ..TuiConfig::default()
        };
        let mut app = TuiApp::new(cfg.clone(), TuiTheme::from_mode(TuiColorMode::Mono));
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(8);
        let (_update_tx, update_rx) = tokio::sync::mpsc::channel(8);
        let mut worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };
        let (_ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            stop.cancel();
        });

        let exit = run_event_loop_with_terminal(
            &mut terminal,
            &mut app,
            &mut worker,
            &cancel,
            ev_rx,
            EventSignals::none(),
        )
        .await?;
        assert!(matches!(exit, TuiExit::Clean));
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Transfers"), "no first frame:\n{screen}");
        Ok(())
    }

    /// Tick periods that would overflow the monotonic clock when scheduling are rejected
    /// up front instead of panicking inside Tokio's timer.
    #[tokio::test]
    async fn event_loop_rejects_unrepresentable_periods() -> Result<(), Box<dyn std::error::Error>>
    {
        for (tick_rate, metrics_poll_rate, field) in [
            (Duration::MAX, Duration::from_secs(1), "tick_rate"),
            (
                Duration::from_millis(100),
                Duration::MAX,
                "metrics_poll_rate",
            ),
        ] {
            let cfg = TuiConfig {
                tick_rate,
                metrics_poll_rate,
                ..TuiConfig::default()
            };
            let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
            let mut terminal = Terminal::new(TestBackend::new(80, 24))?;

            let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(8);
            let (update_tx, update_rx) = tokio::sync::mpsc::channel(8);
            drop(update_tx);
            let mut worker = WorkerHandle {
                cmd_tx,
                update_rx,
                join_handle: tokio::spawn(async {}),
            };

            let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
            let cancel = CancelToken::new();
            let res = tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_terminal(
                    &mut terminal,
                    &mut app,
                    &mut worker,
                    &cancel,
                    ev_rx,
                    EventSignals::none(),
                ),
            )
            .await?;
            assert!(
                matches!(res, Err(TuiError::Io(ref err)) if err.kind() == std::io::ErrorKind::InvalidInput && err.to_string().contains(field)),
                "{res:?}"
            );
            drop(ev_tx);
        }
        Ok(())
    }

    /// A switch the busy worker queue drops must not leave the UI on an account the worker
    /// never moved to, holding every later switch until that account confirms.
    #[tokio::test]
    async fn a_dropped_account_switch_returns_the_ui_to_the_worker_account() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let start = app.active_namespace.clone();
        let other = tdl_core::Namespace::new("other").expect("namespace");
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
        cmd_tx
            .try_send(UiCommand::RefreshTasks)
            .expect("fill the queue");
        let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
        let worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };
        let mut worker_closed = false;

        let cmd = app.switch_namespace(other.clone());
        dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
        assert_eq!(app.active_namespace, start);
        assert!(app.switching_from.is_none());
        assert!(!app.dialogs_loading);
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
        assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
        assert!(
            cmd_rx.try_recv().is_err(),
            "the switch never reached the worker"
        );

        // With room in the queue the retry is sent and waits for the worker to confirm.
        let cmd = app.switch_namespace(other.clone());
        dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
        assert_eq!(app.active_namespace, other);
        assert_eq!(app.switching_from, Some(start));
        assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::SwitchNamespace(ns)) if ns == other));
    }

    #[tokio::test]
    async fn a_dropped_sign_in_command_can_be_retried_without_closing_the_dialog() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+15555550100".into(),
        });
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
        cmd_tx
            .try_send(UiCommand::RefreshTasks)
            .expect("fill queue");
        let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
        let worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };
        let mut worker_closed = false;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let cmd = app.handle_key(enter).expect("submit sign-in");
        assert!(app.auth_pending());
        dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
        assert!(!app.auth_pending());
        assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
        let retry = app.handle_key(enter).expect("retry sign-in");
        dispatch_user_command(&worker, &mut app, &mut worker_closed, retry).await;
        assert!(app.auth_pending());
        assert!(
            matches!(cmd_rx.try_recv(), Ok(UiCommand::LoginCodeStart { phone, .. }) if phone == "+15555550100")
        );
    }

    /// Quitting while a Telegram read hangs (here a stalled `messages.getDialogs`) must still
    /// let the worker finish its exit sequence and flush storage rather than be aborted
    /// mid-drain.
    #[tokio::test]
    async fn shutdown_worker_lets_the_worker_flush_while_a_read_hangs() {
        use tdl_core::{AppConfig, TransferKind, TransferState, TransferTask};
        use tdl_engine::EngineConfig;
        use tdl_protocol::{BackendConfig, MediaPool, MtprotoBackend};
        use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
        use tdl_testkit::{GenericFaultAction, GenericFaultRule, MockTelegramCluster};

        let cluster = MockTelegramCluster::start().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&tmp.path().join("state")))
            .await
            .expect("open storage");
        let secrets = SecretStore::open(
            &tmp.path().join("state"),
            SecretBackendMode::EncryptedFileOnly,
        )
        .expect("open secrets");
        let app = AppConfig::default();
        let backend = Arc::new(
            GrammersBackend::connect(
                cluster.build_client_session(),
                BackendConfig {
                    max_lanes_per_dc: app.pool_size,
                    ..BackendConfig::default()
                },
            )
            .await
            .expect("connect backend"),
        );
        let engine = Arc::new(
            EngineHandle::open(
                EngineConfig::from_app_config(app).expect("engine config"),
                storage,
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                backend as Arc<dyn MediaPool>,
            )
            .await
            .expect("open engine"),
        );

        // The worker's own storage only flushes when asked to.
        let mut opts = StorageOptions::in_data_dir(&tmp.path().join("worker"));
        opts.bitmap_flush_interval = Duration::from_secs(60);
        opts.bitmap_flush_batch_size = 1000;
        let worker_storage = StorageHandle::open(opts)
            .await
            .expect("open worker storage");
        let mut task = TransferTask::new(
            tdl_core::Namespace::default(),
            TransferKind::Download,
            1_048_576,
            1_700_000_000,
        );
        task.state = TransferState::Paused;
        worker_storage.upsert_task(&task).await.expect("seed task");

        let worker_cancel = CancelToken::new();
        let worker = spawn_worker(
            engine,
            worker_storage.clone(),
            TuiConfig::default(),
            worker_cancel.clone(),
        );
        cluster
            .faults
            .update(|f| {
                f.generic_rules.push(GenericFaultRule {
                    rpc_name: "messages.getDialogs".to_string(),
                    dc_id: None,
                    file_id: None,
                    participant_filter: None,
                    action: GenericFaultAction::Stall,
                    remaining: Some(1),
                    code: 420,
                    message: String::new(),
                    stall_ms: 10_000,
                    then_rules: Vec::new(),
                });
            })
            .await;
        worker
            .cmd_tx
            .send(UiCommand::LoadDialogs)
            .await
            .expect("send load dialogs");
        tokio::time::sleep(Duration::from_millis(300)).await;
        worker_storage
            .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
            .await
            .expect("mark chunk");
        assert_eq!(worker_storage.metrics().pending_overlay_bitmaps, 1);

        shutdown_worker_handle(&worker_cancel, worker).await;
        assert_eq!(
            worker_storage.metrics().pending_overlay_bitmaps,
            0,
            "the worker must reach its storage flush before shutdown gives up on it"
        );
        worker_storage.shutdown().await.expect("shutdown storage");
    }

    #[tokio::test]
    async fn shutdown_worker_handle_unblocks_worker_when_update_channel_is_full() {
        use tdl_core::{
            AppConfig, MediaDescriptor, Namespace, OriginRef, TransferKind, TransferState,
            TransferTask,
        };
        use tdl_engine::{EngineConfig, KernelDownloadRequest};
        use tdl_protocol::{MediaPool, MtprotoBackend};
        use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

        let tmp = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(tdl_testkit::InMemBackend::new(1024));
        let engine_storage =
            StorageHandle::open(StorageOptions::in_data_dir(&tmp.path().join("engine")))
                .await
                .expect("open engine storage");
        let secrets = SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open secrets");
        let engine = Arc::new(
            EngineHandle::open(
                EngineConfig::from_app_config(AppConfig {
                    data_dir: tmp.path().to_path_buf(),
                    ..AppConfig::default()
                })
                .expect("engine config"),
                engine_storage,
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn MediaPool>,
            )
            .await
            .expect("open engine"),
        );

        let mut opts = StorageOptions::in_data_dir(&tmp.path().join("worker"));
        opts.bitmap_flush_interval = Duration::from_secs(60);
        opts.bitmap_flush_batch_size = 1000;
        let worker_storage = StorageHandle::open(opts)
            .await
            .expect("open worker storage");
        let mut task = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            1_048_576,
            1_700_000_000,
        );
        task.state = TransferState::Paused;
        worker_storage.upsert_task(&task).await.expect("seed task");

        let worker_cancel = CancelToken::new();
        let worker = spawn_worker(
            Arc::clone(&engine),
            worker_storage.clone(),
            TuiConfig::default(),
            worker_cancel.clone(),
        );

        // Saturate the worker's bounded update channel without draining `worker.update_rx`,
        // then emit real engine events so `Worker::on_event` blocks in `tx.send(...).await`.
        for _ in 0..90 {
            worker
                .cmd_tx
                .send(UiCommand::RefreshAll)
                .await
                .expect("send refresh");
        }
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).expect("create out dir");
        let _ = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some("tiny.bin".to_string()),
                        mime_type: None,
                        size: Some(1024),
                        location: backend.doc_location(1),
                        origin: OriginRef::Unknown,
                    },
                    base_dir: out_dir,
                    relative_path: std::path::PathBuf::from("tiny.bin"),
                    create_base_dir: false,
                    overwrite: true,
                    restart: true,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("tiny download");
        tokio::time::sleep(Duration::from_millis(50)).await;

        worker_storage
            .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
            .await
            .expect("mark chunk");
        assert_eq!(worker_storage.metrics().pending_overlay_bitmaps, 1);

        shutdown_worker_handle(&worker_cancel, worker).await;
        assert_eq!(
            worker_storage.metrics().pending_overlay_bitmaps,
            0,
            "dropping update_rx before shutdown must unblock send().await so storage flushes"
        );
        worker_storage.shutdown().await.expect("shutdown storage");
        if let Ok(eng) = Arc::try_unwrap(engine) {
            eng.shutdown().await.expect("shutdown engine");
        }
    }

    #[tokio::test]
    async fn shutdown_worker_aborts_and_awaits_timed_out_task() {
        let held = Arc::new(());
        let held_in_worker = Arc::clone(&held);
        let worker_cancel = CancelToken::new();
        let mut join_handle = tokio::spawn(async move {
            let _keep = held_in_worker;
            std::future::pending::<()>().await;
        });

        shutdown_worker(&worker_cancel, &mut join_handle).await;
        assert!(worker_cancel.is_cancelled());
        assert_eq!(
            Arc::strong_count(&held),
            1,
            "stalled worker task must be aborted and dropped before shutdown_worker returns"
        );
    }
}
