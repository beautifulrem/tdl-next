use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, LinkTarget, MediaDescriptor, Namespace, OriginRef, PeerIdKind};
use tdl_engine::{
    AdaptiveConcurrencyController, AdaptiveConfig, CancelToken, ChatExportOptions, ChatExportType,
    ChatUsersOptions, DownloadOptions, EngineConfig, EngineError, EngineEvent, EngineHandle,
    ForwardMode, ForwardOptions, KernelDownloadRequest, KernelUploadRequest, ServeMediaEntry,
    UploadOptions,
};
use tdl_protocol::{
    AppConfigHints, AuthOutcome, BackendConfig, CdnRedirectInfo, CodeToken, DcEndpointTable,
    DialogSummary, DownloadChunk, ExportedAuth, FileLocation, ForumTopicSummary, ForwardRequest,
    GrammersBackend, HistoryQuery, LaneLease, MediaLanePurpose, MediaPool, MediaPoolMetrics,
    MediaSummary, MessageSummary, MtprotoBackend, ParsedLink, ParticipantFilter, PasswordChallenge,
    PeerRefData as ProtoPeerRef, ProtocolError, ProxyConfig, QrLoginStep, SendExistingMediaRequest,
    SendMediaRequest, SendTextRequest, SessionSnapshot, TakeoutConfig, TakeoutSessionId,
    TdlSession, UserSummary,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tempfile::tempdir;
use tokio::sync::{Mutex as TokioMutex, Notify};

#[derive(Debug, Default)]
struct AdversarialMock {
    payload: Vec<u8>,
    cdn_calls: AtomicUsize,
    cdn_flood_dc: MutexFloodMode,
    cdn_flood_notify: Arc<Notify>,

    // fault counters (first call returns FloodWait(1), subsequent calls succeed)
    resolve_peer_calls: AtomicUsize,
    get_messages_calls: AtomicUsize,
    get_linked_chat_calls: AtomicUsize,
    list_dialogs_calls: AtomicUsize,
    list_topics_calls: AtomicUsize,
    get_history_calls: AtomicUsize,
    get_replies_calls: AtomicUsize,
    list_participants_calls: AtomicUsize,

    // fault injection queues
    disable_cdn_redirect: bool,
    acquire_lane_errors: TokioMutex<Vec<ProtocolError>>,
    get_file_errors: TokioMutex<Vec<ProtocolError>>,
    refresh_file_ref_errors: TokioMutex<Vec<ProtocolError>>,
    refresh_file_ref_calls: AtomicUsize,

    // fault injection controls
    skip_initial_faults: bool,
    resolve_peer_errors: TokioMutex<Vec<ProtocolError>>,
    resolve_peer_targets: TokioMutex<Vec<LinkTarget>>,
}

#[derive(Debug, Clone, Copy, Default)]
enum MutexFloodMode {
    #[default]
    None,
    /// `get_cdn_file_chunk` emits `DcFloodWait { dc_id: 203 }` once.
    CdnDc203Tagged,
    /// `get_cdn_file_chunk` emits plain `FloodWait` once (simulating non-tagged MediaPool).
    CdnPlainFlood,
    /// `get_cdn_file_chunk` emits `DcFloodWait { dc_id: 2 }` once (master DC hashes/reupload).
    MasterDc2Tagged,
}

impl AdversarialMock {
    fn channel_peer() -> ProtoPeerRef {
        ProtoPeerRef {
            id: 2001,
            kind: PeerIdKind::Channel,
            access_hash: Some(200_111),
        }
    }

    fn linked_peer() -> ProtoPeerRef {
        ProtoPeerRef {
            id: 2002,
            kind: PeerIdKind::Channel,
            access_hash: Some(200_222),
        }
    }

    fn sample_message(&self, peer: &ProtoPeerRef, id: i32) -> MessageSummary {
        MessageSummary {
            id,
            peer: peer.clone(),
            from_id: Some(77),
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: None,
            date: 1_700_000_000 + id,
            text: format!("msg {id}"),
            media: Some(MediaSummary {
                file_name: Some(format!("file_{id}.bin")),
                mime_type: Some("application/octet-stream".to_string()),
                size: Some(self.payload.len() as u64),
                location: FileLocation::Document {
                    dc_id: 2,
                    id: 9900 + i64::from(id),
                    access_hash: 555_555,
                    file_reference: vec![1, 2, 3],
                    thumb_size: None,
                },
                origin: OriginRef::Message {
                    peer: peer.clone(),
                    message_id: id,
                },
                video_meta: None,
                audio_meta: None,
            }),
            views: None,
            forwards: None,
            mentioned: false,
            silent: false,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
            raw_json: None,
        }
    }
}

#[async_trait]
impl MtprotoBackend for AdversarialMock {
    fn home_dc(&self) -> i32 {
        1
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(DcEndpointTable::default())
    }

    async fn refresh_dc_config(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(DcEndpointTable::default())
    }

    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError> {
        Ok(AppConfigHints::default())
    }

    async fn export_auth(&self, _dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        Ok(ExportedAuth {
            id: 1,
            bytes: vec![1],
        })
    }

    async fn import_auth(&self, _dc_id: i32, _auth: ExportedAuth) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn resolve_peer(&self, target: &LinkTarget) -> Result<ProtoPeerRef, ProtocolError> {
        self.resolve_peer_targets.lock().await.push(target.clone());
        let call_idx = self.resolve_peer_calls.fetch_add(1, Ordering::AcqRel);
        if !self.skip_initial_faults && call_idx == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        let next_err = {
            let mut guard = self.resolve_peer_errors.lock().await;
            if guard.is_empty() {
                None
            } else {
                Some(guard.remove(0))
            }
        };
        if let Some(err) = next_err {
            return Err(err);
        }
        match target {
            LinkTarget::ChannelId(2002) => Ok(Self::linked_peer()),
            _ => Ok(Self::channel_peer()),
        }
    }

    async fn resolve_link(&self, link: &ParsedLink) -> Result<Vec<MessageSummary>, ProtocolError> {
        Ok(vec![
            self.sample_message(&Self::channel_peer(), link.message_id),
        ])
    }

    async fn get_messages(
        &self,
        peer: &ProtoPeerRef,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if !self.skip_initial_faults && self.get_messages_calls.fetch_add(1, Ordering::AcqRel) == 0
        {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        Ok(ids
            .iter()
            .map(|&id| self.sample_message(peer, id))
            .collect())
    }

    async fn get_history(
        &self,
        peer: &ProtoPeerRef,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if self.get_history_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        if query.offset_id == 0 {
            Ok(vec![self.sample_message(peer, 11)])
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_replies(
        &self,
        peer: &ProtoPeerRef,
        _msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if self.get_replies_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        if query.offset_id == 0 {
            Ok(vec![self.sample_message(peer, 21)])
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_linked_chat(
        &self,
        _peer: &ProtoPeerRef,
    ) -> Result<Option<ProtoPeerRef>, ProtocolError> {
        if self.get_linked_chat_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        Ok(Some(Self::linked_peer()))
    }

    async fn get_channel_summary(
        &self,
        peer: &ProtoPeerRef,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        Ok(Some(DialogSummary {
            peer: peer.clone(),
            title: "AdvChan".to_string(),
            username: Some("advchan".to_string()),
            is_forum: true,
            is_broadcast: true,
            is_megagroup: false,
            noforwards: false,
            top_message: 11,
        }))
    }

    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        self.refresh_file_ref_calls.fetch_add(1, Ordering::AcqRel);
        let next_err = {
            let mut guard = self.refresh_file_ref_errors.lock().await;
            if guard.is_empty() {
                None
            } else {
                Some(guard.remove(0))
            }
        };
        if let Some(err) = next_err {
            return Err(err);
        }
        let (peer, msg_id) = match origin {
            OriginRef::Message { peer, message_id } => (peer.clone(), *message_id),
            _ => (Self::channel_peer(), 11),
        };
        if let Some(media) = self.sample_message(&peer, msg_id).media {
            Ok(vec![media])
        } else {
            Ok(Vec::new())
        }
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        if !self.skip_initial_faults && self.list_dialogs_calls.fetch_add(1, Ordering::AcqRel) == 0
        {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        Ok(vec![DialogSummary {
            peer: Self::channel_peer(),
            title: "AdvChan".to_string(),
            username: Some("advchan".to_string()),
            is_forum: true,
            is_broadcast: true,
            is_megagroup: false,
            noforwards: false,
            top_message: 11,
        }])
    }

    async fn list_forum_topics(
        &self,
        _peer: &ProtoPeerRef,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        if self.list_topics_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        Ok(vec![ForumTopicSummary {
            id: 1,
            title: "General".to_string(),
            icon_color: 0,
            icon_emoji_id: None,
            top_message: 11,
            closed: false,
            pinned: false,
            hidden: false,
        }])
    }

    async fn list_participants(
        &self,
        _peer: &ProtoPeerRef,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        if self.list_participants_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            });
        }
        if matches!(filter, ParticipantFilter::Kicked { .. }) {
            return Err(ProtocolError::PermissionDenied(
                "CHAT_ADMIN_REQUIRED".to_string(),
            ));
        }
        Ok(vec![UserSummary {
            id: 77,
            access_hash: Some(777),
            username: Some("member".to_string()),
            phone: None,
            first_name: Some("Alice".to_string()),
            last_name: None,
            is_bot: false,
        }])
    }

    async fn send_text_message(&self, _req: SendTextRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok(vec![1])
    }

    async fn send_media(&self, _req: SendMediaRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok(vec![1])
    }

    async fn send_existing_media(
        &self,
        _req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        Ok(vec![1])
    }

    async fn forward_messages(&self, _req: ForwardRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok(vec![1])
    }

    async fn init_takeout(
        &self,
        _config: &TakeoutConfig,
    ) -> Result<TakeoutSessionId, ProtocolError> {
        Ok(TakeoutSessionId(42))
    }

    async fn finish_takeout(
        &self,
        _id: TakeoutSessionId,
        _success: bool,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get_self_user(&self) -> Result<Option<UserSummary>, ProtocolError> {
        Ok(None)
    }

    async fn log_out(&self) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn request_login_code(
        &self,
        _phone: &str,
        _api_hash: &str,
    ) -> Result<CodeToken, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn sign_in_code(
        &self,
        _token: &CodeToken,
        _code: &str,
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn password_challenge(&self) -> Result<PasswordChallenge, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn check_password(
        &self,
        _challenge: &PasswordChallenge,
        _password: &[u8],
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn export_login_token(
        &self,
        _api_hash: &str,
        _except_ids: &[i64],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn import_login_token(
        &self,
        _dc_id: i32,
        _token: &[u8],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("unused".into()))
    }

    async fn set_proxy(&self, _proxy: ProxyConfig) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn ntp_offset(&self, _server: &str) -> Result<i64, ProtocolError> {
        Ok(0)
    }

    async fn snapshot_session(&self) -> Result<SessionSnapshot, ProtocolError> {
        Ok(TdlSession::new(1).export_snapshot())
    }
}

#[async_trait]
impl MediaPool for AdversarialMock {
    async fn acquire_lane(
        &self,
        dc_id: i32,
        _purpose: MediaLanePurpose,
    ) -> Result<LaneLease, ProtocolError> {
        let next_err = {
            let mut guard = self.acquire_lane_errors.lock().await;
            if guard.is_empty() {
                None
            } else {
                Some(guard.remove(0))
            }
        };
        if let Some(err) = next_err {
            return Err(err);
        }
        Ok(LaneLease::new(
            dc_id,
            0,
            true,
            1,
            Arc::new(AtomicUsize::new(0)),
        ))
    }

    async fn get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError> {
        let next_err = {
            let mut guard = self.get_file_errors.lock().await;
            if guard.is_empty() {
                None
            } else {
                Some(guard.remove(0))
            }
        };
        if let Some(err) = next_err {
            return Err(err);
        }
        if cdn_supported && !self.disable_cdn_redirect {
            return Err(ProtocolError::CdnRedirect(Box::new(CdnRedirectInfo {
                dc_id: 203,
                file_token: vec![7, 8, 9],
                encryption_key: [0x11; 32],
                encryption_iv: [0x22; 16],
                file_hashes: Vec::new(),
                location: Some(location.clone()),
            })));
        }
        let start = offset as usize;
        if start >= self.payload.len() {
            return Ok(DownloadChunk {
                offset,
                bytes: Vec::new(),
                file_type: "bin".to_string(),
                mtime: 1_700_000_000,
            });
        }
        let end = (start + limit as usize).min(self.payload.len());
        Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            file_type: "bin".to_string(),
            mtime: 1_700_000_000,
        })
    }

    async fn get_cdn_file_chunk(
        &self,
        _redirect: &CdnRedirectInfo,
        _master_dc_id: i32,
        offset: u64,
        limit: i32,
        _precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        if self.cdn_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            match self.cdn_flood_dc {
                MutexFloodMode::None => {}
                MutexFloodMode::CdnDc203Tagged => {
                    self.cdn_flood_notify.notify_waiters();
                    return Err(ProtocolError::DcFloodWait {
                        dc_id: 203,
                        seconds: 1,
                        premium: false,
                    });
                }
                MutexFloodMode::CdnPlainFlood => {
                    self.cdn_flood_notify.notify_waiters();
                    return Err(ProtocolError::FloodWait {
                        seconds: 1,
                        premium: false,
                    });
                }
                MutexFloodMode::MasterDc2Tagged => {
                    self.cdn_flood_notify.notify_waiters();
                    return Err(ProtocolError::DcFloodWait {
                        dc_id: 2,
                        seconds: 1,
                        premium: false,
                    });
                }
            }
        }
        let start = offset as usize;
        let end = (start + limit as usize).min(self.payload.len());
        Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            file_type: "cdn".to_string(),
            mtime: 0,
        })
    }

    async fn save_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _total_parts: i32,
        _bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        MediaPoolMetrics::default()
    }
}

