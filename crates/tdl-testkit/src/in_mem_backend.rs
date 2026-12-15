use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tdl_protocol::{
    AppConfigHints, AuthBackend, AuthOutcome, CdnRedirectInfo, ChatBackend, CodeToken,
    ConnectionBackend, DcEndpointTable, DialogSummary, DownloadChunk, FileLocation,
    ForumTopicSummary, ForwardRequest, HistoryQuery, LaneLease, LinkTarget, MediaPool,
    MediaPoolMetrics, MediaSummary, MessageSender, MessageSummary, OriginRef, ParticipantFilter,
    PasswordChallenge, PeerIdKind, PeerRefData, ProtocolError, ProxyConfig, QrLoginStep,
    SendExistingMediaRequest, SendMediaRequest, SendTextRequest, SessionSnapshot,
    SnapshotUpdatesState, TakeoutBackend, TakeoutConfig, TakeoutSessionId, UserSummary,
    async_trait, validate_download_chunk,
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
    async fn on_log_out(&self) -> Option<Result<(), ProtocolError>> {
        None
    }

    async fn on_resolve_peer(
        &self,
        _target: &LinkTarget,
    ) -> Option<Result<PeerRefData, ProtocolError>> {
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

    async fn on_finish_takeout(
        &self,
        _id: TakeoutSessionId,
        _success: bool,
    ) -> Option<Result<(), ProtocolError>> {
        None
    }

    async fn on_acquire_lane(&self, _dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
        None
    }

    async fn on_save_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _bytes: &[u8],
    ) -> Option<Result<(), ProtocolError>> {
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

/// Unified lightweight in-memory [`tdl_protocol::MtprotoBackend`] + [`MediaPool`] test/benchmark double
/// with deterministic on-demand payload synthesis, atomic counters, and pluggable [`InMemHooks`].
pub struct InMemBackend {
    home_dc: i32,
    dc_table: DcEndpointTable,
    default_file_size: u64,
    file_sizes: HashMap<i64, u64>,
    payload_override: Option<Arc<Vec<u8>>>,
    peers: HashMap<(PeerIdKind, i64), PeerRefData>,
    messages: HashMap<(PeerIdKind, i64, i32), MessageSummary>,
    faults: InMemFaultConfig,
    in_flight: Arc<AtomicUsize>,
    get_file_calls: AtomicU64,
    uploaded_parts: AtomicU64,
    uploaded_bytes: AtomicU64,
    lane_seq: AtomicU64,
    default_lanes: usize,
    media_only_dcs: Vec<i32>,
    hooks: Option<Arc<dyn InMemHooks>>,
}

impl std::fmt::Debug for InMemBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemBackend")
            .field("home_dc", &self.home_dc)
            .field("default_file_size", &self.default_file_size)
            .finish_non_exhaustive()
    }
}

