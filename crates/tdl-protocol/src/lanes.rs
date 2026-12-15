use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use grammers_mtsender::SenderPoolHandle;
use grammers_tl_types as tl;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

mod auth;
use crate::cdn::{RsaPublicKeyEntry, ensure_dc_auth_key};
use crate::dc_locks::DcLocks;
use crate::error::{ProtocolError, is_transport_404};
use crate::grammers_backend::connection::{MainHandle, spawn_sender_pool};
use crate::grammers_backend::{
    BackendConfig, invoke_dc_with_timeout, invoke_sender_raw_with_timeout, tag_flood_dc,
};
use crate::session::{MediaLaneSession, TdlSession};
use crate::types::{LaneLease, MediaPoolMetrics};

const MAX_EPOCH_RETRIES: usize = 8;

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

    fn lease(&self, dc_id: i32) -> LaneLease {
        LaneLease::new(
            dc_id,
            self.lane_index,
            self.is_media_only,
            self.session_id_tag,
            Arc::clone(&self.in_flight),
        )
    }

    fn abort(&self) {
        self.handle.quit();
        self.runner_task.abort();
    }
}

fn next_free_lane_index(lanes: &[Arc<MediaLane>]) -> usize {
    (0..)
        .find(|idx| lanes.iter().all(|l| l.lane_index != *idx))
        .unwrap_or(lanes.len())
}

fn take_matching_lanes(
    map: &mut HashMap<i32, Vec<Arc<MediaLane>>>,
    dc_id: i32,
    mut remove: impl FnMut(&Arc<MediaLane>) -> bool,
) -> Vec<Arc<MediaLane>> {
    let mut removed = Vec::new();
    if let Some(vec) = map.get_mut(&dc_id) {
        vec.retain(|lane| {
            if remove(lane) {
                removed.push(Arc::clone(lane));
                false
            } else {
                true
            }
        });
        if vec.is_empty() {
            map.remove(&dc_id);
        }
    }
    removed
}

impl Drop for MediaLane {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Manages N isolated `SenderPool` media lanes per DC (`media_only` preferred),
/// each with its own TCP socket and independent `session_id` sharing the DC `auth_key`.
pub(crate) struct MediaLanePool {
    config: BackendConfig,
    test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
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
        config: BackendConfig,
        test_dc_key: Option<Arc<RsaPublicKeyEntry>>,
        session: Arc<TdlSession>,
        main: MainHandle,
        proxy_url: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            config,
            test_dc_key,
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

    fn drain_lanes(&self) {
        let mut guard = write_lock(&self.lanes);
        for (_, vec) in guard.drain() {
            for lane in vec {
                lane.abort();
            }
        }
        drop(guard);
        let mut primary = write_lock(&self.primary_lanes);
        for (_, lane) in primary.drain() {
            lane.abort();
        }
    }

    fn evict_lane(&self, dc_id: i32, lane: &Arc<MediaLane>) {
        {
            let mut guard = write_lock(&self.lanes);
            let _ = take_matching_lanes(&mut guard, dc_id, |existing| Arc::ptr_eq(existing, lane));
        }
        lane.abort();
    }

    fn evict_primary_lane(&self, dc_id: i32, lane: &Arc<MediaLane>) {
        let mut guard = write_lock(&self.primary_lanes);
        if guard
            .get(&dc_id)
            .is_some_and(|existing| Arc::ptr_eq(existing, lane))
        {
            guard.remove(&dc_id);
        }
        drop(guard);
        lane.abort();
    }

    fn primary_lane(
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
            let guard = read_lock(&self.primary_lanes);
            if !epochs_match() {
                return Ok(None);
            }
            if let Some(existing) = guard.get(&dc_id).cloned()
                && existing.matches_endpoint(primary_addr, false)
            {
                return Ok(Some(existing));
            }
        }
        let mut guard = write_lock(&self.primary_lanes);
        self.ensure_open()?;
        if !epochs_match() {
            return Ok(None);
        }
        if let Some(existing) = guard.get(&dc_id).cloned()
            && existing.matches_endpoint(primary_addr, false)
        {
            return Ok(Some(existing));
        }
        let lane = self.spawn_lane(dc_id, 0, primary_addr, false);
        // Replaced lane aborts via `MediaLane::drop` once all in-flight `Arc` clones drop.
        let replaced = guard.insert(dc_id, Arc::clone(&lane));
        drop(guard);
        drop(replaced);
        Ok(Some(lane))
    }

