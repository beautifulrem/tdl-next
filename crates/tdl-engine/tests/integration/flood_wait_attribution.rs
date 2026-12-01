use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef};
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, ChatUsersOptions, DownloadOptions,
    EngineConfig, EngineError, EngineEvent, ServeMediaEntry,
};
use tdl_protocol::{FileLocation, ProtocolError};
use tempfile::tempdir;
use tokio::sync::{Mutex as TokioMutex, Notify};

use crate::adversarial_mock::{AdversarialMock, MutexFloodMode, open_mock_engine};
use crate::common::{download_request, open_engine};

#[tokio::test]
async fn g02_scheduler_cdn_flood_wait_attributes_cooldown_and_aimd_to_redirect_dc() {
    for mode in [
        MutexFloodMode::CdnDc203Tagged,
        MutexFloodMode::CdnPlainFlood,
    ] {
        let payload = vec![0x5Au8; 65_536];
        let notify = Arc::new(Notify::new());
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            cdn_flood_dc: mode,
            cdn_flood_notify: Arc::clone(&notify),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let mut events = engine.subscribe();

        let dl_dir = tmp.path().join("dl");
        let req = download_request(
            dl_dir,
            MediaDescriptor {
                file_name: Some("cdn_flood.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: FileLocation::Document {
                    dc_id: 2,
                    id: 9901,
                    access_hash: 555_555,
                    file_reference: vec![1, 2, 3],
                    thumb_size: None,
                },
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        );

        let res = engine
            .run_download(req, engine.cancel_token())
            .await
            .expect("CDN download should recover after 1s flood wait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

        let mut saw_203 = false;
        let mut saw_2 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait {
                dc_id: Some(dc), ..
            } = ev
            {
                if dc == 203 {
                    saw_203 = true;
                }
                if dc == 2 {
                    saw_2 = true;
                }
            }
        }
        assert!(saw_203, "expected RateLimitWait on CDN DC 203 ({mode:?})");
        assert!(
            !saw_2,
            "master DC 2 must NOT receive CDN getCdnFile RateLimitWait ({mode:?})"
        );
        // AIMD cwnd reduced on 203 (2 -> 1), untouched on 2 (still 2)
        assert_eq!(engine.pool().adaptive().target_workers(203, 4), 1);
        assert_eq!(engine.pool().adaptive().target_workers(2, 4), 2);

        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn g02_scheduler_master_dc_hash_or_reupload_flood_targets_master_dc() {
    let payload = vec![0x7Bu8; 16_384];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::MasterDc2Tagged,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let mut events = engine.subscribe();

    let req = download_request(
        tmp.path().join("dl"),
        MediaDescriptor {
            file_name: Some("cdn_master_flood.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: FileLocation::Document {
                dc_id: 2,
                id: 9902,
                access_hash: 555_555,
                file_reference: vec![1, 2, 3],
                thumb_size: None,
            },
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    );

    let res = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("should recover after master DC flood wait");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

    let mut saw_2 = false;
    let mut saw_203 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 2 {
                saw_2 = true;
            }
            if dc == 203 {
                saw_203 = true;
            }
        }
    }
    assert!(
        saw_2,
        "master DC 2 should receive hash/reupload RateLimitWait"
    );
    assert!(
        !saw_203,
        "CDN DC 203 should NOT receive master DC RateLimitWait"
    );
    assert_eq!(engine.pool().adaptive().target_workers(2, 4), 1);

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g02_serve_range_reader_cdn_flood_attributes_cooldown_to_redirect_dc() {
    let payload = vec![0x3Cu8; 32_768];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::CdnDc203Tagged,
        ..AdversarialMock::default()
    });
    let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let mut events = engine.subscribe();

    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 11,
        file_name: "serve_cdn.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("serve_cdn.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: FileLocation::Document {
                dc_id: 2,
                id: 9903,
                access_hash: 555_555,
                file_reference: vec![1, 2, 3],
                thumb_size: None,
            },
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = engine.open_serve_reader_with_options(entry, None);
    let data = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await
        .expect("serve range read should recover after CDN flood wait");
    assert_eq!(data.as_ref(), payload.as_slice());

    let mut saw_203 = false;
    let mut saw_2 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 203 {
                saw_203 = true;
            }
            if dc == 2 {
                saw_2 = true;
            }
        }
    }
    assert!(saw_203, "ServeMediaRangeReader must wait on CDN DC 203");
    assert!(!saw_2, "ServeMediaRangeReader must NOT cool master DC 2");

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g06_dl_and_chat_metadata_rpcs_retry_on_flood_and_preserve_permission_skip() {
    let payload = vec![0x99u8; 8192];
    let expected_sha = Sha256::digest(&payload);
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::None,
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
        .list_chats(&cancel)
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
    let loc = FileLocation::Document {
        dc_id: 2,
        id: 9911,
        access_hash: 555_555,
        file_reference: vec![9, 9, 9],
        thumb_size: None,
    };

    // 1. Known-size download: FILE_REFERENCE_EXPIRED + 2x untagged FloodWait(1) on refresh
    //    must succeed even with max_file_ref_refreshes = 1 and record cooldown on home_dc (1).
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![
                ProtocolError::FloodWait {
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::FloodWait {
                    seconds: 1,
                    premium: false,
                },
            ]),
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
        cfg.max_file_ref_refreshes = 1;
        let engine = open_engine(&data_dir, cfg, &mock.as_backend()).await;
        let mut events = engine.subscribe();

        let res = engine
            .run_download(
                download_request(
                    tmp.path().join("dl"),
                    MediaDescriptor {
                        file_name: Some("fr_flood.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(payload.len() as u64),
                        location: loc.clone(),
                        origin: origin.clone(),
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                ),
                engine.cancel_token(),
            )
            .await
            .expect("known-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        assert_eq!(mock.refresh_file_ref_calls.load(Ordering::Acquire), 3);

        let mut saw_home_dc_1 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait { dc_id: Some(1), .. } = ev {
                saw_home_dc_1 = true;
            }
        }
        assert!(
            saw_home_dc_1,
            "refresh_file_reference FloodWait must attribute cooldown to home_dc (1)"
        );
        engine.shutdown().await.expect("shutdown");
    }

    // 2. Unknown-size download (`size: None`): FILE_REFERENCE_EXPIRED + FloodWait(1)
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let res = engine
            .run_download(
                download_request(
                    tmp.path().join("dl_unk"),
                    MediaDescriptor {
                        file_name: Some("fr_unknown.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: None,
                        location: loc.clone(),
                        origin: origin.clone(),
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                ),
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        engine.shutdown().await.expect("shutdown");
    }

    // 3. ServeMediaRangeReader: FILE_REFERENCE_EXPIRED + FloodWait(1) on refresh
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let entry = ServeMediaEntry {
            dialog_id: 2001,
            message_id: 11,
            file_name: "fr_serve.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: payload.len() as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("fr_serve.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: loc,
                origin,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader_with_options(entry, None);
        let got = reader
            .read_range(0, payload.len(), &engine.cancel_token())
            .await
            .expect("serve range read should recover from refresh FloodWait");
        assert_eq!(got.as_ref(), payload.as_slice());
        engine.shutdown().await.expect("shutdown");
    }
}

/// Downloads a one-chunk file whose `upload.getFile` first answers with `floods` consecutive
/// `FloodWait { seconds: 1, premium }` errors, under a chunk retry budget of 3.
async fn download_through_chunk_floods(
    premium: bool,
    floods: usize,
) -> (Vec<u8>, Result<Vec<u8>, EngineError>, Vec<EngineEvent>) {
    let payload = vec![0x3Cu8; 65_536];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        disable_cdn_redirect: true,
        get_file_errors: TokioMutex::new(vec![
            ProtocolError::FloodWait {
                seconds: 1,
                premium,
            };
            floods
        ]),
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
    cfg.max_chunk_retries = 3;
    let engine = open_engine(&data_dir, cfg, &mock.as_backend()).await;
    let mut events = engine.subscribe();

    let res = engine
        .run_download(
            download_request(
                tmp.path().join("dl"),
                MediaDescriptor {
                    file_name: Some("chunk_flood.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: FileLocation::Document {
                        dc_id: 2,
                        id: 9921,
                        access_hash: 555_555,
                        file_reference: vec![1, 2, 3],
                        thumb_size: None,
                    },
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
            ),
            engine.cancel_token(),
        )
        .await
        .map(|res| std::fs::read(&res.destination).expect("read download"));
    assert!(
        mock.get_file_errors.lock().await.is_empty(),
        "every injected flood wait must have been answered"
    );
    let mut seen = Vec::new();
    while let Ok(ev) = events.try_recv() {
        seen.push(ev);
    }
    engine.shutdown().await.expect("shutdown");
    (payload, res, seen)
}

#[tokio::test]
async fn flood_premium_wait_on_one_chunk_never_exhausts_the_retry_budget() {
    // Telegram's FLOOD_PREMIUM_WAIT_X throttles accounts without Premium and must be repeated
    // after X seconds, so more consecutive waits than the budget allows still finish the file.
    let (payload, res, events) = download_through_chunk_floods(true, 4).await;
    let got = res.expect("FLOOD_PREMIUM_WAIT must be waited out, not charged to the budget");
    assert_eq!(got, payload);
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
    let (_payload, res, _events) = download_through_chunk_floods(false, 4).await;
    let err = res.expect_err("a fourth FLOOD_WAIT on one chunk must exceed a budget of 3");
    assert!(
        matches!(
            err,
            EngineError::RateLimited {
                seconds: 1,
                premium: false
            }
        ),
        "expected RateLimited, got {err:?}"
    );
}
