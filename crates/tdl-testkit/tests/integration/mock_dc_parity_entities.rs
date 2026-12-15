use std::sync::Arc;

use grammers_crypto::AuthKey;
use ring::digest::{SHA256, digest};
use tdl_protocol::{
    AuthBackend, BackendConfig, ChatBackend, FileLocation, ForwardRequest, GrammersBackend,
    HistoryQuery, MediaPool, MessageEntityData, MessageEntityKind, MessageSender, OriginRef,
    ParticipantFilter, PeerIdKind, PeerRefData, ProtocolError, SendMediaRequest, SendTextRequest,
    UploadedFileDescriptor,
};
use tdl_testkit::crypto_server::{decode_plain_packet, encode_plain_packet};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockChatSpec, MockFileSeedOptions,
    MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockTelegramCluster, MockUserSpec,
};

#[tokio::test]
async fn history_offsets_count_entries_before_filtering_by_id() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(222_233_334_444),
    };
    for id in [11, 42, 43, 500, 800, 900] {
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id,
                    peer_id: peer.id,
                    grouped_id: None,
                    text: id.to_string(),
                    file_id: 0,
                    file_name: String::new(),
                    dc_id: 1,
                },
                MockMessageExtras {
                    reply_to_msg_id: Some(10),
                    has_media: false,
                    service: id == 900,
                    ..Default::default()
                },
            )
            .await;
    }
    let backend =
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect");
    for (offset_id, add_offset, limit, min_id, expected) in [
        (11, -3, 3, 11, vec![43, 42]),
        (42, -3, 3, 0, vec![500, 43, 42]),
        (43, 1, 2, 0, vec![11, 10]),
        (42, 0, 2, 10, vec![11]),
        (900, -10, 10, 900, vec![]),
        // Begin with only a service message, then advance without shifting again.
        (500, -3, 1, 0, vec![800]),
    ] {
        let rows = backend
            .get_history(
                &peer,
                HistoryQuery {
                    offset_id,
                    add_offset,
                    limit,
                    min_id,
                    ..Default::default()
                },
            )
            .await
            .expect("history");
        assert_eq!(rows.iter().map(|m| m.id).collect::<Vec<_>>(), expected);
    }
    let replies = backend
        .get_replies(
            &peer,
            10,
            HistoryQuery {
                offset_id: 11,
                add_offset: -3,
                limit: 3,
                min_id: 11,
                ..Default::default()
            },
        )
        .await
        .expect("relative replies");
    assert_eq!(replies.iter().map(|m| m.id).collect::<Vec<_>>(), [43, 42]);
    backend.shutdown().await;
}

