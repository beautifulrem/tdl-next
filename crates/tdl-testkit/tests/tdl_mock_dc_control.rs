use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tdl_protocol::{
    BackendConfig, ForwardRequest, GrammersBackend, MtprotoBackend, PeerIdKind, PeerRefData,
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
        use std::time::Duration;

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
