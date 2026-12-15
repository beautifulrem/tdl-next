use super::*;

struct SwitchToStreamRaceHook {
    new_payload: Vec<u8>,
    all_workers_entered: Arc<tokio::sync::Barrier>,
    waiting_rate_limit_rx: tokio::sync::watch::Receiver<bool>,
    switch_committed_rx: tokio::sync::watch::Receiver<bool>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for SwitchToStreamRaceHook {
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
        if is_old {
            return match offset {
                // Chunk 0 settles the initial probe so remaining workers spawn concurrently.
                0 => Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xAAu8; limit as usize],
                    mtime: 1_700_000_333,
                })),
                4096 => {
                    self.all_workers_entered.wait().await;
                    Some(Err(ProtocolError::FloodWait {
                        seconds: 60,
                        premium: false,
                    }))
                }
                8192 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    if !self.expired_once.swap(true, Ordering::AcqRel) {
                        Some(Err(ProtocolError::FileReferenceExpired))
                    } else {
                        Some(Err(ProtocolError::NotFound("stale old chunk".into())))
                    }
                }
                12288 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.switch_committed_rx.clone();
                    let _ = rx.wait_for(|&committed| committed).await;
                    Some(Err(ProtocolError::NotFound(
                        "obsolete pre-swap worker error".into(),
                    )))
                }
                _ => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    Some(Err(ProtocolError::FileMigrate { dc_id: 2 }))
                }
            };
        }
        let start = (offset as usize).min(self.new_payload.len());
        let end = (start + limit as usize).min(self.new_payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.new_payload[start..end].to_vec(),
            mtime: 1_700_000_555,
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

struct FloodProgressHook {
    payload: Vec<u8>,
    both_started: Arc<Barrier>,
    waiting: Arc<Notify>,
    flooded: AtomicBool,
    tail_started: AtomicBool,
}

#[async_trait]
impl InMemHooks for FloodProgressHook {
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
        if offset == 4096 && !self.flooded.load(Ordering::Acquire) {
            tokio::time::timeout(Duration::from_secs(2), self.both_started.wait())
                .await
                .expect("both chunk workers must start");
        }
        if offset == 8192 && !self.tail_started.swap(true, Ordering::AcqRel) {
            tokio::time::timeout(Duration::from_secs(2), self.both_started.wait())
                .await
                .expect("both chunk workers must start");
            tokio::time::timeout(Duration::from_secs(2), self.waiting.notified())
                .await
                .expect("flood wait transition must be emitted");
        }
        if offset == 4096 && !self.flooded.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 1_700_000_000,
        }))
    }
}

