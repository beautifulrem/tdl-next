use std::io::Write as _;
use std::sync::Arc;

use flate2::Compression;
use flate2::write::GzEncoder;
use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use ring::digest::{Context, SHA256, digest};
use tdl_protocol::{
    BackendConfig, GrammersBackend, MediaPool, MtprotoBackend, ProtocolError, TakeoutConfig,
};
use tdl_testkit::crypto_server::{
    FullServerTransport, PlainDhState, TestRsaKeypair, server_decrypt_v2,
};
use tdl_testkit::{GenericFaultAction, GenericFaultRule, MockForumTopicSpec, MockTelegramCluster};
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
    let mut hasher = Context::new(&SHA256);
    hasher.update(&raw[88..88 + 32]);
    hasher.update(&plaintext);
    let msg_key_large = hasher.finish();
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&msg_key_large.as_ref()[8..24]);

    let mut sha256_a_in = Vec::with_capacity(52);
    sha256_a_in.extend_from_slice(&msg_key);
    sha256_a_in.extend_from_slice(&raw[0..36]);
    let sha256_a_d = digest(&SHA256, &sha256_a_in);
    let sha256_a = sha256_a_d.as_ref();

    let mut sha256_b_in = Vec::with_capacity(52);
    sha256_b_in.extend_from_slice(&raw[40..76]);
    sha256_b_in.extend_from_slice(&msg_key);
    let sha256_b_d = digest(&SHA256, &sha256_b_in);
    let sha256_b = sha256_b_d.as_ref();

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
        let mut h = Context::new(&SHA256);
        h.update(&temp_key);
        h.update(&padded);
        let d = h.finish();
        let mut rev = rev_prefix.clone();
        rev.extend_from_slice(d.as_ref());
        assert_eq!(rev.len(), 224);
        grammers_crypto::aes::ige_encrypt(&mut rev, &temp_key, &[0u8; 32]);
        let aes_hash_d = digest(&SHA256, &rev);
        let aes_hash = aes_hash_d.as_ref();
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
}

/// An unauthed session learns the other DCs from `help.getConfig` (non-static options
/// included), opens media-only lanes on them, and follows both a `FILE_MIGRATE` to DC 4 and a
/// CDN redirect.
#[tokio::test]
async fn unauthed_session_discovers_dcs_and_follows_migrate_and_cdn_redirects() {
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
    let cdn_payload = MockTelegramCluster::deterministic_bytes(256 * 1024, 0x42);
    let cdn_loc = cluster.seed_file(9101, cdn_payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.non_static_dc_options = true;
            f.cdn_redirect_files.insert(9101);
        })
        .await;

    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        cluster.backend_config(BackendConfig::default()),
    )
    .await
    .expect("connect");

    let table = backend.refresh_dc_config().await.expect("refresh dc");
    assert!(table.primary_addr(2, false).is_some());
    assert!(table.preferred_media_addr(1, false).is_some());
    assert!(table.cdn_addr(203, false).is_some());
    assert!(table.primary_addr(4, false).is_some());
    assert!(table.preferred_media_addr(4, false).is_some());

    let dc1_lease = backend.acquire_lane(1).await.expect("dc1 lease");
    assert!(dc1_lease.is_media_only);

    // The DC 1 media lane redirects a CDN file; the CDN chunk verifies with test_cdn_pubkey_pem.
    let err = backend
        .get_file_chunk(&dc1_lease, &cdn_loc, 0, 262_144, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let cdn_chunk = backend
        .get_cdn_file_chunk(&redirect, 1, 0, 262_144, false)
        .await
        .expect("CDN download with test_cdn_pubkey_pem");
    assert_eq!(
        digest(&SHA256, &cdn_chunk.bytes).as_ref(),
        digest(&SHA256, &cdn_payload).as_ref()
    );

    // Asking DC 1 media lane for a file seeded on DC 4 returns FILE_MIGRATE_4 and records triggered_history.
    let err = backend
        .get_file_chunk(&dc1_lease, &loc, 0, 65_536, false, false, None)
        .await
        .expect_err("expected FILE_MIGRATE_4");
    assert_eq!(err, ProtocolError::FileMigrate { dc_id: 4 });

    let dc4_lease = backend.acquire_lane(4).await.expect("dc4 lease");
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

    // DC 2 media lane pre-auth + export/import auth also works with non-static options.
    let dc2_lease = backend.acquire_lane(2).await.expect("dc2 lease");
    assert!(dc2_lease.is_media_only);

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
    let lease = backend.acquire_lane(1).await.expect("lease");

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
        cluster.backend_config(BackendConfig::default()),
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

#[tokio::test]
async fn cluster_reset_unwinds_delayed_upload_rpcs_and_clears_in_flight_metrics() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| {
            f.upload_delay = Some(std::time::Duration::from_secs(30));
        })
        .await;

    let session = cluster.build_client_session();
    let backend = Arc::new(
        GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );
    let lease = backend.acquire_lane(1).await.expect("acquire dc1 lane");
    let target_dc = if lease.is_media_only {
        &cluster.dc1_media
    } else {
        &cluster.dc1_primary
    };

    let backend_bg = Arc::clone(&backend);
    let upload_task = tokio::spawn(async move {
        let _ = backend_bg
            .save_file_part(&lease, 99_999, 0, vec![0xAB; 1024])
            .await;
    });

    // Wait until the delayed saveFilePart RPC is actually in flight on DC 1.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let snap = target_dc.metrics().await;
        if snap.max_concurrent_uploads >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for delayed saveFilePart to enter in-flight state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Resetting the cluster must abort and await the inner RPC task so InFlightUploadGuard drops
    // before metrics are re-zeroed and no uploaded bytes leak past reset.
    cluster.reset(false, false).await;

    let post_reset = target_dc.metrics().await;
    assert_eq!(
        post_reset.max_concurrent_uploads, 0,
        "in_flight_uploads leaked across reset"
    );
    assert!(
        cluster.get_uploaded_file(99_999).await.is_none(),
        "aborted pre-reset upload must not land after reset"
    );

    upload_task.abort();
    let _ = upload_task.await;
    backend.shutdown().await;
}
