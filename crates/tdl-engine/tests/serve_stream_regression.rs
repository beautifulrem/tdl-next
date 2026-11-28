use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::{EngineConfig, EngineError, EngineHandle, ServeMediaEntry};
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tempfile::tempdir;
use tokio::task::JoinSet;

async fn setup_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app_cfg.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app_cfg).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

#[tokio::test]
async fn serve_reader_non_4kib_hash_coverage_partial_falls_back_to_master_dc() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(20_000, 0x51);
    let loc = cluster.seed_file(9600, payload.clone()).await;

    let h0: [u8; 32] = Sha256::digest(&payload[0..4096]).into();
    let h1: [u8; 32] = Sha256::digest(&payload[4096..10_000]).into();
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9600);
            f.custom_cdn_hashes = Some(vec![
                tdl_protocol::FileHashEntry {
                    offset: 0,
                    limit: 4096,
                    hash: h0,
                },
                tdl_protocol::FileHashEntry {
                    offset: 4096,
                    limit: 5904,
                    hash: h1,
                },
            ]);
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = ServeMediaEntry {
        dialog_id: 90,
        message_id: 1,
        file_name: "unaligned.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("unaligned.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = engine.open_serve_reader(entry);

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
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Serve Chan".into(),
            username: Some("servechan".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 11,
            peer_id: 2001,
            grouped_id: None,
            text: "serve item".into(),
            file_id: 9700,
            file_name: "movie.bin".into(),
            dc_id: 1,
            file_ref: stale_ref.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_ref.clone());
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 11,
        file_name: "movie.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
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
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = Arc::new(engine.open_serve_reader_with_options(entry, None, 0));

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
    let missing_entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 999,
        file_name: "deleted.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: 4096,
        mtime: None,
        media: MediaDescriptor {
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
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let missing_reader = engine.open_serve_reader(missing_entry);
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
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Takeout Serve".into(),
            username: Some("takeoutserve".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 15,
            peer_id: 2001,
            grouped_id: None,
            text: "takeout media".into(),
            file_id: 9800,
            file_name: "takeout.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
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
    assert_eq!(session.entries.len(), 1);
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

    let reader = engine.open_serve_reader_with_options(session.entries[0].clone(), Some(tid), 0);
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
