mod adapters;
mod snapshot;

pub(crate) use adapters::{GrammersSessionAdapter, MediaLaneSession};
pub use snapshot::{
    SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
};

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use grammers_session::SessionData;
use grammers_session::types::{ChannelKind, DcOption, PeerAuth, PeerInfo};
use grammers_tl_types as tl;
use zeroize::{Zeroize, Zeroizing};

use crate::types::{DcEndpointTable, DcOptionInfo, PeerIdKind, PeerRefData};

pub(crate) struct TdlSessionInner {
    pub(crate) data: SessionData,
    pub(crate) media_only_v4: HashMap<i32, SocketAddr>,
    pub(crate) media_only_v6: HashMap<i32, SocketAddr>,
    pub(crate) media_only_auth_keys: HashMap<i32, [u8; 256]>,
    pub(crate) cdn_v4: HashMap<i32, SocketAddr>,
    pub(crate) cdn_v6: HashMap<i32, SocketAddr>,
    /// Optional explicit endpoint overrides (used by `tdl-testkit` or custom routes).
    pub(crate) endpoint_overrides: HashMap<i32, SocketAddr>,
}

impl fmt::Debug for TdlSessionInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TdlSessionInner")
            .field("home_dc", &self.data.home_dc)
            .field("dc_options_count", &self.data.dc_options.len())
            .finish()
    }
}

impl Drop for TdlSessionInner {
    fn drop(&mut self) {
        for key in self.media_only_auth_keys.values_mut() {
            key.zeroize();
        }
        for dc in self.data.dc_options.values_mut() {
            if let Some(ref mut key) = dc.auth_key {
                key.zeroize();
            }
        }
    }
}

/// In-memory session store backing `grammers` and exposing pure-Rust snapshots and DC tables.
#[derive(Debug, Clone)]
pub struct TdlSession {
    pub(super) inner: Arc<RwLock<TdlSessionInner>>,
}

impl Default for TdlSession {
    fn default() -> Self {
        Self::new(2)
    }
}

impl TdlSession {
    /// Reads the session state. A panic while another thread held the lock leaves plain data
    /// behind, so a poisoned lock is used as is.
    pub(super) fn read_state(&self) -> RwLockReadGuard<'_, TdlSessionInner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the session state; see [`Self::read_state`] for poisoning.
    fn write_state(&self) -> RwLockWriteGuard<'_, TdlSessionInner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Creates a new in-memory session with default Telegram DC options and `home_dc`.
    pub fn new(home_dc: i32) -> Self {
        let data = SessionData {
            home_dc,
            ..SessionData::default()
        };
        Self {
            inner: Arc::new(RwLock::new(TdlSessionInner {
                data,
                media_only_v4: HashMap::new(),
                media_only_v6: HashMap::new(),
                media_only_auth_keys: HashMap::new(),
                cdn_v4: HashMap::new(),
                cdn_v6: HashMap::new(),
                endpoint_overrides: HashMap::new(),
            })),
        }
    }

    /// Returns the home datacenter ID.
    pub(crate) fn home_dc_id(&self) -> i32 {
        self.read_state().data.home_dc
    }

    /// Updates the home datacenter ID.
    pub(crate) fn set_home_dc_id(&self, dc_id: i32) {
        self.write_state().data.home_dc = dc_id;
    }

