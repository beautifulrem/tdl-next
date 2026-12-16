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
        .seed_channel(MockChannelSpec::broadcast(
            7203,
            720_333,
            "Rewritten files",
            None,
        ))
        .await;
    let png = minimal_png_bytes();
    cluster.seed_file(7251, png.clone()).await;
    cluster
        .seed_message(MockMessageSpec::new(7203, 51, String::new()).with_file(7251, "photo.bin"))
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

async fn seed_disguised_png(cluster: &MockTelegramCluster) {
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            7201,
            720_111,
            "DL Reg Chan",
            Some("dlreg7201"),
        ))
        .await;
    cluster.seed_file(7250, minimal_png_bytes()).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(7201, 50, "png").with_file(7250, "media.bin"),
            MockMessageExtras {
                mime_type: Some("image/png".into()),
                ..Default::default()
            },
        )
        .await;
}

#[tokio::test]
async fn personal_export_never_falls_back_to_a_channel_with_the_same_id() {
    let cluster = MockTelegramCluster::start().await;
    seed_disguised_png(&cluster).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("dl_reg");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    let user_export = tmp.path().join("user.json");
    std::fs::write(
        &user_export,
        r#"{"id":7201,"type":"personal_chat","messages":[{"id":50,"type":"message","file":"media.bin"}]}"#,
    )
    .expect("write user export");
    let wrong = engine
        .preview_download(
            DownloadOptions {
                dir: dl_dir,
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
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn rewrite_conflict_preserves_staged_bytes_and_history_through_retries() {
    let cluster = MockTelegramCluster::start().await;
    seed_disguised_png(&cluster).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("dl_reg");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");
    let target_png = dl_dir.join("7201_50_media.png");
    let orphan_bin = dl_dir.join("7201_50_media.bin");
    std::fs::write(&target_png, b"corrupt").expect("write corrupt");
    let retry_opts = DownloadOptions {
        dir: dl_dir,
        sources: vec!["https://t.me/c/7201/50".to_string()],
        rewrite_ext: true,
        ..Default::default()
    };
    let skip_same = DownloadOptions {
        skip_same: true,
        overwrite: false,
        ..retry_opts.clone()
    };
    let err = engine
        .submit_download(skip_same.clone(), engine.cancel_token())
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

    let ok = engine
        .submit_download(
            DownloadOptions {
                overwrite: true,
                ..skip_same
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
        std::fs::read(&target_png).expect("read"),
        minimal_png_bytes()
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
        std::fs::read(&target_png).expect("read"),
        minimal_png_bytes()
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn first_album_anchor_finds_all_twenty_items_and_propagates_takeout() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            7202,
            720_222,
            "DL Album 20",
            Some("dlalb20"),
        ))
        .await;
    for i in 1..=20i32 {
        let payload = MockTelegramCluster::deterministic_bytes(2048, i as u8);
        cluster.seed_file(7300 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                grouped_id: Some(720_220),
                ..MockMessageSpec::new(7202, i, format!("alb20 {i}"))
                    .with_file(7300 + i64::from(i), format!("alb_{i}.bin"))
            })
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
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
        assert_eq!(
            std::fs::read(alb_dir.join(format!("7202_{i}_alb_{i}.bin"))).expect("read album item"),
            MockTelegramCluster::deterministic_bytes(2048, i as u8)
        );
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
