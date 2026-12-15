use tdl_protocol::{
    BackendConfig, ChatBackend, ConnectionBackend, LinkTarget, MediaPool, PeerIdKind, PeerRefData,
    ProtocolError, ProxyConfig,
};
use tdl_testkit::{MockChannelSpec, MockSocks5Proxy, MockTelegramCluster};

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
    let lease = backend.acquire_lane(1).await.expect("lane");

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
    let mut redirect_no_fallback = (*redirect).clone();
    redirect_no_fallback.location = None;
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
    let lease = backend.acquire_lane(1).await.expect("lane");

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
    let mut redirect_empty_hashes = (*redirect).clone();
    redirect_empty_hashes.file_hashes.clear();
    redirect_empty_hashes.location = None;
    let retried_chunk = backend
        .get_cdn_file_chunk(&redirect_empty_hashes, 1, 0, 65_536, false)
        .await
        .expect("64 KiB CDN chunk after -404 + ReuploadNeeded + getCdnFileHashes");
    assert_eq!(retried_chunk.bytes, payload[..65_536]);

    // 12c. Tampered CDN bytes on 64 KiB (limit=65_536) MUST fail with CdnHashMismatch when
    // fallback is disabled (location: None), and fall back cleanly when location: Some(...)!
    cluster
        .faults
        .update(|f| {
            f.tamper_cdn_offsets.insert(0);
        })
        .await;
    let mut redirect_no_fallback = (*redirect).clone();
    redirect_no_fallback.location = None;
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

    let old_home = backend.acquire_lane(1).await.expect("original home lane");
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
        .acquire_lane(2)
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

    let new_home = backend
        .acquire_lane(1)
        .await
        .expect("replacement home lane");
    assert_eq!(old_home.lane_index, new_home.lane_index);
    assert_ne!(old_home.session_id_tag, new_home.session_id_tag);
    let stale = backend
        .get_file_chunk(&old_home, &loc, 0, 65_536, false, false, None)
        .await;
    assert!(
        matches!(stale, Err(ProtocolError::TransientDisconnect(_))),
        "got {stale:?}"
    );
    let chunk = backend
        .get_file_chunk(&new_home, &loc, 0, 65_536, false, false, None)
        .await
        .expect("replacement home lane works");
    assert_eq!(chunk.bytes, payload);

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
    let audit = cluster.audit_log().await;
    assert!(
        !audit.iter().any(|e| e.rpc_name == "channels.getChannels"),
        "cached channel peer should not call channels.getChannels"
    );

    let lease = backend.acquire_lane(1).await.expect("upload lane");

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

    cluster.clear_audit_log().await;
    let bad_part = backend
        .save_big_file_part(&lease, 9002, 0, 2, vec![1; 98_304])
        .await
        .expect_err("a non-final 96 KiB part cannot divide 512 KiB");
    assert!(matches!(bad_part, ProtocolError::InvalidChunkSpec(_)));
    assert!(cluster.audit_log().await.is_empty());
    backend
        .save_big_file_part(&lease, 9002, 1, 2, vec![1; 98_304])
        .await
        .expect("a final 96 KiB part is allowed");

    backend.shutdown().await;
}

#[tokio::test]
async fn resolve_peer_channel_id_fetches_and_caches_an_uncached_channel() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 777_001,
            access_hash: 7_770,
            title: "Probe".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let backend = tdl_protocol::GrammersBackend::connect(
        cluster.build_client_session(),
        BackendConfig::default(),
    )
    .await
    .expect("connect");
    let get_channels_calls = || async {
        let audit = cluster.audit_log().await;
        audit
            .iter()
            .filter(|e| e.rpc_name == "channels.getChannels")
            .count()
    };

    let expected = PeerRefData {
        id: 777_001,
        kind: PeerIdKind::Channel,
        access_hash: Some(7_770),
    };
    let resolved = backend
        .resolve_peer(&LinkTarget::ChannelId(777_001))
        .await
        .expect("resolve channel");
    assert_eq!(resolved, expected);
    assert_eq!(get_channels_calls().await, 1);

    let again = backend
        .resolve_peer(&LinkTarget::ChannelId(777_001))
        .await
        .expect("resolve cached channel");
    assert_eq!(again, expected);
    assert_eq!(
        get_channels_calls().await,
        1,
        "the first lookup seeds the cache"
    );

    let err = backend
        .resolve_peer(&LinkTarget::ChannelId(777_002))
        .await
        .expect_err("unknown channel");
    assert!(
        matches!(&err, ProtocolError::NotFound(msg) if msg == "channel 777002 not found"),
        "{err:?}"
    );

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
    let lease = backend.acquire_lane(1).await.expect("lane");

    let err = backend
        .get_file_chunk(&lease, &loc, 0, 262_144, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let mut redirect_no_fallback = (*redirect).clone();
    redirect_no_fallback.location = None;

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
    let mut odd_no_fallback = (*odd_redirect).clone();
    odd_no_fallback.location = None;
    let odd_chunk = backend
        .get_cdn_file_chunk(&odd_no_fallback, 1, 0, 262_144, false)
        .await
        .expect("legitimate 200_000-byte file via CDN must pass without fallback");
    assert_eq!(odd_chunk.bytes, odd_payload);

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
    let lease = backend.acquire_lane(1).await.expect("lane");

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
    let mut redirect_no_fallback = (*redirect).clone();
    redirect_no_fallback.location = None;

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
async fn cdn_pooled_socket_timeout_evicts_and_forces_fresh_retry() {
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
    let lease = backend.acquire_lane(1).await.expect("lane");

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
