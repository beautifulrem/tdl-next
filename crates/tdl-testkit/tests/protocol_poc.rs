use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_protocol::{
    BackendConfig, CdnRedirectInfo, FileLocation, HistoryQuery, LinkTarget, MediaLanePurpose,
    MediaPool, MtprotoBackend, OriginRef, PeerIdKind, PeerRefData, ProtocolError, ProxyConfig,
    TakeoutConfig, validate_download_chunk,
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

#[tokio::test]
async fn poc_11_cdn_aes_ctr_file_hash_tamper_and_master_fallback() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(524_288, 0xbb);
    let loc = cluster.seed_file(11_001, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(11_001);
            f.require_reupload_once = true;
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    // 11a. Redirect from master DC
    let err = backend
        .get_file_chunk(&lease, &loc, 0, 524_288, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    assert_eq!(redirect.dc_id, 203);

    // 11b. Download second half (offset 262_144 > 0 to prove non-zero iv[12..16] replacement!)
    // plus reuploadCdnFile handling + SHA-256 FileHash check.
    let chunk = backend
        .get_cdn_file_chunk(&redirect, 1, 262_144, 262_144, false)
        .await
        .expect("cdn chunk with reupload + SHA256 verify");
    assert_eq!(chunk.bytes, payload[262_144..]);

    // 11c. Tampered CDN byte test WITHOUT fallback location must fail with CdnHashMismatch!
    cluster
        .faults
        .update(|f| {
            f.tamper_cdn_offsets.insert(0);
        })
        .await;
    let redirect_no_fallback = CdnRedirectInfo {
        location: None,
        ..(*redirect).clone()
    };
    let tamper_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 0, 262_144, false)
        .await
        .expect_err("tampered CDN bytes must fail SHA-256 verification");
    assert!(matches!(tamper_err, ProtocolError::CdnHashMismatch { .. }));

    // 11d. Tampered CDN byte test WITH master location triggers automatic master-DC fallback!
    let fallback_chunk = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 262_144, false)
        .await
        .expect("automatic master-DC fallback after CDN tamper");
    assert_eq!(fallback_chunk.bytes, payload[..262_144]);

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_12_cdn_sub_block_and_straddling_verify_tamper_and_fallback() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(524_288, 0xcc);
    let loc = cluster.seed_file(12_001, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(12_001);
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    let err = backend
        .get_file_chunk(&lease, &loc, 0, 524_288, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };

    // 12a. Sub-128 KiB (64 KiB) and boundary-straddling (offset=65_536, limit=131_072) succeed cleanly
    // without issuing redundant upload.getCdnFileHashes calls when redirect.file_hashes covers them.
    let sub_chunk = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 65_536, false)
        .await
        .expect("64 KiB CDN chunk");
    assert_eq!(sub_chunk.bytes, payload[..65_536]);

    let straddle_chunk = backend
        .get_cdn_file_chunk(&redirect, 1, 65_536, 131_072, false)
        .await
        .expect("straddling 128 KiB CDN chunk");
    assert_eq!(straddle_chunk.bytes, payload[65_536..196_608]);

    let dc1_log_before = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        dc1_log_before
            .iter()
            .filter(|r| r.constructor_id == 0x91d9_9863) // upload.getCdnFileHashes
            .count(),
        0,
        "must not invoke getCdnFileHashes when redirect.file_hashes already covers range"
    );

    // 12b. Empty file_hashes + combined -404 auth-key eviction + ReuploadNeeded on 64 KiB chunk.
    cluster
        .faults
        .update(|f| {
            f.evict_cdn_auth_key_once = true;
            f.require_reupload_once = true;
        })
        .await;
    let redirect_empty_hashes = CdnRedirectInfo {
        file_hashes: Vec::new(),
        ..(*redirect).clone()
    };
    let retried_chunk = backend
        .get_cdn_file_chunk(&redirect_empty_hashes, 1, 0, 65_536, false)
        .await
        .expect("64 KiB CDN chunk after -404 + ReuploadNeeded + getCdnFileHashes");
    assert_eq!(retried_chunk.bytes, payload[..65_536]);
    assert_eq!(retried_chunk.file_type, "cdn");

    // 12c. Tampered CDN bytes on 64 KiB (limit=65_536) MUST fail with CdnHashMismatch when
    // fallback is disabled (location: None), and fall back cleanly when location: Some(...)!
    cluster
        .faults
        .update(|f| {
            f.tamper_cdn_offsets.insert(0);
        })
        .await;
    let redirect_no_fallback = CdnRedirectInfo {
        location: None,
        ..(*redirect).clone()
    };
    let tamper_sub_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 0, 65_536, false)
        .await
        .expect_err("tampered 64 KiB CDN chunk must fail SHA-256 verification");
    assert!(
        matches!(tamper_sub_err, ProtocolError::CdnHashMismatch { .. }),
        "expected CdnHashMismatch, got {tamper_sub_err:?}"
    );

    let fallback_sub = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 65_536, false)
        .await
        .expect("64 KiB CDN tamper must fall back to master DC");
    assert_eq!(fallback_sub.bytes, payload[..65_536]);

    // 12d. Tampered CDN bytes on boundary-straddling range (offset=65_536, limit=131_072) also reject & fall back.
    cluster
        .faults
        .update(|f| {
            f.tamper_cdn_offsets.clear();
            f.tamper_cdn_offsets.insert(131_072);
        })
        .await;
    let tamper_straddle_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 65_536, 131_072, false)
        .await
        .expect_err("tampered straddling CDN chunk must fail SHA-256 verification");
    assert!(
        matches!(tamper_straddle_err, ProtocolError::CdnHashMismatch { .. }),
        "expected CdnHashMismatch, got {tamper_straddle_err:?}"
    );

    let fallback_straddle = backend
        .get_cdn_file_chunk(&redirect, 1, 65_536, 131_072, false)
        .await
        .expect("straddling CDN tamper must fall back to master DC");
    assert_eq!(fallback_straddle.bytes, payload[65_536..196_608]);

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_13_set_proxy_updates_media_lane_pool_main_handle_for_foreign_dc() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(65_536, 0xdd);
    let loc = cluster.seed_file(13_001, payload.clone()).await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect direct");
    let _cfg = backend
        .refresh_dc_config()
        .await
        .expect("initial direct RPC");

    let socks = MockSocks5Proxy::start(Some(("u2".into(), "p2".into()))).await;
    backend
        .set_proxy(
            ProxyConfig::from_url(&format!("socks5://u2:p2@{}", socks.addr())).expect("socks5 url"),
        )
        .await
        .expect("set_proxy");

    // Acquiring a foreign DC 2 lane after set_proxy must use the NEW proxied main_handle
    // for auth.exportAuthorization and dial DC 2 through the proxy.
    let lease_dc2 = backend
        .acquire_lane(2, MediaLanePurpose::Download)
        .await
        .expect("acquire foreign DC 2 lane after set_proxy");
    let chunk = backend
        .get_file_chunk(
            &lease_dc2,
            &loc.with_dc_id(2),
            0,
            65_536,
            false,
            false,
            None,
        )
        .await
        .expect("download on DC 2 after set_proxy");
    assert_eq!(chunk.bytes, payload);
    assert!(
        socks.tunneled_connections() >= 2,
        "expected both main exportAuthorization and DC 2 media lane to tunnel via SOCKS5, got {}",
        socks.tunneled_connections()
    );

    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    let dc2_log = cluster.dc2_media.metrics().await.request_log;
    assert!(dc1_log.iter().any(|r| r.constructor_id == 0xe5bf_ffcd)); // auth.exportAuthorization
    assert!(dc2_log.iter().any(|r| r.constructor_id == 0xa57a_7dad)); // auth.importAuthorization

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_14_resolve_peer_channel_cache_and_upload_part_validation() {
    let cluster = MockTelegramCluster::start().await;
    let session = cluster.build_client_session();
    let cached_peer = PeerRefData {
        id: 888_999,
        kind: PeerIdKind::Channel,
        access_hash: Some(42_4242),
    };
    session.seed_peer(cached_peer.clone());

    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let resolved = backend
        .resolve_peer(&LinkTarget::ChannelId(888_999))
        .await
        .expect("resolve cached channel");
    assert_eq!(resolved, cached_peer);
    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    assert!(
        !dc1_log.iter().any(|r| r.constructor_id == 0x0a7f_c620),
        "cached channel peer should not call channels.getChannels"
    );

    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Upload)
        .await
        .expect("upload lane");

    let err_small = backend
        .save_file_part(&lease, 9001, -1, vec![1u8; 1024])
        .await
        .expect_err("negative part_index must fail");
    assert!(matches!(err_small, ProtocolError::InvalidChunkSpec(_)));

    let err_big_neg = backend
        .save_big_file_part(&lease, 9002, -1, 2, vec![1u8; 4096])
        .await
        .expect_err("negative big part_index must fail");
    assert!(matches!(err_big_neg, ProtocolError::InvalidChunkSpec(_)));

    let err_big_zero_total = backend
        .save_big_file_part(&lease, 9002, 0, 0, vec![1u8; 4096])
        .await
        .expect_err("zero total_parts must fail");
    assert!(matches!(
        err_big_zero_total,
        ProtocolError::InvalidChunkSpec(_)
    ));

    let err_big_oob = backend
        .save_big_file_part(&lease, 9002, 2, 2, vec![1u8; 4096])
        .await
        .expect_err("part_index >= total_parts must fail");
    assert!(matches!(err_big_oob, ProtocolError::InvalidChunkSpec(_)));

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_15_cdn_empty_and_block_aligned_truncation_fallback() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0xee);
    let loc = cluster.seed_file(15_001, payload.clone()).await;
    // Also seed a non-128KiB-aligned file (200_000 bytes) to prove true EOF still succeeds cleanly.
    let odd_payload = MockTelegramCluster::deterministic_bytes(200_000, 0xef);
    let odd_loc = cluster.seed_file(15_002, odd_payload.clone()).await;

    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(15_001);
            f.cdn_redirect_files.insert(15_002);
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    let err = backend
        .get_file_chunk(&lease, &loc, 0, 262_144, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let redirect_no_fallback = CdnRedirectInfo {
        location: None,
        ..(*redirect).clone()
    };

    // 15a. Rogue CDN returns 0 bytes (CdnFile::File { bytes: [] }) when FileHash proves data exists:
    // location: None MUST fail with CdnHashMismatch (never Ok(empty));
    // location: Some(...) MUST transparently fall back to master DC and return authentic bytes.
    cluster
        .faults
        .update(|f| {
            f.truncate_cdn_offsets.insert(0, 0);
        })
        .await;
    let empty_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 0, 65_536, false)
        .await
        .expect_err("0-byte CDN response when FileHash covers offset 0 must fail");
    assert!(
        matches!(empty_err, ProtocolError::CdnHashMismatch { .. }),
        "expected CdnHashMismatch, got {empty_err:?}"
    );

    let empty_fallback = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 65_536, false)
        .await
        .expect("0-byte CDN response must fall back to master DC");
    assert_eq!(empty_fallback.bytes, payload[..65_536]);

    // 15b. Premature block-aligned truncation (CDN returns valid 128 KiB block 0 when FileHash
    // proves 256 KiB [0..262_144) exists): MUST fail with CdnHashMismatch (location: None)
    // and fall back cleanly to master DC (location: Some(...)).
    cluster
        .faults
        .update(|f| {
            f.truncate_cdn_offsets.clear();
            f.truncate_cdn_offsets.insert(0, 131_072);
        })
        .await;
    let trunc_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 65_536, 131_072, false)
        .await
        .expect_err("premature block-aligned CDN truncation must fail");
    assert!(
        matches!(trunc_err, ProtocolError::CdnHashMismatch { .. }),
        "expected CdnHashMismatch, got {trunc_err:?}"
    );

    let trunc_fallback = backend
        .get_cdn_file_chunk(&redirect, 1, 65_536, 131_072, false)
        .await
        .expect("premature block-aligned CDN truncation must fall back to master DC");
    assert_eq!(trunc_fallback.bytes, payload[65_536..196_608]);

    // 15c. Past-EOF read (offset 262_144 on 262_144-byte file): untrusted CDN has no FileHash
    // covering >= 262_144, so without master-DC location it must fail closed (CdnHashMismatch),
    // and with master-DC fallback (`&redirect`) it verifies EOF and returns empty bytes.
    cluster
        .faults
        .update(|f| {
            f.truncate_cdn_offsets.clear();
        })
        .await;
    let past_eof_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 262_144, 65_536, false)
        .await
        .expect_err("unverified empty CDN EOF without master fallback must fail closed");
    assert!(
        matches!(past_eof_err, ProtocolError::CdnHashMismatch { .. }),
        "expected CdnHashMismatch, got {past_eof_err:?}"
    );
    let past_eof = backend
        .get_cdn_file_chunk(&redirect, 1, 262_144, 65_536, false)
        .await
        .expect("legitimate past-EOF read must verify on master DC and return empty chunk");
    assert!(past_eof.bytes.is_empty());

    // 15d. Legitimate non-128KiB-aligned final partial FileHash block (200_000 bytes) succeeds via CDN.
    let odd_err = backend
        .get_file_chunk(&lease, &odd_loc, 0, 262_144, false, true, None)
        .await
        .expect_err("expected CdnRedirect for odd file");
    let ProtocolError::CdnRedirect(odd_redirect) = odd_err else {
        panic!("expected CdnRedirect, got {odd_err:?}");
    };
    let odd_no_fallback = CdnRedirectInfo {
        location: None,
        ..(*odd_redirect).clone()
    };
    let odd_chunk = backend
        .get_cdn_file_chunk(&odd_no_fallback, 1, 0, 262_144, false)
        .await
        .expect("legitimate 200_000-byte file via CDN must pass without fallback");
    assert_eq!(odd_chunk.bytes, odd_payload);
    assert_eq!(odd_chunk.file_type, "cdn");

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_16_cdn_missing_hashes_empty_response_fallback() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0xf1);
    let loc = cluster.seed_file(16_001, payload.clone()).await;

    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(16_001);
            f.omit_cdn_hashes = true;
            f.truncate_cdn_offsets.insert(0, 0);
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    let err = backend
        .get_file_chunk(&lease, &loc, 0, 65_536, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    assert!(
        redirect.file_hashes.is_empty(),
        "expected empty redirect.file_hashes"
    );
    let redirect_no_fallback = CdnRedirectInfo {
        location: None,
        ..(*redirect).clone()
    };

    // PROBE_C3 regression: redirect.file_hashes is [], master DC returns [] for
    // upload.getCdnFileHashes(0), and rogue CDN DC 203 returns CdnFile::File { bytes: [] }.
    // Must fail closed with CdnHashMismatch when location: None (never Ok(empty)),
    // and transparently fall back to master DC when location: Some(loc).
    let missing_err = backend
        .get_cdn_file_chunk(&redirect_no_fallback, 1, 0, 65_536, false)
        .await
        .expect_err("0-byte CDN response with missing hashes must fail closed");
    assert!(
        matches!(
            missing_err,
            ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 65_536
            }
        ),
        "expected CdnHashMismatch {{ offset: 0, limit: 65536 }}, got {missing_err:?}"
    );

    let fallback = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 65_536, false)
        .await
        .expect("0-byte CDN response with missing hashes must fall back to master DC");
    assert_eq!(fallback.bytes, payload[..65_536]);
    assert_ne!(fallback.file_type, "cdn");

    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    assert!(
        dc1_log.iter().any(|r| {
            r.constructor_id
                == <grammers_tl_types::functions::upload::GetCdnFileHashes as grammers_tl_types::Identifiable>::CONSTRUCTOR_ID
        }),
        "expected upload.getCdnFileHashes call on master DC, got {:?}",
        dc1_log.iter().map(|r| r.constructor_id).collect::<Vec<_>>()
    );
    assert!(
        dc1_log.iter().any(|r| {
            r.constructor_id
                == <grammers_tl_types::functions::upload::GetFile as grammers_tl_types::Identifiable>::CONSTRUCTOR_ID
        }),
        "expected upload.getFile fallback call on master DC"
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn poc_13_cdn_pooled_socket_timeout_evicts_and_forces_fresh_retry() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0xdd);
    let loc = cluster.seed_file(17_001, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(17_001);
        })
        .await;

    let session = cluster.build_client_session();
    let backend = tdl_protocol::GrammersBackend::connect(
        session,
        BackendConfig {
            reconnect_timeout: Some(std::time::Duration::from_millis(800)),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect");
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lane");

    let err = backend
        .get_file_chunk(&lease, &loc, 0, 524_288, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };

    // Concurrent CDN fetches place 2 reusable sockets into `cdn_senders`.
    let (c0, c1) = tokio::join!(
        backend.get_cdn_file_chunk(&redirect, 1, 0, 262_144, false),
        backend.get_cdn_file_chunk(&redirect, 1, 262_144, 262_144, false),
    );
    assert_eq!(c0.expect("chunk 0").bytes, payload[..262_144]);
    assert_eq!(c1.expect("chunk 1").bytes, payload[262_144..524_288]);

    let conns_before = cluster.dc203_cdn.metrics().await.total_connections;

    // Stall the next CDN request past `reconnect_timeout` (800 ms).
    // `try_cdn_fetch` pops 1 pooled socket, times out, evicts it, and sets `force_fresh = true`
    // so the retry skips the 2nd pooled socket and opens a fresh `connect_with_auth` connection.
    cluster
        .faults
        .update(|f| {
            f.stall_next_cdn_get_file = Some(std::time::Duration::from_millis(2000));
        })
        .await;

    let c2 = backend
        .get_cdn_file_chunk(&redirect, 1, 524_288, 262_144, false)
        .await
        .expect("pooled CDN socket timeout must evict and retry on fresh connection");
    assert_eq!(c2.bytes, payload[524_288..786_432]);

    let conns_after = cluster.dc203_cdn.metrics().await.total_connections;
    assert_eq!(
        conns_after,
        conns_before + 1,
        "expected retry to force a fresh CDN connection rather than popping another pooled socket"
    );

    backend.shutdown().await;
}
