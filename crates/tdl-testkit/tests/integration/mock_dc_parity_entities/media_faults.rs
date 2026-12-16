use super::*;
use crate::common::loc_file_ref;

#[tokio::test]
async fn seed_file_with_options_cdn_corrupt_hash() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(131_072 + 4096, 0x77);
    let loc_bad = cluster
        .seed_file_with_options(
            40_302,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(1),
                cdn_enabled: true,
                cdn_corrupt_hash: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;

    let backend = connect(&cluster).await;
    let lease = backend.acquire_lane(1).await.expect("lease");
    let err = backend
        .get_file_chunk(&lease, &loc_bad, 0, 131_072, false, true, None)
        .await
        .expect_err("expected CdnRedirect");
    let ProtocolError::CdnRedirect(redirect) = err else {
        panic!("expected CdnRedirect, got {err:?}");
    };
    let expected_hash: [u8; 32] = digest(&SHA256, &payload[..131_072])
        .as_ref()
        .try_into()
        .expect("sha256");
    assert_ne!(redirect.file_hashes[0].hash, expected_hash);

    backend.shutdown().await;
}

#[tokio::test]
async fn generic_fault_remaining_gt1_and_infinite_do_not_duplicate_then_rules() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(8 * 1024, 0x21);
    let loc = cluster.seed_file(77_002, payload.clone()).await;

    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                dc_id: Some(1),
                file_id: Some(77_002),
                remaining: Some(2),
                code: 0,
                message: "pass_twice".to_string(),
                then_rules: vec![GenericFaultRule {
                    dc_id: Some(1),
                    file_id: Some(77_002),
                    message: "FLOOD_WAIT_9".to_string(),
                    ..GenericFaultRule::new("upload.getFile", GenericFaultAction::RpcError)
                }],
                ..GenericFaultRule::new("upload.getFile", GenericFaultAction::Pass)
            });
        })
        .await;

    let backend = connect(&cluster).await;
    let lease = backend.acquire_lane(1).await.expect("lease");

    // 1st and 2nd hits pass without enqueuing FLOOD_WAIT_9 yet.
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("1st pass")
            .bytes,
        payload
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("2nd pass")
            .bytes,
        payload
    );

    // 3rd hit triggers FLOOD_WAIT_9 once; 4th hit succeeds (not duplicated!).
    let err = backend
        .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
        .await
        .expect_err("3rd hits FLOOD_WAIT_9 once");
    assert_eq!(
        err,
        ProtocolError::FloodWait {
            seconds: 9,
            premium: false
        }
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("4th succeeds without duplicate")
            .bytes,
        payload
    );

    // Also verify infinite rule (remaining: None) enqueues then_rules at most once on 1st hit.
    cluster.faults.clear_rules(true).await;
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                remaining: None,
                code: 0,
                message: "inf_pass".to_string(),
                then_rules: vec![GenericFaultRule {
                    message: "FLOOD_WAIT_3".to_string(),
                    ..GenericFaultRule::new("upload.getFile", GenericFaultAction::RpcError)
                }],
                ..GenericFaultRule::new("help.getConfig", GenericFaultAction::Pass)
            });
        })
        .await;

    let _ = backend.refresh_dc_config().await.expect("getConfig 1");
    let _ = backend.refresh_dc_config().await.expect("getConfig 2");
    let err_inf = backend
        .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
        .await
        .expect_err("one FLOOD_WAIT_3 from infinite rule");
    assert_eq!(
        err_inf,
        ProtocolError::FloodWait {
            seconds: 3,
            premium: false
        }
    );
    assert_eq!(
        backend
            .get_file_chunk(&lease, &loc, 0, 8192, false, false, None)
            .await
            .expect("2nd getFile succeeds (not duplicated)")
            .bytes,
        payload
    );

    backend.shutdown().await;
}

