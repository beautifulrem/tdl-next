pub(crate) mod connection;
mod dialogs;
mod media_pool;
mod messaging;
mod peers;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use grammers_mtsender::SenderPoolHandle;
use grammers_tl_types as tl;
use zeroize::Zeroizing;

use crate::auth::{
    AuthOutcome, AuthPreauthContext, CodeToken, PasswordChallenge, QrLoginStep, check_password_rpc,
    export_login_token_rpc, fetch_password_challenge, import_login_token_rpc,
    request_login_code_rpc, sign_in_code_rpc,
};
use crate::cdn::{CdnClient, RsaPublicKeyEntry};
use crate::error::ProtocolError;
use crate::fileref::{fetch_messages, refresh_origin_media};
use crate::lanes::MediaLanePool;
use crate::links::LinkTarget;
use crate::ntp::query_ntp_offset_ms;
use crate::proxy::ProxyConfig;
use crate::session::{SessionSnapshot, TdlSession};
use crate::takeout::{finish_takeout_session, init_takeout_session};
use crate::timeout::capped;
use crate::traits::{AuthBackend, ChatBackend, ConnectionBackend, MessageSender, TakeoutBackend};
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

use connection::spawn_main_connection;
pub(crate) use connection::{
    MainHandle, invoke_dc_raw_with_timeout, invoke_dc_with_timeout, invoke_sender_raw_with_timeout,
    tag_flood_dc,
};

