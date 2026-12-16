use std::sync::Arc;

use crate::common::{download_request, setup_engine, setup_engine_with_session};
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData};
use tdl_engine::{EngineError, KernelDownloadRequest};
use tdl_protocol::TdlSession;
use tdl_testkit::{MockChannelSpec, MockFileSeedOptions, MockMessageSpec, MockTelegramCluster};

#[tokio::test]
async fn foreign_dc_cdn_routes_hashes_via_media_lane_and_caches_ranges() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "CDN Foreign DC",
            Some("cdnforeign2001"),
        ))
        .await;

    // 2 MiB = 4 x 512 KiB chunks (16 x 128 KiB hash blocks) on foreign DC 2 with CDN redirect.
    // Cap initial CdnRedirect hashes to 8 blocks ([0, 1 MiB)) so chunk 2 (offset 1_048_576)
    // must invoke GetCdnFileHashes(1_048_576) on foreign DC 2 via MediaLanePool, while chunk 3
    // (offset 1_572_864) reuses the cached hashes without a second RPC.
    cluster
        .faults
        .update(|f| f.partial_cdn_hashes_max_blocks = Some(8))
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(2_097_152, 0x4A);
    let loc = cluster
        .seed_file_with_options(
            8801,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(2),
                cdn_enabled: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;

    // Build a session where ONLY home DC 1 has a pre-existing auth key; DC 2 must be
    // dynamically authorized by MediaLanePool (export/importAuthorization), proving
    // GetCdnFileHashes is NOT sent via an unauthorized main_handle.invoke_in_dc(2).
    let mut base_snap = cluster.build_client_session().export_snapshot();
    for dc in &mut base_snap.dc_options {
        if dc.id != 1 {
            dc.auth_key_hex = None;
        }
    }
    let home_session = TdlSession::from_snapshot(base_snap);

    let (tmp, engine, backend) = setup_engine_with_session(
        Arc::new(home_session),
        &cluster,
        crate::common::single_worker(),
    )
    .await;
    let out_dir = tmp.path().join("cdn_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    engine
        .run_download(
            KernelDownloadRequest {
                create_base_dir: false,
                ..download_request(
                    out_dir.clone(),
                    MediaDescriptor {
                        file_name: Some("foreign_cdn.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(payload.len() as u64),
                        location: loc,
                        origin: OriginRef::Message {
                            peer: PeerRefData {
                                id: 2001,
                                kind: PeerIdKind::Channel,
                                access_hash: Some(200_111),
                            },
                            message_id: 10,
                        },
                    },
                )
            },
            engine.cancel_token(),
        )
        .await
        .expect("foreign DC CDN download must succeed via MediaLanePool");

    let disk = std::fs::read(out_dir.join("foreign_cdn.bin")).expect("read file");
    assert_eq!(Sha256::digest(&disk), Sha256::digest(&payload));

    let dc2_primary_hashes = cluster
        .dc2_primary
        .metrics()
        .await
        .get_cdn_file_hashes_offsets;
    assert_eq!(
        dc2_primary_hashes,
        vec![1_048_576],
        "GetCdnFileHashes must run on authorized dc2_primary and cache returned hashes across remaining chunks"
    );
    assert!(
        cluster
            .dc1_primary
            .metrics()
            .await
            .get_cdn_file_hashes_offsets
            .is_empty()
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn file_ref_refresh_rejects_mismatched_edited_document_without_splicing() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Edited Msg",
            Some("edited2001"),
        ))
        .await;

    let payload_a = MockTelegramCluster::deterministic_bytes(65_536, 0x11);
    let payload_b = MockTelegramCluster::deterministic_bytes(65_536, 0x99);
    let loc_a = cluster
        .seed_file_with_options(
            9101,
            payload_a.clone(),
            MockFileSeedOptions {
                file_ref: Some(vec![0xde, 0xad]),
                ref_expired: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;
    let _loc_b = cluster.seed_file(9102, payload_b).await;

    // Message 41 was edited so it now points to file_id 9102 instead of 9101.
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 41, "replaced file").with_file(9102, "replacement.bin"),
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("splice_guard");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let err = engine
        .run_download(
            KernelDownloadRequest {
                create_base_dir: false,
                ..download_request(
                    out_dir.clone(),
                    MediaDescriptor {
                        file_name: Some("original.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(payload_a.len() as u64),
                        location: loc_a,
                        origin: OriginRef::Message {
                            peer: PeerRefData {
                                id: 2001,
                                kind: PeerIdKind::Channel,
                                access_hash: Some(200_111),
                            },
                            message_id: 41,
                        },
                    },
                )
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("must reject mismatched document id on FILE_REFERENCE_EXPIRED");

    assert!(
        matches!(err, EngineError::NotFound(_)),
        "expected EngineError::NotFound, got {err:?}"
    );
    assert!(!out_dir.join("original.bin").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
