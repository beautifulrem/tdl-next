use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef};
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, ChatUsersOptions, DcCooldownInfo,
    DownloadOptions, EngineConfig, EngineError, EngineEvent, RateLimitKind,
};
use tdl_protocol::ProtocolError;
use tempfile::tempdir;
use tokio::sync::Mutex as TokioMutex;

use crate::adversarial_mock::{AdversarialMock, FLOOD_WAIT, dc_flood_wait, open_mock_engine};
use crate::common::{download_request, file_media, open_engine};

fn cdn_media(name: &str, id: i64, size: usize) -> MediaDescriptor {
    file_media(name, size as u64, AdversarialMock::document(id))
}

async fn check_cdn_flood(
    error: ProtocolError,
    expected_dc: i32,
    media: MediaDescriptor,
    payload: &[u8],
) {
    let mock = Arc::new(AdversarialMock {
        payload: payload.to_vec(),
        cdn_errors: TokioMutex::new(vec![error]),
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(mock).await;
    let mut events = engine.subscribe();
    let req = download_request(tmp.path().join("dl"), media);
    let res = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("recover after flood wait");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    crate::common::assert_cooldown_dcs(&mut events, &[expected_dc]);
    // Only the affected DC's AIMD window should shrink.
    for dc in [2, 203] {
        let workers = if dc == expected_dc { 1 } else { 2 };
        assert_eq!(
            engine.pool().adaptive().target_workers(dc, 4),
            workers,
            "DC {dc}"
        );
    }
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g02_scheduler_cdn_flood_wait_attributes_cooldown_and_aimd_to_redirect_dc() {
    let payload = vec![0x5A; 65_536];
    for error in [dc_flood_wait(203), FLOOD_WAIT] {
        let media = cdn_media("cdn_flood.bin", 9901, payload.len());
        check_cdn_flood(error, 203, media, &payload).await;
    }
}

#[tokio::test]
async fn g02_scheduler_master_dc_hash_or_reupload_flood_targets_master_dc() {
    let payload = vec![0x7B; 16_384];
    let media = cdn_media("cdn_master_flood.bin", 9902, payload.len());
    check_cdn_flood(dc_flood_wait(2), 2, media, &payload).await;
}

#[tokio::test]
async fn g02_serve_range_reader_cdn_flood_attributes_cooldown_to_redirect_dc() {
    let payload = vec![0x3Cu8; 32_768];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_errors: TokioMutex::new(vec![dc_flood_wait(203)]),
        ..AdversarialMock::default()
    });
    let (_tmp, engine) = open_mock_engine(mock).await;
    let mut events = engine.subscribe();

    let entry =
        crate::common::serve_entry(2001, 11, cdn_media("serve_cdn.bin", 9903, payload.len()));
    let reader = engine.open_serve_reader_with_options(entry, None);
    let data = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await
        .expect("serve range read should recover after CDN flood wait");
    assert_eq!(data.as_ref(), payload.as_slice());

    crate::common::assert_cooldown_dcs(&mut events, &[203]);

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g06_dl_and_chat_metadata_rpcs_retry_on_flood_and_preserve_permission_skip() {
    let payload = vec![0x99u8; 8192];
    let expected_sha = Sha256::digest(&payload);
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let cancel = CancelToken::new();

    // 1. submit_download: hits FloodWait on resolve_peer, get_linked_chat, and get_messages
    let dl_dir = tmp.path().join("dl_g06");
    let dl_res = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/2001/11?comment=12".to_string()],
                ..DownloadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("submit_download should retry metadata flood waits");
    assert_eq!(dl_res.completed.len(), 1);
    let got_bytes = std::fs::read(&dl_res.completed[0].destination).expect("read dl");
    assert_eq!(Sha256::digest(&got_bytes), expected_sha);

    // 2. list_chats: hits FloodWait on list_dialogs and list_forum_topics
    let chats = engine
        .list_chats(None, None, &cancel)
        .await
        .expect("list_chats should retry flood waits");
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].topics.len(), 1);

    // 3. export_chat (history & replies): hits FloodWait on get_history and get_replies
    let hist_out = tmp.path().join("hist.json");
    let hist = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("advchan".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                output: hist_out,
                ..ChatExportOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("export_chat history should retry flood wait");
    assert_eq!(hist.exported_count, 1);

    let rep_out = tmp.path().join("replies.json");
    let rep = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("advchan".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                thread: Some(5),
                output: rep_out,
                ..ChatExportOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("export_chat replies should retry flood wait");
    assert_eq!(rep.exported_count, 1);

    // 4. export_users: hits FloodWait on list_participants AND preserves PermissionDenied bucket skip
    let users_out = tmp.path().join("users.json");
    let users = engine
        .export_users(
            ChatUsersOptions {
                chat: "advchan".to_string(),
                output: users_out,
                raw: false,
            },
            cancel,
        )
        .await
        .expect("export_users should retry flood wait and skip PermissionDenied bucket");
    assert_eq!(users.users_count, 1);
    assert_eq!(users.skipped_buckets, vec!["kicked".to_string()]);

    assert!(mock.resolve_peer_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_messages_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_linked_chat_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_dialogs_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_topics_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_history_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_replies_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_participants_calls.load(Ordering::Acquire) >= 2);

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g07_file_ref_refresh_flood_wait_recovers_without_burning_refresh_budget() {
    let payload = vec![0x4Du8; 32_768];
    let origin = OriginRef::Message {
        peer: AdversarialMock::channel_peer(),
        message_id: 11,
    };
    let loc = AdversarialMock::document(9911).with_file_reference(vec![9, 9, 9]);

    let flooded = |waits: usize| {
        Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![FLOOD_WAIT; waits]),
            ..AdversarialMock::default()
        })
    };
    let media = |name: &str, size| MediaDescriptor {
        file_name: Some(name.into()),
        mime_type: Some("application/octet-stream".into()),
        size,
        location: loc.clone(),
        origin: origin.clone(),
    };

    // 1. Known-size download: FILE_REFERENCE_EXPIRED + 2x untagged FloodWait(1) on refresh
    //    must succeed even with max_file_ref_refreshes = 1 and record cooldown on home_dc (1).
    {
        let mock = flooded(2);
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        };
        let mut cfg = EngineConfig::from_app_config(app).expect("cfg");
        cfg.disk.progress_emit_interval = Duration::ZERO;
        cfg.max_file_ref_refreshes = 1;
        let engine = open_engine(&data_dir, cfg, &mock.as_backend()).await;
        let mut events = engine.subscribe();

        let res = engine
            .run_download(
                download_request(
                    tmp.path().join("dl"),
                    media("fr_flood.bin", Some(payload.len() as u64)),
                ),
                engine.cancel_token(),
            )
            .await
            .expect("known-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        assert_eq!(mock.refresh_file_ref_calls.load(Ordering::Acquire), 3);

        crate::common::assert_cooldown_dcs(&mut events, &[1]);
        engine.shutdown().await.expect("shutdown");
    }

    // 2. Unknown-size download (`size: None`): FILE_REFERENCE_EXPIRED + FloodWait(1)
    {
        let (tmp, engine) = open_mock_engine(flooded(1)).await;
        let res = engine
            .run_download(
                download_request(tmp.path().join("dl_unk"), media("fr_unknown.bin", None)),
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        engine.shutdown().await.expect("shutdown");
    }

    // 3. ServeMediaRangeReader: FILE_REFERENCE_EXPIRED + FloodWait(1) on refresh
    {
        let (_tmp, engine) = open_mock_engine(flooded(1)).await;
        let entry =
            crate::common::serve_entry(2001, 11, media("fr_serve.bin", Some(payload.len() as u64)));
        let reader = engine.open_serve_reader_with_options(entry, None);
        let got = reader
            .read_range(0, payload.len(), &engine.cancel_token())
            .await
            .expect("serve range read should recover from refresh FloodWait");
        assert_eq!(got.as_ref(), payload.as_slice());
        engine.shutdown().await.expect("shutdown");
    }
}

/// A single chunk succeeds as soon as the ordered list of waits runs out.
async fn download_through_chunk_waits(
    retries: u32,
    errors: Vec<ProtocolError>,
) -> (
    Result<(), EngineError>,
    Vec<EngineEvent>,
    Vec<DcCooldownInfo>,
) {
    let mock = Arc::new(AdversarialMock {
        payload: vec![0x3C; 65_536],
        disable_cdn_redirect: true,
        get_file_errors: TokioMutex::new(errors),
        ..AdversarialMock::default()
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let mut cfg = EngineConfig::from_app_config(app).expect("cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    cfg.max_chunk_retries = retries;
    let engine = open_engine(&data_dir, cfg, &mock.as_backend()).await;
    let mut events = engine.subscribe();

    let req = download_request(
        tmp.path().join("dl"),
        cdn_media("chunk_flood.bin", 9921, mock.payload.len()),
    );
    let res = engine
        .run_download(req, engine.cancel_token())
        .await
        .map(|result| {
            assert_eq!(
                std::fs::read(&result.destination).expect("download"),
                mock.payload
            );
        });
    assert!(
        mock.get_file_errors.lock().await.is_empty(),
        "missed an injected wait"
    );
    let cooldowns = engine.pool_metrics().await.active_cooldowns;
    let mut seen = Vec::new();
    while !events.is_empty() {
        seen.push(events.try_recv().expect("event"));
    }
    engine.shutdown().await.expect("shutdown");
    (res, seen, cooldowns)
}

#[tokio::test]
async fn persistent_slowmode_wait_on_download_chunk_is_bounded() {
    for retries in [0, 1] {
        let errors = vec![ProtocolError::SlowmodeWait { seconds: 0 }; retries as usize + 1];
        let (result, events, cooldowns) = tokio::time::timeout(
            Duration::from_secs(5),
            download_through_chunk_waits(retries, errors),
        )
        .await
        .expect("persistent slowmode must terminate");
        assert!(
            matches!(result, Err(EngineError::RateLimited { seconds: 0, .. })),
            "{result:?}"
        );
        assert!(cooldowns.is_empty());
        let waits = events
            .iter()
            .filter(|event| matches!(event, EngineEvent::RateLimitWait { .. }))
            .count();
        assert_eq!(waits, retries as usize);
    }
}

#[tokio::test]
async fn a_task_local_slowmode_wait_retries_and_clears_the_wait_state() {
    let (result, events, cooldowns) =
        download_through_chunk_waits(1, vec![ProtocolError::SlowmodeWait { seconds: 0 }]).await;
    result.expect("retried chunk");
    assert!(cooldowns.is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        EngineEvent::RateLimitWait {
            kind: RateLimitKind::SlowmodeWait,
            task_id: Some(_),
            wait_seconds: 1,
            dc_id: None,
            peer_id: None,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        EngineEvent::TaskStateChanged {
            from: Some(tdl_core::TransferState::WaitingRateLimit),
            to: tdl_core::TransferState::Running,
            ..
        }
    )));
}

#[tokio::test]
async fn cancel_during_chunk_slowmode_pauses_without_waiting_for_the_deadline() {
    let (tmp, engine) = open_mock_engine(Arc::new(AdversarialMock {
        disable_cdn_redirect: true,
        get_file_errors: TokioMutex::new(vec![ProtocolError::SlowmodeWait { seconds: 60 }]),
        ..AdversarialMock::default()
    }))
    .await;
    let req = download_request(tmp.path().join("dl"), cdn_media("slow.bin", 9922, 4096));
    let cancel = engine.cancel_token();
    let mut events = engine.subscribe();
    let interrupt = async {
        loop {
            if let EngineEvent::RateLimitWait {
                task_id: Some(id),
                kind: RateLimitKind::SlowmodeWait,
                ..
            } = events.recv().await.expect("event")
            {
                cancel.cancel();
                break id;
            }
        }
    };
    let (result, id) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(engine.run_download(req, cancel.clone()), interrupt)
    })
    .await
    .expect("cancellation must interrupt the wait");
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    let task = engine.get_task(id).await.expect("task").expect("row");
    assert_eq!(task.state, tdl_core::TransferState::Paused);
    assert_eq!(task.rate_limit_until_ms, None);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn flood_premium_wait_on_one_chunk_never_exhausts_the_retry_budget() {
    // Telegram's FLOOD_PREMIUM_WAIT_X throttles accounts without Premium and must be repeated
    // after X seconds, so more consecutive waits than the budget allows still finish the file.
    let premium = ProtocolError::FloodWait {
        seconds: 1,
        premium: true,
    };
    let (res, events, _) = download_through_chunk_waits(3, vec![premium; 4]).await;
    res.expect("FLOOD_PREMIUM_WAIT must be waited out, not charged to the budget");
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            EngineEvent::RateLimitWait {
                dc_id: Some(2),
                premium: true,
                ..
            }
        )),
        "the premium throttle must still be reported as a rate-limit wait"
    );
}

#[tokio::test]
async fn plain_flood_wait_on_one_chunk_still_exhausts_the_retry_budget() {
    let mut waits = vec![FLOOD_WAIT; 3];
    // The final deadline must still apply to other transfers after this one fails.
    waits.push(ProtocolError::FloodWait {
        seconds: 60,
        premium: false,
    });
    let (res, _, cooldowns) = download_through_chunk_waits(3, waits).await;
    assert!(
        cooldowns
            .iter()
            .any(|c| c.dc_id == Some(2) && c.remaining_seconds > 1),
        "{cooldowns:?}"
    );
    let err = res.expect_err("a fourth FLOOD_WAIT on one chunk must exceed a budget of 3");
    assert!(
        matches!(
            err,
            EngineError::RateLimited {
                seconds: 60,
                premium: false
            }
        ),
        "expected RateLimited, got {err:?}"
    );
}