#[tokio::test]
async fn dialog_pagination_continues_past_a_full_page_of_forbidden_channels() {
    let cluster = MockTelegramCluster::start().await;
    for id in 1..=100 {
        cluster.seed_forbidden_channel(id, "Unavailable").await;
    }
    cluster
        .seed_channel(MockChannelSpec {
            id: 101,
            access_hash: 1010,
            title: "Visible".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session.clone(), BackendConfig::default())
        .await
        .expect("connect");
    let dialogs = backend.list_dialogs().await.expect("list dialogs");
    assert_eq!(dialogs.len(), 1);
    assert_eq!(dialogs[0].peer.id, 101);
    assert_eq!(dialogs[0].title, "Visible");
    let cached: Vec<_> = session
        .export_snapshot()
        .peers
        .into_iter()
        .filter(|p| p.kind == PeerIdKind::Channel)
        .map(|p| p.id)
        .collect();
    assert_eq!(cached, vec![101]);
    backend.shutdown().await;
}

#[tokio::test]
async fn message_ids_in_private_dialogs_do_not_match_channel_messages() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 100,
            access_hash: 1000,
            title: "News".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 200,
            access_hash: 2000,
            username: None,
            first_name: Some("Contact".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
    for (peer_id, text) in [(100, "channel"), (200, "private")] {
        cluster
            .seed_message(MockMessageSpec {
                id: 7,
                peer_id,
                grouped_id: None,
                text: text.into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            })
            .await;
    }
    cluster
        .seed_user(MockUserSpec {
            id: 100,
            access_hash: 1001,
            username: None,
            first_name: Some("Same ID".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
    let backend =
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect");
    for (kind, id, text) in [
        (PeerIdKind::User, 200, "private"),
        (PeerIdKind::Channel, 100, "channel"),
    ] {
        let peer = PeerRefData {
            id,
            kind,
            access_hash: Some(id * 10),
        };
        let messages = backend
            .get_messages(&peer, &[7])
            .await
            .expect("get messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, text);
        let history = backend
            .get_history(&peer, HistoryQuery::default())
            .await
            .expect("history");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, text);
    }
    let private = PeerRefData {
        id: 100,
        kind: PeerIdKind::User,
        access_hash: Some(1001),
    };
    let history = backend
        .get_history(&private, HistoryQuery::default())
        .await
        .expect("user history");
    assert!(
        history.is_empty(),
        "channel posts leaked into a same-numbered user dialog"
    );
    cluster
        .seed_chat(MockChatSpec {
            id: 100,
            title: "Private group".into(),
            noforwards: true,
            photo_id: None,
        })
        .await;
    let forward = |kind| ForwardRequest {
        from: PeerRefData {
            id: 100,
            kind,
            access_hash: (kind != PeerIdKind::Chat).then_some(1000),
        },
        to: private.clone(),
        message_ids: vec![7],
        drop_author: false,
        drop_captions: false,
        silent: false,
        reply_to_topic_id: None,
    };
    backend
        .forward_messages(forward(PeerIdKind::Channel))
        .await
        .expect("the same-numbered group's setting does not apply to this channel");
    assert_eq!(
        backend
            .forward_messages(forward(PeerIdKind::Chat))
            .await
            .expect_err("restricted group"),
        ProtocolError::ForwardsRestricted
    );
    backend.shutdown().await;
}

#[tokio::test]
async fn peers_participants_q_filter_forum_topics_and_sent_entities() {
    let cluster = MockTelegramCluster::start().await;

    cluster
        .seed_user_with_flags(
            MockUserSpec {
                id: 501,
                access_hash: 5010,
                username: Some("alice_bot".to_string()),
                first_name: Some("Alice".to_string()),
                last_name: Some("Helper".to_string()),
                phone: None,
                photo_id: None,
            },
            true,
            false,
        )
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 502,
            access_hash: 5020,
            username: Some("bob_human".to_string()),
            first_name: Some("Bob".to_string()),
            last_name: Some("User".to_string()),
            phone: None,
            photo_id: None,
        })
        .await;
    cluster
        .seed_chat(MockChatSpec {
            id: 601,
            title: "Legacy Chat".to_string(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 701,
            access_hash: 7010,
            title: "Forum Chan".to_string(),
            username: Some("forum701".to_string()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel_participants(701, "recent", vec![501, 502])
        .await;
    cluster
        .seed_forum_topics(
            701,
            vec![
                MockForumTopicSpec {
                    id: 10,
                    title: "Announcements".to_string(),
                    top_message: 100,
                    date: 1_700_000_000,
                    closed: false,
                    pinned: true,
                    hidden: false,
                },
                MockForumTopicSpec {
                    id: 20,
                    title: "Rust Discussion".to_string(),
                    top_message: 200,
                    date: 1_700_000_010,
                    closed: false,
                    pinned: false,
                    hidden: false,
                },
            ],
        )
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 502,
                grouped_id: None,
                text: "dm message".to_string(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..MockMessageExtras::default()
            },
        )
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 2,
                peer_id: 601,
                grouped_id: None,
                text: "group message".to_string(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..MockMessageExtras::default()
            },
        )
        .await;

    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    // GetHistory on User and Chat renders PeerUser / PeerChat properly (limit=0 => 100)
    let dm_msgs = backend
        .get_history(
            &PeerRefData {
                id: 502,
                kind: PeerIdKind::User,
                access_hash: Some(5020),
            },
            HistoryQuery::default(),
        )
        .await
        .expect("dm history");
    assert_eq!(dm_msgs.len(), 1);
    assert_eq!(dm_msgs[0].peer.kind, PeerIdKind::User);

    let chat_msgs = backend
        .get_history(
            &PeerRefData {
                id: 601,
                kind: PeerIdKind::Chat,
                access_hash: None,
            },
            HistoryQuery::default(),
        )
        .await
        .expect("chat history");
    assert_eq!(chat_msgs.len(), 1);
    assert_eq!(chat_msgs[0].peer.kind, PeerIdKind::Chat);

    // Search participants falls back to recent and filters by q; Bots falls back via bot_user_ids
    let chan_peer = PeerRefData {
        id: 701,
        kind: PeerIdKind::Channel,
        access_hash: Some(7010),
    };
    let search_res = backend
        .list_participants(
            &chan_peer,
            ParticipantFilter::Search {
                query: "bob".to_string(),
            },
        )
        .await
        .expect("search participants");
    assert_eq!(search_res.len(), 1);
    assert_eq!(search_res[0].id, 502);

    let bots_res = backend
        .list_participants(&chan_peer, ParticipantFilter::Bots)
        .await
        .expect("bots participants");
    assert_eq!(bots_res.len(), 1);
    assert_eq!(bots_res[0].id, 501);

    // Forum topics
    let topics = backend
        .list_forum_topics(&chan_peer)
        .await
        .expect("forum topics");
    assert_eq!(topics.len(), 2);

    // SendTextMessage with entities + ForwardMessages with reply_to_topic_id
    let _ = backend
        .send_text_message(SendTextRequest {
            target: chan_peer.clone(),
            text: "hello bold italic".to_string(),
            entities: vec![MessageEntityData {
                offset: 6,
                length: 4,
                kind: MessageEntityKind::Bold,
            }],
            reply_to_topic_id: Some(20),
            silent: true,
        })
        .await
        .expect("send text");

    let _ = backend
        .forward_messages(ForwardRequest {
            from: chan_peer.clone(),
            to: chan_peer.clone(),
            message_ids: vec![100],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: Some(20),
        })
        .await
        .expect("forward");

    let records = cluster.sent_records().await;
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].media_kind, "text");
    assert_eq!(records[0].entities.len(), 1);
    assert_eq!(records[0].entities[0].kind, "bold");
    assert_eq!(records[0].entities[0].offset, 6);
    assert_eq!(records[0].entities[0].length, 4);
    assert_eq!(records[1].rpc_name, "messages.forwardMessages");
    assert_eq!(records[1].reply_to_top_id, Some(20));

    // SendMedia populates media_kind and entities
    let up_file_id = 88_001i64;
    let payload = vec![0xab; 1024];
    let up_lease = backend.acquire_lane(1).await.expect("upload lease");
    backend
        .save_file_part(&up_lease, up_file_id, 0, payload)
        .await
        .expect("save part");
    let _ = backend
        .send_media(SendMediaRequest {
            target: chan_peer,
            reply_to_topic_id: None,
            silent: false,
            items: vec![UploadedFileDescriptor {
                file_id: up_file_id,
                parts: 1,
                name: "pic.jpg".to_string(),
                md5_checksum: "d41d8cd98f00b204e9800998ecf8427e".to_string(),
                is_big: false,
                mime_type: "image/jpeg".to_string(),
                is_photo: true,
                caption: "look".to_string(),
                caption_entities: vec![MessageEntityData {
                    offset: 0,
                    length: 4,
                    kind: MessageEntityKind::Italic,
                }],
                thumb: None,
                video_meta: None,
                audio_meta: None,
                force_file: false,
            }],
        })
        .await
        .expect("send media");

    let records2 = cluster.sent_records().await;
    assert_eq!(records2.len(), 3);
    assert_eq!(records2[2].media_kind, "photo");
    assert_eq!(records2[2].entities[0].kind, "italic");

    backend.shutdown().await;
}

#[tokio::test]
async fn check_password_accepts_non_empty_srp_when_password_none_and_arbitrary_auth_key() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.require_2fa = true;
            cfg.srp_password = None;
        })
        .await;

    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        cluster.backend_config(BackendConfig::default()),
    )
    .await
    .expect("connect");

    let tok = backend
        .request_login_code("10000000001", "hash")
        .await
        .expect("send code");
    let err = backend
        .sign_in_code(&tok, "12345")
        .await
        .expect_err("expected 2FA");
    assert!(matches!(err, ProtocolError::PasswordRequired));

    let challenge = backend.password_challenge().await.expect("getPassword");
    let auth = backend
        .check_password(&challenge, b"any-secret-2fa")
        .await
        .expect("checkPassword when srp_password is None");
    assert_eq!(auth.user_id, 42_001);

    // Register arbitrary auth key and verify server accepts encrypted packets with it.
    let raw_key = [0x3du8; 256];
    let kid = cluster.register_auth_key(raw_key, Some(1), true).await;
    let ak = AuthKey::from_bytes(raw_key);
    assert_eq!(i64::from_le_bytes(ak.key_id()), kid);

    // Verify plain_packet roundtrip helpers work
    let plain = encode_plain_packet(1, b"hello");
    let (mid, body) = decode_plain_packet(&plain).expect("decode plain");
    assert_eq!(mid, 1);
    assert_eq!(body, b"hello");

    backend.shutdown().await;
}

