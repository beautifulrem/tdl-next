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
mod tests {
    use super::*;
    use crate::types::{PeerIdKind, PeerRefData};

    #[tokio::test]
    async fn invalid_peer_ids_cannot_alias_valid_session_entries() {
        let session = TdlSession::new(2);
        let channel = PeerRefData {
            id: 7201,
            kind: PeerIdKind::Channel,
            access_hash: Some(721),
        };
        session.seed_peer(channel.clone());
        let alias = 1_000_000_007_201;
        assert_eq!(session.cached_peer(PeerIdKind::Chat, alias), None);
        for (kind, id) in [
            (PeerIdKind::User, -1_000_000_007_201),
            (PeerIdKind::Chat, alias),
            (PeerIdKind::Chat, i64::MIN),
            (PeerIdKind::Channel, i64::MAX),
            (PeerIdKind::Channel, 0),
        ] {
            session.seed_peer(PeerRefData {
                kind,
                id,
                access_hash: Some(5),
            });
            assert!(session.cached_peer(kind, id).is_none());
        }
        session
            .adapter()
            .cache_peer(PeerInfo::Chat { id: alias })
            .await
            .expect("ignore bad ID");
        let mut snapshot = session.export_snapshot();
        assert_eq!(snapshot.peers.len(), 1);
        snapshot.peers.push(crate::session::SnapshotPeer {
            id: alias,
            kind: PeerIdKind::Chat,
            access_hash: None,
            bot: None,
            is_self: None,
        });
        let restored = TdlSession::from_snapshot(snapshot);
        assert_eq!(
            restored.cached_peer(PeerIdKind::Channel, 7201),
            Some(channel)
        );
        assert_eq!(restored.cached_peer(PeerIdKind::Chat, alias), None);
        assert_eq!(restored.export_snapshot().peers.len(), 1);
    }

