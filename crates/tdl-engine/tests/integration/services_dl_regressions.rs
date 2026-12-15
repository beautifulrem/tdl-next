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
        ChatBackend, HistoryQuery, MessageSummary, ProtocolError, TakeoutSessionId,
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

mod batch;
mod restart;