    pub(crate) async fn ensure_test_dc_auth_key(&self, dc_id: i32) -> Result<(), ProtocolError> {
        self.ensure_open()?;
        if self.test_dc_key.is_none() || self.session.has_auth_key(dc_id) {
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
        if self.test_dc_key.is_none() || self.session.has_auth_key(dc_id) {
            return Ok(());
        }
        let proxy_url = read_lock(&self.proxy_url).clone();
        let preauth_addr = self
            .session
            .dc_endpoint_table()
            .primary_addr(dc_id, self.config.use_ipv6)
            .or(fallback_addr);
        ensure_dc_auth_key(
            &self.session,
            dc_id,
            preauth_addr,
            proxy_url.as_deref().map(String::as_str),
            self.test_dc_key.as_ref(),
            self.config.use_ipv6,
            self.config.reconnect_timeout,
        )
        .await
    }

    pub(crate) fn set_proxy_url(&self, proxy_url: Option<Zeroizing<String>>) {
        {
            let mut guard = write_lock(&self.proxy_url);
            *guard = proxy_url;
            self.proxy_epoch.fetch_add(1, Ordering::AcqRel);
        }
        write_lock(&self.media_only_disabled).clear();
        // Drop existing lanes so subsequent leases dial through the updated proxy.
        self.drain_lanes();
    }

    fn resolve_lane_addr(&self, dc_id: i32) -> Result<(SocketAddr, bool), ProtocolError> {
        let table = self.session.dc_endpoint_table();
        let disabled = read_lock(&self.media_only_disabled).contains(&dc_id);
        if self.config.prefer_media_only
            && !disabled
            && let Some((addr, is_media)) = table.preferred_media_addr(dc_id, self.config.use_ipv6)
        {
            // On live Telegram, `auth.exportAuthorization` cannot target `home_dc` (`DC_ID_INVALID`),
            // and `media_only` servers do not share the primary `home_dc` auth_key. Use primary
            // `home_dc` endpoints for live `home_dc` pools so lanes share the authorized key cleanly.
            let is_live_home_media = is_media
                && dc_id == self.session.home_dc_id()
                && self.test_dc_key.is_none()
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
        is_media_only && self.test_dc_key.is_none() && !pinned_addr.ip().is_loopback()
    }

    fn spawn_lane(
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
        let proxy_url = read_lock(&self.proxy_url).clone();
        let (handle, runner_task) = spawn_sender_pool(
            lane_session,
            &self.config,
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
    fn first_lane(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        is_media_only: bool,
    ) -> Result<(Arc<MediaLane>, LaneLease), ProtocolError> {
        let mut map = write_lock(&self.lanes);
        self.ensure_open()?;
        let vec = map.entry(dc_id).or_default();
        let lane = if let Some(existing) = vec
            .iter()
            .find(|l| l.matches_endpoint(pinned_addr, is_media_only))
        {
            Arc::clone(existing)
        } else {
            let lane_index = next_free_lane_index(vec);
            let lane = self.spawn_lane(dc_id, lane_index, pinned_addr, is_media_only);
            vec.push(Arc::clone(&lane));
            lane
        };
        let lease = lane.lease(dc_id);
        Ok((lane, lease))
    }

    fn select_or_spawn_lane(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        is_media_only: bool,
        max_lanes: usize,
        expected_proxy_epoch: u64,
        expected_auth_epoch: u64,
    ) -> Result<Option<LaneLease>, ProtocolError> {
        let mut map = write_lock(&self.lanes);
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
                let lane_index = next_free_lane_index(vec);
                let lane = self.spawn_lane(dc_id, lane_index, pinned_addr, is_media_only);
                vec.push(Arc::clone(&lane));
                lane
            }
        };

        // Reserve `in_flight` atomically before releasing `self.lanes.write()` so
        // concurrent callers do not select the same idle lane (TOCTOU race).
        Ok(Some(chosen.lease(dc_id)))
    }

    pub(crate) async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        let max_lanes = self.config.max_lanes_per_dc.max(1);
        for _ in 0..MAX_EPOCH_RETRIES {
            self.ensure_open()?;
            let proxy_epoch = self.proxy_epoch.load(Ordering::Acquire);
            let auth_epoch = self.auth_epoch.load(Ordering::Acquire);
            let (mut pinned_addr, mut is_media_only) = self.resolve_lane_addr(dc_id)?;

            // Pre-authenticate target DC using explicit test RSA key if configured and no auth_key exists yet.
            if self.test_dc_key.is_some() && !self.session.has_auth_key(dc_id) {
                let _guard = self.auth_locks.lock(dc_id).await;
                self.ensure_test_dc_auth_key_locked(dc_id, Some(pinned_addr))
                    .await?;
            }

            if self.uses_live_media_keyspace(pinned_addr, is_media_only)
                && !read_lock(&self.media_auth_exported).contains(&dc_id)
            {
                (pinned_addr, is_media_only) =
                    self.bootstrap_live_media_only(dc_id, pinned_addr).await?;
            }

            // Primary-keyspace lanes on a foreign DC need the home authorization imported once:
            // open the first lane and import onto it (serialized per-DC).
            let foreign_auth = !self.uses_live_media_keyspace(pinned_addr, is_media_only)
                && dc_id != self.session.home_dc_id();
            if foreign_auth && !read_lock(&self.auth_exported).contains(&dc_id) {
                let _auth_guard = self.auth_locks.lock(dc_id).await;
                if !read_lock(&self.auth_exported).contains(&dc_id) {
                    self.ensure_test_dc_auth_key_locked(dc_id, Some(pinned_addr))
                        .await?;
                    let (first_lane, bootstrap_lease) =
                        self.first_lane(dc_id, pinned_addr, is_media_only)?;
                    let (res, timed_out) = self.export_and_import_auth(dc_id, &first_lane).await;
                    drop(bootstrap_lease);
                    if timed_out {
                        self.evict_lane(dc_id, &first_lane);
                    }
                    res?;
                }
            }

            if let Some(lease) = self.select_or_spawn_lane(
                dc_id,
                pinned_addr,
                is_media_only,
                max_lanes,
                proxy_epoch,
                auth_epoch,
            )? {
                return Ok(lease);
            }
        }
        Err(ProtocolError::TransientDisconnect(
            "lane configuration or auth state changed repeatedly during acquisition".to_string(),
        ))
    }

    async fn invoke_on_lane<R: tl::RemoteCall>(
        &self,
        dc_id: i32,
        lane: &Arc<MediaLane>,
        is_primary: bool,
        request: &R,
    ) -> Result<R::Return, ProtocolError> {
        crate::cooldown::wait_for_dc(dc_id).await;
        let separate_key = self.uses_live_media_keyspace(lane.pinned_addr, lane.is_media_only);
        let key_before = self.lane_key_snapshot(dc_id, separate_key);
        let (res, timed_out) = invoke_sender_raw_with_timeout(
            &lane.handle,
            dc_id,
            request,
            self.config.reconnect_timeout,
        )
        .await;
        if let Err(ref err) = res
            && is_transport_404(err)
        {
            self.invalidate_rejected_key(
                dc_id,
                separate_key,
                key_before.as_deref().map(|k| &**k),
                lane,
            )
            .await;
        } else if timed_out {
            if is_primary {
                self.evict_primary_lane(dc_id, lane);
            } else {
                self.evict_lane(dc_id, lane);
            }
        }
        res.map_err(ProtocolError::from_invocation_error)
    }

    pub(crate) async fn invoke_on_lease<R: tl::RemoteCall>(
        &self,
        lease: &LaneLease,
        request: &R,
    ) -> Result<R::Return, ProtocolError> {
        let lane = {
            let guard = read_lock(&self.lanes);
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
        self.invoke_on_lane(lease.dc_id, &lane, false, request)
            .await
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
                self.config.reconnect_timeout,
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
                .primary_addr(dc_id, self.config.use_ipv6)
                .ok_or_else(|| {
                    ProtocolError::NotFound(format!("no primary endpoint for DC {dc_id}"))
                })?;
            if !read_lock(&self.auth_exported).contains(&dc_id) {
                let _guard = self.auth_locks.lock(dc_id).await;
                if !read_lock(&self.auth_exported).contains(&dc_id) {
                    self.ensure_test_dc_auth_key_locked(dc_id, Some(primary_addr))
                        .await?;
                    let locked_auth_epoch = self.auth_epoch.load(Ordering::Acquire);
                    let Some(bootstrap_lane) = self.primary_lane(
                        dc_id,
                        primary_addr,
                        Some((proxy_epoch, locked_auth_epoch)),
                    )?
                    else {
                        continue;
                    };
                    let (res, timed_out) =
                        self.export_and_import_auth(dc_id, &bootstrap_lane).await;
                    if timed_out {
                        self.evict_primary_lane(dc_id, &bootstrap_lane);
                    }
                    res?;
                }
            }

            if let Some(resolved) =
                self.primary_lane(dc_id, primary_addr, Some((proxy_epoch, auth_epoch)))?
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
        self.invoke_on_lane(dc_id, &lane, true, request)
            .await
            .map_err(|e| tag_flood_dc(e, dc_id))
    }

    pub(crate) fn metrics(&self) -> MediaPoolMetrics {
        let guard = read_lock(&self.lanes);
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

    pub(crate) fn shutdown(&self) {
        self.shut_down.store(true, Ordering::Release);
        self.drain_lanes();
    }
}

#[cfg(test)]
mod tests;