    #[test]
    fn snapshot_roundtrip_preserves_keys_and_media_endpoints() {
        let session = TdlSession::new(2);
        let key = [0x42u8; 256];
        let primary: SocketAddr = "127.0.0.1:10001".parse().expect("primary addr");
        let media: SocketAddr = "127.0.0.1:10002".parse().expect("media addr");
        session.set_dc_endpoint(2, primary, Some(key), false, false);
        session.set_dc_endpoint(2, media, None, true, false);

        let snap = session.export_snapshot();
        let restored = TdlSession::from_snapshot(snap);
        assert_eq!(restored.home_dc_id(), 2);
        assert_eq!(restored.auth_key(2), Some(key));
        let table = restored.dc_endpoint_table();
        assert_eq!(table.preferred_media_addr(2, false), Some((media, true)));

        // Dual-stack v4 + v6 media_only and cdn endpoints both survive snapshot roundtrip.
        let media_v6: SocketAddr = "[2001:db8::2]:443".parse().expect("media v6");
        let cdn_v4: SocketAddr = "127.0.0.1:10203".parse().expect("cdn v4");
        let cdn_v6: SocketAddr = "[2001:db8::203]:443".parse().expect("cdn v6");
        session.set_dc_endpoint(2, media_v6, None, true, false);
        session.set_dc_endpoint(203, cdn_v4, None, false, true);
        session.set_dc_endpoint(203, cdn_v6, None, false, true);

        let dual_snap = session.export_snapshot();
        let dual_restored = TdlSession::from_snapshot(dual_snap);
        let dual_table = dual_restored.dc_endpoint_table();
        assert_eq!(
            dual_table.preferred_media_addr(2, false),
            Some((media, true))
        );
        assert_eq!(
            dual_table.preferred_media_addr(2, true),
            Some((media_v6, true))
        );
        assert_eq!(dual_table.cdn_addr(203, false), Some(cdn_v4));
        assert_eq!(dual_table.cdn_addr(203, true), Some(cdn_v6));

        // Non-default IPv4-only DC restored via from_snapshot synthesizes IPv4-mapped IPv6 so
        // use_ipv6=true has a valid endpoint, while an IPv6-only DC reports false for use_ipv6=false.
        let mut custom_snap = dual_restored.export_snapshot();
        custom_snap.dc_options.push(crate::SnapshotDcOption {
            id: 6,
            ipv4: "198.51.100.6:443".parse().expect("v4"),
            ipv6: "[::]:0".parse().expect("unspec v6"),
            auth_key_hex: None,
        });
        custom_snap.dc_options.push(crate::SnapshotDcOption {
            id: 7,
            ipv4: "0.0.0.0:0".parse().expect("unspec v4"),
            ipv6: "[2001:db8::7]:443".parse().expect("v6"),
            auth_key_hex: None,
        });
        let custom_restored = TdlSession::from_snapshot(custom_snap);
        assert!(custom_restored.has_dc_endpoint(6, false));
        assert!(custom_restored.has_dc_endpoint(6, true));
        assert!(!custom_restored.has_dc_endpoint(7, false));
        assert!(custom_restored.has_dc_endpoint(7, true));

        // Single-stack DC inside 1..=5 must not splice hardcoded production Telegram IPs on
        // export_snapshot -> from_snapshot roundtrip.
        let v6_only_dc2 = TdlSession::new(2);
        let v6_dc2: SocketAddr = "[2001:db8::2]:443".parse().expect("v6 dc2");
        v6_only_dc2.set_dc_endpoint(2, v6_dc2, Some([0x77; 256]), false, false);
        let restored_v6_dc2 = TdlSession::from_snapshot(v6_only_dc2.export_snapshot());
        assert!(!restored_v6_dc2.has_dc_endpoint(2, false));
        assert_eq!(
            restored_v6_dc2.dc_endpoint_table().primary_addr(2, false),
            None
        );
        assert_eq!(
            restored_v6_dc2.dc_endpoint_table().primary_addr(2, true),
            Some(v6_dc2)
        );
        assert_eq!(restored_v6_dc2.auth_key(2), Some([0x77; 256]));

        // IPv4-only SnapshotDcOption for DC 2 replaces default prod IPv6 with ::ffff:v4.
        let v4_only_dc2_snap = crate::SessionSnapshot {
            home_dc: 2,
            dc_options: vec![crate::SnapshotDcOption {
                id: 2,
                ipv4: "198.51.100.2:443".parse().expect("v4"),
                ipv6: "[::]:0".parse().expect("unspec v6"),
                auth_key_hex: None,
            }],
            updates_state: Default::default(),
            peers: Vec::new(),
            media_only_endpoints: Default::default(),
            cdn_endpoints: Default::default(),
        };
        let restored_v4_dc2 = TdlSession::from_snapshot(v4_only_dc2_snap);
        assert_eq!(
            restored_v4_dc2.dc_endpoint_table().primary_addr(2, true),
            Some("198.51.100.2:443".parse().expect("v4"))
        );

        // Lone ::ffff:v4 is normalized into ipv4 and ::ffff:0.0.0.0 is rejected.
        let mapped_snap = crate::SessionSnapshot {
            home_dc: 6,
            dc_options: vec![
                crate::SnapshotDcOption {
                    id: 6,
                    ipv4: "0.0.0.0:0".parse().expect("unspec"),
                    ipv6: "[::ffff:198.51.100.6]:443".parse().expect("mapped"),
                    auth_key_hex: None,
                },
                crate::SnapshotDcOption {
                    id: 8,
                    ipv4: "0.0.0.0:0".parse().expect("unspec"),
                    ipv6: "[::ffff:0.0.0.0]:443".parse().expect("unspec mapped"),
                    auth_key_hex: None,
                },
            ],
            updates_state: Default::default(),
            peers: Vec::new(),
            media_only_endpoints: Default::default(),
            cdn_endpoints: Default::default(),
        };
        let restored_mapped = TdlSession::from_snapshot(mapped_snap);
        assert!(restored_mapped.has_dc_endpoint(6, false));
        assert!(restored_mapped.has_dc_endpoint(6, true));
        assert_eq!(
            restored_mapped.dc_endpoint_table().primary_addr(6, true),
            Some("198.51.100.6:443".parse().expect("v4"))
        );
        assert!(!restored_mapped.has_dc_endpoint(8, false));
        assert!(!restored_mapped.has_dc_endpoint(8, true));
    }

