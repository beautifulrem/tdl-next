use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use grammers_mtsender::SenderPoolHandle;
use grammers_tl_types as tl;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::cdn::{RsaPublicKeyEntry, ensure_dc_auth_key, generate_media_only_auth_key};
use crate::dc_locks::DcLocks;
use crate::error::{ProtocolError, is_transport_404};
use crate::grammers_backend::connection::{MainHandle, spawn_sender_pool};
use crate::grammers_backend::{
    BackendConfig, ImportAuthOutcome, export_authorization_rpc, import_authorization_on_sender,
    invoke_dc_with_timeout, invoke_sender_raw_with_timeout, tag_flood_dc,
};
use crate::session::{MediaLaneSession, TdlSession};
use crate::timeout::capped;
use crate::types::{ExportedAuth, LaneLease, MediaPoolMetrics};

const MAX_EPOCH_RETRIES: usize = 8;

enum MediaImportStep {
    DhFailed(ProtocolError),
    Imported {
        outcome: ImportAuthOutcome,
        key_before: Option<Box<Zeroizing<[u8; 256]>>>,
        lane: Arc<MediaLane>,
    },
}

/// The [`BackendConfig`] settings the per-DC media lane pool reads, plus the parsed test
/// DC key.
pub(crate) struct MediaLaneConfig {
    backend: BackendConfig,
    test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
}

impl MediaLaneConfig {
    pub(crate) fn new(config: &BackendConfig, test_dc_key: Option<Arc<RsaPublicKeyEntry>>) -> Self {
        Self {
            backend: config.clone(),
            test_dc_key,
        }
    }
}

struct MediaLane {
    lane_index: usize,
    pinned_addr: SocketAddr,
    is_media_only: bool,
    session_id_tag: u64,
    handle: SenderPoolHandle,
    in_flight: Arc<AtomicUsize>,
    runner_task: JoinHandle<()>,
}

impl MediaLane {
    fn matches_endpoint(&self, pinned_addr: SocketAddr, is_media_only: bool) -> bool {
        self.is_media_only == is_media_only && self.pinned_addr == pinned_addr
    }

    fn abort(&self) {
        self.handle.quit();
        self.runner_task.abort();
    }
}

impl Drop for MediaLane {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Manages N isolated `SenderPool` media lanes per DC (`media_only` preferred),
/// each with its own TCP socket and independent `session_id` sharing the DC `auth_key`.
pub(crate) struct MediaLanePool {
    config: MediaLaneConfig,
    session: Arc<TdlSession>,
    main: MainHandle,
    proxy_url: RwLock<Option<Zeroizing<String>>>,
    lanes: RwLock<HashMap<i32, Vec<Arc<MediaLane>>>>,
    /// Dedicated primary-keyspace lanes for foreign-DC CDN master/fallback RPCs,
    /// isolating foreign connects/timeouts from `main` (`home_dc`).
    primary_lanes: RwLock<HashMap<i32, Arc<MediaLane>>>,
    /// Serializes per-DC auth key setup and cross-DC authorization export/import.
    auth_locks: DcLocks,
    auth_exported: RwLock<HashSet<i32>>,
    media_auth_exported: RwLock<HashSet<i32>>,
    media_only_disabled: RwLock<HashSet<i32>>,
    proxy_epoch: AtomicU64,
    auth_epoch: AtomicU64,
    shut_down: AtomicBool,
    next_tag: AtomicU64,
}

impl MediaLanePool {
    pub(crate) fn new(
        config: MediaLaneConfig,
        session: Arc<TdlSession>,
        main: MainHandle,
        proxy_url: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            config,
            session,
            main,
            proxy_url: RwLock::new(proxy_url),
            lanes: RwLock::new(HashMap::new()),
            primary_lanes: RwLock::new(HashMap::new()),
            auth_locks: DcLocks::new(),
            auth_exported: RwLock::new(HashSet::new()),
            media_auth_exported: RwLock::new(HashSet::new()),
            media_only_disabled: RwLock::new(HashSet::new()),
            proxy_epoch: AtomicU64::new(0),
            auth_epoch: AtomicU64::new(0),
            shut_down: AtomicBool::new(false),
            next_tag: AtomicU64::new(1),
        }
    }