impl InMemBackend {
    /// Creates a benchmark-oriented in-memory backend on DC 2 with DC 1/2 media endpoints.
    pub fn new(default_file_size: u64) -> Self {
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4431);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4432);
        let dc_table = DcEndpointTable {
            media_only_v4: HashMap::from([(1, addr1), (2, addr2)]),
            ..DcEndpointTable::default()
        };
        Self {
            dc_table,
            default_file_size,
            default_lanes: 4,
            media_only_dcs: vec![1, 2],
            ..Self::empty(2, None)
        }
    }

    /// Creates an in-memory backend backed by custom [`InMemHooks`].
    pub fn with_hooks(home_dc: i32, hooks: Arc<dyn InMemHooks>) -> Self {
        Self::empty(home_dc, Some(hooks))
    }

    fn empty(home_dc: i32, hooks: Option<Arc<dyn InMemHooks>>) -> Self {
        Self {
            home_dc,
            dc_table: DcEndpointTable::default(),
            default_file_size: 0,
            file_sizes: HashMap::new(),
            payload_override: None,
            peers: HashMap::new(),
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
            date: 1_704_110_400_i32.saturating_add(msg_id),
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
        };
        self.messages.insert((peer.kind, peer.id, msg_id), msg);
        self.peers.insert((peer.kind, peer.id), peer);
    }

    fn numeric_peer(&self, raw: i64) -> Result<(PeerIdKind, i64), ProtocolError> {
        let id = raw
            .checked_abs()
            .filter(|id| *id != 0)
            .ok_or_else(|| ProtocolError::NotFound(format!("peer {raw} not found")))?;
        if raw < -1_000_000_000_000 {
            return Ok((PeerIdKind::Channel, id - 1_000_000_000_000));
        }
        if raw < 0 {
            return Ok((PeerIdKind::Chat, id));
        }
        let mut kinds = [PeerIdKind::User, PeerIdKind::Chat, PeerIdKind::Channel]
            .into_iter()
            .filter(|kind| self.peers.contains_key(&(*kind, id)));
        // Unseeded benchmark destinations use a synthetic channel.
        let kind = kinds.next().unwrap_or(PeerIdKind::Channel);
        if kinds.next().is_some() {
            return Err(ProtocolError::InvalidInput(format!(
                "ambiguous peer ID {id}"
            )));
        }
        Ok((kind, id))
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
impl ConnectionBackend for InMemBackend {
    fn home_dc(&self) -> i32 {
        self.home_dc
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(self.dc_table.clone())
    }

    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError> {
        Ok(AppConfigHints::default())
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
impl ChatBackend for InMemBackend {
    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_resolve_peer(target).await
        {
            return res;
        }
        let (kind, id) = match target {
            LinkTarget::UserId(id) => (PeerIdKind::User, *id),
            LinkTarget::ChannelId(id) => (PeerIdKind::Channel, *id),
            LinkTarget::NumericId(raw) => self.numeric_peer(*raw)?,
            LinkTarget::Username(name) => (
                PeerIdKind::Channel,
                if name == "bench" { 1000 } else { 1001 },
            ),
        };
        if !kind.accepts_id(id) {
            return Err(ProtocolError::NotFound(format!("peer {id} not found")));
        }
        Ok(self.peers.get(&(kind, id)).cloned().unwrap_or(PeerRefData {
            id,
            kind,
            access_hash: (kind != PeerIdKind::Chat).then_some(555),
        }))
    }

    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_get_messages(peer, ids).await
        {
            return res;
        }
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if let Some(msg) = self.messages.get(&(peer.kind, peer.id, id)) {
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
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_get_history(peer, &query).await
        {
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
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_get_replies(peer, msg_id, &query).await
        {
            return res;
        }
        Ok(Vec::new())
    }

    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_get_linked_chat(peer).await
        {
            return res;
        }
        Ok(None)
    }

    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_get_channel_summary(peer).await
        {
            return res;
        }
        Ok(None)
    }

    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_refresh_file_reference(origin).await
        {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_list_dialogs().await
        {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_list_forum_topics(peer).await
        {
            return res;
        }
        Ok(Vec::new())
    }

    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_list_participants(peer, &filter).await
        {
            return res;
        }
        Ok(Vec::new())
    }
}

#[async_trait]
impl MessageSender for InMemBackend {
    async fn send_text_message(&self, _req: SendTextRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok(vec![1])
    }

    async fn send_media(&self, req: SendMediaRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok((1..=req.items.len() as i32).collect())
    }

    async fn send_existing_media(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        Ok((1..=req.items.len() as i32).collect())
    }

    async fn forward_messages(&self, req: ForwardRequest) -> Result<Vec<i32>, ProtocolError> {
        Ok((1..=req.message_ids.len() as i32).collect())
    }
}

#[async_trait]
impl TakeoutBackend for InMemBackend {
    async fn init_takeout(
        &self,
        config: &TakeoutConfig,
    ) -> Result<TakeoutSessionId, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_init_takeout(config).await
        {
            return res;
        }
        Ok(TakeoutSessionId(1))
    }

    async fn finish_takeout(
        &self,
        id: TakeoutSessionId,
        success: bool,
    ) -> Result<(), ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_finish_takeout(id, success).await
        {
            return res;
        }
        Ok(())
    }
}

#[async_trait]
impl AuthBackend for InMemBackend {
    async fn get_self_user(&self) -> Result<Option<UserSummary>, ProtocolError> {
        Ok(None)
    }

    async fn log_out(&self) -> Result<(), ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(result) = hooks.on_log_out().await
        {
            return result;
        }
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
}

