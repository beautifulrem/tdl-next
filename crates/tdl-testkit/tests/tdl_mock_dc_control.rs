use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tdl_protocol::{
    BackendConfig, FileLocation, ForwardRequest, GrammersBackend, HistoryQuery, MediaLanePurpose,
    MediaPool, MtprotoBackend, OriginRef, ParticipantFilter, PeerIdKind, PeerRefData,
    ProtocolError, SendTextRequest, TdlSession,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

async fn http_request(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let addr = base_url
        .strip_prefix("http://")
        .expect("http:// prefix in control_url");
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect control_http");
    let body_str = body.map(Value::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).await.expect("write req");
    stream.flush().await.expect("flush req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let text = String::from_utf8(raw).expect("utf8 http resp");
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("http header separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let parsed: Value = serde_json::from_str(resp_body).expect("json body");
    (status, parsed)
}

#[tokio::test]
async fn spawned_tdl_mock_dc_control_plane_and_mtproto_end_to_end() {
    let bin_path = env!("CARGO_BIN_EXE_tdl-mock-dc");
    let mut child = Command::new(bin_path)
        .args(["--control-addr", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tdl-mock-dc");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read readiness line");
    let ready: Value = serde_json::from_str(first_line.trim()).expect("valid readiness json");

    let control_url = ready["control_url"]
        .as_str()
        .expect("control_url")
        .to_string();
    let dc1_endpoint = ready["dc1_endpoint"]
        .as_str()
        .expect("dc1_endpoint")
        .to_string();
    let dc_pubkey_pem = ready["dc_pubkey_pem"]
        .as_str()
        .expect("dc_pubkey_pem")
        .to_string();
    let cdn_pubkey_pem = ready["cdn_pubkey_pem"]
        .as_str()
        .expect("cdn_pubkey_pem")
        .to_string();
    assert!(dc_pubkey_pem.contains("BEGIN RSA PUBLIC KEY"));
    assert!(cdn_pubkey_pem.contains("BEGIN RSA PUBLIC KEY"));
    for k in ["1", "1_media", "2", "2_media", "4", "4_media", "203"] {
        assert!(
            ready["dc_ports"][k].as_u64().is_some(),
            "missing dc_ports[{k}]"
        );
    }

    // 1. Health & initial E2E state
    let (status, health) = http_request(&control_url, "GET", "/v1/health", None).await;
    assert_eq!(status, 200);
    assert_eq!(health["ok"], json!(true));

    let (status, state0) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(status, 200);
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

    // 2. Seed endpoints + auth_key multi-DC
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/user",
        Some(&json!({
            "id": 2222,
            "username": "seeded_bob",
            "first_name": "Bob",
            "is_bot": true
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/channel",
        Some(&json!({
            "id": 2002,
            "title": "Group 2002",
            "username": "grp2002",
            "broadcast": false,
            "megagroup": true,
            "forum": true,
            "linked_chat_id": 2001
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/forum_topics",
        Some(&json!({
            "channel_id": 2002,
            "topics": [{"id": 5, "title": "General"}]
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/participants",
        Some(&json!({
            "channel_id": 2002,
            "bucket": "recent",
            "user_ids": [1001, 2222]
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/blocked_peer",
        Some(&json!({"kind": "user", "id": 2222})),
    )
    .await;
    assert_eq!(st, 200);

    let custom_auth_key = [0x55u8; 256];
    let (st, auth_key_resp) = http_request(
        &control_url,
        "POST",
        "/v1/seed/auth_key",
        Some(&json!({
            "auth_key_b64": STANDARD.encode(custom_auth_key),
            "authorized": false
        })),
    )
    .await;
    assert_eq!(st, 200);
    let seeded_kid = auth_key_resp["auth_key_id"].as_i64().expect("auth_key_id");

    let (st, state1) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert!(
        state1["auth_keys"][seeded_kid.to_string()].is_string(),
        "seeded auth key must appear in /v1/state auth_keys"
    );
    assert_eq!(state1["channels"]["2002"]["linked_chat_id"], json!(2001));
    assert_eq!(
        state1["channels"]["2002"]["topics"][0]["title"],
        json!("General")
    );

    // Invalid auth_key length returns 400
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/auth_key",
        Some(&json!({"auth_key_b64": STANDARD.encode(b"short")})),
    )
    .await;
    assert_eq!(st, 400);

    // 3. Auth config + generic fault rules (`pass` + `rpc_error`)
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/auth_config",
        Some(&json!({
            "require_2fa": true,
            "expected_password": null,
            "qr_polls_before_success": 1
        })),
    )
    .await;
    assert_eq!(st, 200);

    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/faults/add",
        Some(&json!({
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
        })),
    )
    .await;
    assert_eq!(st, 200);

    // 4. Connect a real GrammersBackend to the spawned binary's dc1_endpoint
    let dc1_addr: std::net::SocketAddr = dc1_endpoint.parse().expect("dc1 socket addr");
    let session = TdlSession::new(1);
    session.clear_unauthed_default_endpoints();
    session.set_dc_endpoint(1, dc1_addr, None, false, false);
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
    .expect("connect to tdl-mock-dc");

    let tok = backend
        .request_login_code("8613858528382", "hash")
        .await
        .expect("sendCode");
    let err = backend
        .sign_in_code(&tok, "12345")
        .await
        .expect_err("2FA required");
    assert!(matches!(err, ProtocolError::PasswordRequired { hint: _ }));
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
            reply_to_msg_id: None,
            reply_to_topic_id: None,
            silent: false,
            no_webpage: false,
        })
        .await
        .expect("first send passes");
    let flood = backend
        .send_text_message(SendTextRequest {
            target: target.clone(),
            text: "second hits flood".to_string(),
            entities: Vec::new(),
            reply_to_msg_id: None,
            reply_to_topic_id: None,
            silent: false,
            no_webpage: false,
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

    // 5. Inspect /v1/state & clear endpoints
    let (st, state2) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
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
    let (st, _) = http_request(&control_url, "POST", "/v1/faults/clear", Some(&json!({}))).await;
    assert_eq!(st, 200);
    let (st, state3) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert_eq!(
        state3["triggered_history"].as_array().map(Vec::len),
        Some(2)
    );

    // /v1/forwarded/clear clears only forwarded_messages
    let (st, _) = http_request(&control_url, "POST", "/v1/forwarded/clear", None).await;
    assert_eq!(st, 200);
    let (st, state4) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert_eq!(
        state4["forwarded_messages"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(state4["sent_records"].as_array().map(Vec::len), Some(1));

    // /v1/sent/clear, /v1/audit/clear, /v1/uploaded/clear, /v1/reset
    let (st, _) = http_request(&control_url, "POST", "/v1/sent/clear", None).await;
    assert_eq!(st, 200);
    let (st, _) = http_request(&control_url, "POST", "/v1/audit/clear", None).await;
    assert_eq!(st, 200);
    let (st, _) = http_request(&control_url, "POST", "/v1/uploaded/clear", None).await;
    assert_eq!(st, 200);
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/reset",
        Some(&json!({"seed_default": true})),
    )
    .await;
    assert_eq!(st, 200);

    let (st, state_reset) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert_eq!(state_reset["authorized_key_ids"], json!([]));
    assert_eq!(state_reset["triggered_history"], json!([]));
    assert!(state_reset["channels"]["2001"].is_object());
    assert!(state_reset["channels"]["2002"].is_null());

    backend.shutdown().await;

    // 6. Graceful shutdown via SIGTERM on Unix
    #[cfg(unix)]
    {
        let pid = child.id().to_string();
        let kill_status = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM");
        assert!(kill_status.success());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(exit) = child.try_wait().expect("try_wait") {
                assert!(exit.success(), "tdl-mock-dc exit status: {exit}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "tdl-mock-dc did not exit promptly after SIGTERM"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn loc_file_ref(loc: &FileLocation) -> &[u8] {
    match loc {
        FileLocation::Document { file_reference, .. }
        | FileLocation::Photo { file_reference, .. } => file_reference,
        FileLocation::PeerPhoto { .. } => &[],
    }
}

#[tokio::test]
async fn python_mock_dc_client_schema_compatibility_and_validation_regressions() {
    let bin_path = env!("CARGO_BIN_EXE_tdl-mock-dc");
    let mut child = Command::new(bin_path)
        .args(["--control-addr", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tdl-mock-dc");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read readiness line");
    let ready: Value = serde_json::from_str(first_line.trim()).expect("valid readiness json");
    let control_url = ready["control_url"]
        .as_str()
        .expect("control_url")
        .to_string();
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

    // 1. /v1/auth_config honors nested self_user object
    let (st, _) = http_request(
        &control_url,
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
    let (st, state_su) = http_request(&control_url, "GET", "/v1/state", None).await;
    assert_eq!(st, 200);
    assert_eq!(state_su["self_user"]["id"], json!(7777));
    assert_eq!(state_su["self_user"]["username"], json!("custom_self"));
    assert_eq!(state_su["self_user"]["phone"], json!("19998887777"));

    // 2. /v1/seed/participants accepts mock_dc_client.py shape (user objects + multi-bucket)
    let (st, _) = http_request(
        &control_url,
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
        &control_url,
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

    // 3. /v1/seed/file accepts Python field names (file_reference_b64, refreshed_reference_b64, cdn_file_token_b64)
    let file_bytes_expired = vec![0x4au8; 8192];
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/file",
        Some(&json!({
            "file_id": 40_101,
            "dc_id": 1,
            "data_b64": STANDARD.encode(&file_bytes_expired),
            "file_name": "photo.jpg",
            "mime_type": "image/jpeg",
            "file_reference_b64": STANDARD.encode(b"ref_v1"),
            "refreshed_reference_b64": STANDARD.encode(b"ref_v2"),
            "ref_expired": true,
            "cdn_enabled": false,
            "cdn_file_token_b64": STANDARD.encode(b"py_cdn_tok"),
            "media_kind": "photo"
        })),
    )
    .await;
    assert_eq!(st, 200);

    // 4. /v1/seed/message accepts peer_channel_id / peer_user_id + media_kind + forum_topic, rejects missing all peers
    let (st, _) = http_request(
        &control_url,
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
        &control_url,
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
        &control_url,
        "POST",
        "/v1/seed/message",
        Some(&json!({"id": 52, "text": "missing peer"})),
    )
    .await;
    assert_eq!(st, 400);

    // 5. /v1/faults/add validation + PascalCase + remaining:2 then_rules + file_id + FILE_MIGRATE_4
    for bad_rem in [json!(-1), json!(0), json!(1.5), json!("bad")] {
        let (st, _) = http_request(
            &control_url,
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

    // Seed file 40201 on DC 2 and file 40202 on DC 1 to test file_id scoping + FILE_MIGRATE_4
    let dc2_bytes = vec![0x7bu8; 4096];
    let dc1_bytes = vec![0x8cu8; 4096];
    let (st, _) = http_request(
        &control_url,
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
        &control_url,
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

    // Register auth key across DCs so GrammersBackend can talk to DC 1, 2, 4
    let auth_key = [0x99u8; 256];
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/seed/auth_key",
        Some(&json!({
            "auth_key_b64": STANDARD.encode(auth_key),
            "authorized": true
        })),
    )
    .await;
    assert_eq!(st, 200);

    // Add PascalCase Pass(remaining=2) -> then_rules RpcError(FLOOD_WAIT_2, remaining=1) scoped to file_id=40202
    let (st, _) = http_request(
        &control_url,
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
        &control_url,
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

    // Add participant_filters including 0x0656ac47 alias for search
    let (st, _) = http_request(
        &control_url,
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
    let dc1_lease = backend
        .acquire_lane(1, MediaLanePurpose::Download)
        .await
        .expect("dc1 lease");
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
    let dc2_lease = backend
        .acquire_lane(2, MediaLanePurpose::Download)
        .await
        .expect("dc2 lease");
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

    let dc4_lease = backend
        .acquire_lane(4, MediaLanePurpose::Download)
        .await
        .expect("dc4 lease");
    let migrated_chunk = backend
        .get_file_chunk(&dc4_lease, &loc_40201, 0, 4096, false, false, None)
        .await
        .expect("DC 4 must serve migrated file 40201 without bouncing back to DC 2");
    assert_eq!(migrated_chunk.bytes, dc2_bytes);

    let (st, final_state) = http_request(&control_url, "GET", "/v1/state", None).await;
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

    // 6. Verify /v1/net/{proxy,ntp,update} lifecycle & state endpoints
    let (st, socks_start) = http_request(
        &control_url,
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
        &control_url,
        "POST",
        "/v1/net/proxy",
        Some(&json!({"action": "stop", "id": socks_id})),
    )
    .await;
    assert_eq!(st, 200);

    let (st, ntp_start) = http_request(
        &control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "start", "skew_ms": 120_000})),
    )
    .await;
    assert_eq!(st, 200);
    let ntp_id = ntp_start["id"].as_u64().expect("ntp id");
    let (st, ntp_state) = http_request(
        &control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "state", "id": ntp_id})),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(ntp_state["requests_received"], json!(0));
    let (st, _) = http_request(
        &control_url,
        "POST",
        "/v1/net/ntp",
        Some(&json!({"action": "stop", "id": ntp_id})),
    )
    .await;
    assert_eq!(st, 200);

    let (st, upd_start) = http_request(
        &control_url,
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
        &control_url,
        "POST",
        "/v1/net/update",
        Some(&json!({"action": "stop", "id": upd_id})),
    )
    .await;
    assert_eq!(st, 200);

    // Cleanly terminate child
    #[cfg(unix)]
    {
        let pid = child.id().to_string();
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}
