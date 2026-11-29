mod dialogs_topics;
mod messages;
mod tl_builders;

use std::collections::HashSet;
use std::sync::Arc;

use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};

use crate::crypto_server::{encode_rpc_error, encode_rpc_result};

use super::rpc_auth::mock_authorization_with;
use super::rpc_media::refresh_expired_file_refs;
use super::state::MockClusterShared;
use super::transport::{LEGACY_CHANNELS_GET_FORUM_TOPICS_CID, RpcDispatchOutcome};

use dialogs_topics::{
    decode_legacy_get_forum_topics, handle_forum_topics_query, handle_get_dialogs,
    handle_get_participants,
};
use messages::{
    build_mock_messages_any_peer, build_mock_messages_for_peer, handle_history_or_replies,
};
use tl_builders::empty_notify_settings;

pub(super) use dialogs_topics::participant_bucket_for_filter;
pub(super) use tl_builders::{
    build_tl_channel, build_tl_chat, build_tl_user_with, extract_input_peer_id_with_self,
};

pub(super) async fn try_dispatch_dialogs(
    cid: u32,
    cur: &mut Cursor<'_>,
    auth_key_id: i64,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> Option<RpcDispatchOutcome> {
    let out = match cid {
        tl::functions::contacts::ResolveUsername::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::contacts::ResolveUsername::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_resolve_username(&req.username, req_msg_id, shared).await
        }
        tl::functions::contacts::GetBlocked::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::contacts::GetBlocked::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_get_blocked(req, req_msg_id, shared).await
        }
        tl::functions::messages::GetDialogs::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetDialogs::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let res = handle_get_dialogs(req, shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetForumTopics::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetForumTopics::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let peer_id = extract_input_peer_id_with_self(&req.peer, self_uid).unwrap_or(0);
            let res = handle_forum_topics_query(
                peer_id,
                req.q.as_deref(),
                None,
                req.offset_topic,
                req.limit,
                shared,
            )
            .await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetForumTopicsById::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetForumTopicsById::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let peer_id = extract_input_peer_id_with_self(&req.peer, self_uid).unwrap_or(0);
            let topic_set: HashSet<i32> = req.topics.into_iter().collect();
            let res =
                handle_forum_topics_query(peer_id, None, Some(&topic_set), 0, 100, shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        LEGACY_CHANNELS_GET_FORUM_TOPICS_CID => {
            let Some((peer_id, q, offset_topic, limit)) = decode_legacy_get_forum_topics(cur)
            else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let res =
                handle_forum_topics_query(peer_id, q.as_deref(), None, offset_topic, limit, shared)
                    .await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetFullChannel::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetFullChannel::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_get_full_channel(req, req_msg_id, shared).await
        }
        tl::functions::messages::GetFullChat::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetFullChat::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_get_full_chat(req, req_msg_id, shared).await
        }
        tl::functions::channels::GetParticipants::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetParticipants::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_get_participants(req, req_msg_id, shared).await
        }
        tl::functions::users::GetUsers::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::users::GetUsers::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_get_users(req, auth_key_id, req_msg_id, shared).await
        }
        tl::functions::messages::GetChats::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetChats::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let chats_map = shared.chats.read().await;
            let chats = req
                .id
                .into_iter()
                .filter_map(|cid_val| chats_map.get(&cid_val).map(build_tl_chat))
                .collect();
            let res = tl::enums::messages::Chats::Chats(tl::types::messages::Chats { chats });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetChannels::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetChannels::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let ch_map = shared.channels.read().await;
            let chats = req
                .id
                .into_iter()
                .filter_map(|ic| match ic {
                    tl::enums::InputChannel::Channel(c) => {
                        ch_map.get(&c.channel_id).map(build_tl_channel)
                    }
                    _ => None,
                })
                .collect();
            let res = tl::enums::messages::Chats::Chats(tl::types::messages::Chats { chats });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetMessages::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            refresh_expired_file_refs(shared).await;
            let (msgs, chats, users) = build_mock_messages_any_peer(&req.id, shared).await;
            let res = tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
                messages: msgs,
                topics: Vec::new(),
                chats,
                users,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetMessages::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            refresh_expired_file_refs(shared).await;
            let ch_id = match req.channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
            };
            let (msgs, chats, users) = build_mock_messages_for_peer(ch_id, &req.id, shared).await;
            let res = tl::enums::messages::Messages::ChannelMessages(
                tl::types::messages::ChannelMessages {
                    inexact: false,
                    pts: 1,
                    count: msgs.len() as i32,
                    offset_id_offset: None,
                    messages: msgs,
                    topics: Vec::new(),
                    chats,
                    users,
                },
            );
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetHistory::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetHistory::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_history_or_replies(
                req_msg_id,
                &req.peer,
                None,
                req.offset_id,
                req.offset_date,
                req.add_offset,
                req.limit,
                req.max_id,
                req.min_id,
                shared,
            )
            .await
        }
        tl::functions::messages::GetReplies::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetReplies::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            handle_history_or_replies(
                req_msg_id,
                &req.peer,
                Some(req.msg_id),
                req.offset_id,
                req.offset_date,
                req.add_offset,
                req.limit,
                req.max_id,
                req.min_id,
                shared,
            )
            .await
        }
        _ => return None,
    };
    Some(out)
}

