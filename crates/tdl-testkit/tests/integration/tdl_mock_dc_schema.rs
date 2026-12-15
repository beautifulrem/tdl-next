use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use tdl_protocol::{
    BackendConfig, ChatBackend, FileLocation, GrammersBackend, HistoryQuery, MediaPool, OriginRef,
    ParticipantFilter, PeerIdKind, PeerRefData, ProtocolError, TdlSession,
};

use crate::common::{http_request, spawn_mock_dc_control};

fn loc_file_ref(loc: &FileLocation) -> &[u8] {
    match loc {
        FileLocation::Document { file_reference, .. }
        | FileLocation::Photo { file_reference, .. } => file_reference,
        FileLocation::PeerPhoto { .. } => &[],
    }
}

async fn connect_backend(ready: &serde_json::Value, control_url: &str) -> GrammersBackend {
    let dc1_addr: std::net::SocketAddr = ready["dc1_endpoint"]
        .as_str()
        .expect("dc1_endpoint")
        .parse()
        .expect("dc1 addr");
    let dc_pubkey_pem = ready["dc_pubkey_pem"]
        .as_str()
        .expect("dc_pubkey")
        .to_string();
    let cdn_pubkey_pem = ready["cdn_pubkey_pem"]
        .as_str()
        .expect("cdn_pubkey")
        .to_string();
    // Register auth key across DCs so GrammersBackend can talk to DC 1, 2, 4
    let auth_key = [0x99u8; 256];
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/auth_key",
        Some(&json!({
            "auth_key_b64": STANDARD.encode(auth_key),
            "authorized": true
        })),
    )
    .await;
    assert_eq!(st, 200);
    let session = TdlSession::new(1);
    session.clear_unauthed_default_endpoints();
    session.set_dc_endpoint(1, dc1_addr, Some(auth_key), false, false);
    let backend = GrammersBackend::connect(
        Arc::new(session),
        BackendConfig {
            endpoint_override: Some((1, dc1_addr)),
            test_dc_pubkey_pem: Some(dc_pubkey_pem),
            test_cdn_pubkey_pem: Some(cdn_pubkey_pem),
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect");
    let _ = backend.refresh_dc_config().await.expect("refresh dc");
    backend
}

#[tokio::test]
async fn mock_dc_control_auth_config_accepts_nested_self_user() {
    let (mut child, ready) = spawn_mock_dc_control();
    let control_url = ready["control_url"].as_str().expect("control_url");
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/auth_config",
        Some(&json!({
            "self_user": {
                "id": 7777,
                "access_hash": 777_888,
                "username": "custom_self",
                "first_name": "Custom",
                "last_name": "Self",
                "phone": "19998887777"
            }
        })),
    )
    .await;
    assert_eq!(st, 200);
    let (st, state_su) = http_request(control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert_eq!(state_su["self_user"]["id"], json!(7777));
    assert_eq!(state_su["self_user"]["username"], json!("custom_self"));
    assert_eq!(state_su["self_user"]["phone"], json!("19998887777"));
    child.shutdown_graceful().await;
}

#[tokio::test]
async fn mock_dc_control_typed_history_file_refresh_and_participant_filters() {
    let (mut child, ready) = spawn_mock_dc_control();
    let control_url = ready["control_url"].as_str().expect("control_url");
    // /v1/seed/participants accepts mock_dc_client.py shape (user objects + multi-bucket)
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/channel",
        Some(&json!({
            "id": 3001,
            "access_hash": 300_111,
            "title": "Py Compat Chan",
            "username": "pycompat",
            "megagroup": true,
            "broadcast": false
        })),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/participants",
        Some(&json!({
            "channel_id": 3001,
            "participants": [
                {
                    "id": 3101,
                    "access_hash": 31010,
                    "first_name": "Alice",
                    "last_name": "Py",
                    "username": "alice_py",
                    "phone": "10001",
                    "is_self": false,
                    "is_bot": false
                },
                {
                    "id": 3102,
                    "access_hash": 31020,
                    "first_name": "Bot",
                    "last_name": "Py",
                    "username": "bot_py",
                    "phone": "10002",
                    "is_self": false,
                    "is_bot": true
                }
            ],
            "admins": [{"id": 3101}],
            "kicked": [],
            "banned": [],
            "bots": [{"id": 3102}]
        })),
    )
    .await;
    assert_eq!(st, 200);

    // /v1/seed/file accepts Python field names (file_reference_b64, refreshed_reference_b64, cdn_file_token_b64)
    let file_bytes_expired = vec![0x4au8; 8192];
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/file",
        Some(&json!({
            "file_id": 40_101,
            "dc_id": 1,
            "data_b64": STANDARD.encode(&file_bytes_expired),
            "file_reference_b64": STANDARD.encode(b"ref_v1"),
            "refreshed_reference_b64": STANDARD.encode(b"ref_v2"),
            "ref_expired": true,
            "cdn_enabled": false,
            "cdn_file_token_b64": STANDARD.encode(b"py_cdn_tok")
        })),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/file",
        Some(&json!({
            "file_id": 40_101,
            "unknown_seed_field": true
        })),
    )
    .await;
    assert_eq!(
        st, 400,
        "unknown /v1/seed/file field must fail fast with 400"
    );

    // /v1/seed/message accepts peer_channel_id / peer_user_id + media_kind + forum_topic, rejects missing all peers
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/message",
        Some(&json!({
            "id": 50,
            "peer_channel_id": 3001,
            "peer_user_id": null,
            "date": 1_700_000_500,
            "text": "photo msg",
            "file_id": 40_101,
            "file_name": "photo.jpg",
            "dc_id": 1,
            "mime_type": "image/jpeg",
            "media_kind": "photo",
            "forum_topic": true
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/message",
        Some(&json!({
            "id": 51,
            "peer_channel_id": null,
            "peer_user_id": 3101,
            "text": "dm msg"
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/message",
        Some(&json!({"id": 52, "text": "missing peer"})),
    )
    .await;
    assert_eq!(st, 400);

    // A private message can share both numeric IDs with a channel post.
    for (route, payload) in [
        (
            "/v1/seed/user",
            json!({"id": 3001, "access_hash": 300_222, "first_name": "Contact"}),
        ),
        (
            "/v1/seed/message",
            json!({"id": 50, "peer_user_id": 3001, "text": "same ID", "date": 1_710_000_000}),
        ),
        (
            "/v1/seed/message",
            json!({"id": 53, "peer_chat_id": 3001, "text": "group"}),
        ),
    ] {
        let (status, _) = http_request(control_url, "POST", route, Some(&payload)).await;
        assert_eq!(status, 200);
    }
    // Add participant_filters including 0x0656ac47 alias for search
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/faults/add",
        Some(&json!({
            "rpc_name": "channels.getParticipants",
            "action": "RpcError",
            "code": 403,
            "message": "CHAT_ADMIN_REQUIRED",
            "remaining": 1,
            "participant_filters": ["admins", 0x0656_ac47]
        })),
    )
    .await;
    assert_eq!(st, 200);
    let backend = connect_backend(&ready, control_url).await;
    for (kind, id, expected) in [
        (PeerIdKind::User, 50, "same ID"),
        (PeerIdKind::Chat, 53, "group"),
    ] {
        let peer = PeerRefData {
            id: 3001,
            kind,
            access_hash: (kind == PeerIdKind::User).then_some(300_222),
        };
        for messages in [
            backend
                .get_history(&peer, HistoryQuery::default())
                .await
                .expect("typed history"),
            backend
                .get_messages(&peer, &[id])
                .await
                .expect("typed lookup"),
        ] {
            assert_eq!(messages.len(), 1, "{kind:?}");
            assert_eq!(messages[0].text, expected);
            assert!(messages[0].media.is_none());
        }
    }

    // Replacing and clearing one typed history must preserve the channel.
    let private = PeerRefData {
        id: 3001,
        kind: PeerIdKind::User,
        access_hash: Some(300_222),
    };
    for (batch, status) in [
        (
            json!({"peer_id":3001,"messages":[{"peer_user_id":3001,"id":50,"text":"replacement"}]}),
            200,
        ),
        (
            json!({"peer_user_id":3001,"messages":[{"peer_channel_id":3001,"id":50,"text":"invalid"}]}),
            400,
        ),
    ] {
        let (actual, _) =
            http_request(control_url, "POST", "/v1/seed/messages", Some(&batch)).await;
        assert_eq!(actual, status);
        let rows = backend
            .get_history(&private, HistoryQuery::default())
            .await
            .expect("history");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "replacement");
    }
    let (status, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/messages",
        Some(&json!({"peer_user_id":3001,"messages":[]})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        backend
            .get_history(&private, HistoryQuery::default())
            .await
            .expect("cleared history")
            .is_empty()
    );

    // Verify media_kind: "photo" + ref_expired persistence on initial get_history
    let chan_peer = PeerRefData {
        id: 3001,
        kind: PeerIdKind::Channel,
        access_hash: Some(300_111),
    };
    let hist = backend
        .get_history(&chan_peer, HistoryQuery::default())
        .await
        .expect("get_history");
    assert_eq!(hist.len(), 1);
    let media = hist[0].media.as_ref().expect("photo media");
    assert!(matches!(media.location, FileLocation::Photo { .. }));
    assert_eq!(loc_file_ref(&media.location), b"ref_v1");

    // First getFile with ref_v1 rejects; refresh returns ref_v2; second getFile succeeds
    let dc1_lease = backend.acquire_lane(1).await.expect("dc1 lease");
    let exp_err = backend
        .get_file_chunk(&dc1_lease, &media.location, 0, 8192, false, false, None)
        .await
        .expect_err("ref_v1 expired");
    assert_eq!(exp_err, ProtocolError::FileReferenceExpired);
    let refreshed = backend
        .refresh_file_reference(&OriginRef::Message {
            peer: chan_peer.clone(),
            message_id: 50,
        })
        .await
        .expect("refresh");
    assert_eq!(loc_file_ref(&refreshed[0].location), b"ref_v2");
    let chunk = backend
        .get_file_chunk(
            &dc1_lease,
            &refreshed[0].location,
            0,
            8192,
            false,
            false,
            None,
        )
        .await
        .expect("download ref_v2");
    assert_eq!(chunk.bytes, file_bytes_expired);

    // Verify participant_filters 0x0656ac47 alias blocked Search once, and Bots bucket still works
    let search_err = backend
        .list_participants(
            &chan_peer,
            ParticipantFilter::Search {
                query: "alice".to_string(),
            },
        )
        .await
        .expect_err("0x0656ac47 search blocked");
    assert!(matches!(search_err, ProtocolError::PermissionDenied(_)));
    let bots = backend
        .list_participants(&chan_peer, ParticipantFilter::Bots)
        .await
        .expect("bots participants");
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].id, 3102);
    backend.shutdown().await;
    child.shutdown_graceful().await;
}

#[tokio::test]
async fn mock_dc_control_scopes_fault_counts_and_migrations_by_file() {
    let (mut child, ready) = spawn_mock_dc_control();
    let control_url = ready["control_url"].as_str().expect("control_url");
    // /v1/faults/add validation + PascalCase + remaining:2 then_rules + file_id + FILE_MIGRATE_4
    for bad_rem in [json!(-1), json!(0), json!(1.5), json!("bad")] {
        let (st, _) = http_request(
            control_url,
            "POST",
            "/v1/faults/add",
            Some(&json!({
                "rpc_name": "help.getConfig",
                "action": "RpcError",
                "code": 500,
                "message": "BAD_REM",
                "remaining": bad_rem
            })),
        )
        .await;
        assert_eq!(st, 400, "remaining={bad_rem} must be rejected with 400");
    }
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/faults/add",
        Some(&json!({"unknown_fault_patch_key": true})),
    )
    .await;
    assert_eq!(st, 400, "unknown fault patch key must fail fast with 400");

    // Seed file 40201 on DC 2 and file 40202 on DC 1 to test file_id scoping + FILE_MIGRATE_4
    let dc2_bytes = vec![0x7bu8; 4096];
    let dc1_bytes = vec![0x8cu8; 4096];
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/file",
        Some(&json!({
            "file_id": 40_201,
            "dc_id": 2,
            "data_b64": STANDARD.encode(&dc2_bytes),
            "file_reference_b64": STANDARD.encode(b"ok_ref")
        })),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/seed/file",
        Some(&json!({
            "file_id": 40_202,
            "dc_id": 1,
            "data_b64": STANDARD.encode(&dc1_bytes),
            "file_reference_b64": STANDARD.encode(b"ok_ref")
        })),
    )
    .await;
    assert_eq!(st, 200);
    // Add PascalCase Pass(remaining=2) -> then_rules RpcError(FLOOD_WAIT_2, remaining=1) scoped to file_id=40202
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/faults/add",
        Some(&json!({
            "rpc_name": "upload.getFile",
            "action": "Pass",
            "remaining": 2,
            "file_id": 40_202,
            "message": "pass_2",
            "then_rules": [{
                "rpc_name": "upload.getFile",
                "action": "RpcError",
                "code": 420,
                "file_id": 40_202,
                "message": "FLOOD_WAIT_2",
                "remaining": 1
            }]
        })),
    )
    .await;
    assert_eq!(st, 200);

    // Add file_id-scoped FILE_MIGRATE_4 on file 40201 (PascalCase RpcError)
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/faults/add",
        Some(&json!({
            "rpc_name": "upload.getFile",
            "action": "RpcError",
            "code": 303,
            "message": "FILE_MIGRATE_4",
            "remaining": 1,
            "file_id": 40_201
        })),
    )
    .await;
    assert_eq!(st, 200);
    let backend = connect_backend(&ready, control_url).await;
    let dc1_lease = backend.acquire_lane(1).await.expect("dc1 lease");
    // Verify file_id=40202 on DC 1 does NOT trigger 40201's FILE_MIGRATE_4,
    // and exercises remaining=2 Pass -> then_rules FLOOD_WAIT_2 non-duplication
    let loc_40202 = FileLocation::Document {
        dc_id: 1,
        id: 40_202,
        access_hash: 40_202 * 111,
        file_reference: b"ok_ref".to_vec(),
        thumb_size: None,
    };
    let c2_a = backend
        .get_file_chunk(&dc1_lease, &loc_40202, 0, 4096, false, false, None)
        .await
        .expect("40202 1st pass");
    assert_eq!(c2_a.bytes, dc1_bytes);
    let c2_b = backend
        .get_file_chunk(&dc1_lease, &loc_40202, 0, 4096, false, false, None)
        .await
        .expect("40202 2nd pass");
    assert_eq!(c2_b.bytes, dc1_bytes);
    let fw_err = backend
        .get_file_chunk(&dc1_lease, &loc_40202, 0, 4096, false, false, None)
        .await
        .expect_err("40202 3rd hits FLOOD_WAIT_2 once");
    assert_eq!(
        fw_err,
        ProtocolError::FloodWait {
            seconds: 2,
            premium: false
        }
    );
    let c2_d = backend
        .get_file_chunk(&dc1_lease, &loc_40202, 0, 4096, false, false, None)
        .await
        .expect("40202 4th succeeds without duplicate FLOOD_WAIT_2");
    assert_eq!(c2_d.bytes, dc1_bytes);

    // Verify file_id=40201 on DC 2 returns FILE_MIGRATE_4, and DC 4 then serves it (not bouncing back to DC 2!)
    let dc2_lease = backend.acquire_lane(2).await.expect("dc2 lease");
    let loc_40201 = FileLocation::Document {
        dc_id: 2,
        id: 40_201,
        access_hash: 40_201 * 111,
        file_reference: b"ok_ref".to_vec(),
        thumb_size: None,
    };
    let mig_err = backend
        .get_file_chunk(&dc2_lease, &loc_40201, 0, 4096, false, false, None)
        .await
        .expect_err("40201 triggers FILE_MIGRATE_4");
    assert_eq!(mig_err, ProtocolError::FileMigrate { dc_id: 4 });

    let dc4_lease = backend.acquire_lane(4).await.expect("dc4 lease");
    let migrated_chunk = backend
        .get_file_chunk(&dc4_lease, &loc_40201, 0, 4096, false, false, None)
        .await
        .expect("DC 4 must serve migrated file 40201 without bouncing back to DC 2");
    assert_eq!(migrated_chunk.bytes, dc2_bytes);

    let (st, final_state) = http_request(control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    let hist: Vec<String> = serde_json::from_value(final_state["triggered_history"].clone())
        .expect("triggered_history array");
    assert_eq!(
        hist.iter()
            .filter(|s| s.as_str() == "upload.getFile@1:rpc_error:FLOOD_WAIT_2")
            .count(),
        1,
        "then_rules must enqueue FLOOD_WAIT_2 once, got {hist:?}"
    );

    backend.shutdown().await;
    child.shutdown_graceful().await;
}

