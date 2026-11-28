use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use grammers_client::Client;
use grammers_mtproto::transport;
use grammers_mtsender::{
    AutoSleep, ConnectionParams, InvocationError, NoRetries, SenderPool, SenderPoolHandle,
};
use grammers_tl_types as tl;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;

use crate::auth::{
    AuthOutcome, AuthPreauthContext, CodeToken, PasswordChallenge, QrLoginStep, check_password_rpc,
    export_login_token_rpc, fetch_password_challenge, import_login_token_rpc,
    request_login_code_rpc, sign_in_code_rpc,
};
use crate::cdn::{CdnClient, RsaPublicKeyEntry, convert_tl_hashes, ensure_dc_auth_key};
use crate::chunk::{validate_download_chunk, validate_upload_part};
use crate::error::ProtocolError;
use crate::fileref::{
    extract_messages_from_tl, fetch_messages, refresh_origin_media, to_input_channel,
    to_input_file_location, to_input_peer, to_tl_entities,
};
use crate::lanes::{MediaLaneConfig, MediaLanePool};
use crate::links::{LinkTarget, ParsedLink};
use crate::ntp::query_ntp_offset_ms;
use crate::proxy::{LoopbackSocksBridge, ProxyConfig};
use crate::session::{SessionSnapshot, TdlSession};
use crate::takeout::{finish_takeout_session, init_takeout_session, wrap_with_takeout};
use crate::traits::{MediaPool, MtprotoBackend};
use crate::types::{
    AppConfigHints, CdnRedirectInfo, DcEndpointTable, DialogSummary, DownloadChunk, ExportedAuth,
    FileLocation, ForumTopicSummary, ForwardRequest, HistoryQuery, LaneLease, MediaLanePurpose,
    MediaPoolMetrics, MediaSummary, MessageSummary, OriginRef, ParticipantFilter, PeerIdKind,
    PeerRefData, SendExistingMediaItem, SendExistingMediaRequest, SendMediaRequest,
    SendTextRequest, TakeoutConfig, TakeoutSessionId, UploadedFileDescriptor, UserSummary,
};

/// Configuration for [`GrammersBackend`].
#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub api_id: i32,
    pub max_lanes_per_dc: usize,
    pub use_ipv6: bool,
    pub prefer_media_only: bool,
    pub auto_sleep_threshold: Option<Duration>,
    pub reconnect_timeout: Option<Duration>,
    pub proxy: ProxyConfig,
    pub device_model: String,
    pub system_version: String,
    pub app_version: String,
    pub lang_code: String,
    pub endpoint_override: Option<(i32, SocketAddr)>,
    pub test_dc_pubkey_pem: Option<String>,
    pub test_cdn_pubkey_pem: Option<String>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            api_id: 2040,
            max_lanes_per_dc: 4,
            use_ipv6: false,
            prefer_media_only: true,
            auto_sleep_threshold: None,
            reconnect_timeout: Some(Duration::from_secs(300)),
            proxy: ProxyConfig::Direct,
            device_model: "Desktop".to_string(),
            system_version: "1.0".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            lang_code: "en".to_string(),
            endpoint_override: None,
            test_dc_pubkey_pem: None,
            test_cdn_pubkey_pem: None,
        }
    }
}

pub(crate) async fn invoke_dc_raw_with_timeout<R: tl::RemoteCall>(
    handle: &SenderPoolHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> Result<R::Return, InvocationError> {
    let fut = handle.invoke_in_dc(dc_id, request);
    match timeout.filter(|d| !d.is_zero()) {
        Some(dur) => match tokio::time::timeout(dur, fut).await {
            Ok(res) => res,
            Err(_) => Err(InvocationError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("MTProto RPC to DC {dc_id} timed out after {dur:?}"),
            ))),
        },
        None => fut.await,
    }
}

pub(crate) async fn invoke_dc_with_timeout<R: tl::RemoteCall>(
    handle: &SenderPoolHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> Result<R::Return, ProtocolError> {
    invoke_dc_raw_with_timeout(handle, dc_id, request, timeout)
        .await
        .map_err(ProtocolError::from_invocation_error)
}

pub(crate) fn tag_flood_dc(err: ProtocolError, dc_id: i32) -> ProtocolError {
    match err {
        ProtocolError::FloodWait { seconds, premium } => ProtocolError::DcFloodWait {
            dc_id,
            seconds,
            premium,
        },
        other => other,
    }
}

struct MainConnection {
    _client: Client,
    handle: SenderPoolHandle,
    _bridge: Option<LoopbackSocksBridge>,
    runner_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
}

impl Drop for MainConnection {
    fn drop(&mut self) {
        self.handle.quit();
        self.runner_task.abort();
        self.updates_task.abort();
    }
}

/// Concrete [`MtprotoBackend`] + [`MediaPool`] powered by `grammers 0.12.0`
/// with isolated multi-connection media lanes, strict-TLS proxy bridging, and
/// verified CDN AES-256-CTR + `FileHash` SHA-256 handling.
pub struct GrammersBackend {
    config: BackendConfig,
    session: Arc<TdlSession>,
    main: RwLock<MainConnection>,
    lane_pool: MediaLanePool,
    cdn_client: CdnClient,
    proxy_url: RwLock<Option<String>>,
    test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
    dc_auth_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    config_refreshed: AtomicBool,
}

impl std::fmt::Debug for GrammersBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrammersBackend")
            .field("home_dc", &self.session.home_dc_id())
            .field("max_lanes_per_dc", &self.config.max_lanes_per_dc)
            .finish()
    }
}

impl GrammersBackend {
    /// Connects a new [`GrammersBackend`] backed by `session` and `config`.
    pub async fn connect(
        session: Arc<TdlSession>,
        config: BackendConfig,
    ) -> Result<Self, ProtocolError> {
        let test_dc_key = config
            .test_dc_pubkey_pem
            .as_deref()
            .map(RsaPublicKeyEntry::from_pem)
            .transpose()?
            .map(Arc::new);
        let test_cdn_key = config
            .test_cdn_pubkey_pem
            .as_deref()
            .map(RsaPublicKeyEntry::from_pem)
            .transpose()?
            .map(Arc::new);

        if let Some((dc_id, addr)) = config.endpoint_override {
            session.clear_unauthed_default_endpoints();
            session.set_dc_endpoint(dc_id, addr, None, false, false);
            if session.auth_key(session.home_dc_id()).is_none() {
                session.set_home_dc_id(dc_id);
            }
        }

        let (main_conn, proxy_url) =
            spawn_main_connection(&session, &config, &config.proxy).await?;
        let lane_cfg = MediaLaneConfig {
            api_id: config.api_id,
            max_lanes_per_dc: config.max_lanes_per_dc,
            use_ipv6: config.use_ipv6,
            prefer_media_only: config.prefer_media_only,
            auto_sleep_threshold: config.auto_sleep_threshold,
            reconnect_timeout: config.reconnect_timeout,
            device_model: config.device_model.clone(),
            system_version: config.system_version.clone(),
            app_version: config.app_version.clone(),
            lang_code: config.lang_code.clone(),
            test_dc_key: test_dc_key.clone(),
        };
        let lane_pool = MediaLanePool::new(
            lane_cfg,
            Arc::clone(&session),
            main_conn.handle.clone(),
            proxy_url.clone(),
        );
        let cdn_client = CdnClient::new(config.api_id, test_cdn_key, config.reconnect_timeout);

        Ok(Self {
            config,
            session,
            main: RwLock::new(main_conn),
            lane_pool,
            cdn_client,
            proxy_url: RwLock::new(proxy_url),
            test_dc_key,
            dc_auth_locks: Mutex::new(HashMap::new()),
            config_refreshed: AtomicBool::new(false),
        })
    }

