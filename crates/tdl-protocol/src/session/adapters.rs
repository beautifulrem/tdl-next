use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use grammers_session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::{BoxFuture, Session};

use super::{
    TdlSession, TdlSessionInner, is_valid_v4, is_valid_v6, split_v4_v6, sync_ipv4_mapped_fallback,
};

fn valid_v4_or_mapped(dc: &DcOption) -> Option<std::net::SocketAddrV4> {
    if is_valid_v4(dc.ipv4) {
        Some(dc.ipv4)
    } else if is_valid_v6(dc.ipv6)
        && let Some(v4_ip) = dc.ipv6.ip().to_ipv4_mapped()
    {
        Some(std::net::SocketAddrV4::new(v4_ip, dc.ipv6.port()))
    } else {
        None
    }
}

fn valid_native_v6(dc: &DcOption) -> Option<std::net::SocketAddrV6> {
    (is_valid_v6(dc.ipv6) && dc.ipv6.ip().to_ipv4_mapped().is_none()).then_some(dc.ipv6)
}

fn merge_dc_option(existing: Option<&DcOption>, incoming: &DcOption) -> Option<DcOption> {
    let ipv4 = valid_v4_or_mapped(incoming)
        .or_else(|| existing.and_then(valid_v4_or_mapped))
        .unwrap_or_else(|| std::net::SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, 0));
    let ipv6 = valid_native_v6(incoming)
        .or_else(|| existing.and_then(valid_native_v6))
        .unwrap_or_else(|| std::net::SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, 0, 0, 0));
    let auth_key = incoming
        .auth_key
        .or_else(|| existing.and_then(|e| e.auth_key));
    if !is_valid_v4(ipv4) && !is_valid_v6(ipv6) && auth_key.is_none() {
        return None;
    }
    let mut merged = DcOption {
        id: incoming.id,
        ipv4,
        ipv6,
        auth_key,
    };
    sync_ipv4_mapped_fallback(&mut merged);
    Some(merged)
}

#[derive(Debug)]
pub(crate) struct TdlSessionError(String);

impl fmt::Display for TdlSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session error: {}", self.0)
    }
}

impl std::error::Error for TdlSessionError {}

fn read_state(
    lock: &RwLock<TdlSessionInner>,
) -> Result<RwLockReadGuard<'_, TdlSessionInner>, TdlSessionError> {
    lock.read()
        .map_err(|_| TdlSessionError("poisoned session lock".to_string()))
}

fn write_state(
    lock: &RwLock<TdlSessionInner>,
) -> Result<RwLockWriteGuard<'_, TdlSessionInner>, TdlSessionError> {
    lock.write()
        .map_err(|_| TdlSessionError("poisoned session lock".to_string()))
}

/// Crate-private adapter implementing `grammers_session::Session` without exposing
/// `grammers-session` types in `tdl-protocol`'s public API.
pub(crate) struct GrammersSessionAdapter {
    pub(super) inner: Arc<RwLock<TdlSessionInner>>,
}

