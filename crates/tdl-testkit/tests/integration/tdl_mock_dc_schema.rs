use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use tdl_protocol::{
    ChatBackend, FileLocation, GrammersBackend, HistoryQuery, MediaPool, OriginRef,
    ParticipantFilter, PeerIdKind, PeerRefData, ProtocolError,
};

use crate::common::{MockDcChildGuard, loc_file_ref, spawn_mock_dc_control};

async fn connect_backend(child: &MockDcChildGuard) -> GrammersBackend {
    // Register auth key across DCs so GrammersBackend can talk to DC 1, 2, 4
    let auth_key = [0x99u8; 256];
    child
        .post(
            "/v1/seed/auth_key",
            json!({
                "auth_key_b64": STANDARD.encode(auth_key),
                "authorized": true
            }),
        )
        .await;
    let backend = child.connect(Some(auth_key)).await;
    let _ = backend.refresh_dc_config().await.expect("refresh dc");
    backend
}

#[tokio::test]
async fn mock_dc_control_auth_config_accepts_nested_self_user() {
    let mut child = spawn_mock_dc_control().await;
    child
        .post(
            "/v1/auth_config",
            json!({
                "self_user": {
                    "id": 7777,
                    "access_hash": 777_888,
                    "username": "custom_self",
                    "first_name": "Custom",
                    "last_name": "Self",
                    "phone": "19998887777"
                }
            }),
        )
        .await;
    let state_su = child.state().await;
    assert_eq!(state_su["self_user"]["id"], json!(7777));
    assert_eq!(state_su["self_user"]["username"], json!("custom_self"));
    assert_eq!(state_su["self_user"]["phone"], json!("19998887777"));
    child.shutdown_graceful().await;
}

async fn seed_channel(child: &MockDcChildGuard) -> PeerRefData {
    child
        .post(
            "/v1/seed/channel",
            json!({
                "id": 3001,
                "access_hash": 300_111,
                "title": "Py Compat Chan",
                "username": "pycompat",
                "megagroup": true,
                "broadcast": false
            }),
        )
        .await;
    PeerRefData {
        id: 3001,
        kind: PeerIdKind::Channel,
        access_hash: Some(300_111),
    }
}

#[tokio::test]
async fn mock_dc_control_participant_filters_apply_to_the_selected_bucket_once() {
    let mut child = spawn_mock_dc_control().await;
    let chan_peer = seed_channel(&child).await;
    // /v1/seed/participants accepts mock_dc_client.py shape (user objects + multi-bucket)
    child
        .post(
            "/v1/seed/participants",
            json!({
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
            }),
        )
        .await;
    // Add participant_filters including 0x0656ac47 alias for search
    child
        .post(
            "/v1/faults/add",
            json!({
                "rpc_name": "channels.getParticipants",
                "action": "RpcError",
                "code": 403,
                "message": "CHAT_ADMIN_REQUIRED",
                "remaining": 1,
                "participant_filters": ["admins", 0x0656_ac47]
            }),
        )
        .await;
    let backend = connect_backend(&child).await;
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
    let users = backend
        .list_participants(
            &chan_peer,
            ParticipantFilter::Search {
                query: "alice".into(),
            },
        )
        .await
        .expect("one-shot fault consumed");
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].id, 3101);
    backend.shutdown().await;
    child.shutdown_graceful().await;
}

async fn seed_expired_photo(child: &MockDcChildGuard) -> Vec<u8> {
    // /v1/seed/file accepts Python field names (file_reference_b64, refreshed_reference_b64, cdn_file_token_b64)
    let file_bytes_expired = vec![0x4au8; 8192];
    child
        .post(
            "/v1/seed/file",
            json!({
                "file_id": 40_101,
                "dc_id": 1,
                "data_b64": STANDARD.encode(&file_bytes_expired),
                "file_reference_b64": STANDARD.encode(b"ref_v1"),
                "refreshed_reference_b64": STANDARD.encode(b"ref_v2"),
                "ref_expired": true,
                "cdn_enabled": false,
                "cdn_file_token_b64": STANDARD.encode(b"py_cdn_tok")
            }),
        )
        .await;
    child
        .request(
            "POST",
            "/v1/seed/file",
            Some(&json!({
                "file_id": 40_101,
                "unknown_seed_field": true
            })),
            400,
        )
        .await;

    // /v1/seed/message accepts peer_channel_id / peer_user_id + media_kind + forum_topic, rejects missing all peers
    child
        .post(
            "/v1/seed/message",
            json!({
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
            }),
        )
        .await;
    file_bytes_expired
}

#[tokio::test]
async fn mock_dc_control_typed_history_replacement_preserves_channel_media_and_refresh() {
    let mut child = spawn_mock_dc_control().await;
    let chan_peer = seed_channel(&child).await;
    let file_bytes_expired = seed_expired_photo(&child).await;
    child
        .post(
            "/v1/seed/message",
            json!({
                "id": 51,
                "peer_channel_id": null,
                "peer_user_id": 3101,
                "text": "dm msg"
            }),
        )
        .await;

    child
        .request(
            "POST",
            "/v1/seed/message",
            Some(&json!({"id": 52, "text": "missing peer"})),
            400,
        )
        .await;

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
        child.post(route, payload).await;
    }
    let backend = connect_backend(&child).await;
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
        child
            .request("POST", "/v1/seed/messages", Some(&batch), status)
            .await;
        let rows = backend
            .get_history(&private, HistoryQuery::default())
            .await
            .expect("history");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "replacement");
    }
    child
        .post(
            "/v1/seed/messages",
            json!({"peer_user_id":3001,"messages":[]}),
        )
        .await;
    assert!(
        backend
            .get_history(&private, HistoryQuery::default())
            .await
            .expect("cleared history")
            .is_empty()
    );

    // Verify media_kind: "photo" + ref_expired persistence on initial get_history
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
    backend.shutdown().await;
    child.shutdown_graceful().await;
}

