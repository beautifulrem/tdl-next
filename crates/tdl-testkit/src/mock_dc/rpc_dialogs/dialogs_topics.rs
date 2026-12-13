use std::collections::HashSet;
use std::sync::Arc;

use grammers_tl_types::{self as tl, Serializable};
use tdl_protocol::PeerIdKind;

use crate::crypto_server::{encode_rpc_error, encode_rpc_result};
use crate::mock_dc::state::MockClusterShared;
use crate::mock_dc::transport::RpcDispatchOutcome;
use crate::mock_dc::types::{MockChannelSpec, MockChatSpec, MockUserSpec};

use super::tl_builders::{
    build_forbidden_channel, build_tl_channel, build_tl_chat, build_tl_message, build_tl_user_with,
    empty_notify_settings, input_peer_key,
};

pub(super) async fn handle_get_participants(
    req: tl::functions::channels::GetParticipants,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let bucket = participant_bucket_for_filter(&req.filter);
    let query = match &req.filter {
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(k) => k.q.as_str(),
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(b) => b.q.as_str(),
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(s) => s.q.as_str(),
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsContacts(c) => c.q.as_str(),
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsMentions(m) => {
            m.q.as_deref().unwrap_or("")
        }
        _ => "",
    };
    if shared
        .faults
        .snapshot()
        .await
        .chat_admin_required_filters
        .contains(bucket)
    {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 403, "CHAT_ADMIN_REQUIRED"));
    }
    let ch_id = match req.channel {
        tl::enums::InputChannel::Channel(c) => c.channel_id,
        _ => 0,
    };
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let ch_participants = shared.channel_participants.read().await;
    let mut uids = if let Some(list) = ch_participants.get(&(ch_id, bucket.to_string())) {
        list.clone()
    } else if matches!(bucket, "search" | "contacts" | "mentions") {
        ch_participants
            .get(&(ch_id, "recent".to_string()))
            .cloned()
            .unwrap_or_default()
    } else if bucket == "bots" {
        ch_participants
            .get(&(ch_id, "recent".to_string()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|uid| bot_ids.contains(uid))
            .collect()
    } else {
        Vec::new()
    };
    drop(ch_participants);

    if !query.is_empty() {
        let ql = query.to_ascii_lowercase();
        uids.retain(|uid| {
            users_map.get(uid).is_some_and(|u| {
                u.username
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
                    || u.first_name
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
                    || u.last_name
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
            })
        });
    }

    let total = uids.len();
    let eff_limit = if req.limit > 0 {
        req.limit as usize
    } else {
        100
    };
    let mut participants = Vec::new();
    let mut users = Vec::new();
    for uid in uids
        .into_iter()
        .skip(req.offset.max(0) as usize)
        .take(eff_limit)
    {
        if let Some(u) = users_map.get(&uid) {
            participants.push(tl::enums::ChannelParticipant::Participant(
                tl::types::ChannelParticipant {
                    user_id: uid,
                    date: 1_700_000_000,
                    subscription_until_date: None,
                    rank: None,
                },
            ));
            users.push(build_tl_user_with(
                u,
                self_ids.contains(&uid),
                bot_ids.contains(&uid),
            ));
        }
    }
    drop((users_map, bot_ids, self_ids));
    let chats = shared
        .channels
        .read()
        .await
        .get(&ch_id)
        .map(|c| vec![build_tl_channel(c)])
        .unwrap_or_default();
    let res = tl::enums::channels::ChannelParticipants::Participants(
        tl::types::channels::ChannelParticipants {
            count: total as i32,
            participants,
            chats,
            users,
        },
    );
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}

pub(in crate::mock_dc) fn participant_bucket_for_filter(
    filter: &tl::enums::ChannelParticipantsFilter,
) -> &'static str {
    match filter {
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins => "admins",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(_) => "kicked",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(_) => "banned",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBots => "bots",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(_) => "search",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsContacts(_) => "contacts",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsMentions(_) => "mentions",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsRecent => "recent",
    }
}

