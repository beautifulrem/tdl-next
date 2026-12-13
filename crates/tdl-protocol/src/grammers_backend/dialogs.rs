use std::collections::{HashMap, HashSet};

use grammers_tl_types as tl;

use super::{GrammersBackend, MainHandle, invoke_dc_with_timeout};
use crate::error::ProtocolError;
use crate::fileref::{tl_peer_key, to_input_channel, to_input_peer};
use crate::types::{
    DialogSummary, ForumTopicSummary, ParticipantFilter, PeerIdKind, PeerRefData, UserSummary,
};

impl GrammersBackend {
    async fn fetch_blocked_peers(
        &self,
        handle: &MainHandle,
        home_dc: i32,
    ) -> Result<HashSet<(PeerIdKind, i64)>, ProtocolError> {
        let mut blocked_peers: HashSet<(PeerIdKind, i64)> = HashSet::new();
        let mut block_offset = 0i32;
        loop {
            let resp = invoke_dc_with_timeout(
                handle,
                home_dc,
                &tl::functions::contacts::GetBlocked {
                    my_stories_from: false,
                    offset: block_offset,
                    limit: 100,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            let (entries, total_count, is_slice) = match resp {
                tl::enums::contacts::Blocked::Blocked(b) => (b.blocked, None, false),
                tl::enums::contacts::Blocked::Slice(b) => {
                    (b.blocked, Some(usize::try_from(b.count).unwrap_or(0)), true)
                }
            };
            let batch_len = entries.len();
            if batch_len == 0 {
                break;
            }
            for tl::enums::PeerBlocked::Blocked(pb) in entries {
                blocked_peers.insert(tl_peer_key(&pb.peer_id));
            }
            let Some(next_offset) = i32::try_from(batch_len)
                .ok()
                .and_then(|step| block_offset.checked_add(step))
            else {
                break;
            };
            block_offset = next_offset;
            if !is_slice || total_count.is_some_and(|c| (block_offset as usize) >= c) {
                break;
            }
        }
        Ok(blocked_peers)
    }

    pub(super) async fn list_dialogs_impl(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        let home_dc = self.session.home_dc_id();
        let blocked_peers = self.fetch_blocked_peers(&handle, home_dc).await?;

        let mut out = Vec::new();
        let mut seen_raw_dialogs: HashSet<(PeerIdKind, i64)> = HashSet::new();
        let mut seen_dialogs: HashSet<(PeerIdKind, i64)> = HashSet::new();
        let mut seen_cursors: HashSet<(i32, i32, PeerIdKind, i64)> = HashSet::new();
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        loop {
            let resp = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::GetDialogs {
                    exclude_pinned: false,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer: offset_peer.clone(),
                    limit: 100,
                    hash: 0,
                },
                self.config.reconnect_timeout,
            )
            .await?;

            let (dialogs, messages, chats, users, total_count, is_slice) = match resp {
                tl::enums::messages::Dialogs::Dialogs(d) => {
                    (d.dialogs, d.messages, d.chats, d.users, None, false)
                }
                tl::enums::messages::Dialogs::Slice(d) => (
                    d.dialogs,
                    d.messages,
                    d.chats,
                    d.users,
                    Some(usize::try_from(d.count).unwrap_or(0)),
                    true,
                ),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };

            if dialogs.is_empty() {
                break;
            }

            let mut user_map = HashMap::new();
            for u in users {
                if let tl::enums::User::User(inner) = u {
                    user_map.insert(inner.id, inner);
                }
            }
            let chat_map = index_chats(chats);
            let mut saw_unpinned = false;
            let mut last_unpinned_dated: Option<(i32, i32, PeerRefData)> = None;
            let mut last_pinned_dated: Option<(i32, i32, PeerRefData)> = None;
            let mut last_any_cursor: Option<(i32, PeerRefData)> = None;

            for dlg in dialogs {
                let tl::enums::Dialog::Dialog(d) = dlg else {
                    continue;
                };
                let key = tl_peer_key(&d.peer);
                seen_raw_dialogs.insert(key);
                if !d.pinned {
                    saw_unpinned = true;
                }
                let summary = dialog_summary_for_peer(&d.peer, &user_map, &chat_map);
                // An unavailable chat can still anchor the next page. Use
                // its identifiers only for pagination, never for the cache.
                let Some(cursor_peer) = summary
                    .as_ref()
                    .map(|s| s.peer.clone())
                    .or_else(|| unavailable_dialog_cursor(chat_map.get(&key)?))
                else {
                    continue;
                };
                if let Some(date) = top_message_date(&messages, &cursor_peer, d.top_message)
                    && date > 0
                {
                    if d.pinned {
                        last_pinned_dated = Some((date, d.top_message, cursor_peer.clone()));
                    } else {
                        last_unpinned_dated = Some((date, d.top_message, cursor_peer.clone()));
                    }
                }
                last_any_cursor = Some((d.top_message, cursor_peer));
                let Some(summary) = summary else {
                    continue;
                };
                self.session.seed_peer(summary.peer.clone());
                if blocked_peers.contains(&key) || !seen_dialogs.insert(key) {
                    continue;
                }
                out.push(summary);
            }

            if !is_slice || total_count.is_some_and(|c| seen_raw_dialogs.len() >= c) {
                break;
            }
            let last_dated_cursor = if saw_unpinned {
                last_unpinned_dated
            } else {
                last_pinned_dated
            };
            let Some((next_date, next_id, next_peer)) =
                next_dialog_cursor(last_dated_cursor, last_any_cursor, offset_date)
            else {
                break;
            };
            if !seen_cursors.insert((next_date, next_id, next_peer.kind, next_peer.id)) {
                break;
            }
            offset_id = next_id;
            offset_date = next_date;
            offset_peer = to_input_peer(&next_peer);
        }

        Ok(out)
    }
}

/// Computes the next `messages.getDialogs` cursor, preferring the last dialog on the page whose
/// top message carries a positive timestamp so a trailing empty/deleted top message neither
/// truncates page 1 nor reuses an older page's `offset_date`.
fn next_dialog_cursor(
    last_dated: Option<(i32, i32, PeerRefData)>,
    last_any: Option<(i32, PeerRefData)>,
    prev_offset_date: i32,
) -> Option<(i32, i32, PeerRefData)> {
    if let Some((date, top_msg, peer)) = last_dated
        && date > 0
    {
        return Some((date, top_msg, peer));
    }
    if prev_offset_date > 0 {
        let (top_msg, peer) = last_any?;
        return Some((prev_offset_date, top_msg, peer));
    }
    None
}

/// Computes the next `messages.getForumTopics` cursor, keeping the last live topic's cursor
/// over a trailing `ForumTopic::Deleted` entry so deleted entries never reset `offset_date`/
/// `offset_id` back to `(0, 0)`.
fn next_forum_topic_cursor(
    last_topic_cursor: Option<(i32, i32, i32)>,
    last_deleted_id: Option<i32>,
    prev_offset_date: i32,
    prev_offset_id: i32,
) -> Option<(i32, i32, i32)> {
    last_topic_cursor.or_else(|| last_deleted_id.map(|id| (prev_offset_date, prev_offset_id, id)))
}

impl GrammersBackend {
    pub(super) async fn list_forum_topics_impl(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        let home_dc = self.session.home_dc_id();
        let input_peer = to_input_peer(peer);

        let mut out = Vec::new();
        let mut seen_offsets: HashSet<(i32, i32, i32)> = HashSet::new();
        let mut seen_raw_topics: HashSet<i32> = HashSet::new();
        let mut seen_topic_ids: HashSet<i32> = HashSet::new();
        let mut offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_topic = 0i32;

        loop {
            if !seen_offsets.insert((offset_date, offset_id, offset_topic)) {
                break;
            }
            let tl::enums::messages::ForumTopics::Topics(batch) = invoke_dc_with_timeout(
                &handle,
                home_dc,
                &tl::functions::messages::GetForumTopics {
                    peer: input_peer.clone(),
                    q: None,
                    offset_date,
                    offset_id,
                    offset_topic,
                    limit: 100,
                },
                self.config.reconnect_timeout,
            )
            .await?;

            if batch.topics.is_empty() {
                break;
            }

            let mut last_topic_cursor: Option<(i32, i32, i32)> = None;
            let mut last_deleted_id: Option<i32> = None;
            for topic in batch.topics {
                match topic {
                    tl::enums::ForumTopic::Topic(t) => {
                        seen_raw_topics.insert(t.id);
                        let next_date = if batch.order_by_create_date {
                            t.date
                        } else {
                            top_message_date(&batch.messages, peer, t.top_message).unwrap_or(t.date)
                        };
                        last_topic_cursor = Some((next_date, t.top_message, t.id));
                        if seen_topic_ids.insert(t.id) {
                            out.push(ForumTopicSummary {
                                id: t.id,
                                title: t.title,
                            });
                        }
                    }
                    tl::enums::ForumTopic::Deleted(d) => {
                        seen_raw_topics.insert(d.id);
                        last_deleted_id = Some(d.id);
                    }
                }
            }

            if seen_raw_topics.len() >= usize::try_from(batch.count).unwrap_or(0) {
                break;
            }
            let Some((nd, ni, nt)) =
                next_forum_topic_cursor(last_topic_cursor, last_deleted_id, offset_date, offset_id)
            else {
                break;
            };
            offset_date = nd;
            offset_id = ni;
            offset_topic = nt;
        }

        Ok(out)
    }

