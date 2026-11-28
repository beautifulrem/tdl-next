use std::io::Write as _;
use std::sync::Arc;

use flate2::Compression;
use flate2::write::GzEncoder;
use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use sha2::{Digest as _, Sha256};
use tdl_protocol::{
    BackendConfig, FileLocation, ForwardRequest, GrammersBackend, HistoryQuery, MediaLanePurpose,
    MediaPool, MessageEntityData, MessageEntityKind, MtprotoBackend, OriginRef, ParticipantFilter,
    PeerIdKind, PeerRefData, ProtocolError, SendMediaRequest, SendTextRequest, TakeoutConfig,
    TdlSession, UploadedFileDescriptor,
};
use tdl_testkit::crypto_server::{
    FullServerTransport, PlainDhState, TEST_DH_PRIME, TestRsaKeypair, decode_plain_packet,
    encode_plain_packet, server_decrypt_v2,
};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockChatSpec, MockFileSeedOptions,
    MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockTelegramCluster, MockUserSpec,
};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;

fn client_encrypt_v2(
    auth_key: &AuthKey,
    salt: i64,
    session_id: i64,
    client_msg_id: i64,
    seq_no: i32,
    body: &[u8],
) -> Vec<u8> {
    let mut plaintext = Vec::with_capacity(32 + body.len() + 32);
    plaintext.extend_from_slice(&salt.to_le_bytes());
    plaintext.extend_from_slice(&session_id.to_le_bytes());
    plaintext.extend_from_slice(&client_msg_id.to_le_bytes());
    plaintext.extend_from_slice(&seq_no.to_le_bytes());
    plaintext.extend_from_slice(&(body.len() as i32).to_le_bytes());
    plaintext.extend_from_slice(body);
    let (pad_bytes, pad_len) = grammers_crypto::get_padding_data_v2(plaintext.len());
    plaintext.extend_from_slice(&pad_bytes[..pad_len]);

    let raw = auth_key.to_bytes();
    let mut hasher = Sha256::new();
    hasher.update(&raw[88..88 + 32]);
    hasher.update(&plaintext);
    let msg_key_large: [u8; 32] = hasher.finalize().into();
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&msg_key_large[8..24]);

    let mut sha256_a_in = Vec::with_capacity(52);
    sha256_a_in.extend_from_slice(&msg_key);
    sha256_a_in.extend_from_slice(&raw[0..36]);
    let sha256_a: [u8; 32] = Sha256::digest(&sha256_a_in).into();

    let mut sha256_b_in = Vec::with_capacity(52);
    sha256_b_in.extend_from_slice(&raw[40..76]);
    sha256_b_in.extend_from_slice(&msg_key);
    let sha256_b: [u8; 32] = Sha256::digest(&sha256_b_in).into();

    let mut aes_key = [0u8; 32];
    aes_key[0..8].copy_from_slice(&sha256_a[0..8]);
    aes_key[8..24].copy_from_slice(&sha256_b[8..24]);
    aes_key[24..32].copy_from_slice(&sha256_a[24..32]);

    let mut aes_iv = [0u8; 32];
    aes_iv[0..8].copy_from_slice(&sha256_b[0..8]);
    aes_iv[8..24].copy_from_slice(&sha256_a[8..24]);
    aes_iv[24..32].copy_from_slice(&sha256_b[24..32]);

    grammers_crypto::aes::ige_encrypt(&mut plaintext, &aes_key, &aes_iv);

    let mut out = Vec::with_capacity(24 + plaintext.len());
    out.extend_from_slice(&auth_key.key_id());
    out.extend_from_slice(&msg_key);
    out.extend_from_slice(&plaintext);
    out
}

