#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tdl_core::{AppConfig, LinkTarget, OriginRef, PeerIdKind};
use tdl_engine::{EngineConfig, EngineHandle};
use tdl_protocol::{
    AppConfigHints, AuthOutcome, CdnRedirectInfo, CodeToken, DcEndpointTable, DialogSummary,
    DownloadChunk, ExportedAuth, FileLocation, ForumTopicSummary, ForwardRequest, HistoryQuery,
    LaneLease, MediaLanePurpose, MediaPool, MediaPoolMetrics, MediaSummary, MessageSummary,
    MtprotoBackend, ParsedLink, ParticipantFilter, PasswordChallenge, PeerRefData as ProtoPeerRef,
    ProtocolError, ProxyConfig, QrLoginStep, SendExistingMediaRequest, SendMediaRequest,
    SendTextRequest, SessionSnapshot, TakeoutConfig, TakeoutSessionId, TdlSession, UserSummary,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tempfile::tempdir;
use tokio::sync::{Mutex as TokioMutex, Notify};

#[derive(Debug, Default)]
pub struct AdversarialMock {
    pub payload: Vec<u8>,
    pub cdn_calls: AtomicUsize,
    pub cdn_flood_dc: MutexFloodMode,
    pub cdn_flood_notify: Arc<Notify>,

    // fault counters (first call returns FloodWait(1), subsequent calls succeed)
    pub resolve_peer_calls: AtomicUsize,
    pub get_messages_calls: AtomicUsize,
    pub get_linked_chat_calls: AtomicUsize,
    pub list_dialogs_calls: AtomicUsize,
    pub list_topics_calls: AtomicUsize,
    pub get_history_calls: AtomicUsize,
    pub get_replies_calls: AtomicUsize,
    pub list_participants_calls: AtomicUsize,

    // fault injection queues
    pub disable_cdn_redirect: bool,
    pub acquire_lane_errors: TokioMutex<Vec<ProtocolError>>,
    pub get_file_errors: TokioMutex<Vec<ProtocolError>>,
    pub refresh_file_ref_errors: TokioMutex<Vec<ProtocolError>>,
    pub refresh_file_ref_calls: AtomicUsize,

    // fault injection controls
    pub skip_initial_faults: bool,
    pub resolve_peer_errors: TokioMutex<Vec<ProtocolError>>,
    pub resolve_peer_targets: TokioMutex<Vec<LinkTarget>>,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum MutexFloodMode {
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
    pub(crate) fn channel_peer() -> ProtoPeerRef {
        ProtoPeerRef {
            id: 2001,
            kind: PeerIdKind::Channel,
            access_hash: Some(200_111),
        }
    }

    pub(crate) fn linked_peer() -> ProtoPeerRef {
        ProtoPeerRef {
            id: 2002,
            kind: PeerIdKind::Channel,
            access_hash: Some(200_222),
        }
    }

    pub(crate) fn sample_message(&self, peer: &ProtoPeerRef, id: i32) -> MessageSummary {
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

pub async fn open_mock_engine(mock: Arc<AdversarialMock>) -> (tempfile::TempDir, EngineHandle) {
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
