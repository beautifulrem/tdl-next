use super::*;

#[tokio::test]
async fn serve_slowloris_timeout_oversized_headers_client_drop_bounded_cache_and_takeout() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Hardening",
            Some("hardening"),
        ))
        .await;

    let payload = MockTelegramCluster::deterministic_bytes(2_097_152, 0x8C); // 2 MiB (4 x 512 KiB blocks)
    cluster.seed_file(23200, payload.clone()).await;
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 30, "big takeout").with_file(23200, "big_takeout.bin"),
        )
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster).await;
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
        auth_mode: ServeAuthMode::StoreOrGenerate,
        timeouts: ServeTimeouts {
            header_read_timeout: Duration::from_millis(150),
            chunk_fetch_timeout: Duration::from_secs(10),
            idle_connection_timeout: Duration::from_millis(650),
            shutdown_grace_timeout: Duration::from_secs(2),
        },
        limits: ServeLimits {
            max_header_bytes: 2048,
            max_cache_bytes: 1_048_576, // 1 MiB cache cap < 2 MiB file
            ..ServeLimits::default()
        },
        ..test_serve_config()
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

    assert_connection_deadlines(addr, &token).await;

    // 2. Oversized header, OWS-padded header, and oversized URI rejected with wire-level 431
    let client = crate::common::http_client();
    let r_431 = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .header("X-Pad", "a".repeat(3000))
        .send()
        .await
        .expect("431");
    assert_eq!(r_431.status(), 431);

    let mut ows_sock = TcpStream::connect(addr).await.expect("connect ows");
    let ows_req = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nX-Pad: {}a\r\n\r\n",
        " ".repeat(2500)
    );
    ows_sock
        .write_all(ows_req.as_bytes())
        .await
        .expect("write ows header");
    let mut status = [0; 12];
    tokio::time::timeout(Duration::from_secs(2), ows_sock.read_exact(&mut status))
        .await
        .expect("timed out waiting for 431")
        .expect("read ows 431");
    assert_eq!(
        &status, b"HTTP/1.1 431",
        "OWS-padded wire header > max_header_bytes must return 431"
    );

    let r_431_uri = client
        .get(format!("{base}/{}", "a".repeat(2500)))
        .bearer_auth(&token)
        .send()
        .await
        .expect("431 uri");
    assert_eq!(r_431_uri.status(), 431);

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
    let finishes = async || {
        cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count()
    };
    assert_eq!(finishes().await, 0);
    handle.shutdown().await.expect("shutdown");
    assert_eq!(
        finishes().await,
        1,
        "shutdown() must invoke account.finishTakeoutSession once"
    );

    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

async fn assert_connection_deadlines(addr: SocketAddr, token: &str) {
    // 1. Slowloris partial header times out at header_read_timeout (150ms), before idle timeout (650ms)
    let slow_started = std::time::Instant::now();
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
    assert!(
        slow_started.elapsed() < Duration::from_millis(450),
        "slowloris closed too late ({:?}); expected header_read_timeout (~150ms)",
        slow_started.elapsed()
    );

    // 1b. Idle keep-alive connection survives past header_read_timeout (150ms), serves a
    //     second request, and closes at 1x idle_connection_timeout (~650ms, not 2x).
    let mut idle_sock = TcpStream::connect(addr).await.expect("connect idle");
    let head_req =
        format!("HEAD / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n");
    let head_ok = async |sock: &mut TcpStream| {
        sock.write_all(head_req.as_bytes())
            .await
            .expect("write HEAD");
        let (head, _, body) = read_http_response_head_and_prefix(sock).await;
        assert!(head.starts_with("HTTP/1.1 200"), "head={head}");
        assert!(body.is_empty());
    };
    head_ok(&mut idle_sock).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let idle_started = std::time::Instant::now();
    head_ok(&mut idle_sock).await;
    let idle_res = tokio::time::timeout(Duration::from_secs(2), idle_sock.read(&mut buf))
        .await
        .expect("idle timeout must close keep-alive socket within 2s");
    assert!(matches!(idle_res, Ok(0) | Err(_)), "expected idle close");
    let idle_elapsed = idle_started.elapsed();
    assert!(
        idle_elapsed >= Duration::from_millis(550) && idle_elapsed < Duration::from_millis(1050),
        "keep-alive closed at {:?}; expected 1x idle_connection_timeout (~650ms, not 2x)",
        idle_elapsed
    );

    // 1c. Slowloris partial second request on a reused keep-alive connection closes at
    //     header_read_timeout (150ms), not idle_connection_timeout (650ms).
    let mut slow_ka = TcpStream::connect(addr).await.expect("connect slow ka");
    head_ok(&mut slow_ka).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ka_slow_started = std::time::Instant::now();
    slow_ka
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .expect("write partial ka req2");
    let ka_slow_res = tokio::time::timeout(Duration::from_secs(2), slow_ka.read(&mut buf))
        .await
        .expect("keep-alive slowloris must time out within 2s");
    assert!(
        matches!(ka_slow_res, Ok(0) | Err(_)),
        "expected slowloris keep-alive close"
    );
    assert!(
        ka_slow_started.elapsed() < Duration::from_millis(450),
        "keep-alive slowloris closed too late ({:?}); expected header_read_timeout (~150ms)",
        ka_slow_started.elapsed()
    );

    // 1d. Pipelined Request 1 + partial Request 2 in one TCP write closes at header_read_timeout
    //     (150ms), not idle_connection_timeout (650ms).
    let mut pipe_sock = TcpStream::connect(addr).await.expect("connect pipelined");
    let pipe_started = std::time::Instant::now();
    pipe_sock
        .write_all(
            b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nGET / HTTP/1.1\r\nHost: localhost\r\n",
        )
        .await
        .expect("write pipelined req1 + partial req2");
    let (head, len, mut body) = read_http_response_head_and_prefix(&mut pipe_sock).await;
    assert!(head.starts_with("HTTP/1.1 401"), "head={head}");
    // Drain the full first response even when TCP splits the body from its headers.
    let expected = b"unauthorized\n";
    assert_eq!(len, expected.len());
    let prefix = body.len();
    body.resize(len, 0);
    tokio::time::timeout(
        Duration::from_secs(2),
        pipe_sock.read_exact(&mut body[prefix..]),
    )
    .await
    .expect("timed out waiting for first body")
    .expect("first body");
    assert_eq!(body, expected);
    let pipe_close = tokio::time::timeout(Duration::from_secs(2), pipe_sock.read(&mut buf))
        .await
        .expect("pipelined partial request must time out within 2s");
    assert!(
        matches!(pipe_close, Ok(0) | Err(_)),
        "expected pipelined slowloris close"
    );
    assert!(
        pipe_started.elapsed() < Duration::from_millis(450),
        "pipelined partial request closed too late ({:?}); expected header_read_timeout (~150ms)",
        pipe_started.elapsed()
    );
}

