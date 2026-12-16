use tdl_protocol::{
    CdnRedirectInfo, DialogSummary, DownloadChunk, FileLocation, ForumTopicSummary, HistoryQuery,
    LaneLease, LinkTarget, MediaSummary, MessageSummary, OriginRef, ParticipantFilter, PeerRefData,
    ProtocolError, TakeoutConfig, TakeoutSessionId, UserSummary, async_trait,
};

/// Pluggable per-RPC override hooks for [`super::InMemBackend`].
///
/// Any hook returning `None` falls through to [`super::InMemBackend`]'s default in-memory behavior.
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
