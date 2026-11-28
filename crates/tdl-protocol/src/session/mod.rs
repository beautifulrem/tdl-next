mod adapters;

pub(crate) use adapters::{GrammersSessionAdapter, MediaLaneSession};

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, RwLock};

use grammers_session::SessionData;
use grammers_session::types::{
    ChannelKind, ChannelState, DcOption, PeerAuth, PeerInfo, UpdatesState,
};
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};

use crate::types::{DcEndpointTable, DcOptionInfo, PeerIdKind, PeerRefData};

/// Serializable DC entry inside [`SessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDcOption {
    pub id: i32,
    pub ipv4: SocketAddrV4,
    pub ipv6: SocketAddrV6,
    pub auth_key_hex: Option<String>,
}

impl Drop for SnapshotDcOption {
    fn drop(&mut self) {
        if let Some(s) = self.auth_key_hex.take() {
            let mut bytes = s.into_bytes();
            bytes.fill(0);
            std::hint::black_box(bytes.as_mut_slice());
        }
    }
}

/// Serializable channel update state inside [`SessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotChannelState {
    pub id: i64,
    pub pts: i32,
}

/// Serializable updates state inside [`SessionSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotUpdatesState {
    pub pts: i32,
    pub qts: i32,
    pub date: i32,
    pub seq: i32,
    pub channels: Vec<SnapshotChannelState>,
}

/// Serializable cached peer inside [`SessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPeer {
    pub id: i64,
    pub kind: PeerIdKind,
    pub access_hash: Option<i64>,
    pub bot: Option<bool>,
    pub is_self: Option<bool>,
}

