use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc;

pub(crate) fn mono_app() -> TuiApp {
    TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    )
}

pub(crate) fn doctor_report() -> tdl_engine::DoctorReport {
    tdl_engine::DoctorReport {
        version: "0.1.6".to_string(),
        healthy: true,
        config: tdl_engine::RedactedConfigReport {
            namespace: "default".to_string(),
            data_dir: std::path::PathBuf::from("/tmp/tdln"),
            storage_kind: "sqlite".to_string(),
            app_kind: "builtin".to_string(),
            api_id: 1,
            threads: 4,
            limit: 2,
            pool_size: 4,
            part_size: 524_288,
            reconnect_timeout_ms: None,
            proxy: tdl_engine::RedactedProxyReport {
                kind: "direct".to_string(),
                host: None,
                port: None,
                has_auth: false,
                tls: false,
                tls_verify: true,
                custom_ca_configured: false,
                custom_ca_readable: None,
            },
            ntp_server: Some("pool.ntp.org".to_string()),
            mtproto_endpoint: None,
            update_base_url: None,
        },
        storage: tdl_engine::StorageDiagnostics {
            db_path: std::path::PathBuf::from("/tmp/tdln/tdln.sqlite"),
            db_strict_perms_ok: true,
            db_perm_error: None,
            integrity_check: "ok".to_string(),
            journal_mode: "wal".to_string(),
            schema_version: 1,
            pending_overlay_bitmaps: 0,
            total_writes: 0,
            wal_checkpoint_count: 0,
            namespaces_count: 1,
        },
        secrets: tdl_engine::SecretDiagnostics {
            active_backend: "file".to_string(),
            keyring_probe_ok: false,
            fallback_reason: None,
            stored_accounts_count: 1,
            store_error: None,
        },
        pool: tdl_engine::DcPoolTelemetry::default(),
        ntp: tdl_engine::NtpDiagnostics {
            configured_server: Some("pool.ntp.org".to_string()),
            cached_offset_ms: None,
            probe_server: Some("pool.ntp.org".to_string()),
            probe_offset_ms: None,
            probe_error: None,
        },
        connectivity: tdl_engine::ConnectivityDiagnostics {
            home_dc: 2,
            primary_dc_count: 1,
            media_only_dc_count: 0,
            cdn_dc_count: 0,
            dc_options_ok: true,
            dc_options_error: None,
        },
    }
}

fn worker_channels(
    capacity: usize,
) -> (
    WorkerHandle,
    mpsc::Receiver<UiCommand>,
    mpsc::Sender<WorkerUpdate>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(capacity);
    let (update_tx, update_rx) = mpsc::channel(1);
    let worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    (worker, cmd_rx, update_tx)
}

