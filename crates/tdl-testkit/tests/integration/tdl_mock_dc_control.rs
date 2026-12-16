use crate::common::{MockDcChildGuard, spawn_mock_dc_control};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use tdl_protocol::{
    AuthBackend, ForwardRequest, MessageSender, PeerIdKind, PeerRefData, ProtocolError,
    SendTextRequest,
};

#[tokio::test]
async fn control_routes_distinguish_unknown_paths_from_wrong_methods() {
    let mut child = spawn_mock_dc_control().await;
    for (method, path) in [
        ("POST", "/v1/health"),
        ("POST", "/v1/state"),
        ("GET", "/v1/reset"),
        ("GET", "/v1/seed/file"),
        ("GET", "/v1/audit/clear"),
        ("PUT", "/v1/net/ntp"),
    ] {
        let reply = child.request(method, path, None, 405).await;
        assert_eq!(reply["error"], "method not allowed", "{method} {path}");
    }
    for method in ["GET", "POST"] {
        let reply = child.request(method, "/v1/unknown", None, 404).await;
        assert_eq!(reply["error"], "not found");
    }
    child.shutdown_graceful().await;
}

async fn assert_initial_state(child: &MockDcChildGuard) {
    let ready = &child.ready;
    for key in ["dc_pubkey_pem", "cdn_pubkey_pem"] {
        assert!(
            ready[key]
                .as_str()
                .expect("public key")
                .contains("BEGIN RSA PUBLIC KEY")
        );
    }
    for k in ["1", "1_media", "2", "2_media", "4", "4_media", "203"] {
        assert!(
            ready["dc_ports"][k].as_u64().is_some(),
            "missing dc_ports[{k}]"
        );
    }

    let health = child.request("GET", "/v1/health", None, 200).await;
    assert_eq!(health["ok"], json!(true));

    let state0 = child.state().await;
    assert_eq!(
        state0["authorized_key_ids"],
        json!([]),
        "tdl-mock-dc must start with empty authorized_key_ids"
    );
    assert_eq!(state0["self_user"]["id"], json!(1001));
    assert_eq!(state0["self_user"]["username"], json!("mockuser"));
    assert_eq!(state0["self_user"]["phone"], json!("8613858528382"));
    assert!(state0["channels"]["2001"].is_object());
    assert!(
        state0["auth_keys"]
            .as_object()
            .is_some_and(|m| !m.is_empty())
    );
}

async fn seed_forum_and_check_partial_updates(child: &MockDcChildGuard) {
    child
        .post(
            "/v1/seed/user",
            json!({
                "id": 2222,
                "username": "seeded_bob",
                "first_name": "Bob",
                "is_bot": true
            }),
        )
        .await;

    child
        .post(
            "/v1/seed/channel",
            json!({
                "id": 2002,
                "title": "Group 2002",
                "username": "grp2002",
                "broadcast": false,
                "megagroup": true,
                "forum": true,
                "linked_chat_id": 2001,
                "photo_id": [9001, 2]
            }),
        )
        .await;

    child
        .post(
            "/v1/seed/forum_topics",
            json!({
                "channel_id": 2002,
                "topics": [{"id": 5, "title": "General"}]
            }),
        )
        .await;

    child
        .post(
            "/v1/seed/participants",
            json!({
                "channel_id": 2002,
                "bucket": "recent",
                "user_ids": [1001, 2222]
            }),
        )
        .await;

    child
        .post("/v1/seed/blocked_peer", json!({"kind": "user", "id": 2222}))
        .await;

    let custom_auth_key = [0x55u8; 256];
    let auth_key_resp = child
        .post(
            "/v1/seed/auth_key",
            json!({
                "auth_key_b64": STANDARD.encode(custom_auth_key),
                "authorized": false
            }),
        )
        .await;
    let seeded_kid = auth_key_resp["auth_key_id"].as_i64().expect("auth_key_id");

    let state1 = child.state().await;
    assert!(
        state1["auth_keys"][seeded_kid.to_string()].is_string(),
        "seeded auth key must appear in /v1/state auth_keys"
    );
    assert_eq!(state1["channels"]["2002"]["linked_chat_id"], json!(2001));
    assert_eq!(state1["channels"]["2002"]["photo_id"], json!([9001, 2]));
    assert_eq!(
        state1["channels"]["2002"]["topics"][0]["title"],
        json!("General")
    );

    child
        .post(
            "/v1/seed/channel",
            json!({"id": 2002, "title": "Group 2002 updated"}),
        )
        .await;
    let state_partial = child.state().await;
    assert_eq!(
        state_partial["channels"]["2002"]["title"],
        json!("Group 2002 updated")
    );
    assert_eq!(
        state_partial["channels"]["2002"]["photo_id"],
        json!([9001, 2]),
        "partial channel updates must preserve the existing photo"
    );

    // Invalid auth_key length returns 400
    child
        .request(
            "POST",
            "/v1/seed/auth_key",
            Some(&json!({"auth_key_b64": STANDARD.encode(b"short")})),
            400,
        )
        .await;
}