/// Pure-domain serializable session snapshot for persistence (`tdl-storage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub home_dc: i32,
    pub dc_options: Vec<SnapshotDcOption>,
    pub updates_state: SnapshotUpdatesState,
    pub peers: Vec<SnapshotPeer>,
    pub media_only_endpoints: HashMap<i32, SocketAddr>,
    pub cdn_endpoints: HashMap<i32, SocketAddr>,
}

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
            key.fill(0);
            std::hint::black_box(key.as_mut_slice());
        }
        for dc in self.data.dc_options.values_mut() {
            if let Some(ref mut key) = dc.auth_key {
                key.fill(0);
                std::hint::black_box(key.as_mut_slice());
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

    /// Reconstructs a [`TdlSession`] from a persisted [`SessionSnapshot`].
    pub fn from_snapshot(snapshot: SessionSnapshot) -> Self {
        let mut data = SessionData {
            home_dc: snapshot.home_dc,
            updates_state: UpdatesState {
                pts: snapshot.updates_state.pts,
                qts: snapshot.updates_state.qts,
                date: snapshot.updates_state.date,
                seq: snapshot.updates_state.seq,
                channels: snapshot
                    .updates_state
                    .channels
                    .into_iter()
                    .map(|c| ChannelState {
                        id: c.id,
                        pts: c.pts,
                    })
                    .collect(),
            },
            ..SessionData::default()
        };
        for dc in snapshot.dc_options {
            let auth_key = dc.auth_key_hex.as_deref().and_then(decode_hex_256);
            data.dc_options.insert(
                dc.id,
                DcOption {
                    id: dc.id,
                    ipv4: dc.ipv4,
                    ipv6: dc.ipv6,
                    auth_key,
                },
            );
        }
        for p in snapshot.peers {
            let info = match p.kind {
                PeerIdKind::User => PeerInfo::User {
                    id: p.id,
                    auth: p.access_hash.map(PeerAuth::from_hash),
                    bot: p.bot,
                    is_self: p.is_self,
                },
                PeerIdKind::Chat => PeerInfo::Chat { id: p.id },
                PeerIdKind::Channel => PeerInfo::Channel {
                    id: p.id,
                    auth: p.access_hash.map(PeerAuth::from_hash),
                    kind: None,
                },
            };
            data.peer_infos.insert(info.id(), info);
        }

        let mut media_only_v4 = HashMap::new();
        let mut media_only_v6 = HashMap::new();
        for (dc_id, addr) in snapshot.media_only_endpoints {
            let real_dc = dc_id.saturating_abs();
            if addr.is_ipv6() {
                media_only_v6.insert(real_dc, addr);
            } else {
                media_only_v4.insert(real_dc, addr);
            }
        }
        let mut cdn_v4 = HashMap::new();
        let mut cdn_v6 = HashMap::new();
        for (dc_id, addr) in snapshot.cdn_endpoints {
            let real_dc = dc_id.saturating_abs();
            if addr.is_ipv6() {
                cdn_v6.insert(real_dc, addr);
            } else {
                cdn_v4.insert(real_dc, addr);
            }
        }

        Self {
            inner: Arc::new(RwLock::new(TdlSessionInner {
                data,
                media_only_v4,
                media_only_v6,
                media_only_auth_keys: HashMap::new(),
                cdn_v4,
                cdn_v6,
                endpoint_overrides: HashMap::new(),
            })),
        }
    }

    /// Exports a serializable snapshot of the current session state.
    pub fn export_snapshot(&self) -> SessionSnapshot {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut dc_options: Vec<SnapshotDcOption> = guard
            .data
            .dc_options
            .values()
            .map(|dc| SnapshotDcOption {
                id: dc.id,
                ipv4: dc.ipv4,
                ipv6: dc.ipv6,
                auth_key_hex: dc.auth_key.as_ref().map(encode_hex_256),
            })
            .collect();
        dc_options.sort_by_key(|d| d.id);

        let updates_state = SnapshotUpdatesState {
            pts: guard.data.updates_state.pts,
            qts: guard.data.updates_state.qts,
            date: guard.data.updates_state.date,
            seq: guard.data.updates_state.seq,
            channels: guard
                .data
                .updates_state
                .channels
                .iter()
                .map(|c| SnapshotChannelState {
                    id: c.id,
                    pts: c.pts,
                })
                .collect(),
        };

        let peers = guard
            .data
            .peer_infos
            .values()
            .map(|p| match p {
                PeerInfo::User {
                    id,
                    auth,
                    bot,
                    is_self,
                } => SnapshotPeer {
                    id: *id,
                    kind: PeerIdKind::User,
                    access_hash: auth.map(PeerAuth::hash),
                    bot: *bot,
                    is_self: *is_self,
                },
                PeerInfo::Chat { id } => SnapshotPeer {
                    id: *id,
                    kind: PeerIdKind::Chat,
                    access_hash: None,
                    bot: None,
                    is_self: None,
                },
                PeerInfo::Channel { id, auth, .. } => SnapshotPeer {
                    id: *id,
                    kind: PeerIdKind::Channel,
                    access_hash: auth.map(PeerAuth::hash),
                    bot: None,
                    is_self: None,
                },
            })
            .collect();

        let mut media_only_endpoints = guard.media_only_v4.clone();
        for (&dc_id, &v6_addr) in &guard.media_only_v6 {
            if media_only_endpoints.contains_key(&dc_id) {
                media_only_endpoints.insert(-dc_id.saturating_abs(), v6_addr);
            } else {
                media_only_endpoints.insert(dc_id, v6_addr);
            }
        }
        let mut cdn_endpoints = guard.cdn_v4.clone();
        for (&dc_id, &v6_addr) in &guard.cdn_v6 {
            if cdn_endpoints.contains_key(&dc_id) {
                cdn_endpoints.insert(-dc_id.saturating_abs(), v6_addr);
            } else {
                cdn_endpoints.insert(dc_id, v6_addr);
            }
        }

        SessionSnapshot {
            home_dc: guard.data.home_dc,
            dc_options,
            updates_state,
            peers,
            media_only_endpoints,
            cdn_endpoints,
        }
    }

    /// Returns the home datacenter ID.
    pub fn home_dc_id(&self) -> i32 {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .data
            .home_dc
    }

    /// Updates the home datacenter ID.
    pub fn set_home_dc_id(&self, dc_id: i32) {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .data
            .home_dc = dc_id;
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
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cdn {
            if addr.is_ipv6() {
                guard.cdn_v6.insert(dc_id, addr);
            } else {
                guard.cdn_v4.insert(dc_id, addr);
            }
            return;
        }
        if media_only {
            if addr.is_ipv6() {
                guard.media_only_v6.insert(dc_id, addr);
            } else {
                guard.media_only_v4.insert(dc_id, addr);
            }
            return;
        }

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
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    pub fn cached_peer(&self, kind: PeerIdKind, id: i64) -> Option<PeerRefData> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    pub fn cached_peer_by_id(&self, id: i64) -> Option<PeerRefData> {
        self.cached_peer(PeerIdKind::Channel, id)
            .or_else(|| self.cached_peer(PeerIdKind::Chat, id))
            .or_else(|| self.cached_peer(PeerIdKind::User, id))
    }

    /// Looks up a cached channel peer with a known `access_hash` in the session.
    pub fn cached_channel_peer(&self, channel_id: i64) -> Option<PeerRefData> {
        self.cached_peer(PeerIdKind::Channel, channel_id)
    }

    /// Returns a [`DcEndpointTable`] built from the session's known primary, `media_only`, and `cdn` endpoints.
    pub fn dc_endpoint_table(&self) -> DcEndpointTable {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut table = DcEndpointTable::default();
        for dc in guard.data.dc_options.values() {
            if !dc.ipv4.ip().is_unspecified() && dc.ipv4.port() != 0 {
                table.primary_v4.insert(dc.id, SocketAddr::V4(dc.ipv4));
            }
            if !dc.ipv6.ip().is_unspecified() && dc.ipv6.port() != 0 {
                table.primary_v6.insert(dc.id, SocketAddr::V6(dc.ipv6));
            }
        }
        for (&dc_id, &addr) in &guard.endpoint_overrides {
            if addr.is_ipv6() {
                table.primary_v6.insert(dc_id, addr);
            } else {
                table.primary_v4.insert(dc_id, addr);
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
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let overrides = guard.endpoint_overrides.clone();
        guard
            .data
            .dc_options
            .retain(|dc_id, dc| dc.auth_key.is_some() || overrides.contains_key(dc_id));
    }

    /// Returns true if an endpoint address is known for `dc_id`.
    pub fn has_dc_endpoint(&self, dc_id: i32) -> bool {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.endpoint_overrides.contains_key(&dc_id) {
            return true;
        }
        guard.data.dc_options.get(&dc_id).is_some_and(|dc| {
            (!dc.ipv4.ip().is_unspecified() && dc.ipv4.port() != 0)
                || (!dc.ipv6.ip().is_unspecified() && dc.ipv6.port() != 0)
        })
    }

    /// Returns the stored 256-byte `auth_key` for `dc_id`, if present.
    pub fn auth_key(&self, dc_id: i32) -> Option<[u8; 256]> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .data
            .dc_options
            .get(&dc_id)
            .and_then(|d| d.auth_key)
    }

    pub(crate) fn media_only_auth_key(&self, dc_id: i32) -> Option<[u8; 256]> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .media_only_auth_keys
            .get(&dc_id)
            .copied()
    }

    pub(crate) fn set_media_only_auth_key(&self, dc_id: i32, auth_key: [u8; 256]) {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .media_only_auth_keys
            .insert(dc_id, auth_key);
    }

    /// Stores a 256-byte `auth_key` for `dc_id`.
    pub fn set_auth_key(&self, dc_id: i32, auth_key: [u8; 256]) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(dc) = guard.data.dc_options.get_mut(&dc_id) {
            dc.auth_key = Some(auth_key);
        } else if let Some(&addr) = guard.endpoint_overrides.get(&dc_id) {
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
        } else if let Some(&addr) = guard
            .media_only_v4
            .get(&dc_id)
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
        let parsed = extract_dc_options(config);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for opt in parsed {
            if opt.tcpo_only {
                continue;
            }
            if opt.cdn {
                let target = if opt.addr.is_ipv6() {
                    &mut guard.cdn_v6
                } else {
                    &mut guard.cdn_v4
                };
                if opt.is_static {
                    target.insert(opt.id, opt.addr);
                } else {
                    target.entry(opt.id).or_insert(opt.addr);
                }
            } else if opt.media_only {
                let target = if opt.addr.is_ipv6() {
                    &mut guard.media_only_v6
                } else {
                    &mut guard.media_only_v4
                };
                if opt.is_static {
                    target.insert(opt.id, opt.addr);
                } else {
                    target.entry(opt.id).or_insert(opt.addr);
                }
            } else if !guard.endpoint_overrides.contains_key(&opt.id) {
                let entry = guard
                    .data
                    .dc_options
                    .entry(opt.id)
                    .or_insert_with(|| DcOption {
                        id: opt.id,
                        ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                        auth_key: None,
                    });
                match opt.addr {
                    SocketAddr::V4(v4) => {
                        entry.ipv4 = v4;
                        if entry.ipv6.ip().is_unspecified() {
                            entry.ipv6 =
                                SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0);
                        }
                    }
                    SocketAddr::V6(v6) => {
                        entry.ipv6 = v6;
                    }
                }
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
        if let Ok(ip) = opt.ip_address.parse::<IpAddr>()
            && let Ok(port) = u16::try_from(opt.port)
        {
            out.push(DcOptionInfo {
                id: opt.id,
                addr: SocketAddr::new(ip, port),
                media_only: opt.media_only,
                tcpo_only: opt.tcpo_only,
                cdn: opt.cdn,
                is_static: opt.r#static,
            });
        }
    }
    out
}

pub(super) fn split_v4_v6(addr: SocketAddr) -> (SocketAddrV4, SocketAddrV6) {
    match addr {
        SocketAddr::V4(v4) => (
            v4,
            SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0),
        ),
        SocketAddr::V6(v6) => (SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0), v6),
    }
}

fn encode_hex_256(bytes: &[u8; 256]) -> String {
    let mut s = String::with_capacity(512);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode_hex_256(hex: &str) -> Option<[u8; 256]> {
    if hex.len() != 512 {
        return None;
    }
    let mut out = [0u8; 256];
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = &hex[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}