    pub(super) async fn list_participants_impl(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        let home_dc = self.session.home_dc_id();
        let mut out = Vec::new();
        let mut seen_user_ids: HashSet<i64> = HashSet::new();
        match peer.kind {
            PeerIdKind::Channel => {
                let tl_filter = match filter {
                    ParticipantFilter::Default => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsRecent
                    }
                    ParticipantFilter::Admins => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins
                    }
                    ParticipantFilter::Kicked { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(
                            tl::types::ChannelParticipantsKicked { q: query },
                        )
                    }
                    ParticipantFilter::Banned { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(
                            tl::types::ChannelParticipantsBanned { q: query },
                        )
                    }
                    ParticipantFilter::Bots => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBots
                    }
                    ParticipantFilter::Search { query } => {
                        tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(
                            tl::types::ChannelParticipantsSearch { q: query },
                        )
                    }
                };
                let mut offset = 0i32;
                loop {
                    let tl::enums::channels::ChannelParticipants::Participants(batch) =
                        invoke_dc_with_timeout(
                            &handle,
                            home_dc,
                            &tl::functions::channels::GetParticipants {
                                channel: to_input_channel(peer)?,
                                filter: tl_filter.clone(),
                                offset,
                                limit: 200,
                                hash: 0,
                            },
                            self.config.reconnect_timeout,
                        )
                        .await?
                    else {
                        break;
                    };
                    let count = batch.count;
                    let step = push_channel_participants(batch, &mut seen_user_ids, &mut out);
                    if step == 0 {
                        break;
                    }
                    let Some(next_offset) =
                        i32::try_from(step).ok().and_then(|s| offset.checked_add(s))
                    else {
                        break;
                    };
                    offset = next_offset;
                    if (offset as usize) >= count.max(0) as usize {
                        break;
                    }
                }
            }
            PeerIdKind::Chat => {
                let tl::enums::messages::ChatFull::Full(full) = invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &tl::functions::messages::GetFullChat { chat_id: peer.id },
                    self.config.reconnect_timeout,
                )
                .await?;
                filter_chat_users(full, &filter, &mut seen_user_ids, &mut out)?;
            }
            PeerIdKind::User => {}
        }
        Ok(out)
    }
}