    async fn dc_auth_lock(&self, dc_id: i32) -> Arc<Mutex<()>> {
        let mut guard = self.dc_auth_locks.lock().await;
        Arc::clone(
            guard
                .entry(dc_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn ensure_dc_ready(&self, dc_id: i32) -> Result<(), ProtocolError> {
        if self.test_dc_key.is_none() {
            return Ok(());
        }
        if !self.session.has_dc_endpoint(dc_id) && dc_id != self.session.home_dc_id() {
            self.refresh_dc_config().await?;
        }
        if self.session.auth_key(dc_id).is_some() {
            return Ok(());
        }
        let lock = self.dc_auth_lock(dc_id).await;
        let _guard = lock.lock().await;
        let proxy_url = self.proxy_url.read().await.clone();
        ensure_dc_auth_key(
            &self.session,
            dc_id,
            None,
            proxy_url.as_deref(),
            self.test_dc_key.as_ref(),
            self.config.use_ipv6,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn ensure_home_ready(&self) -> Result<(), ProtocolError> {
        self.ensure_dc_ready(self.session.home_dc_id()).await
    }

    /// Queries `help.getConfig` on `home_dc` and updates `TdlSession`'s
    /// primary, `media_only`, and `cdn` DC tables.
    pub async fn refresh_dc_config(&self) -> Result<DcEndpointTable, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        if self.test_dc_key.is_some() && self.session.auth_key(home_dc).is_none() {
            let lock = self.dc_auth_lock(home_dc).await;
            let _guard = lock.lock().await;
            let proxy_url = self.proxy_url.read().await.clone();
            ensure_dc_auth_key(
                &self.session,
                home_dc,
                None,
                proxy_url.as_deref(),
                self.test_dc_key.as_ref(),
                self.config.use_ipv6,
                self.config.reconnect_timeout,
            )
            .await?;
        }
        let handle = self.main.read().await.handle.clone();
        let tl::enums::Config::Config(cfg) = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::help::GetConfig {},
            self.config.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, home_dc))?;
        self.session.absorb_tl_config(&cfg);
        self.config_refreshed.store(true, Ordering::Release);
        Ok(self.session.dc_endpoint_table())
    }

    /// Gracefully shuts down the main connection, media lanes, CDN senders, and proxy bridge.
    pub async fn shutdown(&self) {
        self.cdn_client.clear_senders().await;
        self.lane_pool.shutdown().await;
        self.main.read().await.handle.quit();
    }

    async fn probe_channel_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        ch_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let res = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::channels::GetChannels {
                id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch_id,
                    access_hash: 0,
                })],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match res {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for chat in chats {
            if let tl::enums::Chat::Channel(ch) = chat
                && ch.id == ch_id
            {
                return Ok(Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                }));
            }
        }
        Ok(None)
    }

    async fn probe_chat_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        chat_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let res = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::messages::GetChats { id: vec![chat_id] },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match res {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for chat in chats {
            if let tl::enums::Chat::Chat(ch) = chat
                && ch.id == chat_id
            {
                return Ok(Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Chat,
                    access_hash: None,
                }));
            }
        }
        Ok(None)
    }

    async fn probe_user_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        user_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let users = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::User(tl::types::InputUser {
                    user_id,
                    access_hash: 0,
                })],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        for entry in users {
            if let tl::enums::User::User(u) = entry
                && u.id == user_id
            {
                return Ok(Some(PeerRefData {
                    id: u.id,
                    kind: PeerIdKind::User,
                    access_hash: u.access_hash,
                }));
            }
        }
        Ok(None)
    }
}

async fn spawn_main_connection(
    session: &Arc<TdlSession>,
    config: &BackendConfig,
    proxy: &ProxyConfig,
) -> Result<(MainConnection, Option<String>), ProtocolError> {
    let bridge = if proxy.is_proxied() {
        Some(
            LoopbackSocksBridge::start_with_timeout(proxy.clone(), config.reconnect_timeout)
                .await?,
        )
    } else {
        None
    };
    let proxy_url = bridge.as_ref().map(LoopbackSocksBridge::socks5_url);

    let mut params = ConnectionParams {
        device_model: config.device_model.clone(),
        system_version: config.system_version.clone(),
        app_version: config.app_version.clone(),
        system_lang_code: config.lang_code.clone(),
        lang_code: config.lang_code.clone(),
        use_ipv6: config.use_ipv6,
        transport: Box::new(|| Box::new(transport::Full::new())),
        ..ConnectionParams::default()
    };
    params.proxy_url = proxy_url.clone();
    params.retry_policy = match config.auto_sleep_threshold {
        Some(threshold) => Box::new(AutoSleep {
            tries: NonZeroU32::new(3).unwrap_or(NonZeroU32::MIN),
            threshold,
            io_errors_as_flood_of: Some(Duration::from_secs(1)),
        }),
        None => Box::new(NoRetries),
    };

    let adapter = Arc::new(session.adapter());
    let pool = SenderPool::with_configuration(adapter, config.api_id, params);
    let client = Client::new(pool.handle.clone());
    let handle = pool.handle.thin.clone();
    let mut updates = pool.updates;
    let runner_task = tokio::spawn(pool.runner.run());
    let updates_task = tokio::spawn(async move { while updates.recv().await.is_some() {} });

    Ok((
        MainConnection {
            _client: client,
            handle,
            _bridge: bridge,
            runner_task,
            updates_task,
        },
        proxy_url,
    ))
}

#[async_trait]
impl MtprotoBackend for GrammersBackend {
    fn home_dc(&self) -> i32 {
        self.session.home_dc_id()
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(self.session.dc_endpoint_table())
    }

