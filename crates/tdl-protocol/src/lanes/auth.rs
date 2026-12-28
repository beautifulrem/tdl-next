use super::{MediaLane, MediaLanePool, read_lock, take_matching_lanes, write_lock};
use crate::cdn::generate_media_only_auth_key;
use crate::error::ProtocolError;
use crate::grammers_backend::{
    ImportAuthOutcome, export_authorization_rpc, import_authorization_on_sender,
};
use crate::timeout::capped;
use crate::types::ExportedAuth;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use zeroize::Zeroizing;

enum MediaImportStep {
    DhFailed(ProtocolError),
    Imported {
        outcome: ImportAuthOutcome,
        key_before: Option<Box<Zeroizing<[u8; 256]>>>,
        lane: Arc<MediaLane>,
    },
}

impl MediaLanePool {
    /// `auth.exportAuthorization` for `dc_id`, sent on the home DC connection.
    async fn export_authorization(&self, dc_id: i32) -> Result<ExportedAuth, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        export_authorization_rpc(&self.main, home_dc, dc_id, self.config.reconnect_timeout).await
    }

    pub(super) fn lane_key_snapshot(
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
    fn invalidate_rejected_key_locked(
        &self,
        dc_id: i32,
        separate_media_key: bool,
        rejected_key: Option<&[u8; 256]>,
        failing_lane: &Arc<MediaLane>,
    ) {
        if !separate_media_key && dc_id == self.session.home_dc_id() {
            self.evict_lane(dc_id, failing_lane);
            return;
        }
        let mut aborted = Vec::new();
        {
            // Lock order: `auth_locks` -> `lanes` -> `primary_lanes` -> `*_auth_exported` -> `session.inner`.
            // Hold lane maps across key clearing and epoch bumping so concurrent acquisitions
            // cannot observe a cleared key alongside a pre-invalidation `auth_epoch`, and keep
            // the entire invalidation synchronous so caller cancellation cannot split session/export state.
            let mut lanes_guard = write_lock(&self.lanes);
            let primary_guard = if separate_media_key {
                None
            } else {
                Some(write_lock(&self.primary_lanes))
            };
            let mut exported_guard = if separate_media_key {
                write_lock(&self.media_auth_exported)
            } else {
                write_lock(&self.auth_exported)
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
                exported_guard.remove(&dc_id);
                self.auth_epoch.fetch_add(1, Ordering::AcqRel);
                aborted.extend(take_matching_lanes(&mut lanes_guard, dc_id, |lane| {
                    self.uses_live_media_keyspace(lane.pinned_addr, lane.is_media_only)
                        == separate_media_key
                }));
                if let Some(mut primary) = primary_guard
                    && let Some(lane) = primary.remove(&dc_id)
                {
                    aborted.push(lane);
                }
            } else {
                let _ = take_matching_lanes(&mut lanes_guard, dc_id, |existing| {
                    Arc::ptr_eq(existing, failing_lane)
                });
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

    pub(super) async fn invalidate_rejected_key(
        &self,
        dc_id: i32,
        separate_media_key: bool,
        rejected_key: Option<&[u8; 256]>,
        failing_lane: &Arc<MediaLane>,
    ) {
        let _auth_guard = self.auth_locks.lock(dc_id).await;
        self.invalidate_rejected_key_locked(dc_id, separate_media_key, rejected_key, failing_lane);
    }

    /// Exports authorization from home DC and imports it onto `lane` for `dc_id`.
    /// Caller must hold `auth_locks.lock(dc_id)`. Returns `(result, import_timed_out)`.
    pub(super) async fn export_and_import_auth(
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
            self.config.reconnect_timeout,
        )
        .await;
        if outcome.result.is_ok() {
            write_lock(&self.auth_exported).insert(dc_id);
        } else if outcome.is_404 {
            // On live DCs without a pre-existing key, `grammers` performs DH lazily during import;
            // re-read under `auth_locks` so a freshly generated `-404`-rejected key is also cleared.
            let rejected_key = key_before.or_else(|| self.session.auth_key_snapshot(dc_id));
            self.invalidate_rejected_key_locked(
                dc_id,
                false,
                rejected_key.as_deref().map(|k| &**k),
                lane,
            );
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
        let (first_lane, _bootstrap_lease) = self.first_lane(dc_id, pinned_addr, true)?;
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
    pub(super) async fn bootstrap_live_media_only(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
    ) -> Result<(SocketAddr, bool), ProtocolError> {
        let _auth_guard = self.auth_locks.lock(dc_id).await;
        self.ensure_open()?;
        if read_lock(&self.media_only_disabled).contains(&dc_id) {
            return self.resolve_lane_addr(dc_id);
        }
        if read_lock(&self.media_auth_exported).contains(&dc_id) {
            return Ok((pinned_addr, true));
        }

        let (start_epoch, proxy_url) = {
            let guard = read_lock(&self.proxy_url);
            (self.proxy_epoch.load(Ordering::Acquire), guard.clone())
        };
        let proxy_str = proxy_url.as_deref().map(String::as_str);
        let probe_timeout = Some(capped(
            self.config.reconnect_timeout,
            Duration::from_secs(10),
        ));
        let max_attempts = if self.session.has_media_only_auth_key(dc_id) {
            2
        } else {
            1
        };

        let mut spawned_media_lane: Option<Arc<MediaLane>> = None;
        let mut media_setup_res = Ok(());
        for attempt in 0..max_attempts {
            match self
                .try_import_live_media_auth(dc_id, pinned_addr, proxy_str, probe_timeout)
                .await?
            {
                MediaImportStep::DhFailed(err) => {
                    media_setup_res = Err(err);
                    break;
                }
                MediaImportStep::Imported {
                    outcome,
                    key_before,
                    lane,
                } => {
                    if outcome.is_404 {
                        self.invalidate_rejected_key_locked(
                            dc_id,
                            true,
                            key_before.as_deref().map(|k| &**k),
                            &lane,
                        );
                        if attempt + 1 < max_attempts {
                            // Cached media_only key was evicted by Telegram: re-key once and retry import.
                            continue;
                        }
                    }
                    spawned_media_lane = Some(lane);
                    media_setup_res = outcome.result;
                    break;
                }
            }
        }

        match media_setup_res {
            Ok(()) => {
                write_lock(&self.media_auth_exported).insert(dc_id);
                Ok((pinned_addr, true))
            }
            Err(err) if stop_media_bootstrap(&err) => {
                if let Some(lane) = spawned_media_lane {
                    self.evict_lane(dc_id, &lane);
                }
                Err(err)
            }
            Err(err) => self.fallback_to_primary(dc_id, pinned_addr, start_epoch, &err),
        }
    }

    fn fallback_to_primary(
        &self,
        dc_id: i32,
        pinned_addr: SocketAddr,
        start_epoch: u64,
        err: &ProtocolError,
    ) -> Result<(SocketAddr, bool), ProtocolError> {
        tracing::debug!(
            dc_id,
            %pinned_addr,
            error = %err,
            "live media_only DC setup failed; falling back to primary DC lanes"
        );
        let aborted = {
            let mut guard = write_lock(&self.lanes);
            take_matching_lanes(&mut guard, dc_id, |lane| lane.is_media_only)
        };
        for lane in aborted {
            lane.abort();
        }
        let mut disabled = write_lock(&self.media_only_disabled);
        if self.proxy_epoch.load(Ordering::Acquire) == start_epoch {
            disabled.insert(dc_id);
        }
        drop(disabled);
        self.resolve_lane_addr(dc_id)
    }
}

// Home-DC export errors already returned from try_import_live_media_auth.
// A rejected import on a media-only connection does not invalidate the
// home login. Keep the existing fallback to primary lanes in that case.
fn stop_media_bootstrap(err: &ProtocolError) -> bool {
    matches!(
        err,
        ProtocolError::DcFloodWait { .. }
            | ProtocolError::FloodWait { .. }
            | ProtocolError::AuthKeyDuplicated
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_import_rejection_allows_primary_fallback_but_throttling_does_not() {
        assert!(!stop_media_bootstrap(&ProtocolError::AuthKeyUnregistered));
        assert!(stop_media_bootstrap(&ProtocolError::AuthKeyDuplicated));
        assert!(stop_media_bootstrap(&ProtocolError::FloodWait {
            seconds: 1,
            premium: false
        }));
    }
}