pub(super) async fn handle_forum_topics_query(
    peer: Option<(PeerIdKind, i64)>,
    q: Option<&str>,
    topic_ids: Option<&HashSet<i32>>,
    offset_topic: i32,
    limit: i32,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::ForumTopics {
    let page = |count, topics, chats| {
        tl::enums::messages::ForumTopics::Topics(tl::types::messages::ForumTopics {
            order_by_create_date: false,
            count,
            topics,
            messages: Vec::new(),
            chats,
            users: Vec::new(),
            pts: 1,
        })
    };
    let Some((PeerIdKind::Channel, peer_id)) = peer else {
        return page(0, Vec::new(), Vec::new());
    };
    let topics_map = shared.forum_topics.read().await;
    let mut list = topics_map.get(&peer_id).cloned().unwrap_or_default();
    drop(topics_map);

    list.sort_by_key(|b| std::cmp::Reverse(b.id));
    if let Some(ids) = topic_ids {
        list.retain(|t| ids.contains(&t.id));
    }
    if let Some(query) = q
        && !query.is_empty()
    {
        let ql = query.to_ascii_lowercase();
        list.retain(|t| t.title.to_ascii_lowercase().contains(&ql));
    }
    let total = list.len();
    if offset_topic > 0 {
        list.retain(|t| t.id < offset_topic);
    }
    let eff_limit = if limit > 0 { limit as usize } else { 100 };
    list.truncate(eff_limit);

    let topics: Vec<tl::enums::ForumTopic> = list
        .into_iter()
        .map(|t| {
            tl::enums::ForumTopic::Topic(tl::types::ForumTopic {
                my: false,
                closed: t.closed,
                pinned: t.pinned,
                short: false,
                hidden: t.hidden,
                title_missing: false,
                id: t.id,
                date: t.date,
                peer: tl::enums::Peer::Channel(tl::types::PeerChannel {
                    channel_id: peer_id,
                }),
                title: t.title,
                icon_color: 0,
                icon_emoji_id: None,
                top_message: t.top_message,
                read_inbox_max_id: 0,
                read_outbox_max_id: 0,
                unread_count: 0,
                unread_mentions_count: 0,
                unread_reactions_count: 0,
                unread_poll_votes_count: 0,
                from_id: tl::enums::Peer::Channel(tl::types::PeerChannel {
                    channel_id: peer_id,
                }),
                notify_settings: empty_notify_settings(),
                draft: None,
            })
        })
        .collect();

    let chats = shared
        .channels
        .read()
        .await
        .get(&peer_id)
        .map(|c| vec![build_tl_channel(c)])
        .unwrap_or_default();

    page(total as i32, topics, chats)
}

pub(super) async fn handle_get_dialogs(
    req: tl::functions::messages::GetDialogs,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::Dialogs {
    // Acquire `messages` before `channels` to match `messages -> message_extras -> channels`
    // in `rpc_dialogs::messages` and keep lock acquisition acyclic.
    let msgs_map = shared.messages.read().await;
    let channels = shared.channels.read().await;
    let unjoined = shared.unjoined_channels.read().await;
    let forbidden = shared.forbidden_channels.read().await;
    let chats = shared.chats.read().await;
    let users = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;

    #[derive(Clone)]
    enum EntryKind {
        Channel(MockChannelSpec),
        ForbiddenChannel(i64, String),
        Chat(MockChatSpec),
        User(MockUserSpec),
    }
    impl EntryKind {
        fn peer_kind(&self) -> PeerIdKind {
            match self {
                Self::Channel(_) | Self::ForbiddenChannel(..) => PeerIdKind::Channel,
                Self::Chat(_) => PeerIdKind::Chat,
                Self::User(_) => PeerIdKind::User,
            }
        }
    }

    let mut entries: Vec<(i64, EntryKind)> = Vec::new();
    for (&id, c) in channels.iter() {
        if !unjoined.contains(&id) {
            entries.push((id, EntryKind::Channel(c.clone())));
        }
    }
    for (&id, title) in forbidden.iter() {
        entries.push((id, EntryKind::ForbiddenChannel(id, title.clone())));
    }
    for (&id, c) in chats.iter() {
        entries.push((id, EntryKind::Chat(c.clone())));
    }
    for (&id, u) in users.iter() {
        if !self_ids.contains(&id) {
            entries.push((id, EntryKind::User(u.clone())));
        }
    }
    entries.sort_by_key(|(id, _)| *id);

    let total = entries.len();
    let offset = input_peer_key(&req.offset_peer, self_uid);
    let start_idx = offset.map_or(0, |key| {
        entries
            .iter()
            .position(|(id, kind)| (kind.peer_kind(), *id) == key)
            .map_or(0, |pos| pos + 1)
    });
    let limit = if req.limit > 0 {
        req.limit as usize
    } else {
        100
    };

    let mut dialogs = Vec::new();
    let mut tl_chats = Vec::new();
    let mut tl_users = Vec::new();
    let mut tl_messages = Vec::new();

    for (peer_id, kind) in entries.into_iter().skip(start_idx).take(limit) {
        // Raw message fixtures resolve to channels, then groups, then users,
        // just as in getHistory. Use the maps already locked for this page.
        let owner = if channels.contains_key(&peer_id) || forbidden.contains_key(&peer_id) {
            PeerIdKind::Channel
        } else if chats.contains_key(&peer_id) {
            PeerIdKind::Chat
        } else {
            PeerIdKind::User
        };
        let top_msg = if owner == kind.peer_kind() {
            msgs_map
                .range((peer_id, i32::MIN)..=(peer_id, i32::MAX))
                .next_back()
                .map_or(1, |(_, msg)| msg.id)
        } else {
            1
        };

        let tl_peer = match kind {
            EntryKind::Channel(c) => {
                tl_chats.push(build_tl_channel(&c));
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: c.id })
            }
            EntryKind::ForbiddenChannel(id, title) => {
                tl_chats.push(build_forbidden_channel(id, title));
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: id })
            }
            EntryKind::Chat(c) => {
                tl_chats.push(build_tl_chat(&c));
                tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: c.id })
            }
            EntryKind::User(u) => {
                tl_users.push(build_tl_user_with(&u, false, bot_ids.contains(&u.id)));
                tl::enums::Peer::User(tl::types::PeerUser { user_id: u.id })
            }
        };

        dialogs.push(tl::enums::Dialog::Dialog(tl::types::Dialog {
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            peer: tl_peer.clone(),
            top_message: top_msg,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: empty_notify_settings(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        }));

        tl_messages.push(build_tl_message(
            top_msg,
            tl_peer,
            None,
            None,
            1_700_000_000,
            String::new(),
            None,
            false,
            false,
            None,
            None,
            None,
        ));
    }

    if total > limit || start_idx > 0 {
        tl::enums::messages::Dialogs::Slice(tl::types::messages::DialogsSlice {
            count: total as i32,
            dialogs,
            messages: tl_messages,
            chats: tl_chats,
            users: tl_users,
        })
    } else {
        tl::enums::messages::Dialogs::Dialogs(tl::types::messages::Dialogs {
            dialogs,
            messages: tl_messages,
            chats: tl_chats,
            users: tl_users,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockMessageSpec, MockTelegramCluster};

    #[tokio::test]
    async fn forum_topic_requests_require_the_matching_channel() {
        use grammers_tl_types::{Cursor, Deserializable};
        let cluster = MockTelegramCluster::start().await;
        cluster.seed_default_e2e().await;
        cluster
            .seed_forum_topics(
                2001,
                vec![crate::MockForumTopicSpec {
                    id: 7,
                    title: "Seven".into(),
                    top_message: 70,
                    date: 1_700_000_000,
                    closed: false,
                    pinned: false,
                    hidden: false,
                }],
            )
            .await;
        for (peer, count) in [
            (
                tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: 2001,
                    access_hash: 222_233_334_444,
                }),
                1,
            ),
            (
                tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: 2001 }),
                0,
            ),
            (
                tl::enums::InputPeer::User(tl::types::InputPeerUser {
                    user_id: 2001,
                    access_hash: 42,
                }),
                0,
            ),
        ] {
            let requests = [
                tl::functions::messages::GetForumTopics {
                    peer: peer.clone(),
                    q: None,
                    offset_date: 0,
                    offset_id: 0,
                    offset_topic: 0,
                    limit: 100,
                }
                .to_bytes(),
                tl::functions::messages::GetForumTopicsById {
                    peer,
                    topics: vec![7],
                }
                .to_bytes(),
            ];
            for bytes in requests {
                let mut cursor = Cursor::from_slice(&bytes);
                let cid = u32::deserialize(&mut cursor).expect("constructor");
                let Some(RpcDispatchOutcome::Reply(reply)) =
                    super::super::try_dispatch_dialogs(cid, &mut cursor, 0, 1, &cluster.shared)
                        .await
                else {
                    panic!("expected forum topics response");
                };
                let tl::enums::messages::ForumTopics::Topics(page) =
                    tl::enums::messages::ForumTopics::from_bytes(&reply[12..]).expect("page");
                assert_eq!(page.topics.len(), count);
                assert_eq!(page.chats.len(), count);
                assert_eq!(page.count as usize, count);
            }
        }
    }

    #[tokio::test]
    async fn dialog_offsets_and_top_messages_distinguish_equal_peer_ids() {
        let cluster = MockTelegramCluster::start().await;
        cluster
            .seed_channel(MockChannelSpec {
                id: 100,
                access_hash: 1000,
                title: "News".into(),
                username: None,
                broadcast: true,
                megagroup: false,
                forum: false,
                noforwards: false,
                photo_id: None,
            })
            .await;
        for id in [100, 101] {
            cluster
                .seed_user(MockUserSpec {
                    id,
                    access_hash: id * 10 + 1,
                    username: None,
                    first_name: Some(id.to_string()),
                    last_name: None,
                    phone: None,
                    photo_id: None,
                })
                .await;
        }
        cluster
            .seed_message(MockMessageSpec {
                id: 7,
                peer_id: 100,
                grouped_id: None,
                text: "Post".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            })
            .await;

        let page = |offset_peer| tl::functions::messages::GetDialogs {
            exclude_pinned: false,
            folder_id: None,
            offset_date: 0,
            offset_id: 0,
            offset_peer,
            limit: 1,
            hash: 0,
        };
        let mut anchor = tl::enums::InputPeer::Empty;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let reply = handle_get_dialogs(page(anchor), &cluster.shared).await;
            let tl::enums::messages::Dialogs::Slice(slice) = reply else {
                panic!("expected paged dialogs");
            };
            let [tl::enums::Dialog::Dialog(dialog)] = slice.dialogs.as_slice() else {
                panic!("expected one dialog per page");
            };
            anchor = match &dialog.peer {
                tl::enums::Peer::Channel(c) => {
                    seen.push(("channel", c.channel_id, dialog.top_message));
                    tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                        channel_id: c.channel_id,
                        access_hash: 1000,
                    })
                }
                tl::enums::Peer::User(u) => {
                    seen.push(("user", u.user_id, dialog.top_message));
                    tl::enums::InputPeer::User(tl::types::InputPeerUser {
                        user_id: u.user_id,
                        access_hash: u.user_id * 10 + 1,
                    })
                }
                tl::enums::Peer::Chat(_) => panic!("unexpected chat"),
            };
        }
        assert_eq!(
            seen,
            [("channel", 100, 7), ("user", 100, 1), ("user", 101, 1)]
        );
    }
}
