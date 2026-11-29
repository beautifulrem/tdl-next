use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, Namespace, PeerIdKind, PeerRefData};
use tdl_engine::{EngineConfig, EngineHandle, KernelDownloadRequest};
use tdl_protocol::{
    AppConfigHints, AuthOutcome, CdnRedirectInfo, CodeToken, DcEndpointTable, DcOptionInfo,
    DialogSummary, DownloadChunk, ExportedAuth, FileLocation, ForumTopicSummary, ForwardRequest,
    HistoryQuery, LaneLease, LinkTarget, MediaLanePurpose, MediaPool, MediaPoolMetrics,
    MediaSummary, MessageSummary, MtprotoBackend, OriginRef, ParsedLink, ParticipantFilter,
    PasswordChallenge, ProtocolError, ProxyConfig, QrLoginStep, SendExistingMediaRequest,
    SendMediaRequest, SendTextRequest, SessionSnapshot, TakeoutConfig, TakeoutSessionId,
    UserSummary,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

/// Deterministic byte matching Go's `makeDeterministicPayload(size)`: `((offset*31 + 7) & 0xff)`.
#[inline]
pub fn deterministic_byte(offset: u64) -> u8 {
    (offset.wrapping_mul(31).wrapping_add(7) & 0xff) as u8
}

/// Fills `buf` with the deterministic payload pattern starting at `base_offset`.
pub fn fill_deterministic(buf: &mut [u8], base_offset: u64) {
    for (idx, b) in buf.iter_mut().enumerate() {
        *b = deterministic_byte(base_offset + idx as u64);
    }
}

/// Computes the exact SHA-256 of a `total_size` deterministic payload using only a 1 MiB buffer.
pub fn sha256_deterministic_stream(total_size: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut offset = 0u64;
    while offset < total_size {
        let len = (total_size - offset).min(buf.len() as u64) as usize;
        fill_deterministic(&mut buf[..len], offset);
        hasher.update(&buf[..len]);
        offset += len as u64;
    }
    hasher.finalize().into()
}

/// Streams a file on disk through SHA-256 using a 1 MiB buffer.
pub fn sha256_file_stream(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[derive(Debug, Clone, Default)]
pub struct BenchFaultConfig {
    pub chunk_delay: Option<Duration>,
    pub stall_every_n: u64,
    pub stall_delay: Option<Duration>,
    pub fail_file_id: Option<i64>,
    pub fail_offset: u64,
}

/// In-memory deterministic `MtprotoBackend + MediaPool` mirroring Go's `mockMTProtoInvoker`:
/// zero 1-4 GiB heap allocation (synthesizes chunks on demand from `(file_id, offset)`),
/// thread-safe atomic counters, and configurable per-chunk/per-file faults.
#[derive(Debug)]
pub struct BenchInMemBackend {
    home_dc: i32,
    default_file_size: u64,
    file_sizes: HashMap<i64, u64>,
    payload_override: Option<Arc<Vec<u8>>>,
    messages: HashMap<(i64, i32), MessageSummary>,
    faults: BenchFaultConfig,
    in_flight: Arc<AtomicUsize>,
    get_file_calls: AtomicU64,
    uploaded_parts: AtomicU64,
    uploaded_bytes: AtomicU64,
    lane_seq: AtomicU64,
}

impl BenchInMemBackend {
    pub fn new(default_file_size: u64) -> Self {
        Self {
            home_dc: 2,
            default_file_size,
            file_sizes: HashMap::new(),
            payload_override: None,
            messages: HashMap::new(),
            faults: BenchFaultConfig::default(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            get_file_calls: AtomicU64::new(0),
            uploaded_parts: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            lane_seq: AtomicU64::new(1),
        }
    }

    pub fn with_shared_payload(mut self, payload: Arc<Vec<u8>>) -> Self {
        self.default_file_size = payload.len() as u64;
        self.payload_override = Some(payload);
        self
    }

    pub fn with_faults(mut self, faults: BenchFaultConfig) -> Self {
        self.faults = faults;
        self
    }

    pub fn seed_message(
        &mut self,
        peer: PeerRefData,
        msg_id: i32,
        file_id: i64,
        size: u64,
        name: &str,
    ) {
        self.file_sizes.insert(file_id, size);
        let msg = MessageSummary {
            id: msg_id,
            peer: peer.clone(),
            from_id: Some(1001),
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: None,
            date: 1_704_110_400 + msg_id,
            text: format!("bench message {msg_id}"),
            media: Some(MediaSummary {
                file_name: Some(name.to_string()),
                mime_type: Some("application/octet-stream".to_string()),
                size: Some(size),
                location: FileLocation::Document {
                    dc_id: self.home_dc,
                    id: file_id,
                    access_hash: 2,
                    file_reference: vec![1],
                    thumb_size: None,
                },
                origin: OriginRef::Message {
                    peer: peer.clone(),
                    message_id: msg_id,
                },
                video_meta: None,
                audio_meta: None,
            }),
            views: Some(100),
            forwards: Some(0),
            mentioned: false,
            silent: false,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
            raw_json: None,
        };
        self.messages.insert((peer.id, msg_id), msg);
    }

    pub fn uploaded_parts(&self) -> u64 {
        self.uploaded_parts.load(Ordering::Acquire)
    }

    pub fn uploaded_bytes(&self) -> u64 {
        self.uploaded_bytes.load(Ordering::Acquire)
    }

    pub fn doc_location(&self, file_id: i64) -> FileLocation {
        FileLocation::Document {
            dc_id: self.home_dc,
            id: file_id,
            access_hash: 2,
            file_reference: vec![1],
            thumb_size: None,
        }
    }
}

#[async_trait]
impl MtprotoBackend for BenchInMemBackend {
    fn home_dc(&self) -> i32 {
        self.home_dc
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4431);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4432);
        Ok(DcEndpointTable::from_options(&[
            DcOptionInfo {
                id: 1,
                addr: addr1,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            DcOptionInfo {
                id: 2,
                addr: addr2,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
        ]))
    }

    async fn refresh_dc_config(&self) -> Result<DcEndpointTable, ProtocolError> {
        self.dc_options().await
    }

    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError> {
        Ok(AppConfigHints::default())
    }

    async fn export_auth(&self, _dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        Ok(ExportedAuth {
            id: 1,
            bytes: vec![1, 2, 3, 4],
        })
    }

    async fn import_auth(&self, _dc_id: i32, _auth: ExportedAuth) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError> {
        match target {
            LinkTarget::ChannelId(id) => Ok(PeerRefData {
                id: *id,
                kind: PeerIdKind::Channel,
                access_hash: Some(555),
            }),
            LinkTarget::NumericId(id) => Ok(PeerRefData {
                id: *id,
                kind: PeerIdKind::Channel,
                access_hash: Some(555),
            }),
            LinkTarget::Username(name) => Ok(PeerRefData {
                id: if name == "bench" { 1000 } else { 1001 },
                kind: PeerIdKind::Channel,
                access_hash: Some(555),
            }),
        }
    }

    async fn resolve_link(&self, link: &ParsedLink) -> Result<Vec<MessageSummary>, ProtocolError> {
        let peer = self.resolve_peer(&link.target).await?;
        let mut out = Vec::new();
        if let Some(msg) = self.messages.get(&(peer.id, link.message_id)) {
            out.push(msg.clone());
        }
        Ok(out)
    }

    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if let Some(msg) = self.messages.get(&(peer.id, id)) {
                out.push(msg.clone());
            }
        }
        Ok(out)
    }

    async fn get_history(
        &self,
        _peer: &PeerRefData,
        _query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        Ok(Vec::new())
    }

    async fn get_replies(
        &self,
        _peer: &PeerRefData,
        _msg_id: i32,
        _query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        Ok(Vec::new())
    }

    async fn get_linked_chat(
        &self,
        _peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        Ok(None)
    }

    async fn get_channel_summary(
        &self,
        _peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        Ok(None)
    }

    async fn refresh_file_reference(
        &self,
        _origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        Ok(Vec::new())
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        Ok(Vec::new())
    }

    async fn list_forum_topics(
        &self,
        _peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        Ok(Vec::new())
    }

    async fn list_participants(
        &self,
        _peer: &PeerRefData,
        _filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        Ok(Vec::new())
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
        Ok(TakeoutSessionId(1))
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
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn sign_in_code(
        &self,
        _token: &CodeToken,
        _code: &str,
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn password_challenge(&self) -> Result<PasswordChallenge, ProtocolError> {
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn check_password(
        &self,
        _challenge: &PasswordChallenge,
        _password: &[u8],
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn export_login_token(
        &self,
        _api_hash: &str,
        _except_ids: &[i64],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn import_login_token(
        &self,
        _dc_id: i32,
        _token: &[u8],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("bench mock".into()))
    }

    async fn set_proxy(&self, _proxy: ProxyConfig) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn ntp_offset(&self, _server: &str) -> Result<i64, ProtocolError> {
        Ok(0)
    }

    async fn snapshot_session(&self) -> Result<SessionSnapshot, ProtocolError> {
        Ok(SessionSnapshot {
            home_dc: self.home_dc,
            dc_options: Vec::new(),
            updates_state: tdl_protocol::SnapshotUpdatesState::default(),
            peers: Vec::new(),
            media_only_endpoints: HashMap::new(),
            cdn_endpoints: HashMap::new(),
        })
    }
}

#[async_trait]
impl MediaPool for BenchInMemBackend {
    async fn acquire_lane(
        &self,
        dc_id: i32,
        _purpose: MediaLanePurpose,
    ) -> Result<LaneLease, ProtocolError> {
        let tag = self.lane_seq.fetch_add(1, Ordering::Relaxed);
        Ok(LaneLease::new(
            dc_id,
            (tag as usize) % 4,
            true,
            tag,
            Arc::clone(&self.in_flight),
        ))
    }

    async fn get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError> {
        let n = self.get_file_calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(delay) = self.faults.chunk_delay {
            tokio::time::sleep(delay).await;
        }
        if self.faults.stall_every_n > 0
            && n.is_multiple_of(self.faults.stall_every_n)
            && let Some(stall) = self.faults.stall_delay
        {
            tokio::time::sleep(stall).await;
        }

        let file_id = match location {
            FileLocation::Document { id, .. } | FileLocation::Photo { id, .. } => *id,
            FileLocation::PeerPhoto { photo_id, .. } => *photo_id,
        };
        if let Some(fail_id) = self.faults.fail_file_id
            && file_id == fail_id
            && offset == self.faults.fail_offset
        {
            return Err(ProtocolError::ProtocolViolation("RPC_500_INTERNAL".into()));
        }

        let file_size = self
            .file_sizes
            .get(&file_id)
            .copied()
            .unwrap_or(self.default_file_size);
        let max_len = limit.max(0) as u64;
        let bytes = if offset >= file_size {
            Vec::new()
        } else {
            let take = max_len.min(file_size - offset) as usize;
            if let Some(ref shared) = self.payload_override {
                let start = offset as usize;
                let end = (start + take).min(shared.len());
                shared[start..end].to_vec()
            } else {
                let mut out = vec![0u8; take];
                fill_deterministic(&mut out, offset);
                out
            }
        };

        Ok(DownloadChunk {
            offset,
            bytes,
            file_type: "partial".to_string(),
            mtime: 1_700_000_000,
        })
    }

    async fn get_cdn_file_chunk(
        &self,
        _redirect: &CdnRedirectInfo,
        _master_dc_id: i32,
        _offset: u64,
        _limit: i32,
        _precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        Err(ProtocolError::NotFound(
            "cdn not used in in-mem bench".into(),
        ))
    }

    async fn save_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        self.uploaded_parts.fetch_add(1, Ordering::AcqRel);
        self.uploaded_bytes
            .fetch_add(bytes.len() as u64, Ordering::AcqRel);
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _total_parts: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        self.uploaded_parts.fetch_add(1, Ordering::AcqRel);
        self.uploaded_bytes
            .fetch_add(bytes.len() as u64, Ordering::AcqRel);
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        MediaPoolMetrics {
            total_lanes: 4,
            total_in_flight: self.in_flight.load(Ordering::Acquire),
            lanes_per_dc: HashMap::from([(self.home_dc, 4)]),
            media_only_dcs: vec![1, 2],
        }
    }
}

/// Opens an isolated `EngineHandle` using `EncryptedFileOnly` `SecretStore` (never touching OS Keychain).
pub async fn open_bench_engine(
    data_dir: &Path,
    mut app: AppConfig,
    backend: Arc<BenchInMemBackend>,
) -> Result<EngineHandle, Box<dyn std::error::Error>> {
    app.data_dir = data_dir.to_path_buf();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(data_dir)).await?;
    let secrets = SecretStore::open(data_dir, SecretBackendMode::EncryptedFileOnly)?;
    let cfg = EngineConfig::from_app_config(app)?;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        backend as Arc<dyn MediaPool>,
    )
    .await?;
    Ok(engine)
}

/// Builds a synthetic `result.json` matching Go's `writeSyntheticDesktopExport`.
pub fn write_synthetic_desktop_export(
    path: &Path,
    chat_id: i64,
    count: usize,
) -> std::io::Result<u64> {
    use std::io::{BufWriter, Write};

    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    writeln!(w, "{{")?;
    writeln!(w, " \"name\": \"Synthetic Bench Chat\",")?;
    writeln!(w, " \"type\": \"private_group\",")?;
    writeln!(w, " \"id\": {chat_id},")?;
    writeln!(w, " \"messages\": [")?;
    for i in 0..count {
        let id = i + 1;
        let comma = if i + 1 < count { "," } else { "" };
        if i % 2 == 0 {
            writeln!(
                w,
                "  {{\n   \"id\": {id},\n   \"type\": \"message\",\n   \"date\": \"2024-01-01T12:00:00\",\n   \"date_unixtime\": \"1704110400\",\n   \"from\": \"Alice\",\n   \"from_id\": \"user1\",\n   \"photo\": \"photos/photo_{id}.jpg\",\n   \"width\": 1280,\n   \"height\": 960,\n   \"text\": \"Photo caption {id}\"\n  }}{comma}"
            )?;
        } else {
            writeln!(
                w,
                "  {{\n   \"id\": {id},\n   \"type\": \"message\",\n   \"date\": \"2024-01-01T12:01:00\",\n   \"date_unixtime\": \"1704110460\",\n   \"from\": \"Bob\",\n   \"from_id\": \"user2\",\n   \"file\": \"files/clip_{id}.mp4\",\n   \"text\": \"Video caption {id}\"\n  }}{comma}"
            )?;
        }
    }
    writeln!(w, " ]")?;
    write!(w, "}}")?;
    w.flush()?;
    Ok(std::fs::metadata(path)?.len())
}

/// Builds `n` synthetic `MessageSummary` items matching Go's `makeSyntheticMessages`.
pub fn make_synthetic_messages(n: usize) -> Vec<MessageSummary> {
    let peer = PeerRefData {
        id: 1,
        kind: PeerIdKind::Chat,
        access_hash: None,
    };
    let mut msgs = Vec::with_capacity(n);
    for i in 0..n {
        let ext = if i % 3 == 0 { ".jpg" } else { ".mp4" };
        let size = 512 * 1024 + ((i as u64) % 8) * 512 * 1024;
        msgs.push(MessageSummary {
            id: (i + 1) as i32,
            peer: peer.clone(),
            from_id: Some(1000 + (i as i64 % 10)),
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: None,
            date: 1_704_110_400 + i as i32,
            text: format!("Synthetic message payload #{}", i + 1),
            media: Some(MediaSummary {
                file_name: Some(format!("media_{:04}{ext}", i + 1)),
                mime_type: Some("video/mp4".to_string()),
                size: Some(size),
                location: FileLocation::Document {
                    dc_id: 2,
                    id: 50_000 + i as i64,
                    access_hash: 123_456,
                    file_reference: vec![1, 2, 3, 4],
                    thumb_size: None,
                },
                origin: OriginRef::Unknown,
                video_meta: None,
                audio_meta: None,
            }),
            views: Some(100 + i as i32),
            forwards: Some((i % 17) as i32),
            mentioned: false,
            silent: i % 5 == 0,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
            raw_json: None,
        });
    }
    msgs
}

/// Default `Namespace` helper.
pub fn default_ns() -> Namespace {
    Namespace::default()
}

/// Builds a standard benchmark [`KernelDownloadRequest`] for `name` inside `base_dir`.
pub fn bench_download_request(
    base_dir: PathBuf,
    name: impl Into<String>,
    size: u64,
    location: FileLocation,
) -> KernelDownloadRequest {
    let name = name.into();
    KernelDownloadRequest {
        task_id: None,
        namespace: default_ns(),
        media: MediaDescriptor {
            file_name: Some(name.clone()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(size),
            location,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
        base_dir,
        relative_path: PathBuf::from(name),
        create_base_dir: false,
        overwrite: true,
        restart: true,
        pause_on_cancel: true,
        takeout: None,
    }
}
