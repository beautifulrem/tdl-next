use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, LinkTarget, MediaDescriptor, Namespace, OriginRef, PeerIdKind};
use tdl_engine::{
    AdaptiveConcurrencyController, AdaptiveConfig, CancelToken, ChatExportOptions, ChatExportType,
    DownloadOptions, EngineConfig, EngineError, EngineEvent, EngineHandle, ForwardMode,
    ForwardOptions, KernelDownloadRequest, KernelUploadRequest, ServeMediaEntry, UploadOptions,
};
use tdl_protocol::{
    BackendConfig, FileLocation, GrammersBackend, MediaPool, MtprotoBackend,
    PeerRefData as ProtoPeerRef, ProtocolError,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tempfile::tempdir;
use tokio::sync::Mutex as TokioMutex;

use crate::adversarial_mock::{AdversarialMock, open_mock_engine};

#[tokio::test]
async fn g07_acquire_lane_dc_flood_wait_recovers_in_download_upload_and_serve() {
    let payload = vec![0x33u8; 16_384];
    let loc = FileLocation::Document {
        dc_id: 2,
        id: 9912,
        access_hash: 555_555,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    // 1. Download (known-size) with home_dc (1) exportAuthorization + foreign dc (2) importAuthorization floods
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![
                ProtocolError::DcFloodWait {
                    dc_id: 1,
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::DcFloodWait {
                    dc_id: 2,
                    seconds: 1,
                    premium: false,
                },
            ]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let mut events = engine.subscribe();
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some("acq_dl.bin".into()),
                        mime_type: None,
                        size: Some(payload.len() as u64),
                        location: loc.clone(),
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: tmp.path().join("dl_acq"),
                    relative_path: "acq_dl.bin".into(),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("download should retry acquire_lane DcFloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

        let mut saw_dc1 = false;
        let mut saw_dc2 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait {
                dc_id: Some(dc), ..
            } = ev
            {
                if dc == 1 {
                    saw_dc1 = true;
                }
                if dc == 2 {
                    saw_dc2 = true;
                }
            }
        }
        assert!(saw_dc1, "expected RateLimitWait on home DC 1");
        assert!(saw_dc2, "expected RateLimitWait on foreign DC 2");
        engine.shutdown().await.expect("shutdown");
    }

    // 2. Upload with acquire_lane DcFloodWait
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![ProtocolError::DcFloodWait {
                dc_id: 1,
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let up_src = tmp.path().join("up_acq.bin");
        std::fs::write(&up_src, &payload).expect("write upload src");
        let up_res = engine
            .run_upload(
                KernelUploadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    source_path: up_src,
                    upload_name: "up_acq.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    is_photo: false,
                    caption: String::new(),
                    restart: false,
                    pause_on_cancel: true,
                },
                engine.cancel_token(),
            )
            .await
            .expect("upload should retry acquire_lane DcFloodWait");
        assert_eq!(up_res.total_bytes, payload.len() as u64);
        engine.shutdown().await.expect("shutdown");
    }

    // 3. ServeMediaRangeReader with acquire_lane DcFloodWait
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![
                ProtocolError::DcFloodWait {
                    dc_id: 1,
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::DcFloodWait {
                    dc_id: 2,
                    seconds: 1,
                    premium: false,
                },
            ]),
            ..AdversarialMock::default()
        });
        let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let entry = ServeMediaEntry {
            dialog_id: 2001,
            message_id: 11,
            file_name: "acq_serve.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: payload.len() as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("acq_serve.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: loc,
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader_with_options(entry, None);
        let got = reader
            .read_range(0, payload.len(), &engine.cancel_token())
            .await
            .expect("serve range read should retry acquire_lane DcFloodWait");
        assert_eq!(got.as_ref(), payload.as_slice());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn g07_and_g08_real_cluster_protocol_tagging_numeric_resolve_and_noforwards_forward() {
    const TL_HELP_GET_CONFIG: u32 = 0xC4F9_186B;
    const TL_AUTH_EXPORT_AUTHORIZATION: u32 = 0xE5BF_FFCD;
    const TL_AUTH_IMPORT_AUTHORIZATION: u32 = 0xA57A_7DAD;
    const TL_CHANNELS_GET_CHANNELS: u32 = 0x0A7F_6BBB;
    const TL_MESSAGES_GET_DIALOGS: u32 = 0xA0F4_CB4F;

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(32_768, 0x5A);
    let loc = cluster
        .seed_file(50_701, payload.clone())
        .await
        .with_dc_id(2);
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Restricted Channel".into(),
            username: Some("restr2001".into()),
            broadcast: true,
            megagroup: false,
            noforwards: true,
            forum: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 11,
            peer_id: 2001,
            grouped_id: None,
            text: "restricted media".into(),
            file_id: 50_701,
            file_name: "g07_g08.bin".into(),
            dc_id: 2,
            file_ref: vec![1, 2, 3],
        })
        .await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let mut cfg = EngineConfig::from_app_config(app).expect("cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                endpoint_override: Some((1, cluster.dc1_primary.addr)),
                test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
                test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
                ..cfg.to_backend_config()
            },
        )
        .await
        .expect("connect"),
    );
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");
    let mut events = engine.subscribe();

    // 1. real TL exportAuthorization (home DC 1) + importAuthorization (foreign DC 2) + help.getConfig (home DC 1)
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_HELP_GET_CONFIG, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_AUTH_EXPORT_AUTHORIZATION, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_AUTH_IMPORT_AUTHORIZATION, vec![(1, false)]);
        })
        .await;

    let dl_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("real_g07.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Message {
                        peer: ProtoPeerRef {
                            id: 2001,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(200_111),
                        },
                        message_id: 11,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: tmp.path().join("dl_real_g07"),
                relative_path: "real_g07.bin".into(),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("foreign-DC download should recover across help.getConfig, exportAuthorization, importAuthorization FloodWaits");
    assert_eq!(std::fs::read(&dl_res.destination).expect("read"), payload);

    let mut saw_dc1 = false;
    let mut saw_dc2 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 1 {
                saw_dc1 = true;
            }
            if dc == 2 {
                saw_dc2 = true;
            }
        }
    }
    assert!(
        saw_dc1,
        "expected home DC 1 RateLimitWait for getConfig/exportAuthorization"
    );
    assert!(
        saw_dc2,
        "expected foreign DC 2 RateLimitWait for importAuthorization"
    );

    // 2. resolve_peer(NumericId(2001)) must propagate FloodWait instead of returning NotFound,
    //    so export_chat -c 2001 retries and succeeds.
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_CHANNELS_GET_CHANNELS, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_MESSAGES_GET_DIALOGS, vec![(1, false)]);
        })
        .await;
    let export_out = tmp.path().join("g08_numeric.json");
    let exported = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("2001".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                output: export_out,
                ..ChatExportOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export_chat by numeric ID must retry FloodWait instead of failing NotFound");
    assert_eq!(exported.exported_count, 1);

    // 3. submit_forward dry-run on noforwards=true channel with FloodWait on messages.getDialogs
    //    must retry and plan ForwardMode::Clone (never Direct) with populated From metadata.
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_MESSAGES_GET_DIALOGS, vec![(1, false)]);
        })
        .await;
    let fwd = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/restr2001/11".to_string()],
                to: Some("restr2001".to_string()),
                dry_run: true,
                ..ForwardOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward dry-run should retry list_dialogs FloodWait");
    assert_eq!(fwd.dry_run_items.len(), 1);
    assert_eq!(fwd.dry_run_items[0].mode, ForwardMode::Clone);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn g11_resolve_peer_propagates_errors_and_rejects_invalid_targets() {
    let payload = vec![0x42u8; 4096];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        disable_cdn_redirect: true,
        skip_initial_faults: true,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let cancel = CancelToken::new();

    // 1. forward --to unambiguous & bare uncached peer targets under AuthKeyDuplicated -> AuthRequired
    for to_target in [
        "@uncached_chan",
        "https://t.me/uncached_chan",
        "tg://resolve?domain=uncached_chan",
        "987654321",
        "uncached_chan",
    ] {
        mock.resolve_peer_errors
            .lock()
            .await
            .push(ProtocolError::AuthKeyDuplicated);
        let err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/advchan/11".to_string()],
                    to: Some(to_target.to_string()),
                    dry_run: true,
                    ..ForwardOptions::default()
                },
                cancel.clone(),
            )
            .await
            .expect_err("AuthKeyDuplicated must propagate for --to peer target");
        assert!(
            matches!(err, EngineError::AuthError(_)),
            "expected AuthError for forward --to '{to_target}', got {err:?}"
        );
    }

    // 2. upload --chat nonexistent_peer under USERNAME_NOT_OCCUPIED -> NotFound
    let up_file = tmp.path().join("advchan.bin");
    std::fs::write(&up_file, &payload).expect("write upload sample");
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::NotFound("USERNAME_NOT_OCCUPIED".to_string()));
    let not_found_err = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file.clone()],
                chat: Some("nonexistent_peer".to_string()),
                ..UploadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect_err("USERNAME_NOT_OCCUPIED must propagate as NotFound");
    assert!(
        matches!(not_found_err, EngineError::NotFound(_)),
        "expected NotFound for upload --chat nonexistent_peer, got {not_found_err:?}"
    );

    // 3. Valid typed upload --chat and forward --to --topic succeed
    let up_ok = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file],
                chat: Some("advchan".to_string()),
                ..UploadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("upload --chat advchan should succeed");
    assert_eq!(up_ok.uploaded.len(), 1);

    let fwd_ok = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/advchan/11".to_string()],
                to: Some("advchan".to_string()),
                topic_id: Some(4),
                dry_run: true,
                ..ForwardOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("forward --to advchan --topic 4 should succeed");
    assert_eq!(fwd_ok.dry_run_count, 1);
    assert_eq!(fwd_ok.dry_run_items[0].topic_id, Some(4));

    // Malformed / expression-like peer strings fail fast with InvalidInput (not NotFound)
    for bad_target in ["1 + ", r#"{ Peer: "advchan" }"#, "From.ID", "@bad peer"] {
        let bad_err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/advchan/11".to_string()],
                    to: Some(bad_target.to_string()),
                    dry_run: true,
                    ..ForwardOptions::default()
                },
                cancel.clone(),
            )
            .await
            .expect_err("malformed peer target must fail");
        assert!(
            matches!(bad_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for '{bad_target}', got {bad_err:?}"
        );
    }

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g12_dl_export_file_propagates_auth_required_without_numeric_id_fallback() {
    let payload = vec![0x61u8; 4096];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        disable_cdn_redirect: true,
        skip_initial_faults: true,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let export_path = tmp.path().join("g12_export.json");
    std::fs::write(
        &export_path,
        r#"{"id": 2001, "messages": [{"id": 11, "type": "message", "file": "g12.bin"}]}"#,
    )
    .expect("write export json");

    // 1x AuthKeyDuplicated on ChannelId(2001) must fail immediately with AuthRequired,
    // without falling back to LinkTarget::NumericId(2001).
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::AuthKeyDuplicated);

    let err = engine
        .submit_download(
            DownloadOptions {
                namespace: Namespace::new("g12_uncached").expect("ns"),
                dir: tmp.path().join("dl_auth"),
                sources: vec![export_path.display().to_string()],
                ..DownloadOptions::default()
            },
            CancelToken::new(),
        )
        .await
        .expect_err("AuthKeyDuplicated on ChannelId must not fall back to NumericId");
    assert!(
        matches!(err, EngineError::AuthError(_)),
        "expected AuthError, got {err:?}"
    );
    let recorded = mock.resolve_peer_targets.lock().await.clone();
    assert_eq!(recorded, vec![LinkTarget::ChannelId(2001)]);

    // Verify genuine NotFound on ChannelId(2001) still falls back to NumericId(2001) and succeeds.
    mock.resolve_peer_targets.lock().await.clear();
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::NotFound("CHANNEL_INVALID".to_string()));
    let ok = engine
        .submit_download(
            DownloadOptions {
                namespace: Namespace::new("g12_fallback").expect("ns"),
                dir: tmp.path().join("dl_fallback"),
                sources: vec![export_path.display().to_string()],
                ..DownloadOptions::default()
            },
            CancelToken::new(),
        )
        .await
        .expect("NotFound on ChannelId should fall back to NumericId");
    assert_eq!(ok.completed.len(), 1);
    let recorded_fallback = mock.resolve_peer_targets.lock().await.clone();
    assert_eq!(
        recorded_fallback,
        vec![LinkTarget::ChannelId(2001), LinkTarget::NumericId(2001)]
    );

    engine.shutdown().await.expect("shutdown");
}