    #[tokio::test]
    async fn media_lane_session_ignores_primary_ip_overwrite() {
        let session = TdlSession::new(1);
        let primary: SocketAddr = "127.0.0.1:20001".parse().expect("primary addr");
        let media: SocketAddr = "127.0.0.1:20002".parse().expect("media addr");
        session.set_dc_endpoint(2, primary, Some([7u8; 256]), false, false);
        session.set_dc_endpoint(2, media, None, true, false);

        let lane_sess = MediaLaneSession::new(2, media, false, &session);
        let new_key = [9u8; 256];
        lane_sess
            .set_dc_option(&DcOption {
                id: 2,
                ipv4: "149.154.167.41:443".parse().expect("ipv4"),
                ipv6: "[2001:67c:4e8:f002::a]:443".parse().expect("ipv6"),
                auth_key: Some(new_key),
            })
            .await
            .expect("set_dc_option");

        let dc2 = lane_sess
            .dc_option(2)
            .expect("dc_option result")
            .expect("dc2 option");
        assert_eq!(SocketAddr::V4(dc2.ipv4), media);
        assert_eq!(dc2.auth_key, Some(new_key));
        assert_eq!(session.auth_key(2), Some(new_key));
    }

    #[tokio::test]
    async fn set_dc_option_with_none_auth_key_preserves_existing_key() {
        let session = TdlSession::new(2);
        let key = [0x55u8; 256];
        let primary: SocketAddr = "149.154.167.50:443".parse().expect("primary");
        session.set_dc_endpoint(2, primary, Some(key), false, false);

        let adapter = session.adapter();
        adapter
            .set_dc_option(&DcOption {
                id: 2,
                ipv4: "149.154.167.51:443".parse().expect("ipv4"),
                ipv6: "[2001:67c:4e8:f002::a]:443".parse().expect("ipv6"),
                auth_key: None,
            })
            .await
            .expect("adapter set_dc_option");
        assert_eq!(session.auth_key(2), Some(key));

        let lane_sess = MediaLaneSession::new(4, primary, false, &session);
        lane_sess
            .set_dc_option(&DcOption {
                id: 2,
                ipv4: "149.154.167.52:443".parse().expect("ipv4"),
                ipv6: "[2001:67c:4e8:f002::a]:443".parse().expect("ipv6"),
                auth_key: None,
            })
            .await
            .expect("lane set_dc_option");
        assert_eq!(session.auth_key(2), Some(key));
    }

    #[test]
    fn absorb_dc_options_updates_ipv4_mapped_fallback_without_clobbering_real_ipv6() {
        let session = TdlSession::new(2);
        let old_v4: std::net::SocketAddrV4 = "149.154.167.50:443".parse().expect("old v4");
        let new_v4: std::net::SocketAddrV4 = "149.154.167.99:443".parse().expect("new v4");
        let real_v6: std::net::SocketAddrV6 = "[2001:67c:4e8:f002::a]:443".parse().expect("v6");

        // DC 9 starts with an IPv4-only config (ipv6 becomes ::ffff:old_v4).
        session.absorb_dc_options(&[super::super::DcOptionInfo {
            id: 9,
            addr: SocketAddr::V4(old_v4),
            media_only: false,
            tcpo_only: false,
            cdn: false,
            is_static: false,
        }]);
        let before = session
            .adapter()
            .dc_option(9)
            .expect("dc9 result")
            .expect("dc9 before");
        assert_eq!(before.ipv4, old_v4);
        assert_eq!(before.ipv6.ip().to_ipv4_mapped(), Some(*old_v4.ip()));

        // Rotating DC 9's IPv4 without a real IPv6 must refresh the mapped fallback too.
        session.absorb_dc_options(&[super::super::DcOptionInfo {
            id: 9,
            addr: SocketAddr::V4(new_v4),
            media_only: false,
            tcpo_only: false,
            cdn: false,
            is_static: false,
        }]);
        let after = session
            .adapter()
            .dc_option(9)
            .expect("dc9 result")
            .expect("dc9 after");
        assert_eq!(after.ipv4, new_v4);
        assert_eq!(after.ipv6.ip().to_ipv4_mapped(), Some(*new_v4.ip()));
        assert_eq!(after.ipv6.port(), new_v4.port());

        // Once DC 9 learns a genuine IPv6 address, later IPv4-only updates preserve it.
        session.absorb_dc_options(&[super::super::DcOptionInfo {
            id: 9,
            addr: SocketAddr::V6(real_v6),
            media_only: false,
            tcpo_only: false,
            cdn: false,
            is_static: false,
        }]);
        session.absorb_dc_options(&[super::super::DcOptionInfo {
            id: 9,
            addr: SocketAddr::V4(old_v4),
            media_only: false,
            tcpo_only: false,
            cdn: false,
            is_static: false,
        }]);
        let dual = session
            .adapter()
            .dc_option(9)
            .expect("dc9 result")
            .expect("dc9 dual");
        assert_eq!(dual.ipv4, old_v4);
        assert_eq!(dual.ipv6, real_v6);
    }

