use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use grammers_mtproto::transport;
use grammers_mtsender::{AutoSleep, ConnectionParams, NoRetries, SenderPool, SenderPoolHandle};
use grammers_tl_types as tl;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;

use crate::cdn::{RsaPublicKeyEntry, ensure_dc_auth_key, generate_media_only_auth_key};
use crate::error::ProtocolError;
use crate::grammers_backend::{invoke_dc_with_timeout, tag_flood_dc};
use crate::session::{MediaLaneSession, TdlSession};
use crate::types::{LaneLease, MediaLanePurpose, MediaPoolMetrics};

/// Configuration for [`MediaLanePool`].
#[derive(Debug, Clone)]
pub struct MediaLaneConfig {
    pub api_id: i32,
    pub max_lanes_per_dc: usize,
    pub use_ipv6: bool,
    pub prefer_media_only: bool,
    pub auto_sleep_threshold: Option<Duration>,
    pub reconnect_timeout: Option<Duration>,
    pub device_model: String,
    pub system_version: String,
    pub app_version: String,
    pub lang_code: String,
    pub(crate) test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
}

impl Default for MediaLaneConfig {
    fn default() -> Self {
        Self {
            api_id: 2040,
            max_lanes_per_dc: 4,
            use_ipv6: false,
            prefer_media_only: true,
            auto_sleep_threshold: None,
            reconnect_timeout: Some(Duration::from_secs(300)),
            device_model: "Desktop".to_string(),
            system_version: "1.0".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            lang_code: "en".to_string(),
            test_dc_key: None,
        }
    }
}

pub(crate) struct MediaLane {
    pub(crate) lane_index: usize,
    pub(crate) is_media_only: bool,
    pub(crate) session_id_tag: u64,
    pub(crate) handle: SenderPoolHandle,
    pub(crate) in_flight: Arc<AtomicUsize>,
    runner_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
}

impl Drop for MediaLane {
    fn drop(&mut self) {
        self.handle.quit();
        self.runner_task.abort();
        self.updates_task.abort();
    }
}

/// Manages N isolated `SenderPool` media lanes per DC (`media_only` preferred),
/// each with its own TCP socket and independent `session_id` sharing the DC `auth_key`.
pub(crate) struct MediaLanePool {
    config: MediaLaneConfig,
    session: Arc<TdlSession>,
    main_handle: RwLock<SenderPoolHandle>,
    proxy_url: RwLock<Option<String>>,
    lanes: RwLock<HashMap<i32, Vec<Arc<MediaLane>>>>,
    auth_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    auth_exported: RwLock<HashSet<i32>>,
    media_auth_exported: RwLock<HashSet<i32>>,
    media_only_disabled: RwLock<HashSet<i32>>,
    next_tag: AtomicU64,
}

impl MediaLanePool {
    pub(crate) fn new(
        config: MediaLaneConfig,
        session: Arc<TdlSession>,
        main_handle: SenderPoolHandle,
        proxy_url: Option<String>,
    ) -> Self {
        Self {
            config,
            session,
            main_handle: RwLock::new(main_handle),
            proxy_url: RwLock::new(proxy_url),
            lanes: RwLock::new(HashMap::new()),
            auth_locks: Mutex::new(HashMap::new()),
            auth_exported: RwLock::new(HashSet::new()),
            media_auth_exported: RwLock::new(HashSet::new()),
            media_only_disabled: RwLock::new(HashSet::new()),
            next_tag: AtomicU64::new(1),
        }
    }

    pub(crate) async fn set_proxy_url(
        &self,
        new_main_handle: SenderPoolHandle,
        proxy_url: Option<String>,
    ) {
        *self.main_handle.write().await = new_main_handle;
        *self.proxy_url.write().await = proxy_url;
        self.media_only_disabled.write().await.clear();
        // Drop existing lanes so subsequent leases dial through the updated proxy.
        let mut guard = self.lanes.write().await;
        for (_, vec) in guard.drain() {
            for lane in vec {
                lane.handle.quit();
            }
        }
    }