fn rsa_pad_for_test(data: &[u8], rsa: &TestRsaKeypair) -> Vec<u8> {
    assert!(data.len() <= 144);
    let mut padded = vec![0x42u8; 192];
    padded[..data.len()].copy_from_slice(data);
    let rev_prefix: Vec<u8> = padded.iter().copied().rev().collect();
    let mut temp_key = [0x17u8; 32];
    loop {
        let mut h = Sha256::new();
        h.update(temp_key);
        h.update(&padded);
        let digest: [u8; 32] = h.finalize().into();
        let mut rev = rev_prefix.clone();
        rev.extend_from_slice(&digest);
        assert_eq!(rev.len(), 224);
        grammers_crypto::aes::ige_encrypt(&mut rev, &temp_key, &[0u8; 32]);
        let aes_hash: [u8; 32] = Sha256::digest(&rev).into();
        let mut block = Vec::with_capacity(256);
        for i in 0..32 {
            block.push(temp_key[i] ^ aes_hash[i]);
        }
        block.extend_from_slice(&rev);
        let m = num_bigint::BigUint::from_bytes_be(&block);
        if m < rsa.n {
            let c = m.modpow(&rsa.e, &rsa.n);
            let c_bytes = c.to_bytes_be();
            let mut out = vec![0u8; 256];
            out[256 - c_bytes.len()..].copy_from_slice(&c_bytes);
            return out;
        }
        temp_key[0] = temp_key[0].wrapping_add(1);
    }
}

#[test]
fn plain_dh_accepts_pq_inner_data_dc_and_temp_dc_variants() {
    let rsa = TestRsaKeypair::deterministic_dc_test_keypair();
    let nonce = [0x11u8; 16];
    let new_nonce = [0x22u8; 32];

    for variant in [0u8, 1u8] {
        let mut dh = PlainDhState::default();
        let req_pq = tl::functions::ReqPqMulti { nonce }.to_bytes();
        let (res_pq_bytes, key) = dh.handle_plain_rpc(&req_pq, &rsa).expect("req_pq_multi");
        assert!(key.is_none());
        let mut cur = Cursor::from_slice(&res_pq_bytes);
        let tl::enums::ResPq::Pq(res_pq) = tl::enums::ResPq::deserialize(&mut cur).expect("res_pq");

        let pq_inner = if variant == 0 {
            tl::enums::PQInnerData::Dc(tl::types::PQInnerDataDc {
                pq: res_pq.pq.clone(),
                p: vec![0, 17],
                q: vec![0, 19],
                nonce,
                server_nonce: res_pq.server_nonce,
                new_nonce,
                dc: -4,
            })
            .to_bytes()
        } else {
            tl::enums::PQInnerData::TempDc(tl::types::PQInnerDataTempDc {
                pq: res_pq.pq.clone(),
                p: vec![0, 17],
                q: vec![0, 19],
                nonce,
                server_nonce: res_pq.server_nonce,
                new_nonce,
                dc: 4,
                expires_in: 3600,
            })
            .to_bytes()
        };

        let req_dh = tl::functions::ReqDhParams {
            nonce,
            server_nonce: res_pq.server_nonce,
            p: vec![0, 17],
            q: vec![0, 19],
            public_key_fingerprint: rsa.fingerprint,
            encrypted_data: rsa_pad_for_test(&pq_inner, &rsa),
        }
        .to_bytes();
        let (srv_dh_bytes, key2) = dh.handle_plain_rpc(&req_dh, &rsa).expect("req_dh");
        assert!(key2.is_none());
        let mut s_cur = Cursor::from_slice(&srv_dh_bytes);
        let srv_dh = tl::enums::ServerDhParams::deserialize(&mut s_cur).expect("srv_dh");
        assert!(matches!(srv_dh, tl::enums::ServerDhParams::Ok(_)));
    }

    // Mismatched nonce must fail.
    let mut dh_bad = PlainDhState::default();
    let req_pq = tl::functions::ReqPqMulti { nonce }.to_bytes();
    let (res_pq_bytes, _) = dh_bad.handle_plain_rpc(&req_pq, &rsa).expect("req_pq");
    let mut cur = Cursor::from_slice(&res_pq_bytes);
    let tl::enums::ResPq::Pq(res_pq) = tl::enums::ResPq::deserialize(&mut cur).expect("res_pq");
    let bad_inner = tl::enums::PQInnerData::Dc(tl::types::PQInnerDataDc {
        pq: res_pq.pq,
        p: vec![0, 17],
        q: vec![0, 19],
        nonce: [0x99u8; 16],
        server_nonce: res_pq.server_nonce,
        new_nonce,
        dc: 4,
    })
    .to_bytes();
    let req_dh_bad = tl::functions::ReqDhParams {
        nonce,
        server_nonce: res_pq.server_nonce,
        p: vec![0, 17],
        q: vec![0, 19],
        public_key_fingerprint: rsa.fingerprint,
        encrypted_data: rsa_pad_for_test(&bad_inner, &rsa),
    }
    .to_bytes();
    assert!(dh_bad.handle_plain_rpc(&req_dh_bad, &rsa).is_err());
    let _ = TEST_DH_PRIME;
}