#[tokio::test]
async fn mock_dc_control_scopes_fault_counts_and_migrations_by_file() {
    let mut child = spawn_mock_dc_control().await;
    for mut input in [
        json!({"remaining": -1}),
        json!({"remaining": 0}),
        json!({"remaining": 1.5}),
        json!({"remaining": "bad"}),
        json!({"dc_id": 4_294_967_297_i64}),
        json!({"file_id": "not a number"}),
        json!({"error_code": 4_294_967_599_i64}),
        json!({"action": "unsupported"}),
        json!({"then_rules": 5}),
        json!({"participant_filters": [0x1_0656_ac47_i64]}),
        json!({"then_rules": [{"rpc_name": "upload.getFile", "dc_id": 1.5}]}),
    ] {
        input["rpc_name"] = json!("help.getConfig");
        input["message"] = json!("INVALID_TEST_RULE");
        child
            .request("POST", "/v1/faults/add", Some(&input), 400)
            .await;
    }
    child
        .request(
            "POST",
            "/v1/faults/add",
            Some(&json!({"unknown_fault_patch_key": true})),
            400,
        )
        .await;

    // Reject malformed file fields before publishing any part of the seed.
    for field in [
        "data_b64",
        "cdn_iv_b64",
        "cdn_key_b64",
        "cdn_file_token_b64",
        "file_reference_b64",
        "refreshed_reference_b64",
    ] {
        let mut input = json!({"file_id": 40_201});
        input[field] = json!("!");
        child
            .request("POST", "/v1/seed/file", Some(&input), 400)
            .await;
    }

    // Seed file 40201 on DC 2 and file 40202 on DC 1 to test file_id scoping + FILE_MIGRATE_4
    let dc2_bytes = vec![0x7bu8; 4096];
    let dc1_bytes = vec![0x8cu8; 4096];
    child
        .post(
            "/v1/seed/file",
            json!({
                "file_id": 40_201,
                "dc_id": 2,
                "data_b64": STANDARD.encode(&dc2_bytes),
                "file_reference_b64": STANDARD.encode(b"ok_ref")
            }),
        )
        .await;
    child
        .post(
            "/v1/seed/file",
            json!({
                "file_id": 40_202,
                "dc_id": 1,
                "data_b64": STANDARD.encode(&dc1_bytes),
                "file_reference_b64": STANDARD.encode(b"ok_ref")
            }),
        )
        .await;
    // Add PascalCase Pass(remaining=2) -> then_rules RpcError(FLOOD_WAIT_2, remaining=1) scoped to file_id=40202
    child
        .post(
            "/v1/faults/add",
            json!({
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
            }),
        )
        .await;

    // Add file_id-scoped FILE_MIGRATE_4 on file 40201 (PascalCase RpcError)
    child
        .post(
            "/v1/faults/add",
            json!({
                "rpc_name": "upload.getFile",
                "action": "RpcError",
                "code": 303,
                "message": "FILE_MIGRATE_4",
                "remaining": 1,
                "file_id": 40_201
            }),
        )
        .await;
    let backend = connect_backend(&child).await;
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

    let final_state = child.state().await;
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
    let mut child = spawn_mock_dc_control().await;
    let socks_start = child
        .post(
            "/v1/net/proxy",
            json!({
                "action": "start",
                "kind": "socks5",
                "username": "u1",
                "password": "p1"
            }),
        )
        .await;
    let socks_id = socks_start["id"].as_u64().expect("socks id");
    assert!(socks_start["port"].as_u64().unwrap_or(0) > 0);

    let ntp_start = child
        .post(
            "/v1/net/ntp",
            json!({"action": "start", "skew_ms": 120_000}),
        )
        .await;
    let ntp_id = ntp_start["id"].as_u64().expect("ntp id");
    let ntp_state = child
        .post("/v1/net/ntp", json!({"action": "state", "id": ntp_id}))
        .await;
    assert_eq!(ntp_state["requests_received"], json!(0));

    let upd_start = child
        .post(
            "/v1/net/update",
            json!({
                "action": "start",
                "tls": true,
                "tag_name": "v2.0.0",
                "include_signature": true,
                "tamper_archive": null
            }),
        )
        .await;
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
    for (path, id) in [
        ("/v1/net/proxy", socks_id),
        ("/v1/net/ntp", ntp_id),
        ("/v1/net/update", upd_id),
    ] {
        let state = json!({"action": "state", "id": id});
        assert_eq!(child.post(path, state.clone()).await["id"], id);
        for _ in 0..2 {
            let reply = child.post(path, json!({"action": "stop", "id": id})).await;
            assert_eq!(reply, json!({"ok": true}));
        }
        child.request("POST", path, Some(&state), 404).await;
        for invalid in [
            json!({"action":"stop"}),
            json!({"action":"state","id":"oops"}),
        ] {
            child.request("POST", path, Some(&invalid), 400).await;
        }
    }
    child.shutdown_graceful().await;
}
