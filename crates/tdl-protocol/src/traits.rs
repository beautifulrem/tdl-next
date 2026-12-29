use async_trait::async_trait;

use crate::auth::{AuthOutcome, CodeToken, PasswordChallenge, QrLoginStep};
use crate::error::ProtocolError;
use crate::links::LinkTarget;
use crate::proxy::ProxyConfig;
use crate::session::SessionSnapshot;
use crate::types::{
    AppConfigHints, CdnRedirectInfo, DcEndpointTable, DialogSummary, DownloadChunk, FileLocation,
    ForumTopicSummary, ForwardRequest, HistoryPage, HistoryQuery, LaneLease, MediaPoolMetrics,
    MediaSummary, MessageSummary, OriginRef, ParticipantFilter, PeerRefData,
    SendExistingMediaRequest, SendMediaRequest, SendTextRequest, TakeoutConfig, TakeoutSessionId,
    UserSummary,
};

/// Datacenter routing, transport configuration and session snapshots.
#[async_trait]
pub trait ConnectionBackend: Send + Sync {
    /// Returns the account's current home datacenter ID.
    fn home_dc(&self) -> i32;

    /// Returns the discovered DC endpoint routing table (primary, `media_only`, `cdn`).
    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError>;

    /// Queries Telegram `appConfig` concurrency hints.
    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError>;

    /// Reconfigures outbound proxy transport.
    async fn set_proxy(&self, proxy: ProxyConfig) -> Result<(), ProtocolError>;

    /// Queries an NTP server and returns signed clock offset in milliseconds.
    async fn ntp_offset(&self, server: &str) -> Result<i64, ProtocolError>;

    /// Exports a pure-domain serializable session snapshot.
    async fn snapshot_session(&self) -> Result<SessionSnapshot, ProtocolError>;
}

/// Peer resolution and read-only chat queries.
#[async_trait]
pub trait ChatBackend: Send + Sync {
    /// Resolves a username, channel ID, or numeric ID into a [`PeerRefData`].
    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError>;

    /// Fetches specific message IDs from `peer`.
    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError>;