#[tokio::test]
async fn check_password_refreshes_challenge_once_on_srp_id_invalid_or_password_changed() {
    for error_name in ["SRP_ID_INVALID", "SRP_PASSWORD_CHANGED"] {
        let cluster = MockTelegramCluster::start().await;
        cluster
            .configure_auth(|cfg| {
                cfg.require_2fa = true;
                cfg.srp_password = Some(b"valid-2fa".to_vec());
            })
            .await;

        let session = cluster.build_unauthed_client_session();
        let backend = GrammersBackend::connect(
            Arc::clone(&session),
            cluster.backend_config(BackendConfig::default()),
        )
        .await
        .expect("connect");

        let tok = backend
            .request_login_code("10000000002", "hash")
            .await
            .expect("send code");
        assert!(matches!(
            backend.sign_in_code(&tok, "12345").await,
            Err(ProtocolError::PasswordRequired)
        ));

        let challenge = backend.password_challenge().await.expect("getPassword");
        cluster
            .faults
            .update(|f| {
                f.generic_rules.push(GenericFaultRule {
                    rpc_name: "auth.checkPassword".to_string(),
                    dc_id: None,
                    file_id: None,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining: Some(1),
                    code: 400,
                    message: error_name.to_string(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                });
            })
            .await;

        let auth = backend
            .check_password(&challenge, b"valid-2fa")
            .await
            .unwrap_or_else(|e| {
                panic!("check_password should refresh challenge on {error_name}: {e}")
            });
        assert_eq!(auth.user_id, 42_001);

        let log = cluster.audit_log().await;
        let get_pwd_count = log
            .iter()
            .filter(|e| e.rpc_name == "account.getPassword")
            .count();
        let check_pwd_count = log
            .iter()
            .filter(|e| e.rpc_name == "auth.checkPassword")
            .count();
        assert_eq!(get_pwd_count, 2, "{error_name}: expected initial + refresh");
        assert_eq!(check_pwd_count, 2, "{error_name}: expected initial + retry");

        backend.shutdown().await;
    }
}

#[tokio::test]
async fn seed_file_with_options_cdn_corrupt_hash() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(131_072 + 4096, 0x77);
    let loc_bad = cluster
        .seed_file_with_options(
            40_302,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(1),
                cdn_enabled: true,
                cdn_corrupt_hash: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;

    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend.acquire_lane(1).await.expect("lease");
    let err = backend
        .get_file_chunk(&lease, &loc_bad, 0, 131_072, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let expected_hash: [u8; 32] = digest(&SHA256, &payload[..131_072])
        .as_ref()
        .try_into()
        .expect("sha256");
    assert_ne!(redirect.file_hashes[0].hash, expected_hash);

    backend.shutdown().await;
}

#[tokio::test]
async fn generic_fault_remaining_gt1_and_infinite_do_not_duplicate_then_rules() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(8 * 1024, 0x21);
    let loc = cluster.seed_file(77_002, payload.clone()).await;

    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "upload.getFile".to_string(),
                dc_id: Some(1),
                file_id: Some(77_002),
                participant_filter: None,
                action: GenericFaultAction::Pass,
                remaining: Some(2),
                code: 0,
                message: "pass_twice".to_string(),
                stall_ms: 0,
                then_rules: vec![GenericFaultRule {
                    rpc_name: "upload.getFile".to_string(),
                    dc_id: Some(1),
                    file_id: Some(77_002),
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining: Some(1),
                    code: 420,
                    message: "FLOOD_WAIT_9".to_string(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                }],
            });
        })
        .await;

    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");
    let lease = backend.acquire_lane(1).await.expect("lease");

    // 1st and 2nd hits pass without enqueuing FLOOD_WAIT_9 yet.
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("1st pass")
            .bytes,
        payload
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("2nd pass")
            .bytes,
        payload
    );

    // 3rd hit triggers FLOOD_WAIT_9 once; 4th hit succeeds (not duplicated!).
    let err = backend
        .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
        .await
        .expect_err("3rd hits FLOOD_WAIT_9 once");
    assert_eq!(
        err,
        ProtocolError::FloodWait {
            seconds: 9,
            premium: false
        }
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("4th succeeds without duplicate")
            .bytes,
        payload
    );

    // Also verify infinite rule (remaining: None) enqueues then_rules at most once on 1st hit.
    cluster.faults.clear_rules(true).await;
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "help.getConfig".to_string(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::Pass,
                remaining: None,
                code: 0,
                message: "inf_pass".to_string(),
                stall_ms: 0,
                then_rules: vec![GenericFaultRule {
                    rpc_name: "upload.getFile".to_string(),
                    dc_id: None,
                    file_id: None,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining: Some(1),
                    code: 420,
                    message: "FLOOD_WAIT_3".to_string(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                }],
            });
        })
        .await;

    let _ = backend.refresh_dc_config().await.expect("getConfig 1");
    let _ = backend.refresh_dc_config().await.expect("getConfig 2");
    let err_inf = backend
        .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
        .await
        .expect_err("one FLOOD_WAIT_3 from infinite rule");
    assert_eq!(
        err_inf,
        ProtocolError::FloodWait {
            seconds: 3,
            premium: false
        }
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("2nd getFile succeeds (not duplicated)")
            .bytes,
        payload
    );

    backend.shutdown().await;
}