async fn handle_resolve_username(
    username: &str,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let target = username.trim_start_matches('@').to_ascii_lowercase();
    let ch_map = shared.channels.read().await;
    if let Some(ch) = ch_map.values().find(|c| {
        c.username
            .as_deref()
            .is_some_and(|u| u.eq_ignore_ascii_case(&target))
    }) {
        let res = tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
            peer: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: ch.id }),
            chats: vec![build_tl_channel(ch)],
            users: Vec::new(),
        });
        return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
    }
    drop(ch_map);
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    if let Some(u) = users_map.values().find(|u| {
        u.username
            .as_deref()
            .is_some_and(|un| un.eq_ignore_ascii_case(&target))
    }) {
        let res = tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
            peer: tl::enums::Peer::User(tl::types::PeerUser { user_id: u.id }),
            chats: Vec::new(),
            users: vec![build_tl_user_with(
                u,
                self_ids.contains(&u.id),
                bot_ids.contains(&u.id),
            )],
        });
        return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
    }
    RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "USERNAME_NOT_OCCUPIED"))
}

async fn handle_get_blocked(
    req: tl::functions::contacts::GetBlocked,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let list = shared.blocked_peers.read().await;
    let total = list.len();
    let start = req.offset.max(0) as usize;
    let limit = req.limit.max(0) as usize;
    let slice: Vec<tl::enums::PeerBlocked> = list
        .iter()
        .skip(start)
        .take(limit)
        .map(|&(kind, id)| {
            let peer_id = match kind {
                2 => tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: id }),
                3 => tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: id }),
                _ => tl::enums::Peer::User(tl::types::PeerUser { user_id: id }),
            };
            tl::enums::PeerBlocked::Blocked(tl::types::PeerBlocked {
                peer_id,
                date: 1_700_000_000,
            })
        })
        .collect();
    let res = if total > limit || start > 0 {
        tl::enums::contacts::Blocked::Slice(tl::types::contacts::BlockedSlice {
            count: total as i32,
            blocked: slice,
            chats: Vec::new(),
            users: Vec::new(),
        })
    } else {
        tl::enums::contacts::Blocked::Blocked(tl::types::contacts::Blocked {
            blocked: slice,
            chats: Vec::new(),
            users: Vec::new(),
        })
    };
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}