/// Concrete [`crate::MtprotoBackend`] + [`crate::traits::MediaPool`] powered by `grammers 0.12.0`
/// with isolated multi-connection media lanes, strict-TLS proxy bridging, and
/// verified CDN AES-256-CTR + `FileHash` SHA-256 handling.
pub struct GrammersBackend {
    pub(super) config: BackendConfig,
    pub(super) session: Arc<TdlSession>,
    pub(super) main: MainHandle,
    pub(super) lane_pool: MediaLanePool,
    pub(super) cdn_client: CdnClient,
    pub(super) proxy_url: RwLock<Option<Zeroizing<String>>>,
    pub(super) test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
    config_refresh_epoch: AtomicU64,
    pub(super) config_refresh_lock: tokio::sync::Mutex<()>,
    pub(super) missing_cdn_dcs: Mutex<HashSet<i32>>,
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
            if dc_id <= 0 {
                return Err(ProtocolError::InvalidInput(format!(
                    "endpoint override DC id must be positive, got {dc_id}"
                )));
            }
            let Some(addr) = crate::session::normalize_socket_addr(addr) else {
                return Err(ProtocolError::InvalidInput(format!(
                    "endpoint override address must have a non-zero port and non-unspecified IP, got {addr}"
                )));
            };
            session.clear_unauthed_default_endpoints();
            session.set_dc_endpoint(dc_id, addr, None, false, false);
            if !session.has_auth_key(session.home_dc_id()) {
                session.set_home_dc_id(dc_id);
            }
        }

        let (main_conn, proxy_url) =
            spawn_main_connection(&session, &config, &config.proxy).await?;
        let main = MainHandle::new(main_conn, Arc::clone(&session), config.clone());
        let lane_pool = MediaLanePool::new(
            config.clone(),
            test_dc_key.clone(),
            Arc::clone(&session),
            main.clone(),
            proxy_url.clone(),
        );
        let cdn_client = CdnClient::new(
            config.api_id,
            test_cdn_key,
            config.reconnect_timeout,
            proxy_url.clone(),
        );

        Ok(Self {
            config,
            session,
            main,
            lane_pool,
            cdn_client,
            proxy_url: RwLock::new(proxy_url),
            test_dc_key,
            config_refresh_epoch: AtomicU64::new(0),
            config_refresh_lock: tokio::sync::Mutex::new(()),
            missing_cdn_dcs: Mutex::new(HashSet::new()),
        })
    }

    pub(super) async fn ensure_dc_ready(&self, dc_id: i32) -> Result<(), ProtocolError> {
        self.refresh_dc_config_if(|| {
            self.test_dc_key.is_some()
                && !self.session.has_dc_endpoint(dc_id, self.config.use_ipv6)
                && dc_id != self.session.home_dc_id()
        })
        .await?;
        self.lane_pool.ensure_test_dc_auth_key(dc_id).await
    }

    pub(super) async fn ensure_home_ready(&self) -> Result<(), ProtocolError> {
        self.ensure_dc_ready(self.session.home_dc_id()).await
    }

    /// The main connection's handle, once the home DC is ready.
    pub(super) async fn home_handle(&self) -> Result<MainHandle, ProtocolError> {
        self.ensure_home_ready().await?;
        Ok(self.main.clone())
    }

    /// Sends `request` to the home DC on the main connection, bounded by the reconnect
    /// timeout. FLOOD_WAIT is not tagged with the DC.
    pub(super) async fn invoke_home<R: tl::RemoteCall>(
        &self,
        request: &R,
    ) -> Result<R::Return, ProtocolError> {
        let handle = self.home_handle().await?;
        let home_dc = self.session.home_dc_id();
        invoke_dc_with_timeout(&handle, home_dc, request, self.config.reconnect_timeout).await
    }

    pub(super) fn is_config_refreshed(&self) -> bool {
        self.config_refresh_epoch.load(Ordering::Acquire) > 0
    }

    /// Runs `help.getConfig` while caller already holds `config_refresh_lock`.
    async fn refresh_dc_config_locked(&self) -> Result<DcEndpointTable, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        self.lane_pool.ensure_test_dc_auth_key(home_dc).await?;
        let tl::enums::Config::Config(cfg) = invoke_dc_with_timeout(
            &self.main,
            home_dc,
            &tl::functions::help::GetConfig {},
            self.config.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, home_dc))?;
        self.session.absorb_tl_config(&cfg);
        let table = self.session.dc_endpoint_table();
        self.missing_cdn_dcs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|&dc| table.cdn_addr(dc, self.config.use_ipv6).is_none());
        self.config_refresh_epoch.fetch_add(1, Ordering::AcqRel);
        Ok(table)
    }

    /// Refreshes DC config at most once across concurrent callers whose `needs` predicate holds.
    pub(super) async fn refresh_dc_config_if<F>(&self, needs: F) -> Result<(), ProtocolError>
    where
        F: Fn() -> bool,
    {
        let seen_epoch = self.config_refresh_epoch.load(Ordering::Acquire);
        if !needs() {
            return Ok(());
        }
        let _guard = self.config_refresh_lock.lock().await;
        if self.config_refresh_epoch.load(Ordering::Acquire) == seen_epoch && needs() {
            self.refresh_dc_config_locked().await?;
        }
        Ok(())
    }

    /// Queries `help.getConfig` on `home_dc` and updates `TdlSession`'s
    /// primary, `media_only`, and `cdn` DC tables.
    pub async fn refresh_dc_config(&self) -> Result<DcEndpointTable, ProtocolError> {
        let _guard = self.config_refresh_lock.lock().await;
        self.refresh_dc_config_locked().await
    }

    /// Exports authorization from `home_dc` for `dc_id`.
    pub async fn export_auth(&self, dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        let handle = self.home_handle().await?;
        export_authorization_rpc(
            &handle,
            self.session.home_dc_id(),
            dc_id,
            self.config.reconnect_timeout,
        )
        .await
    }

    /// Imports authorization onto `dc_id`.
    pub async fn import_auth(&self, dc_id: i32, auth: ExportedAuth) -> Result<(), ProtocolError> {
        self.ensure_dc_ready(dc_id).await?;
        import_authorization_rpc(&self.main, dc_id, auth, self.config.reconnect_timeout).await
    }

    fn auth_preauth_context<'a>(
        &'a self,
        proxy_url: &'a Option<Zeroizing<String>>,
    ) -> AuthPreauthContext<'a> {
        AuthPreauthContext {
            proxy_url: proxy_url.as_deref().map(String::as_str),
            test_dc_key: self.test_dc_key.as_ref(),
            use_ipv6: self.config.use_ipv6,
            reconnect_timeout: self.config.reconnect_timeout,
        }
    }

    /// Gracefully shuts down the main connection, media lanes, CDN senders, and proxy bridge.
    pub async fn shutdown(&self) {
        self.main.shutdown().await;
        self.lane_pool.shutdown();
        self.cdn_client.shutdown();
    }
}

#[async_trait]
impl ConnectionBackend for GrammersBackend {
    fn home_dc(&self) -> i32 {
        self.session.home_dc_id()
    }

    async fn dc_options(&self) -> Result<DcEndpointTable, ProtocolError> {
        Ok(self.session.dc_endpoint_table())
    }

    async fn app_config_hints(&self) -> Result<AppConfigHints, ProtocolError> {
        let res = self
            .invoke_home(&tl::functions::help::GetAppConfig { hash: 0 })
            .await?;
        Ok(parse_app_config_hints(res))
    }