    async fn dc_auth_lock(&self, dc_id: i32) -> Arc<Mutex<()>> {
        let mut locks = self.auth_locks.lock().await;
        Arc::clone(
            locks
                .entry(dc_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn resolve_lane_addr(&self, dc_id: i32) -> Result<(SocketAddr, bool), ProtocolError> {
        let table = self.session.dc_endpoint_table();
        let disabled = self.media_only_disabled.read().await.contains(&dc_id);
        if self.config.prefer_media_only
            && !disabled
            && let Some((addr, is_media)) = table.preferred_media_addr(dc_id, self.config.use_ipv6)
        {
            // On live Telegram, `auth.exportAuthorization` cannot target `home_dc` (`DC_ID_INVALID`),
            // and `media_only` servers do not share the primary `home_dc` auth_key. Use primary
            // `home_dc` endpoints for live `home_dc` pools so lanes share the authorized key cleanly.
            let is_live_home_media = is_media
                && dc_id == self.session.home_dc_id()
                && self.config.test_dc_key.is_none()
                && !addr.ip().is_loopback();
            if !is_live_home_media {
                return Ok((addr, is_media));
            }
        }
        table
            .primary_addr(dc_id, self.config.use_ipv6)
            .map(|addr| (addr, false))
            .ok_or_else(|| ProtocolError::NotFound(format!("no endpoint for DC {dc_id}")))
    }

    fn uses_live_media_keyspace(&self, pinned_addr: SocketAddr, is_media_only: bool) -> bool {
        is_media_only && self.config.test_dc_key.is_none() && !pinned_addr.ip().is_loopback()
    }

    async fn spawn_lane(
        &self,
        dc_id: i32,
        lane_index: usize,
        pinned_addr: SocketAddr,
        is_media_only: bool,
    ) -> Arc<MediaLane> {
        let separate_key = self.uses_live_media_keyspace(pinned_addr, is_media_only);
        let lane_session = Arc::new(MediaLaneSession::new(
            dc_id,
            pinned_addr,
            separate_key,
            &self.session,
        ));
        let mut params = ConnectionParams {
            device_model: self.config.device_model.clone(),
            system_version: self.config.system_version.clone(),
            app_version: self.config.app_version.clone(),
            system_lang_code: self.config.lang_code.clone(),
            lang_code: self.config.lang_code.clone(),
            use_ipv6: self.config.use_ipv6,
            transport: Box::new(|| Box::new(transport::Full::new())),
            ..ConnectionParams::default()
        };
        params.proxy_url = self.proxy_url.read().await.clone();
        params.retry_policy = match self.config.auto_sleep_threshold {
            Some(threshold) => Box::new(AutoSleep {
                tries: NonZeroU32::new(3).unwrap_or(NonZeroU32::MIN),
                threshold,
                io_errors_as_flood_of: Some(Duration::from_secs(1)),
            }),
            None => Box::new(NoRetries),
        };

        let pool = SenderPool::with_configuration(lane_session, self.config.api_id, params);
        let handle = pool.handle.thin.clone();
        let mut updates = pool.updates;
        let runner_task = tokio::spawn(pool.runner.run());
        // Media lanes never process updates; drain cleanly so channel never backpressures.
        let updates_task = tokio::spawn(async move { while updates.recv().await.is_some() {} });

        let session_id_tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        Arc::new(MediaLane {
            lane_index,
            is_media_only,
            session_id_tag,
            handle,
            in_flight: Arc::new(AtomicUsize::new(0)),
            runner_task,
            updates_task,
        })
    }

    /// Ensures foreign DC authorization (`exportAuthorization` -> `importAuthorization`)
    /// is serialized per `dc_id` without blocking other DCs.
    async fn ensure_dc_authorized(
        &self,
        dc_id: i32,
        first_lane: &MediaLane,
    ) -> Result<(), ProtocolError> {
        let home_dc = self.session.home_dc_id();
        if dc_id == home_dc {
            return Ok(());
        }
        if self.auth_exported.read().await.contains(&dc_id) {
            return Ok(());
        }

        let lock = self.dc_auth_lock(dc_id).await;
        let _guard = lock.lock().await;
        if self.auth_exported.read().await.contains(&dc_id) {
            return Ok(());
        }

        let main_handle = self.main_handle.read().await.clone();
        let tl::enums::auth::ExportedAuthorization::Authorization(exported) =
            invoke_dc_with_timeout(
                &main_handle,
                home_dc,
                &tl::functions::auth::ExportAuthorization { dc_id },
                self.config.reconnect_timeout,
            )
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))?;

        let _auth: tl::enums::auth::Authorization = invoke_dc_with_timeout(
            &first_lane.handle,
            dc_id,
            &tl::functions::auth::ImportAuthorization {
                id: exported.id,
                bytes: exported.bytes,
            },
            self.config.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, dc_id))?;

        self.auth_exported.write().await.insert(dc_id);
        Ok(())
    }