    async fn refresh_dc_config(&self) -> Result<DcEndpointTable, ProtocolError> {
        GrammersBackend::refresh_dc_config(self).await
    }

    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let res = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::help::GetAppConfig { hash: 0 },
            self.config.reconnect_timeout,
        )
        .await?;
        let mut hints = AppConfigHints::default();
        if let tl::enums::help::AppConfig::Config(cfg) = res
            && let tl::enums::Jsonvalue::JsonObject(obj) = cfg.config
        {
            for tl::enums::JsonobjectValue::JsonObjectValue(kv) in obj.value {
                match (kv.key.as_str(), kv.value) {
                    (
                        "small_queue_max_active_operations_count",
                        tl::enums::Jsonvalue::JsonNumber(n),
                    ) => {
                        if n.value >= 1.0 {
                            hints.small_queue_max_active_operations_count = n.value as usize;
                        }
                    }
                    (
                        "large_queue_max_active_operations_count",
                        tl::enums::Jsonvalue::JsonNumber(n),
                    ) if n.value >= 1.0 => {
                        hints.large_queue_max_active_operations_count = n.value as usize;
                    }
                    _ => {}
                }
            }
        }
        Ok(hints)
    }

    async fn export_auth(&self, dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let tl::enums::auth::ExportedAuthorization::Authorization(exp) = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::auth::ExportAuthorization { dc_id },
            self.config.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, home_dc))?;
        Ok(ExportedAuth {
            id: exp.id,
            bytes: exp.bytes,
        })
    }

    async fn import_auth(&self, dc_id: i32, auth: ExportedAuth) -> Result<(), ProtocolError> {
        self.ensure_dc_ready(dc_id).await?;
        let handle = self.main.read().await.handle.clone();
        let _res: tl::enums::auth::Authorization = invoke_dc_with_timeout(
            &handle,
            dc_id,
            &tl::functions::auth::ImportAuthorization {
                id: auth.id,
                bytes: auth.bytes,
            },
            self.config.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, dc_id))?;
        Ok(())
    }

    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();

        match target {
            LinkTarget::Username(username) => {
                let clean = username.trim_start_matches('@').to_string();
                if clean.eq_ignore_ascii_case("me") || clean.eq_ignore_ascii_case("self") {
                    let self_user = self.get_self_user().await?.ok_or_else(|| {
                        ProtocolError::NotFound("current self user not found".to_string())
                    })?;
                    return Ok(PeerRefData {
                        id: self_user.id,
                        kind: PeerIdKind::User,
                        access_hash: self_user.access_hash,
                    });
                }
                let tl::enums::contacts::ResolvedPeer::Peer(resolved) = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::contacts::ResolveUsername {
                        username: clean,
                        referer: None,
                    },
                    self.config.reconnect_timeout,
                )
                .await?;

                let peer = peer_from_resolved(resolved)?;
                self.session.seed_peer(peer.clone());
                Ok(peer)
            }
            LinkTarget::ChannelId(ch_id) => {
                if let Some(cached) = self.session.cached_channel_peer(*ch_id) {
                    return Ok(cached);
                }
                let res = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::channels::GetChannels {
                        id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                            channel_id: *ch_id,
                            access_hash: 0,
                        })],
                    },
                    self.config.reconnect_timeout,
                )
                .await?;
                let chats = match res {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                for chat in chats {
                    if let tl::enums::Chat::Channel(ch) = chat
                        && ch.id == *ch_id
                    {
                        let peer = PeerRefData {
                            id: ch.id,
                            kind: PeerIdKind::Channel,
                            access_hash: ch.access_hash,
                        };
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                }
                Err(ProtocolError::NotFound(format!(
                    "channel {ch_id} not found"
                )))
            }
            LinkTarget::NumericId(id) => {
                let raw_id = *id;
                if raw_id < -1_000_000_000_000 {
                    let neg = raw_id.checked_neg().ok_or_else(|| {
                        ProtocolError::NotFound(format!("channel {raw_id} not found"))
                    })?;
                    let ch_id = neg - 1_000_000_000_000;
                    if let Some(cached) = self.session.cached_peer(PeerIdKind::Channel, ch_id) {
                        return Ok(cached);
                    }
                    match self.probe_channel_peer(&handle, home_dc, ch_id).await {
                        Ok(Some(peer)) => {
                            self.session.seed_peer(peer.clone());
                            return Ok(peer);
                        }
                        Ok(None)
                        | Err(ProtocolError::NotFound(_))
                        | Err(ProtocolError::PermissionDenied(_)) => {}
                        Err(err) => return Err(err),
                    }
                    let dialogs = self.list_dialogs().await?;
                    if let Some(d) = dialogs
                        .into_iter()
                        .find(|d| d.peer.kind == PeerIdKind::Channel && d.peer.id == ch_id)
                    {
                        return Ok(d.peer);
                    }
                    return Err(ProtocolError::NotFound(format!(
                        "channel {raw_id} ({ch_id}) not found"
                    )));
                }
                if raw_id < 0 {
                    let chat_id = raw_id.checked_neg().ok_or_else(|| {
                        ProtocolError::NotFound(format!("chat {raw_id} not found"))
                    })?;
                    if let Some(cached) = self.session.cached_peer(PeerIdKind::Chat, chat_id) {
                        return Ok(cached);
                    }
                    match self.probe_chat_peer(&handle, home_dc, chat_id).await {
                        Ok(Some(peer)) => {
                            self.session.seed_peer(peer.clone());
                            return Ok(peer);
                        }
                        Ok(None)
                        | Err(ProtocolError::NotFound(_))
                        | Err(ProtocolError::PermissionDenied(_)) => {}
                        Err(err) => return Err(err),
                    }
                    let dialogs = self.list_dialogs().await?;
                    if let Some(d) = dialogs
                        .into_iter()
                        .find(|d| d.peer.kind == PeerIdKind::Chat && d.peer.id == chat_id)
                    {
                        return Ok(d.peer);
                    }
                    return Err(ProtocolError::NotFound(format!(
                        "chat {raw_id} ({chat_id}) not found"
                    )));
                }
                if raw_id == 0 {
                    return Err(ProtocolError::NotFound("peer 0 not found".to_string()));
                }
                if let Some(cached) = self.session.cached_peer_by_id(raw_id) {
                    return Ok(cached);
                }
                match self.probe_channel_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                match self.probe_chat_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                match self.probe_user_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                let dialogs = self.list_dialogs().await?;
                if let Some(d) = dialogs.into_iter().find(|d| d.peer.id == raw_id) {
                    return Ok(d.peer);
                }
                Err(ProtocolError::NotFound(format!("peer {raw_id} not found")))
            }
        }
    }

    async fn resolve_link(&self, link: &ParsedLink) -> Result<Vec<MessageSummary>, ProtocolError> {
        let peer = self.resolve_peer(&link.target).await?;
        if let Some(comment_id) = link.comment_id {
            let linked_peer = self.get_linked_chat(&peer).await?.ok_or_else(|| {
                ProtocolError::NotFound("channel has no linked discussion group".to_string())
            })?;
            return self.get_messages(&linked_peer, &[comment_id]).await;
        }
        self.get_messages(&peer, &[link.message_id]).await
    }

    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        fetch_messages(
            &handle,
            self.session.home_dc_id(),
            peer,
            ids,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn get_history(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let req = tl::functions::messages::GetHistory {
            peer: to_input_peer(peer)?,
            offset_id: query.offset_id,
            offset_date: query.offset_date,
            add_offset: query.add_offset,
            limit: query.limit,
            max_id: query.max_id,
            min_id: query.min_id,
            hash: 0,
        };
        let raw = match query.takeout_id {
            Some(tid) => {
                invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &wrap_with_takeout(tid, req),
                    self.config.reconnect_timeout,
                )
                .await?
            }
            None => {
                invoke_dc_with_timeout(&handle, home_dc, &req, self.config.reconnect_timeout)
                    .await?
            }
        };
        Ok(extract_messages_from_tl(raw, peer))
    }

    async fn get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let req = tl::functions::messages::GetReplies {
            peer: to_input_peer(peer)?,
            msg_id,
            offset_id: query.offset_id,
            offset_date: query.offset_date,
            add_offset: query.add_offset,
            limit: query.limit,
            max_id: query.max_id,
            min_id: query.min_id,
            hash: 0,
        };
        let raw = match query.takeout_id {
            Some(tid) => {
                invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &wrap_with_takeout(tid, req),
                    self.config.reconnect_timeout,
                )
                .await?
            }
            None => {
                invoke_dc_with_timeout(&handle, home_dc, &req, self.config.reconnect_timeout)
                    .await?
            }
        };
        Ok(extract_messages_from_tl(raw, peer))
    }

    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        if peer.kind != PeerIdKind::Channel {
            return Ok(None);
        }
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let tl::enums::messages::ChatFull::Full(full) = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::channels::GetFullChannel {
                channel: to_input_channel(peer)?,
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let Some(linked_id) = (match full.full_chat {
            tl::enums::ChatFull::ChannelFull(cf) => cf.linked_chat_id,
            _ => None,
        }) else {
            return Ok(None);
        };
        let source_is_non_broadcast = full.chats.iter().any(|c| match c {
            tl::enums::Chat::Channel(ch) if ch.id == peer.id => !ch.broadcast,
            _ => false,
        });
        if source_is_non_broadcast {
            return Ok(None);
        }
        let linked_peer = full
            .chats
            .into_iter()
            .find_map(|c| match c {
                tl::enums::Chat::Channel(ch) if ch.id == linked_id => Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                }),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::NotFound("linked discussion peer missing".to_string()))?;
        self.session.seed_peer(linked_peer.clone());
        Ok(Some(linked_peer))
    }

    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        if peer.kind != PeerIdKind::Channel {
            return Ok(None);
        }
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let resp = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::channels::GetChannels {
                id: vec![to_input_channel(peer)?],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match resp {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for c in chats {
            if let tl::enums::Chat::Channel(ch) = c
                && ch.id == peer.id
            {
                let peer_ref = PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                };
                self.session.seed_peer(peer_ref.clone());
                return Ok(Some(DialogSummary {
                    peer: peer_ref,
                    title: ch.title,
                    username: ch.username,
                    is_forum: ch.forum,
                    is_broadcast: ch.broadcast,
                    is_megagroup: ch.megagroup || ch.gigagroup,
                    noforwards: ch.noforwards,
                    top_message: 0,
                }));
            }
        }
        Ok(None)
    }

    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        refresh_origin_media(&handle, home_dc, origin, self.config.reconnect_timeout)
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();

        let mut blocked_peers: HashSet<(PeerIdKind, i64)> = HashSet::new();
        let mut block_offset = 0i32;
        loop {
            let resp = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::contacts::GetBlocked {
                    my_stories_from: false,
                    offset: block_offset,
                    limit: 100,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            let (entries, total_count, is_slice) = match resp {
                tl::enums::contacts::Blocked::Blocked(b) => (b.blocked, None, false),
                tl::enums::contacts::Blocked::Slice(b) => (b.blocked, Some(b.count as usize), true),
            };
            let batch_len = entries.len();
            if batch_len == 0 {
                break;
            }
            for tl::enums::PeerBlocked::Blocked(pb) in entries {
                let key = match pb.peer_id {
                    tl::enums::Peer::User(u) => (PeerIdKind::User, u.user_id),
                    tl::enums::Peer::Chat(c) => (PeerIdKind::Chat, c.chat_id),
                    tl::enums::Peer::Channel(ch) => (PeerIdKind::Channel, ch.channel_id),
                };
                blocked_peers.insert(key);
            }
            block_offset += batch_len as i32;
            if !is_slice || total_count.is_some_and(|c| (block_offset as usize) >= c) {
                break;
            }
        }

        let mut out = Vec::new();
        let mut raw_dialogs_seen = 0usize;
        let mut seen_dialogs: HashSet<(PeerIdKind, i64)> = HashSet::new();
        let mut seen_cursors: HashSet<(i32, i32, PeerIdKind, i64)> = HashSet::new();
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        loop {
            let resp = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::GetDialogs {
                    exclude_pinned: false,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer: offset_peer.clone(),
                    limit: 100,
                    hash: 0,
                },
                self.config.reconnect_timeout,
            )
            .await?;

            let (dialogs, messages, chats, users, total_count, is_slice) = match resp {
                tl::enums::messages::Dialogs::Dialogs(d) => {
                    (d.dialogs, d.messages, d.chats, d.users, None, false)
                }
                tl::enums::messages::Dialogs::Slice(d) => (
                    d.dialogs,
                    d.messages,
                    d.chats,
                    d.users,
                    Some(d.count as usize),
                    true,
                ),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };

            if dialogs.is_empty() {
                break;
            }
            raw_dialogs_seen += dialogs.len();

            let mut user_map = HashMap::new();
            for u in users {
                if let tl::enums::User::User(inner) = u {
                    user_map.insert(inner.id, inner);
                }
            }
            let mut chat_map = HashMap::new();
            for c in chats {
                match &c {
                    tl::enums::Chat::Chat(inner) => {
                        chat_map.insert(inner.id, c);
                    }
                    tl::enums::Chat::Channel(inner) => {
                        chat_map.insert(inner.id, c);
                    }
                    _ => {}
                }
            }
            let mut msg_dates = HashMap::new();
            for m in messages {
                match m {
                    tl::enums::Message::Message(inner) => {
                        msg_dates.insert(inner.id, inner.date);
                    }
                    tl::enums::Message::Service(inner) => {
                        msg_dates.insert(inner.id, inner.date);
                    }
                    tl::enums::Message::Empty(_) => {}
                }
            }

            let mut last_peer_ref: Option<PeerRefData> = None;
            let mut last_top_msg = 0i32;

            for dlg in dialogs {
                let tl::enums::Dialog::Dialog(d) = dlg else {
                    continue;
                };
                match d.peer {
                    tl::enums::Peer::User(u) => {
                        let key = (PeerIdKind::User, u.user_id);
                        let Some(usr) = user_map.get(&u.user_id) else {
                            continue;
                        };
                        let peer_ref = PeerRefData {
                            id: usr.id,
                            kind: PeerIdKind::User,
                            access_hash: usr.access_hash,
                        };
                        self.session.seed_peer(peer_ref.clone());
                        last_peer_ref = Some(peer_ref.clone());
                        last_top_msg = d.top_message;
                        if blocked_peers.contains(&key) || !seen_dialogs.insert(key) {
                            continue;
                        }
                        let title = [usr.first_name.as_deref(), usr.last_name.as_deref()]
                            .into_iter()
                            .flatten()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        out.push(DialogSummary {
                            peer: peer_ref,
                            title,
                            username: usr.username.clone(),
                            is_forum: false,
                            is_broadcast: false,
                            is_megagroup: false,
                            noforwards: false,
                            top_message: d.top_message,
                        });
                    }
                    tl::enums::Peer::Chat(c) => {
                        let key = (PeerIdKind::Chat, c.chat_id);
                        let Some(tl::enums::Chat::Chat(ch)) = chat_map.get(&c.chat_id) else {
                            continue;
                        };
                        let peer_ref = PeerRefData {
                            id: ch.id,
                            kind: PeerIdKind::Chat,
                            access_hash: None,
                        };
                        self.session.seed_peer(peer_ref.clone());
                        last_peer_ref = Some(peer_ref.clone());
                        last_top_msg = d.top_message;
                        if blocked_peers.contains(&key) || !seen_dialogs.insert(key) {
                            continue;
                        }
                        out.push(DialogSummary {
                            peer: peer_ref,
                            title: ch.title.clone(),
                            username: None,
                            is_forum: false,
                            is_broadcast: false,
                            is_megagroup: false,
                            noforwards: ch.noforwards,
                            top_message: d.top_message,
                        });
                    }
                    tl::enums::Peer::Channel(ch_peer) => {
                        let key = (PeerIdKind::Channel, ch_peer.channel_id);
                        let Some(tl::enums::Chat::Channel(ch)) = chat_map.get(&ch_peer.channel_id)
                        else {
                            continue;
                        };
                        let peer_ref = PeerRefData {
                            id: ch.id,
                            kind: PeerIdKind::Channel,
                            access_hash: ch.access_hash,
                        };
                        self.session.seed_peer(peer_ref.clone());
                        last_peer_ref = Some(peer_ref.clone());
                        last_top_msg = d.top_message;
                        if blocked_peers.contains(&key) || !seen_dialogs.insert(key) {
                            continue;
                        }
                        out.push(DialogSummary {
                            peer: peer_ref,
                            title: ch.title.clone(),
                            username: ch.username.clone(),
                            is_forum: ch.forum,
                            is_broadcast: ch.broadcast,
                            is_megagroup: ch.megagroup || ch.gigagroup,
                            noforwards: ch.noforwards,
                            top_message: d.top_message,
                        });
                    }
                }
            }

            if !is_slice || total_count.is_some_and(|c| raw_dialogs_seen >= c) {
                break;
            }
            let Some(last_peer) = last_peer_ref else {
                break;
            };
            let next_date = msg_dates.get(&last_top_msg).copied().unwrap_or(0);
            let next_id = last_top_msg;
            if !seen_cursors.insert((next_date, next_id, last_peer.kind, last_peer.id)) {
                break;
            }
            offset_id = next_id;
            offset_date = next_date;
            offset_peer = to_input_peer(&last_peer)?;
        }

        Ok(out)
    }

    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let input_peer = to_input_peer(peer)?;

        let mut out = Vec::new();
        let mut seen_offsets: HashSet<(i32, i32, i32)> = HashSet::new();
        let mut seen_topic_ids: HashSet<i32> = HashSet::new();
        let mut raw_count = 0usize;
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_topic = 0i32;

        loop {
            if !seen_offsets.insert((offset_date, offset_id, offset_topic)) {
                break;
            }
            let tl::enums::messages::ForumTopics::Topics(batch) = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::GetForumTopics {
                    peer: input_peer.clone(),
                    q: None,
                    offset_date,
                    offset_id,
                    offset_topic,
                    limit: 100,
                },
                self.config.reconnect_timeout,
            )
            .await?;

            if batch.topics.is_empty() {
                break;
            }
            raw_count += batch.topics.len();

            let mut next_cursor: Option<(i32, i32, i32)> = None;
            for topic in batch.topics {
                match topic {
                    tl::enums::ForumTopic::Topic(t) => {
                        next_cursor = Some((t.date, t.top_message, t.id));
                        if seen_topic_ids.insert(t.id) {
                            out.push(ForumTopicSummary {
                                id: t.id,
                                title: t.title,
                                icon_color: t.icon_color,
                                icon_emoji_id: t.icon_emoji_id,
                                top_message: t.top_message,
                                closed: t.closed,
                                pinned: t.pinned,
                                hidden: t.hidden,
                            });
                        }
                    }
                    tl::enums::ForumTopic::Deleted(d) => {
                        next_cursor = Some((offset_date, offset_id, d.id));
                    }
                }
            }

            if raw_count >= batch.count as usize {
                break;
            }
            let Some((nd, ni, nt)) = next_cursor else {
                break;
            };
            offset_date = nd;
            offset_id = ni;
            offset_topic = nt;
        }

        Ok(out)
    }

    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let mut out = Vec::new();
        let mut seen_user_ids: HashSet<i64> = HashSet::new();
        match peer.kind {
            PeerIdKind::Channel => {
                let tl_filter = match filter {
                    ParticipantFilter::Default | ParticipantFilter::Recent => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsRecent
                    }
                    ParticipantFilter::Admins => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins
                    }
                    ParticipantFilter::Kicked { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(
                            tl::types::ChannelParticipantsKicked { q: query },
                        )
                    }
                    ParticipantFilter::Banned { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(
                            tl::types::ChannelParticipantsBanned { q: query },
                        )
                    }
                    ParticipantFilter::Bots => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBots
                    }
                    ParticipantFilter::Search { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(
                            tl::types::ChannelParticipantsSearch { q: query },
                        )
                    }
                };
                let mut offset = 0i32;
                loop {
                    let tl::enums::channels::ChannelParticipants::Participants(batch) =
                        invoke_dc_with_timeout(
                            &handle,
                            home_dc,
                            &tl::functions::channels::GetParticipants {
                                channel: to_input_channel(peer)?,
                                filter: tl_filter.clone(),
                                offset,
                                limit: 200,
                                hash: 0,
                            },
                            self.config.reconnect_timeout,
                        )
                        .await?
                    else {
                        break;
                    };
                    let step = if !batch.participants.is_empty() {
                        batch.participants.len()
                    } else {
                        batch.users.len()
                    };
                    for u in batch.users {
                        if let tl::enums::User::User(user) = u
                            && seen_user_ids.insert(user.id)
                        {
                            out.push(UserSummary {
                                id: user.id,
                                access_hash: user.access_hash,
                                username: user.username,
                                phone: user.phone,
                                first_name: user.first_name,
                                last_name: user.last_name,
                                is_bot: user.bot,
                            });
                        }
                    }
                    if step == 0 {
                        break;
                    }
                    offset = offset.saturating_add(step as i32);
                    if (offset as usize) >= batch.count.max(0) as usize {
                        break;
                    }
                }
            }
            PeerIdKind::Chat => {
                let tl::enums::messages::ChatFull::Full(full) = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::messages::GetFullChat { chat_id: peer.id },
                    self.config.reconnect_timeout,
                )
                .await?;
                for u in full.users {
                    if let tl::enums::User::User(user) = u
                        && seen_user_ids.insert(user.id)
                    {
                        out.push(UserSummary {
                            id: user.id,
                            access_hash: user.access_hash,
                            username: user.username,
                            phone: user.phone,
                            first_name: user.first_name,
                            last_name: user.last_name,
                            is_bot: user.bot,
                        });
                    }
                }
            }
            PeerIdKind::User => {}
        }
        Ok(out)
    }

    async fn send_text_message(&self, req: SendTextRequest) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let peer = to_input_peer(&req.target)?;
        let reply_to = build_input_reply_to(req.reply_to_msg_id, req.reply_to_topic_id);
        let entities = (!req.entities.is_empty()).then(|| to_tl_entities(&req.entities));

        let updates = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::messages::SendMessage {
                no_webpage: req.no_webpage,
                silent: req.silent,
                background: false,
                clear_draft: false,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                allow_paid_floodskip: false,
                peer,
                reply_to,
                message: req.text,
                random_id: next_random_i64()?,
                reply_markup: None,
                entities,
                schedule_date: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                rich_message: None,
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let mut sent_ids = Vec::new();
        collect_update_msg_ids(updates, &mut sent_ids);
        Ok(sent_ids)
    }

    async fn send_media(&self, req: SendMediaRequest) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let peer = to_input_peer(&req.target)?;
        let reply_to = build_input_reply_to(req.reply_to_msg_id, req.reply_to_topic_id);

        let mut sent_ids = Vec::new();
        if req.items.len() > 1 {
            let mut multi = Vec::with_capacity(req.items.len());
            for item in &req.items {
                let entities = (!item.caption_entities.is_empty())
                    .then(|| to_tl_entities(&item.caption_entities));
                multi.push(tl::enums::InputSingleMedia::Media(
                    tl::types::InputSingleMedia {
                        media: build_input_media(item),
                        random_id: next_random_i64()?,
                        message: item.caption.clone(),
                        entities,
                    },
                ));
            }
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::SendMultiMedia {
                    silent: req.silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    multi_media: multi,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        } else if let Some(item) = req.items.first() {
            let entities =
                (!item.caption_entities.is_empty()).then(|| to_tl_entities(&item.caption_entities));
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::SendMedia {
                    silent: req.silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    media: build_input_media(item),
                    message: item.caption.clone(),
                    random_id: next_random_i64()?,
                    reply_markup: None,
                    entities,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                    suggested_post: None,
                    schedule_repeat_period: None,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        }
        Ok(sent_ids)
    }

    async fn send_existing_media(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let peer = to_input_peer(&req.target)?;
        let reply_to = build_input_reply_to(req.reply_to_msg_id, req.reply_to_topic_id);

        let mut sent_ids = Vec::new();
        if req.items.len() > 1 {
            let mut multi = Vec::with_capacity(req.items.len());
            for item in &req.items {
                let entities = (!item.caption_entities.is_empty())
                    .then(|| to_tl_entities(&item.caption_entities));
                multi.push(tl::enums::InputSingleMedia::Media(
                    tl::types::InputSingleMedia {
                        media: build_existing_input_media(item)?,
                        random_id: next_random_i64()?,
                        message: item.caption.clone(),
                        entities,
                    },
                ));
            }
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::SendMultiMedia {
                    silent: req.silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    multi_media: multi,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        } else if let Some(item) = req.items.first() {
            let entities =
                (!item.caption_entities.is_empty()).then(|| to_tl_entities(&item.caption_entities));
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::SendMedia {
                    silent: req.silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    media: build_existing_input_media(item)?,
                    message: item.caption.clone(),
                    random_id: next_random_i64()?,
                    reply_markup: None,
                    entities,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                    suggested_post: None,
                    schedule_repeat_period: None,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        }
        Ok(sent_ids)
    }

    async fn forward_messages(&self, req: ForwardRequest) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let mut random_id = Vec::with_capacity(req.message_ids.len());
        for _ in &req.message_ids {
            random_id.push(next_random_i64()?);
        }
        let updates = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::messages::ForwardMessages {
                silent: req.silent,
                background: false,
                with_my_score: false,
                drop_author: req.drop_author,
                drop_media_captions: req.drop_captions,
                noforwards: false,
                from_ephemeral: false,
                allow_paid_floodskip: false,
                from_peer: to_input_peer(&req.from)?,
                id: req.message_ids,
                random_id,
                to_peer: to_input_peer(&req.to)?,
                top_msg_id: req.reply_to_topic_id.filter(|&id| id > 0),
                reply_to: None,
                schedule_date: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                video_timestamp: None,
                allow_paid_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let mut ids = Vec::new();
        collect_update_msg_ids(updates, &mut ids);
        Ok(ids)
    }

    async fn init_takeout(
        &self,
        config: &TakeoutConfig,
    ) -> Result<TakeoutSessionId, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        init_takeout_session(
            &handle,
            self.session.home_dc_id(),
            config,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn finish_takeout(
        &self,
        id: TakeoutSessionId,
        success: bool,
    ) -> Result<(), ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        finish_takeout_session(
            &handle,
            self.session.home_dc_id(),
            id,
            success,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn get_self_user(&self) -> Result<Option<UserSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let users = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        for entry in users {
            if let tl::enums::User::User(user) = entry {
                self.session.seed_peer(PeerRefData {
                    id: user.id,
                    kind: PeerIdKind::User,
                    access_hash: user.access_hash,
                });
                return Ok(Some(UserSummary {
                    id: user.id,
                    access_hash: user.access_hash,
                    username: user.username,
                    phone: user.phone,
                    first_name: user.first_name,
                    last_name: user.last_name,
                    is_bot: user.bot,
                }));
            }
        }
        Ok(None)
    }

    async fn log_out(&self) -> Result<(), ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let _res: tl::enums::auth::LoggedOut = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::auth::LogOut {},
            self.config.reconnect_timeout,
        )
        .await?;
        Ok(())
    }

    async fn request_login_code(
        &self,
        phone: &str,
        api_hash: &str,
    ) -> Result<CodeToken, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let proxy_url = self.proxy_url.read().await.clone();
        request_login_code_rpc(
            &handle,
            &self.session,
            self.config.api_id,
            api_hash,
            phone,
            AuthPreauthContext {
                proxy_url: proxy_url.as_deref(),
                test_dc_key: self.test_dc_key.as_ref(),
                use_ipv6: self.config.use_ipv6,
                reconnect_timeout: self.config.reconnect_timeout,
            },
        )
        .await
    }

    async fn sign_in_code(
        &self,
        token: &CodeToken,
        code: &str,
    ) -> Result<AuthOutcome, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        sign_in_code_rpc(
            &handle,
            &self.session,
            token,
            code,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn password_challenge(&self) -> Result<PasswordChallenge, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        fetch_password_challenge(
            &handle,
            self.session.home_dc_id(),
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn check_password(
        &self,
        challenge: &PasswordChallenge,
        password: &[u8],
    ) -> Result<AuthOutcome, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        check_password_rpc(
            &handle,
            &self.session,
            challenge,
            password,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn export_login_token(
        &self,
        api_hash: &str,
        except_ids: &[i64],
    ) -> Result<QrLoginStep, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        export_login_token_rpc(
            &handle,
            &self.session,
            self.config.api_id,
            api_hash,
            except_ids,
            self.config.reconnect_timeout,
        )
        .await
    }

    async fn import_login_token(
        &self,
        dc_id: i32,
        token: &[u8],
    ) -> Result<QrLoginStep, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let proxy_url = self.proxy_url.read().await.clone();
        import_login_token_rpc(
            &handle,
            &self.session,
            dc_id,
            token,
            AuthPreauthContext {
                proxy_url: proxy_url.as_deref(),
                test_dc_key: self.test_dc_key.as_ref(),
                use_ipv6: self.config.use_ipv6,
                reconnect_timeout: self.config.reconnect_timeout,
            },
        )
        .await
    }

    async fn set_proxy(&self, proxy: ProxyConfig) -> Result<(), ProtocolError> {
        let (new_main, new_proxy_url) =
            spawn_main_connection(&self.session, &self.config, &proxy).await?;
        let new_handle = new_main.handle.clone();
        {
            let mut guard = self.main.write().await;
            guard.handle.quit();
            *guard = new_main;
        }
        *self.proxy_url.write().await = new_proxy_url.clone();
        self.lane_pool
            .set_proxy_url(new_handle, new_proxy_url)
            .await;
        self.cdn_client.clear_senders().await;
        Ok(())
    }

    async fn ntp_offset(&self, server: &str) -> Result<i64, ProtocolError> {
        let timeout = self
            .config
            .reconnect_timeout
            .filter(|d| !d.is_zero())
            .map_or(Duration::from_secs(5), |d| d.min(Duration::from_secs(5)));
        query_ntp_offset_ms(server, timeout).await
    }

    async fn snapshot_session(&self) -> Result<SessionSnapshot, ProtocolError> {
        Ok(self.session.export_snapshot())
    }
}

#[async_trait]
impl MediaPool for GrammersBackend {
    async fn acquire_lane(
        &self,
        dc_id: i32,
        purpose: MediaLanePurpose,
    ) -> Result<LaneLease, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        if (self.test_dc_key.is_some() && !self.config_refreshed.load(Ordering::Acquire))
            || (!self.session.has_dc_endpoint(dc_id) && dc_id != home_dc)
        {
            self.refresh_dc_config()
                .await
                .map_err(|e| tag_flood_dc(e, home_dc))?;
        }
        let (_lane, lease) = self.lane_pool.acquire_lane(dc_id, purpose).await?;
        Ok(lease)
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
        validate_download_chunk(offset, limit, precise)?;
        let offset_i64 = i64::try_from(offset).map_err(|_| {
            ProtocolError::InvalidChunkSpec(format!("offset {offset} exceeds i64::MAX"))
        })?;
        let tl_loc = to_input_file_location(location)?;
        let req = tl::functions::upload::GetFile {
            precise,
            cdn_supported,
            location: tl_loc,
            offset: offset_i64,
            limit,
        };

        let resp = match takeout_id {
            Some(tid) => {
                self.lane_pool
                    .invoke_on_lease(lease, &wrap_with_takeout(tid, req))
                    .await?
            }
            None => self.lane_pool.invoke_on_lease(lease, &req).await?,
        };

        match resp {
            tl::enums::upload::File::File(f) => Ok(DownloadChunk {
                offset,
                bytes: f.bytes,
                file_type: format!("{:?}", f.r#type),
                mtime: f.mtime,
            }),
            tl::enums::upload::File::CdnRedirect(r) => {
                let key: [u8; 32] = r.encryption_key.try_into().map_err(|_| {
                    ProtocolError::ProtocolViolation(
                        "invalid CDN encryption_key length".to_string(),
                    )
                })?;
                let iv: [u8; 16] = r.encryption_iv.try_into().map_err(|_| {
                    ProtocolError::ProtocolViolation("invalid CDN encryption_iv length".to_string())
                })?;
                Err(ProtocolError::CdnRedirect(Box::new(CdnRedirectInfo {
                    dc_id: r.dc_id,
                    file_token: r.file_token,
                    encryption_key: key,
                    encryption_iv: iv,
                    file_hashes: convert_tl_hashes(r.file_hashes),
                    location: Some(location.clone()),
                })))
            }
        }
    }

    async fn get_cdn_file_chunk(
        &self,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        self.ensure_home_ready()
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))?;
        if (self.test_dc_key.is_some() && !self.config_refreshed.load(Ordering::Acquire))
            || (!self.session.has_dc_endpoint(master_dc_id) && master_dc_id != home_dc)
            || self
                .session
                .dc_endpoint_table()
                .cdn_addr(redirect.dc_id, self.config.use_ipv6)
                .is_none()
        {
            self.refresh_dc_config()
                .await
                .map_err(|e| tag_flood_dc(e, home_dc))?;
        }
        let table = self.session.dc_endpoint_table();
        let cdn_addr = table
            .cdn_addr(redirect.dc_id, self.config.use_ipv6)
            .ok_or_else(|| {
                ProtocolError::NotFound(format!("no CDN endpoint for DC {}", redirect.dc_id))
            })?;
        let handle = self.main.read().await.handle.clone();
        let proxy_url = self.proxy_url.read().await.clone();
        self.cdn_client
            .fetch_cdn_chunk_with_fallback(
                &handle,
                &self.lane_pool,
                home_dc,
                redirect,
                master_dc_id,
                cdn_addr,
                proxy_url.as_deref(),
                offset,
                limit,
                precise,
            )
            .await
    }

    async fn save_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if part_index < 0 {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "upload part_index must be non-negative, got {part_index}"
            )));
        }
        let part_len = i32::try_from(bytes.len()).map_err(|_| {
            ProtocolError::InvalidChunkSpec("upload part size exceeds i32::MAX".to_string())
        })?;
        validate_upload_part(part_len, true)?;
        let req = tl::functions::upload::SaveFilePart {
            file_id,
            file_part: part_index,
            bytes,
        };
        let ok: bool = self.lane_pool.invoke_on_lease(lease, &req).await?;
        if !ok {
            return Err(ProtocolError::ProtocolViolation(
                "upload.saveFilePart returned false".to_string(),
            ));
        }
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        total_parts: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if part_index < 0 || total_parts <= 0 || part_index >= total_parts {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "invalid big upload part indices: part_index={part_index}, total_parts={total_parts}"
            )));
        }
        let part_len = i32::try_from(bytes.len()).map_err(|_| {
            ProtocolError::InvalidChunkSpec("upload part size exceeds i32::MAX".to_string())
        })?;
        let is_last = part_index + 1 == total_parts;
        validate_upload_part(part_len, is_last)?;
        let req = tl::functions::upload::SaveBigFilePart {
            file_id,
            file_part: part_index,
            file_total_parts: total_parts,
            bytes,
        };
        let ok: bool = self.lane_pool.invoke_on_lease(lease, &req).await?;
        if !ok {
            return Err(ProtocolError::ProtocolViolation(
                "upload.saveBigFilePart returned false".to_string(),
            ));
        }
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        self.lane_pool.metrics().await
    }
}