#[tokio::test]
async fn chunk_success_during_flood_wait_keeps_waiting_rate_limit_progress() {
    let payload: Vec<u8> = (0..12_288usize).map(|i| ((i * 7) % 251) as u8).collect();
    let both_started = Arc::new(Barrier::new(2));
    let waiting = Arc::new(Notify::new());
    let hook = Arc::new(FloodProgressHook {
        payload: payload.clone(),
        both_started: Arc::clone(&both_started),
        waiting: Arc::clone(&waiting),
        flooded: AtomicBool::new(false),
        tail_started: AtomicBool::new(false),
    });

    let tmp = tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().join("state"),
        threads: 2,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    engine_cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(tmp.path(), engine_cfg, &backend).await;
    let mut events = engine.subscribe();
    let waiting_progress = Arc::new(AtomicBool::new(false));
    let running_after_waiting = Arc::new(AtomicBool::new(false));
    let watcher = {
        let waiting = Arc::clone(&waiting);
        let waiting_progress = Arc::clone(&waiting_progress);
        let running_after_waiting = Arc::clone(&running_after_waiting);
        tokio::spawn(async move {
            let mut is_waiting = false;
            while let Ok(event) = events.recv().await {
                match event {
                    tdl_engine::EngineEvent::TaskStateChanged {
                        to: TransferState::WaitingRateLimit,
                        ..
                    } => {
                        is_waiting = true;
                        waiting.notify_one();
                    }
                    tdl_engine::EngineEvent::TransferProgress(snapshot) if is_waiting => {
                        if snapshot.state == TransferState::WaitingRateLimit {
                            waiting_progress.store(true, Ordering::Release);
                        } else if snapshot.state == TransferState::Running {
                            running_after_waiting.store(true, Ordering::Release);
                        }
                    }
                    tdl_engine::EngineEvent::TaskStateChanged {
                        to: TransferState::Running,
                        ..
                    } => is_waiting = false,
                    _ => {}
                }
            }
        })
    };

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            download_request(
                tmp.path().to_path_buf(),
                dummy_media(Some(12_288), "flood.bin"),
            ),
            engine.cancel_token(),
        ),
    )
    .await
    .expect("download must finish after flood wait")
    .expect("download");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !waiting_progress.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("successful chunk during flood wait must emit WaitingRateLimit progress");
    assert!(
        !running_after_waiting.load(Ordering::Acquire),
        "chunk success must not overwrite WaitingRateLimit with Running"
    );
    assert_eq!(std::fs::read(&result.destination).expect("read"), payload);
    watcher.abort();
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn switch_to_stream_reconciles_waiting_rate_limit_and_survives_pre_swap_races() {
    let new_payload: Vec<u8> = (0..10_000usize).map(|i| ((i * 7) % 251) as u8).collect();
    let (waiting_rate_limit_tx, waiting_rate_limit_rx) = tokio::sync::watch::channel(false);
    let (switch_committed_tx, switch_committed_rx) = tokio::sync::watch::channel(false);
    let hook = Arc::new(SwitchToStreamRaceHook {
        new_payload: new_payload.clone(),
        all_workers_entered: Arc::new(tokio::sync::Barrier::new(4)),
        waiting_rate_limit_rx,
        switch_committed_rx,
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
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let mut events = engine.subscribe();
    let watcher = tokio::spawn(async move {
        while let Ok(evt) = events.recv().await {
            match evt {
                tdl_engine::EngineEvent::TaskStateChanged {
                    to: TransferState::WaitingRateLimit,
                    ..
                } => {
                    let _ = waiting_rate_limit_tx.send(true);
                }
                tdl_engine::EngineEvent::LogNotice { message, .. }
                    if message.contains("switching to streaming download") =>
                {
                    let _ = switch_committed_tx.send(true);
                    break;
                }
                _ => {}
            }
        }
    });

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(Some(20_480), "avatar.jpg");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 3001,
        big: true,
        dc_id: 2,
    };
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("avatar_race.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("SwitchToStream handoff must not stall on aborted FloodWait worker")
    .expect("SwitchToStream handoff must reconcile WaitingRateLimit and survive pre-swap errors");

    watcher.abort();
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.total_bytes, new_payload.len() as u64);
    assert_eq!(res.mtime, Some(1_700_000_555));
    engine.shutdown().await.expect("shutdown");
}

struct KnownSwapEpochRaceHook {
    new_payload: Vec<u8>,
    all_workers_entered: Arc<tokio::sync::Barrier>,
    waiting_rate_limit_rx: tokio::sync::watch::Receiver<bool>,
    refresh_done_rx: tokio::sync::watch::Receiver<bool>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for KnownSwapEpochRaceHook {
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
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 3101, .. });
        if is_old {
            return match offset {
                0 => Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xBBu8; limit as usize],
                    mtime: 1_700_000_111,
                })),
                4096 => {
                    self.all_workers_entered.wait().await;
                    Some(Err(ProtocolError::FloodWait {
                        seconds: 60,
                        premium: false,
                    }))
                }
                8192 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    if !self.expired_once.swap(true, Ordering::AcqRel) {
                        Some(Err(ProtocolError::FileReferenceExpired))
                    } else {
                        Some(Err(ProtocolError::NotFound("stale old chunk".into())))
                    }
                }
                _ => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.refresh_done_rx.clone();
                    let _ = rx.wait_for(|&done| done).await;
                    Some(Err(ProtocolError::NotFound(
                        "obsolete pre-swap known-size worker error".into(),
                    )))
                }
            };
        }
        let start = (offset as usize).min(self.new_payload.len());
        let end = (start + limit as usize).min(self.new_payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.new_payload[start..end].to_vec(),
            mtime: 1_700_000_666,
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
            size: Some(self.new_payload.len() as u64),
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 3102,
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
async fn known_size_payload_swap_cancels_obsolete_flood_workers_and_ignores_pre_swap_errors() {
    let new_payload: Vec<u8> = (0..8_192usize).map(|i| ((i * 11) % 251) as u8).collect();
    let (waiting_rate_limit_tx, waiting_rate_limit_rx) = tokio::sync::watch::channel(false);
    let (refresh_done_tx, refresh_done_rx) = tokio::sync::watch::channel(false);
    let hook = Arc::new(KnownSwapEpochRaceHook {
        new_payload: new_payload.clone(),
        all_workers_entered: Arc::new(tokio::sync::Barrier::new(3)),
        waiting_rate_limit_rx,
        refresh_done_rx,
        expired_once: AtomicBool::new(false),
    });

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 3,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let mut events = engine.subscribe();
    let watcher = tokio::spawn(async move {
        while let Ok(evt) = events.recv().await {
            match evt {
                tdl_engine::EngineEvent::TaskStateChanged {
                    to: TransferState::WaitingRateLimit,
                    ..
                } => {
                    let _ = waiting_rate_limit_tx.send(true);
                }
                tdl_engine::EngineEvent::LogNotice { message, .. }
                    if message == "refreshed expired file reference" =>
                {
                    let _ = refresh_done_tx.send(true);
                    break;
                }
                _ => {}
            }
        }
    });

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(Some(16_384), "avatar.jpg");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 3101,
        big: true,
        dc_id: 2,
    };
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("avatar_known_swap.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("known-size payload swap must cancel obsolete FloodWait workers promptly")
    .expect("known-size payload swap must survive obsolete pre-swap errors");

    watcher.abort();
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.total_bytes, new_payload.len() as u64);
    assert_eq!(res.mtime, Some(1_700_000_666));
    engine.shutdown().await.expect("shutdown");
}