async fn open_mock_engine(mock: Arc<AdversarialMock>) -> (tempfile::TempDir, EngineHandle) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;

    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        mock.clone() as Arc<dyn MtprotoBackend>,
        mock as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");
    (tmp, engine)
}

#[tokio::test]
async fn g02_scheduler_cdn_flood_wait_attributes_cooldown_and_aimd_to_redirect_dc() {
    for mode in [
        MutexFloodMode::CdnDc203Tagged,
        MutexFloodMode::CdnPlainFlood,
    ] {
        let payload = vec![0x5Au8; 65_536];
        let notify = Arc::new(Notify::new());
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            cdn_flood_dc: mode,
            cdn_flood_notify: Arc::clone(&notify),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let mut events = engine.subscribe();

        let dl_dir = tmp.path().join("dl");
        let req = KernelDownloadRequest {
            task_id: None,
            namespace: Namespace::default(),
            media: MediaDescriptor {
                file_name: Some("cdn_flood.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: FileLocation::Document {
                    dc_id: 2,
                    id: 9901,
                    access_hash: 555_555,
                    file_reference: vec![1, 2, 3],
                    thumb_size: None,
                },
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
            base_dir: dl_dir,
            relative_path: "cdn_flood.bin".into(),
            create_base_dir: true,
            overwrite: true,
            restart: false,
            pause_on_cancel: true,
            takeout: None,
        };

        let res = engine
            .run_download(req, engine.cancel_token())
            .await
            .expect("CDN download should recover after 1s flood wait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

        let mut saw_203 = false;
        let mut saw_2 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait {
                dc_id: Some(dc), ..
            } = ev
            {
                if dc == 203 {
                    saw_203 = true;
                }
                if dc == 2 {
                    saw_2 = true;
                }
            }
        }
        assert!(saw_203, "expected RateLimitWait on CDN DC 203 ({mode:?})");
        assert!(
            !saw_2,
            "master DC 2 must NOT receive CDN getCdnFile RateLimitWait ({mode:?})"
        );
        // AIMD cwnd reduced on 203 (2 -> 1), untouched on 2 (still 2)
        assert_eq!(engine.pool().adaptive().target_workers(203, 4), 1);
        assert_eq!(engine.pool().adaptive().target_workers(2, 4), 2);

        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn g02_scheduler_master_dc_hash_or_reupload_flood_targets_master_dc() {
    let payload = vec![0x7Bu8; 16_384];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::MasterDc2Tagged,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let mut events = engine.subscribe();

    let req = KernelDownloadRequest {
        task_id: None,
        namespace: Namespace::default(),
        media: MediaDescriptor {
            file_name: Some("cdn_master_flood.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: FileLocation::Document {
                dc_id: 2,
                id: 9902,
                access_hash: 555_555,
                file_reference: vec![1, 2, 3],
                thumb_size: None,
            },
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
        base_dir: tmp.path().join("dl"),
        relative_path: "cdn_master_flood.bin".into(),
        create_base_dir: true,
        overwrite: true,
        restart: false,
        pause_on_cancel: true,
        takeout: None,
    };

    let res = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("should recover after master DC flood wait");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

    let mut saw_2 = false;
    let mut saw_203 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 2 {
                saw_2 = true;
            }
            if dc == 203 {
                saw_203 = true;
            }
        }
    }
    assert!(
        saw_2,
        "master DC 2 should receive hash/reupload RateLimitWait"
    );
    assert!(
        !saw_203,
        "CDN DC 203 should NOT receive master DC RateLimitWait"
    );
    assert_eq!(engine.pool().adaptive().target_workers(2, 4), 1);

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g02_serve_range_reader_cdn_flood_attributes_cooldown_to_redirect_dc() {
    let payload = vec![0x3Cu8; 32_768];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::CdnDc203Tagged,
        ..AdversarialMock::default()
    });
    let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let mut events = engine.subscribe();

    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 11,
        file_name: "serve_cdn.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("serve_cdn.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: FileLocation::Document {
                dc_id: 2,
                id: 9903,
                access_hash: 555_555,
                file_reference: vec![1, 2, 3],
                thumb_size: None,
            },
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = engine.open_serve_reader(entry);
    let data = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await
        .expect("serve range read should recover after CDN flood wait");
    assert_eq!(data.as_ref(), payload.as_slice());

    let mut saw_203 = false;
    let mut saw_2 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 203 {
                saw_203 = true;
            }
            if dc == 2 {
                saw_2 = true;
            }
        }
    }
    assert!(saw_203, "ServeMediaRangeReader must wait on CDN DC 203");
    assert!(!saw_2, "ServeMediaRangeReader must NOT cool master DC 2");

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g06_dl_and_chat_metadata_rpcs_retry_on_flood_and_preserve_permission_skip() {
    let payload = vec![0x99u8; 8192];
    let expected_sha = Sha256::digest(&payload);
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        cdn_flood_dc: MutexFloodMode::None,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let cancel = CancelToken::new();

    // 1. submit_download: hits FloodWait on resolve_peer, get_linked_chat, and get_messages
    let dl_dir = tmp.path().join("dl_g06");
    let dl_res = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/2001/11?comment=12".to_string()],
                ..DownloadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("submit_download should retry metadata flood waits");
    assert_eq!(dl_res.completed.len(), 1);
    let got_bytes = std::fs::read(&dl_res.completed[0].destination).expect("read dl");
    assert_eq!(Sha256::digest(&got_bytes), expected_sha);

    // 2. list_chats: hits FloodWait on list_dialogs and list_forum_topics
    let chats = engine
        .list_chats(&cancel)
        .await
        .expect("list_chats should retry flood waits");
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].topics.len(), 1);

    // 3. export_chat (history & replies): hits FloodWait on get_history and get_replies
    let hist_out = tmp.path().join("hist.json");
    let hist = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("advchan".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                output: hist_out,
                ..ChatExportOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("export_chat history should retry flood wait");
    assert_eq!(hist.exported_count, 1);

    let rep_out = tmp.path().join("replies.json");
    let rep = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("advchan".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                thread: Some(5),
                output: rep_out,
                ..ChatExportOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("export_chat replies should retry flood wait");
    assert_eq!(rep.exported_count, 1);

    // 4. export_users: hits FloodWait on list_participants AND preserves PermissionDenied bucket skip
    let users_out = tmp.path().join("users.json");
    let users = engine
        .export_users(
            ChatUsersOptions {
                chat: "advchan".to_string(),
                output: users_out,
                raw: false,
            },
            cancel,
        )
        .await
        .expect("export_users should retry flood wait and skip PermissionDenied bucket");
    assert_eq!(users.users_count, 1);
    assert_eq!(users.skipped_buckets, vec!["kicked".to_string()]);

    assert!(mock.resolve_peer_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_messages_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_linked_chat_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_dialogs_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_topics_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_history_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.get_replies_calls.load(Ordering::Acquire) >= 2);
    assert!(mock.list_participants_calls.load(Ordering::Acquire) >= 2);

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g07_file_ref_refresh_flood_wait_recovers_without_burning_refresh_budget() {
    let payload = vec![0x4Du8; 32_768];
    let origin = OriginRef::Message {
        peer: AdversarialMock::channel_peer(),
        message_id: 11,
    };
    let loc = FileLocation::Document {
        dc_id: 2,
        id: 9911,
        access_hash: 555_555,
        file_reference: vec![9, 9, 9],
        thumb_size: None,
    };

    // 1. Known-size download: FILE_REFERENCE_EXPIRED + 2x untagged FloodWait(1) on refresh
    //    must succeed even with max_file_ref_refreshes = 1 and record cooldown on home_dc (1).
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![
                ProtocolError::FloodWait {
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::FloodWait {
                    seconds: 1,
                    premium: false,
                },
            ]),
            ..AdversarialMock::default()
        });
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        };
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open storage");
        let secrets = SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly)
            .expect("open secrets");
        let mut cfg = EngineConfig::from_app_config(app).expect("cfg");
        cfg.disk.progress_emit_interval = Duration::ZERO;
        cfg.max_file_ref_refreshes = 1;
        let engine = EngineHandle::open(
            cfg,
            storage,
            secrets,
            mock.clone() as Arc<dyn MtprotoBackend>,
            mock.clone() as Arc<dyn MediaPool>,
        )
        .await
        .expect("open");
        let mut events = engine.subscribe();

        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some("fr_flood.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(payload.len() as u64),
                        location: loc.clone(),
                        origin: origin.clone(),
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: tmp.path().join("dl"),
                    relative_path: "fr_flood.bin".into(),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("known-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        assert_eq!(mock.refresh_file_ref_calls.load(Ordering::Acquire), 3);

        let mut saw_home_dc_1 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait { dc_id: Some(1), .. } = ev {
                saw_home_dc_1 = true;
            }
        }
        assert!(
            saw_home_dc_1,
            "refresh_file_reference FloodWait must attribute cooldown to home_dc (1)"
        );
        engine.shutdown().await.expect("shutdown");
    }

    // 2. Unknown-size download (`size: None`): FILE_REFERENCE_EXPIRED + FloodWait(1)
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some("fr_unknown.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: None,
                        location: loc.clone(),
                        origin: origin.clone(),
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: tmp.path().join("dl_unk"),
                    relative_path: "fr_unknown.bin".into(),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size download should recover from refresh FloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        engine.shutdown().await.expect("shutdown");
    }

    // 3. ServeMediaRangeReader: FILE_REFERENCE_EXPIRED + FloodWait(1) on refresh
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            get_file_errors: TokioMutex::new(vec![ProtocolError::FileReferenceExpired]),
            refresh_file_ref_errors: TokioMutex::new(vec![ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let entry = ServeMediaEntry {
            dialog_id: 2001,
            message_id: 11,
            file_name: "fr_serve.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: payload.len() as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("fr_serve.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: loc,
                origin,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader(entry);
        let got = reader
            .read_range(0, payload.len(), &engine.cancel_token())
            .await
            .expect("serve range read should recover from refresh FloodWait");
        assert_eq!(got.as_ref(), payload.as_slice());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn g07_acquire_lane_dc_flood_wait_recovers_in_download_upload_and_serve() {
    let payload = vec![0x33u8; 16_384];
    let loc = FileLocation::Document {
        dc_id: 2,
        id: 9912,
        access_hash: 555_555,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    // 1. Download (known-size) with home_dc (1) exportAuthorization + foreign dc (2) importAuthorization floods
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![
                ProtocolError::DcFloodWait {
                    dc_id: 1,
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::DcFloodWait {
                    dc_id: 2,
                    seconds: 1,
                    premium: false,
                },
            ]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let mut events = engine.subscribe();
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some("acq_dl.bin".into()),
                        mime_type: None,
                        size: Some(payload.len() as u64),
                        location: loc.clone(),
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: tmp.path().join("dl_acq"),
                    relative_path: "acq_dl.bin".into(),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("download should retry acquire_lane DcFloodWait");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

        let mut saw_dc1 = false;
        let mut saw_dc2 = false;
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::RateLimitWait {
                dc_id: Some(dc), ..
            } = ev
            {
                if dc == 1 {
                    saw_dc1 = true;
                }
                if dc == 2 {
                    saw_dc2 = true;
                }
            }
        }
        assert!(saw_dc1, "expected RateLimitWait on home DC 1");
        assert!(saw_dc2, "expected RateLimitWait on foreign DC 2");
        engine.shutdown().await.expect("shutdown");
    }

    // 2. Upload with acquire_lane DcFloodWait
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![ProtocolError::DcFloodWait {
                dc_id: 1,
                seconds: 1,
                premium: false,
            }]),
            ..AdversarialMock::default()
        });
        let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let up_src = tmp.path().join("up_acq.bin");
        std::fs::write(&up_src, &payload).expect("write upload src");
        let up_res = engine
            .run_upload(
                KernelUploadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    source_path: up_src,
                    upload_name: "up_acq.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    is_photo: false,
                    caption: String::new(),
                    restart: false,
                },
                engine.cancel_token(),
            )
            .await
            .expect("upload should retry acquire_lane DcFloodWait");
        assert_eq!(up_res.total_bytes, payload.len() as u64);
        engine.shutdown().await.expect("shutdown");
    }

    // 3. ServeMediaRangeReader with acquire_lane DcFloodWait
    {
        let mock = Arc::new(AdversarialMock {
            payload: payload.clone(),
            disable_cdn_redirect: true,
            acquire_lane_errors: TokioMutex::new(vec![
                ProtocolError::DcFloodWait {
                    dc_id: 1,
                    seconds: 1,
                    premium: false,
                },
                ProtocolError::DcFloodWait {
                    dc_id: 2,
                    seconds: 1,
                    premium: false,
                },
            ]),
            ..AdversarialMock::default()
        });
        let (_tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
        let entry = ServeMediaEntry {
            dialog_id: 2001,
            message_id: 11,
            file_name: "acq_serve.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: payload.len() as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("acq_serve.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(payload.len() as u64),
                location: loc,
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader(entry);
        let got = reader
            .read_range(0, payload.len(), &engine.cancel_token())
            .await
            .expect("serve range read should retry acquire_lane DcFloodWait");
        assert_eq!(got.as_ref(), payload.as_slice());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn g07_and_g08_real_cluster_protocol_tagging_numeric_resolve_and_noforwards_forward() {
    const TL_HELP_GET_CONFIG: u32 = 0xC4F9_186B;
    const TL_AUTH_EXPORT_AUTHORIZATION: u32 = 0xE5BF_FFCD;
    const TL_AUTH_IMPORT_AUTHORIZATION: u32 = 0xA57A_7DAD;
    const TL_CHANNELS_GET_CHANNELS: u32 = 0x0A7F_6BBB;
    const TL_MESSAGES_GET_DIALOGS: u32 = 0xA0F4_CB4F;

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(32_768, 0x5A);
    let loc = cluster
        .seed_file(50_701, payload.clone())
        .await
        .with_dc_id(2);
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Restricted Channel".into(),
            username: Some("restr2001".into()),
            broadcast: true,
            megagroup: false,
            noforwards: true,
            forum: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 11,
            peer_id: 2001,
            grouped_id: None,
            text: "restricted media".into(),
            file_id: 50_701,
            file_name: "g07_g08.bin".into(),
            dc_id: 2,
            file_ref: vec![1, 2, 3],
        })
        .await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let mut cfg = EngineConfig::from_app_config(app).expect("cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                endpoint_override: Some((1, cluster.dc1_primary.addr)),
                test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
                test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
                ..cfg.to_backend_config()
            },
        )
        .await
        .expect("connect"),
    );
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");
    let mut events = engine.subscribe();

    // 1. real TL exportAuthorization (home DC 1) + importAuthorization (foreign DC 2) + help.getConfig (home DC 1)
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_HELP_GET_CONFIG, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_AUTH_EXPORT_AUTHORIZATION, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_AUTH_IMPORT_AUTHORIZATION, vec![(1, false)]);
        })
        .await;

    let dl_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("real_g07.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Message {
                        peer: ProtoPeerRef {
                            id: 2001,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(200_111),
                        },
                        message_id: 11,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: tmp.path().join("dl_real_g07"),
                relative_path: "real_g07.bin".into(),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("foreign-DC download should recover across help.getConfig, exportAuthorization, importAuthorization FloodWaits");
    assert_eq!(std::fs::read(&dl_res.destination).expect("read"), payload);

    let mut saw_dc1 = false;
    let mut saw_dc2 = false;
    while let Ok(ev) = events.try_recv() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = ev
        {
            if dc == 1 {
                saw_dc1 = true;
            }
            if dc == 2 {
                saw_dc2 = true;
            }
        }
    }
    assert!(
        saw_dc1,
        "expected home DC 1 RateLimitWait for getConfig/exportAuthorization"
    );
    assert!(
        saw_dc2,
        "expected foreign DC 2 RateLimitWait for importAuthorization"
    );

    // 2. resolve_peer(NumericId(2001)) must propagate FloodWait instead of returning NotFound,
    //    so export_chat -c 2001 retries and succeeds.
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_CHANNELS_GET_CHANNELS, vec![(1, false)]);
            f.constructor_flood_waits
                .insert(TL_MESSAGES_GET_DIALOGS, vec![(1, false)]);
        })
        .await;
    let export_out = tmp.path().join("g08_numeric.json");
    let exported = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("2001".to_string()),
                export_type: ChatExportType::Last { count: 10 },
                output: export_out,
                ..ChatExportOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export_chat by numeric ID must retry FloodWait instead of failing NotFound");
    assert_eq!(exported.exported_count, 1);

    // 3. submit_forward dry-run on noforwards=true channel with FloodWait on messages.getDialogs
    //    must retry and plan ForwardMode::Clone (never Direct) with populated From metadata.
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(TL_MESSAGES_GET_DIALOGS, vec![(1, false)]);
        })
        .await;
    let fwd = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/restr2001/11".to_string()],
                to: Some("restr2001".to_string()),
                dry_run: true,
                ..ForwardOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward dry-run should retry list_dialogs FloodWait");
    assert_eq!(fwd.dry_run_items.len(), 1);
    assert_eq!(fwd.dry_run_items[0].mode, ForwardMode::Clone);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn g11_resolve_peer_propagates_errors_and_rejects_invalid_targets() {
    let payload = vec![0x42u8; 4096];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        disable_cdn_redirect: true,
        skip_initial_faults: true,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let cancel = CancelToken::new();

    // 1. forward --to unambiguous & bare uncached peer targets under AuthKeyDuplicated -> AuthRequired
    for to_target in [
        "@uncached_chan",
        "https://t.me/uncached_chan",
        "tg://resolve?domain=uncached_chan",
        "987654321",
        "uncached_chan",
    ] {
        mock.resolve_peer_errors
            .lock()
            .await
            .push(ProtocolError::AuthKeyDuplicated);
        let err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/advchan/11".to_string()],
                    to: Some(to_target.to_string()),
                    dry_run: true,
                    ..ForwardOptions::default()
                },
                cancel.clone(),
            )
            .await
            .expect_err("AuthKeyDuplicated must propagate for --to peer target");
        assert!(
            matches!(err, EngineError::AuthError(_)),
            "expected AuthError for forward --to '{to_target}', got {err:?}"
        );
    }

    // 2. upload --chat nonexistent_peer under USERNAME_NOT_OCCUPIED -> NotFound
    let up_file = tmp.path().join("advchan.bin");
    std::fs::write(&up_file, &payload).expect("write upload sample");
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::NotFound("USERNAME_NOT_OCCUPIED".to_string()));
    let not_found_err = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file.clone()],
                chat: Some("nonexistent_peer".to_string()),
                ..UploadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect_err("USERNAME_NOT_OCCUPIED must propagate as NotFound");
    assert!(
        matches!(not_found_err, EngineError::NotFound(_)),
        "expected NotFound for upload --chat nonexistent_peer, got {not_found_err:?}"
    );

    // 3. Valid typed upload --chat and forward --to --topic succeed
    let up_ok = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file],
                chat: Some("advchan".to_string()),
                ..UploadOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("upload --chat advchan should succeed");
    assert_eq!(up_ok.uploaded.len(), 1);

    let fwd_ok = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/advchan/11".to_string()],
                to: Some("advchan".to_string()),
                topic_id: Some(4),
                dry_run: true,
                ..ForwardOptions::default()
            },
            cancel.clone(),
        )
        .await
        .expect("forward --to advchan --topic 4 should succeed");
    assert_eq!(fwd_ok.dry_run_count, 1);
    assert_eq!(fwd_ok.dry_run_items[0].topic_id, Some(4));

    // Malformed / expression-like peer strings fail fast with InvalidInput (not NotFound)
    for bad_target in ["1 + ", r#"{ Peer: "advchan" }"#, "From.ID", "@bad peer"] {
        let bad_err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/advchan/11".to_string()],
                    to: Some(bad_target.to_string()),
                    dry_run: true,
                    ..ForwardOptions::default()
                },
                cancel.clone(),
            )
            .await
            .expect_err("malformed peer target must fail");
        assert!(
            matches!(bad_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for '{bad_target}', got {bad_err:?}"
        );
    }

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn g12_dl_export_file_propagates_auth_required_without_numeric_id_fallback() {
    let payload = vec![0x61u8; 4096];
    let mock = Arc::new(AdversarialMock {
        payload: payload.clone(),
        disable_cdn_redirect: true,
        skip_initial_faults: true,
        ..AdversarialMock::default()
    });
    let (tmp, engine) = open_mock_engine(Arc::clone(&mock)).await;
    let export_path = tmp.path().join("g12_export.json");
    std::fs::write(
        &export_path,
        r#"{"id": 2001, "messages": [{"id": 11, "type": "message", "file": "g12.bin"}]}"#,
    )
    .expect("write export json");

    // 1x AuthKeyDuplicated on ChannelId(2001) must fail immediately with AuthRequired,
    // without falling back to LinkTarget::NumericId(2001).
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::AuthKeyDuplicated);

    let err = engine
        .submit_download(
            DownloadOptions {
                namespace: Namespace::new("g12_uncached").expect("ns"),
                dir: tmp.path().join("dl_auth"),
                sources: vec![export_path.display().to_string()],
                ..DownloadOptions::default()
            },
            CancelToken::new(),
        )
        .await
        .expect_err("AuthKeyDuplicated on ChannelId must not fall back to NumericId");
    assert!(
        matches!(err, EngineError::AuthError(_)),
        "expected AuthError, got {err:?}"
    );
    let recorded = mock.resolve_peer_targets.lock().await.clone();
    assert_eq!(recorded, vec![LinkTarget::ChannelId(2001)]);

    // Verify genuine NotFound on ChannelId(2001) still falls back to NumericId(2001) and succeeds.
    mock.resolve_peer_targets.lock().await.clear();
    mock.resolve_peer_errors
        .lock()
        .await
        .push(ProtocolError::NotFound("CHANNEL_INVALID".to_string()));
    let ok = engine
        .submit_download(
            DownloadOptions {
                namespace: Namespace::new("g12_fallback").expect("ns"),
                dir: tmp.path().join("dl_fallback"),
                sources: vec![export_path.display().to_string()],
                ..DownloadOptions::default()
            },
            CancelToken::new(),
        )
        .await
        .expect("NotFound on ChannelId should fall back to NumericId");
    assert_eq!(ok.completed.len(), 1);
    let recorded_fallback = mock.resolve_peer_targets.lock().await.clone();
    assert_eq!(
        recorded_fallback,
        vec![LinkTarget::ChannelId(2001), LinkTarget::NumericId(2001)]
    );

    engine.shutdown().await.expect("shutdown");
}

