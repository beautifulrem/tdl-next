use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tdl_protocol::{
    BackendConfig, FileLocation, GrammersBackend, HistoryQuery, MediaLanePurpose, MediaPool,
    MtprotoBackend, OriginRef, ParticipantFilter, PeerIdKind, PeerRefData, ProtocolError,
    TdlSession,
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
