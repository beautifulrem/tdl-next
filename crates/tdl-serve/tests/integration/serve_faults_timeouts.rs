use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::{ServeAllowlist, ServeMediaEntry};
use tdl_protocol::FileLocation;
use tdl_serve::{
    ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts, start_serve, start_serve_session,
};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{
    make_entry, read_http_response_head_and_prefix, setup_engine, test_serve_config,
};

#[tokio::test]
async fn stopped_engine_cannot_start_a_prepared_serve_session() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let session = tdl_engine::ServeSession::from_allowlist(&engine, ServeAllowlist::new([]))
        .await
        .expect("prepared session");
    let cfg = ServeConfig {
        auth_mode: ServeAuthMode::StoreOrGenerate,
        ..test_serve_config()
    };
    engine.clone().shutdown().await.expect("shutdown");
    let result = start_serve_session(engine.clone(), session, cfg).await;
    assert!(matches!(
        result,
        Err(tdl_serve::ServeError::Engine(
            tdl_engine::EngineError::Canceled
        ))
    ));
    assert!(
        engine
            .secrets()
            .load_serve_token(&engine.config().app.namespace)
            .is_err()
    );
    backend.shutdown().await;
}

#[tokio::test]
async fn shutdown_interrupts_serve_startup_waiting_for_the_store() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let session = tdl_engine::ServeSession::from_allowlist(&engine, ServeAllowlist::new([]))
        .await
        .expect("prepared session");
    let guard = tdl_storage::open_secure_rw(&engine.config().app.data_dir.join("vault.lock"))
        .expect("lock file");
    guard.try_lock().expect("hold store");
    let cfg = ServeConfig {
        auth_mode: ServeAuthMode::StoreOrGenerate,
        ..test_serve_config()
    };
    let mut start = Box::pin(start_serve_session(engine.clone(), session, cfg));
    tokio::select! {
        biased;
        _ = &mut start => panic!("startup finished while the store was locked"),
        () = std::future::ready(()) => {}
    }
    engine.clone().shutdown().await.expect("shutdown");
    let result = tokio::time::timeout(Duration::from_secs(3), start).await;
    drop(guard);
    assert!(matches!(
        result.expect("startup canceled"),
        Err(tdl_serve::ServeError::Engine(
            tdl_engine::EngineError::Canceled
        ))
    ));
    assert!(
        engine
            .secrets()
            .load_serve_token(&engine.config().app.namespace)
            .is_err()
    );
    backend.shutdown().await;
}

#[tokio::test]
async fn serving_requires_the_engine_that_locked_the_session() {
    use tdl_core::Namespace;
    use tdl_engine::{EngineHandle, ServeSession};
    use tdl_serve::ServeError;

    let cluster = MockTelegramCluster::start().await;
    let (_tmp, owner, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut cfg = owner.config().clone();
    cfg.app.namespace = Namespace::new("other").expect("namespace");
    let other = EngineHandle::open(
        cfg,
        owner.storage().clone(),
        owner.secrets().clone(),
        backend.clone(),
        backend.clone(),
    )
    .await
    .expect("shared store");
    let session = || ServeSession::from_allowlist(&owner, ServeAllowlist::new([]));
    let other_config = ServeConfig {
        namespace: other.config().app.namespace.clone(),
        auth_mode: ServeAuthMode::StoreOrGenerate,
        ..test_serve_config()
    };
    let wrong_engine = start_serve_session(
        other.clone(),
        session().await.expect("session"),
        other_config.clone(),
    )
    .await;
    assert!(matches!(wrong_engine, Err(ServeError::InvalidConfig(_))));
    let wrong_token = start_serve_session(
        owner.clone(),
        session().await.expect("session"),
        other_config,
    )
    .await;
    assert!(matches!(wrong_token, Err(ServeError::InvalidConfig(_))));
    assert!(
        owner
            .secrets()
            .load_serve_token(&other.config().app.namespace)
            .is_err()
    );

    let handle = start_serve_session(
        owner.clone(),
        session().await.expect("session"),
        test_serve_config(),
    )
    .await
    .expect("matching engine clone");
    assert!(matches!(
        owner.logout(None).await,
        Err(tdl_engine::EngineError::InvalidInput(_))
    ));
    handle.shutdown().await.expect("server shutdown");
    assert!(matches!(
        owner.logout(None).await,
        Err(tdl_engine::EngineError::NotFound(_))
    ));
    other.shutdown().await.expect("other shutdown");
    owner.shutdown().await.expect("owner shutdown");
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
    let client = crate::common::http_client();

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
            idle_connection_timeout: Duration::from_millis(650),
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
    idle_sock
        .write_all(head_req.as_bytes())
        .await
        .expect("write");
    let mut resp_buf = [0u8; 512];
    let n = idle_sock.read(&mut resp_buf).await.expect("read head");
    assert!(
        std::str::from_utf8(&resp_buf[..n])
            .expect("utf8 head1")
            .starts_with("HTTP/1.1 200")
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let idle_started = std::time::Instant::now();
    idle_sock
        .write_all(head_req.as_bytes())
        .await
        .expect("write second head after header_read_timeout");
    let n2 = idle_sock
        .read(&mut resp_buf)
        .await
        .expect("read second head on reused keep-alive socket");
    assert!(
        n2 > 0
            && std::str::from_utf8(&resp_buf[..n2])
                .expect("utf8 head2")
                .starts_with("HTTP/1.1 200"),
        "keep-alive connection must remain open past header_read_timeout"
    );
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
    slow_ka
        .write_all(head_req.as_bytes())
        .await
        .expect("write ka req1");
    let n_ka = slow_ka.read(&mut resp_buf).await.expect("read ka resp1");
    assert!(n_ka > 0);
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
    let n_pipe = pipe_sock.read(&mut resp_buf).await.expect("read resp1");
    assert!(
        n_pipe > 0
            && std::str::from_utf8(&resp_buf[..n_pipe])
                .expect("utf8 pipe resp1")
                .starts_with("HTTP/1.1 401")
    );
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
    let n_ows = ows_sock.read(&mut resp_buf).await.expect("read ows 431");
    assert!(
        std::str::from_utf8(&resp_buf[..n_ows])
            .expect("utf8 ows")
            .starts_with("HTTP/1.1 431"),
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

#[tokio::test]
async fn serve_shutdown_grace_bounds_a_slow_client() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024 * 1024, 0xB2);
    let loc = cluster.seed_file(23400, payload.clone()).await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![make_entry(
        2001,
        11,
        "slow_client.bin",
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
            idle_connection_timeout: Duration::from_secs(5),
            shutdown_grace_timeout: Duration::from_millis(200),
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
    let client = crate::common::http_client();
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
