use std::collections::HashSet;
use std::time::Duration;

use crate::common::{minimal_png_bytes, setup_engine};
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, TransferState};
use tdl_engine::{DownloadOptions, EngineError, EngineEvent};
use tdl_testkit::{MockChannelSpec, MockMessageExtras, MockMessageSpec, MockTelegramCluster};

#[tokio::test]
async fn album_expansion_handles_short_descending_pages_and_the_last_message_id() {
    use std::sync::{Arc, Mutex};
    use tdl_core::{PeerIdKind, PeerRefData};
    use tdl_engine::{EngineConfig, ForwardOptions};
    use tdl_protocol::{
        HistoryQuery, MessageSummary, MtprotoBackend, ProtocolError, TakeoutSessionId,
    };
    use tdl_testkit::{InMemBackend, InMemHooks};

    struct ShortHistory {
        messages: Vec<MessageSummary>,
        queries: Mutex<Vec<HistoryQuery>>,
    }

    #[async_trait::async_trait]
    impl InMemHooks for ShortHistory {
        async fn on_get_messages(
            &self,
            _peer: &PeerRefData,
            ids: &[i32],
        ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
            Some(Ok(self
                .messages
                .iter()
                .filter(|m| ids.contains(&m.id))
                .cloned()
                .collect()))
        }

        async fn on_get_history(
            &self,
            _peer: &PeerRefData,
            query: &HistoryQuery,
        ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
            self.queries.lock().expect("queries").push(*query);
            let cursor = self.messages.partition_point(|m| m.id >= query.offset_id);
            let page = self
                .messages
                .iter()
                .skip(cursor.saturating_add_signed(query.add_offset as isize))
                .take(query.limit as usize)
                .find(|m| m.id > query.min_id);
            Some(Ok(page.cloned().into_iter().collect()))
        }
    }

    let peer = PeerRefData {
        id: 7204,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut seed = InMemBackend::new(1024);
    let ids = [99, 100, 101, 102, 200, 20_000, i32::MAX - 1, i32::MAX];
    for id in ids {
        seed.seed_message(peer.clone(), id, i64::from(id), 1024, &format!("{id}.bin"));
    }
    let mut messages = seed.get_messages(&peer, &ids).await.expect("seed messages");
    messages.sort_by_key(|m| std::cmp::Reverse(m.id));
    for m in &mut messages {
        m.grouped_id = match m.id {
            100 | 101 => Some(7),
            200 | 20_000 => Some(9),
            id if id >= i32::MAX - 1 => Some(8),
            _ => None,
        };
    }
    let history = Arc::new(ShortHistory {
        messages,
        queries: Mutex::default(),
    });
    let backend = Arc::new(InMemBackend::with_hooks(1, history.clone()));
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = tmp.path().join("state");
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: state.clone(),
        ..Default::default()
    })
    .expect("config");
    let engine = crate::common::open_engine(&state, config, &backend).await;
    for (anchor, last) in [(100, 101), (200, 20_000), (i32::MAX - 1, i32::MAX)] {
        let sources = vec![format!("https://t.me/c/7204/{anchor}")];
        let opts = DownloadOptions {
            sources: sources.clone(),
            group: true,
            dir: tmp.path().join("out"),
            ..Default::default()
        };
        let (items, _) = engine
            .preview_download(opts.clone(), engine.cancel_token())
            .await
            .expect("preview");
        let expected = [anchor, last];
        assert_eq!(
            items.iter().map(|m| m.message_id).collect::<Vec<_>>(),
            expected
        );

        let forwarded = engine
            .submit_forward(
                ForwardOptions {
                    from: sources,
                    to: Some("7205".into()),
                    dry_run: true,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("forward");
        assert_eq!(forwarded.dry_run_items.len(), 1);
        assert_eq!(forwarded.dry_run_items[0].message_ids, expected);

        history.queries.lock().expect("queries").clear();
        let summary = engine
            .submit_download(
                DownloadOptions {
                    takeout: true,
                    min_size: Some(2048),
                    ..opts
                },
                engine.cancel_token(),
            )
            .await
            .expect("takeout");
        assert_eq!(summary.skipped_filtered, 2);
        let queries = history.queries.lock().expect("queries");
        assert!(queries.len() <= 2 * ids.len());
        assert!(
            queries
                .iter()
                .any(|q| q.offset_id == anchor && q.add_offset < 0)
        );
        assert!(
            queries
                .iter()
                .all(|q| q.takeout_id == Some(TakeoutSessionId(1)))
        );
    }
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn skip_same_uses_filesystem_case_rules_for_sniffed_extensions() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7203,
            access_hash: 720_333,
            title: "Rewritten files".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let png = minimal_png_bytes();
    cluster.seed_file(7251, png.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 51,
            peer_id: 7203,
            grouped_id: None,
            text: String::new(),
            file_id: 7251,
            file_name: "photo.bin".into(),
            dc_id: 1,
        })
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let existing = tmp.path().join("Photo.PNG");
    let target = tmp.path().join("photo.png");
    let original = vec![7; png.len()];
    std::fs::write(&existing, &original).expect("write existing file");
    let aliases = target.try_exists().expect("probe case sensitivity");
    let result = engine
        .submit_download(
            DownloadOptions {
                dir: tmp.path().to_owned(),
                template: "{{ .FileName }}".into(),
                sources: vec!["https://t.me/c/7203/51".into()],
                rewrite_ext: true,
                skip_same: true,
                overwrite: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("download");
    assert_eq!(result.skipped_existing, usize::from(aliases));
    assert_eq!(result.completed.len(), usize::from(!aliases));
    assert_eq!(std::fs::read(existing).expect("original"), original);
    if aliases {
        let metrics = cluster.dc1_media.metrics().await;
        assert!(
            metrics
                .request_log
                .iter()
                .all(|r| r.constructor_id != 0xbe53_35be)
        );
    } else {
        assert_eq!(std::fs::read(target).expect("rewritten file"), png);
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn r2_regression_dl_rewrite_ext_orphan_cleanup_and_20_item_group_from_anchor_1() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7201,
            access_hash: 720_111,
            title: "DL Reg Chan".into(),
            username: Some("dlreg7201".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    // Seed PNG disguised as media.bin (msg 50)
    let png = minimal_png_bytes();
    let png_hash = Sha256::digest(&png).to_vec();
    cluster.seed_file(7250, png).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 50,
                peer_id: 7201,
                grouped_id: None,
                text: "png".into(),
                file_id: 7250,
                file_name: "media.bin".into(),
                dc_id: 1,
            },
            MockMessageExtras {
                mime_type: Some("image/png".into()),
                ..Default::default()
            },
        )
        .await;

    // Seed 20-item album (1..=20) in separate channel 7202 to test anchor #1 >16 discovery
    cluster
        .seed_channel(MockChannelSpec {
            id: 7202,
            access_hash: 720_222,
            title: "DL Album 20".into(),
            username: Some("dlalb20".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    for i in 1..=20i32 {
        let payload = MockTelegramCluster::deterministic_bytes(2048, i as u8);
        cluster.seed_file(7300 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 7202,
                grouped_id: Some(720_220),
                text: format!("alb20 {i}"),
                file_id: 7300 + i64::from(i),
                file_name: format!("alb_{i}.bin"),
                dc_id: 1,
            })
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("dl_reg");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // 0. Typed export for a *user* must not fall back to the same-numbered channel 7201
    //    (peer-id sequences overlap between peer kinds).
    let user_export = tmp.path().join("user.json");
    std::fs::write(
        &user_export,
        r#"{"id":7201,"type":"personal_chat","messages":[{"id":50,"type":"message","file":"media.bin"}]}"#,
    )
    .expect("write user export");
    let wrong = engine
        .preview_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec![user_export.display().to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(wrong, Err(EngineError::NotFound(_))),
        "typed user export must not resolve the same-numbered channel: {wrong:?}"
    );

    // 1. Pre-populate mismatched 7-byte rewritten target 7201_50_media.png
    let target_png = dl_dir.join("7201_50_media.png");
    let orphan_bin = dl_dir.join("7201_50_media.bin");
    std::fs::write(&target_png, b"corrupt").expect("write corrupt");
    // Run --rewrite-ext --skip-same with overwrite=false: must fail with InvalidInput AND clean orphan
    let err = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/7201/50".to_string()],
                rewrite_ext: true,
                skip_same: true,
                overwrite: false,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(err, Err(EngineError::InvalidInput(_))),
        "expected typed InvalidInput, got {err:?}"
    );
    assert!(
        !orphan_bin.exists(),
        "orphaned pre-rewrite .bin must be cleaned up on maybe_rewrite_ext failure"
    );
    assert_eq!(std::fs::read(&target_png).expect("read"), b"corrupt");
    let failed_history = engine
        .storage()
        .query_history(&tdl_core::Namespace::default(), 10)
        .await
        .expect("query history");
    assert!(
        failed_history
            .iter()
            .all(|h| h.final_state != TransferState::Completed),
        "failed --rewrite-ext must not record a Completed history entry: {failed_history:?}"
    );

    // Subsequent run with overwrite=true must reuse the staged bytes and replace stale .png!
    let ok = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/7201/50".to_string()],
                rewrite_ext: true,
                skip_same: true,
                overwrite: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("overwrite stale rewritten target");
    assert_eq!(ok.completed.len(), 1);
    assert_eq!(ok.completed[0].resumed_bytes, ok.completed[0].total_bytes);
    assert_eq!(ok.skipped_existing, 0);
    assert!(!orphan_bin.exists());
    assert_eq!(
        Sha256::digest(std::fs::read(&target_png).expect("read")).to_vec(),
        png_hash
    );
    let ok_history = engine
        .storage()
        .query_history(&tdl_core::Namespace::default(), 10)
        .await
        .expect("query history");
    let completed_entry = ok_history
        .iter()
        .find(|h| h.final_state == TransferState::Completed)
        .expect("completed history entry after --rewrite-ext");
    assert_eq!(
        completed_entry
            .destination
            .as_deref()
            .and_then(|p| p.file_name()),
        Some(std::ffi::OsStr::new("7201_50_media.png")),
        "transfer_history must record the rewritten .png destination"
    );

    // A tracked retry whose stored destination is the sniffed rewritten name (persisted
    // before publication, e.g. by an interrupted attempt) must keep its fully staged
    // bitmap instead of being superseded: the recovered run resumes the same task id.
    let retry_opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/7201/50".to_string()],
        rewrite_ext: true,
        ..Default::default()
    };
    engine
        .submit_download(retry_opts.clone(), engine.cancel_token())
        .await
        .expect_err("existing rewritten target");
    let retry = engine
        .storage()
        .list_tasks(None, None)
        .await
        .expect("tasks")
        .into_iter()
        .find(|t| {
            t.state == TransferState::Failed
                && t.destination.as_deref().and_then(|d| d.file_name())
                    == Some(std::ffi::OsStr::new("7201_50_media.bin"))
        })
        .expect("failed tracked retry");
    assert!(retry.bitmap.is_complete());
    let canonical_png = std::fs::canonicalize(&target_png).expect("canonical");
    engine
        .storage()
        .update_task_destination(
            retry.id,
            Some(&canonical_png),
            false,
            retry.updated_at_ms + 1,
        )
        .await
        .expect("model interrupted post-planning publication");
    let recovered = engine
        .submit_download(
            DownloadOptions {
                overwrite: true,
                ..retry_opts
            },
            engine.cancel_token(),
        )
        .await
        .expect("tracked recovery");
    let item = &recovered.completed[0];
    assert_eq!(item.task_id, retry.id);
    assert_eq!(item.resumed_bytes, item.total_bytes);
    assert_eq!(
        Sha256::digest(std::fs::read(&target_png).expect("read")).to_vec(),
        png_hash
    );

    // 2. 20-item --group from anchor #1 discovers all 20 items and passes takeout_id on get_history
    let alb_dir = tmp.path().join("dl_alb20");
    let sum20 = engine
        .submit_download(
            DownloadOptions {
                dir: alb_dir.clone(),
                sources: vec!["https://t.me/c/7202/1".to_string()],
                group: true,
                takeout: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("20-item album from anchor #1");
    assert_eq!(sum20.completed.len(), 20);
    for i in 1..=20 {
        assert!(alb_dir.join(format!("7202_{i}_alb_{i}.bin")).exists());
    }
    // messages.getHistory constructor_id = 0x4423e6c5
    let rpc_log = cluster.dc1_primary.metrics().await.request_log;
    assert!(
        rpc_log
            .iter()
            .any(|r| r.constructor_id == 0x4423_e6c5 && r.takeout_id.is_some()),
        "expand_grouped_messages should propagate takeout_id to get_history"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn dl_mixed_partial_batch_returns_summary_while_total_failure_errors() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7301,
            access_hash: 730_111,
            title: "Partial Batch".into(),
            username: Some("partialbatch".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let ok_bytes = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x33);
    let ok_hash = Sha256::digest(&ok_bytes).to_vec();
    cluster.seed_file(73_010, ok_bytes).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 10,
            peer_id: 7301,
            grouped_id: None,
            text: "ok item".into(),
            file_id: 73_010,
            file_name: "ok.bin".into(),
            dc_id: 1,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 20,
            peer_id: 7301,
            grouped_id: None,
            text: "missing item".into(),
            file_id: 999_999, // unseeded -> LOCATION_INVALID
            file_name: "broken.bin".into(),
            dc_id: 1,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mixed_dir = tmp.path().join("mixed");
    let total_fail_dir = tmp.path().join("total_fail");

    // 1. Mixed partial batch (1 success + 1 failure) returns Ok(summary) with both completed & failed
    let mixed = engine
        .submit_download(
            DownloadOptions {
                dir: mixed_dir.clone(),
                sources: vec![
                    "https://t.me/c/7301/10".to_string(),
                    "https://t.me/c/7301/20".to_string(),
                ],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("mixed partial batch must return Ok(DownloadSummary)");

    assert_eq!(mixed.completed.len(), 1);
    assert_eq!(mixed.failed.len(), 1);
    assert_eq!(mixed.failed[0].0, "7301/20");
    assert!(
        mixed.failed[0].1.contains("LOCATION_INVALID") || mixed.failed[0].1.contains("not found"),
        "unexpected failure reason: {}",
        mixed.failed[0].1
    );
    let ok_dest = mixed_dir.join("7301_10_ok.bin");
    assert!(ok_dest.exists());
    assert_eq!(
        Sha256::digest(std::fs::read(&ok_dest).expect("read ok")).to_vec(),
        ok_hash
    );
    assert!(!mixed_dir.join("7301_20_broken.bin").exists());

    // 2. Total failure (0 completed, 1 failed) still propagates Err(EngineError)
    let total_err = engine
        .submit_download(
            DownloadOptions {
                dir: total_fail_dir.clone(),
                sources: vec!["https://t.me/c/7301/20".to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("total failure must return Err(EngineError)");
    assert!(
        matches!(total_err, EngineError::NotFound(_)),
        "expected EngineError::NotFound, got {total_err:?}"
    );
    assert!(!total_fail_dir.join("7301_20_broken.bin").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn saturated_large_queue_does_not_block_a_later_small_download() {
    use std::sync::Arc;
    use tdl_core::{BIG_FILE_THRESHOLD, PeerIdKind, PeerRefData};
    use tdl_engine::EngineConfig;
    use tdl_testkit::InMemBackend;

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = tmp.path().join("state");
    let mut backend = InMemBackend::new(4096);
    let peer = PeerRefData {
        id: 7401,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let large = BIG_FILE_THRESHOLD + 4096;
    for id in 1..=4 {
        let size = if id == 4 { 4096 } else { large };
        backend.seed_message(
            peer.clone(),
            id,
            i64::from(id),
            size,
            &format!("item-{id}.bin"),
        );
    }
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: state.clone(),
        limit: 3,
        threads: 1,
        ..Default::default()
    })
    .expect("config");
    let engine = crate::common::open_engine(&state, config, &Arc::new(backend)).await;
    let token = engine.cancel_token();
    let first = engine
        .pool()
        .acquire_task_slot(Some(large), &token)
        .await
        .expect("first large");
    let second = engine
        .pool()
        .acquire_task_slot(Some(large), &token)
        .await
        .expect("second large");
    let out = tmp.path().join("batch");
    let opts = DownloadOptions {
        dir: out.clone(),
        template: "{{ .FileName }}".into(),
        sources: (1..=4)
            .map(|id| format!("https://t.me/c/7401/{id}"))
            .collect(),
        ..Default::default()
    };
    let mut rx = engine.subscribe();
    let stop = token.child_token();
    let batch = tokio::spawn({
        let engine = engine.clone();
        let cancel = stop.clone();
        async move { engine.submit_download(opts, cancel).await }
    });
    let completed = tokio::time::timeout(Duration::from_secs(4), async {
        while let Ok(event) = rx.recv().await {
            if matches!(
                event,
                EngineEvent::TaskStateChanged {
                    to: TransferState::Completed,
                    ..
                }
            ) {
                return;
            }
        }
    })
    .await;
    stop.cancel();
    let result = batch.await.expect("join");
    drop((first, second));
    completed.expect("the free slot must be used before either large transfer finishes");
    assert_eq!(
        std::fs::metadata(out.join("item-4.bin"))
            .expect("small file")
            .len(),
        4096
    );
    assert!(matches!(result, Err(EngineError::Canceled)));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stopping_a_batch_pauses_every_running_item() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7401,
            access_hash: 740_111,
            title: "Batch Pause".into(),
            username: Some("batchpause".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    for i in 1..=8i32 {
        let file_id = 74_000 + i64::from(i);
        cluster
            .seed_file(
                file_id,
                MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, i as u8),
            )
            .await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 7401,
                grouped_id: None,
                text: format!("item {i}"),
                file_id,
                file_name: format!("item_{i}.bin"),
                dc_id: 1,
            })
            .await;
    }
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(100)))
        .await;
    let app = AppConfig {
        limit: 4,
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;

    // Pausing one item stops the batch; canceling the caller's token does too.
    for (first, pause_one) in [(1, true), (5, false)] {
        let mut rx = engine.subscribe();
        let eng = engine.clone();
        let dir = tmp.path().join("batch");
        let sources = (first..first + 4)
            .map(|i| format!("https://t.me/c/7401/{i}"))
            .collect();
        let caller = engine.cancel_token().child_token();
        let batch_cancel = caller.clone();
        let batch = tokio::spawn(async move {
            eng.submit_download(
                DownloadOptions {
                    dir,
                    sources,
                    ..Default::default()
                },
                batch_cancel,
            )
            .await
        });
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        while ids.len() < 4 {
            if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("event")
                && seen.insert(p.task_id)
            {
                ids.push(p.task_id);
            }
        }

        // Every item is mid-transfer here.
        if pause_one {
            engine.pause_task(ids[0]).await.expect("pause one item");
        } else {
            caller.cancel();
        }
        let res = batch.await.expect("join batch");
        assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
        for id in &ids {
            let task = engine.get_task(*id).await.expect("get").expect("task row");
            assert_eq!(task.state, TransferState::Paused, "task {id}");
        }
        // No item is left registered as running, so canceling reaches the stored row.
        for id in &ids {
            engine.cancel_task(*id).await.expect("cancel");
            let task = engine.get_task(*id).await.expect("get").expect("task row");
            assert_eq!(task.state, TransferState::Canceled, "task {id}");
        }
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn retry_after_canceled_download_resumes_paused_progress_on_continue() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7501,
            access_hash: 750_111,
            title: "Retry Resume".into(),
            username: Some("retryresume".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5A);
    let expected_hash = Sha256::digest(&payload).to_vec();
    cluster.seed_file(75_010, payload).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 7501,
            grouped_id: None,
            text: "resumable retry".into(),
            file_id: 75_010,
            file_name: "retry.bin".into(),
            dc_id: 1,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let dl_dir = tmp.path().join("dl");
    let opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/7501/1".to_string()],
        ..Default::default()
    };

    // 1. Start initial download, pause after the first chunk, and cancel permanently
    //    so its deterministic TransferId becomes terminal (`Canceled`).
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let mut rx = engine.subscribe();
    let c1 = engine.cancel_token().child_token();
    let h1 = tokio::spawn({
        let eng = engine.clone();
        let o = opts.clone();
        let tok = c1.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let det_id = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev1")
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c1.cancel();
    assert!(matches!(
        h1.await.expect("join1"),
        Err(EngineError::Canceled)
    ));
    engine.cancel_task(det_id).await.expect("cancel det_id");
    assert_eq!(
        engine
            .get_task(det_id)
            .await
            .expect("get")
            .expect("row")
            .state,
        TransferState::Canceled
    );

    // 2. Retry after terminal `Canceled` gets a fresh task_id, downloads >= 1 chunk, then pauses.
    let c2 = engine.cancel_token().child_token();
    let h2 = tokio::spawn({
        let eng = engine.clone();
        let o = opts.clone();
        let tok = c2.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let retry_id = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev2")
            && p.task_id != det_id
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c2.cancel();
    assert!(matches!(
        h2.await.expect("join2"),
        Err(EngineError::Canceled)
    ));
    let paused_retry = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row");
    assert_eq!(paused_retry.state, TransferState::Paused);
    assert!(paused_retry.bitmap.completed_bytes() > 0);

    // 3. Re-run submit_download without --restart: must reuse `retry_id` and resume its `.part`.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let done = engine
        .submit_download(opts, engine.cancel_token())
        .await
        .expect("resumed retry must complete");
    assert_eq!(done.completed.len(), 1);
    assert_eq!(done.completed[0].task_id, retry_id);
    assert!(
        done.completed[0].resumed_bytes > 0,
        "expected resumed_bytes > 0, got {}",
        done.completed[0].resumed_bytes
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&done.completed[0].destination).expect("read")).to_vec(),
        expected_hash
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn retry_after_terminal_download_does_not_hijack_other_messages_paused_task_at_same_path() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7502,
            access_hash: 9_876_543_210,
            title: "RetryIsolation".into(),
            username: Some("retry_iso".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let payload_a = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x3A);
    let payload_b = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x7B);
    let expected_a = Sha256::digest(&payload_a).to_vec();
    cluster.seed_file(75_020, payload_a).await;
    cluster.seed_file(75_021, payload_b).await;
    for (msg_id, file_id) in [(1, 75_020), (2, 75_021)] {
        cluster
            .seed_message(MockMessageSpec {
                id: msg_id,
                peer_id: 7502,
                grouped_id: None,
                text: format!("msg {msg_id}"),
                file_id,
                file_name: "shared.bin".into(),
                dc_id: 1,
            })
            .await;
    }

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let dl_dir = tmp.path().join("dl");

    // 1. Download Message A under `{{ .FileName }}`, pause mid-way, and cancel terminally.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let mut rx = engine.subscribe();
    let opts_a = DownloadOptions {
        dir: dl_dir.clone(),
        template: "{{ .FileName }}".to_string(),
        sources: vec!["https://t.me/c/7502/1".to_string()],
        ..Default::default()
    };
    let c_a = engine.cancel_token().child_token();
    let h_a = tokio::spawn({
        let eng = engine.clone();
        let o = opts_a.clone();
        let tok = c_a.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let det_a = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev a")
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c_a.cancel();
    assert!(matches!(
        h_a.await.expect("join a"),
        Err(EngineError::Canceled)
    ));
    engine.cancel_task(det_a).await.expect("cancel det_a");

    // 2. Start Message B rendering to the exact same path `shared.bin`, pause mid-way.
    let opts_b = DownloadOptions {
        dir: dl_dir.clone(),
        template: "{{ .FileName }}".to_string(),
        sources: vec!["https://t.me/c/7502/2".to_string()],
        ..Default::default()
    };
    let c_b = engine.cancel_token().child_token();
    let h_b = tokio::spawn({
        let eng = engine.clone();
        let o = opts_b.clone();
        let tok = c_b.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let det_b = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev b")
            && p.task_id != det_a
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c_b.cancel();
    assert!(matches!(
        h_b.await.expect("join b"),
        Err(EngineError::Canceled)
    ));
    let paused_b_before = engine.get_task(det_b).await.expect("get b").expect("row b");
    assert_eq!(paused_b_before.state, TransferState::Paused);
    let b_done_before = paused_b_before.bitmap.completed_bytes();
    assert!(b_done_before > 0);

    // 3. Retry Message A (whose `det_a` is terminal Canceled): must NOT hijack `det_b`!
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let done_a = engine
        .submit_download(opts_a, engine.cancel_token())
        .await
        .expect("retry A must complete");
    assert_eq!(done_a.completed.len(), 1);
    assert_ne!(
        done_a.completed[0].task_id, det_b,
        "retrying terminal Message A must never hijack Message B's paused task"
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&done_a.completed[0].destination).expect("read a")).to_vec(),
        expected_a
    );

    let paused_b_after = engine
        .get_task(det_b)
        .await
        .expect("get b after")
        .expect("row b after");
    assert_eq!(paused_b_after.state, TransferState::Paused);
    assert_eq!(paused_b_after.bitmap.completed_bytes(), b_done_before);
    assert_eq!(paused_b_after.media, paused_b_before.media);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn restart_blocks_active_retry_and_cancels_paused_retry_so_part_cleans_up() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7503,
            access_hash: 750_333,
            title: "RestartRetryCleanup".into(),
            username: Some("restart_cleanup".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x6C);
    cluster.seed_file(75_030, payload).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 7503,
            grouped_id: None,
            text: "restart cleanup".into(),
            file_id: 75_030,
            file_name: "clean.bin".into(),
            dc_id: 1,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let dl_dir = tmp.path().join("dl");
    let base_opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/7503/1".to_string()],
        ..Default::default()
    };

    // 1. Make det_id terminal (`Canceled`).
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let mut rx = engine.subscribe();
    let c1 = engine.cancel_token().child_token();
    let h1 = tokio::spawn({
        let eng = engine.clone();
        let o = base_opts.clone();
        let tok = c1.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let det_id = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev1")
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c1.cancel();
    assert!(matches!(
        h1.await.expect("join1"),
        Err(EngineError::Canceled)
    ));
    engine.cancel_task(det_id).await.expect("cancel det_id");

    // 2. Start tracked retry `retry_id`; while it is active, a concurrent `--restart` must fail
    //    without clearing `dl_retry:{det_id}`.
    let c2 = engine.cancel_token().child_token();
    let h2 = tokio::spawn({
        let eng = engine.clone();
        let o = base_opts.clone();
        let tok = c2.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let retry_id = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev2")
            && p.task_id != det_id
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    let restart_opts = DownloadOptions {
        restart: true,
        ..base_opts.clone()
    };
    let race_err = engine
        .submit_download(restart_opts.clone(), engine.cancel_token())
        .await
        .expect_err("concurrent --restart while retry is active must fail");
    assert!(
        matches!(race_err, EngineError::InvalidInput(_)),
        "expected InvalidInput, got {race_err:?}"
    );
    assert_eq!(
        engine
            .storage()
            .get_app_metadata(&format!("dl_retry:{det_id}"))
            .await
            .expect("meta"),
        Some(retry_id.to_string()),
        "failed concurrent --restart must preserve dl_retry metadata"
    );

    // Pause retry_id.
    c2.cancel();
    assert!(matches!(
        h2.await.expect("join2"),
        Err(EngineError::Canceled)
    ));
    let part_path = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row")
        .staging_path
        .expect("staging_path");
    assert!(part_path.exists());

    // 3. Now run `--restart`: must cancel superseded paused `retry_id` cleanly so canceling
    //    the restarted `det_id` removes `.part` from disk instead of leaving a zombie blocker.
    let c3 = engine.cancel_token().child_token();
    let h3 = tokio::spawn({
        let eng = engine.clone();
        let o = restart_opts;
        let tok = c3.clone();
        async move { eng.submit_download(o, tok).await }
    });
    loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev3")
            && p.task_id == det_id
            && p.bytes_done > 0
        {
            break;
        }
    }
    assert_eq!(
        engine
            .get_task(retry_id)
            .await
            .expect("get retry after restart")
            .expect("retry row")
            .state,
        TransferState::Canceled,
        "superseded paused retry must be canceled on --restart"
    );
    c3.cancel();
    assert!(matches!(
        h3.await.expect("join3"),
        Err(EngineError::Canceled)
    ));
    engine
        .cancel_task(det_id)
        .await
        .expect("cancel restarted det_id");
    assert!(
        !part_path.exists(),
        ".part must be removed once restarted det_id is canceled (no zombie paused retry blocker)"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn restart_without_overwrite_preserves_paused_retry_and_rejects_active_retry_without_mutation()
 {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 9201,
            access_hash: 920_111,
            title: "RestartOverwriteGuard".into(),
            username: Some("restart_overwrite_guard".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0xC3);
    cluster.seed_file(92_010, payload).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 9201,
            grouped_id: None,
            text: "retry guard".into(),
            file_id: 92_010,
            file_name: "keep_retry.bin".into(),
            dc_id: 1,
        })
        .await;

    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let dl_dir = tmp.path().join("dl_restart_guard");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    let base_opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/9201/1".to_string()],
        overwrite: true,
        ..Default::default()
    };

    // 1. Complete initial download so `det_id` is Completed and destination file exists on disk.
    let done = engine
        .submit_download(base_opts.clone(), engine.cancel_token())
        .await
        .expect("initial download");
    assert_eq!(done.completed.len(), 1);
    let det_id = done.completed[0].task_id;
    let dest_path = done.completed[0].destination.clone();
    assert!(dest_path.exists());

    // 2. Start tracked retry and pause it so `retry_id` is Paused with a live `.part`.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let mut rx = engine.subscribe();
    let c1 = engine.cancel_token().child_token();
    let h1 = tokio::spawn({
        let eng = engine.clone();
        let o = base_opts.clone();
        let tok = c1.clone();
        async move { eng.submit_download(o, tok).await }
    });
    let retry_id = loop {
        if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("ev")
            && p.task_id != det_id
            && p.bytes_done > 0
        {
            break p.task_id;
        }
    };
    c1.cancel();
    assert!(matches!(
        h1.await.expect("join1"),
        Err(EngineError::Canceled)
    ));
    let retry_row = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row");
    assert_eq!(retry_row.state, TransferState::Paused);
    let part_path = retry_row.staging_path.clone().expect("staging_path");
    assert!(part_path.exists());

    // 3. `--restart` WITHOUT `--overwrite` when destination exists must fail BEFORE canceling
    //    the paused retry, deleting its `.part`, or clearing `dl_retry:{det_id}`.
    let restart_no_overwrite = DownloadOptions {
        restart: true,
        overwrite: false,
        ..base_opts.clone()
    };
    let err = engine
        .submit_download(restart_no_overwrite, engine.cancel_token())
        .await
        .expect_err("--restart without --overwrite must fail when destination exists");
    assert!(
        matches!(err, EngineError::InvalidInput(ref m) if m.contains("already exists")),
        "expected already-exists InvalidInput, got {err:?}"
    );
    assert_eq!(
        engine
            .get_task(retry_id)
            .await
            .expect("get retry after rejected restart")
            .expect("retry row")
            .state,
        TransferState::Paused,
        "rejected --restart without --overwrite must not cancel paused retry"
    );
    assert!(
        part_path.exists(),
        "rejected --restart without --overwrite must preserve paused retry .part"
    );
    assert_eq!(
        engine
            .storage()
            .get_app_metadata(&format!("dl_retry:{det_id}"))
            .await
            .expect("meta"),
        Some(retry_id.to_string()),
        "rejected --restart without --overwrite must preserve dl_retry metadata"
    );

    // 4. Mark `retry_id` persisted `Running` (simulating another live process) with mismatched
    //    destination so both `--restart` and non-restart retry replacement must fail closed
    //    without canceling `retry_id` or unlinking its `.part`.
    let mut active_retry = retry_row;
    active_retry.state = TransferState::Running;
    active_retry.destination = Some(dl_dir.join("other_name.bin"));
    engine
        .storage()
        .upsert_task(&active_retry)
        .await
        .expect("seed active retry");

    for restart in [true, false] {
        let opts = DownloadOptions {
            restart,
            overwrite: true,
            ..base_opts.clone()
        };
        let err = engine
            .submit_download(opts, engine.cancel_token())
            .await
            .expect_err("persisted active tracked retry must reject restart/replacement");
        assert!(
            matches!(err, EngineError::InvalidInput(ref m) if m.contains("already has an active transfer")),
            "restart={restart}: expected active-transfer InvalidInput, got {err:?}"
        );
        assert_eq!(
            engine
                .get_task(retry_id)
                .await
                .expect("get active retry")
                .expect("row")
                .state,
            TransferState::Running,
            "restart={restart}: active tracked retry must not be mutated"
        );
        assert!(
            part_path.exists(),
            "restart={restart}: active tracked retry .part must not be unlinked"
        );
        assert_eq!(
            engine
                .storage()
                .get_app_metadata(&format!("dl_retry:{det_id}"))
                .await
                .expect("meta"),
            Some(retry_id.to_string()),
            "restart={restart}: dl_retry metadata must not be overwritten or deleted"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