    async fn set_proxy(&self, proxy: ProxyConfig) -> Result<(), ProtocolError> {
        let (new_main, new_proxy_url) =
            spawn_main_connection(&self.session, &self.config, &proxy).await?;
        // Hold `main.write()` across the switchover so concurrent `set_proxy` calls cannot
        // interleave `main` with `proxy_url`/`lane_pool`, and keep `old_main` (and any
        // `LoopbackSocksBridge`) alive until every consumer points at `new_proxy_url`.
        let mut old_main = {
            let mut guard = self.main.write().await;
            let Some(old) = guard.replace(new_main) else {
                return Err(ProtocolError::TransientDisconnect(
                    "backend shut down".to_string(),
                ));
            };
            *self
                .proxy_url
                .write()
                .unwrap_or_else(PoisonError::into_inner) = new_proxy_url.clone();
            self.lane_pool.set_proxy_url(new_proxy_url.clone());
            self.cdn_client.set_proxy_url(new_proxy_url);
            self.missing_cdn_dcs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            old
        };
        old_main.shutdown();
        Ok(())
    }

    async fn ntp_offset(&self, server: &str) -> Result<i64, ProtocolError> {
        let timeout = capped(self.config.reconnect_timeout, Duration::from_secs(5));
        query_ntp_offset_ms(server, timeout).await
    }

    async fn snapshot_session(&self) -> Result<SessionSnapshot, ProtocolError> {
        Ok(self.session.export_snapshot())
    }
}

#[async_trait]
impl ChatBackend for GrammersBackend {
    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError> {
        self.resolve_peer_impl(target).await
    }

    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        fetch_messages(
            &handle,
            self.session.home_dc_id(),
            peer,
            ids,
            self.config.reconnect_timeout,
            Some(&self.session),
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
        let handle = self.home_handle().await?;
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
}

#[async_trait]
impl MessageSender for GrammersBackend {
    async fn send_text_message(&self, req: SendTextRequest) -> Result<Vec<i32>, ProtocolError> {
        self.send_text_message_impl(req).await
    }

    async fn prepare_media_album(
        &self,
        req: &SendMediaRequest,
    ) -> Result<Option<SendExistingMediaRequest>, ProtocolError> {
        self.prepare_media_album_impl(req).await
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
}

#[async_trait]
impl TakeoutBackend for GrammersBackend {
    async fn init_takeout(
        &self,
        config: &TakeoutConfig,
    ) -> Result<TakeoutSessionId, ProtocolError> {
        let handle = self.home_handle().await?;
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
        let handle = self.home_handle().await?;
        finish_takeout_session(
            &handle,
            self.session.home_dc_id(),
            id,
            success,
            self.config.reconnect_timeout,
        )
        .await
    }
}

#[async_trait]
impl AuthBackend for GrammersBackend {
    async fn get_self_user(&self) -> Result<Option<UserSummary>, ProtocolError> {
        self.get_self_user_impl().await
    }

    async fn log_out(&self) -> Result<(), ProtocolError> {
        let _res: tl::enums::auth::LoggedOut =
            self.invoke_home(&tl::functions::auth::LogOut {}).await?;
        Ok(())
    }

    async fn request_login_code(
        &self,
        phone: &str,
        api_hash: &str,
    ) -> Result<CodeToken, ProtocolError> {
        let handle = self.home_handle().await?;
        let proxy_url = self
            .proxy_url
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        request_login_code_rpc(
            &handle,
            &self.session,
            self.config.api_id,
            api_hash,
            phone,
            self.auth_preauth_context(&proxy_url),
        )
        .await
    }

