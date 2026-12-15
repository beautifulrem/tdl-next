mod accounts;
mod transfers;

use tdl_core::{TransferId, TransferKind, TransferTask};
use tdl_engine::{DcPoolTelemetry, TaskProgressSnapshot};
use tdl_engine::{EngineEvent, QrStepOutcome};
use tdl_protocol::{DialogSummary, MessageSummary, PeerIdKind, PeerRefData};
use tdl_storage::TransferHistoryEntry;

use super::*;
use crate::config::TuiColorMode;

#[test]
fn queue_lists_only_unfinished_tasks() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let tasks = [
        TransferState::Paused,
        TransferState::Failed,
        TransferState::Completed,
        TransferState::Canceled,
    ]
    .map(|state| {
        let mut task = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            10,
            1_700_000_000,
        );
        task.state = state;
        task
    });
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: Namespace::default(),
        tasks: tasks.to_vec(),
    });
    app.set_view(TuiView::Queue);
    let mut shown: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.state).collect();
    shown.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(shown, [TransferState::Failed, TransferState::Paused]);
    app.move_selection(10);
    assert_eq!(
        app.transfers.queue_selected, 1,
        "selection must clamp to the shown rows"
    );
}

#[test]
fn info_toasts_expire_and_errors_stay() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    for is_error in [false, true] {
        app.status = Some(StatusBanner {
            is_error,
            message: "saved".into(),
        });
        let expired = (0..=TOAST_TICKS).any(|_| app.on_tick());
        assert_eq!(expired, !is_error);
        assert_eq!(app.status.is_none(), !is_error);
    }
}

#[test]
fn state_changes_keep_queue_rows_in_place() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let tasks: Vec<TransferTask> = (0..3)
        .map(|i| {
            let mut task =
                TransferTask::new(Namespace::default(), TransferKind::Download, 10, 1_000 + i);
            task.state = TransferState::Queued;
            task
        })
        .collect();
    let ids: Vec<_> = tasks.iter().map(|t| t.id).collect();
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: Namespace::default(),
        tasks,
    });
    app.set_view(TuiView::Queue);
    app.move_selection(2);
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: ids[2],
        from: Some(TransferState::Queued),
        to: TransferState::Paused,
        reason: None,
        at_ms: 9_999,
    });
    let order: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.id).collect();
    assert_eq!(order, ids, "rows stay in creation order");
    assert_eq!(
        app.selected_task_id(),
        Some(ids[2]),
        "cursor stays on the paused task"
    );
}

#[test]
fn dialogs_and_chat_media_key_by_peer_kind_and_id() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let user_peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::User,
        access_hash: Some(11),
    };
    let chan_peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(22),
    };

    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: Namespace::default(),
        dialogs: vec![
            DialogSummary {
                peer: user_peer.clone(),
                title: "User 2001".to_string(),
                username: None,
                is_forum: false,
                is_broadcast: false,
                is_megagroup: false,
                noforwards: false,
            },
            DialogSummary {
                peer: chan_peer.clone(),
                title: "Channel 2001".to_string(),
                username: None,
                is_forum: false,
                is_broadcast: true,
                is_megagroup: false,
                noforwards: false,
            },
        ],
        error: None,
    });

    app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
        before: 0,
        namespace: Namespace::default(),
        peer: chan_peer.clone(),
        topics: Vec::new(),
        messages: vec![MessageSummary {
            id: 99,
            peer: chan_peer,
            from_id: None,
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: None,
            date: 1_700_000_000,
            text: "channel msg".to_string(),
            media: None,
            views: None,
            forwards: None,
            mentioned: false,
            silent: false,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
        }],
        error: None,
    });

    assert!(
        !app.chats.dialogs[0].loaded,
        "User 2001 must remain unloaded"
    );
    assert!(app.chats.dialogs[0].messages.is_empty());
    assert!(
        app.chats.dialogs[1].loaded,
        "Channel 2001 must receive messages"
    );
    assert_eq!(app.chats.dialogs[1].scanned, 1);
    assert!(app.chats.dialogs[1].messages.is_empty());
    assert_eq!(app.chats.dialogs[1].dialog.peer, user_peer_or_chan(true));
}