fn loc_file_ref(loc: &FileLocation) -> &[u8] {
    match loc {
        FileLocation::Document { file_reference, .. }
        | FileLocation::Photo { file_reference, .. } => file_reference,
        FileLocation::PeerPhoto { .. } => &[],
    }
}

#[tokio::test]
async fn mock_media_locations_round_trip_large_file_ids() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let backend =
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect");
    let peer = PeerRefData {
        kind: PeerIdKind::Channel,
        id: 2001,
        access_hash: Some(222_233_334_444),
    };
    for (id, file_id, is_photo) in [
        (11, 1_000_000_000_000_000_000, false),
        (12, i64::MAX, true),
        (13, i64::MIN, false),
    ] {
        let seeded = cluster.seed_file(file_id, vec![1]).await;
        let FileLocation::Document { access_hash, .. } = seeded else {
            panic!("expected seeded document");
        };
        assert_eq!(access_hash, file_id.wrapping_mul(111));
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id,
                    peer_id: peer.id,
                    grouped_id: None,
                    text: String::new(),
                    file_id,
                    file_name: "large.bin".into(),
                    dc_id: 1,
                },
                MockMessageExtras {
                    is_photo,
                    ..Default::default()
                },
            )
            .await;
        let messages = backend
            .get_messages(&peer, &[id])
            .await
            .expect("get messages");
        let media = messages[0].media.as_ref().expect("media");
        let (received, hash) = match &media.location {
            FileLocation::Photo {
                id, access_hash, ..
            } if is_photo => (*id, *access_hash),
            FileLocation::Document {
                id, access_hash, ..
            } if !is_photo => (*id, *access_hash),
            _ => panic!("incorrect media type"),
        };
        assert_eq!((received, hash), (file_id, access_hash));
    }
    backend.shutdown().await;
}