#[test]
fn tier5_adaptive_sub_4ms_min_rtt_backs_off_on_spikes_and_ignores_loopback_jitter() {
    let cfg = AdaptiveConfig {
        enabled: true,
        min_workers: 1,
        max_workers: 12,
        rtt_spike_factor_num: 5,
        rtt_spike_factor_den: 2,
        increase_streak: 4,
    };
    let ctrl = AdaptiveConcurrencyController::new(cfg);

    // 1. Sub-4ms loopback jitter (0ms..=3ms) must never falsely trigger RTT-spike backoff.
    for i in 0..28u64 {
        ctrl.on_chunk_success(1, Duration::from_millis(i % 4), 524_288);
    }
    assert_eq!(ctrl.target_workers(1, 12), 9);

    // 2. Ramp up on steady 2ms RTT (min_rtt == 2), then feed sustained 1000ms RTT spikes.
    for _ in 0..28 {
        ctrl.on_chunk_success(2, Duration::from_millis(2), 524_288);
    }
    let before = ctrl.target_workers(2, 12);
    assert_eq!(before, 9);
    for _ in 0..5 {
        ctrl.on_chunk_success(2, Duration::from_millis(1000), 524_288);
    }
    let after = ctrl.target_workers(2, 12);
    assert!(
        after < before,
        "expected target_workers to decrease from {before} after 1000ms spikes with min_rtt=2ms, got {after}"
    );
}