/// Deliver a worker update after the first frame, then type before the
/// next periodic draw. The single-slot channel synchronizes receipt.
async fn command_between_frames(mut app: TuiApp, update: WorkerUpdate, key: char) -> UiCommand {
    app.config.tick_rate = Duration::from_secs(60);
    app.config.metrics_poll_rate = Duration::from_millis(200);
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
    let (mut worker, mut cmd_rx, update_tx) = worker_channels(8);
    let (ev_tx, ev_rx) = mpsc::channel(1);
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

    let mut app = mono_app();
    let task = |created| {
        let mut t = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, created);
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
    let update = WorkerUpdate::EngineEvent(Box::new(tdl_engine::EngineEvent::TaskStateChanged {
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

pub(crate) fn release_offer(version: &str) -> WorkerUpdate {
    WorkerUpdate::UpdateAvailable(UpdateOffer {
        current: "0.1.6".into(),
        latest: version.into(),
        release_url: String::new(),
        installed_with: "release binary".into(),
        command: None,
    })
}

#[tokio::test]
async fn update_keys_between_frames_apply_to_the_displayed_version() {
    for key in ['y', 's'] {
        let mut app = mono_app();
        app.apply_worker_update(release_offer("0.1.7"));
        app.show_update = true;
        let cmd = command_between_frames(app, release_offer("0.1.8"), key).await;
        assert!(
            matches!((key, &cmd),
                ('y', UiCommand::InstallUpdate {version}) | ('s', UiCommand::SkipUpdate {version})
                if version == "0.1.7"
            ),
            "{cmd:?}"
        );
    }
}

#[test]
fn a_late_skip_result_leaves_a_newer_offer_alone() {
    for result in [Ok(()), Err("could not save")] {
        let mut app = mono_app();
        app.apply_worker_update(release_offer("0.1.7"));
        app.show_update = true;
        let skip = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
        app.handle_key(skip).expect("skip");
        app.apply_worker_update(release_offer("0.1.7"));
        assert!(app.update.is_none());
        app.apply_worker_update(release_offer("0.1.8"));
        app.show_update = true;
        assert!(app.handle_key(skip).is_none());
        app.apply_worker_update(WorkerUpdate::UpdateSkipFinished {
            version: "0.1.7".into(),
            result,
        });
        assert!(
            matches!(app.handle_key(skip), Some(UiCommand::SkipUpdate { version }) if version == "0.1.8")
        );
    }
}

#[tokio::test]
async fn qr_auto_poll_respects_expiry_and_keeps_success_until_the_next_frame() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::QrLogin {
        login_url: Redacted::new("tg://login?token=expired".to_string()),
        expires_unix: 1,
        status: "Waiting for scan".to_string(),
    });
    app.auth.qr_poll_token = 7;
    let (worker, mut cmd_rx, _update_tx) = worker_channels(1);
    let mut last_poll = None;
    let mut last_redraw = Some(Instant::now());

    assert!(
        maybe_poll_qr(&mut app, &worker, false, &mut last_poll, &mut last_redraw),
        "a previously active countdown must repaint once at zero"
    );
    assert!(!maybe_poll_qr(
        &mut app,
        &worker,
        false,
        &mut last_poll,
        &mut last_redraw,
    ));
    assert!(cmd_rx.try_recv().is_err(), "expired QR must not be polled");

    app.auth.modal = Some(AuthModal::QrLogin {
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
    assert!(app.auth.modal.is_none());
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

    let (mut worker, mut cmd_rx, update_tx) = worker_channels(8);
    drop(update_tx);

    let (ev_tx, ev_rx) = mpsc::channel(8);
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
async fn event_loop_paints_the_first_frame_without_input() -> Result<(), Box<dyn std::error::Error>>
{
    let cfg = TuiConfig {
        tick_rate: Duration::from_millis(20),
        ..TuiConfig::default()
    };
    let mut app = TuiApp::new(cfg.clone(), TuiTheme::from_mode(TuiColorMode::Mono));
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let (mut worker, _cmd_rx, _update_tx) = worker_channels(8);
    let (_ev_tx, ev_rx) = mpsc::channel(8);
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
async fn event_loop_rejects_unrepresentable_periods() -> Result<(), Box<dyn std::error::Error>> {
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

        let (mut worker, _cmd_rx, update_tx) = worker_channels(8);
        drop(update_tx);

        let (ev_tx, ev_rx) = mpsc::channel(8);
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

fn full_worker_queue() -> (WorkerHandle, mpsc::Receiver<UiCommand>) {
    let (worker, cmd_rx, _update_tx) = worker_channels(1);
    worker
        .cmd_tx
        .try_send(UiCommand::RefreshTasks)
        .expect("fill the queue");
    (worker, cmd_rx)
}

#[tokio::test]
async fn a_dropped_skip_keeps_the_release_available_for_retry() {
    let mut app = mono_app();
    app.apply_worker_update(release_offer("0.1.7"));
    app.show_update = true;
    let (worker, mut cmd_rx) = full_worker_queue();
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    let cmd = app.handle_key(key('s')).expect("skip");
    assert!(
        !app.status
            .as_ref()
            .is_some_and(|s| s.message.contains("Not offering"))
    );
    let mut closed = false;
    dispatch_user_command(&worker, &mut app, &mut closed, cmd).await;
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
    app.handle_key(key('u'));
    assert!(
        matches!(app.handle_key(key('s')), Some(UiCommand::SkipUpdate {version}) if version == "0.1.7")
    );
}

/// A switch the busy worker queue drops must not leave the UI on an account the worker
/// never moved to, holding every later switch until that account confirms.
#[tokio::test]
async fn a_dropped_account_switch_returns_the_ui_to_the_worker_account() {
    let mut app = mono_app();
    let start = app.active_namespace.clone();
    let other = tdl_core::Namespace::new("other").expect("namespace");
    let (worker, mut cmd_rx) = full_worker_queue();
    let mut worker_closed = false;

    let cmd = app.switch_namespace(other.clone());
    dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
    assert_eq!(app.active_namespace, start);
    assert!(app.accounts.switching_from.is_none());
    assert!(!app.chats.dialogs_loading);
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
    assert_eq!(app.accounts.switching_from, Some(start));
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::SwitchNamespace(ns)) if ns == other));
}

#[tokio::test]
async fn a_dropped_sign_in_command_can_be_retried_without_closing_the_dialog() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+15555550100".into(),
    });
    let (worker, mut cmd_rx) = full_worker_queue();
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

fn render_text(app: &mut TuiApp, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|f| render(f, app)).expect("draw");
    let buf = terminal.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn filtered_empty_states_across_all_five_panes_and_esc_recovery() {
    let cases = [
        (
            TuiView::Transfers,
            "No matching transfers.",
            "Nothing is downloading.",
        ),
        (
            TuiView::Queue,
            "No matching queue tasks.",
            "No unfinished tasks.",
        ),
        (
            TuiView::History,
            "No matching history.",
            "No finished transfers yet.",
        ),
        (
            TuiView::Accounts,
            "No matching accounts.",
            "No accounts yet.",
        ),
        (TuiView::Chats, "No matching chats.", "No chats found."),
    ];

    for (view, filtered_headline, empty_headline) in cases {
        let mut app = mono_app();
        app.set_view(view);
        if view == TuiView::Accounts {
            app.accounts.entries.clear();
        }
        if view == TuiView::Chats {
            app.chats.dialogs_loading = false;
            app.chats.focus = ChatsPaneFocus::ChatsList;
        }

        // Unfiltered truly-empty state preserves original wording.
        let empty_screen = render_text(&mut app, 90, 24);
        assert!(
            empty_screen.contains(empty_headline),
            "{view:?} unfiltered should show {empty_headline:?}:\n{empty_screen}"
        );
        assert!(
            !empty_screen.contains(filtered_headline),
            "{view:?} unfiltered must not show {filtered_headline:?}:\n{empty_screen}"
        );

        // Active filter hiding all rows shows filter-specific headline and Esc hint.
        app.filter_query = "no-such-match".to_string();
        let filtered_screen = render_text(&mut app, 90, 24);
        assert!(
            filtered_screen.contains(filtered_headline),
            "{view:?} filtered should show {filtered_headline:?}:\n{filtered_screen}"
        );
        assert!(
            filtered_screen.contains("Esc clear filter"),
            "{view:?} filtered should show Esc clear filter hint:\n{filtered_screen}"
        );
        assert!(
            !filtered_screen.contains(empty_headline),
            "{view:?} filtered must not show {empty_headline:?}:\n{filtered_screen}"
        );

        // Pressing Esc clears the filter.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            app.filter_query.is_empty(),
            "{view:?} Esc must clear filter"
        );
        let restored_screen = render_text(&mut app, 90, 24);
        assert!(
            restored_screen.contains(empty_headline),
            "{view:?} after Esc should restore unfiltered state:\n{restored_screen}"
        );
    }

    // Chats list pane unfocused while filtered shows `h focus chats` instead of `Esc clear filter`.
    let mut app = mono_app();
    app.set_view(TuiView::Chats);
    app.chats.dialogs_loading = false;
    app.chats.focus = ChatsPaneFocus::MediaList;
    app.filter_query = "absent-chat".to_string();
    let unfocused = render_text(&mut app, 90, 24);
    assert!(
        unfocused.contains("No matching chats."),
        "unfocused filtered chats should show headline:\n{unfocused}"
    );
    assert!(
        unfocused.contains("h focus chats"),
        "unfocused filtered chats should show h focus chats hint:\n{unfocused}"
    );
}

mod shutdown;

#[tokio::test]
async fn deferred_qr_sign_in_does_not_wait_for_a_disconnected_worker() {
    let mut app = mono_app();
    let (worker, mut rx, _updates) = worker_channels(1);
    app.open_deferred_sign_in(SignInIntent::QrLogin);
    assert!(app.auth_pending());
    let mut frame = FrameState::new();
    frame.worker_closed = true;
    frame.apply_updates(&mut app, &worker).await;
    assert!(!app.auth_pending());
    assert!(rx.try_recv().is_err());
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.is_error && s.message.contains("disconnected"))
    );
}

