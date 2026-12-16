use super::*;

#[tokio::test]
async fn forward_and_upload_retry_on_flood_wait_and_bound_persistent_flood() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            4101,
            410_111,
            "Flood Src",
            Some("floodsrc"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            4102,
            410_222,
            "Flood Dst",
            Some("flooddst"),
        ))
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(4096, 0x55);
    cluster.seed_file(9101, payload).await;
    cluster
        .seed_message(MockMessageSpec::new(4101, 11, "flood test msg").with_file(9101, "flood.bin"))
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();

    // 1. Transient FLOOD_WAIT_1 on forward_messages recovers and emits RateLimitWait
    cluster
        .faults
        .update(|f| f.next_forward_flood_waits = vec![(1, false)])
        .await;
    let fwd_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("transient flood_wait on forward must recover");
    assert_eq!(fwd_res.forwarded_count, 1);

    let mut saw_rate_limit_event = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, EngineEvent::RateLimitWait { .. }) {
            saw_rate_limit_event = true;
        }
    }
    assert!(
        saw_rate_limit_event,
        "expected EngineEvent::RateLimitWait on forward FloodWait"
    );

    // 2. Transient FLOOD_WAIT_1 followed by DROP_AUTHOR_FORBIDDEN still falls back to Clone
    cluster.clear_sent_records().await;
    cluster
        .faults
        .update(|f| {
            f.next_forward_flood_waits = vec![(1, false)];
            f.drop_author_forbidden = true;
        })
        .await;
    let fallback_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                drop_author: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("flood_wait + drop_author_forbidden must fall back to clone");
    assert_eq!(fallback_res.cloned_count, 1);
    cluster
        .faults
        .update(|f| f.drop_author_forbidden = false)
        .await;

    // 3. Transient FLOOD_WAIT_1 on upload send_media recovers cleanly
    let up_file = tmp.path().join("flood_upload.txt");
    std::fs::write(&up_file, b"upload after flood wait").expect("write upload file");
    cluster
        .faults
        .update(|f| f.next_send_media_flood_waits = vec![(1, false)])
        .await;
    let up_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file],
                chat: Some("flooddst".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("transient flood_wait on upload send_media must recover");
    assert_eq!(up_res.uploaded.len(), 1);

    // 4. Persistent FloodWait exceeding max_chunk_retries.max(3) aborts with EngineError::RateLimited
    let max_retries = engine.config().max_chunk_retries.max(3) as usize;
    cluster
        .faults
        .update(|f| f.next_forward_flood_waits = vec![(1, false); max_retries + 1])
        .await;
    let err = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("persistent flood_wait must fail once retry bound is exceeded");
    assert!(
        matches!(
            err,
            EngineError::RateLimited {
                seconds: 1,
                premium: false
            }
        ),
        "expected RateLimited, got {err:?}"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_retries_on_peer_slowmode_wait_and_emits_rate_limit_event() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();

    cluster
        .faults
        .update(|f| f.next_slowmode_wait = Some(1))
        .await;
    let payload = tmp.path().join("slowmode.bin");
    std::fs::write(&payload, b"slowmode payload").expect("write");

    let res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![payload],
                chat: Some("testchannel".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload should wait out slowmode and succeed");
    assert_eq!(res.uploaded.len(), 1);
    assert_eq!(cluster.sent_records().await.len(), 1);

    let mut saw_slowmode = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            tdl_engine::EngineEvent::RateLimitWait {
                kind: tdl_engine::RateLimitKind::SlowmodeWait,
                peer_id: Some(_),
                ..
            }
        ) {
            saw_slowmode = true;
            break;
        }
    }
    assert!(
        saw_slowmode,
        "expected RateLimitWait(SlowmodeWait) event with target peer_id"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