    pub(crate) async fn acquire_lane(
        &self,
        dc_id: i32,
        _purpose: MediaLanePurpose,
    ) -> Result<(Arc<MediaLane>, LaneLease), ProtocolError> {
        let max_lanes = self.config.max_lanes_per_dc.max(1);
        let (mut pinned_addr, mut is_media_only) = self.resolve_lane_addr(dc_id).await?;

        // Pre-authenticate target DC using explicit test RSA key if configured and no auth_key exists yet.
        if self.config.test_dc_key.is_some() && self.session.auth_key(dc_id).is_none() {
            let lock = self.dc_auth_lock(dc_id).await;
            let _guard = lock.lock().await;
            let proxy_url = self.proxy_url.read().await.clone();
            let preauth_addr = self
                .session
                .dc_endpoint_table()
                .primary_addr(dc_id, self.config.use_ipv6)
                .or(Some(pinned_addr));
            ensure_dc_auth_key(
                &self.session,
                dc_id,
                preauth_addr,
                proxy_url.as_deref(),
                self.config.test_dc_key.as_ref(),
                self.config.use_ipv6,
                self.config.reconnect_timeout,
            )
            .await?;
        }

        // Live foreign `media_only` DC bootstrap: generate dedicated `PQInnerDataDc(dc = -dc_id)`
        // auth_key + import authorization, falling back cleanly to primary DC lanes if `media_only`
        // handshake or `SenderPool` init is rejected.
        if self.uses_live_media_keyspace(pinned_addr, is_media_only)
            && !self.media_auth_exported.read().await.contains(&dc_id)
        {
            let lock = self.dc_auth_lock(dc_id).await;
            let _auth_guard = lock.lock().await;
            if self.media_only_disabled.read().await.contains(&dc_id) {
                (pinned_addr, is_media_only) = self.resolve_lane_addr(dc_id).await?;
            } else if !self.media_auth_exported.read().await.contains(&dc_id) {
                let proxy_url = self.proxy_url.read().await.clone();
                let probe_timeout = Some(
                    self.config
                        .reconnect_timeout
                        .filter(|d| !d.is_zero())
                        .map_or(Duration::from_secs(10), |d| d.min(Duration::from_secs(10))),
                );

                let dh_res: Result<(), ProtocolError> = async {
                    if self.session.media_only_auth_key(dc_id).is_none() {
                        let key = generate_media_only_auth_key(
                            pinned_addr,
                            proxy_url.as_deref(),
                            dc_id,
                            probe_timeout,
                        )
                        .await?;
                        self.session.set_media_only_auth_key(dc_id, key);
                    }
                    Ok(())
                }
                .await;

                let media_setup_res: Result<(), ProtocolError> = match dh_res {
                    Err(e) => Err(e),
                    Ok(()) => {
                        let home_dc = self.session.home_dc_id();
                        let main_handle = self.main_handle.read().await.clone();
                        let tl::enums::auth::ExportedAuthorization::Authorization(exported) =
                            invoke_dc_with_timeout(
                                &main_handle,
                                home_dc,
                                &tl::functions::auth::ExportAuthorization { dc_id },
                                self.config.reconnect_timeout,
                            )
                            .await
                            .map_err(|e| tag_flood_dc(e, home_dc))?;

                        async {
                            let first_lane = {
                                let mut map = self.lanes.write().await;
                                let vec = map.entry(dc_id).or_default();
                                if vec.is_empty() {
                                    let lane = self.spawn_lane(dc_id, 0, pinned_addr, true).await;
                                    vec.push(Arc::clone(&lane));
                                    lane
                                } else {
                                    Arc::clone(&vec[0])
                                }
                            };
                            let _auth: tl::enums::auth::Authorization = invoke_dc_with_timeout(
                                &first_lane.handle,
                                dc_id,
                                &tl::functions::auth::ImportAuthorization {
                                    id: exported.id,
                                    bytes: exported.bytes,
                                },
                                probe_timeout,
                            )
                            .await
                            .map_err(|e| tag_flood_dc(e, dc_id))?;
                            Ok(())
                        }
                        .await
                    }
                };

                match media_setup_res {
                    Ok(()) => {
                        self.media_auth_exported.write().await.insert(dc_id);
                    }
                    Err(err) => {
                        tracing::debug!(
                            dc_id,
                            %pinned_addr,
                            error = %err,
                            "live media_only DC setup failed; falling back to primary DC lanes"
                        );
                        if let Some(vec) = self.lanes.write().await.remove(&dc_id) {
                            for lane in vec {
                                lane.handle.quit();
                            }
                        }
                        self.media_only_disabled.write().await.insert(dc_id);
                        (pinned_addr, is_media_only) = self.resolve_lane_addr(dc_id).await?;
                    }
                }
            }
        }

        // Ensure first lane + foreign DC auth if needed (serialized per-DC).
        let need_auth = !self.uses_live_media_keyspace(pinned_addr, is_media_only)
            && dc_id != self.session.home_dc_id()
            && !self.auth_exported.read().await.contains(&dc_id);

        if need_auth {
            let lock = self.dc_auth_lock(dc_id).await;
            let _auth_guard = lock.lock().await;
            let first_lane = {
                let mut map = self.lanes.write().await;
                let vec = map.entry(dc_id).or_default();
                if vec.is_empty() {
                    let lane = self.spawn_lane(dc_id, 0, pinned_addr, is_media_only).await;
                    vec.push(Arc::clone(&lane));
                    lane
                } else {
                    Arc::clone(&vec[0])
                }
            };
            if !self.auth_exported.read().await.contains(&dc_id) {
                let home_dc = self.session.home_dc_id();
                let main_handle = self.main_handle.read().await.clone();
                let tl::enums::auth::ExportedAuthorization::Authorization(exported) =
                    invoke_dc_with_timeout(
                        &main_handle,
                        home_dc,
                        &tl::functions::auth::ExportAuthorization { dc_id },
                        self.config.reconnect_timeout,
                    )
                    .await
                    .map_err(|e| tag_flood_dc(e, home_dc))?;

                let _auth: tl::enums::auth::Authorization = invoke_dc_with_timeout(
                    &first_lane.handle,
                    dc_id,
                    &tl::functions::auth::ImportAuthorization {
                        id: exported.id,
                        bytes: exported.bytes,
                    },
                    self.config.reconnect_timeout,
                )
                .await
                .map_err(|e| tag_flood_dc(e, dc_id))?;

                self.auth_exported.write().await.insert(dc_id);
            }
        }

        let chosen = {
            let mut map = self.lanes.write().await;
            let vec = map.entry(dc_id).or_default();

            let idle_or_min = vec
                .iter()
                .min_by_key(|l| l.in_flight.load(Ordering::Acquire))
                .cloned();

            let should_expand = match &idle_or_min {
                None => true,
                Some(best) => best.in_flight.load(Ordering::Acquire) > 0 && vec.len() < max_lanes,
            };

            if should_expand {
                let idx = vec.len();
                let lane = self
                    .spawn_lane(dc_id, idx, pinned_addr, is_media_only)
                    .await;
                vec.push(Arc::clone(&lane));
                lane
            } else if let Some(lane) = idle_or_min {
                lane
            } else {
                let lane = self.spawn_lane(dc_id, 0, pinned_addr, is_media_only).await;
                vec.push(Arc::clone(&lane));
                lane
            }
        };

        // Ensure auth if home_dc was not skipped above.
        if !self.uses_live_media_keyspace(pinned_addr, is_media_only)
            && dc_id != self.session.home_dc_id()
            && !self.auth_exported.read().await.contains(&dc_id)
        {
            self.ensure_dc_authorized(dc_id, &chosen).await?;
        }

        chosen.in_flight.fetch_add(1, Ordering::AcqRel);
        let lease = LaneLease {
            dc_id,
            lane_index: chosen.lane_index,
            is_media_only: chosen.is_media_only,
            session_id_tag: chosen.session_id_tag,
            in_flight: Arc::clone(&chosen.in_flight),
        };
        Ok((chosen, lease))
    }