/// Indexes TL `Chat` and `Channel` entries by `(PeerIdKind, id)` so basic groups and
/// channels sharing a numeric ID never overwrite each other.
fn index_chats(chats: Vec<tl::enums::Chat>) -> HashMap<(PeerIdKind, i64), tl::enums::Chat> {
    let mut chat_map = HashMap::with_capacity(chats.len());
    for c in chats {
        match &c {
            tl::enums::Chat::Chat(_)
            | tl::enums::Chat::Forbidden(_)
            | tl::enums::Chat::Empty(_) => {
                chat_map.insert((PeerIdKind::Chat, c.id()), c);
            }
            tl::enums::Chat::Channel(_) | tl::enums::Chat::ChannelForbidden(_) => {
                chat_map.insert((PeerIdKind::Channel, c.id()), c);
            }
            _ => {}
        }
    }
    chat_map
}

fn unavailable_dialog_cursor(chat: &tl::enums::Chat) -> Option<PeerRefData> {
    let (kind, access_hash) = match chat {
        tl::enums::Chat::ChannelForbidden(ch) => (PeerIdKind::Channel, Some(ch.access_hash)),
        tl::enums::Chat::Forbidden(_) | tl::enums::Chat::Empty(_) => (PeerIdKind::Chat, None),
        _ => return None,
    };
    Some(PeerRefData {
        kind,
        id: chat.id(),
        access_hash,
    })
}