    /// Queries paginated message history from `peer` (optionally inside a takeout session).
    async fn get_history(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError>;

    /// Queries paginated message history from `peer` along with the raw Telegram tail cursor.
    async fn get_history_page(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<HistoryPage, ProtocolError> {
        let messages = self.get_history(peer, query).await?;
        let next_offset_id = messages.last().map(|m| m.id);
        Ok(HistoryPage {
            messages,
            next_offset_id,
        })
    }

    /// Queries replies in a discussion thread (`messages.getReplies`).
    async fn get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError>;

    /// Queries replies in a discussion thread (`messages.getReplies`) along with the raw tail cursor.
    async fn get_replies_page(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<HistoryPage, ProtocolError> {
        let messages = self.get_replies(peer, msg_id, query).await?;
        let next_offset_id = messages.last().map(|m| m.id);
        Ok(HistoryPage {
            messages,
            next_offset_id,
        })
    }

    /// Resolves the linked discussion chat for a broadcast channel, if any.
    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError>;

    /// Fetches channel/megagroup metadata summary via `channels.getChannels`.
    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError>;

    /// Refreshes expired `file_reference` tokens from their stored [`OriginRef`].
    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError>;

    /// Lists dialogs accessible to the current session.
    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError>;

    /// Lists forum topics for a supergroup/channel (`messages.getForumTopics`).
    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError>;

    /// Lists participants in a group/channel with optional [`ParticipantFilter`].
    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError>;
}

/// Media preparation, delivery and forwarding.
#[async_trait]
pub trait MessageSender: Send + Sync {
    /// Sends a text message (`messages.sendMessage`).
    async fn send_text_message(&self, req: SendTextRequest) -> Result<Vec<i32>, ProtocolError>;

    /// Convert uploaded album parts into hosted media without sending messages.
    /// Backends that can submit the original request directly return `None`.
    async fn prepare_media_album(
        &self,
        _req: &SendMediaRequest,
    ) -> Result<Option<SendExistingMediaRequest>, ProtocolError> {
        Ok(None)
    }

    /// Sends uploaded media items or albums to `req.target`.
    async fn send_media(&self, req: SendMediaRequest) -> Result<Vec<i32>, ProtocolError>;

    /// Sends existing Telegram-hosted media items or albums to `req.target` without re-uploading.
    async fn send_existing_media(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError>;

    /// Forwards or copies messages between peers.
    async fn forward_messages(&self, req: ForwardRequest) -> Result<Vec<i32>, ProtocolError>;
}

/// Takeout session lifecycle and the home DC used for cooldowns.
#[async_trait]
pub trait TakeoutBackend: ConnectionBackend {
    /// Starts a Telegram takeout session (`account.initTakeoutSession`).
    async fn init_takeout(&self, config: &TakeoutConfig)
    -> Result<TakeoutSessionId, ProtocolError>;

    /// Finishes a Telegram takeout session (`account.finishTakeoutSession`).
    async fn finish_takeout(
        &self,
        id: TakeoutSessionId,
        success: bool,
    ) -> Result<(), ProtocolError>;
}

/// Account identity and interactive login.
#[async_trait]
pub trait AuthBackend: Send + Sync {
    /// Fetches the currently signed-in user (`users.getUsers` with `InputUserSelf`).
    async fn get_self_user(&self) -> Result<Option<UserSummary>, ProtocolError>;

    /// Logs out the current session (`auth.logOut`).
    async fn log_out(&self) -> Result<(), ProtocolError>;

    /// Requests an SMS/Telegram login code.
    async fn request_login_code(
        &self,
        phone: &str,
        api_hash: &str,
    ) -> Result<CodeToken, ProtocolError>;

    /// Completes phone/code sign-in.
    async fn sign_in_code(
        &self,
        token: &CodeToken,
        code: &str,
    ) -> Result<AuthOutcome, ProtocolError>;

    /// Fetches 2FA SRP password parameters after `PasswordRequired`.
    async fn password_challenge(&self) -> Result<PasswordChallenge, ProtocolError>;

    /// Completes 2FA SRP password verification.
    async fn check_password(
        &self,
        challenge: &PasswordChallenge,
        password: &[u8],
    ) -> Result<AuthOutcome, ProtocolError>;

    /// Requests or polls a QR login token (`auth.exportLoginToken`).
    async fn export_login_token(
        &self,
        api_hash: &str,
        except_ids: &[i64],
    ) -> Result<QrLoginStep, ProtocolError>;

    /// Completes migrated QR login (`auth.importLoginToken`).
    async fn import_login_token(
        &self,
        dc_id: i32,
        token: &[u8],
    ) -> Result<QrLoginStep, ProtocolError>;
}

/// Complete control plane used when opening an engine.
pub trait MtprotoBackend: ChatBackend + MessageSender + TakeoutBackend + AuthBackend {}
impl<T: ChatBackend + MessageSender + TakeoutBackend + AuthBackend + ?Sized> MtprotoBackend for T {}

/// Isolated multi-connection media transfer lane pool contract.
#[async_trait]
pub trait MediaPool: Send + Sync {
    /// Acquires an RAII lease on an isolated media lane socket for `dc_id`.
    async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError>;

    /// Downloads an aligned file chunk over the leased media lane (`upload.getFile`),
    /// optionally wrapped in `invokeWithTakeout`.
    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
    async fn get_file_chunk(
        &self,
        lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        precise: bool,
        cdn_supported: bool,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError>;

    /// Downloads, decrypts (AES-256-CTR), and SHA-256 verifies a CDN chunk, falling
    /// back to `master_dc_id` on hash mismatch or invalid CDN tokens.
    async fn get_cdn_file_chunk(
        &self,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError>;

    /// Uploads a file part for files `<= 10 MiB` (`upload.saveFilePart`).
    async fn save_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError>;

    /// Uploads a file part for files `> 10 MiB` (`upload.saveBigFilePart`).
    async fn save_big_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        total_parts: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError>;

    /// Returns active lane counts and in-flight request metrics.
    async fn pool_metrics(&self) -> MediaPoolMetrics;
}
