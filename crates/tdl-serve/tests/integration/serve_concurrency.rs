use std::time::Duration;

use reqwest::Method;
use sha2::{Digest as _, Sha256};
use tdl_engine::ServeAllowlist;
use tdl_serve::{ServeConfig, ServeLimits, ServeTimeouts};
use tdl_testkit::MockTelegramCluster;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{
    TestServer, checked_response, make_entry, read_http_response_head_and_prefix, test_serve_config,
};

#[tokio::test]
async fn serve_max_in_flight_requests_serializes_concurrent_streams_and_releases_on_disconnect() {
    let cluster = MockTelegramCluster::start().await;
    let payload1 = MockTelegramCluster::deterministic_bytes(262_144, 0xB1);
    let payload2 = MockTelegramCluster::deterministic_bytes(262_144, 0xB2);
    let loc1 = cluster.seed_file(23401, payload1.clone()).await;
    let loc2 = cluster.seed_file(23402, payload2.clone()).await;

    let allowlist = ServeAllowlist::new([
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
        ..test_serve_config()
    };

    let server = TestServer::start(cluster, allowlist, cfg).await;
    let addr = server.handle.local_addr();
    let token = server.handle.token().as_str();
    let cluster = &server.cluster;

    // Part A: With max_in_flight_requests = 1 and FLOOD_WAIT(1s) on request 1,
    // request 2 MUST wait until request 1 finishes streaming before starting.
    cluster
        .faults
        .update(|f| f.next_flood_wait = Some((1, false)))
        .await;

    let first = async || {
        let mut socket = TcpStream::connect(addr).await.expect("connect");
        let request = format!(
            "GET /2001/11 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        socket.write_all(request.as_bytes()).await.expect("write");
        let (head, len, body) = read_http_response_head_and_prefix(&mut socket).await;
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head={head}");
        (socket, len, body)
    };
    let second = || server.request(Method::GET, "/2001/12");
    let (mut sock1, len1, mut body1) = first().await;
    assert_eq!(len1, payload1.len());

    // Request 1 has already returned 200 OK headers and spawned its streaming task, which is now
    // sleeping in FLOOD_WAIT(1s). Request 2 must NOT acquire the in-flight permit yet.
    let request = second();
    let mut req2_task = tokio::spawn(async move {
        let resp = request.send().await.expect("req2 send");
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
    let prefix = body1.len();
    body1.resize(len1, 0);
    tokio::time::timeout(
        Duration::from_secs(5),
        sock1.read_exact(&mut body1[prefix..]),
    )
    .await
    .expect("req1 read timeout")
    .expect("req1 read");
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

    let (drop_sock, _, _) = first().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while cluster
            .faults
            .snapshot()
            .await
            .stall_next_get_file
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first request must reach the stalled upstream fetch");
    drop(drop_sock);

    let after_drop = tokio::time::timeout(Duration::from_secs(2), second().send())
        .await
        .expect("permit must be released promptly on client disconnect, not blocked for 5s")
        .expect("after_drop send");
    assert_eq!(after_drop.status(), 200);
    let after_drop_bytes = after_drop.bytes().await.expect("after_drop bytes");
    assert_eq!(Sha256::digest(&after_drop_bytes), Sha256::digest(&payload2));

    server.shutdown().await;
}

#[tokio::test]
async fn serve_singleflight_coalesces_concurrent_cold_ranges_and_sets_nosniff() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;

    let payload = MockTelegramCluster::deterministic_bytes(524_288, 0xC7);
    let loc1 = cluster.seed_file(23501, payload.clone()).await;

    let allowlist = ServeAllowlist::new([make_entry(
        2001,
        21,
        "video.mp4",
        "video/mp4",
        payload.len() as u64,
        loc1,
    )]);

    let server = TestServer::start(cluster, allowlist, test_serve_config()).await;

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
        let range = server
            .request(Method::GET, "/2001/21")
            .header("Range", format!("bytes={start}-{end}"));
        set.spawn(async move {
            let resp = checked_response(range, 206).await;
            let body = resp.bytes().await.expect("range body");
            (start, end, body)
        });
    }

    while let Some(res) = set.join_next().await {
        let (start, end, body) = res.expect("join");
        assert_eq!(&body[..], &payload[start..=end]);
    }

    let media_offsets = server.cluster.dc1_media.metrics().await.get_file_offsets;
    assert_eq!(
        media_offsets,
        vec![0],
        "concurrent cold-cache Range requests on block 0 must coalesce into 1 upstream getFile"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn serve_index_errors_and_media_set_cache_and_file_headers() {
    let cluster = MockTelegramCluster::start().await;
    let small = MockTelegramCluster::deterministic_bytes(4096, 0xD2);
    let loc = cluster.seed_file(23502, small.clone()).await;
    let long_name = format!("{}.mp4", "x".repeat(350));
    let entry = make_entry(2001, 22, &long_name, "text / html", small.len() as u64, loc);
    let server =
        TestServer::start(cluster, ServeAllowlist::new([entry]), test_serve_config()).await;
    let get = |path: &str| server.request(Method::GET, path);
    checked_response(server.client.get(server.handle.base_url()), 401).await;
    checked_response(get("/unknown"), 404).await;
    checked_response(get("/2001/22").header("Range", "bytes=999999-"), 416).await;

    let r_idx = checked_response(get("/"), 200).await;
    let idx_len = r_idx.headers()["content-length"].clone();
    assert_eq!(
        r_idx.bytes().await.expect("index body").len().to_string(),
        idx_len.to_str().expect("content-length")
    );

    let r_meta = checked_response(get("/2001/22"), 200).await;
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
    assert_eq!(r_meta.bytes().await.expect("metadata response body"), small);

    server.shutdown().await;
}