    /// Seeds or overrides a DC endpoint (primary, `media_only`, or `cdn`) and optional `auth_key`.
    pub fn set_dc_endpoint(
        &self,
        dc_id: i32,
        addr: SocketAddr,
        auth_key: Option<[u8; 256]>,
        media_only: bool,
        cdn: bool,
    ) {
        if dc_id <= 0 {
            return;
        }
        let mut guard = self.write_state();
        if cdn {
            let Some(addr) = normalize_socket_addr(addr) else {
                return;
            };
            if addr.is_ipv6() {
                guard.cdn_v6.insert(dc_id, addr);
            } else {
                guard.cdn_v4.insert(dc_id, addr);
            }
            return;
        }
        if media_only {
            if let Some(addr) = normalize_socket_addr(addr) {
                if addr.is_ipv6() {
                    guard.media_only_v6.insert(dc_id, addr);
                } else {
                    guard.media_only_v4.insert(dc_id, addr);
                }
            }
            if let Some(key) = auth_key {
                guard.media_only_auth_keys.insert(dc_id, key);
            }
            return;
        }

        let Some(addr) = normalize_socket_addr(addr) else {
            if let Some(key) = auth_key
                && let Some(existing) = guard.data.dc_options.get_mut(&dc_id)
            {
                existing.auth_key = Some(key);
            }
            return;
        };
        let (ipv4, ipv6) = split_v4_v6(addr);
        let existing_key = guard.data.dc_options.get(&dc_id).and_then(|d| d.auth_key);
        guard.data.dc_options.insert(
            dc_id,
            DcOption {
                id: dc_id,
                ipv4,
                ipv6,
                auth_key: auth_key.or(existing_key),
            },
        );
        guard.endpoint_overrides.insert(dc_id, addr);
    }

    /// Seeds a cached peer into the session so `resolve_peer` can build `InputPeer`s offline.
    pub fn seed_peer(&self, peer: PeerRefData) {
        let mut guard = self.write_state();
        let info = match peer.kind {
            PeerIdKind::User => PeerInfo::User {
                id: peer.id,
                auth: peer.access_hash.map(PeerAuth::from_hash),
                bot: None,
                is_self: None,
            },
            PeerIdKind::Chat => PeerInfo::Chat { id: peer.id },
            PeerIdKind::Channel => PeerInfo::Channel {
                id: peer.id,
                auth: peer.access_hash.map(PeerAuth::from_hash),
                kind: Some(ChannelKind::Broadcast),
            },
        };
        guard
            .data
            .peer_infos
            .entry(info.id())
            .and_modify(|existing| {
                existing.extend_info(&info);
            })
            .or_insert(info);
    }

    /// Looks up a cached peer by explicit kind and raw ID in the session.
    pub(crate) fn cached_peer(&self, kind: PeerIdKind, id: i64) -> Option<PeerRefData> {
        let guard = self.read_state();
        let key = match kind {
            PeerIdKind::User => PeerInfo::User {
                id,
                auth: None,
                bot: None,
                is_self: None,
            }
            .id(),
            PeerIdKind::Chat => PeerInfo::Chat { id }.id(),
            PeerIdKind::Channel => PeerInfo::Channel {
                id,
                auth: None,
                kind: None,
            }
            .id(),
        };
        match guard.data.peer_infos.get(&key) {
            Some(PeerInfo::Channel {
                id,
                auth: Some(auth),
                ..
            }) => Some(PeerRefData {
                id: *id,
                kind: PeerIdKind::Channel,
                access_hash: Some(auth.hash()),
            }),
            Some(PeerInfo::Chat { id }) => Some(PeerRefData {
                id: *id,
                kind: PeerIdKind::Chat,
                access_hash: None,
            }),
            Some(PeerInfo::User {
                id,
                auth: Some(auth),
                ..
            }) => Some(PeerRefData {
                id: *id,
                kind: PeerIdKind::User,
                access_hash: Some(auth.hash()),
            }),
            _ => None,
        }
    }

    /// Looks up a cached peer (`Channel`, `Chat`, or `User`) by raw `id` in the session.
    pub(crate) fn cached_peer_by_id(&self, id: i64) -> Option<PeerRefData> {
        self.cached_peer(PeerIdKind::Channel, id)
            .or_else(|| self.cached_peer(PeerIdKind::Chat, id))
            .or_else(|| self.cached_peer(PeerIdKind::User, id))
    }

    /// Looks up a cached channel peer with a known `access_hash` in the session.
    pub(crate) fn cached_channel_peer(&self, channel_id: i64) -> Option<PeerRefData> {
        self.cached_peer(PeerIdKind::Channel, channel_id)
    }

