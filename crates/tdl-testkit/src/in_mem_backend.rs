use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tdl_protocol::{
    AppConfigHints, AuthOutcome, CdnRedirectInfo, CodeToken, DcEndpointTable, DcOptionInfo,
    DialogSummary, DownloadChunk, ExportedAuth, FileLocation, ForumTopicSummary, ForwardRequest,
    HistoryQuery, LaneLease, LinkTarget, MediaPool, MediaPoolMetrics, MediaSummary, MessageSummary,
    MtprotoBackend, OriginRef, ParsedLink, ParticipantFilter, PasswordChallenge, PeerIdKind,
    PeerRefData, ProtocolError, ProxyConfig, QrLoginStep, SendExistingMediaRequest,
    SendMediaRequest, SendTextRequest, SessionSnapshot, SnapshotUpdatesState, TakeoutConfig,
    TakeoutSessionId, UserSummary, async_trait, validate_download_chunk,
};

/// Deterministic payload byte matching `((offset * 31 + 7) & 0xff)`.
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

/// Configurable chunk-delivery delay and failure injection for [`InMemBackend`].
#[derive(Debug, Clone, Default)]
pub struct InMemFaultConfig {
    pub chunk_delay: Option<Duration>,
    pub stall_every_n: u64,
    pub stall_delay: Option<Duration>,
    pub fail_file_id: Option<i64>,
    pub fail_offset: u64,
}

/// Pluggable per-RPC override hooks for [`InMemBackend`].
///
/// Any hook returning `None` falls through to [`InMemBackend`]'s default in-memory behavior.
#[async_trait]
pub trait InMemHooks: Send + Sync {
    async fn on_resolve_peer(
        &self,
        _target: &LinkTarget,
    ) -> Option<Result<PeerRefData, ProtocolError>> {
        None
    }

    async fn on_resolve_link(
        &self,
        _link: &ParsedLink,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        None
    }

    async fn on_get_messages(
        &self,
        _peer: &PeerRefData,
        _ids: &[i32],
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        None
    }

    async fn on_get_history(
        &self,
        _peer: &PeerRefData,
        _query: &HistoryQuery,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        None
    }

    async fn on_get_replies(
        &self,
        _peer: &PeerRefData,
        _msg_id: i32,
        _query: &HistoryQuery,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        None
    }

    async fn on_get_linked_chat(
        &self,
        _peer: &PeerRefData,
    ) -> Option<Result<Option<PeerRefData>, ProtocolError>> {
        None
    }

    async fn on_get_channel_summary(
        &self,
        _peer: &PeerRefData,
    ) -> Option<Result<Option<DialogSummary>, ProtocolError>> {
        None
    }

    async fn on_refresh_file_reference(
        &self,
        _origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        None
    }

    async fn on_list_dialogs(&self) -> Option<Result<Vec<DialogSummary>, ProtocolError>> {
        None
    }

    async fn on_list_forum_topics(
        &self,
        _peer: &PeerRefData,
    ) -> Option<Result<Vec<ForumTopicSummary>, ProtocolError>> {
        None
    }

    async fn on_list_participants(
        &self,
        _peer: &PeerRefData,
        _filter: &ParticipantFilter,
    ) -> Option<Result<Vec<UserSummary>, ProtocolError>> {
        None
    }

    async fn on_init_takeout(
        &self,
        _config: &TakeoutConfig,
    ) -> Option<Result<TakeoutSessionId, ProtocolError>> {
        None
    }

    async fn on_acquire_lane(&self, _dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
        None
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        _offset: u64,
        _limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        None
    }

    async fn on_get_cdn_file_chunk(
        &self,
        _redirect: &CdnRedirectInfo,
        _master_dc_id: i32,
        _offset: u64,
        _limit: i32,
        _precise: bool,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        None
    }
}

/// Default no-op hook implementation for [`InMemBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopInMemHooks;

#[async_trait]
impl InMemHooks for NoopInMemHooks {}

#[async_trait]
impl<H: InMemHooks> InMemHooks for Arc<H> {
    async fn on_resolve_peer(
        &self,
        target: &LinkTarget,
    ) -> Option<Result<PeerRefData, ProtocolError>> {
        (**self).on_resolve_peer(target).await
    }

    async fn on_resolve_link(
        &self,
        link: &ParsedLink,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        (**self).on_resolve_link(link).await
    }