    pub(crate) async fn invoke_on_lease<R: tl::RemoteCall>(
        &self,
        lease: &LaneLease,
        request: &R,
    ) -> Result<R::Return, ProtocolError> {
        let lane = {
            let guard = self.lanes.read().await;
            guard
                .get(&lease.dc_id)
                .and_then(|v| v.get(lease.lane_index))
                .cloned()
        }
        .ok_or_else(|| {
            ProtocolError::TransientDisconnect(format!(
                "media lane {}:{} no longer active",
                lease.dc_id, lease.lane_index
            ))
        })?;

        let res = invoke_dc_with_timeout(
            &lane.handle,
            lease.dc_id,
            request,
            self.config.reconnect_timeout,
        )
        .await;
        if matches!(res, Err(ProtocolError::TransientDisconnect(_))) {
            let _ = lane.handle.disconnect_from_dc(lease.dc_id);
        }
        res
    }

    pub(crate) async fn metrics(&self) -> MediaPoolMetrics {
        let guard = self.lanes.read().await;
        let mut total_lanes = 0usize;
        let mut total_in_flight = 0usize;
        let mut lanes_per_dc = HashMap::new();
        let mut media_only_dcs = Vec::new();
        for (&dc_id, vec) in guard.iter() {
            total_lanes += vec.len();
            lanes_per_dc.insert(dc_id, vec.len());
            if vec.iter().any(|l| l.is_media_only) {
                media_only_dcs.push(dc_id);
            }
            for lane in vec {
                total_in_flight += lane.in_flight.load(Ordering::Acquire);
            }
        }
        MediaPoolMetrics {
            total_lanes,
            total_in_flight,
            lanes_per_dc,
            media_only_dcs,
        }
    }

    pub(crate) async fn shutdown(&self) {
        let mut guard = self.lanes.write().await;
        for (_, vec) in guard.drain() {
            for lane in vec {
                lane.handle.quit();
            }
        }
    }
}
