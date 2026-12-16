use std::net::SocketAddr;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::ServeAllowlist;
use tdl_serve::{
    ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts, start_serve, start_serve_session,
};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{
    TestServer, checked_response, make_entry, read_http_response_head_and_prefix, setup_engine,
    test_serve_config,
};

#[tokio::test]
async fn stopped_engine_cannot_start_a_prepared_serve_session() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster).await;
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
    let (_tmp, engine, backend) = setup_engine(&cluster).await;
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
    let (_tmp, owner, backend) = setup_engine(&cluster).await;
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

    let loc = cluster.seed_file(23100, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref).await;
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(200_111),
    };
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Fault Chan",
            Some("faultchan"),
        ))
        .await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 21, "faults").with_file(23100, "faults.bin"))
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

    let mut file = make_entry(
        2001,
        21,
        "faults.bin",
        "application/octet-stream",
        payload.len() as u64,
        loc.with_file_reference(stale_ref),
    );
    file.media.origin = OriginRef::Message {
        peer,
        message_id: 21,
    };
    let allowlist = ServeAllowlist::new([
        file,
        make_entry(
            2001,
            22,
            "truncated.bin",
            "application/octet-stream",
            600_000,
            trunc_loc,
        ),
    ]);

    let server = TestServer::start(cluster, allowlist, test_serve_config()).await;

    // 1. Recover across FILE_REFERENCE_EXPIRED + FILE_MIGRATE_2 + FLOOD_WAIT_1 + CDN + TCP drop
    let ok = checked_response(server.request(reqwest::Method::GET, "/2001/21"), 200).await;
    let body = ok.bytes().await.expect("full body");
    assert_eq!(Sha256::digest(&body), Sha256::digest(&payload));

    // 2. Premature upstream EOF mid-stream must abort HTTP body (never silently succeed with 600_000)
    let bad = checked_response(server.request(reqwest::Method::GET, "/2001/22"), 200).await;
    let bad_body_res = bad.bytes().await;
    assert!(
        bad_body_res.is_err(),
        "mid-stream premature EOF must abort HTTP response rather than silent truncation"
    );

    server.shutdown().await;
}

mod timeouts;
