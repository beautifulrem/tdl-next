use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::{EngineConfig, EngineHandle, ServeAllowlist, ServeMediaEntry};
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, MtprotoBackend};
use tdl_serve::{
    ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts, start_serve, start_serve_session,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn setup_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app_cfg.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app_cfg).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

fn test_serve_config() -> ServeConfig {
    ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        allow_non_loopback: false,
        auth_mode: ServeAuthMode::GenerateEphemeral,
        ..ServeConfig::default()
    }
}

fn make_entry(
    dialog_id: i64,
    message_id: i32,
    file_name: &str,
    mime_type: &str,
    total_size: u64,
    location: FileLocation,
) -> ServeMediaEntry {
    ServeMediaEntry {
        dialog_id,
        message_id,
        file_name: file_name.to_string(),
        mime_type: mime_type.to_string(),
        total_size,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some(file_name.to_string()),
            mime_type: Some(mime_type.to_string()),
            size: Some(total_size),
            location,
            origin: OriginRef::Unknown,
            message_date: Some(1_700_000_000),
            grouped_id: None,
            caption: None,
        },
    }
}

#[tokio::test]
async fn serve_auth_idor_methods_index_xss_head_and_cache_isolation() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 200,
            access_hash: 200_111,
            title: "Chan 200".into(),
            username: Some("chan200".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2_001_111,
            title: "Chan 2001".into(),
            username: Some("chan2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 9999,
            access_hash: 9_999_111,
            title: "Forbidden".into(),
            username: Some("forbidden".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let data_200 = MockTelegramCluster::deterministic_bytes(32_768, 0x11);
    let data_2001 = MockTelegramCluster::deterministic_bytes(32_768, 0x22);
    let data_sibling = MockTelegramCluster::deterministic_bytes(16_384, 0x33);
    let data_other = MockTelegramCluster::deterministic_bytes(16_384, 0x44);

    let loc_200 = cluster.seed_file(200111, data_200.clone()).await;
    let loc_2001 = cluster.seed_file(20011, data_2001.clone()).await;
    let _loc_sibling = cluster.seed_file(200112, data_sibling).await;
    let _loc_other = cluster.seed_file(999911, data_other).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    // Allow ONLY (200, 111) and (2001, 11); deliberately exclude (2001, 12) and (9999, 11).
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            200,
            111,
            "p200_<script>alert(1)</script>.bin",
            "application/octet-stream",
            data_200.len() as u64,
            loc_200,
        ),
        make_entry(
            2001,
            11,
            "evil\"; filename=\"pwn.exe\r\nX-Inject: 1",
            "text/plain\r\nX-Evil: 1",
            data_2001.len() as u64,
            loc_2001,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    assert!(handle.local_addr().ip().is_loopback());
    let base = handle.base_url();
    assert!(base.starts_with("http://127.0.0.1:"));
    assert!(!base.contains("0.0.0.0"));
    let token = handle.token().as_str().to_string();
    assert!(token.len() >= 16);

    let client = reqwest::Client::new();

    // 1. 401 on all paths when unauthenticated, Basic, wrong token, or query ?token=
    for path in ["/", "/2001/11", "/unknown"] {
        let r1 = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("req");
        assert_eq!(r1.status(), 401);
        assert!(r1.headers().contains_key("www-authenticate"));
        assert_eq!(r1.headers()["cache-control"], "no-store");

        let r2 = client
            .get(format!("{base}{path}"))
            .header("Authorization", "Bearer wrong-token-0000")
            .send()
            .await
            .expect("req");
        assert_eq!(r2.status(), 401);

        let r3 = client
            .get(format!("{base}{path}"))
            .header("Authorization", "Basic dXNlcjpwYXNz")
            .send()
            .await
            .expect("req");
        assert_eq!(r3.status(), 401);

        let r4 = client
            .get(format!("{base}{path}?token={token}"))
            .send()
            .await
            .expect("req");
        assert_eq!(r4.status(), 401);
    }

    // 2. Method enforcement (405 with Allow: GET, HEAD)
    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::DELETE,
    ] {
        let r = client
            .request(method, format!("{base}/2001/11"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("req");
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()["allow"], "GET, HEAD");
    }

    // 3. Index `/` renders links and escapes XSS
    let idx = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("idx");
    assert_eq!(idx.status(), 200);
    let idx_body = idx.text().await.expect("text");
    assert!(idx_body.contains("200/111"));
    assert!(idx_body.contains("2001/11"));
    assert!(!idx_body.contains("<script>"));
    assert!(idx_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let head_idx = client
        .head(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("head idx");
    assert_eq!(head_idx.status(), 200);
    assert!(head_idx.bytes().await.expect("bytes").is_empty());

    // 4. IDOR & path traversal rejection with ZERO dynamic RPCs
    let before_primary_reqs = cluster.dc1_primary.metrics().await.request_log.len();
    for forbidden in ["/2001/12", "/9999/11"] {
        let r = client
            .get(format!("{base}{forbidden}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("idor");
        assert_eq!(r.status(), 403, "expected 403 for {forbidden}");
    }
    for malformed in [
        "/../etc/passwd",
        "/2001/abc",
        "/2001/11/extra",
        "/2001/-1",
        "/2001/0",
        "/+2001/11",
        "/002001/11",
        "/2001/0011",
        "/-0/11",
        "/unknown",
    ] {
        let r = client
            .get(format!("{base}{malformed}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("malformed");
        assert_eq!(r.status(), 404, "expected 404 for {malformed}");
    }
    let after_primary_reqs = cluster.dc1_primary.metrics().await.request_log.len();
    assert_eq!(
        before_primary_reqs, after_primary_reqs,
        "IDOR/malformed routes must issue zero dynamic Telegram RPCs"
    );

    // 5. Cache key isolation (200/111 vs 2001/11) + sanitized headers + HEAD parity
    let r200 = client
        .get(format!("{base}/200/111"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("200/111");
    assert_eq!(r200.status(), 200);
    let b200 = r200.bytes().await.expect("b200");
    assert_eq!(Sha256::digest(&b200), Sha256::digest(&data_200));

    let r2001 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("2001/11");
    assert_eq!(r2001.status(), 200);
    let hdrs = r2001.headers().clone();
    assert!(!hdrs.contains_key("x-inject"));
    assert!(!hdrs.contains_key("x-evil"));
    assert_eq!(hdrs["content-type"], "text/plain");
    let cd = hdrs["content-disposition"].to_str().expect("cd");
    assert!(!cd.contains('\r') && !cd.contains('\n'));
    assert!(!cd.to_ascii_lowercase().contains("x-inject"));
    assert!(cd.to_ascii_lowercase().matches("filename=").count() <= 1);
    let b2001 = r2001.bytes().await.expect("b2001");
    assert_eq!(Sha256::digest(&b2001), Sha256::digest(&data_2001));

    let head_2001 = client
        .head(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("head 2001");
    assert_eq!(head_2001.status(), 200);
    assert_eq!(
        head_2001.headers()["content-length"],
        data_2001.len().to_string()
    );
    assert_eq!(head_2001.headers()["accept-ranges"], "bytes");
    assert!(head_2001.bytes().await.expect("empty").is_empty());

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_rfc9110_ranges_multi_chunk_multipart_if_range_and_zero_byte_file() {
    let cluster = MockTelegramCluster::start().await;
    // 1.5 MiB payload crosses 512 KiB and 1 MiB boundaries (directly proving Go EOF bug is fixed).
    let payload = MockTelegramCluster::deterministic_bytes(1_572_864, 0x5A);
    let loc_big = cluster.seed_file(23001, payload.clone()).await;
    let loc_empty = cluster.seed_file(23002, Vec::new()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            2001,
            11,
            "movie.bin",
            "application/octet-stream",
            payload.len() as u64,
            loc_big,
        ),
        make_entry(
            2001,
            12,
            "empty.bin",
            "application/octet-stream",
            0,
            loc_empty,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();
    let client = reqwest::Client::new();

    // 1. Full GET (> 1 MiB)
    let full = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("full");
    assert_eq!(full.status(), 200);
    assert_eq!(full.headers()["accept-ranges"], "bytes");
    let etag = full.headers()["etag"].to_str().expect("etag").to_string();
    assert!(full.headers().contains_key("last-modified"));
    let full_bytes = full.bytes().await.expect("bytes");
    assert_eq!(Sha256::digest(&full_bytes), Sha256::digest(&payload));

    // 2. Single closed-end byte 0-0
    let r0 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-0")
        .send()
        .await
        .expect("r0");
    assert_eq!(r0.status(), 206);
    assert_eq!(
        r0.headers()["content-range"],
        format!("bytes 0-0/{}", payload.len())
    );
    assert_eq!(r0.bytes().await.expect("b").as_ref(), &payload[0..1]);

    // 3. Closed-end mid-file crossing 512 KiB boundary (Go gotd/contrib failed here with unexpected EOF)
    let r_cross = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=500000-1048575")
        .send()
        .await
        .expect("cross");
    assert_eq!(r_cross.status(), 206);
    assert_eq!(
        r_cross.headers()["content-range"],
        format!("bytes 500000-1048575/{}", payload.len())
    );
    assert_eq!(r_cross.headers()["content-length"], "548576");
    let cross_bytes = r_cross.bytes().await.expect("cross bytes");
    assert_eq!(cross_bytes.as_ref(), &payload[500_000..1_048_576]);

    // 4. Closed-end clamped past EOF
    let start_tail = payload.len() - 100;
    let r_clamp = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", format!("bytes={start_tail}-99999999"))
        .send()
        .await
        .expect("clamp");
    assert_eq!(r_clamp.status(), 206);
    assert_eq!(
        r_clamp.headers()["content-range"],
        format!("bytes {start_tail}-{}/{}", payload.len() - 1, payload.len())
    );
    assert_eq!(
        r_clamp.bytes().await.expect("b").as_ref(),
        &payload[start_tail..]
    );

    // 5. Open-ended and suffix ranges
    let r_open = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", format!("bytes={start_tail}-"))
        .send()
        .await
        .expect("open");
    assert_eq!(r_open.status(), 206);
    assert_eq!(
        r_open.bytes().await.expect("b").as_ref(),
        &payload[start_tail..]
    );

    let r_suf = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=-64")
        .send()
        .await
        .expect("suf");
    assert_eq!(r_suf.status(), 206);
    assert_eq!(
        r_suf.bytes().await.expect("b").as_ref(),
        &payload[payload.len() - 64..]
    );

    // 6. Comma-separated multi-range (`multipart/byteranges`) + HEAD parity (single, multi, 416)
    let head_single = client
        .head(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .send()
        .await
        .expect("head single");
    assert_eq!(head_single.status(), 206);
    assert_eq!(head_single.headers()["content-length"], "4");
    assert_eq!(
        head_single.headers()["content-range"],
        format!("bytes 0-3/{}", payload.len())
    );
    assert!(head_single.bytes().await.expect("empty").is_empty());

    let head_416 = client
        .head(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=99999999-")
        .send()
        .await
        .expect("head 416");
    assert_eq!(head_416.status(), 416);
    assert_eq!(
        head_416.headers()["content-range"],
        format!("bytes */{}", payload.len())
    );

    let head_multi = client
        .head(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3, 10-13")
        .send()
        .await
        .expect("head multi");
    assert_eq!(head_multi.status(), 206);
    let head_multi_len = head_multi.headers()["content-length"]
        .to_str()
        .expect("content-length str")
        .to_string();

    // Excessive multi-range (> 16 default limit) rejected with 416
    let excessive_spec: String = (0..17)
        .map(|i| format!("{}-{}", i * 10, i * 10 + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let r_excess = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", format!("bytes={excessive_spec}"))
        .send()
        .await
        .expect("excessive");
    assert_eq!(r_excess.status(), 416);

    let r_multi = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3, 10-13")
        .send()
        .await
        .expect("multi");
    assert_eq!(r_multi.status(), 206);
    let ct = r_multi.headers()["content-type"]
        .to_str()
        .expect("content-type str")
        .to_string();
    assert!(
        ct.starts_with("multipart/byteranges; boundary="),
        "got {ct}"
    );
    let boundary = ct.split("boundary=").nth(1).expect("boundary");
    let multi_body = r_multi.bytes().await.expect("multi bytes");
    assert_eq!(multi_body.len().to_string(), head_multi_len);
    let expected_multi = [
        format!("--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-3/{}\r\n\r\n", payload.len()).as_bytes(),
        &payload[0..4],
        format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 10-13/{}\r\n\r\n", payload.len()).as_bytes(),
        &payload[10..14],
        format!("\r\n--{boundary}--\r\n").as_bytes(),
    ]
    .concat();
    assert_eq!(multi_body.as_ref(), expected_multi.as_slice());

    // 7. Unknown unit -> 200 OK, If-Range match vs mismatch
    let r_unknown_unit = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "items=0-5")
        .send()
        .await
        .expect("unknown unit");
    assert_eq!(r_unknown_unit.status(), 200);
    assert_eq!(
        r_unknown_unit.bytes().await.expect("b").len(),
        payload.len()
    );

    let r_if_match = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .header("If-Range", &etag)
        .send()
        .await
        .expect("if-range match");
    assert_eq!(r_if_match.status(), 206);

    let r_if_miss = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .header("If-Range", "\"different-etag\"")
        .send()
        .await
        .expect("if-range miss");
    assert_eq!(r_if_miss.status(), 200);

    // 8. 416 unsatisfiable & recovery
    let r_416 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=99999999-")
        .send()
        .await
        .expect("416");
    assert_eq!(r_416.status(), 416);
    assert_eq!(
        r_416.headers()["content-range"],
        format!("bytes */{}", payload.len())
    );
    let r_recover = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .send()
        .await
        .expect("recover");
    assert_eq!(r_recover.status(), 206);
    assert_eq!(r_recover.bytes().await.expect("b").as_ref(), &payload[0..4]);

    // 9. Zero-byte file
    let r_zero_ok = client
        .get(format!("{base}/2001/12"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("zero ok");
    assert_eq!(r_zero_ok.status(), 200);
    assert_eq!(r_zero_ok.headers()["content-length"], "0");
    assert!(r_zero_ok.bytes().await.expect("empty").is_empty());

    let r_zero_416 = client
        .get(format!("{base}/2001/12"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-0")
        .send()
        .await
        .expect("zero 416");
    assert_eq!(r_zero_416.status(), 416);
    assert_eq!(r_zero_416.headers()["content-range"], "bytes */0");

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_fault_injection_refresh_migrate_flood_cdn_and_midstream_abort() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(600_000, 0x7E);
    let stale_ref = vec![1, 2, 3, 4];
    let fresh_ref = vec![5, 6, 7, 8];

    cluster.seed_file(23100, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(200_111),
    };
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Fault Chan".into(),
            username: Some("faultchan".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 21,
            peer_id: 2001,
            grouped_id: None,
            text: "faults".into(),
            file_id: 23100,
            file_name: "faults.bin".into(),
            dc_id: 1,
            file_ref: stale_ref.clone(),
        })
        .await;

    // Truncated master file (declared 600_000 bytes, seeded only 100_000 bytes)
    let trunc_loc = cluster.seed_file(23101, payload[..100_000].to_vec()).await;

    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_ref.clone());
            f.migrate_file_to_dc.insert(23100, 2);
            f.next_flood_wait = Some((1, false));
            f.cdn_redirect_files.insert(23100);
            f.drop_tcp_after_get_file_requests = Some(1);
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![
        ServeMediaEntry {
            dialog_id: 2001,
            message_id: 21,
            file_name: "faults.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: payload.len() as u64,
            mtime: Some(1_700_000_000),
            media: MediaDescriptor {
                file_name: Some("faults.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: FileLocation::Document {
                    dc_id: 1,
                    id: 23100,
                    access_hash: 23100 * 111,
                    file_reference: stale_ref,
                    thumb_size: None,
                },
                origin: OriginRef::Message {
                    peer,
                    message_id: 21,
                },
                message_date: Some(1_700_000_000),
                grouped_id: None,
                caption: None,
            },
        },
        make_entry(
            2001,
            22,
            "truncated.bin",
            "application/octet-stream",
            600_000,
            trunc_loc,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();
    let client = reqwest::Client::new();

    // 1. Recover across FILE_REFERENCE_EXPIRED + FILE_MIGRATE_2 + FLOOD_WAIT_1 + CDN + TCP drop
    let ok = client
        .get(format!("{base}/2001/21"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("fault recovery");
    assert_eq!(ok.status(), 200);
    let body = ok.bytes().await.expect("full body");
    assert_eq!(Sha256::digest(&body), Sha256::digest(&payload));

    // 2. Premature upstream EOF mid-stream must abort HTTP body (never silently succeed with 600_000)
    let bad = client
        .get(format!("{base}/2001/22"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("headers");
    assert_eq!(bad.status(), 200);
    let bad_body_res = bad.bytes().await;
    assert!(
        bad_body_res.is_err(),
        "mid-stream premature EOF must abort HTTP response rather than silent truncation"
    );

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_slowloris_timeout_oversized_headers_client_drop_bounded_cache_and_takeout() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Hardening".into(),
            username: Some("hardening".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let payload = MockTelegramCluster::deterministic_bytes(2_097_152, 0x8C); // 2 MiB (4 x 512 KiB blocks)
    cluster.seed_file(23200, payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 30,
            peer_id: 2001,
            grouped_id: None,
            text: "big takeout".into(),
            file_id: 23200,
            file_name: "big_takeout.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let session = engine
        .prepare_serve_session(
            &["https://t.me/c/2001/30".to_string()],
            true,
            &engine.cancel_token(),
        )
        .await
        .expect("prepare_serve_session");
    let takeout_id = session
        .takeout_lease
        .as_ref()
        .expect("takeout lease active")
        .id();

    let cfg = ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        auth_mode: ServeAuthMode::StoreOrGenerate,
        timeouts: ServeTimeouts {
            header_read_timeout: Duration::from_millis(150),
            chunk_fetch_timeout: Duration::from_secs(10),
            idle_connection_timeout: Duration::from_millis(250),
            shutdown_grace_timeout: Duration::from_secs(2),
        },
        limits: ServeLimits {
            max_header_bytes: 2048,
            max_cache_bytes: 1_048_576, // 1 MiB cache cap < 2 MiB file
            ..ServeLimits::default()
        },
        ..ServeConfig::default()
    };

    let handle = start_serve_session(engine.clone(), session, cfg)
        .await
        .expect("start_serve_session");
    let addr = handle.local_addr();
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();

    // Verify StoreOrGenerate persisted the token in SecretStore
    let stored = engine
        .secrets()
        .load_serve_token(&engine.config().app.namespace)
        .expect("stored token");
    assert_eq!(stored.as_str(), token);

    // 1. Slowloris partial header times out promptly
    let mut slow_sock = TcpStream::connect(addr).await.expect("connect");
    slow_sock
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .expect("write partial");
    let mut buf = [0u8; 64];
    let slow_res = tokio::time::timeout(Duration::from_secs(2), slow_sock.read(&mut buf))
        .await
        .expect("slowloris timeout must fire within 2s");
    assert!(matches!(slow_res, Ok(0) | Err(_)), "expected socket close");

    // 1b. Idle keep-alive connection (after completing one request) closes after idle_connection_timeout
    let mut idle_sock = TcpStream::connect(addr).await.expect("connect idle");
    let head_req =
        format!("HEAD / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n");
    idle_sock
        .write_all(head_req.as_bytes())
        .await
        .expect("write");
    let mut resp_buf = [0u8; 512];
    let n = idle_sock.read(&mut resp_buf).await.expect("read head");
    assert!(n > 0);
    let idle_res = tokio::time::timeout(Duration::from_secs(2), idle_sock.read(&mut buf))
        .await
        .expect("idle timeout must close keep-alive socket within 2s");
    assert!(matches!(idle_res, Ok(0) | Err(_)), "expected idle close");

    // 2. Oversized header rejected with 431
    let client = reqwest::Client::new();
    let r_431 = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .header("X-Pad", "a".repeat(3000))
        .send()
        .await
        .expect("431");
    assert_eq!(r_431.status(), 431);

    // 3. Mid-stream client disconnect does not wedge server
    {
        let mut drop_sock = TcpStream::connect(addr).await.expect("connect");
        let req = format!(
            "GET /2001/30 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        drop_sock.write_all(req.as_bytes()).await.expect("write");
        let mut hdr_buf = [0u8; 256];
        let n = drop_sock.read(&mut hdr_buf).await.expect("read head");
        assert!(n > 0);
        drop(drop_sock);
    }

    // 4. Full 2 MiB download succeeds with bounded cache & active takeout_id
    let full = client
        .get(format!("{base}/2001/30"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("full 2MiB");
    assert_eq!(full.status(), 200);
    let body = full.bytes().await.expect("2MiB bytes");
    assert_eq!(Sha256::digest(&body), Sha256::digest(&payload));

    let media_log = cluster.dc1_media.metrics().await.request_log;
    assert!(
        media_log.iter().any(|r| r.takeout_id == Some(takeout_id.0)),
        "upload.getFile must carry active takeout_id={}",
        takeout_id.0
    );

    // finishTakeoutSession (0x1d2652ee) must NOT have fired before shutdown().
    let pre_finish = cluster
        .dc1_primary
        .metrics()
        .await
        .request_log
        .iter()
        .filter(|r| r.constructor_id == 0x1d26_52ee)
        .count();
    assert_eq!(pre_finish, 0);

    // 5. Graceful shutdown finishes TakeoutLease cleanly
    handle.shutdown().await.expect("shutdown");
    let post_finish = cluster
        .dc1_primary
        .metrics()
        .await
        .request_log
        .iter()
        .filter(|r| r.constructor_id == 0x1d26_52ee)
        .count();
    assert_eq!(
        post_finish, 1,
        "shutdown() must invoke account.finishTakeoutSession once"
    );

    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

async fn read_http_response_head_and_prefix(sock: &mut TcpStream) -> (String, usize, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
            .await
            .expect("timed out reading HTTP response headers")
            .expect("read HTTP response headers");
        assert!(n > 0, "unexpected EOF while reading response headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .expect("Content-Length header present");
    let body_prefix = raw[header_end..].to_vec();
    (head, content_len, body_prefix)
}

#[tokio::test]
async fn serve_idle_timeout_does_not_abort_active_stream_and_closes_idle_keepalive() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0xA1);
    let loc = cluster.seed_file(23300, payload.clone()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![make_entry(
        2001,
        11,
        "slow_upstream.bin",
        "application/octet-stream",
        payload.len() as u64,
        loc,
    )]);

    let cfg = ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        auth_mode: ServeAuthMode::GenerateEphemeral,
        timeouts: ServeTimeouts {
            header_read_timeout: Duration::from_secs(5),
            chunk_fetch_timeout: Duration::from_secs(10),
            idle_connection_timeout: Duration::from_millis(200),
            shutdown_grace_timeout: Duration::from_secs(2),
        },
        limits: ServeLimits {
            max_cache_bytes: 0,
            ..ServeLimits::default()
        },
        ..ServeConfig::default()
    };

    let handle = start_serve(engine.clone(), allowlist, cfg)
        .await
        .expect("start serve");
    let addr = handle.local_addr();
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();

    // 1. Over a keep-alive TCP connection: trigger FLOOD_WAIT(1s) > idle_connection_timeout(200ms).
    //    Active stream MUST complete 200 OK with exact SHA-256, and THEN the idle keep-alive
    //    connection MUST close cleanly after ~200ms of true idle time.
    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((1, false)))
        .await;

    let mut sock = TcpStream::connect(addr).await.expect("connect");
    let req =
        format!("GET /2001/11 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n");
    sock.write_all(req.as_bytes()).await.expect("write req");

    let (head, content_len, mut body) = read_http_response_head_and_prefix(&mut sock).await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head={head}");
    assert_eq!(content_len, payload.len());

    let mut chunk = [0u8; 16_384];
    while body.len() < content_len {
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut chunk))
            .await
            .expect("active stream timed out waiting for body")
            .expect("read body");
        assert!(
            n > 0,
            "active stream aborted prematurely at {} bytes",
            body.len()
        );
        body.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(body.len(), payload.len());
    assert_eq!(Sha256::digest(&body), Sha256::digest(&payload));

    // Now the keep-alive connection is truly idle; idle_connection_timeout (200ms) must close it.
    let mut eof_buf = [0u8; 64];
    let idle_res = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut eof_buf))
        .await
        .expect("idle keep-alive socket must close within 2s");
    assert!(
        matches!(idle_res, Ok(0) | Err(_)),
        "expected keep-alive idle close, got {idle_res:?}"
    );

    // 2. Also verify reqwest client completes 200 OK across FLOOD_WAIT(1s) > 200ms idle timeout.
    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((1, false)))
        .await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("reqwest headers");
    assert_eq!(resp.status(), 200);
    let reqwest_body = resp.bytes().await.expect("reqwest full body");
    assert_eq!(Sha256::digest(&reqwest_body), Sha256::digest(&payload));

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_max_in_flight_requests_serializes_concurrent_streams_and_releases_on_disconnect() {
    let cluster = MockTelegramCluster::start().await;
    let payload1 = MockTelegramCluster::deterministic_bytes(262_144, 0xB1);
    let payload2 = MockTelegramCluster::deterministic_bytes(262_144, 0xB2);
    let loc1 = cluster.seed_file(23401, payload1.clone()).await;
    let loc2 = cluster.seed_file(23402, payload2.clone()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            2001,
            11,
            "first.bin",
            "application/octet-stream",
            payload1.len() as u64,
            loc1,
        ),
        make_entry(
            2001,
            12,
            "second.bin",
            "application/octet-stream",
            payload2.len() as u64,
            loc2,
        ),
    ]);

    let cfg = ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        auth_mode: ServeAuthMode::GenerateEphemeral,
        timeouts: ServeTimeouts {
            header_read_timeout: Duration::from_secs(5),
            chunk_fetch_timeout: Duration::from_secs(10),
            idle_connection_timeout: Duration::from_secs(10),
            shutdown_grace_timeout: Duration::from_secs(2),
        },
        limits: ServeLimits {
            max_concurrent_connections: 16,
            max_in_flight_requests: 1,
            max_cache_bytes: 0,
            ..ServeLimits::default()
        },
        ..ServeConfig::default()
    };

    let handle = start_serve(engine.clone(), allowlist, cfg)
        .await
        .expect("start serve");
    let addr = handle.local_addr();
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();
    let client = reqwest::Client::new();

    // Part A: With max_in_flight_requests = 1 and FLOOD_WAIT(1s) on request 1,
    // request 2 MUST wait until request 1 finishes streaming before starting.
    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((1, false)))
        .await;

    let mut sock1 = TcpStream::connect(addr).await.expect("connect sock1");
    let req1_raw = format!(
        "GET /2001/11 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    sock1
        .write_all(req1_raw.as_bytes())
        .await
        .expect("write req1");
    let (head1, len1, mut body1) = read_http_response_head_and_prefix(&mut sock1).await;
    assert!(head1.starts_with("HTTP/1.1 200 OK\r\n"), "head1={head1}");
    assert_eq!(len1, payload1.len());

    // Request 1 has already returned 200 OK headers and spawned its streaming task, which is now
    // sleeping in FLOOD_WAIT(1s). Request 2 must NOT acquire the in-flight permit yet.
    let client2 = client.clone();
    let url2 = format!("{base}/2001/12");
    let tok2 = token.clone();
    let mut req2_task = tokio::spawn(async move {
        let resp = client2
            .get(&url2)
            .bearer_auth(&tok2)
            .send()
            .await
            .expect("req2 send");
        assert_eq!(resp.status(), 200);
        resp.bytes().await.expect("req2 bytes")
    });

    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut req2_task)
            .await
            .is_err(),
        "second concurrent streaming request must wait for max_in_flight_requests=1 permit"
    );
    assert!(
        body1.len() < len1,
        "request 1 should still be mid-stream during 1s FLOOD_WAIT"
    );

    // Finish reading request 1; once its stream completes, request 2 acquires the permit and finishes.
    let mut buf = [0u8; 16_384];
    while body1.len() < len1 {
        let n = tokio::time::timeout(Duration::from_secs(5), sock1.read(&mut buf))
            .await
            .expect("req1 read timeout")
            .expect("req1 read");
        assert!(n > 0, "unexpected EOF on req1");
        body1.extend_from_slice(&buf[..n]);
    }
    assert_eq!(Sha256::digest(&body1), Sha256::digest(&payload1));

    let body2 = tokio::time::timeout(Duration::from_secs(5), req2_task)
        .await
        .expect("req2 must complete once req1 finishes")
        .expect("req2 join");
    assert_eq!(Sha256::digest(&body2), Sha256::digest(&payload2));

    // Part B: If client 1 disconnects early while its upstream fetch is stalled for 5s,
    // ChannelBodyStream::drop cancels the task and releases the permit promptly (< 2s).
    cluster
        .faults
        .update(|f| f.stall_next_get_file = Some(Duration::from_secs(5)))
        .await;

    let mut drop_sock = TcpStream::connect(addr).await.expect("connect drop_sock");
    drop_sock
        .write_all(req1_raw.as_bytes())
        .await
        .expect("write drop req");
    let (drop_head, _, _) = read_http_response_head_and_prefix(&mut drop_sock).await;
    assert!(drop_head.starts_with("HTTP/1.1 200 OK\r\n"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(drop_sock);

    let after_drop = tokio::time::timeout(
        Duration::from_secs(2),
        client
            .get(format!("{base}/2001/12"))
            .bearer_auth(&token)
            .send(),
    )
    .await
    .expect("permit must be released promptly on client disconnect, not blocked for 5s")
    .expect("after_drop send");
    assert_eq!(after_drop.status(), 200);
    let after_drop_bytes = after_drop.bytes().await.expect("after_drop bytes");
    assert_eq!(Sha256::digest(&after_drop_bytes), Sha256::digest(&payload2));

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_singleflight_coalesces_concurrent_cold_ranges_and_sets_nosniff() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;

    let payload = MockTelegramCluster::deterministic_bytes(524_288, 0xC7);
    let small = MockTelegramCluster::deterministic_bytes(4096, 0xD2);
    let loc1 = cluster.seed_file(23501, payload.clone()).await;
    let loc2 = cluster.seed_file(23502, small.clone()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let long_name = format!("{}.mp4", "x".repeat(350));
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            2001,
            21,
            "video.mp4",
            "video/mp4",
            payload.len() as u64,
            loc1,
        ),
        make_entry(
            2001,
            22,
            &long_name,
            "text / html",
            small.len() as u64,
            loc2,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();
    let client = reqwest::Client::new();

    // 6 concurrent cold-cache Range requests hitting the same 512 KiB block [0, 524288).
    let ranges = [
        (0usize, 65_535usize),
        (0, 131_071),
        (65_536, 262_143),
        (131_072, 393_215),
        (262_144, 524_287),
        (0, 524_287),
    ];
    let mut set = tokio::task::JoinSet::new();
    for (start, end) in ranges {
        let c = client.clone();
        let url = format!("{base}/2001/21");
        let tok = token.clone();
        set.spawn(async move {
            let resp = c
                .get(url)
                .bearer_auth(tok)
                .header("Range", format!("bytes={start}-{end}"))
                .send()
                .await
                .expect("range send");
            assert_eq!(resp.status(), 206);
            assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
            let body = resp.bytes().await.expect("range body");
            (start, end, body)
        });
    }

    while let Some(res) = set.join_next().await {
        let (start, end, body) = res.expect("join");
        assert_eq!(&body[..], &payload[start..=end]);
    }

    let media_offsets = cluster.dc1_media.metrics().await.get_file_offsets;
    assert_eq!(
        media_offsets,
        vec![0],
        "concurrent cold-cache Range requests on block 0 must coalesce into 1 upstream getFile"
    );

    // Verify nosniff across 200 index, 401, 404, 416, plus RFC 9110 MIME fallback & 255B filename cap.
    let r_401 = client.get(format!("{base}/")).send().await.expect("401");
    assert_eq!(r_401.status(), 401);
    assert_eq!(r_401.headers()["x-content-type-options"], "nosniff");

    let r_idx = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("idx");
    assert_eq!(r_idx.status(), 200);
    assert_eq!(r_idx.headers()["x-content-type-options"], "nosniff");

    let r_404 = client
        .get(format!("{base}/unknown"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("404");
    assert_eq!(r_404.status(), 404);
    assert_eq!(r_404.headers()["x-content-type-options"], "nosniff");

    let r_416 = client
        .get(format!("{base}/2001/22"))
        .bearer_auth(&token)
        .header("Range", "bytes=999999-")
        .send()
        .await
        .expect("416");
    assert_eq!(r_416.status(), 416);
    assert_eq!(r_416.headers()["x-content-type-options"], "nosniff");

    let r_meta = client
        .get(format!("{base}/2001/22"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("2001/22");
    assert_eq!(r_meta.status(), 200);
    assert_eq!(r_meta.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        r_meta.headers()["content-type"],
        "application/octet-stream",
        "malformed RFC 9110 media type must fall back to application/octet-stream"
    );
    let cd = r_meta.headers()["content-disposition"]
        .to_str()
        .expect("cd str");
    let fname = cd
        .strip_prefix("attachment; filename=\"")
        .and_then(|s| s.strip_suffix('"'))
        .expect("quoted filename");
    assert!(
        fname.len() <= 255,
        "filename must be <= 255 bytes: {}",
        fname.len()
    );
    assert!(fname.ends_with(".mp4"));

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}
