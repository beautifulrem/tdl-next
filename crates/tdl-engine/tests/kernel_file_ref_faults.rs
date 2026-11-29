use std::path::PathBuf;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferId,
    TransferState,
};
use tdl_engine::{EngineEvent, KernelDownloadRequest};
use tdl_protocol::FileLocation;
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster, MockUserSpec};

mod common;

use common::setup_engine;

#[tokio::test]
async fn single_flight_file_reference_refresh_for_message_user_and_chat_photos() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x55);
    let stale_ref = vec![1, 2, 3, 4];
    let fresh_ref = vec![9, 8, 7, 6];

    cluster.seed_file(3100, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    let peer = PeerRefData {
        id: 777,
        kind: PeerIdKind::Channel,
        access_hash: Some(888),
    };
    cluster
        .seed_message(MockMessageSpec {
            id: 12,
            peer_id: 777,
            grouped_id: None,
            text: "msg".into(),
            file_id: 3100,
            file_name: "big.bin".into(),
            dc_id: 1,
            file_ref: stale_ref.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_ref.clone());
        })
        .await;

    let app = AppConfig {
        threads: 4,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("dl");

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("big.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 3100,
                        access_hash: 3100 * 111,
                        file_reference: stale_ref,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer,
                        message_id: 12,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("big.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("download after single-flight refresh");

    let got = std::fs::read(&res.destination).expect("read");
    assert_eq!(Sha256::digest(&got), Sha256::digest(&payload));

    // Verify channels.getMessages (0xad8c9a23) was invoked ONLY ONCE despite 4 parallel workers!
    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    let refresh_calls = dc1_log
        .iter()
        .filter(|r| r.constructor_id == 0xad8c_9a23)
        .count();
    assert_eq!(
        refresh_calls, 1,
        "4 concurrent workers must deduplicate FILE_REFERENCE_EXPIRED into 1 refresh call"
    );

    // Also test UserProfile and ChatPhoto refresh inside TransferKernel!
    let user_photo = MockTelegramCluster::deterministic_bytes(16_384, 0x66);
    cluster.seed_peer_photo(5001, user_photo.clone()).await;
    cluster
        .seed_user(MockUserSpec {
            id: 501,
            access_hash: 111,
            username: None,
            first_name: Some("Bob".into()),
            last_name: None,
            phone: None,
            photo_id: Some((5001, 1)),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_peer_photos.insert(4999);
        })
        .await;

    let up_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("bob.jpg".into()),
                    mime_type: Some("image/jpeg".into()),
                    size: Some(user_photo.len() as u64),
                    location: FileLocation::PeerPhoto {
                        dc_id: 1,
                        peer: PeerRefData {
                            id: 501,
                            kind: PeerIdKind::User,
                            access_hash: Some(111),
                        },
                        photo_id: 4999,
                        big: true,
                    },
                    origin: OriginRef::UserProfile {
                        user: PeerRefData {
                            id: 501,
                            kind: PeerIdKind::User,
                            access_hash: Some(111),
                        },
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("bob.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("UserProfile refresh download");
    assert_eq!(std::fs::read(up_res.destination).expect("read"), user_photo);

    let chat_photo = MockTelegramCluster::deterministic_bytes(12_288, 0x77);
    cluster.seed_peer_photo(6002, chat_photo.clone()).await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 602,
            access_hash: 222,
            title: "Chan".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: Some((6002, 1)),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_peer_photos.insert(5999);
        })
        .await;
    let ch_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("chan.jpg".into()),
                    mime_type: Some("image/jpeg".into()),
                    size: Some(chat_photo.len() as u64),
                    location: FileLocation::PeerPhoto {
                        dc_id: 1,
                        peer: PeerRefData {
                            id: 602,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(222),
                        },
                        photo_id: 5999,
                        big: true,
                    },
                    origin: OriginRef::ChatPhoto {
                        chat: PeerRefData {
                            id: 602,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(222),
                        },
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("chan.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("ChatPhoto refresh download");
    assert_eq!(std::fs::read(ch_res.destination).expect("read"), chat_photo);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn fault_injection_flood_migrate_cdn_partial_tamper_and_tcp_drop() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("faults");
    let mut rx = engine.subscribe();

    // 1. FLOOD_WAIT_X -> WaitingRateLimit -> RateLimitWait -> resumes cleanly + FILE_MIGRATE_X -> DC2
    let p1 = MockTelegramCluster::deterministic_bytes(524_288, 0x81);
    let loc1 = cluster.seed_file(4100, p1.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.next_flood_wait = Some((1, true));
            f.migrate_file_to_dc.insert(4100, 2);
            f.drop_tcp_after_get_file_requests = Some(1);
        })
        .await;

    let res1 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("migrate_flood.bin".into()),
                    mime_type: None,
                    size: Some(p1.len() as u64),
                    location: loc1,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("migrate_flood.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("download after flood+migrate+tcp_drop");
    assert_eq!(
        Sha256::digest(std::fs::read(&res1.destination).expect("read")),
        Sha256::digest(&p1)
    );

    let mut saw_waiting_rl = false;
    let mut saw_rate_limit_ev = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            EngineEvent::TaskStateChanged {
                to: TransferState::WaitingRateLimit,
                ..
            }
        ) {
            saw_waiting_rl = true;
        }
        if matches!(ev, EngineEvent::RateLimitWait { premium: true, .. }) {
            saw_rate_limit_ev = true;
        }
    }
    assert!(saw_waiting_rl && saw_rate_limit_ev);

    // 2. CdnRedirect + reuploadCdnFile + HashCoverage::Partial offset-advance loop
    let p2 = MockTelegramCluster::deterministic_bytes(524_288, 0x82);
    let loc2 = cluster.seed_file(4200, p2.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(4200);
            f.require_reupload_once = true;
            f.partial_cdn_hashes_max_blocks = Some(1); // 1 block = 128 KiB per query -> Partial coverage!
        })
        .await;

    let res2 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cdn_partial.bin".into()),
                    mime_type: None,
                    size: Some(p2.len() as u64),
                    location: loc2,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("cdn_partial.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("CDN download with HashCoverage::Partial");
    assert_eq!(
        Sha256::digest(std::fs::read(&res2.destination).expect("read")),
        Sha256::digest(&p2)
    );

    // 3. Corrupted CDN FileHash -> falls back to master DC and completes
    let p3 = MockTelegramCluster::deterministic_bytes(262_144, 0x83);
    let loc3 = cluster.seed_file(4300, p3.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.partial_cdn_hashes_max_blocks = None;
            f.cdn_redirect_files.insert(4300);
            f.tamper_cdn_offsets.insert(0);
        })
        .await;

    let res3 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cdn_fallback.bin".into()),
                    mime_type: None,
                    size: Some(p3.len() as u64),
                    location: loc3,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("cdn_fallback.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("CDN tamper fallback to master DC");
    assert_eq!(
        Sha256::digest(std::fs::read(&res3.destination).expect("read")),
        Sha256::digest(&p3)
    );

    // 4. Unknown-size download (`media.size == None`)
    let p4 = MockTelegramCluster::deterministic_bytes(300_000, 0x84);
    let loc4 = cluster.seed_file(4400, p4.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.clear();
            f.tamper_cdn_offsets.clear();
        })
        .await;
    let res4 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("unknown_size.bin".into()),
                    mime_type: None,
                    size: None,
                    location: loc4,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("unknown_size.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("unknown-size download");
    assert_eq!(res4.total_bytes, p4.len() as u64);
    assert_eq!(
        Sha256::digest(std::fs::read(&res4.destination).expect("read")),
        Sha256::digest(&p4)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn file_reference_expired_total_size_shrink_and_grow() {
    let cluster = MockTelegramCluster::start().await;
    let peer = PeerRefData {
        id: 930,
        kind: PeerIdKind::Channel,
        access_hash: Some(9300),
    };

    // 1. Shrink: 1_048_576 -> 524_288
    let shrink_payload = MockTelegramCluster::deterministic_bytes(524_288, 0x41);
    let stale_shrink = vec![1, 1, 1, 1];
    let fresh_ref = vec![9, 9, 9, 9];
    cluster.seed_file(9301, shrink_payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 930,
            grouped_id: None,
            text: "shrink".into(),
            file_id: 9301,
            file_name: "shrink.bin".into(),
            dc_id: 1,
            file_ref: stale_shrink.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_shrink.clone());
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("size_change");

    let res_shrink = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("shrink.bin".into()),
                    mime_type: None,
                    size: Some(1_048_576),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9301,
                        access_hash: 9301 * 111,
                        file_reference: stale_shrink,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer: peer.clone(),
                        message_id: 1,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("shrink.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("shrink download");
    assert_eq!(res_shrink.total_bytes, 524_288);
    let shrink_disk = std::fs::read(&res_shrink.destination).expect("read shrink");
    assert_eq!(shrink_disk.len(), 524_288);
    assert_eq!(
        Sha256::digest(&shrink_disk),
        Sha256::digest(&shrink_payload)
    );

    // 2. Grow: 1000 -> 1_048_576 with mid-transfer cancel & resume (verifying crc_4096!)
    let grow_payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x42);
    let stale_grow = vec![2, 2, 2, 2];
    cluster.seed_file(9302, grow_payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 2,
            peer_id: 930,
            grouped_id: None,
            text: "grow".into(),
            file_id: 9302,
            file_name: "grow.bin".into(),
            dc_id: 1,
            file_ref: stale_grow.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_grow.clone());
            f.chunk_delay = Some(Duration::from_millis(60));
        })
        .await;

    let grow_id = TransferId::new();
    let mut rx = engine.subscribe();
    let cancel = engine.cancel_token();
    let c_wait = cancel.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == grow_id
                && snap.bytes_done >= 524_288
            {
                c_wait.cancel();
                break;
            }
        }
    });

    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(grow_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("grow.bin".into()),
                    mime_type: None,
                    size: Some(1000),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9302,
                        access_hash: 9302 * 111,
                        file_reference: stale_grow,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer: peer.clone(),
                        message_id: 2,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("grow.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            cancel,
        )
        .await
        .expect_err("canceled mid-grow");
    assert!(err.is_canceled());

    let (bm, crc_opt) = engine
        .storage()
        .get_bitmap_with_crc(grow_id)
        .await
        .expect("get_bitmap")
        .expect("some bitmap");
    assert_eq!(bm.total_size(), 1_048_576);
    assert_eq!(
        crc_opt,
        Some(tdl_storage::compute_part_header_crc32(
            &grow_payload[..4096]
        )),
        "part_header_crc32 must reflect 4096-byte header after size grow from 1000"
    );

    // Resume grow task cleanly with fresh location and verify full file.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let report = engine.reconcile_on_startup().await.expect("reconcile");
    assert!(
        report.preserved_for_resume.contains(&grow_id),
        "grow task must survive reconcile_on_startup without CRC mismatch: {report:?}"
    );
    let res_grow = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(grow_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("grow.bin".into()),
                    mime_type: None,
                    size: Some(1_048_576),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9302,
                        access_hash: 9302 * 111,
                        file_reference: fresh_ref,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer,
                        message_id: 2,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("grow.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("resume grow download");
    assert_eq!(res_grow.total_bytes, 1_048_576);
    assert_eq!(
        Sha256::digest(std::fs::read(&res_grow.destination).expect("read grow")),
        Sha256::digest(&grow_payload)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