    #[tokio::test]
    async fn set_dc_option_refreshes_stale_ipv4_mapped_fallback() {
        let session = TdlSession::new(2);
        let old_v4: std::net::SocketAddrV4 = "198.51.100.1:443".parse().expect("old v4");
        let new_v4: std::net::SocketAddrV4 = "198.51.100.2:444".parse().expect("new v4");
        let stale_v6 =
            std::net::SocketAddrV6::new(old_v4.ip().to_ipv6_mapped(), old_v4.port(), 0, 0);

        let adapter = session.adapter();
        adapter
            .set_dc_option(&DcOption {
                id: 6,
                ipv4: new_v4,
                ipv6: stale_v6,
                auth_key: None,
            })
            .await
            .expect("set_dc_option");
        let stored = adapter.dc_option(6).expect("ok").expect("dc6");
        assert_eq!(stored.ipv4, new_v4);
        assert_eq!(stored.ipv6.ip().to_ipv4_mapped(), Some(*new_v4.ip()));
        assert_eq!(stored.ipv6.port(), new_v4.port());
    }

    #[test]
    fn absorb_dc_options_refreshes_non_static_media_only_and_cdn_endpoints() {
        let session = TdlSession::new(2);
        let old_media: SocketAddr = "149.154.167.92:443".parse().expect("old media");
        let new_media: SocketAddr = "149.154.167.93:443".parse().expect("new media");
        let old_cdn: SocketAddr = "91.108.56.100:443".parse().expect("old cdn");
        let new_cdn: SocketAddr = "91.108.56.101:443".parse().expect("new cdn");

        session.absorb_dc_options(&[
            super::super::DcOptionInfo {
                id: 4,
                addr: old_media,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            super::super::DcOptionInfo {
                id: 203,
                addr: old_cdn,
                media_only: false,
                tcpo_only: false,
                cdn: true,
                is_static: false,
            },
        ]);
        session.absorb_dc_options(&[
            super::super::DcOptionInfo {
                id: 4,
                addr: new_media,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            super::super::DcOptionInfo {
                id: 203,
                addr: new_cdn,
                media_only: false,
                tcpo_only: false,
                cdn: true,
                is_static: false,
            },
        ]);
        let table = session.dc_endpoint_table();
        assert_eq!(
            table.preferred_media_addr(4, false),
            Some((new_media, true))
        );
        assert_eq!(table.cdn_addr(203, false), Some(new_cdn));
    }

    #[test]
    fn normalizes_ipv4_mapped_and_rejects_invalid_dc_endpoints_everywhere() {
        let session = TdlSession::new(2);
        let real_v6: SocketAddr = "[2001:db8::7]:443".parse().expect("real v6");
        let mapped_primary: SocketAddr = "[::ffff:198.51.100.6]:443".parse().expect("mapped p");
        let plain_primary: SocketAddr = "198.51.100.6:443".parse().expect("plain p");
        let mapped_dual: SocketAddr = "[::ffff:198.51.100.7]:443".parse().expect("mapped d");
        let plain_dual: SocketAddr = "198.51.100.7:443".parse().expect("plain d");
        let mapped_media: SocketAddr = "[::ffff:198.51.100.8]:443".parse().expect("mapped m");
        let plain_media: SocketAddr = "198.51.100.8:443".parse().expect("plain m");
        let mapped_cdn: SocketAddr = "[::ffff:198.51.100.9]:443".parse().expect("mapped c");
        let plain_cdn: SocketAddr = "198.51.100.9:443".parse().expect("plain c");

        // Seed native IPv6 on DC 7 first; a subsequent mapped IPv4 must update ipv4, not clobber native ipv6.
        session.absorb_dc_options(&[super::super::DcOptionInfo {
            id: 7,
            addr: real_v6,
            media_only: false,
            tcpo_only: false,
            cdn: false,
            is_static: true,
        }]);
        session.absorb_dc_options(&[
            super::super::DcOptionInfo {
                id: 6,
                addr: mapped_primary,
                media_only: false,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            super::super::DcOptionInfo {
                id: 7,
                addr: mapped_dual,
                media_only: false,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            super::super::DcOptionInfo {
                id: 6,
                addr: mapped_media,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: false,
            },
            super::super::DcOptionInfo {
                id: 204,
                addr: mapped_cdn,
                media_only: false,
                tcpo_only: false,
                cdn: true,
                is_static: false,
            },
            // Invalid port-0/unspecified options must be ignored.
            super::super::DcOptionInfo {
                id: 6,
                addr: "0.0.0.0:0".parse().expect("zero v4"),
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: true,
            },
        ]);

        assert!(session.has_dc_endpoint(6, false));
        let table = session.dc_endpoint_table();
        assert_eq!(table.primary_addr(6, false), Some(plain_primary));
        assert!(!table.primary_v6.contains_key(&6));
        assert_eq!(table.primary_addr(7, false), Some(plain_dual));
        assert_eq!(table.primary_addr(7, true), Some(real_v6));
        assert_eq!(
            table.preferred_media_addr(6, false),
            Some((plain_media, true))
        );
        assert!(!table.media_only_v6.contains_key(&6));
        assert_eq!(table.cdn_addr(204, false), Some(plain_cdn));
        assert!(!table.cdn_v6.contains_key(&204));

        // Direct set_dc_endpoint rejects invalid media_only/cdn addrs and unwraps mapped IPv6.
        session.set_dc_endpoint(4, "0.0.0.0:0".parse().expect("zero"), None, true, false);
        session.set_dc_endpoint(4, "[::]:0".parse().expect("zero6"), None, true, false);
        session.set_dc_endpoint(
            205,
            "[::ffff:0.0.0.0]:443".parse().expect("z"),
            None,
            false,
            true,
        );
        session.set_dc_endpoint(205, mapped_cdn, None, false, true);
        let t2 = session.dc_endpoint_table();
        assert!(!t2.media_only_v4.contains_key(&4));
        assert!(!t2.media_only_v6.contains_key(&4));
        assert_eq!(t2.cdn_addr(205, false), Some(plain_cdn));
        assert!(!t2.cdn_v6.contains_key(&205));

        // Snapshot deserialization drops invalid media_only/cdn entries and prefers direct V4 over mapped V6.
        let mut snap = session.export_snapshot();
        snap.media_only_endpoints
            .insert(2, "0.0.0.0:0".parse().expect("zero"));
        snap.media_only_endpoints
            .insert(-2, "[::]:0".parse().expect("zero6"));
        let direct_v4: SocketAddr = "198.51.100.20:443".parse().expect("direct v4");
        snap.media_only_endpoints.insert(8, direct_v4);
        snap.media_only_endpoints
            .insert(-8, "[::ffff:198.51.100.21]:443".parse().expect("mapped v4"));
        snap.cdn_endpoints.insert(
            206,
            "[::ffff:198.51.100.22]:443".parse().expect("mapped cdn"),
        );
        let restored = TdlSession::from_snapshot(snap);
        let t3 = restored.dc_endpoint_table();
        assert!(!t3.media_only_v4.contains_key(&2));
        assert!(!t3.media_only_v6.contains_key(&2));
        assert_eq!(t3.preferred_media_addr(8, false), Some((direct_v4, true)));
        assert!(!t3.media_only_v6.contains_key(&8));
        assert_eq!(
            t3.cdn_addr(206, false),
            Some("198.51.100.22:443".parse().expect("plain cdn 206"))
        );
        assert!(!t3.cdn_v6.contains_key(&206));
    }

    #[tokio::test]
    async fn rejects_invalid_primary_endpoints_and_non_positive_dc_ids() {
        let session = TdlSession::new(2);
        let valid_v4: SocketAddr = "198.51.100.42:443".parse().expect("valid v4");
        let orig_key = [0x11u8; 256];
        let updated_key = [0x22u8; 256];
        session.set_dc_endpoint(2, valid_v4, Some(orig_key), false, false);

        // Invalid primary addresses must not clobber valid endpoints or install bad overrides,
        // while still allowing an optional auth_key update on an existing entry.
        for bad in [
            "0.0.0.0:0",
            "0.0.0.0:443",
            "127.0.0.1:0",
            "[::]:0",
            "[::]:443",
            "[::ffff:0.0.0.0]:443",
        ] {
            let addr: SocketAddr = bad.parse().expect("bad addr");
            session.set_dc_endpoint(2, addr, None, false, false);
            assert_eq!(
                session.dc_endpoint_table().primary_addr(2, false),
                Some(valid_v4)
            );
            let (s4, s6) = split_v4_v6(addr);
            assert!(!super::super::is_valid_v4(s4) && !super::super::is_valid_v6(s6));
        }
        session.set_dc_endpoint(
            2,
            "0.0.0.0:0".parse().expect("z"),
            Some(updated_key),
            false,
            false,
        );
        assert_eq!(session.auth_key(2), Some(updated_key));
        assert_eq!(
            session.dc_endpoint_table().primary_addr(2, false),
            Some(valid_v4)
        );

        // Non-positive DC IDs must be ignored across set_dc_endpoint, absorb_dc_options,
        // set_dc_option, and snapshot unpacking (no -dc_id collision or i32::MIN aliasing).
        for bad_dc in [0, -2, i32::MIN] {
            session.set_dc_endpoint(bad_dc, valid_v4, Some(orig_key), false, false);
            session.set_dc_endpoint(bad_dc, valid_v4, None, true, false);
            session.set_dc_endpoint(bad_dc, valid_v4, None, false, true);
            session.absorb_dc_options(&[super::super::DcOptionInfo {
                id: bad_dc,
                addr: valid_v4,
                media_only: true,
                tcpo_only: false,
                cdn: false,
                is_static: true,
            }]);
            session
                .adapter()
                .set_dc_option(&DcOption {
                    id: bad_dc,
                    ipv4: "198.51.100.99:443".parse().expect("v4"),
                    ipv6: "[::]:0".parse().expect("v6"),
                    auth_key: None,
                })
                .await
                .expect("set_dc_option");
        }
        let t = session.dc_endpoint_table();
        assert!(!t.primary_v4.contains_key(&0) && !t.primary_v4.contains_key(&-2));
        assert!(!t.media_only_v4.contains_key(&0) && !t.media_only_v4.contains_key(&-2));
        assert!(!t.cdn_v4.contains_key(&0) && !t.cdn_v4.contains_key(&-2));

        let mut snap = session.export_snapshot();
        let good_media: SocketAddr = "198.51.100.50:443".parse().expect("good media");
        let neg_media: SocketAddr = "198.51.100.51:443".parse().expect("neg media");
        snap.media_only_endpoints.insert(2, good_media);
        snap.media_only_endpoints.insert(-2, neg_media);
        snap.media_only_endpoints.insert(0, neg_media);
        snap.media_only_endpoints.insert(i32::MIN, neg_media);
        let restored = TdlSession::from_snapshot(snap);
        let t2 = restored.dc_endpoint_table();
        assert_eq!(t2.preferred_media_addr(2, false), Some((good_media, true)));
        assert!(!t2.media_only_v4.contains_key(&0));
        assert!(!t2.media_only_v4.contains_key(&i32::MAX));

        // GrammersBackend::connect must fail closed on invalid endpoint_override without mutating session.
        let cfg_bad_dc = crate::BackendConfig {
            endpoint_override: Some((0, valid_v4)),
            ..crate::BackendConfig::default()
        };
        let err = crate::GrammersBackend::connect(Arc::new(TdlSession::new(2)), cfg_bad_dc)
            .await
            .expect_err("dc_id=0 override must fail closed");
        assert!(
            matches!(err, crate::ProtocolError::InvalidInput(_)),
            "got {err:?}"
        );

        let cfg_bad_addr = crate::BackendConfig {
            endpoint_override: Some((2, "0.0.0.0:0".parse().expect("zero"))),
            ..crate::BackendConfig::default()
        };
        let err = crate::GrammersBackend::connect(Arc::new(TdlSession::new(2)), cfg_bad_addr)
            .await
            .expect_err("0.0.0.0:0 override must fail closed");
        assert!(
            matches!(err, crate::ProtocolError::InvalidInput(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn set_dc_option_and_from_snapshot_reject_invalid_and_keyless_empty_entries() {
        let session = TdlSession::new(2);
        let adapter = session.adapter();
        let valid_v4: std::net::SocketAddrV4 = "198.51.100.10:443".parse().expect("v4");
        let valid_v6: std::net::SocketAddrV6 = "[2001:db8::10]:443".parse().expect("v6");
        let key = [0x33u8; 256];
        adapter
            .set_dc_option(&DcOption {
                id: 10,
                ipv4: valid_v4,
                ipv6: valid_v6,
                auth_key: Some(key),
            })
            .await
            .expect("seed dual-stack dc10");

        // Invalid IPv4 / IPv6 from update_config must not clobber existing valid dual-stack endpoints.
        adapter
            .set_dc_option(&DcOption {
                id: 10,
                ipv4: "0.0.0.0:443".parse().expect("bad v4"),
                ipv6: "[::ffff:0.0.0.0]:443".parse().expect("bad v6"),
                auth_key: None,
            })
            .await
            .expect("invalid update");
        let dc10 = adapter.dc_option(10).expect("ok").expect("dc10");
        assert_eq!(dc10.ipv4, valid_v4);
        assert_eq!(dc10.ipv6, valid_v6);
        assert_eq!(dc10.auth_key, Some(key));

        // Keyless all-invalid DcOption for an unknown DC must not insert a dead 0.0.0.0:0 entry.
        adapter
            .set_dc_option(&DcOption {
                id: 11,
                ipv4: "127.0.0.1:0".parse().expect("port 0"),
                ipv6: "[::]:443".parse().expect("unspec v6"),
                auth_key: None,
            })
            .await
            .expect("keyless invalid dc11");
        assert!(adapter.dc_option(11).expect("ok").is_none());

        // Same invariant through MediaLaneSession::set_dc_option for non-pinned DCs.
        let lane = MediaLaneSession::new(2, SocketAddr::V4(valid_v4), false, &session);
        lane.set_dc_option(&DcOption {
            id: 12,
            ipv4: "0.0.0.0:0".parse().expect("zero v4"),
            ipv6: "[::]:0".parse().expect("zero v6"),
            auth_key: None,
        })
        .await
        .expect("lane keyless invalid dc12");
        assert!(adapter.dc_option(12).expect("ok").is_none());

        // Snapshot with a keyless invalid non-default DC must not leave a dead dc_option entry.
        let mut snap = session.export_snapshot();
        snap.dc_options.push(super::super::SnapshotDcOption {
            id: 13,
            ipv4: "0.0.0.0:0".parse().expect("zero v4"),
            ipv6: "[::ffff:0.0.0.0]:443".parse().expect("mapped zero"),
            auth_key_hex: None,
        });
        let restored = TdlSession::from_snapshot(snap);
        assert!(restored.adapter().dc_option(13).expect("ok").is_none());
    }
}
