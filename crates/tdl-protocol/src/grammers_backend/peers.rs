use grammers_tl_types as tl;

use super::GrammersBackend;
use crate::error::ProtocolError;
use crate::fileref::{to_input_channel, unwrap_chats};
use crate::links::LinkTarget;
use crate::types::{DialogSummary, PeerIdKind, PeerRefData, UserSummary};

fn ambiguous_peer(id: i64) -> ProtocolError {
    ProtocolError::InvalidInput(format!(
        "ambiguous peer ID {id}. Use user:{id}, a negative group or channel ID, or @username"
    ))
}

enum PeerProbe {
    Found(PeerRefData),
    Empty,
    Inconclusive,
}

impl PeerProbe {
    fn from_rows<T>(rows: Vec<T>, parse: impl FnMut(T) -> Option<PeerRefData>) -> Self {
        if rows.is_empty() {
            Self::Empty
        } else {
            rows.into_iter()
                .find_map(parse)
                .map_or(Self::Inconclusive, Self::Found)
        }
    }
}

impl GrammersBackend {
    async fn probe_channel_peer(&self, ch_id: i64) -> Result<PeerProbe, ProtocolError> {
        let res = self
            .invoke_home(&tl::functions::channels::GetChannels {
                id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                    channel_id: ch_id,
                    access_hash: 0,
                })],
            })
            .await?;
        Ok(PeerProbe::from_rows(unwrap_chats(res), |chat| match chat {
            tl::enums::Chat::Channel(ch)
                if ch.id == ch_id && !ch.min && ch.access_hash.is_some() =>
            {
                Some(PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Channel,
                    access_hash: ch.access_hash,
                })
            }
            _ => None,
        }))
    }

    async fn probe_chat_peer(&self, chat_id: i64) -> Result<PeerProbe, ProtocolError> {
        let res = self
            .invoke_home(&tl::functions::messages::GetChats { id: vec![chat_id] })
            .await?;
        Ok(PeerProbe::from_rows(unwrap_chats(res), |chat| match chat {
            tl::enums::Chat::Chat(ch) if ch.id == chat_id => Some(PeerRefData {
                id: ch.id,
                kind: PeerIdKind::Chat,
                access_hash: None,
            }),
            _ => None,
        }))
    }

    async fn probe_user_peer(&self, user_id: i64) -> Result<PeerProbe, ProtocolError> {
        let users = self
            .invoke_home(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::User(tl::types::InputUser {
                    user_id,
                    access_hash: 0,
                })],
            })
            .await?;
        Ok(PeerProbe::from_rows(users, |entry| match entry {
            tl::enums::User::User(u) if u.id == user_id && !u.min && u.access_hash.is_some() => {
                Some(PeerRefData {
                    id: u.id,
                    kind: PeerIdKind::User,
                    access_hash: u.access_hash,
                })
            }
            _ => None,
        }))
    }

    async fn probe_peer_kind(&self, kind: PeerIdKind, id: i64) -> Result<PeerProbe, ProtocolError> {
        if !kind.accepts_id(id) {
            return Ok(PeerProbe::Empty);
        }
        if let Some(peer) = self.session.cached_peer(kind, id) {
            return Ok(PeerProbe::Found(peer));
        }
        let result = match kind {
            PeerIdKind::Channel => self.probe_channel_peer(id).await,
            PeerIdKind::Chat => self.probe_chat_peer(id).await,
            PeerIdKind::User => self.probe_user_peer(id).await,
        };
        match result {
            Ok(PeerProbe::Found(peer)) => {
                self.session.seed_peer(peer.clone());
                Ok(PeerProbe::Found(peer))
            }
            Err(
                ProtocolError::NotFound(_)
                | ProtocolError::PermissionDenied(_)
                | ProtocolError::InvalidInput(_),
            ) => Ok(PeerProbe::Inconclusive),
            other => other,
        }
    }

    async fn find_dialog_peer(
        &self,
        kind: Option<PeerIdKind>,
        id: i64,
        missing_msg: String,
    ) -> Result<PeerRefData, ProtocolError> {
        if ![PeerIdKind::Channel, PeerIdKind::Chat, PeerIdKind::User]
            .into_iter()
            .any(|k| kind.is_none_or(|only| only == k) && k.accepts_id(id))
        {
            return Err(ProtocolError::NotFound(missing_msg));
        }
        let dialogs = self.list_dialogs_impl().await?;
        let mut matches = dialogs
            .into_iter()
            .map(|d| d.peer)
            .filter(|p| p.id == id && p.kind.accepts_id(id) && kind.is_none_or(|k| p.kind == k));
        let peer = matches.next().ok_or(ProtocolError::NotFound(missing_msg))?;
        if matches.any(|other| other.kind != peer.kind) {
            return Err(ambiguous_peer(id));
        }
        Ok(peer)
    }

    async fn resolve_user_id(&self, id: i64) -> Result<PeerRefData, ProtocolError> {
        if let PeerProbe::Found(user) = self.probe_peer_kind(PeerIdKind::User, id).await? {
            return Ok(user);
        }
        self.find_dialog_peer(Some(PeerIdKind::User), id, format!("user {id} not found"))
            .await
    }

    async fn resolve_channel_id(
        &self,
        ch_id: i64,
        missing_msg: String,
    ) -> Result<PeerRefData, ProtocolError> {
        if let PeerProbe::Found(peer) = self.probe_peer_kind(PeerIdKind::Channel, ch_id).await? {
            return Ok(peer);
        }
        self.find_dialog_peer(Some(PeerIdKind::Channel), ch_id, missing_msg)
            .await
    }

    async fn resolve_numeric_id(&self, raw_id: i64) -> Result<PeerRefData, ProtocolError> {
        if raw_id < -1_000_000_000_000 {
            let neg = raw_id
                .checked_neg()
                .ok_or_else(|| ProtocolError::NotFound(format!("channel {raw_id} not found")))?;
            let ch_id = neg - 1_000_000_000_000;
            return self
                .resolve_channel_id(ch_id, format!("channel {raw_id} ({ch_id}) not found"))
                .await;
        }
        if raw_id < 0 {
            let chat_id = raw_id
                .checked_neg()
                .ok_or_else(|| ProtocolError::NotFound(format!("chat {raw_id} not found")))?;
            if let PeerProbe::Found(peer) = self.probe_peer_kind(PeerIdKind::Chat, chat_id).await? {
                return Ok(peer);
            }
            return self
                .find_dialog_peer(
                    Some(PeerIdKind::Chat),
                    chat_id,
                    format!("chat {raw_id} ({chat_id}) not found"),
                )
                .await;
        }
        if raw_id == 0 {
            return Err(ProtocolError::NotFound("peer 0 not found".to_string()));
        }
        // The three ID sequences overlap. Neither a cache hit nor the first
        // successful probe on its own identifies an untyped recipient.
        let mut found = None;
        let mut inconclusive = false;
        for kind in [PeerIdKind::Channel, PeerIdKind::Chat, PeerIdKind::User] {
            match self.probe_peer_kind(kind, raw_id).await? {
                PeerProbe::Found(_) if found.is_some() => return Err(ambiguous_peer(raw_id)),
                PeerProbe::Found(peer) => found = Some(peer),
                PeerProbe::Empty => {}
                PeerProbe::Inconclusive => inconclusive = true,
            }
        }
        if !inconclusive && let Some(peer) = found {
            return Ok(peer);
        }
        // A zero-hash probe can be rejected for a peer still visible in the
        // dialog list. Check both sources before accepting a bare numeric ID.
        let listed = self
            .find_dialog_peer(None, raw_id, format!("peer {raw_id} not found"))
            .await;
        match (found, listed) {
            (Some(probe), Ok(dialog)) if probe.kind != dialog.kind => Err(ambiguous_peer(raw_id)),
            (Some(probe), Ok(_) | Err(ProtocolError::NotFound(_))) => Ok(probe),
            (_, result) => result,
        }
    }

    pub(super) async fn resolve_peer_impl(
        &self,
        target: &LinkTarget,
    ) -> Result<PeerRefData, ProtocolError> {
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
                let tl::enums::contacts::ResolvedPeer::Peer(resolved) = self
                    .invoke_home(&tl::functions::contacts::ResolveUsername {
                        username: clean,
                        referer: None,
                    })
                    .await?;

                let peer = peer_from_resolved(resolved);
                self.session.seed_peer(peer.clone());
                Ok(peer)
            }
            LinkTarget::ChannelId(ch_id) => {
                self.resolve_channel_id(*ch_id, format!("channel {ch_id} not found"))
                    .await
            }
            LinkTarget::UserId(id) => self.resolve_user_id(*id).await,
            LinkTarget::NumericId(id) => self.resolve_numeric_id(*id).await,
        }
    }

    pub(super) async fn get_linked_chat_impl(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        if peer.kind != PeerIdKind::Channel {
            return Ok(None);
        }
        let tl::enums::messages::ChatFull::Full(full) = self
            .invoke_home(&tl::functions::channels::GetFullChannel {
                channel: to_input_channel(peer)?,
            })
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
        let resp = self
            .invoke_home(&tl::functions::channels::GetChannels {
                id: vec![to_input_channel(peer)?],
            })
            .await?;
        for c in unwrap_chats(resp) {
            if let tl::enums::Chat::Channel(ch) = c
                && ch.id == peer.id
            {
                let summary = super::dialogs::channel_dialog_summary(&ch);
                self.session.seed_peer(summary.peer.clone());
                return Ok(Some(summary));
            }
        }
        Ok(None)
    }

    pub(super) async fn get_self_user_impl(&self) -> Result<Option<UserSummary>, ProtocolError> {
        let users = self
            .invoke_home(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await?;
        for entry in users {
            if let tl::enums::User::User(user) = entry {
                self.session.seed_peer(PeerRefData {
                    id: user.id,
                    kind: PeerIdKind::User,
                    access_hash: user.access_hash,
                });
                return Ok(Some(super::dialogs::user_summary_from_tl(user)));
            }
        }
        Ok(None)
    }
}

fn peer_from_resolved(resolved: tl::types::contacts::ResolvedPeer) -> PeerRefData {
    match resolved.peer {
        tl::enums::Peer::User(u) => {
            let access_hash = resolved.users.into_iter().find_map(|usr| match usr {
                tl::enums::User::User(inner) if inner.id == u.user_id => inner.access_hash,
                _ => None,
            });
            PeerRefData {
                id: u.user_id,
                kind: PeerIdKind::User,
                access_hash,
            }
        }
        tl::enums::Peer::Chat(c) => PeerRefData {
            id: c.chat_id,
            kind: PeerIdKind::Chat,
            access_hash: None,
        },
        tl::enums::Peer::Channel(ch) => {
            let access_hash = resolved.chats.into_iter().find_map(|c| match c {
                tl::enums::Chat::Channel(inner) if inner.id == ch.channel_id => inner.access_hash,
                _ => None,
            });
            PeerRefData {
                id: ch.channel_id,
                kind: PeerIdKind::Channel,
                access_hash,
            }
        }
    }
}
