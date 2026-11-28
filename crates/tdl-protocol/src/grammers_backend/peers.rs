use grammers_mtsender::SenderPoolHandle;
use grammers_tl_types as tl;

use super::{GrammersBackend, invoke_dc_with_timeout};
use crate::error::ProtocolError;
use crate::fileref::to_input_channel;
use crate::links::LinkTarget;
use crate::types::{DialogSummary, PeerIdKind, PeerRefData, UserSummary};

impl GrammersBackend {
    async fn probe_channel_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        ch_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let res = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::channels::GetChannels {
                id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch_id,
                    access_hash: 0,
                })],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match res {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for chat in chats {
            if let tl::enums::Chat::Channel(ch) = chat
                && ch.id == ch_id
            {
                return Ok(Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                }));
            }
        }
        Ok(None)
    }

    async fn probe_chat_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        chat_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let res = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::messages::GetChats { id: vec![chat_id] },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match res {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for chat in chats {
            if let tl::enums::Chat::Chat(ch) = chat
                && ch.id == chat_id
            {
                return Ok(Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Chat,
                    access_hash: None,
                }));
            }
        }
        Ok(None)
    }

    async fn probe_user_peer(
        &self,
        handle: &SenderPoolHandle,
        home_dc: i32,
        user_id: i64,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        let users = invoke_dc_with_timeout(
            handle,
            home_dc,
            &tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::User(tl::types::InputUser {
                    user_id,
                    access_hash: 0,
                })],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        for entry in users {
            if let tl::enums::User::User(u) = entry
                && u.id == user_id
            {
                return Ok(Some(PeerRefData {
                    id: u.id,
                    kind: PeerIdKind::User,
                    access_hash: u.access_hash,
                }));
            }
        }
        Ok(None)
    }

    pub(super) async fn resolve_peer_impl(
        &self,
        target: &LinkTarget,
    ) -> Result<PeerRefData, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();

        match target {
            LinkTarget::Username(username) => {
                let clean = username.trim_start_matches('@').to_string();
                if clean.eq_ignore_ascii_case("me") || clean.eq_ignore_ascii_case("self") {
                    let self_user = self.get_self_user_impl().await?.ok_or_else(|| {
                        ProtocolError::NotFound("current self user not found".to_string())
                    })?;
                    return Ok(PeerRefData {
                        id: self_user.id,
                        kind: PeerIdKind::User,
                        access_hash: self_user.access_hash,
                    });
                }
                let tl::enums::contacts::ResolvedPeer::Peer(resolved) = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::contacts::ResolveUsername {
                        username: clean,
                        referer: None,
                    },
                    self.config.reconnect_timeout,
                )
                .await?;

                let peer = peer_from_resolved(resolved)?;
                self.session.seed_peer(peer.clone());
                Ok(peer)
            }
            LinkTarget::ChannelId(ch_id) => {
                if let Some(cached) = self.session.cached_channel_peer(*ch_id) {
                    return Ok(cached);
                }
                let res = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::channels::GetChannels {
                        id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                            channel_id: *ch_id,
                            access_hash: 0,
                        })],
                    },
                    self.config.reconnect_timeout,
                )
                .await?;
                let chats = match res {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                for chat in chats {
                    if let tl::enums::Chat::Channel(ch) = chat
                        && ch.id == *ch_id
                    {
                        let peer = PeerRefData {
                            id: ch.id,
                            kind: PeerIdKind::Channel,
                            access_hash: ch.access_hash,
                        };
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                }
                Err(ProtocolError::NotFound(format!(
                    "channel {ch_id} not found"
                )))
            }
            LinkTarget::NumericId(id) => {
                let raw_id = *id;
                if raw_id < -1_000_000_000_000 {
                    let neg = raw_id.checked_neg().ok_or_else(|| {
                        ProtocolError::NotFound(format!("channel {raw_id} not found"))
                    })?;
                    let ch_id = neg - 1_000_000_000_000;
                    if let Some(cached) = self.session.cached_peer(PeerIdKind::Channel, ch_id) {
                        return Ok(cached);
                    }
                    match self.probe_channel_peer(&handle, home_dc, ch_id).await {
                        Ok(Some(peer)) => {
                            self.session.seed_peer(peer.clone());
                            return Ok(peer);
                        }
                        Ok(None)
                        | Err(ProtocolError::NotFound(_))
                        | Err(ProtocolError::PermissionDenied(_)) => {}
                        Err(err) => return Err(err),
                    }
                    let dialogs = self.list_dialogs_impl().await?;
                    if let Some(d) = dialogs
                        .into_iter()
                        .find(|d| d.peer.kind == PeerIdKind::Channel && d.peer.id == ch_id)
                    {
                        return Ok(d.peer);
                    }
                    return Err(ProtocolError::NotFound(format!(
                        "channel {raw_id} ({ch_id}) not found"
                    )));
                }
                if raw_id < 0 {
                    let chat_id = raw_id.checked_neg().ok_or_else(|| {
                        ProtocolError::NotFound(format!("chat {raw_id} not found"))
                    })?;
                    if let Some(cached) = self.session.cached_peer(PeerIdKind::Chat, chat_id) {
                        return Ok(cached);
                    }
                    match self.probe_chat_peer(&handle, home_dc, chat_id).await {
                        Ok(Some(peer)) => {
                            self.session.seed_peer(peer.clone());
                            return Ok(peer);
                        }
                        Ok(None)
                        | Err(ProtocolError::NotFound(_))
                        | Err(ProtocolError::PermissionDenied(_)) => {}
                        Err(err) => return Err(err),
                    }
                    let dialogs = self.list_dialogs_impl().await?;
                    if let Some(d) = dialogs
                        .into_iter()
                        .find(|d| d.peer.kind == PeerIdKind::Chat && d.peer.id == chat_id)
                    {
                        return Ok(d.peer);
                    }
                    return Err(ProtocolError::NotFound(format!(
                        "chat {raw_id} ({chat_id}) not found"
                    )));
                }
                if raw_id == 0 {
                    return Err(ProtocolError::NotFound("peer 0 not found".to_string()));
                }
                if let Some(cached) = self.session.cached_peer_by_id(raw_id) {
                    return Ok(cached);
                }
                match self.probe_channel_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                match self.probe_chat_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                match self.probe_user_peer(&handle, home_dc, raw_id).await {
                    Ok(Some(peer)) => {
                        self.session.seed_peer(peer.clone());
                        return Ok(peer);
                    }
                    Ok(None)
                    | Err(ProtocolError::NotFound(_))
                    | Err(ProtocolError::PermissionDenied(_)) => {}
                    Err(err) => return Err(err),
                }
                let dialogs = self.list_dialogs_impl().await?;
                if let Some(d) = dialogs.into_iter().find(|d| d.peer.id == raw_id) {
                    return Ok(d.peer);
                }
                Err(ProtocolError::NotFound(format!("peer {raw_id} not found")))
            }
        }
    }

    pub(super) async fn get_linked_chat_impl(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        if peer.kind != PeerIdKind::Channel {
            return Ok(None);
        }
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let tl::enums::messages::ChatFull::Full(full) = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::channels::GetFullChannel {
                channel: to_input_channel(peer)?,
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let Some(linked_id) = (match full.full_chat {
            tl::enums::ChatFull::ChannelFull(cf) => cf.linked_chat_id,
            _ => None,
        }) else {
            return Ok(None);
        };
        let source_is_non_broadcast = full.chats.iter().any(|c| match c {
            tl::enums::Chat::Channel(ch) if ch.id == peer.id => !ch.broadcast,
            _ => false,
        });
        if source_is_non_broadcast {
            return Ok(None);
        }
        let linked_peer = full
            .chats
            .into_iter()
            .find_map(|c| match c {
                tl::enums::Chat::Channel(ch) if ch.id == linked_id => Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                }),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::NotFound("linked discussion peer missing".to_string()))?;
        self.session.seed_peer(linked_peer.clone());
        Ok(Some(linked_peer))
    }

    pub(super) async fn get_channel_summary_impl(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        if peer.kind != PeerIdKind::Channel {
            return Ok(None);
        }
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let resp = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::channels::GetChannels {
                id: vec![to_input_channel(peer)?],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        let chats = match resp {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        for c in chats {
            if let tl::enums::Chat::Channel(ch) = c
                && ch.id == peer.id
            {
                let peer_ref = PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                };
                self.session.seed_peer(peer_ref.clone());
                return Ok(Some(DialogSummary {
                    peer: peer_ref,
                    title: ch.title,
                    username: ch.username,
                    is_forum: ch.forum,
                    is_broadcast: ch.broadcast,
                    is_megagroup: ch.megagroup || ch.gigagroup,
                    noforwards: ch.noforwards,
                    top_message: 0,
                }));
            }
        }
        Ok(None)
    }

    pub(super) async fn get_self_user_impl(&self) -> Result<Option<UserSummary>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let users = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            },
            self.config.reconnect_timeout,
        )
        .await?;
        for entry in users {
            if let tl::enums::User::User(user) = entry {
                self.session.seed_peer(PeerRefData {
                    id: user.id,
                    kind: PeerIdKind::User,
                    access_hash: user.access_hash,
                });
                return Ok(Some(UserSummary {
                    id: user.id,
                    access_hash: user.access_hash,
                    username: user.username,
                    phone: user.phone,
                    first_name: user.first_name,
                    last_name: user.last_name,
                    is_bot: user.bot,
                }));
            }
        }
        Ok(None)
    }
}

fn peer_from_resolved(
    resolved: tl::types::contacts::ResolvedPeer,
) -> Result<PeerRefData, ProtocolError> {
    match resolved.peer {
        tl::enums::Peer::User(u) => {
            let access_hash = resolved.users.into_iter().find_map(|usr| match usr {
                tl::enums::User::User(inner) if inner.id == u.user_id => inner.access_hash,
                _ => None,
            });
            Ok(PeerRefData {
                id: u.user_id,
                kind: PeerIdKind::User,
                access_hash,
            })
        }
        tl::enums::Peer::Chat(c) => Ok(PeerRefData {
            id: c.chat_id,
            kind: PeerIdKind::Chat,
            access_hash: None,
        }),
        tl::enums::Peer::Channel(ch) => {
            let access_hash = resolved.chats.into_iter().find_map(|c| match c {
                tl::enums::Chat::Channel(inner) if inner.id == ch.channel_id => inner.access_hash,
                _ => None,
            });
            Ok(PeerRefData {
                id: ch.channel_id,
                kind: PeerIdKind::Channel,
                access_hash,
            })
        }
    }
}