fn peer_from_resolved(
    resolved: tl::types::contacts::ResolvedPeer,
) -> Result<PeerRefData, ProtocolError> {
    match resolved.peer {
        tl::enums::Peer::User(u) => {
            let access_hash = resolved.users.into_iter().find_map(|usr| match usr {
                tl::enums::User::User(inner) if inner.id == u.user_id => inner.access_hash,
                _ => None,
            });
            Ok(PeerRefData {
                id: u.user_id,
                kind: PeerIdKind::User,
                access_hash,
            })
        }
        tl::enums::Peer::Chat(c) => Ok(PeerRefData {
            id: c.chat_id,
            kind: PeerIdKind::Chat,
            access_hash: None,
        }),
        tl::enums::Peer::Channel(ch) => {
            let access_hash = resolved.chats.into_iter().find_map(|c| match c {
                tl::enums::Chat::Channel(inner) if inner.id == ch.channel_id => inner.access_hash,
                _ => None,
            });
            Ok(PeerRefData {
                id: ch.channel_id,
                kind: PeerIdKind::Channel,
                access_hash,
            })
        }
    }
}

fn to_input_file(desc: &UploadedFileDescriptor) -> tl::enums::InputFile {
    if desc.is_big {
        tl::enums::InputFile::Big(tl::types::InputFileBig {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name.clone(),
        })
    } else {
        tl::enums::InputFile::File(tl::types::InputFile {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name.clone(),
            md5_checksum: desc.md5_checksum.clone(),
        })
    }
}