pub(super) fn channel_dialog_summary(ch: &tl::types::Channel) -> DialogSummary {
    DialogSummary {
        peer: PeerRefData {
            id: ch.id,
            kind: PeerIdKind::Channel,
            access_hash: ch.access_hash,
        },
        title: ch.title.clone(),
        username: ch.username.clone(),
        is_forum: ch.forum,
        is_broadcast: ch.broadcast,
        is_megagroup: ch.megagroup || ch.gigagroup,
        noforwards: ch.noforwards,
    }
}

pub(super) fn user_summary_from_tl(user: tl::types::User) -> UserSummary {
    UserSummary {
        id: user.id,
        access_hash: user.access_hash,
        username: user.username,
        phone: user.phone,
        first_name: user.first_name,
        last_name: user.last_name,
        is_bot: user.bot,
    }
}

fn dialog_summary_for_peer(
    peer: &tl::enums::Peer,
    user_map: &HashMap<i64, tl::types::User>,
    chat_map: &HashMap<(PeerIdKind, i64), tl::enums::Chat>,
) -> Option<DialogSummary> {
    match peer {
        tl::enums::Peer::User(u) => user_map.get(&u.user_id).map(|usr| DialogSummary {
            peer: PeerRefData {
                id: usr.id,
                kind: PeerIdKind::User,
                access_hash: usr.access_hash,
            },
            title: [usr.first_name.as_deref(), usr.last_name.as_deref()]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            username: usr.username.clone(),
            is_forum: false,
            is_broadcast: false,
            is_megagroup: false,
            noforwards: false,
        }),
        tl::enums::Peer::Chat(c) => match chat_map.get(&(PeerIdKind::Chat, c.chat_id)) {
            Some(tl::enums::Chat::Chat(ch)) => Some(DialogSummary {
                peer: PeerRefData {
                    id: ch.id,
                    kind: PeerIdKind::Chat,
                    access_hash: None,
                },
                title: ch.title.clone(),
                username: None,
                is_forum: false,
                is_broadcast: false,
                is_megagroup: false,
                noforwards: ch.noforwards,
            }),
            _ => None,
        },
        tl::enums::Peer::Channel(p) => match chat_map.get(&(PeerIdKind::Channel, p.channel_id)) {
            Some(tl::enums::Chat::Channel(ch)) => Some(channel_dialog_summary(ch)),
            _ => None,
        },
    }
}

/// Date of `peer`'s message `id` among a `messages.getDialogs` page's top messages, which
/// `getDialogs` takes back as the next page's `offset_date`. Channel message ids are only
/// unique within their channel, so the message must match the peer as well as the id.
fn top_message_date(messages: &[tl::enums::Message], peer: &PeerRefData, id: i32) -> Option<i32> {
    messages.iter().find_map(|m| {
        let (msg_id, msg_peer, date) = match m {
            tl::enums::Message::Message(m) => (m.id, &m.peer_id, m.date),
            tl::enums::Message::Service(m) => (m.id, &m.peer_id, m.date),
            tl::enums::Message::Empty(_) => return None,
        };
        (msg_id == id && tl_peer_key(msg_peer) == (peer.kind, peer.id)).then_some(date)
    })
}

/// Appends a [`UserSummary`] for every full `User` in `users` whose id was not seen yet.
fn push_new_users(
    users: impl IntoIterator<Item = tl::enums::User>,
    seen_user_ids: &mut HashSet<i64>,
    out: &mut Vec<UserSummary>,
) {
    for u in users {
        if let tl::enums::User::User(user) = u
            && seen_user_ids.insert(user.id)
        {
            out.push(user_summary_from_tl(user));
        }
    }
}

fn channel_participant_user_id(part: &tl::enums::ChannelParticipant) -> Option<i64> {
    match part {
        tl::enums::ChannelParticipant::Participant(p) => Some(p.user_id),
        tl::enums::ChannelParticipant::ParticipantSelf(p) => Some(p.user_id),
        tl::enums::ChannelParticipant::Creator(p) => Some(p.user_id),
        tl::enums::ChannelParticipant::Admin(p) => Some(p.user_id),
        tl::enums::ChannelParticipant::Banned(p) => match &p.peer {
            tl::enums::Peer::User(u) => Some(u.user_id),
            _ => None,
        },
        tl::enums::ChannelParticipant::Left(p) => match &p.peer {
            tl::enums::Peer::User(u) => Some(u.user_id),
            _ => None,
        },
    }
}