#[tokio::test]
async fn dc4_discovery_migration_and_media_download() {
    let cluster = MockTelegramCluster::start().await;
    let ports = cluster.dc_ports();
    assert_eq!(ports.len(), 7);
    assert!(ports.contains_key("4"));
    assert!(ports.contains_key("4_media"));

    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x5a);
    let loc = cluster
        .seed_file_on_dc(44_001, payload.clone(), 4, None)
        .await;
    assert_eq!(loc.dc_id(), 4);

    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        BackendConfig {
            endpoint_override: Some((1, cluster.dc1_primary.addr)),
            test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
            test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect");

    let table = backend.refresh_dc_config().await.expect("refresh dc");
    assert!(table.primary_addr(4, false).is_some());
    assert!(table.preferred_media_addr(4, false).is_some());

    // Asking DC 1 media lane for a file seeded on DC 4 returns FILE_MIGRATE_4 and records triggered_history.
    let dc1_lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("dc1 lease");
    let err = backend
        .get_file_chunk(&dc1_lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect_err("expected FILE_MIGRATE_4");
    assert_eq!(err, ProtocolError::FileMigrate { dc_id: 4 });

    let dc4_lease = backend
        .acquire_lane(4, MediaLanePurpose::Download)
        .await
        .expect("dc4 lease");
    assert!(dc4_lease.is_media_only);
    let chunk = backend
        .get_file_chunk(&dc4_lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect("download from dc4 media");
    assert_eq!(chunk.bytes, payload);

    let hist = cluster.faults.snapshot().await.triggered_history;
    assert!(
        hist.iter()
            .any(|h| h == "upload.getFile@1:rpc_error:FILE_MIGRATE_4")
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn generic_fault_fifo_pass_then_rules_and_clear_preserves_history() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024, 0x33);
    let loc = cluster.seed_file(77_001, payload.clone()).await;

    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "upload.getFile".to_string(),
                dc_id: Some(1),
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::Pass,
                remaining: Some(1),
                code: 0,
                message: "first_pass".to_string(),
                stall_ms: 0,
                then_rules: vec![GenericFaultRule {
                    rpc_name: "upload.getFile".to_string(),
                    dc_id: Some(1),
                    file_id: None,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining: Some(1),
                    code: 420,
                    message: "FLOOD_WAIT_2".to_string(),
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
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lease");

    // 1st call hits Pass -> succeeds AND enqueues FLOOD_WAIT_2
    let first = backend
        .get_file_chunk(&lease, &loc, 0, 16_384, false, false, None)
        .await
        .expect("first pass succeeds");
    assert_eq!(first.bytes, payload);

    // 2nd call hits queued FLOOD_WAIT_2
    let second_err = backend
        .get_file_chunk(&lease, &loc, 0, 16_384, false, false, None)
        .await
        .expect_err("second call fails with FLOOD_WAIT_2");
    assert_eq!(
        second_err,
        ProtocolError::FloodWait {
            seconds: 2,
            premium: false
        }
    );

    // Clear active rules without clearing history -> history preserved, 3rd call succeeds
    cluster.faults.clear_rules(false).await;
    let third = backend
        .get_file_chunk(&lease, &loc, 0, 16_384, false, false, None)
        .await
        .expect("third call succeeds after clear");
    assert_eq!(third.bytes, payload);

    let history = cluster.faults.snapshot().await.triggered_history;
    assert_eq!(
        history,
        vec![
            "upload.getFile@1:pass:first_pass".to_string(),
            "upload.getFile@1:rpc_error:FLOOD_WAIT_2".to_string(),
        ]
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn audit_log_wrappers_takeout_lifecycle_and_import_auth() {
    let cluster = MockTelegramCluster::start().await;
    cluster.clear_authorized_keys().await;
    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        BackendConfig {
            endpoint_override: Some((1, cluster.dc1_primary.addr)),
            test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
            test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect");

    let _ = backend.refresh_dc_config().await.expect("refresh dc");

    // Takeout lifecycle
    let tid = backend
        .init_takeout(&TakeoutConfig::default())
        .await
        .expect("init takeout");
    assert!(cluster.active_takeouts().await.contains(&tid.0));
    backend.finish_takeout(tid, true).await.expect("finish");
    assert!(cluster.active_takeouts().await.is_empty());

    // Raw encrypted InvokeWithLayer + InvokeWithoutUpdates + InvokeAfterMsg + InvokeWithTakeout(inactive) + GzipPacked
    let custom_key = AuthKey::from_bytes([0x7au8; 256]);
    let key_id = cluster
        .register_auth_key(custom_key.to_bytes(), None, true)
        .await;
    let stream = TcpStream::connect(cluster.dc1_primary.addr)
        .await
        .expect("raw tcp");
    let (mut reader, mut writer) = stream.into_split();
    let mut tx = FullServerTransport::default();

    let inner_get_config = tl::functions::help::GetConfig {}.to_bytes();
    let mut gz_buf = Vec::new();
    {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&inner_get_config).expect("gz write");
        let packed = enc.finish().expect("gz finish");
        gz_buf.extend_from_slice(&0x3072_cfa1u32.to_le_bytes());
        packed.serialize(&mut |b| gz_buf.extend_from_slice(b));
    }
    let mut wrapped = Vec::new();
    wrapped.extend_from_slice(
        &tl::functions::InvokeWithLayer::<Vec<u8>>::CONSTRUCTOR_ID.to_le_bytes(),
    );
    234i32.serialize(&mut |b| wrapped.extend_from_slice(b));
    wrapped.extend_from_slice(
        &tl::functions::InvokeWithoutUpdates::<Vec<u8>>::CONSTRUCTOR_ID.to_le_bytes(),
    );
    wrapped
        .extend_from_slice(&tl::functions::InvokeAfterMsg::<Vec<u8>>::CONSTRUCTOR_ID.to_le_bytes());
    999i64.serialize(&mut |b| wrapped.extend_from_slice(b));
    wrapped.extend_from_slice(
        &tl::functions::InvokeWithTakeout::<Vec<u8>>::CONSTRUCTOR_ID.to_le_bytes(),
    );
    999_999i64.serialize(&mut |b| wrapped.extend_from_slice(b));
    wrapped.extend_from_slice(&gz_buf);

    let pkt = client_encrypt_v2(&custom_key, 1, 888_001, 4_000_000_000, 0, &wrapped);
    tx.write_frame(&mut writer, &pkt).await.expect("write raw");
    let resp_frame = tx
        .read_frame(&mut reader)
        .await
        .expect("read frame")
        .expect("some frame");
    let text_err = String::from_utf8_lossy(&resp_frame);
    assert!(
        !resp_frame.is_empty(),
        "expected response frame ({text_err})"
    );

    // Also test GetForumTopicsById with custom_key
    cluster
        .seed_forum_topics(
            901,
            vec![MockForumTopicSpec {
                id: 7,
                title: "Topic Seven".to_string(),
                top_message: 70,
                date: 1_700_000_000,
                closed: false,
                pinned: false,
                hidden: false,
            }],
        )
        .await;
    let by_id_req = tl::functions::messages::GetForumTopicsById {
        peer: tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: 901,
            access_hash: 0,
        }),
        topics: vec![7],
    }
    .to_bytes();
    let pkt2 = client_encrypt_v2(&custom_key, 1, 888_001, 4_000_000_004, 2, &by_id_req);
    tx.write_frame(&mut writer, &pkt2)
        .await
        .expect("write by_id");
    let resp2 = tx
        .read_frame(&mut reader)
        .await
        .expect("read frame 2")
        .expect("some frame 2");
    assert!(!resp2.is_empty());

    // Export + ImportAuthorization on DC 2 marks DC 2 key authorized in state snapshot.
    let exp = backend.export_auth(2).await.expect("export auth");
    backend.import_auth(2, exp).await.expect("import auth");
    let snap = cluster.state_snapshot().await;
    assert!(
        !snap.authorized_key_ids.is_empty(),
        "importAuthorization must insert auth_key_id into authorized_key_ids"
    );

    let audit = cluster.audit_log().await;
    assert!(!audit.is_empty());
    assert!(audit.windows(2).all(|w| w[0].seq < w[1].seq));
    assert!(audit.iter().any(|e| {
        e.auth_key_id == key_id
            && e.rpc_name == "help.getConfig"
            && e.layer == 234
            && e.without_updates
            && e.takeout_id == Some(999_999)
    }));
    assert!(
        audit
            .iter()
            .any(|e| e.rpc_name == "messages.getForumTopicsByID")
    );
    assert!(
        audit
            .iter()
            .any(|e| e.rpc_name == "account.initTakeoutSession")
    );
    assert!(
        audit
            .iter()
            .any(|e| e.rpc_name == "auth.importAuthorization" && e.dc_id == 2)
    );

    cluster.clear_audit_log().await;
    assert!(cluster.audit_log().await.is_empty());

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
                file_ref: Vec::new(),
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
                file_ref: Vec::new(),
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
            reply_to_msg_id: None,
            reply_to_topic_id: Some(20),
            silent: true,
            no_webpage: true,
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
    let up_lease = backend
        .acquire_lane(1, MediaLanePurpose::Upload)
        .await
        .expect("upload lease");
    backend
        .save_file_part(&up_lease, up_file_id, 0, payload)
        .await
        .expect("save part");
    let _ = backend
        .send_media(SendMediaRequest {
            target: chan_peer,
            reply_to_msg_id: None,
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
                nosound_video: false,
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
        BackendConfig {
            endpoint_override: Some((1, cluster.dc1_primary.addr)),
            test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
            test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
            ..BackendConfig::default()
        },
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
    assert!(matches!(err, ProtocolError::PasswordRequired { hint: _ }));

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

    // Unused helper imports check: verify plain_packet roundtrip helpers work
    let plain = encode_plain_packet(1, b"hello");
    let (mid, body) = decode_plain_packet(&plain).expect("decode plain");
    assert_eq!(mid, 1);
    assert_eq!(body, b"hello");

    let _ = server_decrypt_v2;
    let _ = TdlSession::new(1);

    backend.shutdown().await;
}

#[tokio::test]
async fn seed_file_with_options_cdn_corrupt_hash_and_messages_get_forum_topics_by_id() {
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
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lease");
    let err = backend
        .get_file_chunk(&lease, &loc_bad, 0, 131_072, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let expected_hash: [u8; 32] = Sha256::digest(&payload[..131_072]).into();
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
    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lease");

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
            file_ref: ref_v1.clone(),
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

    let lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("lease");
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

#[tokio::test]
async fn crypto_server_rejects_malformed_dh_msg_container_and_oversized_frame_without_panic() {
    // 1. SetClientDhParams with non-16-byte / empty encrypted_data returns Err cleanly
    let rsa = TestRsaKeypair::deterministic_dc_test_keypair();
    let nonce = [0x11u8; 16];
    let new_nonce = [0x22u8; 32];
    for bad_len in [0usize, 7usize, 17usize] {
        let mut dh = PlainDhState::default();
        let req_pq = tl::functions::ReqPqMulti { nonce }.to_bytes();
        let (res_pq_bytes, _) = dh.handle_plain_rpc(&req_pq, &rsa).expect("req_pq");
        let mut cur = Cursor::from_slice(&res_pq_bytes);
        let tl::enums::ResPq::Pq(res_pq) = tl::enums::ResPq::deserialize(&mut cur).expect("res_pq");
        let pq_inner = tl::enums::PQInnerData::Dc(tl::types::PQInnerDataDc {
            pq: res_pq.pq.clone(),
            p: vec![0, 17],
            q: vec![0, 19],
            nonce,
            server_nonce: res_pq.server_nonce,
            new_nonce,
            dc: 1,
        })
        .to_bytes();
        let req_dh = tl::functions::ReqDhParams {
            nonce,
            server_nonce: res_pq.server_nonce,
            p: vec![0, 17],
            q: vec![0, 19],
            public_key_fingerprint: rsa.fingerprint,
            encrypted_data: rsa_pad_for_test(&pq_inner, &rsa),
        }
        .to_bytes();
        let _ = dh.handle_plain_rpc(&req_dh, &rsa).expect("req_dh");

        let bad_set_dh = tl::functions::SetClientDhParams {
            nonce,
            server_nonce: res_pq.server_nonce,
            encrypted_data: vec![0xabu8; bad_len],
        }
        .to_bytes();
        assert!(
            dh.handle_plain_rpc(&bad_set_dh, &rsa).is_err(),
            "bad encrypted_data len {bad_len} must return Err"
        );
    }

    // 2. MsgContainer with negative count, excessive count, negative inner_len, out-of-bounds inner_len
    let key = AuthKey::from_bytes([0x44u8; 256]);
    let mut bad_containers: Vec<Vec<u8>> = Vec::new();
    for bad_count in [-1i32, 5000i32] {
        let mut body = Vec::new();
        body.extend_from_slice(&0x73f1_f8dcu32.to_le_bytes());
        body.extend_from_slice(&bad_count.to_le_bytes());
        bad_containers.push(body);
    }
    {
        // count=1, negative inner_len=-5
        let mut body = Vec::new();
        body.extend_from_slice(&0x73f1_f8dcu32.to_le_bytes());
        body.extend_from_slice(&1i32.to_le_bytes());
        body.extend_from_slice(&1i64.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&(-5i32).to_le_bytes());
        bad_containers.push(body);
    }
    {
        // count=1, inner_len=9999 exceeding remaining slice
        let mut body = Vec::new();
        body.extend_from_slice(&0x73f1_f8dcu32.to_le_bytes());
        body.extend_from_slice(&1i32.to_le_bytes());
        body.extend_from_slice(&1i64.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&9999i32.to_le_bytes());
        body.extend_from_slice(&[1, 2, 3, 4]);
        bad_containers.push(body);
    }
    for container_body in bad_containers {
        let pkt = client_encrypt_v2(&key, 1, 2, 3, 0, &container_body);
        assert!(
            server_decrypt_v2(&pkt, &key).is_err(),
            "malformed msg_container must return Err without panicking"
        );
    }

    // 3. FullServerTransport::read_frame rejects oversized frame length without OOM
    let (mut client_stream, mut server_stream) = tokio::io::duplex(64);
    let oversized_len: i32 = 64 * 1024 * 1024;
    client_stream
        .write_all(&oversized_len.to_le_bytes())
        .await
        .expect("write len");
    let mut rx = FullServerTransport::default();
    assert!(rx.read_frame(&mut server_stream).await.is_err());

    let (mut client_stream2, mut server_stream2) = tokio::io::duplex(64);
    client_stream2
        .write_all(&8i32.to_le_bytes())
        .await
        .expect("write short len");
    assert!(rx.read_frame(&mut server_stream2).await.is_err());
}
