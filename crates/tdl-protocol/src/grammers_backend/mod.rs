mod dialogs;
mod media_pool;
mod messaging;
mod peers;

use std::collections::HashMap;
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
use crate::cdn::{CdnClient, RsaPublicKeyEntry, ensure_dc_auth_key};
use crate::error::ProtocolError;
use crate::fileref::{fetch_messages, refresh_origin_media};
use crate::lanes::{MediaLaneConfig, MediaLanePool};
use crate::links::{LinkTarget, ParsedLink};
use crate::ntp::query_ntp_offset_ms;
use crate::proxy::{LoopbackSocksBridge, ProxyConfig};
use crate::session::{SessionSnapshot, TdlSession};
use crate::takeout::{finish_takeout_session, init_takeout_session};
use crate::traits::MtprotoBackend;
use crate::types::{
    AppConfigHints, DcEndpointTable, DialogSummary, ExportedAuth, ForumTopicSummary,
    ForwardRequest, HistoryQuery, MediaSummary, MessageSummary, OriginRef, ParticipantFilter,
    PeerRefData, SendExistingMediaRequest, SendMediaRequest, SendTextRequest, TakeoutConfig,
    TakeoutSessionId, UserSummary,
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

pub(super) struct MainConnection {
    _client: Client,
    pub(super) handle: SenderPoolHandle,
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

/// Concrete [`MtprotoBackend`] + [`crate::traits::MediaPool`] powered by `grammers 0.12.0`
/// with isolated multi-connection media lanes, strict-TLS proxy bridging, and
/// verified CDN AES-256-CTR + `FileHash` SHA-256 handling.
pub struct GrammersBackend {
    pub(super) config: BackendConfig,
    pub(super) session: Arc<TdlSession>,
    pub(super) main: RwLock<MainConnection>,
    pub(super) lane_pool: MediaLanePool,
    pub(super) cdn_client: CdnClient,
    pub(super) proxy_url: RwLock<Option<String>>,
    pub(super) test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
    dc_auth_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    pub(super) config_refreshed: AtomicBool,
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

    pub(super) async fn ensure_dc_ready(&self, dc_id: i32) -> Result<(), ProtocolError> {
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

    pub(super) async fn ensure_home_ready(&self) -> Result<(), ProtocolError> {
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
        self.resolve_peer_impl(target).await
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
        self.get_history_impl(peer, query).await
    }

    async fn get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.get_replies_impl(peer, msg_id, query).await
    }

    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        self.get_linked_chat_impl(peer).await
    }

    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        self.get_channel_summary_impl(peer).await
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
        self.list_dialogs_impl().await
    }

    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        self.list_forum_topics_impl(peer).await
    }

    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        self.list_participants_impl(peer, filter).await
    }

    async fn send_text_message(&self, req: SendTextRequest) -> Result<Vec<i32>, ProtocolError> {
        self.send_text_message_impl(req).await
    }

    async fn send_media(&self, req: SendMediaRequest) -> Result<Vec<i32>, ProtocolError> {
        self.send_media_impl(req).await
    }

    async fn send_existing_media(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        self.send_existing_media_impl(req).await
    }

    async fn forward_messages(&self, req: ForwardRequest) -> Result<Vec<i32>, ProtocolError> {
        self.forward_messages_impl(req).await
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
        self.get_self_user_impl().await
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