#[async_trait]
impl MediaPool for InMemBackend {
    async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_acquire_lane(dc_id).await
        {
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
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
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
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if start >= shared.len() {
                    Vec::new()
                } else {
                    let end = start.saturating_add(take).min(shared.len());
                    shared[start..end].to_vec()
                }
            } else {
                let mut out = vec![0u8; take];
                fill_deterministic(&mut out, offset);
                out
            }
        };

        Ok(DownloadChunk {
            offset,
            bytes,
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
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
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
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
                .on_save_file_part(lease, file_id, part_index, &bytes)
                .await
        {
            return res;
        }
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
    async fn seeded_messages_use_the_peer_kind_and_id() {
        let mut backend = InMemBackend::new(1024);
        let user = PeerRefData {
            id: 42,
            kind: PeerIdKind::User,
            access_hash: Some(10),
        };
        let channel = PeerRefData {
            kind: PeerIdKind::Channel,
            access_hash: Some(20),
            ..user.clone()
        };
        backend.seed_message(user.clone(), 7, 101, 1024, "user.bin");
        assert!(
            backend
                .get_messages(&channel, &[7])
                .await
                .expect("unseeded channel")
                .is_empty()
        );
        backend.seed_message(channel.clone(), 7, 102, 1024, "channel.bin");
        for (peer, expected) in [(user, 101), (channel, 102)] {
            let messages = backend.get_messages(&peer, &[7]).await.expect("messages");
            assert_eq!(messages[0].peer, peer);
            assert!(
                matches!(messages[0].media.as_ref().expect("media").location, FileLocation::Document { id, .. } if id == expected)
            );
        }
    }

    #[tokio::test]
    async fn resolve_numeric_ids_before_looking_up_seeded_messages() {
        let mut backend = InMemBackend::new(1024);
        let group = PeerRefData {
            kind: PeerIdKind::Chat,
            id: 42,
            access_hash: None,
        };
        let channel = PeerRefData {
            kind: PeerIdKind::Channel,
            id: 42,
            access_hash: Some(500),
        };
        backend.seed_message(group.clone(), 7, 101, 1024, "group.bin");
        let unambiguous = backend
            .resolve_peer(&LinkTarget::NumericId(42))
            .await
            .expect("group");
        assert_eq!(unambiguous, group);
        backend.seed_message(channel.clone(), 7, 102, 1024, "channel.bin");
        for (id, expected) in [(-42, group), (-1_000_000_000_042, channel)] {
            let peer = backend
                .resolve_peer(&LinkTarget::NumericId(id))
                .await
                .expect("peer");
            assert_eq!(peer, expected);
            let messages = backend.get_messages(&peer, &[7]).await.expect("messages");
            assert_eq!(messages[0].peer, expected);
        }
        assert!(matches!(
            backend.resolve_peer(&LinkTarget::NumericId(42)).await,
            Err(ProtocolError::InvalidInput(_))
        ));
        for id in [0, i64::MIN] {
            assert!(matches!(
                backend.resolve_peer(&LinkTarget::NumericId(id)).await,
                Err(ProtocolError::NotFound(_))
            ));
        }
    }

    #[tokio::test]
    async fn synthetic_dates_stay_valid_for_large_message_ids() {
        let mut backend = InMemBackend::new(1024);
        let peer = PeerRefData {
            id: 42,
            kind: PeerIdKind::Channel,
            access_hash: Some(20),
        };
        backend.seed_message(peer.clone(), i32::MAX, 103, 1024, "last.bin");
        let messages = backend
            .get_messages(&peer, &[i32::MAX])
            .await
            .expect("messages");
        assert_eq!(messages[0].id, i32::MAX);
        assert_eq!(messages[0].date, i32::MAX);
    }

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

    #[tokio::test]
    async fn get_file_chunk_returns_empty_beyond_short_shared_payload() {
        let backend = InMemBackend::new(65_536).with_shared_payload(Arc::new(vec![0xAB; 4096]));
        let lease = backend.acquire_lane(2).await.expect("lane");
        let loc = FileLocation::Document {
            id: 1,
            access_hash: 0,
            file_reference: Vec::new(),
            dc_id: 2,
            thumb_size: None,
        };
        let chunk = backend
            .get_file_chunk(&lease, &loc, 8192, 4096, false, false, None)
            .await
            .expect("offset past short shared payload must not panic");
        assert!(chunk.bytes.is_empty());
    }
}