/// Filters `batch.users` against `batch.participants` so auxiliary users (such as
/// `kicked_by`, `promoted_by`, or `inviter_id`) are never reported as members, and
/// returns the participant count used to advance the server pagination offset.
fn push_channel_participants(
    batch: tl::types::channels::ChannelParticipants,
    seen_user_ids: &mut HashSet<i64>,
    out: &mut Vec<UserSummary>,
) -> usize {
    let step = batch.participants.len();
    if step == 0 {
        return 0;
    }
    let participant_ids: HashSet<i64> = batch
        .participants
        .iter()
        .filter_map(channel_participant_user_id)
        .collect();
    if !participant_ids.is_empty() {
        push_new_users(
            batch.users.into_iter().filter(|u| match u {
                tl::enums::User::User(user) => participant_ids.contains(&user.id),
                tl::enums::User::Empty(_) => false,
            }),
            seen_user_ids,
            out,
        );
    }
    step
}

/// Applies `ParticipantFilter` client-side to a basic group's `messages.getFullChat` response.
fn filter_chat_users(
    full: tl::types::messages::ChatFull,
    filter: &ParticipantFilter,
    seen_user_ids: &mut HashSet<i64>,
    out: &mut Vec<UserSummary>,
) -> Result<(), ProtocolError> {
    if matches!(
        filter,
        ParticipantFilter::Kicked { .. } | ParticipantFilter::Banned { .. }
    ) {
        return Ok(());
    }
    let admins_only = matches!(filter, ParticipantFilter::Admins);
    let allowed_ids: HashSet<i64> = match full.full_chat {
        tl::enums::ChatFull::Full(chat_full) => match chat_full.participants {
            tl::enums::ChatParticipants::Participants(p) => p
                .participants
                .into_iter()
                .filter_map(|part| match part {
                    tl::enums::ChatParticipant::Creator(c) => Some(c.user_id),
                    tl::enums::ChatParticipant::Admin(a) => Some(a.user_id),
                    tl::enums::ChatParticipant::Participant(u) => {
                        (!admins_only).then_some(u.user_id)
                    }
                })
                .collect(),
            tl::enums::ChatParticipants::Forbidden(_) => {
                return Err(ProtocolError::PermissionDenied(
                    "the basic group's participant list is hidden".into(),
                ));
            }
        },
        _ => HashSet::new(),
    };
    if allowed_ids.is_empty() {
        return Ok(());
    }
    let mut users = Vec::new();
    push_new_users(
        full.users.into_iter().filter(|u| match u {
            tl::enums::User::User(user) => allowed_ids.contains(&user.id),
            tl::enums::User::Empty(_) => false,
        }),
        seen_user_ids,
        &mut users,
    );
    match filter {
        ParticipantFilter::Default | ParticipantFilter::Admins => {
            out.extend(users);
        }
        ParticipantFilter::Bots => {
            out.extend(users.into_iter().filter(|u| u.is_bot));
        }
        ParticipantFilter::Search { query } => {
            let needle = query.trim().to_lowercase();
            if needle.is_empty() {
                out.extend(users);
            } else {
                out.extend(users.into_iter().filter(|u| {
                    [&u.username, &u.first_name, &u.last_name, &u.phone]
                        .into_iter()
                        .flatten()
                        .any(|s| s.to_lowercase().contains(&needle))
                }));
            }
        }
        ParticipantFilter::Kicked { .. } | ParticipantFilter::Banned { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service_message(peer_id: tl::enums::Peer, id: i32, date: i32) -> tl::enums::Message {
        tl::enums::Message::Service(tl::types::MessageService {
            out: false,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id,
            from_id: None,
            peer_id,
            saved_peer_id: None,
            reply_to: None,
            date,
            action: tl::enums::MessageAction::Empty,
            reactions: None,
            ttl_period: None,
        })
    }

    #[test]
    fn unavailable_dialog_cursors_keep_type_and_hash_without_a_visible_summary() {
        let chats = index_chats(vec![
            tl::enums::Chat::Forbidden(tl::types::ChatForbidden {
                id: 7,
                title: "Group".into(),
            }),
            tl::enums::Chat::ChannelForbidden(tl::types::ChannelForbidden {
                broadcast: true,
                megagroup: false,
                monoforum: false,
                id: 7,
                access_hash: 777,
                title: "Channel".into(),
                until_date: None,
            }),
        ]);
        for (kind, access_hash, peer) in [
            (
                PeerIdKind::Chat,
                None,
                tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: 7 }),
            ),
            (
                PeerIdKind::Channel,
                Some(777),
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 7 }),
            ),
        ] {
            let cursor = unavailable_dialog_cursor(&chats[&(kind, 7)]).expect("cursor");
            assert_eq!(
                cursor,
                PeerRefData {
                    kind,
                    id: 7,
                    access_hash
                }
            );
            assert!(dialog_summary_for_peer(&peer, &HashMap::new(), &chats).is_none());
        }
    }

    #[test]
    fn dialog_offset_date_matches_the_peer_when_message_ids_collide() {
        let user = PeerRefData {
            id: 7,
            kind: PeerIdKind::User,
            access_hash: Some(1),
        };
        let channel = PeerRefData {
            id: 9,
            kind: PeerIdKind::Channel,
            access_hash: Some(2),
        };
        // A private chat and a channel whose top messages share id 100, the channel's last.
        let messages = vec![
            service_message(
                tl::enums::Peer::User(tl::types::PeerUser { user_id: 7 }),
                100,
                1_000,
            ),
            service_message(
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 9 }),
                100,
                2_000,
            ),
        ];
        assert_eq!(top_message_date(&messages, &user, 100), Some(1_000));
        assert_eq!(top_message_date(&messages, &channel, 100), Some(2_000));
        assert_eq!(top_message_date(&messages, &channel, 101), None);
    }

    #[test]
    fn basic_chat_and_channel_sharing_numeric_id_do_not_collide() {
        let shared_id = 42_000;
        let basic = tl::enums::Chat::Chat(tl::types::Chat {
            creator: false,
            left: false,
            deactivated: false,
            call_active: false,
            call_not_empty: false,
            noforwards: false,
            id: shared_id,
            title: "Basic Group".to_string(),
            photo: tl::enums::ChatPhoto::Empty,
            participants_count: 3,
            date: 100,
            version: 1,
            migrated_to: None,
            admin_rights: None,
            default_banned_rights: None,
        });
        let chan = tl::enums::Chat::Channel(tl::types::Channel {
            creator: false,
            left: false,
            broadcast: true,
            verified: false,
            megagroup: false,
            restricted: false,
            signatures: false,
            min: false,
            scam: false,
            has_link: false,
            has_geo: false,
            slowmode_enabled: false,
            call_active: false,
            call_not_empty: false,
            fake: false,
            gigagroup: false,
            noforwards: true,
            join_to_send: false,
            join_request: false,
            forum: false,
            stories_hidden: false,
            stories_hidden_min: false,
            stories_unavailable: false,
            signature_profiles: false,
            autotranslation: false,
            broadcast_messages_allowed: false,
            monoforum: false,
            forum_tabs: false,
            in_news: false,
            forum_sidebar: false,
            id: shared_id,
            access_hash: Some(999),
            title: "Broadcast Channel".to_string(),
            username: Some("bcast".to_string()),
            photo: tl::enums::ChatPhoto::Empty,
            date: 200,
            restriction_reason: None,
            admin_rights: None,
            banned_rights: None,
            default_banned_rights: None,
            participants_count: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            emoji_status: None,
            level: None,
            subscription_until_date: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_monoforum_id: None,
            linked_community_id: None,
            pinned_msg_id: None,
        });
        let chat_map = index_chats(vec![basic, chan]);
        let users = HashMap::new();
        let chat_summary = dialog_summary_for_peer(
            &tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: shared_id }),
            &users,
            &chat_map,
        )
        .expect("basic group preserved");
        let chan_summary = dialog_summary_for_peer(
            &tl::enums::Peer::Channel(tl::types::PeerChannel {
                channel_id: shared_id,
            }),
            &users,
            &chat_map,
        )
        .expect("channel preserved");
        assert_eq!(chat_summary.peer.kind, PeerIdKind::Chat);
        assert_eq!(chat_summary.title, "Basic Group");
        assert_eq!(chan_summary.peer.kind, PeerIdKind::Channel);
        assert_eq!(chan_summary.title, "Broadcast Channel");
        assert!(chan_summary.noforwards);
    }

    fn test_tl_user(id: i64, username: &str, bot: bool) -> tl::enums::User {
        tl::enums::User::User(tl::types::User {
            is_self: false,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: true,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id,
            access_hash: Some(id * 10),
            first_name: Some(username.to_string()),
            last_name: None,
            username: Some(username.to_string()),
            phone: None,
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        })
    }

    fn test_banned_rights() -> tl::enums::ChatBannedRights {
        tl::enums::ChatBannedRights::Rights(tl::types::ChatBannedRights {
            view_messages: true,
            send_messages: false,
            send_media: false,
            send_stickers: false,
            send_gifs: false,
            send_games: false,
            send_inline: false,
            embed_links: false,
            send_polls: false,
            change_info: false,
            invite_users: false,
            pin_messages: false,
            manage_topics: false,
            send_photos: false,
            send_videos: false,
            send_roundvideos: false,
            send_audios: false,
            send_voices: false,
            send_docs: false,
            send_plain: false,
            edit_rank: false,
            send_reactions: false,
            manage_linked_peers: false,
            until_date: 0,
        })
    }

    fn test_messages_chat_full(
        participants: tl::enums::ChatParticipants,
        users: Vec<tl::enums::User>,
    ) -> tl::types::messages::ChatFull {
        tl::types::messages::ChatFull {
            full_chat: tl::enums::ChatFull::Full(tl::types::ChatFull {
                can_set_username: false,
                has_scheduled: false,
                translations_disabled: false,
                has_welcome_messages: false,
                id: 50,
                about: String::new(),
                participants,
                chat_photo: None,
                notify_settings: tl::enums::PeerNotifySettings::Settings(
                    tl::types::PeerNotifySettings {
                        show_previews: None,
                        silent: None,
                        mute_until: None,
                        ios_sound: None,
                        android_sound: None,
                        other_sound: None,
                        stories_muted: None,
                        stories_hide_sender: None,
                        stories_ios_sound: None,
                        stories_android_sound: None,
                        stories_other_sound: None,
                    },
                ),
                exported_invite: None,
                bot_info: None,
                pinned_msg_id: None,
                folder_id: None,
                call: None,
                ttl_period: None,
                groupcall_default_join_as: None,
                theme_emoticon: None,
                requests_pending: None,
                recent_requesters: None,
                available_reactions: None,
                reactions_limit: None,
            }),
            chats: Vec::new(),
            users,
        }
    }

    #[test]
    fn channel_participants_exclude_auxiliary_users_and_step_by_participants() {
        let batch = tl::types::channels::ChannelParticipants {
            count: 2,
            participants: vec![
                tl::enums::ChannelParticipant::Banned(tl::types::ChannelParticipantBanned {
                    left: true,
                    peer: tl::enums::Peer::User(tl::types::PeerUser { user_id: 10 }),
                    kicked_by: 99,
                    date: 100,
                    banned_rights: test_banned_rights(),
                    rank: None,
                }),
                tl::enums::ChannelParticipant::Left(tl::types::ChannelParticipantLeft {
                    peer: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 500 }),
                }),
            ],
            chats: Vec::new(),
            users: vec![
                test_tl_user(10, "banned_member", false),
                test_tl_user(99, "admin_kicker", false),
            ],
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let step = push_channel_participants(batch, &mut seen, &mut out);
        assert_eq!(step, 2);
        assert_eq!(out.iter().map(|u| u.id).collect::<Vec<_>>(), vec![10]);

        let empty_batch = tl::types::channels::ChannelParticipants {
            count: 2,
            participants: Vec::new(),
            chats: Vec::new(),
            users: vec![test_tl_user(77, "stray_aux", false)],
        };
        let step = push_channel_participants(empty_batch, &mut seen, &mut out);
        assert_eq!(step, 0);
        assert_eq!(out.iter().map(|u| u.id).collect::<Vec<_>>(), vec![10]);
    }

    #[test]
    fn filter_chat_users_enforces_membership_and_forbidden_participants() {
        let users = vec![
            test_tl_user(1, "creator", false),
            test_tl_user(2, "member_bot", true),
            test_tl_user(3, "aux_nonmember_bot", true),
        ];
        let participants = tl::enums::ChatParticipants::Participants(tl::types::ChatParticipants {
            chat_id: 50,
            participants: vec![
                tl::enums::ChatParticipant::Creator(tl::types::ChatParticipantCreator {
                    user_id: 1,
                    rank: None,
                }),
                tl::enums::ChatParticipant::Participant(tl::types::ChatParticipant {
                    user_id: 2,
                    inviter_id: 3,
                    date: 100,
                    rank: None,
                }),
            ],
            version: 1,
        });

        let mut out = Vec::new();
        filter_chat_users(
            test_messages_chat_full(participants.clone(), users.clone()),
            &ParticipantFilter::Default,
            &mut HashSet::new(),
            &mut out,
        )
        .expect("visible members");
        assert_eq!(out.iter().map(|u| u.id).collect::<Vec<_>>(), vec![1, 2]);

        let mut bots = Vec::new();
        filter_chat_users(
            test_messages_chat_full(participants.clone(), users.clone()),
            &ParticipantFilter::Bots,
            &mut HashSet::new(),
            &mut bots,
        )
        .expect("visible bots");
        assert_eq!(bots.iter().map(|u| u.id).collect::<Vec<_>>(), vec![2]);

        let mut admins = Vec::new();
        filter_chat_users(
            test_messages_chat_full(participants, users.clone()),
            &ParticipantFilter::Admins,
            &mut HashSet::new(),
            &mut admins,
        )
        .expect("visible admins");
        assert_eq!(admins.iter().map(|u| u.id).collect::<Vec<_>>(), vec![1]);

        let forbidden =
            tl::enums::ChatParticipants::Forbidden(tl::types::ChatParticipantsForbidden {
                chat_id: 50,
                self_participant: None,
            });
        let mut forbidden_out = Vec::new();
        let result = filter_chat_users(
            test_messages_chat_full(forbidden, users),
            &ParticipantFilter::Default,
            &mut HashSet::new(),
            &mut forbidden_out,
        );
        assert!(matches!(result, Err(ProtocolError::PermissionDenied(_))));
        assert!(forbidden_out.is_empty());
    }

    #[test]
    fn next_dialog_cursor_falls_back_to_last_dated_dialog_on_empty_trailing_top_message() {
        let p1 = PeerRefData {
            kind: PeerIdKind::User,
            id: 1,
            access_hash: Some(10),
        };
        let p2 = PeerRefData {
            kind: PeerIdKind::User,
            id: 2,
            access_hash: Some(20),
        };

        // Page 1 (prev_offset_date = 0): trailing dialog undated, earlier dialog dated -> advances.
        assert_eq!(
            next_dialog_cursor(Some((1_700, 99, p1.clone())), Some((100, p2.clone())), 0),
            Some((1_700, 99, p1.clone()))
        );
        // Page 2 (prev_offset_date = 2_000): prefers page 2's dated dialog over stale prev_offset_date.
        assert_eq!(
            next_dialog_cursor(
                Some((1_700, 99, p1.clone())),
                Some((100, p2.clone())),
                2_000
            ),
            Some((1_700, 99, p1))
        );
        // Page 2 with zero dated dialogs: preserves prev_offset_date with trailing peer.
        assert_eq!(
            next_dialog_cursor(None, Some((100, p2.clone())), 2_000),
            Some((2_000, 100, p2.clone()))
        );
        // Page 1 with zero dated dialogs: stops instead of resetting offset_date to 0.
        assert_eq!(next_dialog_cursor(None, Some((100, p2.clone())), 0), None);
        // Non-positive dates never reset offset_date to 0.
        assert_eq!(
            next_dialog_cursor(Some((0, 99, p2.clone())), Some((100, p2.clone())), 0),
            None
        );
        assert_eq!(
            next_dialog_cursor(Some((-5, 99, p2.clone())), Some((100, p2.clone())), 2_000),
            Some((2_000, 100, p2))
        );
    }

    #[test]
    fn next_forum_topic_cursor_keeps_live_topic_over_trailing_deleted() {
        // Trailing Deleted topic must not overwrite an earlier valid live Topic cursor.
        assert_eq!(
            next_forum_topic_cursor(Some((1_700, 50, 10)), Some(11), 0, 0),
            Some((1_700, 50, 10))
        );
        // All-deleted page still advances by offset_topic while preserving prev date/id.
        assert_eq!(
            next_forum_topic_cursor(None, Some(11), 1_600, 40),
            Some((1_600, 40, 11))
        );
        assert_eq!(next_forum_topic_cursor(None, None, 1_600, 40), None);
    }
}