    /// Returns a [`DcEndpointTable`] built from the session's known primary, `media_only`, and `cdn` endpoints.
    pub(crate) fn dc_endpoint_table(&self) -> DcEndpointTable {
        let guard = self.read_state();
        let mut table = DcEndpointTable::default();
        for dc in guard.data.dc_options.values() {
            if is_valid_v4(dc.ipv4) {
                table.primary_v4.insert(dc.id, SocketAddr::V4(dc.ipv4));
            } else if dc.ipv6.port() != 0
                && let Some(v4_ip) = dc.ipv6.ip().to_ipv4_mapped()
                && !v4_ip.is_unspecified()
            {
                table.primary_v4.insert(
                    dc.id,
                    SocketAddr::V4(SocketAddrV4::new(v4_ip, dc.ipv6.port())),
                );
            }
            if is_valid_v6(dc.ipv6) && dc.ipv6.ip().to_ipv4_mapped().is_none() {
                table.primary_v6.insert(dc.id, SocketAddr::V6(dc.ipv6));
            }
        }
        for (&dc_id, &addr) in &guard.endpoint_overrides {
            table.primary_v4.remove(&dc_id);
            table.primary_v6.remove(&dc_id);
            let (v4, v6) = split_v4_v6(addr);
            if is_valid_v4(v4) {
                table.primary_v4.insert(dc_id, SocketAddr::V4(v4));
            }
            if is_valid_v6(v6) && v6.ip().to_ipv4_mapped().is_none() {
                table.primary_v6.insert(dc_id, SocketAddr::V6(v6));
            }
        }
        table.media_only_v4 = guard.media_only_v4.clone();
        table.media_only_v6 = guard.media_only_v6.clone();
        table.cdn_v4 = guard.cdn_v4.clone();
        table.cdn_v6 = guard.cdn_v6.clone();
        table
    }

    /// Removes unauthenticated default DC entries when an explicit endpoint override is active.
    pub fn clear_unauthed_default_endpoints(&self) {
        let mut guard = self.write_state();
        let overrides = guard.endpoint_overrides.clone();
        guard
            .data
            .dc_options
            .retain(|dc_id, dc| dc.auth_key.is_some() || overrides.contains_key(dc_id));
    }

    /// Returns true if a usable endpoint address for the selected address family (`use_ipv6`) is
    /// known for `dc_id`.
    pub(crate) fn has_dc_endpoint(&self, dc_id: i32, use_ipv6: bool) -> bool {
        let guard = self.read_state();
        let (ipv4, ipv6) = if let Some(&override_addr) = guard.endpoint_overrides.get(&dc_id) {
            split_v4_v6(override_addr)
        } else if let Some(dc) = guard.data.dc_options.get(&dc_id) {
            (dc.ipv4, dc.ipv6)
        } else {
            return false;
        };
        if use_ipv6 {
            is_valid_v6(ipv6)
        } else {
            is_valid_v4(ipv4)
        }
    }

    /// Returns whether a 256-byte `auth_key` is stored for `dc_id` without copying key material.
    pub(crate) fn has_auth_key(&self, dc_id: i32) -> bool {
        self.read_state()
            .data
            .dc_options
            .get(&dc_id)
            .is_some_and(|d| d.auth_key.is_some())
    }

    pub(crate) fn has_media_only_auth_key(&self, dc_id: i32) -> bool {
        self.read_state().media_only_auth_keys.contains_key(&dc_id)
    }

    /// Returns the stored 256-byte `auth_key` for `dc_id`, if present.
    #[cfg(test)]
    pub(crate) fn auth_key(&self, dc_id: i32) -> Option<[u8; 256]> {
        self.read_state()
            .data
            .dc_options
            .get(&dc_id)
            .and_then(|d| d.auth_key)
    }

    pub(crate) fn auth_key_snapshot(&self, dc_id: i32) -> Option<Box<Zeroizing<[u8; 256]>>> {
        self.read_state()
            .data
            .dc_options
            .get(&dc_id)
            .and_then(|d| d.auth_key)
            .map(|k| Box::new(Zeroizing::new(k)))
    }

    pub(crate) fn media_only_auth_key_snapshot(
        &self,
        dc_id: i32,
    ) -> Option<Box<Zeroizing<[u8; 256]>>> {
        self.read_state()
            .media_only_auth_keys
            .get(&dc_id)
            .copied()
            .map(|k| Box::new(Zeroizing::new(k)))
    }