    async fn sign_in_code(
        &self,
        token: &CodeToken,
        code: &str,
    ) -> Result<AuthOutcome, ProtocolError> {
        let handle = self.home_handle().await?;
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
        let handle = self.home_handle().await?;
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
        let handle = self.home_handle().await?;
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
        let handle = self.home_handle().await?;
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
        let handle = self.home_handle().await?;
        let proxy_url = self
            .proxy_url
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        import_login_token_rpc(
            &handle,
            &self.session,
            dc_id,
            token,
            self.auth_preauth_context(&proxy_url),
        )
        .await
    }
}

pub(crate) async fn export_authorization_rpc(
    handle: &MainHandle,
    home_dc: i32,
    dc_id: i32,
    timeout: Option<Duration>,
) -> Result<ExportedAuth, ProtocolError> {
    let tl::enums::auth::ExportedAuthorization::Authorization(exp) = invoke_dc_with_timeout(
        handle,
        home_dc,
        &tl::functions::auth::ExportAuthorization { dc_id },
        timeout,
    )
    .await
    .map_err(|e| tag_flood_dc(e, home_dc))?;
    Ok(ExportedAuth {
        id: exp.id,
        bytes: exp.bytes,
    })
}

struct ZeroizingImportAuth(tl::functions::auth::ImportAuthorization);

impl Drop for ZeroizingImportAuth {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.0.bytes.zeroize();
    }
}

fn build_import_auth(mut auth: ExportedAuth) -> ZeroizingImportAuth {
    ZeroizingImportAuth(tl::functions::auth::ImportAuthorization {
        id: auth.id,
        bytes: std::mem::take(&mut auth.bytes),
    })
}

pub(crate) async fn import_authorization_rpc(
    handle: &MainHandle,
    dc_id: i32,
    auth: ExportedAuth,
    timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    let req = build_import_auth(auth);
    let _res: tl::enums::auth::Authorization =
        invoke_dc_with_timeout(handle, dc_id, &req.0, timeout)
            .await
            .map_err(|e| tag_flood_dc(e, dc_id))?;
    Ok(())
}

pub(crate) struct ImportAuthOutcome {
    pub(crate) result: Result<(), ProtocolError>,
    pub(crate) timed_out: bool,
    pub(crate) is_404: bool,
}

pub(crate) async fn import_authorization_on_sender(
    handle: &SenderPoolHandle,
    dc_id: i32,
    auth: ExportedAuth,
    timeout: Option<Duration>,
) -> ImportAuthOutcome {
    crate::cooldown::wait_for_dc(dc_id).await;
    let req = build_import_auth(auth);
    let (res, timed_out) =
        invoke_sender_raw_with_timeout::<tl::functions::auth::ImportAuthorization>(
            handle, dc_id, &req.0, timeout,
        )
        .await;
    let is_404 = res
        .as_ref()
        .err()
        .is_some_and(crate::error::is_transport_404);
    ImportAuthOutcome {
        result: res
            .map(|_| ())
            .map_err(|e| tag_flood_dc(ProtocolError::from_invocation_error(e), dc_id)),
        timed_out,
        is_404,
    }
}

const MAX_APP_CONFIG_QUEUE_OPS: usize = 1024;

fn parse_positive_hint(value: f64) -> Option<usize> {
    if !value.is_finite() || value < 1.0 {
        return None;
    }
    Some(value.trunc().min(MAX_APP_CONFIG_QUEUE_OPS as f64) as usize)
}

fn parse_app_config_hints(res: tl::enums::help::AppConfig) -> AppConfigHints {
    let mut hints = AppConfigHints::default();
    if let tl::enums::help::AppConfig::Config(cfg) = res
        && let tl::enums::Jsonvalue::JsonObject(obj) = cfg.config
    {
        for tl::enums::JsonobjectValue::JsonObjectValue(kv) in obj.value {
            let tl::enums::Jsonvalue::JsonNumber(n) = kv.value else {
                continue;
            };
            let Some(count) = parse_positive_hint(n.value) else {
                continue;
            };
            match kv.key.as_str() {
                "small_queue_max_active_operations_count" => {
                    hints.small_queue_max_active_operations_count = count;
                }
                "large_queue_max_active_operations_count" => {
                    hints.large_queue_max_active_operations_count = count;
                }
                _ => {}
            }
        }
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_config_with(entries: &[(&str, f64)]) -> tl::enums::help::AppConfig {
        tl::enums::help::AppConfig::Config(tl::types::help::AppConfig {
            hash: 0,
            config: tl::enums::Jsonvalue::JsonObject(tl::types::JsonObject {
                value: entries
                    .iter()
                    .map(|&(key, value)| {
                        tl::enums::JsonobjectValue::JsonObjectValue(tl::types::JsonObjectValue {
                            key: key.to_string(),
                            value: tl::enums::Jsonvalue::JsonNumber(tl::types::JsonNumber {
                                value,
                            }),
                        })
                    })
                    .collect(),
            }),
        })
    }

    #[test]
    fn parse_app_config_hints_ignores_non_finite_and_clamps_excessive_values() {
        let defaults = AppConfigHints::default();

        let non_finite = parse_app_config_hints(app_config_with(&[
            ("small_queue_max_active_operations_count", f64::INFINITY),
            ("large_queue_max_active_operations_count", f64::NAN),
        ]));
        assert_eq!(non_finite, defaults);

        let clamped = parse_app_config_hints(app_config_with(&[
            ("small_queue_max_active_operations_count", 1e12),
            ("large_queue_max_active_operations_count", 7.9),
        ]));
        assert_eq!(
            clamped.small_queue_max_active_operations_count,
            MAX_APP_CONFIG_QUEUE_OPS
        );
        assert_eq!(clamped.large_queue_max_active_operations_count, 7);

        let below_one = parse_app_config_hints(app_config_with(&[
            ("small_queue_max_active_operations_count", 0.0),
            ("large_queue_max_active_operations_count", -5.0),
        ]));
        assert_eq!(below_one, defaults);
    }
}
