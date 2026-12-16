use std::sync::Arc;
use std::time::Duration;

use crate::common::setup_engine;
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::EngineError;
use tdl_protocol::FileLocation;
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tokio::task::JoinSet;

#[tokio::test]
async fn serve_reader_non_4kib_hash_coverage_partial_falls_back_to_master_dc() {
    let cluster = MockTelegramCluster::start().await;
    let (payload, loc) = crate::common::seed_partial_cdn(&cluster, 9600).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = crate::common::serve_entry(
        90,
        1,
        crate::common::file_media("unaligned.bin", payload.len() as u64, loc),
    );
    let reader = engine.open_serve_reader_with_options(entry, None);

    let full = tokio::time::timeout(
        Duration::from_secs(30),
        reader.read_range(0, payload.len(), &engine.cancel_token()),
    )
    .await
    .expect("must not spin")
    .expect("must fall back to master DC cleanly");
    assert_eq!(full.as_ref(), payload.as_slice());

    let tail = reader
        .read_range(10_000, 10_000, &engine.cancel_token())
        .await
        .expect("tail range");
    assert_eq!(tail.as_ref(), &payload[10_000..]);

    let cdn_reqs = cluster.dc203_cdn.metrics().await.request_log.len();
    assert!(
        cdn_reqs <= 4,
        "CDN must not spin on non-4KiB HashCoverage::Partial (saw {cdn_reqs} requests)"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_reader_concurrent_file_reference_expired_single_flight_and_empty_refresh_not_found()
{
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_200_000, 0x71);
    let stale_ref = vec![1, 2, 3, 4];
    let fresh_ref = vec![9, 8, 7, 6];

    cluster.seed_file(9700, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(200_111),
    };
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Serve Chan",
            Some("servechan"),
        ))
        .await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 11, "serve item").with_file(9700, "movie.bin"))
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_ref.clone());
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = crate::common::serve_entry(
        2001,
        11,
        MediaDescriptor {
            file_name: Some("movie.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: FileLocation::Document {
                dc_id: 1,
                id: 9700,
                access_hash: 9700 * 111,
                file_reference: stale_ref.clone(),
                thumb_size: None,
            },
            origin: OriginRef::Message {
                peer: peer.clone(),
                message_id: 11,
            },
        },
    );
    let reader = Arc::new(engine.open_serve_reader_with_options(entry, None));

    let mut set = JoinSet::new();
    for i in 0..8usize {
        let r = Arc::clone(&reader);
        let c = engine.cancel_token();
        let off = (i as u64) * 131_072;
        set.spawn(async move {
            let bytes = r.read_range(off, 4096, &c).await?;
            Ok::<(u64, bytes::Bytes), EngineError>((off, bytes))
        });
    }
    while let Some(joined) = set.join_next().await {
        let (off, bytes) = joined.expect("join").expect("read_range succeeds");
        assert_eq!(bytes.as_ref(), &payload[off as usize..off as usize + 4096]);
    }

    // Single-flight guard: channels.getMessages (0xad8c9a23) called only ONCE across 8 concurrent readers.
    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    let refresh_calls = dc1_log
        .iter()
        .filter(|r| r.constructor_id == 0xad8c_9a23)
        .count();
    assert_eq!(
        refresh_calls, 1,
        "8 concurrent range reads must deduplicate FILE_REFERENCE_EXPIRED into 1 refresh call"
    );

    // Empty refresh (deleted message) must fail immediately with EngineError::NotFound.
    let missing_entry = crate::common::serve_entry(
        2001,
        999,
        MediaDescriptor {
            file_name: Some("deleted.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(4096),
            location: FileLocation::Document {
                dc_id: 1,
                id: 9700,
                access_hash: 9700 * 111,
                file_reference: stale_ref,
                thumb_size: None,
            },
            origin: OriginRef::Message {
                peer,
                message_id: 999,
            },
        },
    );
    let missing_reader = engine.open_serve_reader_with_options(missing_entry, None);
    let err = missing_reader
        .read_range(0, 4096, &engine.cancel_token())
        .await
        .expect_err("empty refresh must return NotFound");
    assert!(matches!(err, EngineError::NotFound(_)), "got {err:?}");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn prepare_serve_session_retains_takeout_lease_and_propagates_takeout_id() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0x39);
    cluster.seed_file(9800, payload.clone()).await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Takeout Serve",
            Some("takeoutserve"),
        ))
        .await;
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 15, "takeout media").with_file(9800, "takeout.bin"),
        )
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let session = engine
        .prepare_serve_session(
            &["https://t.me/c/2001/15".to_string()],
            true,
            &engine.cancel_token(),
        )
        .await
        .expect("prepare serve session");
    let entries = session.allowlist.list();
    assert_eq!(entries.len(), 1);
    let lease = session
        .takeout_lease
        .expect("takeout lease must stay alive in ServeSession");
    let tid = lease.id();

    // finishTakeoutSession (0x1d2652ee) must NOT have fired yet.
    let pre_primary = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        pre_primary
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count(),
        0
    );

    let reader = engine.open_serve_reader_with_options(entries[0].clone(), Some(tid));
    let data = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await
        .expect("read_range with takeout");
    assert_eq!(data.as_ref(), payload.as_slice());

    let media_log = cluster.dc1_media.metrics().await.request_log;
    assert!(
        media_log.iter().any(|r| r.takeout_id == Some(tid.0)),
        "upload.getFile must propagate takeout_id={}",
        tid.0
    );

    lease.finish(true).await.expect("finish takeout");
    let post_primary = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        post_primary
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count(),
        1,
        "finishTakeoutSession must fire once when ServeSession's lease finishes"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn prepare_serve_session_rejects_when_no_downloadable_media_matches() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            999_001,
            "Serve Empty Test",
            Some("serve_empty"),
        ))
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut events = engine.subscribe();
    cluster
        .faults
        .update(|faults| {
            faults.generic_rules.push(tdl_testkit::GenericFaultRule {
                code: 400,
                message: "TAKEOUT_INVALID".into(),
                ..tdl_testkit::GenericFaultRule::new(
                    "account.finishTakeoutSession",
                    tdl_testkit::GenericFaultAction::RpcError,
                )
            });
        })
        .await;
    for takeout in [false, true] {
        let err = engine
            .prepare_serve_session(
                &["https://t.me/c/2001/999".to_string()],
                takeout,
                &engine.cancel_token(),
            )
            .await
            .expect_err(
                "empty allowlist must return InvalidInput instead of starting an empty server",
            );
        assert!(
            matches!(err, EngineError::InvalidInput(ref msg) if msg.contains("no downloadable media")),
            "unexpected error: {err:?}"
        );

        let mut warned = false;
        while let Ok(event) = events.try_recv() {
            if let tdl_engine::EngineEvent::LogNotice {
                message,
                level: tdl_engine::NoticeLevel::Warn,
                ..
            } = event
            {
                warned |= message.contains("Could not close the Telegram Takeout session");
            }
        }
        assert_eq!(
            warned, takeout,
            "report cleanup failure without hiding the original error"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
