use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_protocol::{
    BackendConfig, FileLocation, HistoryQuery, MediaLanePurpose, MediaPool, MtprotoBackend,
    OriginRef, PeerIdKind, PeerRefData, ProtocolError, ProxyConfig, TakeoutConfig,
    validate_download_chunk,
};
use tdl_testkit::mock_dc::MockMessageSpec;
use tdl_testkit::{MockHttpProxy, MockHttpsProxy, MockSocks5Proxy, MockTelegramCluster};
use tokio::task::JoinSet;

#[tokio::test]
async fn poc_1_true_multi_connection_same_dc_prefers_media_only() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x11);
    let loc = cluster.seed_file(1001, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;

    let session = cluster.build_client_session();
    let backend = Arc::new(
        tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );

    let mut set = JoinSet::new();
    for chunk_idx in 0..4u64 {
        let b = Arc::clone(&backend);
        let l = loc.clone();
        set.spawn(async move {
            let lease = b
                .acquire_lane(1, MediaLanePurpose::Download)
                .await
                .expect("acquire lane");
            assert!(lease.is_media_only, "lane should target media_only DC");
            let offset = chunk_idx * 524_288;
            let chunk = b
                .get_file_chunk(&lease, &l, offset, 524_288, false, false, None)
                .await
                .expect("get_file_chunk");
            (offset as usize, chunk.bytes)
        });
    }

    let mut assembled = vec![0u8; payload.len()];
    while let Some(res) = set.join_next().await {
        let (off, bytes) = res.expect("join");
        assembled[off..off + bytes.len()].copy_from_slice(&bytes);
    }

    assert_eq!(Sha256::digest(&assembled), Sha256::digest(&payload));

    let media_metrics = cluster.dc1_media.metrics().await;
    assert!(
        media_metrics.max_concurrent_connections >= 4,
        "expected >= 4 concurrent TCP connections on DC1 media, got {}",
        media_metrics.max_concurrent_connections
    );
    assert!(
        media_metrics.distinct_session_ids.len() >= 4,
        "expected >= 4 distinct MTProto session_ids, got {}",
        media_metrics.distinct_session_ids.len()
    );

    let primary_metrics = cluster.dc1_primary.metrics().await;
    assert!(
        !primary_metrics
            .request_log
            .iter()
            .any(|r| r.constructor_id == 0xbe53_35be),
        "upload.getFile must use media_only DC, not primary DC"
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_2_multi_dc_file_migrate_exports_and_imports_auth() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(524_288, 0x22);
    let loc = cluster.seed_file(2002, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.migrate_file_to_dc.insert(2002, 2);
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let lease_dc1 = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("dc1 lane");
    let err = backend
        .get_file_chunk(&lease_dc1, &loc, 0, 524_288, false, false, None)
        .await
        .expect_err("expected FILE_MIGRATE_2");
    assert_eq!(err, ProtocolError::FileMigrate { dc_id: 2 });
    drop(lease_dc1);

    // Acquiring lane on foreign DC 2 automatically executes exportAuthorization + importAuthorization.
    let lease_dc2 = backend
        .acquire_lane(2, MediaLanePurpose::Download)
        .await
        .expect("dc2 lane");
    let migrated_loc = loc.with_dc_id(2);
    let chunk = backend
        .get_file_chunk(&lease_dc2, &migrated_loc, 0, 524_288, false, false, None)
        .await
        .expect("download after migrate");
    assert_eq!(chunk.bytes, payload);

    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    let dc2_log = cluster.dc2_media.metrics().await.request_log;
    assert!(dc1_log.iter().any(|r| r.constructor_id == 0xe5bf_ffcd)); // auth.exportAuthorization
    assert!(dc2_log.iter().any(|r| r.constructor_id == 0xa57a_7dad)); // auth.importAuthorization

    backend.shutdown().await;
}

#[test]
fn poc_3_chunk_alignment_rejects_1mib_and_boundary_crossing() {
    assert!(matches!(
        validate_download_chunk(0, 1_048_576, false),
        Err(ProtocolError::InvalidChunkSpec(_))
    ));
    assert!(matches!(
        validate_download_chunk(1_044_480, 8192, false),
        Err(ProtocolError::InvalidChunkSpec(_))
    ));
    assert!(validate_download_chunk(0, 524_288, false).is_ok());
    assert!(validate_download_chunk(524_288, 524_288, false).is_ok());
}

#[tokio::test]
async fn poc_4_pipelined_uploads_small_and_big_files() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(40)))
        .await;

    let session = cluster.build_client_session();
    let backend = Arc::new(
        tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );

    // 4a. Small file (2 MiB <= 10 MiB) pipelined >= 2 in-flight parts on 1 lane via saveFilePart
    let small_data = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x33);
    let small_id = 3001i64;
    let lease = Arc::new(
        backend
            .acquire_lane(1, MediaLanePurpose::Upload)
            .await
            .expect("upload lane"),
    );
    let mut set = JoinSet::new();
    for (idx, part) in small_data.chunks(524_288).enumerate() {
        let b = Arc::clone(&backend);
        let l = Arc::clone(&lease);
        let bytes = part.to_vec();
        set.spawn(async move {
            b.save_file_part(&l, small_id, idx as i32, bytes)
                .await
                .expect("save_file_part");
        });
    }
    while let Some(res) = set.join_next().await {
        res.expect("join");
    }
    drop(lease);

    let (assembled_small, is_big_small) = cluster
        .get_uploaded_file(small_id)
        .await
        .expect("uploaded small");
    assert!(!is_big_small);
    assert_eq!(assembled_small, small_data);
    assert!(
        cluster.dc1_media.metrics().await.max_concurrent_uploads >= 2,
        "expected >= 2 pipelined in-flight upload RPCs on same lane"
    );

    // 4b. Big file (11 MiB > 10 MiB) via saveBigFilePart
    let big_data = MockTelegramCluster::deterministic_bytes(11 * 1024 * 1024, 0x44);
    let big_id = 3002i64;
    let total_parts = big_data.len().div_ceil(524_288) as i32;
    let mut big_set = JoinSet::new();
    for (idx, part) in big_data.chunks(524_288).enumerate() {
        let b = Arc::clone(&backend);
        let bytes = part.to_vec();
        big_set.spawn(async move {
            let lease = b
                .acquire_lane(1, MediaLanePurpose::Upload)
                .await
                .expect("big lane");
            b.save_big_file_part(&lease, big_id, idx as i32, total_parts, bytes)
                .await
                .expect("save_big_file_part");
        });
    }
    while let Some(res) = big_set.join_next().await {
        res.expect("join");
    }

    let (assembled_big, is_big_big) = cluster
        .get_uploaded_file(big_id)
        .await
        .expect("uploaded big");
    assert!(is_big_big);
    assert_eq!(Sha256::digest(&assembled_big), Sha256::digest(&big_data));

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_5_media_groups_concurrent_without_deadlock() {
    let cluster = MockTelegramCluster::start().await;
    let peer = PeerRefData {
        id: 500,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut expected = Vec::new();
    for i in 0..4 {
        let data = MockTelegramCluster::deterministic_bytes(524_288, (0x50 + i) as u8);
        let fid = 5000 + i64::from(i);
        cluster.seed_file(fid, data.clone()).await;
        cluster
            .seed_message(MockMessageSpec {
                id: 100 + i,
                peer_id: 500,
                grouped_id: Some(777),
                text: format!("item {i}"),
                file_id: fid,
                file_name: format!("album_{i}.bin"),
                dc_id: 1,
                file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
            })
            .await;
        expected.push((100 + i, data));
    }

    let session = cluster.build_client_session();
    let backend = Arc::new(
        tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );

    let msgs = backend
        .get_messages(&peer, &[100, 101, 102, 103])
        .await
        .expect("get_messages");
    assert_eq!(msgs.len(), 4);
    assert!(msgs.iter().all(|m| m.grouped_id == Some(777)));

    let mut set = JoinSet::new();
    for msg in msgs {
        let b = Arc::clone(&backend);
        set.spawn(async move {
            let media = msg.media.expect("media");
            let lease = b
                .acquire_lane(media.location.dc_id(), MediaLanePurpose::Download)
                .await
                .expect("lane");
            let chunk = b
                .get_file_chunk(&lease, &media.location, 0, 524_288, false, false, None)
                .await
                .expect("chunk");
            (msg.id, chunk.bytes)
        });
    }

    let mut actual = Vec::new();
    while let Some(res) = set.join_next().await {
        actual.push(res.expect("join"));
    }
    actual.sort_by_key(|(id, _)| *id);
    assert_eq!(actual, expected);

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_6_proxy_tunneling_socks5_http_and_strict_https() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0x66);
    let loc = cluster.seed_file(6001, payload.clone()).await;

    // 6a. SOCKS5 proxy with username/password
    let socks = MockSocks5Proxy::start(Some(("u1".into(), "p1".into()))).await;
    let b_socks = tdl_protocol::GrammersBackend::connect(
        cluster.build_client_session(),
        BackendConfig {
            proxy: ProxyConfig::from_url(&format!("socks5://u1:p1@{}", socks.addr()))
                .expect("socks5 proxy url"),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("socks5 connect");
    let lease = b_socks
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("socks5 lane");
    let chunk = b_socks
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect("socks5 get_file");
    assert_eq!(chunk.bytes, payload);
    assert!(socks.tunneled_connections() >= 1);
    b_socks.shutdown().await;

    // 6b. Plain HTTP CONNECT proxy
    let http = MockHttpProxy::start().await;
    let b_http = tdl_protocol::GrammersBackend::connect(
        cluster.build_client_session(),
        BackendConfig {
            proxy: ProxyConfig::from_url(&format!("http://{}", http.addr()))
                .expect("http proxy url"),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("http connect");
    let lease = b_http
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("http lane");
    let chunk = b_http
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect("http get_file");
    assert_eq!(chunk.bytes, payload);
    assert!(http.tunneled_connections() >= 1);
    b_http.shutdown().await;

    // 6c. HTTPS CONNECT proxy: untrusted self-signed cert MUST fail strict TLS!
    let https = MockHttpsProxy::start().await;
    let b_untrusted = tdl_protocol::GrammersBackend::connect(
        cluster.build_client_session(),
        BackendConfig {
            proxy: ProxyConfig::from_url(&format!("https://{}", https.addr()))
                .expect("https proxy url"),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("bridge starts");
    // Dialing through untrusted cert must fail with Disconnect/Proxy error
    let untrusted_res = b_untrusted.refresh_dc_config().await;
    assert!(
        untrusted_res.is_err(),
        "untrusted HTTPS proxy cert must be rejected by strict TLS"
    );
    b_untrusted.shutdown().await;

    // 6d. HTTPS CONNECT proxy with trusted custom CA cert MUST succeed!
    let b_trusted = tdl_protocol::GrammersBackend::connect(
        cluster.build_client_session(),
        BackendConfig {
            proxy: ProxyConfig::HttpConnect {
                host: https.addr().ip().to_string(),
                port: https.addr().port(),
                username: None,
                password: None,
                tls: true,
                tls_verify: true,
                custom_ca_pem: Some(https.ca_cert_pem().to_vec()),
            },
            ..BackendConfig::default()
        },
    )
    .await
    .expect("https trusted connect");
    let lease = b_trusted
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("https lane");
    let chunk = b_trusted
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect("https get_file");
    assert_eq!(chunk.bytes, payload);
    assert!(https.tunneled_connections() >= 1);
    b_trusted.shutdown().await;
}

#[tokio::test]
async fn poc_7_cancellation_drops_leases_and_resumes_cleanly() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x77);
    let loc = cluster.seed_file(7001, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(25)))
        .await;

    let session = cluster.build_client_session();
    let backend = Arc::new(
        tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );

    let mut buffer = vec![0u8; payload.len()];
    let mut done_offsets = Vec::new();
    for idx in 0..2u64 {
        let lease = backend
            .acquire_lane(1, MediaLanePurpose::Download)
            .await
            .expect("lane");
        let off = idx * 524_288;
        let chunk = backend
            .get_file_chunk(&lease, &loc, off, 524_288, false, false, None)
            .await
            .expect("chunk");
        buffer[off as usize..off as usize + chunk.bytes.len()].copy_from_slice(&chunk.bytes);
        done_offsets.push(idx);
    }

    // Simulated cancellation: all leases dropped -> in_flight must be 0
    assert_eq!(backend.pool_metrics().await.total_in_flight, 0);

    // Resume remaining chunks
    for idx in 2..4u64 {
        let lease = backend
            .acquire_lane(1, MediaLanePurpose::Download)
            .await
            .expect("resume lane");
        let off = idx * 524_288;
        let chunk = backend
            .get_file_chunk(&lease, &loc, off, 524_288, false, false, None)
            .await
            .expect("resume chunk");
        buffer[off as usize..off as usize + chunk.bytes.len()].copy_from_slice(&chunk.bytes);
    }
    assert_eq!(backend.pool_metrics().await.total_in_flight, 0);
    assert_eq!(Sha256::digest(&buffer), Sha256::digest(&payload));

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_8_file_reference_expired_refreshes_and_succeeds() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0x88);
    let stale_ref = vec![0x01, 0x02, 0x03, 0x04];
    let fresh_ref = vec![0x99, 0x88, 0x77, 0x66];

    let _ = cluster.seed_file(8001, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    let peer = PeerRefData {
        id: 800,
        kind: PeerIdKind::Channel,
        access_hash: Some(888),
    };
    cluster
        .seed_message(MockMessageSpec {
            id: 801,
            peer_id: 800,
            grouped_id: None,
            text: "refresh test".into(),
            file_id: 8001,
            file_name: "ref.bin".into(),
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

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let stale_loc = FileLocation::Document {
        dc_id: 1,
        id: 8001,
        access_hash: 8001 * 111,
        file_reference: stale_ref,
        thumb_size: None,
    };
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");
    let err = backend
        .get_file_chunk(&lease, &stale_loc, 0, 65_536, false, false, None)
        .await
        .expect_err("expected FILE_REFERENCE_EXPIRED");
    assert_eq!(err, ProtocolError::FileReferenceExpired);

    let refreshed = backend
        .refresh_file_reference(&OriginRef::Message {
            peer,
            message_id: 801,
        })
        .await
        .expect("refresh");
    assert_eq!(refreshed.len(), 1);
    let fresh_loc = refreshed[0].location.clone();
    let chunk = backend
        .get_file_chunk(&lease, &fresh_loc, 0, 65_536, false, false, None)
        .await
        .expect("download with fresh file_ref");
    assert_eq!(chunk.bytes, payload);

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_9_rate_limits_flood_wait_and_premium_wait() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0x99);
    let loc = cluster.seed_file(9001, payload).await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((5, false)))
        .await;
    let err1 = backend
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect_err("expected FLOOD_WAIT_5");
    assert_eq!(
        err1,
        ProtocolError::FloodWait {
            seconds: 5,
            premium: false
        }
    );

    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((12, true)))
        .await;
    let err2 = backend
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect_err("expected FLOOD_PREMIUM_WAIT_12");
    assert_eq!(
        err2,
        ProtocolError::FloodWait {
            seconds: 12,
            premium: true
        }
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_10_invoke_with_takeout_wraps_history_and_get_file() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0xaa);
    let loc = cluster.seed_file(10_001, payload.clone()).await;
    let peer = PeerRefData {
        id: 1000,
        kind: PeerIdKind::Channel,
        access_hash: Some(1111),
    };
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 1000,
            grouped_id: None,
            text: "takeout item".into(),
            file_id: 10_001,
            file_name: "takeout.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let tid = backend
        .init_takeout(&TakeoutConfig::default())
        .await
        .expect("init_takeout");
    let hist = backend
        .get_history(
            &peer,
            HistoryQuery {
                offset_id: 0,
                limit: 10,
                takeout_id: Some(tid),
                ..Default::default()
            },
        )
        .await
        .expect("get_history with takeout");
    assert_eq!(hist.len(), 1);

    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");
    let chunk = backend
        .get_file_chunk(&lease, &loc, 0, 65_536, false, false, Some(tid))
        .await
        .expect("get_file with takeout");
    assert_eq!(chunk.bytes, payload);

    backend
        .finish_takeout(tid, true)
        .await
        .expect("finish_takeout");

    let primary_log = cluster.dc1_primary.metrics().await.request_log;
    let media_log = cluster.dc1_media.metrics().await.request_log;
    assert!(
        primary_log
            .iter()
            .any(|r| r.constructor_id == 0x4423_e6c5 && r.takeout_id == Some(tid.0))
    );
    assert!(
        media_log
            .iter()
            .any(|r| r.constructor_id == 0xbe53_35be && r.takeout_id == Some(tid.0))
    );

    backend.shutdown().await;
}