#[test]
fn list_filters_match_the_state_words_on_screen() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    app.transfers.history.push(TransferHistoryEntry {
        id: 1,
        task_id: TransferId::new(),
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        final_state: TransferState::Completed,
        destination: Some(std::path::PathBuf::from("photo.jpg")),
        total_bytes: 10,
        duration_ms: 1_000,
        completed_at_ms: 1_700_000_000,
        error_summary: None,
    });
    let mut waiting = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        10,
        1_700_000_000,
    );
    waiting.state = TransferState::WaitingRateLimit;
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: Namespace::default(),
        tasks: vec![waiting],
    });

    app.filter_query = "done".to_string();
    assert_eq!(app.filtered_history().len(), 1, "History shows `done`");
    app.filter_query = "rate limited".to_string();
    assert_eq!(app.filtered_queue_tasks().len(), 1);
    assert_eq!(app.filtered_active_transfers().len(), 1);
    app.filter_query = "completed".to_string();
    assert!(
        app.filtered_history().is_empty(),
        "internal names stay hidden"
    );
}

#[test]
fn tasks_without_a_name_show_the_same_label_in_every_view() {
    for kind in [
        TransferKind::Download,
        TransferKind::Upload,
        TransferKind::Forward,
    ] {
        let task = TransferTask::new(Namespace::default(), kind, 10, 1_700_000_000);
        assert_eq!(
            task_name(&task),
            format!("task-{}", &task.id.to_string()[..8]),
            "{kind:?}"
        );
    }
}

/// One update of each namespaced kind, tagged with `ns`. `AuthPasswordRequired` is left
/// out: its 2FA challenge can only be built by the engine.

const fn user_peer_or_chan(is_chan: bool) -> PeerRefData {
    PeerRefData {
        id: 2001,
        kind: if is_chan {
            PeerIdKind::Channel
        } else {
            PeerIdKind::User
        },
        access_hash: Some(if is_chan { 22 } else { 11 }),
    }
}

#[test]
fn network_metrics_poll_preserves_probed_ntp_offset_from_diagnostics() {
    let ns = Namespace::default();
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    // Initial backfill from startup engine offset works when no offset is cached yet.
    app.apply_worker_update(WorkerUpdate::NetworkMetricsLoaded {
        namespace: ns.clone(),
        pool: tdl_engine::DcPoolTelemetry::default(),
        ntp_offset_ms: Some(150),
    });
    assert_eq!(app.network.ntp_offset_ms, Some(150));

    // A freshly probed diagnostics report updates the displayed offset.
    let doctor = Box::new(tdl_engine::DoctorReport {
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
            probe_offset_ms: Some(-42),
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
    });
    app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
        namespace: ns.clone(),
        pool: tdl_engine::DcPoolTelemetry::default(),
        ntp_offset_ms: Some(-42),
        doctor: Some(doctor.clone()),
        error: None,
    });
    assert_eq!(app.network.ntp_offset_ms, Some(-42));

    // Periodic metrics polls (both None and stale startup Some(150)) and failed diagnostics
    // probes must NOT overwrite the freshly probed offset.
    for stale in [None, Some(150)] {
        app.apply_worker_update(WorkerUpdate::NetworkMetricsLoaded {
            namespace: ns.clone(),
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: stale,
        });
        assert_eq!(app.network.ntp_offset_ms, Some(-42));
    }
    app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
        namespace: ns.clone(),
        pool: tdl_engine::DcPoolTelemetry::default(),
        ntp_offset_ms: Some(150),
        doctor: None,
        error: Some("probe failed".to_string()),
    });
    assert_eq!(app.network.ntp_offset_ms, Some(-42));

    // A diagnostics report whose SNTP probe errored (probe_offset_ms = None) must also
    // preserve the previously probed offset instead of reverting to None or stale startup data.
    let mut failed_probe_doctor = doctor.clone();
    failed_probe_doctor.ntp.probe_offset_ms = None;
    failed_probe_doctor.ntp.probe_error = Some("sntp timeout".to_string());
    for fallback in [None, Some(150)] {
        app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
            namespace: ns.clone(),
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: fallback,
            doctor: Some(failed_probe_doctor.clone()),
            error: None,
        });
        assert_eq!(app.network.ntp_offset_ms, Some(-42));
    }

    // A later successful diagnostics probe updates the offset again.
    let mut next_doctor = doctor;
    next_doctor.ntp.probe_offset_ms = Some(15);
    app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
        namespace: ns,
        pool: tdl_engine::DcPoolTelemetry::default(),
        ntp_offset_ms: Some(15),
        doctor: Some(next_doctor),
        error: None,
    });
    assert_eq!(app.network.ntp_offset_ms, Some(15));
}