fn build_input_reply_to(
    msg_id: Option<i32>,
    topic_id: Option<i32>,
) -> Option<tl::enums::InputReplyTo> {
    let reply_msg = msg_id.filter(|&id| id > 0);
    let top_msg = topic_id.filter(|&id| id > 0);
    reply_msg.or(top_msg).map(|id| {
        tl::enums::InputReplyTo::Message(tl::types::InputReplyToMessage {
            reply_to_msg_id: id,
            top_msg_id: top_msg,
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            quote_rich: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
        })
    })
}

fn build_input_media(desc: &UploadedFileDescriptor) -> tl::enums::InputMedia {
    let file = to_input_file(desc);
    if desc.is_photo {
        tl::enums::InputMedia::UploadedPhoto(tl::types::InputMediaUploadedPhoto {
            spoiler: false,
            file,
            stickers: None,
            ttl_seconds: None,
            video: None,
            live_photo: false,
        })
    } else {
        let mut attributes = vec![tl::enums::DocumentAttribute::Filename(
            tl::types::DocumentAttributeFilename {
                file_name: desc.name.clone(),
            },
        )];
        if let Some(vm) = desc.video_meta {
            attributes.push(tl::enums::DocumentAttribute::Video(
                tl::types::DocumentAttributeVideo {
                    round_message: vm.round_message,
                    supports_streaming: vm.supports_streaming,
                    nosound: desc.nosound_video,
                    duration: (vm.duration_ms as f64) / 1000.0,
                    w: vm.width,
                    h: vm.height,
                    preload_prefix_size: None,
                    video_start_ts: None,
                    video_codec: None,
                },
            ));
        }
        if let Some(ref am) = desc.audio_meta {
            attributes.push(tl::enums::DocumentAttribute::Audio(
                tl::types::DocumentAttributeAudio {
                    voice: am.voice,
                    duration: am.duration_secs,
                    title: am.title.clone(),
                    performer: am.performer.clone(),
                    waveform: None,
                },
            ));
        }
        tl::enums::InputMedia::UploadedDocument(tl::types::InputMediaUploadedDocument {
            nosound_video: desc.nosound_video,
            force_file: desc.force_file,
            spoiler: false,
            file,
            thumb: desc.thumb.as_deref().map(to_input_file),
            mime_type: desc.mime_type.clone(),
            attributes,
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        })
    }
}