    /// Zeroizes and removes `dc_id`'s primary `auth_key` only if it still equals `rejected`.
    pub(crate) fn clear_auth_key_if_matches(&self, dc_id: i32, rejected: &[u8; 256]) -> bool {
        let mut guard = self.write_state();
        if let Some(dc) = guard.data.dc_options.get_mut(&dc_id)
            && dc.auth_key.as_ref() == Some(rejected)
        {
            if let Some(ref mut key) = dc.auth_key {
                key.zeroize();
            }
            dc.auth_key = None;
            return true;
        }
        false
    }

    /// Zeroizes and removes `dc_id`'s live `media_only` `auth_key` only if it still equals `rejected`.
    pub(crate) fn clear_media_only_auth_key_if_matches(
        &self,
        dc_id: i32,
        rejected: &[u8; 256],
    ) -> bool {
        let mut guard = self.write_state();
        if guard.media_only_auth_keys.get(&dc_id) == Some(rejected) {
            if let Some(mut key) = guard.media_only_auth_keys.remove(&dc_id) {
                key.zeroize();
            }
            return true;
        }
        false
    }

    pub(crate) fn set_media_only_auth_key(&self, dc_id: i32, auth_key: [u8; 256]) {
        self.write_state()
            .media_only_auth_keys
            .insert(dc_id, auth_key);
    }

    /// Stores a 256-byte `auth_key` for `dc_id`.
    pub fn set_auth_key(&self, dc_id: i32, auth_key: [u8; 256]) {
        let mut guard = self.write_state();
        if let Some(dc) = guard.data.dc_options.get_mut(&dc_id) {
            dc.auth_key = Some(auth_key);
        } else if let Some(&addr) = guard
            .endpoint_overrides
            .get(&dc_id)
            .or_else(|| guard.media_only_v4.get(&dc_id))
            .or_else(|| guard.media_only_v6.get(&dc_id))
        {
            let (ipv4, ipv6) = split_v4_v6(addr);
            guard.data.dc_options.insert(
                dc_id,
                DcOption {
                    id: dc_id,
                    ipv4,
                    ipv6,
                    auth_key: Some(auth_key),
                },
            );
        } else {
            tracing::warn!(
                dc_id,
                "set_auth_key called before DC endpoint was registered"
            );
        }
    }

    pub(crate) fn absorb_tl_config(&self, config: &tl::types::Config) {
        self.absorb_dc_options(&extract_dc_options(config));
    }

    fn absorb_dc_options(&self, parsed: &[DcOptionInfo]) {
        let mut guard = self.write_state();
        let inner = &mut *guard;
        let mut primary_v4 = HashMap::new();
        let mut primary_v6 = HashMap::new();
        let mut cdn_v4 = HashMap::new();
        let mut cdn_v6 = HashMap::new();
        let mut media_only_v4 = HashMap::new();
        let mut media_only_v6 = HashMap::new();
        for opt in parsed.iter().filter(|opt| !opt.tcpo_only && opt.id > 0) {
            let Some(addr) = normalize_socket_addr(opt.addr) else {
                continue;
            };
            let normalized = DcOptionInfo { addr, ..*opt };
            if normalized.cdn {
                normalized.record_addr(&mut cdn_v4, &mut cdn_v6);
            } else if normalized.media_only {
                normalized.record_addr(&mut media_only_v4, &mut media_only_v6);
            } else if !inner.endpoint_overrides.contains_key(&normalized.id) {
                normalized.record_addr(&mut primary_v4, &mut primary_v6);
            }
        }
        inner.cdn_v4.extend(cdn_v4);
        inner.cdn_v6.extend(cdn_v6);
        inner.media_only_v4.extend(media_only_v4);
        inner.media_only_v6.extend(media_only_v6);
        for (dc_id, addr) in primary_v4 {
            if let SocketAddr::V4(v4) = addr {
                let entry = inner
                    .data
                    .dc_options
                    .entry(dc_id)
                    .or_insert_with(|| DcOption {
                        id: dc_id,
                        ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                        auth_key: None,
                    });
                entry.ipv4 = v4;
                sync_ipv4_mapped_fallback(entry);
            }
        }
        for (dc_id, addr) in primary_v6 {
            if let SocketAddr::V6(v6) = addr {
                let entry = inner
                    .data
                    .dc_options
                    .entry(dc_id)
                    .or_insert_with(|| DcOption {
                        id: dc_id,
                        ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                        auth_key: None,
                    });
                entry.ipv6 = v6;
            }
        }
    }