struct StreamMediaAndAttemptHook {
    payload: Vec<u8>,
    expired_once: AtomicBool,
    flood_once: AtomicBool,
    old_id: i64,
    new_id: i64,
    flood_on_new: bool,
}

#[async_trait]
impl InMemHooks for StreamMediaAndAttemptHook {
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
        let photo_id = match location {
            FileLocation::PeerPhoto { photo_id, .. } => *photo_id,
            _ => return None,
        };
        if photo_id == self.old_id {
            if !self.flood_on_new && !self.flood_once.swap(true, Ordering::AcqRel) {
                return Some(Err(ProtocolError::FloodWait {
                    seconds: 0,
                    premium: false,
                }));
            }
            if offset == 0 && !self.flood_on_new {
                return Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xCCu8; limit as usize],
                    mtime: 1_700_000_222,
                }));
            }
            if !self.expired_once.swap(true, Ordering::AcqRel) {
                return Some(Err(ProtocolError::FileReferenceExpired));
            }
        } else if photo_id == self.new_id
            && self.flood_on_new
            && !self.flood_once.swap(true, Ordering::AcqRel)
        {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 0,
                premium: false,
            }));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 1_700_000_777,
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
                photo_id: self.new_id,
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
async fn stream_flood_wait_preserves_refreshed_media_and_switch_preserves_attempt() {
    let payload: Vec<u8> = (0..6_000usize).map(|i| ((i * 13) % 251) as u8).collect();
    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };

    // Case 1: unknown-size stream refreshes location, then hits FloodWait before finalization.
    {
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 2,
            part_size: 4096,
            ..AppConfig::default()
        };
        let hook = Arc::new(StreamMediaAndAttemptHook {
            payload: payload.clone(),
            expired_once: AtomicBool::new(false),
            flood_once: AtomicBool::new(false),
            old_id: 4001,
            new_id: 4002,
            flood_on_new: true,
        });
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;
        let mut media = dummy_media(None, "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer: peer.clone(),
            photo_id: 4001,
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
                    relative_path: std::path::PathBuf::from("stream_refreshed.jpg"),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("stream download must succeed");
        let stored = engine
            .storage()
            .get_task(res.task_id)
            .await
            .expect("get_task")
            .expect("task present");
        assert!(
            matches!(
                stored.media.as_ref().map(|m| &m.location),
                Some(FileLocation::PeerPhoto { photo_id: 4002, .. })
            ),
            "FloodStateTarget::Task must not clobber refreshed media location: {:?}",
            stored.media
        );
        assert!(
            stored.attempt >= 2,
            "expected incremented attempt, got {}",
            stored.attempt
        );
        engine.shutdown().await.expect("shutdown");
    }

    // Case 2: known-size download finishes a FloodWait (attempt 1 -> 2), then switches to stream.
    {
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 2,
            part_size: 4096,
            ..AppConfig::default()
        };
        let hook = Arc::new(StreamMediaAndAttemptHook {
            payload: payload.clone(),
            expired_once: AtomicBool::new(false),
            flood_once: AtomicBool::new(false),
            old_id: 5001,
            new_id: 5002,
            flood_on_new: false,
        });
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;
        let mut media = dummy_media(Some(8_192), "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer,
            photo_id: 5001,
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
                    relative_path: std::path::PathBuf::from("switch_attempt.jpg"),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("SwitchToStream download must succeed");
        let stored = engine
            .storage()
            .get_task(res.task_id)
            .await
            .expect("get_task")
            .expect("task present");
        assert!(
            matches!(
                stored.media.as_ref().map(|m| &m.location),
                Some(FileLocation::PeerPhoto { photo_id: 5002, .. })
            ),
            "SwitchToStream must persist new location: {:?}",
            stored.media
        );
        assert!(
            stored.attempt >= 2,
            "SwitchToStream must not regress tasks.attempt from 2 back to 1 (got {})",
            stored.attempt
        );
        engine.shutdown().await.expect("shutdown");
    }
}