async fn assert_delivery_and_reset(child: &MockDcChildGuard) {
    let state2 = child.state().await;
    assert_eq!(state2["sent_records"].as_array().map(Vec::len), Some(1));
    assert_eq!(state2["sent_records"][0]["media_kind"], json!("text"));
    assert_eq!(
        state2["forwarded_messages"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(state2["forwarded_messages"][0]["reply_to_top_id"], json!(5));
    assert_eq!(
        state2["triggered_history"],
        json!([
            "messages.sendMessage@1:pass:ok_pass",
            "messages.sendMessage@1:rpc_error:FLOOD_WAIT_1"
        ])
    );
    assert!(
        !state2["authorized_key_ids"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(true)
    );
    assert!(
        !state2["rpc_session_ids"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(true)
    );

    // /v1/faults/clear preserves triggered_history
    child.post("/v1/faults/clear", json!({})).await;
    let state3 = child.state().await;
    assert_eq!(
        state3["triggered_history"].as_array().map(Vec::len),
        Some(2)
    );

    // /v1/forwarded/clear clears only forwarded_messages
    child
        .request("POST", "/v1/forwarded/clear", None, 200)
        .await;
    let state4 = child.state().await;
    assert_eq!(
        state4["forwarded_messages"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(state4["sent_records"].as_array().map(Vec::len), Some(1));

    // /v1/sent/clear, /v1/audit/clear, /v1/uploaded/clear, /v1/reset
    child.request("POST", "/v1/sent/clear", None, 200).await;
    child.request("POST", "/v1/audit/clear", None, 200).await;
    child.request("POST", "/v1/uploaded/clear", None, 200).await;
    child.post("/v1/reset", json!({"seed_default": true})).await;

    let state_reset = child.state().await;
    assert_eq!(state_reset["authorized_key_ids"], json!([]));
    assert_eq!(state_reset["triggered_history"], json!([]));
    assert!(state_reset["channels"]["2001"].is_object());
    assert!(state_reset["channels"]["2002"].is_null());
}

#[tokio::test]
async fn spawned_tdl_mock_dc_control_plane_and_mtproto_end_to_end() {
    let mut child = spawn_mock_dc_control().await;
    assert_initial_state(&child).await;
    seed_forum_and_check_partial_updates(&child).await;

    child
        .post(
            "/v1/auth_config",
            json!({
                "require_2fa": true,
                "expected_password": null,
                "qr_polls_before_success": 1
            }),
        )
        .await;

    child
        .post(
            "/v1/faults/add",
            json!({
                "rpc_name": "messages.sendMessage",
                "action": "pass",
                "remaining": 1,
                "message": "ok_pass",
                "then_rules": [{
                    "rpc_name": "messages.sendMessage",
                    "action": "rpc_error",
                    "code": 420,
                    "message": "FLOOD_WAIT_1",
                    "remaining": 1
                }]
            }),
        )
        .await;

    let backend = child.connect(None).await;

    let tok = backend
        .request_login_code("8613858528382", "hash")
        .await
        .expect("sendCode");
    let err = backend
        .sign_in_code(&tok, "12345")
        .await
        .expect_err("2FA required");
    assert!(matches!(err, ProtocolError::PasswordRequired));
    let challenge = backend.password_challenge().await.expect("getPassword");
    let auth = backend
        .check_password(&challenge, b"e2e-2fa-pass")
        .await
        .expect("checkPassword");
    assert_eq!(auth.user_id, 1001);

    let target = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(222_233_334_444),
    };
    let _ = backend
        .send_text_message(SendTextRequest {
            target: target.clone(),
            text: "first passes".to_string(),
            entities: Vec::new(),
            reply_to_topic_id: None,
            silent: false,
        })
        .await
        .expect("first send passes");
    let flood = backend
        .send_text_message(SendTextRequest {
            target: target.clone(),
            text: "second hits flood".to_string(),
            entities: Vec::new(),
            reply_to_topic_id: None,
            silent: false,
        })
        .await
        .expect_err("second hits FLOOD_WAIT_1");
    assert_eq!(
        flood,
        ProtocolError::FloodWait {
            seconds: 1,
            premium: false
        }
    );

    let _ = backend
        .forward_messages(ForwardRequest {
            from: target.clone(),
            to: target,
            message_ids: vec![10],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: Some(5),
        })
        .await
        .expect("forward");
    assert_delivery_and_reset(&child).await;
    backend.shutdown().await;
    child.shutdown_graceful().await;
}