fn build_existing_input_media(
    item: &SendExistingMediaItem,
) -> Result<tl::enums::InputMedia, ProtocolError> {
    match &item.location {
        FileLocation::Photo {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(tl::enums::InputMedia::Photo(tl::types::InputMediaPhoto {
            spoiler: item.spoiler,
            live_photo: false,
            id: tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
            }),
            ttl_seconds: None,
            video: None,
        })),
        FileLocation::Document {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(tl::enums::InputMedia::Document(
            tl::types::InputMediaDocument {
                spoiler: item.spoiler,
                id: tl::enums::InputDocument::Document(tl::types::InputDocument {
                    id: *id,
                    access_hash: *access_hash,
                    file_reference: file_reference.clone(),
                }),
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
                query: None,
            },
        )),
        FileLocation::PeerPhoto { .. } => Err(ProtocolError::InvalidLink(
            "cannot send PeerPhoto as existing message media".to_string(),
        )),
    }
}

fn push_unique_id(out: &mut Vec<i32>, id: i32) {
    if !out.contains(&id) {
        out.push(id);
    }
}

fn collect_update_list_msg_ids(updates: Vec<tl::enums::Update>, out: &mut Vec<i32>) {
    for upd in updates {
        match upd {
            tl::enums::Update::MessageId(m) => push_unique_id(out, m.id),
            tl::enums::Update::NewMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message {
                    push_unique_id(out, inner.id);
                }
            }
            tl::enums::Update::NewChannelMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message {
                    push_unique_id(out, inner.id);
                }
            }
            _ => {}
        }
    }
}

fn collect_update_msg_ids(updates: tl::enums::Updates, out: &mut Vec<i32>) {
    match updates {
        tl::enums::Updates::Updates(u) => collect_update_list_msg_ids(u.updates, out),
        tl::enums::Updates::Combined(u) => collect_update_list_msg_ids(u.updates, out),
        tl::enums::Updates::UpdateShortMessage(m) => push_unique_id(out, m.id),
        tl::enums::Updates::UpdateShortSentMessage(m) => push_unique_id(out, m.id),
        _ => {}
    }
}

fn next_random_i64() -> Result<i64, ProtocolError> {
    let mut buf = [0u8; 8];
    getrandom::fill(&mut buf)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    Ok(i64::from_le_bytes(buf))
}