    async fn on_get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        (**self).on_get_messages(peer, ids).await
    }

    async fn on_get_history(
        &self,
        peer: &PeerRefData,
        query: &HistoryQuery,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        (**self).on_get_history(peer, query).await
    }

    async fn on_get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: &HistoryQuery,
    ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
        (**self).on_get_replies(peer, msg_id, query).await
    }

    async fn on_get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Option<Result<Option<PeerRefData>, ProtocolError>> {
        (**self).on_get_linked_chat(peer).await
    }

    async fn on_get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Option<Result<Option<DialogSummary>, ProtocolError>> {
        (**self).on_get_channel_summary(peer).await
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        (**self).on_refresh_file_reference(origin).await
    }

    async fn on_list_dialogs(&self) -> Option<Result<Vec<DialogSummary>, ProtocolError>> {
        (**self).on_list_dialogs().await
    }

    async fn on_list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Option<Result<Vec<ForumTopicSummary>, ProtocolError>> {
        (**self).on_list_forum_topics(peer).await
    }

    async fn on_list_participants(
        &self,
        peer: &PeerRefData,
        filter: &ParticipantFilter,
    ) -> Option<Result<Vec<UserSummary>, ProtocolError>> {
        (**self).on_list_participants(peer, filter).await
    }

    async fn on_init_takeout(
        &self,
        config: &TakeoutConfig,
    ) -> Option<Result<TakeoutSessionId, ProtocolError>> {
        (**self).on_init_takeout(config).await
    }

    async fn on_acquire_lane(&self, dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
        (**self).on_acquire_lane(dc_id).await
    }

    async fn on_get_file_chunk(
        &self,
        lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        precise: bool,
        cdn_supported: bool,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        (**self)
            .on_get_file_chunk(
                lease,
                location,
                offset,
                limit,
                precise,
                cdn_supported,
                takeout_id,
            )
            .await
    }

    async fn on_get_cdn_file_chunk(
        &self,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        (**self)
            .on_get_cdn_file_chunk(redirect, master_dc_id, offset, limit, precise)
            .await
    }
}

/// Unified lightweight in-memory [`MtprotoBackend`] + [`MediaPool`] test/benchmark double
/// with deterministic on-demand payload synthesis, atomic counters, and pluggable [`InMemHooks`].
#[derive(Debug)]
pub struct InMemBackend<H = NoopInMemHooks> {
    home_dc: i32,
    dc_table: DcEndpointTable,
    default_file_size: u64,
    file_sizes: HashMap<i64, u64>,
    payload_override: Option<Arc<Vec<u8>>>,
    messages: HashMap<(i64, i32), MessageSummary>,
    faults: InMemFaultConfig,
    in_flight: Arc<AtomicUsize>,
    get_file_calls: AtomicU64,
    uploaded_parts: AtomicU64,
    uploaded_bytes: AtomicU64,
    lane_seq: AtomicU64,
    default_lanes: usize,
    media_only_dcs: Vec<i32>,
    hooks: H,
}

impl InMemBackend<NoopInMemHooks> {
    /// Creates a benchmark-oriented in-memory backend on DC 2 with DC 1/2 media endpoints.
    pub fn new(default_file_size: u64) -> Self {
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4431);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4432);
        let dc_table = DcEndpointTable::from_options(&[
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
        ]);
        Self {
            home_dc: 2,
            dc_table,
            default_file_size,
            file_sizes: HashMap::new(),
            payload_override: None,
            messages: HashMap::new(),
            faults: InMemFaultConfig::default(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            get_file_calls: AtomicU64::new(0),
            uploaded_parts: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            lane_seq: AtomicU64::new(1),
            default_lanes: 4,
            media_only_dcs: vec![1, 2],
            hooks: NoopInMemHooks,
        }
    }
}