#[test]
fn tier5_adaptive_sub_4ms_min_rtt_backs_off_on_spikes_and_ignores_loopback_jitter() {
    let cfg = AdaptiveConfig {
        enabled: true,
        min_workers: 1,
        max_workers: 12,
        rtt_spike_factor_num: 5,
        rtt_spike_factor_den: 2,
        increase_streak: 4,
    };
    let ctrl = AdaptiveConcurrencyController::new(cfg);

    // 1. Sub-4ms loopback jitter (0ms..=3ms) must never falsely trigger RTT-spike backoff.
    for i in 0..28u64 {
        ctrl.on_chunk_success(1, Duration::from_millis(i % 4), 524_288);
    }
    assert_eq!(ctrl.target_workers(1, 12), 9);

    // 2. Ramp up on steady 2ms RTT (min_rtt == 2), then feed sustained 1000ms RTT spikes.
    for _ in 0..28 {
        ctrl.on_chunk_success(2, Duration::from_millis(2), 524_288);
    }
    let before = ctrl.target_workers(2, 12);
    assert_eq!(before, 9);
    for _ in 0..5 {
        ctrl.on_chunk_success(2, Duration::from_millis(1000), 524_288);
    }
    let after = ctrl.target_workers(2, 12);
    assert!(
        after < before,
        "expected target_workers to decrease from {before} after 1000ms spikes with min_rtt=2ms, got {after}"
    );
}