    fn ensure_open(&self) -> Result<(), ProtocolError> {
        if self.shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::TransientDisconnect(
                "backend shut down".to_string(),
            ));
        }
        Ok(())
    }

    async fn drain_lanes(&self) {
        let mut guard = self.lanes.write().await;
        for (_, vec) in guard.drain() {
            for lane in vec {
                lane.abort();
            }
        }
        drop(guard);
        let mut primary = self.primary_lanes.write().await;
        for (_, lane) in primary.drain() {
            lane.abort();
        }
    }

    async fn evict_lane(&self, dc_id: i32, lane: &Arc<MediaLane>) {
        let mut guard = self.lanes.write().await;
        if let Some(vec) = guard.get_mut(&dc_id) {
            vec.retain(|existing| !Arc::ptr_eq(existing, lane));
            if vec.is_empty() {
                guard.remove(&dc_id);
            }
        }
        drop(guard);
        lane.abort();
    }

    async fn evict_primary_lane(&self, dc_id: i32, lane: &Arc<MediaLane>) {
        let mut guard = self.primary_lanes.write().await;
        if guard
            .get(&dc_id)
            .is_some_and(|existing| Arc::ptr_eq(existing, lane))
        {
            guard.remove(&dc_id);
        }
        drop(guard);
        lane.abort();
    }

    async fn primary_lane(
        &self,
        dc_id: i32,
        primary_addr: SocketAddr,
        expected_epochs: Option<(u64, u64)>,
    ) -> Result<Option<Arc<MediaLane>>, ProtocolError> {
        self.ensure_open()?;
        let epochs_match = || {
            expected_epochs.is_none_or(|(proxy_ep, auth_ep)| {
                self.proxy_epoch.load(Ordering::Acquire) == proxy_ep
                    && self.auth_epoch.load(Ordering::Acquire) == auth_ep
            })
        };
        {
            let guard = self.primary_lanes.read().await;
            if !epochs_match() {
                return Ok(None);
            }
            if let Some(existing) = guard.get(&dc_id).cloned()
                && existing.matches_endpoint(primary_addr, false)
            {
                return Ok(Some(existing));
            }
        }
        let mut guard = self.primary_lanes.write().await;
        self.ensure_open()?;
        if !epochs_match() {
            return Ok(None);
        }
        if let Some(existing) = guard.get(&dc_id).cloned()
            && existing.matches_endpoint(primary_addr, false)
        {
            return Ok(Some(existing));
        }
        let lane = self.spawn_lane(dc_id, 0, primary_addr, false).await;
        // Replaced lane aborts via `MediaLane::drop` once all in-flight `Arc` clones drop.
        let replaced = guard.insert(dc_id, Arc::clone(&lane));
        drop(guard);
        drop(replaced);
        Ok(Some(lane))
    }

    pub(crate) async fn ensure_test_dc_auth_key(&self, dc_id: i32) -> Result<(), ProtocolError> {
        self.ensure_open()?;
        if self.config.test_dc_key.is_none() || self.session.has_auth_key(dc_id) {
            return Ok(());
        }
        let _guard = self.auth_locks.lock(dc_id).await;
        self.ensure_test_dc_auth_key_locked(dc_id, None).await
    }

    async fn ensure_test_dc_auth_key_locked(
        &self,
        dc_id: i32,
        fallback_addr: Option<SocketAddr>,
    ) -> Result<(), ProtocolError> {
        self.ensure_open()?;
        if self.config.test_dc_key.is_none() || self.session.has_auth_key(dc_id) {
            return Ok(());
        }
        let proxy_url = self.proxy_url.read().await.clone();
        let preauth_addr = self
            .session
            .dc_endpoint_table()
            .primary_addr(dc_id, self.config.backend.use_ipv6)
            .or(fallback_addr);
        ensure_dc_auth_key(
            &self.session,
            dc_id,
            preauth_addr,
            proxy_url.as_deref().map(String::as_str),
            self.config.test_dc_key.as_ref(),
            self.config.backend.use_ipv6,
            self.config.backend.reconnect_timeout,
        )
        .await
    }

    pub(crate) async fn set_proxy_url(&self, proxy_url: Option<Zeroizing<String>>) {
        {
            let mut guard = self.proxy_url.write().await;
            *guard = proxy_url;
            self.proxy_epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.media_only_disabled.write().await.clear();
        // Drop existing lanes so subsequent leases dial through the updated proxy.
        self.drain_lanes().await;
    }

    async fn resolve_lane_addr(&self, dc_id: i32) -> Result<(SocketAddr, bool), ProtocolError> {
        let table = self.session.dc_endpoint_table();
        let disabled = self.media_only_disabled.read().await.contains(&dc_id);
        if self.config.backend.prefer_media_only
            && !disabled
            && let Some((addr, is_media)) =
                table.preferred_media_addr(dc_id, self.config.backend.use_ipv6)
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
            .primary_addr(dc_id, self.config.backend.use_ipv6)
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
        let proxy_url = self.proxy_url.read().await.clone();
        let (handle, runner_task) = spawn_sender_pool(
            lane_session,
            &self.config.backend,
            pinned_addr.is_ipv6(),
            proxy_url.as_deref().map(String::as_str),
        );

        let session_id_tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        Arc::new(MediaLane {
            lane_index,
            pinned_addr,
            is_media_only,
            session_id_tag,
            handle,
            in_flight: Arc::new(AtomicUsize::new(0)),
            runner_task,
        })
    }

    /// Returns the first lane matching `(pinned_addr, is_media_only)` for `dc_id` together
    /// with a `LaneLease` pinning `in_flight` so concurrent `select_or_spawn_lane` calls on
    /// another endpoint/mode cannot prune the lane while authorization import is in flight.
    async fn first_lane(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        is_media_only: bool,
    ) -> Result<(Arc<MediaLane>, LaneLease), ProtocolError> {
        let mut map = self.lanes.write().await;
        self.ensure_open()?;
        let vec = map.entry(dc_id).or_default();
        let lane = if let Some(existing) = vec
            .iter()
            .find(|l| l.matches_endpoint(pinned_addr, is_media_only))
        {
            Arc::clone(existing)
        } else {
            let lane_index = (0..)
                .find(|idx| vec.iter().all(|l| l.lane_index != *idx))
                .unwrap_or(vec.len());
            let lane = self
                .spawn_lane(dc_id, lane_index, pinned_addr, is_media_only)
                .await;
            vec.push(Arc::clone(&lane));
            lane
        };
        let lease = LaneLease::new(
            dc_id,
            lane.lane_index,
            lane.is_media_only,
            lane.session_id_tag,
            Arc::clone(&lane.in_flight),
        );
        Ok((lane, lease))
    }

    /// `auth.exportAuthorization` for `dc_id`, sent on the home DC connection.
    async fn export_authorization(&self, dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        export_authorization_rpc(
            &self.main,
            home_dc,
            dc_id,
            self.config.backend.reconnect_timeout,
        )
        .await
    }

    fn lane_key_snapshot(
        &self,
        dc_id: i32,
        separate_media_key: bool,
    ) -> Option<Box<Zeroizing<[u8; 256]>>> {
        if separate_media_key {
            self.session.media_only_auth_key_snapshot(dc_id)
        } else {
            self.session.auth_key_snapshot(dc_id)
        }
    }

    /// Invalidates a `-404`-rejected foreign primary or `media_only` auth key (never `home_dc`'s
    /// primary login key) and evicts the affected lanes so the next retry cleanly re-keys.
    /// Caller must hold `auth_locks.lock(dc_id)`.
    async fn invalidate_rejected_key_locked(
        &self,
        dc_id: i32,
        separate_media_key: bool,
        rejected_key: Option<&[u8; 256]>,
        failing_lane: &Arc<MediaLane>,
    ) {
        if !separate_media_key && dc_id == self.session.home_dc_id() {
            self.evict_lane(dc_id, failing_lane).await;
            return;
        }
        let mut aborted = Vec::new();
        {
            // Lock order: `auth_locks` -> `lanes` -> `primary_lanes` -> `*_auth_exported` -> `session.inner`.
            // Hold lane maps across key clearing and epoch bumping so concurrent acquisitions
            // cannot observe a cleared key alongside a pre-invalidation `auth_epoch`.
            let mut lanes_guard = self.lanes.write().await;
            let primary_guard = if separate_media_key {
                None
            } else {
                Some(self.primary_lanes.write().await)
            };
            let cleared = rejected_key.is_some_and(|key| {
                if separate_media_key {
                    self.session
                        .clear_media_only_auth_key_if_matches(dc_id, key)
                } else {
                    self.session.clear_auth_key_if_matches(dc_id, key)
                }
            });
            if cleared {
                if separate_media_key {
                    self.media_auth_exported.write().await.remove(&dc_id);
                } else {
                    self.auth_exported.write().await.remove(&dc_id);
                }
                self.auth_epoch.fetch_add(1, Ordering::AcqRel);
                if let Some(vec) = lanes_guard.get_mut(&dc_id) {
                    vec.retain(|lane| {
                        let same_keyspace = self
                            .uses_live_media_keyspace(lane.pinned_addr, lane.is_media_only)
                            == separate_media_key;
                        if same_keyspace {
                            aborted.push(Arc::clone(lane));
                            false
                        } else {
                            true
                        }
                    });
                    if vec.is_empty() {
                        lanes_guard.remove(&dc_id);
                    }
                }
                if let Some(mut primary) = primary_guard
                    && let Some(lane) = primary.remove(&dc_id)
                {
                    aborted.push(lane);
                }
            } else {
                if let Some(vec) = lanes_guard.get_mut(&dc_id) {
                    vec.retain(|existing| !Arc::ptr_eq(existing, failing_lane));
                    if vec.is_empty() {
                        lanes_guard.remove(&dc_id);
                    }
                }
                if let Some(mut primary) = primary_guard
                    && primary
                        .get(&dc_id)
                        .is_some_and(|existing| Arc::ptr_eq(existing, failing_lane))
                {
                    primary.remove(&dc_id);
                }
                aborted.push(Arc::clone(failing_lane));
            }
        }
        for lane in aborted {
            lane.abort();
        }
    }

    async fn invalidate_rejected_key(
        &self,
        dc_id: i32,
        separate_media_key: bool,
        rejected_key: Option<&[u8; 256]>,
        failing_lane: &Arc<MediaLane>,
    ) {
        let _auth_guard = self.auth_locks.lock(dc_id).await;
        self.invalidate_rejected_key_locked(dc_id, separate_media_key, rejected_key, failing_lane)
            .await;
    }

    /// Exports authorization from home DC and imports it onto `lane` for `dc_id`.
    /// Caller must hold `auth_locks.lock(dc_id)`. Returns `(result, import_timed_out)`.
    async fn export_and_import_auth(
        &self,
        dc_id: i32,
        lane: &Arc<MediaLane>,
    ) -> (Result<(), ProtocolError>, bool) {
        let exported = match self.export_authorization(dc_id).await {
            Ok(exp) => exp,
            Err(err) => return (Err(err), false),
        };
        let key_before = self.session.auth_key_snapshot(dc_id);
        let outcome = import_authorization_on_sender(
            &lane.handle,
            dc_id,
            exported,
            self.config.backend.reconnect_timeout,
        )
        .await;
        if outcome.result.is_ok() {
            self.auth_exported.write().await.insert(dc_id);
        } else if outcome.is_404 {
            // On live DCs without a pre-existing key, `grammers` performs DH lazily during import;
            // re-read under `auth_locks` so a freshly generated `-404`-rejected key is also cleared.
            let rejected_key = key_before.or_else(|| self.session.auth_key_snapshot(dc_id));
            self.invalidate_rejected_key_locked(
                dc_id,
                false,
                rejected_key.as_deref().map(|k| &**k),
                lane,
            )
            .await;
        }
        (outcome.result, outcome.timed_out)
    }

    async fn try_import_live_media_auth(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        proxy_url: Option<&str>,
        probe_timeout: Option<Duration>,
    ) -> Result<MediaImportStep, ProtocolError> {
        if !self.session.has_media_only_auth_key(dc_id) {
            match generate_media_only_auth_key(pinned_addr, proxy_url, dc_id, probe_timeout).await {
                Ok(key) => self.session.set_media_only_auth_key(dc_id, *key),
                Err(err) => return Ok(MediaImportStep::DhFailed(err)),
            }
        }
        let key_before = self.session.media_only_auth_key_snapshot(dc_id);
        // A failed export on the home DC is returned directly, not a reason to fall back.
        let exported = self.export_authorization(dc_id).await?;
        let (first_lane, _bootstrap_lease) = self.first_lane(dc_id, pinned_addr, true).await?;
        let outcome =
            import_authorization_on_sender(&first_lane.handle, dc_id, exported, probe_timeout)
                .await;
        Ok(MediaImportStep::Imported {
            outcome,
            key_before,
            lane: first_lane,
        })
    }

    /// Bootstraps a live foreign `media_only` DC (`PQInnerDataDc(dc = -dc_id)` + auth import),
    /// returning the updated `(pinned_addr, is_media_only)` if it falls back to primary DC lanes.
    async fn bootstrap_live_media_only(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
    ) -> Result<(SocketAddr, bool), ProtocolError> {
        let _auth_guard = self.auth_locks.lock(dc_id).await;
        self.ensure_open()?;
        if self.media_only_disabled.read().await.contains(&dc_id) {
            return self.resolve_lane_addr(dc_id).await;
        }
        if self.media_auth_exported.read().await.contains(&dc_id) {
            return Ok((pinned_addr, true));
        }

        let (start_epoch, proxy_url) = {
            let guard = self.proxy_url.read().await;
            (self.proxy_epoch.load(Ordering::Acquire), guard.clone())
        };
        let proxy_str = proxy_url.as_deref().map(String::as_str);
        let probe_timeout = Some(capped(
            self.config.backend.reconnect_timeout,
            Duration::from_secs(10),
        ));
        let reused_cached_key = self.session.has_media_only_auth_key(dc_id);

        let mut spawned_media_lane: Option<Arc<MediaLane>> = None;
        let media_setup_res = match self
            .try_import_live_media_auth(dc_id, pinned_addr, proxy_str, probe_timeout)
            .await?
        {
            MediaImportStep::DhFailed(err) => Err(err),
            MediaImportStep::Imported {
                outcome,
                key_before,
                lane,
            } if outcome.is_404 => {
                self.invalidate_rejected_key_locked(
                    dc_id,
                    true,
                    key_before.as_deref().map(|k| &**k),
                    &lane,
                )
                .await;
                if reused_cached_key {
                    // Cached media_only key was evicted by Telegram: re-key once and retry import.
                    match self
                        .try_import_live_media_auth(dc_id, pinned_addr, proxy_str, probe_timeout)
                        .await?
                    {
                        MediaImportStep::DhFailed(err) => Err(err),
                        MediaImportStep::Imported {
                            outcome: retry_out,
                            key_before: retry_key,
                            lane: retry_lane,
                        } => {
                            if retry_out.is_404 {
                                self.invalidate_rejected_key_locked(
                                    dc_id,
                                    true,
                                    retry_key.as_deref().map(|k| &**k),
                                    &retry_lane,
                                )
                                .await;
                            }
                            spawned_media_lane = Some(retry_lane);
                            retry_out.result
                        }
                    }
                } else {
                    spawned_media_lane = Some(lane);
                    outcome.result
                }
            }
            MediaImportStep::Imported { outcome, lane, .. } => {
                spawned_media_lane = Some(lane);
                outcome.result
            }
        };

        match media_setup_res {
            Ok(()) => {
                self.media_auth_exported.write().await.insert(dc_id);
                Ok((pinned_addr, true))
            }
            Err(
                err @ (ProtocolError::DcFloodWait { .. }
                | ProtocolError::FloodWait { .. }
                | ProtocolError::AuthKeyDuplicated),
            ) => {
                if let Some(lane) = spawned_media_lane {
                    self.evict_lane(dc_id, &lane).await;
                }
                Err(err)
            }
            Err(err) => {
                tracing::debug!(
                    dc_id,
                    %pinned_addr,
                    error = %err,
                    "live media_only DC setup failed; falling back to primary DC lanes"
                );
                let mut aborted = Vec::new();
                {
                    let mut guard = self.lanes.write().await;
                    if let Some(vec) = guard.get_mut(&dc_id) {
                        vec.retain(|lane| {
                            if lane.is_media_only {
                                aborted.push(Arc::clone(lane));
                                false
                            } else {
                                true
                            }
                        });
                        if vec.is_empty() {
                            guard.remove(&dc_id);
                        }
                    }
                }
                for lane in aborted {
                    lane.abort();
                }
                let mut disabled = self.media_only_disabled.write().await;
                if self.proxy_epoch.load(Ordering::Acquire) == start_epoch {
                    disabled.insert(dc_id);
                }
                drop(disabled);
                self.resolve_lane_addr(dc_id).await
            }
        }
    }

    async fn select_or_spawn_lane(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        is_media_only: bool,
        max_lanes: usize,
        expected_proxy_epoch: u64,
        expected_auth_epoch: u64,
    ) -> Result<Option<LaneLease>, ProtocolError> {
        let mut map = self.lanes.write().await;
        self.ensure_open()?;
        if self.proxy_epoch.load(Ordering::Acquire) != expected_proxy_epoch
            || self.auth_epoch.load(Ordering::Acquire) != expected_auth_epoch
        {
            return Ok(None);
        }
        let vec = map.entry(dc_id).or_default();

        // Prune idle lanes belonging to a superseded endpoint/mode while preserving active leases.
        let mut stale = Vec::new();
        vec.retain(|lane| {
            if !lane.matches_endpoint(pinned_addr, is_media_only)
                && lane.in_flight.load(Ordering::Acquire) == 0
            {
                stale.push(Arc::clone(lane));
                false
            } else {
                true
            }
        });
        for lane in stale {
            lane.abort();
        }

        // Reuse the least-loaded matching lane when it is idle or the DC is at its lane cap;
        // otherwise open the next lane.
        let matching_count = vec
            .iter()
            .filter(|l| l.matches_endpoint(pinned_addr, is_media_only))
            .count();
        let least_loaded = vec
            .iter()
            .filter(|l| l.matches_endpoint(pinned_addr, is_media_only))
            .min_by_key(|l| l.in_flight.load(Ordering::Acquire))
            .cloned();
        let chosen = match least_loaded {
            Some(best)
                if best.in_flight.load(Ordering::Acquire) == 0 || matching_count >= max_lanes =>
            {
                best
            }
            _ => {
                let lane_index = (0..)
                    .find(|idx| vec.iter().all(|l| l.lane_index != *idx))
                    .unwrap_or(vec.len());
                let lane = self
                    .spawn_lane(dc_id, lane_index, pinned_addr, is_media_only)
                    .await;
                vec.push(Arc::clone(&lane));
                lane
            }
        };

        // Reserve `in_flight` atomically before releasing `self.lanes.write()` so
        // concurrent callers do not select the same idle lane (TOCTOU race).
        Ok(Some(LaneLease::new(
            dc_id,
            chosen.lane_index,
            chosen.is_media_only,
            chosen.session_id_tag,
            Arc::clone(&chosen.in_flight),
        )))
    }

    pub(crate) async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        let max_lanes = self.config.backend.max_lanes_per_dc.max(1);
        for _ in 0..MAX_EPOCH_RETRIES {
            self.ensure_open()?;
            let proxy_epoch = self.proxy_epoch.load(Ordering::Acquire);
            let auth_epoch = self.auth_epoch.load(Ordering::Acquire);
            let (mut pinned_addr, mut is_media_only) = self.resolve_lane_addr(dc_id).await?;

            // Pre-authenticate target DC using explicit test RSA key if configured and no auth_key exists yet.
            if self.config.test_dc_key.is_some() && !self.session.has_auth_key(dc_id) {
                let _guard = self.auth_locks.lock(dc_id).await;
                self.ensure_test_dc_auth_key_locked(dc_id, Some(pinned_addr))
                    .await?;
            }

            if self.uses_live_media_keyspace(pinned_addr, is_media_only)
                && !self.media_auth_exported.read().await.contains(&dc_id)
            {
                (pinned_addr, is_media_only) =
                    self.bootstrap_live_media_only(dc_id, pinned_addr).await?;
            }

            // Primary-keyspace lanes on a foreign DC need the home authorization imported once:
            // open the first lane and import onto it (serialized per-DC).
            let foreign_auth = !self.uses_live_media_keyspace(pinned_addr, is_media_only)
                && dc_id != self.session.home_dc_id();
            if foreign_auth && !self.auth_exported.read().await.contains(&dc_id) {
                let _auth_guard = self.auth_locks.lock(dc_id).await;
                if !self.auth_exported.read().await.contains(&dc_id) {
                    self.ensure_test_dc_auth_key_locked(dc_id, Some(pinned_addr))
                        .await?;
                    let (first_lane, bootstrap_lease) =
                        self.first_lane(dc_id, pinned_addr, is_media_only).await?;
                    let (res, timed_out) = self.export_and_import_auth(dc_id, &first_lane).await;
                    drop(bootstrap_lease);
                    if timed_out {
                        self.evict_lane(dc_id, &first_lane).await;
                    }
                    res?;
                }
            }

            if let Some(lease) = self
                .select_or_spawn_lane(
                    dc_id,
                    pinned_addr,
                    is_media_only,
                    max_lanes,
                    proxy_epoch,
                    auth_epoch,
                )
                .await?
            {
                return Ok(lease);
            }
        }
        Err(ProtocolError::TransientDisconnect(
            "lane configuration or auth state changed repeatedly during acquisition".to_string(),
        ))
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
                .and_then(|v| {
                    v.iter()
                        .find(|lane| Arc::ptr_eq(&lane.in_flight, &lease.in_flight))
                })
                .cloned()
        }
        .ok_or_else(|| {
            ProtocolError::TransientDisconnect(format!(
                "media lane {}:{} no longer active",
                lease.dc_id, lease.lane_index
            ))
        })?;

        let separate_key = self.uses_live_media_keyspace(lane.pinned_addr, lane.is_media_only);
        let key_before = self.lane_key_snapshot(lease.dc_id, separate_key);
        let (res, timed_out) = invoke_sender_raw_with_timeout(
            &lane.handle,
            lease.dc_id,
            request,
            self.config.backend.reconnect_timeout,
        )
        .await;
        if let Err(ref err) = res
            && is_transport_404(err)
        {
            self.invalidate_rejected_key(
                lease.dc_id,
                separate_key,
                key_before.as_deref().map(|k| &**k),
                &lane,
            )
            .await;
        } else if timed_out {
            self.evict_lane(lease.dc_id, &lane).await;
        }
        res.map_err(ProtocolError::from_invocation_error)
    }

    /// Invokes a CDN master-DC control/fallback RPC on the primary `dc_id` connection,
    /// ensuring foreign primary DC `auth_key` + `export/importAuthorization` first even
    /// when download lanes used `media_only` endpoints (`media_auth_exported`).
    pub(crate) async fn invoke_primary_dc<R: tl::RemoteCall>(
        &self,
        dc_id: i32,
        request: &R,
    ) -> Result<R::Return, ProtocolError> {
        self.ensure_open()?;
        let home_dc = self.session.home_dc_id();
        if dc_id == home_dc {
            return invoke_dc_with_timeout(
                &self.main,
                dc_id,
                request,
                self.config.backend.reconnect_timeout,
            )
            .await
            .map_err(|e| tag_flood_dc(e, dc_id));
        }

        let mut lane = None;
        for _ in 0..MAX_EPOCH_RETRIES {
            self.ensure_open()?;
            let proxy_epoch = self.proxy_epoch.load(Ordering::Acquire);
            let auth_epoch = self.auth_epoch.load(Ordering::Acquire);
            let primary_addr = self
                .session
                .dc_endpoint_table()
                .primary_addr(dc_id, self.config.backend.use_ipv6)
                .ok_or_else(|| {
                    ProtocolError::NotFound(format!("no primary endpoint for DC {dc_id}"))
                })?;
            if !self.auth_exported.read().await.contains(&dc_id) {
                let _guard = self.auth_locks.lock(dc_id).await;
                if !self.auth_exported.read().await.contains(&dc_id) {
                    self.ensure_test_dc_auth_key_locked(dc_id, Some(primary_addr))
                        .await?;
                    let locked_auth_epoch = self.auth_epoch.load(Ordering::Acquire);
                    let Some(bootstrap_lane) = self
                        .primary_lane(dc_id, primary_addr, Some((proxy_epoch, locked_auth_epoch)))
                        .await?
                    else {
                        continue;
                    };
                    let (res, timed_out) =
                        self.export_and_import_auth(dc_id, &bootstrap_lane).await;
                    if timed_out {
                        self.evict_primary_lane(dc_id, &bootstrap_lane).await;
                    }
                    res?;
                }
            }

            if let Some(resolved) = self
                .primary_lane(dc_id, primary_addr, Some((proxy_epoch, auth_epoch)))
                .await?
            {
                lane = Some(resolved);
                break;
            }
        }
        let lane = lane.ok_or_else(|| {
            ProtocolError::TransientDisconnect(
                "lane configuration or auth state changed repeatedly during primary DC acquisition"
                    .to_string(),
            )
        })?;
        let key_before = self.session.auth_key_snapshot(dc_id);
        let (res, timed_out) = invoke_sender_raw_with_timeout(
            &lane.handle,
            dc_id,
            request,
            self.config.backend.reconnect_timeout,
        )
        .await;
        if let Err(ref err) = res
            && is_transport_404(err)
        {
            self.invalidate_rejected_key(
                dc_id,
                false,
                key_before.as_deref().map(|k| &**k),
                &lane,
            )
            .await;
        } else if timed_out {
            self.evict_primary_lane(dc_id, &lane).await;
        }
        res.map_err(|e| tag_flood_dc(ProtocolError::from_invocation_error(e), dc_id))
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
        self.shut_down.store(true, Ordering::Release);
        self.drain_lanes().await;
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use grammers_mtsender::{ConnectionParams, SenderPool};
    use tokio::sync::Barrier;

    use super::*;

    fn test_pool(home_dc: i32, target_dc: i32, max_lanes_per_dc: usize) -> MediaLanePool {
        let session = Arc::new(TdlSession::new(home_dc));
        let dummy_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
        session.set_dc_endpoint(home_dc, dummy_addr, None, false, false);
        session.set_dc_endpoint(target_dc, dummy_addr, None, true, false);
        session.set_dc_endpoint(target_dc, dummy_addr, None, false, false);

        let main_sender = SenderPool::with_configuration(
            Arc::new(session.adapter()),
            2040,
            ConnectionParams::default(),
        );
        let main_handle = main_sender.handle.thin.clone();
        drop(main_sender.runner);
        drop(main_sender.updates);

        let backend_cfg = BackendConfig {
            max_lanes_per_dc,
            ..BackendConfig::default()
        };
        let main = MainHandle::for_test(main_handle, Arc::clone(&session), backend_cfg.clone());
        let cfg = MediaLaneConfig::new(&backend_cfg, None);
        MediaLanePool::new(cfg, session, main, None)
    }

    #[tokio::test]
    async fn acquire_lane_expands_while_busy_then_reuses_the_least_loaded_lane() {
        let pool = test_pool(1, 2, 2);

        let first = pool.acquire_lane(1).await.expect("first");
        let second = pool.acquire_lane(1).await.expect("second");
        assert_eq!((first.lane_index, second.lane_index), (0, 1));

        // At the cap every lane is busy: the first least-loaded lane is shared.
        let third = pool.acquire_lane(1).await.expect("third");
        assert_eq!(third.lane_index, 0);
        assert_eq!(third.in_flight(), 2);

        // An idle lane is reused before anything else.
        drop(second);
        let fourth = pool.acquire_lane(1).await.expect("fourth");
        assert_eq!(fourth.lane_index, 1);
        assert_eq!(fourth.in_flight(), 1);

        drop((first, third, fourth));
        let idle = pool.acquire_lane(1).await.expect("idle");
        assert_eq!(idle.lane_index, 0);
        let metrics = pool.metrics().await;
        assert_eq!(metrics.total_lanes, 2);
        assert_eq!(metrics.total_in_flight, 1);

        drop(idle);
        pool.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_acquire_lane_on_idle_pool_assigns_distinct_lanes() {
        for _ in 0..10 {
            let pool = Arc::new(test_pool(1, 2, 4));
            pool.auth_exported.write().await.insert(2);

            // Seed idle lane 0 (`in_flight == 0`) just like after the initial probe chunk.
            let warmup_lease = pool.acquire_lane(2).await.expect("warmup acquire");
            assert_eq!(warmup_lease.lane_index, 0);
            drop(warmup_lease);

            let before = pool.metrics().await;
            assert_eq!(before.total_lanes, 1);
            assert_eq!(before.total_in_flight, 0);

            let barrier = Arc::new(Barrier::new(2));
            let p1 = Arc::clone(&pool);
            let b1 = Arc::clone(&barrier);
            let t1 = tokio::spawn(async move {
                b1.wait().await;
                p1.acquire_lane(2).await
            });

            let p2 = Arc::clone(&pool);
            let b2 = Arc::clone(&barrier);
            let t2 = tokio::spawn(async move {
                b2.wait().await;
                p2.acquire_lane(2).await
            });

            let (lease_a, lease_b) = tokio::join!(
                async { t1.await.expect("task 1").expect("acquire 1") },
                async { t2.await.expect("task 2").expect("acquire 2") },
            );

            assert_ne!(
                lease_a.lane_index, lease_b.lane_index,
                "concurrent callers must not race onto the same idle lane"
            );
            assert_ne!(lease_a.session_id_tag, lease_b.session_id_tag);
            assert_eq!(lease_a.in_flight(), 1);
            assert_eq!(lease_b.in_flight(), 1);

            let during = pool.metrics().await;
            assert_eq!(during.total_lanes, 2);
            assert_eq!(during.total_in_flight, 2);

            drop(lease_a);
            drop(lease_b);
            let after = pool.metrics().await;
            assert_eq!(after.total_in_flight, 0);

            pool.shutdown().await;
        }
    }

    #[tokio::test]
    async fn mode_transition_isolates_media_only_lanes_from_primary_lanes_and_tracks_proxy_epoch() {
        let pool = test_pool(1, 4, 2);
        let primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 91)), 443);
        let media_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 92)), 443);
        let epoch0 = pool.proxy_epoch.load(Ordering::Acquire);
        let auth_epoch0 = pool.auth_epoch.load(Ordering::Acquire);

        // Start with an active primary lane on DC 4.
        let primary_lease = pool
            .select_or_spawn_lane(4, primary_addr, false, 2, epoch0, auth_epoch0)
            .await
            .expect("open")
            .expect("primary lease");
        assert!(!primary_lease.is_media_only);

        // Once media_only is discovered, first_lane & select_or_spawn_lane must NOT return
        // the existing primary lane, while keeping the active primary lease intact.
        let (media_first, media_first_lease) =
            pool.first_lane(4, media_addr, true).await.expect("open");
        assert!(media_first.is_media_only);
        assert_eq!(media_first.pinned_addr, media_addr);
        assert_ne!(media_first.session_id_tag, primary_lease.session_id_tag);
        assert_eq!(media_first_lease.in_flight(), 1);

        // While the bootstrapping media_first_lease is active, a concurrent primary selection
        // must NOT prune `media_first`.
        let extra_primary = pool
            .select_or_spawn_lane(4, primary_addr, false, 2, epoch0, auth_epoch0)
            .await
            .expect("open")
            .expect("extra primary lease");
        assert!(
            pool.lanes.read().await[&4]
                .iter()
                .any(|l| l.session_id_tag == media_first.session_id_tag),
            "in-flight bootstrapping lane from first_lane must not be pruned"
        );
        drop(extra_primary);
        drop(media_first_lease);

        let media_lease = pool
            .select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
            .await
            .expect("open")
            .expect("media lease");
        assert!(media_lease.is_media_only);
        assert_eq!(media_lease.session_id_tag, media_first.session_id_tag);
        assert_eq!(pool.metrics().await.total_lanes, 2);

        // Once the primary lease drops, the next media_only selection prunes the idle primary lane.
        drop(primary_lease);
        let media_lease_2 = pool
            .select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
            .await
            .expect("open")
            .expect("second media lease");
        assert!(media_lease_2.is_media_only);
        assert_eq!(pool.metrics().await.total_lanes, 2); // 2 media_only lanes, 0 primary lanes
        assert!(
            pool.lanes.read().await[&4]
                .iter()
                .all(|l| l.is_media_only && l.pinned_addr == media_addr)
        );
        drop((media_lease, media_lease_2));

        // primary_lane must replace a cached foreign primary lane when the DC IP changes.
        let new_primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 93)), 443);
        let p_old = pool
            .primary_lane(4, primary_addr, None)
            .await
            .expect("open")
            .expect("primary lane");
        let p_same = pool
            .primary_lane(4, primary_addr, None)
            .await
            .expect("open")
            .expect("same primary lane");
        assert_eq!(p_old.session_id_tag, p_same.session_id_tag);
        let p_new = pool
            .primary_lane(4, new_primary_addr, None)
            .await
            .expect("open")
            .expect("new primary lane");
        assert_ne!(p_old.session_id_tag, p_new.session_id_tag);
        assert_eq!(p_new.pinned_addr, new_primary_addr);
        drop((p_old, p_same, p_new));

        // Bumping proxy_epoch rejects stale-epoch lane insertions.
        pool.set_proxy_url(None).await;
        assert!(
            pool.select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
                .await
                .expect("open")
                .is_none()
        );
        assert_eq!(pool.metrics().await.total_lanes, 0);

        pool.shutdown().await;
        assert!(
            pool.acquire_lane(4).await.is_err(),
            "shutdown pool must reject new lane acquires instead of spawning tasks"
        );
        assert!(
            pool.ensure_test_dc_auth_key(4).await.is_err(),
            "shutdown pool must reject test DC pre-auth"
        );
        assert_eq!(pool.metrics().await.total_lanes, 0);
    }

    #[tokio::test]
    async fn invalidation_bumps_auth_epoch_and_rejects_stale_acquires() {
        let pool = test_pool(1, 4, 2);
        let primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 91)), 443);
        let key_v1 = [0x11u8; 256];
        let key_v2 = [0x22u8; 256];
        pool.session.set_auth_key(4, key_v1);
        pool.auth_exported.write().await.insert(4);

        let proxy_ep = pool.proxy_epoch.load(Ordering::Acquire);
        let auth_ep0 = pool.auth_epoch.load(Ordering::Acquire);

        let primary = pool
            .primary_lane(4, primary_addr, Some((proxy_ep, auth_ep0)))
            .await
            .expect("open")
            .expect("primary lane");
        let lease = pool
            .select_or_spawn_lane(4, primary_addr, false, 2, proxy_ep, auth_ep0)
            .await
            .expect("open")
            .expect("media lane");
        assert_eq!(pool.metrics().await.total_lanes, 1);

        // Matching key invalidation clears key + auth_exported, bumps auth_epoch, and drains lanes.
        pool.invalidate_rejected_key(4, false, Some(&key_v1), &primary)
            .await;
        let auth_ep1 = pool.auth_epoch.load(Ordering::Acquire);
        assert_eq!(auth_ep1, auth_ep0 + 1);
        assert!(!pool.session.has_auth_key(4));
        assert!(!pool.auth_exported.read().await.contains(&4));
        assert_eq!(pool.metrics().await.total_lanes, 0);
        assert!(pool.primary_lanes.read().await.is_empty());
        drop(lease);

        // Stale auth_epoch callers cannot insert lanes with pre-invalidation auth state.
        assert!(
            pool.select_or_spawn_lane(4, primary_addr, false, 2, proxy_ep, auth_ep0)
                .await
                .expect("open")
                .is_none()
        );
        assert!(
            pool.primary_lane(4, primary_addr, Some((proxy_ep, auth_ep0)))
                .await
                .expect("open")
                .is_none()
        );
        assert_eq!(pool.metrics().await.total_lanes, 0);
        assert!(pool.primary_lanes.read().await.is_empty());

        // Mismatched key invalidation preserves the replacement key, auth_epoch, and healthy lanes.
        pool.session.set_auth_key(4, key_v2);
        pool.auth_exported.write().await.insert(4);
        let healthy = pool
            .primary_lane(4, primary_addr, Some((proxy_ep, auth_ep1)))
            .await
            .expect("open")
            .expect("healthy primary");
        pool.invalidate_rejected_key(4, false, Some(&key_v1), &primary)
            .await;
        assert_eq!(pool.auth_epoch.load(Ordering::Acquire), auth_ep1);
        assert_eq!(
            pool.session.auth_key_snapshot(4).as_deref().map(|k| **k),
            Some(key_v2)
        );
        assert!(pool.auth_exported.read().await.contains(&4));
        assert!(
            pool.primary_lanes
                .read()
                .await
                .get(&4)
                .is_some_and(|cur| Arc::ptr_eq(cur, &healthy))
        );

        pool.shutdown().await;
    }
}