#[tokio::test]
async fn disconnected_worker_cannot_start_sign_in_from_buffered_completions() {
    use crate::state::{PendingSignIn, PendingSignInWait};
    for intent in [
        SignInIntent::PhoneInput,
        SignInIntent::QrLogin,
        SignInIntent::TdataImport,
    ] {
        for cleanup in [true, false] {
            let mut app = mono_app();
            let namespace = app.active_namespace.clone();
            let (worker, mut rx, _updates) = worker_channels(1);
            let mut frame = FrameState::new();
            let wait_for = if cleanup {
                frame.worker_closed = true;
                frame.pending_updates.push(WorkerUpdate::ProfileCleared {
                    namespace: namespace.clone(),
                    req_id: 42,
                });
                PendingSignInWait::ProfileCleared(42)
            } else {
                rx.close();
                frame.pending_updates.push(WorkerUpdate::SessionOpened {
                    namespace: namespace.clone(),
                });
                frame.pending_updates.push(WorkerUpdate::AccountsLoaded {
                    accounts: vec![],
                    namespaces: vec![],
                    revisions: Default::default(),
                    error: None,
                });
                PendingSignInWait::SessionOpened
            };
            app.auth.pending_sign_in = Some(PendingSignIn {
                namespace,
                intent,
                wait_for,
            });
            frame.apply_updates(&mut app, &worker).await;
            assert!(app.auth.modal.is_none());
            assert!(app.auth.pending_sign_in.is_none());
            assert!(!app.auth_pending());
            assert!(rx.try_recv().is_err());
            assert!(
                app.status
                    .as_ref()
                    .is_some_and(|s| s.is_error && s.message.contains("disconnected"))
            );
        }
    }
}