#[tokio::test]
async fn mock_dc_control_network_endpoints_start_and_stop() {
    let (mut child, ready) = spawn_mock_dc_control();
    let control_url = ready["control_url"].as_str().expect("control_url");
    let (st, socks_start) = http_request(
        control_url,
        "POST",
        "/v1/net/proxy",
        Some(&json!({
            "action": "start",
            "kind": "socks5",
            "username": "u1",
            "password": "p1"
        })),
    )
    .await;
    assert_eq!(st, 200);
    let socks_id = socks_start["id"].as_u64().expect("socks id");
    assert!(socks_start["port"].as_u64().unwrap_or(0) > 0);
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/net/proxy",
        Some(&json!({"action": "stop", "id": socks_id})),
    )
    .await;
    assert_eq!(st, 200);

    let (st, ntp_start) = http_request(
        control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "start", "skew_ms": 120_000})),
    )
    .await;
    assert_eq!(st, 200);
    let ntp_id = ntp_start["id"].as_u64().expect("ntp id");
    let (st, ntp_state) = http_request(
        control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "state", "id": ntp_id})),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(ntp_state["requests_received"], json!(0));
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "stop", "id": ntp_id})),
    )
    .await;
    assert_eq!(st, 200);

    let (st, upd_start) = http_request(
        control_url,
        "POST",
        "/v1/net/update",
        Some(&json!({
            "action": "start",
            "tls": true,
            "tag_name": "v2.0.0",
            "include_signature": true
        })),
    )
    .await;
    assert_eq!(st, 200);
    let upd_id = upd_start["id"].as_u64().expect("upd id");
    assert!(
        upd_start["ca_cert_pem"]
            .as_str()
            .is_some_and(|s| s.contains("BEGIN CERTIFICATE"))
    );
    assert!(
        upd_start["public_key_pem"]
            .as_str()
            .is_some_and(|s| s.contains("BEGIN PUBLIC KEY"))
    );
    let (st, _) = http_request(
        control_url,
        "POST",
        "/v1/net/update",
        Some(&json!({"action": "stop", "id": upd_id})),
    )
    .await;
    assert_eq!(st, 200);
    child.shutdown_graceful().await;
}