fn uncached_stream_config() -> ServeConfig {
    ServeConfig {
        timeouts: ServeTimeouts {
            header_read_timeout: Duration::from_secs(5),
            chunk_fetch_timeout: Duration::from_secs(10),
            idle_connection_timeout: Duration::from_secs(5),
            shutdown_grace_timeout: Duration::from_secs(2),
        },
        limits: ServeLimits {
            max_cache_bytes: 0,
            ..ServeLimits::default()
        },
        ..test_serve_config()
    }
}

#[tokio::test]
async fn serve_shutdown_grace_bounds_a_slow_client() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024 * 1024, 0xB2);
    let size = payload.len() as u64;
    let loc = cluster.seed_file(23400, payload).await;
    let (_tmp, engine, backend) = setup_engine(&cluster).await;
    let allowlist = ServeAllowlist::new([make_entry(
        2001,
        11,
        "slow_client.bin",
        "application/octet-stream",
        size,
        loc,
    )]);
    let mut cfg = uncached_stream_config();
    cfg.timeouts.shutdown_grace_timeout = Duration::from_millis(200);
    let handle = start_serve(engine.clone(), allowlist, cfg)
        .await
        .expect("start serve");
    let addr = handle.local_addr();
    let token = handle.token().as_str().to_string();
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    let req =
        format!("GET /2001/11 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n");
    sock.write_all(req.as_bytes()).await.expect("write request");
    let (head, _, _) = read_http_response_head_and_prefix(&mut sock).await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head={head}");

    let started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown must not wait for a slow client")
        .expect("shutdown");
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(sock);
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_idle_timeout_does_not_abort_active_stream_and_closes_idle_keepalive() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0xA1);
    let loc = cluster.seed_file(23300, payload.clone()).await;

    let allowlist = ServeAllowlist::new([make_entry(
        2001,
        11,
        "slow_upstream.bin",
        "application/octet-stream",
        payload.len() as u64,
        loc,
    )]);

    let mut cfg = uncached_stream_config();
    cfg.timeouts.idle_connection_timeout = Duration::from_millis(200);
    let server = TestServer::start(cluster, allowlist, cfg).await;
    let addr = server.handle.local_addr();
    let token = server.handle.token().as_str();

    // 1. Over a keep-alive TCP connection: trigger FLOOD_WAIT(1s) > idle_connection_timeout(200ms).
    //    Active stream MUST complete 200 OK with exact SHA-256, and THEN the idle keep-alive
    //    connection MUST close cleanly after ~200ms of true idle time.
    server
        .cluster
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
    server
        .cluster
        .faults
        .update(|f| f.next_flood_wait = Some((1, false)))
        .await;
    let resp = checked_response(server.request(reqwest::Method::GET, "/2001/11"), 200).await;
    let reqwest_body = resp.bytes().await.expect("reqwest full body");
    assert_eq!(Sha256::digest(&reqwest_body), Sha256::digest(&payload));

    server.shutdown().await;
}