impl<H: InMemHooks> InMemBackend<H> {
    /// Creates an in-memory backend backed by custom [`InMemHooks`].
    pub fn with_hooks(home_dc: i32, hooks: H) -> Self {
        Self {
            home_dc,
            dc_table: DcEndpointTable::default(),
            default_file_size: 0,
            file_sizes: HashMap::new(),
            payload_override: None,
            messages: HashMap::new(),
            faults: InMemFaultConfig::default(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            get_file_calls: AtomicU64::new(0),
            uploaded_parts: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            lane_seq: AtomicU64::new(1),
            default_lanes: 0,
            media_only_dcs: Vec::new(),
            hooks,
        }
    }

    pub fn with_shared_payload(mut self, payload: Arc<Vec<u8>>) -> Self {
        self.default_file_size = payload.len() as u64;
        self.payload_override = Some(payload);
        self
    }

    pub fn with_faults(mut self, faults: InMemFaultConfig) -> Self {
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
impl<H: InMemHooks> MtprotoBackend for InMemBackend<H> {
    fn home_dc(&self) -> i32 {
        self.home_dc
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(self.dc_table.clone())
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
        if let Some(res) = self.hooks.on_resolve_peer(target).await {
            return res;
        }
        match target {
            LinkTarget::ChannelId(id) | LinkTarget::NumericId(id) => Ok(PeerRefData {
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
        if let Some(res) = self.hooks.on_resolve_link(link).await {
            return res;
        }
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
        if let Some(res) = self.hooks.on_get_messages(peer, ids).await {
            return res;
        }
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
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_get_history(peer, &query).await {
            return res;
        }
        Ok(Vec::new())
    }

    async fn get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_get_replies(peer, msg_id, &query).await {
            return res;
        }
        Ok(Vec::new())
    }

    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        if let Some(res) = self.hooks.on_get_linked_chat(peer).await {
            return res;
        }
        Ok(None)
    }

    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_get_channel_summary(peer).await {
            return res;
        }
        Ok(None)
    }

    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_refresh_file_reference(origin).await {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_list_dialogs().await {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_list_forum_topics(peer).await {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        if let Some(res) = self.hooks.on_list_participants(peer, &filter).await {
            return res;
        }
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
        config: &TakeoutConfig,
    ) -> Result<TakeoutSessionId, ProtocolError> {
        if let Some(res) = self.hooks.on_init_takeout(config).await {
            return res;
        }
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
        Err(ProtocolError::NotFound("in-memory mock".into()))
    }

    async fn sign_in_code(
        &self,
        _token: &CodeToken,
        _code: &str,
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("in-memory mock".into()))
    }

    async fn password_challenge(&self) -> Result<PasswordChallenge, ProtocolError> {
        Err(ProtocolError::NotFound("in-memory mock".into()))
    }

    async fn check_password(
        &self,
        _challenge: &PasswordChallenge,
        _password: &[u8],
    ) -> Result<AuthOutcome, ProtocolError> {
        Err(ProtocolError::NotFound("in-memory mock".into()))
    }

    async fn export_login_token(
        &self,
        _api_hash: &str,
        _except_ids: &[i64],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("in-memory mock".into()))
    }

    async fn import_login_token(
        &self,
        _dc_id: i32,
        _token: &[u8],
    ) -> Result<QrLoginStep, ProtocolError> {
        Err(ProtocolError::NotFound("in-memory mock".into()))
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
            updates_state: SnapshotUpdatesState::default(),
            peers: Vec::new(),
            media_only_endpoints: HashMap::new(),
            cdn_endpoints: HashMap::new(),
        })
    }
}

#[async_trait]
impl<H: InMemHooks> MediaPool for InMemBackend<H> {
    async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        if let Some(res) = self.hooks.on_acquire_lane(dc_id).await {
            return res;
        }
        let tag = self.lane_seq.fetch_add(1, Ordering::Relaxed);
        let lane_idx = if self.default_lanes > 0 {
            (tag as usize) % self.default_lanes
        } else {
            0
        };
        Ok(LaneLease::new(
            dc_id,
            lane_idx,
            self.default_lanes > 0,
            tag,
            Arc::clone(&self.in_flight),
        ))
    }

    async fn get_file_chunk(
        &self,
        lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        precise: bool,
        cdn_supported: bool,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError> {
        // Same gate as `GrammersBackend::get_file_chunk`, so a planner bug fails here too.
        validate_download_chunk(offset, limit, precise)?;
        if let Some(res) = self
            .hooks
            .on_get_file_chunk(
                lease,
                location,
                offset,
                limit,
                precise,
                cdn_supported,
                takeout_id,
            )
            .await
        {
            return res;
        }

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
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        if let Some(res) = self
            .hooks
            .on_get_cdn_file_chunk(redirect, master_dc_id, offset, limit, precise)
            .await
        {
            return res;
        }
        Err(ProtocolError::ProtocolViolation(
            "cdn not configured in in-memory mock".into(),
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
        if self.default_lanes == 0 {
            return MediaPoolMetrics::default();
        }
        MediaPoolMetrics {
            total_lanes: self.default_lanes,
            total_in_flight: self.in_flight.load(Ordering::Acquire),
            lanes_per_dc: HashMap::from([(self.home_dc, self.default_lanes)]),
            media_only_dcs: self.media_only_dcs.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_file_chunk_rejects_chunk_specs_the_real_backend_rejects() {
        let backend = InMemBackend::new(4 * 1024 * 1024);
        let lease = backend.acquire_lane(2).await.expect("lane");
        let loc = FileLocation::Document {
            id: 1,
            access_hash: 0,
            file_reference: Vec::new(),
            dc_id: 2,
            thumb_size: None,
        };
        for (offset, limit, precise) in [
            (0, 1_048_576, false),
            (0, 0, false),
            (100, 4096, false),
            (1_044_480, 8192, false),
            (1_047_552, 2048, true),
        ] {
            let res = backend
                .get_file_chunk(&lease, &loc, offset, limit, precise, false, None)
                .await;
            assert!(
                matches!(res, Err(ProtocolError::InvalidChunkSpec(_))),
                "({offset}, {limit}, precise={precise}) must be rejected, got {:?}",
                res.map(|chunk| chunk.bytes.len())
            );
        }

        let chunk = backend
            .get_file_chunk(&lease, &loc, 524_288, 524_288, false, false, None)
            .await
            .expect("a valid 512 KiB chunk is served");
        assert_eq!(chunk.bytes.len(), 524_288);
    }
}
