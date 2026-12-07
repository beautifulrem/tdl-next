use std::collections::HashMap;
use std::fmt;
use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, RwLock};

use grammers_session::SessionData;
use grammers_session::types::{ChannelState, DcOption, PeerAuth, PeerInfo, UpdatesState};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::{TdlSession, TdlSessionInner};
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
    for (dc_id, addr) in packed {
        let real_dc = dc_id.saturating_abs();
        if addr.is_ipv6() {
            v6.insert(real_dc, addr);
        } else {
            v4.insert(real_dc, addr);
        }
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
        for dc in snapshot.dc_options {
            let auth_key = dc
                .auth_key_hex
                .as_deref()
                .and_then(crate::decode_hex_256)
                .map(|k| *k);
            let has_v4 = !dc.ipv4.ip().is_unspecified() && dc.ipv4.port() != 0;
            let has_v6 = !dc.ipv6.ip().is_unspecified() && dc.ipv6.port() != 0;
            data.dc_options
                .entry(dc.id)
                .and_modify(|existing| {
                    if has_v4 {
                        existing.ipv4 = dc.ipv4;
                        if !has_v6
                            && (existing.ipv6.ip().is_unspecified()
                                || existing.ipv6.ip().to_ipv4_mapped().is_some())
                        {
                            existing.ipv6 = SocketAddrV6::new(
                                dc.ipv4.ip().to_ipv6_mapped(),
                                dc.ipv4.port(),
                                0,
                                0,
                            );
                        }
                    }
                    if has_v6 {
                        existing.ipv6 = dc.ipv6;
                    }
                    if auth_key.is_some() {
                        existing.auth_key = auth_key;
                    }
                })
                .or_insert_with(|| DcOption {
                    id: dc.id,
                    ipv4: dc.ipv4,
                    ipv6: if has_v4 && !has_v6 {
                        SocketAddrV6::new(dc.ipv4.ip().to_ipv6_mapped(), dc.ipv4.port(), 0, 0)
                    } else {
                        dc.ipv6
                    },
                    auth_key,
                });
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
