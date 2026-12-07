use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, RwLock};

use grammers_session::SessionData;
use grammers_session::types::{ChannelState, DcOption, PeerAuth, PeerInfo, UpdatesState};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::{
    TdlSession, TdlSessionInner, is_valid_v4, is_valid_v6, normalize_socket_addr,
    sync_ipv4_mapped_fallback,
};
use crate::types::PeerIdKind;

/// Serializable DC entry inside [`SessionSnapshot`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDcOption {
    pub id: i32,
    pub ipv4: SocketAddrV4,
    pub ipv6: SocketAddrV6,
    pub auth_key_hex: Option<String>,
}

impl fmt::Debug for SnapshotDcOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotDcOption")
            .field("id", &self.id)
            .field("ipv4", &self.ipv4)
            .field("ipv6", &self.ipv6)
            .field(
                "auth_key_hex",
                &self.auth_key_hex.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Drop for SnapshotDcOption {
    fn drop(&mut self) {
        if let Some(s) = self.auth_key_hex.take() {
            s.into_bytes().zeroize();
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

fn unpack_dual_stack_endpoints(
    packed: HashMap<i32, SocketAddr>,
) -> (HashMap<i32, SocketAddr>, HashMap<i32, SocketAddr>) {
    let mut v4 = HashMap::new();
    let mut v6 = HashMap::new();
    let mut fallback_v4 = Vec::new();
    for (dc_id, raw_addr) in packed {
        if dc_id == 0 || dc_id == i32::MIN {
            continue;
        }
        let Some(addr) = normalize_socket_addr(raw_addr) else {
            continue;
        };
        let real_dc = dc_id.abs();
        match (raw_addr, addr) {
            (_, SocketAddr::V6(_)) => {
                v6.insert(real_dc, addr);
            }
            (SocketAddr::V4(_), SocketAddr::V4(_)) if dc_id > 0 => {
                v4.insert(real_dc, addr);
            }
            (_, SocketAddr::V4(_)) => {
                fallback_v4.push((real_dc, addr));
            }
        }
    }
    for (real_dc, addr) in fallback_v4 {
        v4.entry(real_dc).or_insert(addr);
    }
    (v4, v6)
}

fn pack_dual_stack_endpoints(
    v4: &HashMap<i32, SocketAddr>,
    v6: &HashMap<i32, SocketAddr>,
) -> HashMap<i32, SocketAddr> {
    let mut packed = v4.clone();
    for (&dc_id, &v6_addr) in v6 {
        let key = if packed.contains_key(&dc_id) {
            -dc_id.saturating_abs()
        } else {
            dc_id
        };
        packed.insert(key, v6_addr);
    }
    packed
}

impl TdlSession {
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
        let mut seen_addr_dcs: HashSet<i32> = HashSet::new();
        for dc in snapshot.dc_options {
            if dc.id <= 0 {
                continue;
            }
            let auth_key = dc
                .auth_key_hex
                .as_deref()
                .and_then(crate::decode_hex_256)
                .map(|k| *k);
            let mut ipv4 = dc.ipv4;
            let mut has_v4 = is_valid_v4(ipv4);
            let mut ipv6 = dc.ipv6;
            let has_v6 = is_valid_v6(ipv6);
            if !has_v4
                && has_v6
                && let Some(v4_ip) = ipv6.ip().to_ipv4_mapped()
            {
                ipv4 = SocketAddrV4::new(v4_ip, ipv6.port());
                has_v4 = true;
            }
            if !has_v4 {
                ipv4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
            }
            if !has_v6 {
                ipv6 = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
            }

            if !has_v4 && !has_v6 {
                // Key-only backup/tdata entry: preserve default DC endpoints while attaching key;
                // drop dead keyless entries that have neither valid endpoints nor an auth key.
                if let Some(key) = auth_key {
                    data.dc_options
                        .entry(dc.id)
                        .and_modify(|existing| {
                            existing.auth_key = Some(key);
                        })
                        .or_insert(DcOption {
                            id: dc.id,
                            ipv4,
                            ipv6,
                            auth_key: Some(key),
                        });
                }
                continue;
            }

            if seen_addr_dcs.insert(dc.id) {
                // First explicit address for `dc.id` replaces any `SessionData::default()` address
                // so single-stack custom/IPv6-only DCs in `1..=5` never splice production IPs.
                let mut next = DcOption {
                    id: dc.id,
                    ipv4,
                    ipv6,
                    auth_key: auth_key
                        .or_else(|| data.dc_options.get(&dc.id).and_then(|prev| prev.auth_key)),
                };
                sync_ipv4_mapped_fallback(&mut next);
                data.dc_options.insert(dc.id, next);
            } else {
                let entry = data.dc_options.entry(dc.id).or_insert(DcOption {
                    id: dc.id,
                    ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                    ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                    auth_key: None,
                });
                if has_v4 {
                    entry.ipv4 = ipv4;
                }
                if has_v6 && ipv6.ip().to_ipv4_mapped().is_none() {
                    entry.ipv6 = ipv6;
                }
                if auth_key.is_some() {
                    entry.auth_key = auth_key;
                }
                sync_ipv4_mapped_fallback(entry);
            }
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

        let (media_only_v4, media_only_v6) =
            unpack_dual_stack_endpoints(snapshot.media_only_endpoints);
        let (cdn_v4, cdn_v6) = unpack_dual_stack_endpoints(snapshot.cdn_endpoints);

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
        let guard = self.read_state();
        let mut dc_options: Vec<SnapshotDcOption> = guard
            .data
            .dc_options
            .values()
            .map(|dc| SnapshotDcOption {
                id: dc.id,
                ipv4: dc.ipv4,
                ipv6: dc.ipv6,
                auth_key_hex: dc.auth_key.as_ref().map(|k| crate::encode_hex_lower(k)),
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

        SessionSnapshot {
            home_dc: guard.data.home_dc,
            dc_options,
            updates_state,
            peers,
            media_only_endpoints: pack_dual_stack_endpoints(
                &guard.media_only_v4,
                &guard.media_only_v6,
            ),
            cdn_endpoints: pack_dual_stack_endpoints(&guard.cdn_v4, &guard.cdn_v6),
        }
    }
}