    pub(crate) fn adapter(&self) -> GrammersSessionAdapter {
        GrammersSessionAdapter {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Parses Telegram's `tl::types::Config.dc_options` into `DcOptionInfo` items.
pub(crate) fn extract_dc_options(config: &tl::types::Config) -> Vec<DcOptionInfo> {
    let mut out = Vec::new();
    for tl::enums::DcOption::Option(opt) in &config.dc_options {
        if opt.id > 0
            && let Ok(ip) = opt.ip_address.parse::<IpAddr>()
            && let Ok(port) = u16::try_from(opt.port)
            && let Some(addr) = normalize_socket_addr(SocketAddr::new(ip, port))
        {
            out.push(DcOptionInfo {
                id: opt.id,
                addr,
                media_only: opt.media_only,
                tcpo_only: opt.tcpo_only,
                cdn: opt.cdn,
                is_static: opt.r#static,
            });
        }
    }
    out
}

/// Validates a DC socket address (non-zero port, non-unspecified IP) and unwraps IPv4-mapped IPv6
/// (`::ffff:a.b.c.d`) to plain `SocketAddr::V4` so IPv4 endpoints never land in `*_v6` tables.
pub(crate) fn normalize_socket_addr(addr: SocketAddr) -> Option<SocketAddr> {
    match addr {
        SocketAddr::V4(v4) => is_valid_v4(v4).then_some(SocketAddr::V4(v4)),
        SocketAddr::V6(v6) => {
            if !is_valid_v6(v6) {
                return None;
            }
            if let Some(v4_ip) = v6.ip().to_ipv4_mapped() {
                Some(SocketAddr::V4(SocketAddrV4::new(v4_ip, v6.port())))
            } else {
                Some(SocketAddr::V6(v6))
            }
        }
    }
}

pub(super) fn is_valid_v4(addr: SocketAddrV4) -> bool {
    !addr.ip().is_unspecified() && addr.port() != 0
}

pub(super) fn is_valid_v6(addr: SocketAddrV6) -> bool {
    !addr.ip().is_unspecified()
        && addr.port() != 0
        && !addr
            .ip()
            .to_ipv4_mapped()
            .is_some_and(|v4| v4.is_unspecified())
}

pub(super) fn split_v4_v6(addr: SocketAddr) -> (SocketAddrV4, SocketAddrV6) {
    match normalize_socket_addr(addr) {
        Some(SocketAddr::V4(v4)) => (
            v4,
            SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0),
        ),
        Some(SocketAddr::V6(v6)) => (SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0), v6),
        None => (
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
            SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        ),
    }
}

/// Keeps an IPv4-only or IPv4-mapped-fallback `DcOption`'s `ipv6` synchronized with `ipv4`
/// (and normalizes a lone IPv4-mapped `ipv6` into `ipv4`) without clobbering any native IPv6 addr.
pub(super) fn sync_ipv4_mapped_fallback(dc: &mut DcOption) {
    if !is_valid_v4(dc.ipv4)
        && dc.ipv6.port() != 0
        && let Some(v4_ip) = dc.ipv6.ip().to_ipv4_mapped()
        && !v4_ip.is_unspecified()
    {
        dc.ipv4 = SocketAddrV4::new(v4_ip, dc.ipv6.port());
    }
    if is_valid_v4(dc.ipv4)
        && (dc.ipv6.ip().is_unspecified()
            || dc.ipv6.port() == 0
            || dc.ipv6.ip().to_ipv4_mapped().is_some())
    {
        dc.ipv6 = SocketAddrV6::new(dc.ipv4.ip().to_ipv6_mapped(), dc.ipv4.port(), 0, 0);
    }
}
