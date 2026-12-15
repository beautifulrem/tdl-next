use std::sync::Arc;

use tdl_protocol::{
    AuthBackend, BackendConfig, ChatBackend, FileLocation, ForwardRequest, GrammersBackend,
    MediaPool, MessageSender, OriginRef, PeerIdKind, PeerRefData, ProtocolError, SendMediaRequest,
    SendTextRequest, TakeoutBackend, UploadedFileDescriptor,
};
use tdl_testkit::{MockChannelSpec, MockChatSpec, MockTelegramCluster, MockUserSpec};

#[tokio::test]
async fn concurrent_lane_and_import_auth_generate_one_key_per_dc() {
    let cluster = MockTelegramCluster::start().await;
    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        BackendConfig {
            endpoint_override: Some((1, cluster.dc1_primary.addr)),
            test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect lazy");
    backend
        .refresh_dc_config()
        .await
        .expect("refresh_dc_config");
    let exported = backend.export_auth(2).await.expect("export DC2 auth");
    let keys_before = cluster.state_snapshot().await.auth_keys.len();

    // A media lane and an imported authorization for the same new DC both need its auth
    // key; the second caller must reuse the first key, not run a second DH exchange
    // and overwrite a key the other is already using.
    let (lane, import) = tokio::join!(backend.acquire_lane(2), backend.import_auth(2, exported));
    let lease = lane.expect("acquire DC2 lane");
    import.expect("import DC2 auth");

    let keys_after = cluster.state_snapshot().await.auth_keys.len();
    assert_eq!(keys_after - keys_before, 1, "one DH exchange for DC 2");

    drop(lease);
    backend.shutdown().await;
}

#[tokio::test]
async fn user_profile_and_chat_photo_refresh_and_download() {
    let cluster = MockTelegramCluster::start().await;
    let user_photo_bytes = MockTelegramCluster::deterministic_bytes(16_384, 0x11);
    let chat_photo_bytes = MockTelegramCluster::deterministic_bytes(20_480, 0x22);
    let chan_photo_bytes = MockTelegramCluster::deterministic_bytes(24_576, 0x33);

    cluster
        .seed_peer_photo(7001, user_photo_bytes.clone())
        .await;
    cluster
        .seed_peer_photo(7002, chat_photo_bytes.clone())
        .await;
    cluster
        .seed_peer_photo(7003, chan_photo_bytes.clone())
        .await;

    cluster
        .seed_user(MockUserSpec {
            id: 101,
            access_hash: 555,
            username: Some("alice".into()),
            first_name: Some("Alice".into()),
            last_name: None,
            phone: Some("+10001".into()),
            photo_id: Some((7001, 1)),
        })
        .await;
    cluster
        .seed_chat(MockChatSpec {
            id: 202,
            title: "Legacy Group".into(),
            noforwards: false,
            photo_id: Some((7002, 1)),
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 303,
            access_hash: 777,
            title: "Supergroup".into(),
            username: Some("sg303".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: Some((7003, 1)),
        })
        .await;

    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let user_media = backend
        .refresh_file_reference(&OriginRef::UserProfile {
            user: PeerRefData {
                id: 101,
                kind: PeerIdKind::User,
                access_hash: Some(555),
            },
        })
        .await
        .expect("UserProfile refresh");
    assert_eq!(user_media.len(), 1);
    assert!(matches!(
        user_media[0].location,
        FileLocation::PeerPhoto { photo_id: 7001, .. }
    ));

    let chat_media = backend
        .refresh_file_reference(&OriginRef::ChatPhoto {
            chat: PeerRefData {
                id: 202,
                kind: PeerIdKind::Chat,
                access_hash: None,
            },
        })
        .await
        .expect("ChatPhoto (Chat) refresh");
    assert_eq!(chat_media.len(), 1);

    let chan_media = backend
        .refresh_file_reference(&OriginRef::ChatPhoto {
            chat: PeerRefData {
                id: 303,
                kind: PeerIdKind::Channel,
                access_hash: Some(777),
            },
        })
        .await
        .expect("ChatPhoto (Channel) refresh");
    assert_eq!(chan_media.len(), 1);

    let lease = backend.acquire_lane(1).await.expect("lane");
    let got_user = backend
        .get_file_chunk(
            &lease,
            &user_media[0].location,
            0,
            65_536,
            false,
            false,
            None,
        )
        .await
        .expect("download user photo");
    assert_eq!(got_user.bytes, user_photo_bytes);

    let got_chat = backend
        .get_file_chunk(
            &lease,
            &chat_media[0].location,
            0,
            65_536,
            false,
            false,
            None,
        )
        .await
        .expect("download chat photo");
    assert_eq!(got_chat.bytes, chat_photo_bytes);

    let got_chan = backend
        .get_file_chunk(
            &lease,
            &chan_media[0].location,
            0,
            65_536,
            false,
            false,
            None,
        )
        .await
        .expect("download channel photo");
    assert_eq!(got_chan.bytes, chan_photo_bytes);

    backend.shutdown().await;
}

#[tokio::test]
async fn thread_zero_reply_to_guard_and_m4_rpcs() {
    let cluster = MockTelegramCluster::start().await;
    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let target = PeerRefData {
        id: 500,
        kind: PeerIdKind::Channel,
        access_hash: Some(1234),
    };

    // thread=0 must NOT emit InputReplyTo or top_msg_id=Some(0).
    let _ = backend
        .send_text_message(SendTextRequest {
            target: target.clone(),
            text: "hello".to_string(),
            entities: Vec::new(),
            reply_to_topic_id: Some(0),
            silent: false,
        })
        .await
        .expect("send_text_message");

    let _ = backend
        .send_media(SendMediaRequest {
            target: target.clone(),
            reply_to_topic_id: Some(0),
            silent: false,
            items: vec![UploadedFileDescriptor {
                file_id: 42,
                parts: 1,
                name: "a.bin".into(),
                md5_checksum: "d41d8cd98f00b204e9800998ecf8427e".into(),
                is_big: false,
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: "cap".into(),
                caption_entities: Vec::new(),
                thumb: None,
                video_meta: None,
                audio_meta: None,
                force_file: false,
            }],
        })
        .await
        .expect("send_media");

    let _ = backend
        .forward_messages(ForwardRequest {
            from: target.clone(),
            to: target.clone(),
            message_ids: vec![10],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: Some(0),
        })
        .await
        .expect("forward_messages");

    let records = cluster.sent_records().await;
    assert_eq!(records.len(), 3);
    for rec in &records {
        assert!(!rec.has_reply_to, "thread=0 must omit reply_to/top_msg_id");
        assert!(!rec.has_entities, "empty entities must remain None");
    }

    // Check SLOWMODE_WAIT, TAKEOUT_INIT_DELAY, CHAT_FORWARDS_RESTRICTED, get_self_user, log_out.
    cluster
        .faults
        .update(|f| {
            f.next_takeout_init_delay = Some(7);
            f.next_slowmode_wait = Some(9);
            f.chat_forwards_restricted = true;
        })
        .await;

    let td_err = backend
        .init_takeout(&Default::default())
        .await
        .expect_err("takeout init delay");
    assert_eq!(td_err, ProtocolError::TakeoutInitDelay { seconds: 7 });

    let sm_err = backend
        .send_text_message(SendTextRequest {
            target: target.clone(),
            text: "slow".into(),
            entities: Vec::new(),
            reply_to_topic_id: None,
            silent: false,
        })
        .await
        .expect_err("slowmode wait");
    assert_eq!(sm_err, ProtocolError::SlowmodeWait { seconds: 9 });

    let fwd_err = backend
        .forward_messages(ForwardRequest {
            from: target.clone(),
            to: target,
            message_ids: vec![1],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: None,
        })
        .await
        .expect_err("forwards restricted");
    assert_eq!(fwd_err, ProtocolError::ForwardsRestricted);

    let me = backend
        .get_self_user()
        .await
        .expect("get_self_user")
        .expect("some self");
    assert_eq!(me.id, 42_001);
    assert_eq!(me.phone.as_deref(), Some("10000000001"));

    backend.log_out().await.expect("log_out");
    backend.shutdown().await;
}

#[tokio::test]
async fn live_foreign_dc_acquire_lane_discovers_media_only_once() {
    let cluster = MockTelegramCluster::start().await;
    // Simulate a live phone/QR session (`test_dc_pubkey_pem: None`): primary endpoints + auth keys
    // for DC 1 and DC 2 exist, while `media_only` and `cdn` tables start empty.
    let mut snap = cluster.build_client_session().export_snapshot();
    snap.media_only_endpoints.clear();
    snap.cdn_endpoints.clear();
    let session = Arc::new(tdl_protocol::TdlSession::from_snapshot(snap));
    session.set_dc_endpoint(1, cluster.dc1_primary.addr, None, false, false);
    session.set_dc_endpoint(2, cluster.dc2_primary.addr, None, false, false);

    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        BackendConfig {
            prefer_media_only: true,
            test_dc_pubkey_pem: None,
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect");

    let count_get_config = || async {
        cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0xc4f9_186b)
            .count()
    };

    // Warm MainConnection's lazy `initConnection(help.getConfig)` before measuring `acquire_lane`.
    let _ = backend.get_self_user().await;
    let baseline = count_get_config().await;

    // Home DC lane does not trigger a foreign media_only discovery refresh.
    let home_lease = backend.acquire_lane(1).await.expect("home lane");
    drop(home_lease);
    let before_foreign = count_get_config().await;
    assert_eq!(
        before_foreign, baseline,
        "home DC acquire_lane must not trigger help.getConfig"
    );

    // First foreign DC acquire triggers help.getConfig and upgrades to DC 2's media_only endpoint.
    let foreign_lease = backend.acquire_lane(2).await.expect("foreign lane");
    assert!(
        foreign_lease.is_media_only,
        "expected foreign DC acquire_lane to discover and use media_only endpoint"
    );
    drop(foreign_lease);
    let after_first_foreign = count_get_config().await;
    assert_eq!(
        after_first_foreign - before_foreign,
        1,
        "first foreign DC acquire must trigger exactly one help.getConfig"
    );

    // Subsequent acquires must not re-fire help.getConfig.
    let foreign_lease_2 = backend.acquire_lane(2).await.expect("foreign lane 2");
    assert!(foreign_lease_2.is_media_only);
    drop(foreign_lease_2);
    assert_eq!(
        count_get_config().await,
        after_first_foreign,
        "subsequent foreign DC acquires must reuse cached media_only table"
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn concurrent_config_refresh_coalesces_across_lanes_and_missing_cdn_dcs() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16_384, 0x5A);
    let loc = cluster.seed_file(22_001, payload.clone()).await;

    let mut snap = cluster.build_client_session().export_snapshot();
    snap.media_only_endpoints.clear();
    snap.cdn_endpoints.clear();
    let session = Arc::new(tdl_protocol::TdlSession::from_snapshot(snap));
    session.set_dc_endpoint(1, cluster.dc1_primary.addr, None, false, false);
    session.set_dc_endpoint(2, cluster.dc2_primary.addr, None, false, false);

    let backend = Arc::new(
        GrammersBackend::connect(
            Arc::clone(&session),
            BackendConfig {
                max_lanes_per_dc: 6,
                prefer_media_only: true,
                test_dc_pubkey_pem: None,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect"),
    );

    let count_get_config = || async {
        cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0xc4f9_186b)
            .count()
    };

    // Warm MainConnection's lazy `initConnection(help.getConfig)` before measuring refreshes.
    let _ = backend.get_self_user().await;
    let baseline = count_get_config().await;

    // 1. Six concurrent foreign-DC lane acquires must coalesce onto a single help.getConfig.
    let workers = 6usize;
    let lane_barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut lane_handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&lane_barrier);
        lane_handles.push(tokio::spawn(async move {
            bar.wait().await;
            let lease = b.acquire_lane(2).await.expect("foreign lane");
            lease.is_media_only
        }));
    }
    for h in lane_handles {
        assert!(h.await.expect("join lane"), "expected media_only lane");
    }
    let after_lanes = count_get_config().await;
    assert_eq!(
        after_lanes - baseline,
        1,
        "concurrent foreign DC acquire_lane calls must trigger exactly one help.getConfig"
    );

    // 2. Six concurrent CDN fetches across two distinct absent CDN DCs (98 and 99) must coalesce
    // onto a single help.getConfig and cache both as missing without evicting each other.
    let make_missing_cdn = |dc_id: i32| {
        Arc::new(tdl_protocol::CdnRedirectInfo {
            dc_id,
            file_token: vec![1, 2, 3, 4],
            encryption_key: [0x11; 32],
            encryption_iv: [0x22; 16],
            file_hashes: Vec::new(),
            location: Some(loc.clone()),
            takeout_id: None,
        })
    };
    let missing_cdn_98 = make_missing_cdn(98);
    let missing_cdn_99 = make_missing_cdn(99);
    let cdn_barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut cdn_handles = Vec::with_capacity(workers);
    for idx in 0..workers {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&cdn_barrier);
        let redir = if idx % 2 == 0 {
            Arc::clone(&missing_cdn_98)
        } else {
            Arc::clone(&missing_cdn_99)
        };
        cdn_handles.push(tokio::spawn(async move {
            bar.wait().await;
            b.get_cdn_file_chunk(&redir, 1, 0, 4096, true)
                .await
                .expect("fallback chunk from master DC")
        }));
    }
    for h in cdn_handles {
        let chunk = h.await.expect("join cdn");
        assert_eq!(chunk.bytes, payload[..4096]);
    }
    let after_cdn = count_get_config().await;
    assert_eq!(
        after_cdn - after_lanes,
        1,
        "concurrent misses across distinct absent CDN DCs must coalesce onto one help.getConfig"
    );

    // A third distinct absent CDN DC (97) refreshes once without evicting 98/99 from the
    // negative cache, so interleaved follow-ups for 98, 99, and 97 fire zero further refreshes.
    let missing_cdn_97 = make_missing_cdn(97);
    let chunk_97 = backend
        .get_cdn_file_chunk(&missing_cdn_97, 1, 0, 4096, true)
        .await
        .expect("fallback chunk for dc 97");
    assert_eq!(chunk_97.bytes, payload[..4096]);
    let after_dc97 = count_get_config().await;
    assert_eq!(
        after_dc97 - after_cdn,
        1,
        "sequential miss for new absent CDN DC 97 should refresh once"
    );

    for (idx, redir) in [&missing_cdn_98, &missing_cdn_99, &missing_cdn_97]
        .into_iter()
        .enumerate()
    {
        let offset = ((idx + 1) * 4096) as u64;
        let followup = backend
            .get_cdn_file_chunk(redir, 1, offset, 4096, true)
            .await
            .expect("follow-up fallback chunk");
        assert_eq!(
            followup.bytes,
            payload[offset as usize..offset as usize + 4096]
        );
    }
    assert_eq!(
        count_get_config().await,
        after_dc97,
        "interleaved fetches for already-missing CDN DCs must not ping-pong help.getConfig"
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn foreign_dc_404_invalidates_stale_auth_key_and_recovers_on_retry() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16_384, 0x7E);
    let loc = cluster
        .seed_file_on_dc(22_002, payload.clone(), 2, None)
        .await;

    let session = cluster.build_client_session();
    let home_key_before = session
        .export_snapshot()
        .dc_options
        .into_iter()
        .find(|o| o.id == 1)
        .and_then(|o| o.auth_key_hex.clone());
    // Replace DC 2's valid key with a stale unknown key that MockDcServer rejects with `-404`.
    session.set_auth_key(2, [0xDE; 256]);

    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        cluster.backend_config(BackendConfig::default()),
    )
    .await
    .expect("connect");
    backend.refresh_dc_config().await.expect("refresh config");

    // 1. First acquire_lane(2) fails importAuthorization with `-404` -> TransientDisconnect
    // and invalidates the stale DC 2 key so the next acquire cleanly re-keys via DH.
    let err = backend
        .acquire_lane(2)
        .await
        .expect_err("stale foreign DC key must fail with -404 TransientDisconnect");
    assert!(
        matches!(err, ProtocolError::TransientDisconnect(_)),
        "expected TransientDisconnect on -404, got {err:?}"
    );

    let lease = backend
        .acquire_lane(2)
        .await
        .expect("retry acquire_lane must re-key DC 2 and succeed");
    let chunk0 = backend
        .get_file_chunk(&lease, &loc, 0, 4096, true, false, None)
        .await
        .expect("download chunk 0 after initial -404 re-key");
    assert_eq!(chunk0.bytes, payload[..4096]);

    // 2. Evict DC 2's active dynamic auth key mid-session: invoking on the active lease returns
    // `-404` -> TransientDisconnect, invalidates the evicted key + auth_exported, and the next
    // acquire_lane + get_file_chunk cleanly re-keys and succeeds.
    cluster.evict_dynamic_dc_auth_keys(2).await;
    let mid_err = backend
        .get_file_chunk(&lease, &loc, 4096, 4096, true, false, None)
        .await
        .expect_err("evicted active DC 2 key must fail with -404 TransientDisconnect");
    assert!(
        matches!(mid_err, ProtocolError::TransientDisconnect(_)),
        "expected TransientDisconnect on mid-session -404, got {mid_err:?}"
    );
    drop(lease);

    let lease2 = backend
        .acquire_lane(2)
        .await
        .expect("post-eviction acquire_lane must re-key DC 2");
    let chunk1 = backend
        .get_file_chunk(&lease2, &loc, 4096, 4096, true, false, None)
        .await
        .expect("download chunk 1 after mid-session -404 re-key");
    assert_eq!(chunk1.bytes, payload[4096..8192]);
    drop(lease2);

    // Home DC primary auth key must remain untouched throughout foreign `-404` recoveries.
    let home_key_after = session
        .export_snapshot()
        .dc_options
        .into_iter()
        .find(|o| o.id == 1)
        .and_then(|o| o.auth_key_hex.clone());
    assert_eq!(home_key_after, home_key_before);

    backend.shutdown().await;
}