#[tokio::test]
async fn mock_file_ref_expired_persists_until_get_file_rejects_and_legacy_chat_noforwards() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024, 0x61);
    let ref_v1 = b"ref_v1".to_vec();
    let ref_v2 = b"ref_v2".to_vec();

    cluster
        .seed_channel(MockChannelSpec {
            id: 910,
            access_hash: 9100,
            title: "Ref Chan".to_string(),
            username: Some("refchan910".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let loc_v1 = cluster
        .seed_file_with_options(
            91_001,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(1),
                file_ref: Some(ref_v1.clone()),
                refreshed_ref: Some(ref_v2.clone()),
                ref_expired: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 910,
            grouped_id: None,
            text: "expired ref file".to_string(),
            file_id: 91_001,
            file_name: "exp.bin".to_string(),
            dc_id: 1,
        })
        .await;

    // Seed legacy group chat with noforwards: true
    cluster
        .seed_chat(MockChatSpec {
            id: 920,
            title: "Restricted Legacy Chat".to_string(),
            noforwards: true,
            photo_id: None,
        })
        .await;

    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session, BackendConfig::default())
        .await
        .expect("connect");

    let chan_peer = PeerRefData {
        id: 910,
        kind: PeerIdKind::Channel,
        access_hash: Some(9100),
    };

    // Initial get_history must still expose ref_v1 (NOT prematurely cleared before getFile rejects).
    let hist = backend
        .get_history(&chan_peer, HistoryQuery::default())
        .await
        .expect("initial history");
    assert_eq!(hist.len(), 1);
    let media = hist[0].media.as_ref().expect("media");
    assert_eq!(loc_file_ref(&media.location), ref_v1.as_slice());

    let lease = backend.acquire_lane(1).await.expect("lease");
    let err = backend
        .get_file_chunk(&lease, &loc_v1, 0, 16_384, false, false, None)
        .await
        .expect_err("first getFile must reject with FILE_REFERENCE_EXPIRED");
    assert_eq!(err, ProtocolError::FileReferenceExpired);

    // After getFile rejected, refreshing returns ref_v2 and download succeeds.
    let refreshed = backend
        .refresh_file_reference(&OriginRef::Message {
            peer: chan_peer.clone(),
            message_id: 1,
        })
        .await
        .expect("refresh after getFile");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(loc_file_ref(&refreshed[0].location), ref_v2.as_slice());
    let chunk = backend
        .get_file_chunk(
            &lease,
            &refreshed[0].location,
            0,
            16_384,
            false,
            false,
            None,
        )
        .await
        .expect("download with ref_v2");
    assert_eq!(chunk.bytes, payload);

    // Legacy chat noforwards blocks forwardMessages.
    let fwd_err = backend
        .forward_messages(ForwardRequest {
            from: PeerRefData {
                id: 920,
                kind: PeerIdKind::Chat,
                access_hash: None,
            },
            to: chan_peer,
            message_ids: vec![1],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: None,
        })
        .await
        .expect_err("legacy chat noforwards must block forward");
    assert_eq!(fwd_err, ProtocolError::ForwardsRestricted);

    backend.shutdown().await;
}
