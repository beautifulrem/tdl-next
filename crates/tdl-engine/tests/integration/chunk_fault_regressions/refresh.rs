use super::*;

/// Expires the file reference of the first chunk request, then makes the next `floods`
/// reference refreshes fail with `FLOOD_WAIT_0`.
struct RefreshFloodHook {
    payload: Vec<u8>,
    reported_size: u64,
    expired_once: AtomicBool,
    floods: AtomicU32,
    refreshes: AtomicU32,
}

#[async_trait]
impl InMemHooks for RefreshFloodHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        if !self.expired_once.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 0,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        self.refreshes.fetch_add(1, Ordering::AcqRel);
        if self
            .floods
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 0,
                premium: false,
            }));
        }
        let media = dummy_media(Some(self.reported_size), "serve.bin");
        Some(Ok(vec![MediaSummary {
            file_name: media.file_name,
            mime_type: media.mime_type,
            size: media.size,
            location: media.location,
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

/// Reads all of `payload` through a serve reader whose first file-reference refreshes hit
/// `floods` flood waits, returning the result and the number of refresh calls.
async fn serve_read_through_refresh_floods(
    payload: &[u8],
    floods: u32,
) -> (Result<bytes::Bytes, EngineError>, u32) {
    let hook = Arc::new(RefreshFloodHook {
        payload: payload.to_vec(),
        reported_size: payload.len() as u64,
        expired_once: AtomicBool::new(false),
        floods: AtomicU32::new(floods),
        refreshes: AtomicU32::new(0),
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let backend = Arc::new(InMemBackend::with_hooks(1, hook.clone()));
    let engine = open_engine(
        &data_dir,
        EngineConfig::from_app_config(app).expect("engine cfg"),
        &backend,
    )
    .await;

    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 1,
        file_name: "serve.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: dummy_media(Some(payload.len() as u64), "serve.bin"),
    };
    let reader = engine.open_serve_reader_with_options(entry, None);
    let res = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await;
    engine.shutdown().await.expect("shutdown");
    (res, hook.refreshes.load(Ordering::Acquire))
}

#[tokio::test]
async fn serve_reader_waits_out_refresh_flood_waits_within_its_budget() {
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x6B);
    // Each flood wait lasts at least a second, so both readers run at once.
    let ((waited, waited_refreshes), (capped, capped_refreshes)) = tokio::join!(
        serve_read_through_refresh_floods(&payload, 1),
        serve_read_through_refresh_floods(&payload, 6),
    );
    assert_eq!(waited.expect("read after a refresh flood wait"), payload);
    assert_eq!(waited_refreshes, 2);
    assert!(
        matches!(
            capped,
            Err(EngineError::RateLimited {
                seconds: 0,
                premium: false
            })
        ),
        "got {capped:?}"
    );
    assert_eq!(capped_refreshes, 6);
}

struct SameSizePayloadSwapHook {
    old_payload: Vec<u8>,
    new_payload: Vec<u8>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for SameSizePayloadSwapHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 1001, .. });
        if is_old && offset == 4096 && !self.expired_once.swap(true, Ordering::AcqRel) {
            // Give offset 0 time to commit the old payload's mtime before triggering refresh.
            tokio::time::sleep(Duration::from_millis(25)).await;
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        if is_old && offset >= 8192 {
            // Simulate an in-flight old-payload chunk arriving after the refresh reset completes.
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let (src, mtime) = if is_old {
            (&self.old_payload, 1_700_000_111)
        } else {
            (&self.new_payload, 1_700_000_222)
        };
        let start = (offset as usize).min(src.len());
        let end = (start + limit as usize).min(src.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: src[start..end].to_vec(),
            mtime,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("swap.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(self.new_payload.len() as u64),
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 2002,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn same_size_payload_change_refresh_replaces_all_chunks_cleanly() {
    check_payload_swap(Some(16_384)).await;
}

#[tokio::test]
async fn stream_reset_reports_refreshed_size() {
    check_payload_swap(None).await;
}

async fn check_payload_swap(initial_size: Option<u64>) {
    let old_payload = vec![0xAAu8; 16_384];
    let new_payload = vec![0x55u8; 16_384];
    let hook = Arc::new(SameSizePayloadSwapHook {
        old_payload,
        new_payload: new_payload.clone(),
        expired_once: AtomicBool::new(false),
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 4,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    engine_cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(initial_size, "swap.bin");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 1001,
        big: true,
        dc_id: 1,
    };
    let mut events = engine.subscribe();
    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("swap.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("same-size payload swap download");
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.resumed_bytes, 0);
    assert_eq!(
        res.mtime,
        Some(1_700_000_222),
        "payload swap must replace stale old-payload mtime"
    );
    let disk_mtime = std::fs::metadata(&res.destination)
        .expect("stat")
        .modified()
        .expect("modified")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix epoch")
        .as_secs();
    assert_eq!(disk_mtime, 1_700_000_222);
    let mut reset = false;
    let mut post_reset: Vec<(u64, u64)> = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::TransferProgress(p) = event
            && p.task_id == res.task_id
            && p.state == TransferState::Running
        {
            if p.bytes_done == 0 && p.total_bytes == 16_384 {
                reset = true;
                continue;
            }
            if reset {
                post_reset.push((p.bytes_done, p.chunks_done));
            }
        }
    }
    assert!(reset, "missing reset progress with replacement size");
    if initial_size.is_some() {
        // Within one epoch, committed counters must be nondecreasing and consistent —
        // an emit interleaved before a sibling's bitmap mark would break both.
        let mut prev = 0;
        for (bytes, chunks) in &post_reset {
            assert!(
                *bytes >= prev,
                "progress moved backwards after reset: {post_reset:?}"
            );
            assert_eq!(
                *bytes,
                chunks * 4096,
                "bytes/chunks mismatch in {bytes}/{chunks}: {post_reset:?}"
            );
            prev = *bytes;
        }
        assert!(
            post_reset.iter().filter(|(b, _)| *b > 0).count() >= 2,
            "expected >=2 committed samples after reset: {post_reset:?}"
        );
    }
    engine.shutdown().await.expect("shutdown");
}

struct UnknownSizeSwapHook {
    old_payload: Vec<u8>,
    new_payload: Vec<u8>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for UnknownSizeSwapHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 3001, .. });
        if is_old && offset == 4096 && !self.expired_once.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        let src = if is_old {
            &self.old_payload
        } else {
            &self.new_payload
        };
        let start = (offset as usize).min(src.len());
        let end = (start + limit as usize).min(src.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: src[start..end].to_vec(),
            mtime: if is_old { 1_700_000_333 } else { 1_700_000_444 },
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("avatar.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            size: None,
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 3002,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn known_size_payload_swap_with_unknown_replacement_size_switches_to_stream() {
    for (label, new_len) in [("larger", 28_000usize), ("smaller", 6_000usize)] {
        let old_payload = vec![0xAAu8; 16_384];
        let new_payload: Vec<u8> = (0..new_len).map(|i| (i % 251) as u8).collect();
        let hook = Arc::new(UnknownSizeSwapHook {
            old_payload: old_payload.clone(),
            new_payload: new_payload.clone(),
            expired_once: AtomicBool::new(false),
        });
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 4,
            part_size: 4096,
            ..AppConfig::default()
        };
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;

        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        let mut media = dummy_media(Some(old_payload.len() as u64), "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer,
            photo_id: 3001,
            big: true,
            dc_id: 1,
        };
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media,
                    base_dir: tmp.path().to_path_buf(),
                    relative_path: std::path::PathBuf::from(format!("avatar_{label}.jpg")),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size replacement download must succeed");
        assert_eq!(
            std::fs::read(&res.destination).expect("read"),
            new_payload,
            "case={label} must download exact replacement bytes"
        );
        assert_eq!(res.total_bytes, new_len as u64);
        assert_eq!(res.resumed_bytes, 0);
        assert_eq!(res.mtime, Some(1_700_000_444));
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn stream_checks_size_learned_on_reference_refresh_before_publication() {
    for length in [4096, 12288, 524_288, 8192] {
        let (tmp, engine) = setup_hooked_engine(RefreshFloodHook {
            payload: vec![42; length],
            reported_size: 8192,
            expired_once: AtomicBool::new(false),
            floods: AtomicU32::new(0),
            refreshes: AtomicU32::new(0),
        })
        .await;
        let id = tdl_core::TransferId::new();
        let out = tmp.path().join("out");
        let req = KernelDownloadRequest {
            task_id: Some(id),
            ..download_request(out.clone(), dummy_media(None, "stream.bin"))
        };
        let result = engine.run_download(req, engine.cancel_token()).await;
        let stored = engine
            .get_task(id)
            .await
            .expect("load stream task")
            .expect("stream task exists");
        engine.shutdown().await.expect("shutdown");
        if length == 8192 {
            let done = result.expect("complete stream");
            assert_eq!(
                std::fs::read(done.destination).expect("read completed stream"),
                vec![42; length]
            );
            assert_eq!(stored.state, TransferState::Completed);
        } else {
            assert!(
                matches!(result, Err(EngineError::Integrity(_))),
                "{result:?}"
            );
            assert_eq!(stored.state, TransferState::Failed);
            assert!(!out.join("stream.bin").exists());
            if length > 8192 {
                let part = stored.staging_path.as_ref().expect("staging path");
                assert_eq!(
                    std::fs::metadata(part).expect("inspect staging file").len(),
                    0,
                    "oversized chunk must not reach disk"
                );
            }
        }
    }
}