#[tokio::test]
async fn queued_worker_updates_are_drained_after_the_command_receiver_closes() {
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).expect("terminal");
    let mut app = mono_app();
    let (mut worker, cmd_rx, tx) = worker_channels(1);
    drop(cmd_rx);
    let (ev_tx, ev_rx) = mpsc::channel(1);
    let cancel = CancelToken::new();
    let namespace = app.active_namespace.clone();
    let driver = async {
        // More than one draw batch on a one-slot channel. If command closure
        // disables update receipt the producer cannot finish.
        for i in 0..130 {
            tx.send(WorkerUpdate::StatusBanner {
                namespace: namespace.clone(),
                is_error: true,
                message: format!("worker update {i}"),
            })
            .await
            .expect("listen for updates");
        }
        // The channel holds one item. Regaining capacity means the UI has
        // received the last update. A resize applies any pending batch, then
        // closing the ordered event stream exits on the following iteration.
        drop(tx.reserve().await.expect("final update received"));
        ev_tx.send(Ok(Event::Resize(90, 24))).await.expect("redraw");
        drop(ev_tx);
    };
    let ui = run_event_loop_with_terminal(
        &mut terminal,
        &mut app,
        &mut worker,
        &cancel,
        ev_rx,
        EventSignals::none(),
    );
    let (exit, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(ui, driver) })
            .await
            .expect("drain worker");
    assert!(matches!(exit, Ok(TuiExit::Clean)));
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.message == "worker update 129")
    );
}