#[tokio::test]
async fn mock_media_locations_round_trip_large_file_ids() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let backend = connect(&cluster).await;
    let peer = PeerRefData {
        kind: PeerIdKind::Channel,
        id: 2001,
        access_hash: Some(222_233_334_444),
    };
    for (id, file_id, is_photo) in [
        (11, 1_000_000_000_000_000_000, false),
        (12, i64::MAX, true),
        (13, i64::MIN, false),
    ] {
        let seeded = cluster.seed_file(file_id, vec![1]).await;
        let FileLocation::Document { access_hash, .. } = seeded else {
            panic!("expected seeded document");
        };
        assert_eq!(access_hash, file_id.wrapping_mul(111));
        cluster
            .seed_message_rich(
                MockMessageSpec::new(peer.id, id, String::new()).with_file(file_id, "large.bin"),
                MockMessageExtras {
                    is_photo,
                    ..Default::default()
                },
            )
            .await;
        let messages = backend
            .get_messages(&peer, &[id])
            .await
            .expect("get messages");
        let media = messages[0].media.as_ref().expect("media");
        let (received, hash) = match &media.location {
            FileLocation::Photo {
                id, access_hash, ..
            } if is_photo => (*id, *access_hash),
            FileLocation::Document {
                id, access_hash, ..
            } if !is_photo => (*id, *access_hash),
            _ => panic!("incorrect media type"),
        };
        assert_eq!((received, hash), (file_id, access_hash));
    }
    backend.shutdown().await;
}

#[tokio::test]
async fn mock_file_ref_expired_persists_until_get_file_rejects_and_legacy_chat_noforwards() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024, 0x61);
    let ref_v1 = b"ref_v1".to_vec();
    let ref_v2 = b"ref_v2".to_vec();

    cluster
        .seed_channel(MockChannelSpec::broadcast(
            910,
            9100,
            "Ref Chan",
            Some("refchan910"),
        ))
        .await;
    let loc_v1 = cluster
        .seed_file_with_options(
            91_001,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(1),
                file_ref: Some(ref_v1.clone()),
                refreshed_ref: Some(ref_v2.clone()),
                ref_expired: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;
    cluster
        .seed_message(MockMessageSpec::new(910, 1, "expired ref file").with_file(91_001, "exp.bin"))
        .await;

    // Seed legacy group chat with noforwards: true
    cluster
        .seed_chat(MockChatSpec {
            id: 920,
            title: "Restricted Legacy Chat".to_string(),
            noforwards: true,
            photo_id: None,
        })
        .await;

    let backend = connect(&cluster).await;

    let chan_peer = PeerRefData {
        id: 910,
        kind: PeerIdKind::Channel,
        access_hash: Some(9100),
    };

    // Initial get_history must still expose ref_v1 (NOT prematurely cleared before getFile rejects).
    let hist = backend
        .get_history(&chan_peer, HistoryQuery::default())
        .await
        .expect("initial history");
    assert_eq!(hist.len(), 1);
    let media = hist[0].media.as_ref().expect("media");
    assert_eq!(loc_file_ref(&media.location), ref_v1.as_slice());

    let lease = backend.acquire_lane(1).await.expect("lease");
    let err = backend
        .get_file_chunk(&lease, &loc_v1, 0, 16_384, false, false, None)
        .await
        .expect_err("first getFile must reject with FILE_REFERENCE_EXPIRED");
    assert_eq!(err, ProtocolError::FileReferenceExpired);

    // After getFile rejected, refreshing returns ref_v2 and download succeeds.
    let refreshed = backend
        .refresh_file_reference(&OriginRef::Message {
            peer: chan_peer.clone(),
            message_id: 1,
        })
        .await
        .expect("refresh after getFile");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(loc_file_ref(&refreshed[0].location), ref_v2.as_slice());
    let chunk = backend
        .get_file_chunk(
            &lease,
            &refreshed[0].location,
            0,
            16_384,
            false,
            false,
            None,
        )
        .await
        .expect("download with ref_v2");
    assert_eq!(chunk.bytes, payload);

    // Legacy chat noforwards blocks forwardMessages.
    let fwd_err = backend
        .forward_messages(ForwardRequest {
            from: PeerRefData {
                id: 920,
                kind: PeerIdKind::Chat,
                access_hash: None,
            },
            to: chan_peer,
            message_ids: vec![1],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: None,
        })
        .await
        .expect_err("legacy chat noforwards must block forward");
    assert_eq!(fwd_err, ProtocolError::ForwardsRestricted);

    backend.shutdown().await;
}
