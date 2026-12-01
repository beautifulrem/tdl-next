use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::AppConfig;
use tdl_engine::ServeAllowlist;
use tdl_serve::{ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts, start_serve};
use tdl_testkit::MockTelegramCluster;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{
    make_entry, read_http_response_head_and_prefix, setup_engine, test_serve_config,
};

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
    let client = crate::common::http_client();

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
    let client = crate::common::http_client();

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

    // Verify nosniff and no-store across 200 index, 401, 404, 416, plus RFC 9110 MIME
    // fallback & 255B filename cap.
    let r_401 = client.get(format!("{base}/")).send().await.expect("401");
    assert_eq!(r_401.status(), 401);
    assert_eq!(r_401.headers()["x-content-type-options"], "nosniff");
    assert_eq!(r_401.headers()["cache-control"], "no-store");

    let r_idx = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("idx");
    assert_eq!(r_idx.status(), 200);
    assert_eq!(r_idx.headers()["x-content-type-options"], "nosniff");
    assert_eq!(r_idx.headers()["cache-control"], "private, no-store");
    let idx_len = r_idx.headers()["content-length"].clone();
    assert_eq!(
        r_idx.bytes().await.expect("index body").len().to_string(),
        idx_len.to_str().expect("content-length")
    );

    let r_404 = client
        .get(format!("{base}/unknown"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("404");
    assert_eq!(r_404.status(), 404);
    assert_eq!(r_404.headers()["x-content-type-options"], "nosniff");
    assert_eq!(r_404.headers()["cache-control"], "private, no-store");

    let r_416 = client
        .get(format!("{base}/2001/22"))
        .bearer_auth(&token)
        .header("Range", "bytes=999999-")
        .send()
        .await
        .expect("416");
    assert_eq!(r_416.status(), 416);
    assert_eq!(r_416.headers()["x-content-type-options"], "nosniff");
    assert_eq!(r_416.headers()["cache-control"], "private, no-store");

    let r_meta = client
        .get(format!("{base}/2001/22"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("2001/22");
    assert_eq!(r_meta.status(), 200);
    assert_eq!(r_meta.headers()["x-content-type-options"], "nosniff");
    assert_eq!(r_meta.headers()["cache-control"], "private, no-store");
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