impl Session for GrammersSessionAdapter {
    type Error = TdlSessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        let guard = read_state(&self.inner)?;
        Ok(guard.data.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut guard = write_state(&self.inner)?;
            guard.data.home_dc = dc_id;
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        let guard = read_state(&self.inner)?;
        let mut opt = guard.data.dc_options.get(&dc_id).cloned();
        if let Some(ref mut dc) = opt
            && let Some(&override_addr) = guard.endpoint_overrides.get(&dc_id)
        {
            let (v4, v6) = split_v4_v6(override_addr);
            dc.ipv4 = v4;
            dc.ipv6 = v6;
        }
        Ok(opt)
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        if dc_option.id <= 0 {
            return Box::pin(async { Ok(()) });
        }
        let incoming = dc_option.clone();
        Box::pin(async move {
            let mut guard = write_state(&self.inner)?;
            // Preserve local endpoint_overrides (e.g., mock test servers) while still
            // persisting newly generated `auth_key`s!
            if let Some(&override_addr) = guard.endpoint_overrides.get(&incoming.id) {
                let (ipv4, ipv6) = split_v4_v6(override_addr);
                let auth_key = incoming.auth_key.or_else(|| {
                    guard
                        .data
                        .dc_options
                        .get(&incoming.id)
                        .and_then(|existing| existing.auth_key)
                });
                guard.data.dc_options.insert(
                    incoming.id,
                    DcOption {
                        id: incoming.id,
                        ipv4,
                        ipv6,
                        auth_key,
                    },
                );
            } else if let Some(merged) =
                merge_dc_option(guard.data.dc_options.get(&incoming.id), &incoming)
            {
                guard.data.dc_options.insert(merged.id, merged);
            }
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move {
            let guard = read_state(&self.inner)?;
            Ok(guard.data.peer_infos.get(&peer).cloned())
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            write_state(&self.inner)?.cache_peer(peer);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move {
            let guard = read_state(&self.inner)?;
            Ok(guard.data.updates_state.clone())
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut guard = write_state(&self.inner)?;
            match update {
                UpdateState::All(updates_state) => {
                    guard.data.updates_state = updates_state;
                }
                UpdateState::Primary { pts, date, seq } => {
                    guard.data.updates_state.pts = pts;
                    guard.data.updates_state.date = date;
                    guard.data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => {
                    guard.data.updates_state.qts = qts;
                }
                UpdateState::Channel { id, pts } => {
                    guard.data.updates_state.channels.retain(|c| c.id != id);
                    guard
                        .data
                        .updates_state
                        .channels
                        .push(ChannelState { id, pts });
                }
            }
            Ok(())
        })
    }
}

/// Pinned session for a dedicated media lane.
///
/// Crucially, `SenderPoolRunner::update_config` calls `set_dc_option` with primary
/// static DC IPs from `help.getConfig`; `MediaLaneSession` ignores IP overwrites for
/// its pinned `(dc_id, pinned_addr)` while propagating newly generated `auth_key`s back
/// into the shared `TdlSession`.
pub(crate) struct MediaLaneSession {
    pinned_dc_id: i32,
    pinned_addr: SocketAddr,
    separate_media_key: bool,
    parent: Arc<RwLock<TdlSessionInner>>,
}

impl MediaLaneSession {
    pub(crate) fn new(
        pinned_dc_id: i32,
        pinned_addr: SocketAddr,
        separate_media_key: bool,
        parent: &TdlSession,
    ) -> Self {
        Self {
            pinned_dc_id,
            pinned_addr,
            separate_media_key,
            parent: Arc::clone(&parent.inner),
        }
    }
}

impl Session for MediaLaneSession {
    type Error = TdlSessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.pinned_dc_id)
    }

    fn set_home_dc_id(&self, _dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move { Ok(()) })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        let guard = read_state(&self.parent)?;
        if dc_id == self.pinned_dc_id {
            let (ipv4, ipv6) = split_v4_v6(self.pinned_addr);
            let auth_key = if self.separate_media_key {
                guard.media_only_auth_keys.get(&dc_id).copied()
            } else {
                guard.data.dc_options.get(&dc_id).and_then(|d| d.auth_key)
            };
            return Ok(Some(DcOption {
                id: dc_id,
                ipv4,
                ipv6,
                auth_key,
            }));
        }
        Ok(guard.data.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let dc_id = dc_option.id;
        if dc_id <= 0 {
            return Box::pin(async { Ok(()) });
        }
        let auth_key = dc_option.auth_key;
        let incoming = dc_option.clone();
        let separate = self.separate_media_key;
        Box::pin(async move {
            let mut guard = write_state(&self.parent)?;
            if dc_id == self.pinned_dc_id {
                // Only update auth_key if present; NEVER overwrite pinned media_only / mock IP.
                if let Some(key) = auth_key {
                    if separate {
                        guard.media_only_auth_keys.insert(dc_id, key);
                    } else {
                        let entry = guard.data.dc_options.entry(dc_id).or_insert_with(|| {
                            let (ipv4, ipv6) = split_v4_v6(self.pinned_addr);
                            DcOption {
                                id: dc_id,
                                ipv4,
                                ipv6,
                                auth_key: Some(key),
                            }
                        });
                        entry.auth_key = Some(key);
                    }
                }
            } else if !guard.endpoint_overrides.contains_key(&dc_id)
                && let Some(merged) = merge_dc_option(guard.data.dc_options.get(&dc_id), &incoming)
            {
                guard.data.dc_options.insert(dc_id, merged);
            }
            Ok(())
        })
    }

    fn peer(&self, _peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move { Ok(None) })
    }

    fn cache_peer(&self, _peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move { Ok(()) })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move { Ok(UpdatesState::default()) })
    }

    fn set_update_state(&self, _update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move { Ok(()) })
    }
}

#[cfg(test)]
mod tests;