async fn handle_get_full_channel(
    req: tl::functions::channels::GetFullChannel,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let ch_id = match req.channel {
        tl::enums::InputChannel::Channel(c) => c.channel_id,
        _ => 0,
    };
    let linked_id = shared
        .channel_linked_chats
        .read()
        .await
        .get(&ch_id)
        .copied();
    let ch_map = shared.channels.read().await;
    let mut chats = Vec::new();
    if let Some(ch) = ch_map.get(&ch_id) {
        chats.push(build_tl_channel(ch));
    }
    if let Some(lid) = linked_id
        && let Some(linked_ch) = ch_map.get(&lid)
    {
        chats.push(build_tl_channel(linked_ch));
    }
    let full = tl::enums::messages::ChatFull::Full(tl::types::messages::ChatFull {
        full_chat: tl::enums::ChatFull::ChannelFull(tl::types::ChannelFull {
            can_view_participants: true,
            can_set_username: false,
            can_set_stickers: false,
            hidden_prehistory: false,
            can_set_location: false,
            has_scheduled: false,
            can_view_stats: false,
            blocked: false,
            can_delete_channel: false,
            antispam: false,
            participants_hidden: false,
            translations_disabled: false,
            stories_pinned_available: false,
            view_forum_as_messages: false,
            restricted_sponsored: false,
            can_view_revenue: false,
            paid_media_allowed: false,
            can_view_stars_revenue: false,
            paid_reactions_available: false,
            stargifts_available: false,
            paid_messages_available: false,
            has_welcome_messages: false,
            id: ch_id,
            about: String::new(),
            participants_count: None,
            admins_count: None,
            kicked_count: None,
            banned_count: None,
            online_count: None,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            chat_photo: tl::enums::Photo::Empty(tl::types::PhotoEmpty { id: 0 }),
            notify_settings: empty_notify_settings(),
            exported_invite: None,
            bot_info: Vec::new(),
            migrated_from_chat_id: None,
            migrated_from_max_id: None,
            pinned_msg_id: None,
            stickerset: None,
            available_min_id: None,
            folder_id: None,
            linked_chat_id: linked_id,
            location: None,
            slowmode_seconds: None,
            slowmode_next_send_date: None,
            stats_dc: None,
            pts: 1,
            call: None,
            ttl_period: None,
            pending_suggestions: None,
            groupcall_default_join_as: None,
            theme_emoticon: None,
            requests_pending: None,
            recent_requesters: None,
            default_send_as: None,
            available_reactions: None,
            reactions_limit: None,
            stories: None,
            wallpaper: None,
            boosts_applied: None,
            boosts_unrestrict: None,
            emojiset: None,
            bot_verification: None,
            stargifts_count: None,
            send_paid_messages_stars: None,
            main_tab: None,
            guard_bot_id: None,
            share_theme: None,
        }),
        chats,
        users: Vec::new(),
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &full.to_bytes()))
}

async fn handle_get_full_chat(
    req: tl::functions::messages::GetFullChat,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let chats_map = shared.chats.read().await;
    let Some(chat_spec) = chats_map.get(&req.chat_id) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "CHAT_ID_INVALID"));
    };
    let chats = vec![build_tl_chat(chat_spec)];
    drop(chats_map);
    let uids = shared
        .chat_participants
        .read()
        .await
        .get(&req.chat_id)
        .cloned()
        .unwrap_or_default();
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;
    let mut participants = Vec::new();
    let mut users = Vec::new();
    for uid in uids {
        if let Some(u) = users_map.get(&uid) {
            participants.push(tl::enums::ChatParticipant::Participant(
                tl::types::ChatParticipant {
                    user_id: uid,
                    inviter_id: self_uid,
                    date: 1_700_000_000,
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
    let full = tl::enums::messages::ChatFull::Full(tl::types::messages::ChatFull {
        full_chat: tl::enums::ChatFull::Full(tl::types::ChatFull {
            can_set_username: false,
            has_scheduled: false,
            translations_disabled: false,
            has_welcome_messages: false,
            id: req.chat_id,
            about: String::new(),
            participants: tl::enums::ChatParticipants::Participants(tl::types::ChatParticipants {
                chat_id: req.chat_id,
                participants,
                version: 1,
            }),
            chat_photo: None,
            notify_settings: empty_notify_settings(),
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
        chats,
        users,
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &full.to_bytes()))
}

async fn handle_get_users(
    req: tl::functions::users::GetUsers,
    auth_key_id: i64,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let mut out_users = Vec::new();
    for iu in req.id {
        match iu {
            tl::enums::InputUser::UserSelf => {
                let auth_cfg = shared.auth_cfg.read().await.clone();
                if auth_cfg.enforce_auth_for_self
                    && !shared
                        .authorized_key_ids
                        .read()
                        .await
                        .contains(&auth_key_id)
                {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        401,
                        "AUTH_KEY_UNREGISTERED",
                    ));
                }
                if let tl::enums::auth::Authorization::Authorization(a) =
                    mock_authorization_with(&auth_cfg)
                {
                    out_users.push(a.user);
                }
            }
            tl::enums::InputUser::User(u) => {
                if let Some(spec) = users_map.get(&u.user_id) {
                    out_users.push(build_tl_user_with(
                        spec,
                        self_ids.contains(&u.user_id),
                        bot_ids.contains(&u.user_id),
                    ));
                }
            }
            _ => {}
        }
    }
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &out_users.to_bytes()))
}
