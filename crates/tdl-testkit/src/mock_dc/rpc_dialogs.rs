use std::collections::HashSet;
use std::sync::Arc;

use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};

use crate::crypto_server::{encode_rpc_error, encode_rpc_result};

use super::rpc_auth::mock_authorization_with;
use super::rpc_media::refresh_expired_file_refs;
use super::state::MockClusterShared;
use super::transport::{LEGACY_CHANNELS_GET_FORUM_TOPICS_CID, RpcDispatchOutcome};
use super::types::{MockChannelSpec, MockChatSpec, MockMessageSpec, MockUserSpec};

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
            let target = req.username.trim_start_matches('@').to_ascii_lowercase();
            let ch_map = shared.channels.read().await;
            if let Some(ch) = ch_map.values().find(|c| {
                c.username
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(&target))
            }) {
                let res =
                    tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
                        peer: tl::enums::Peer::Channel(tl::types::PeerChannel {
                            channel_id: ch.id,
                        }),
                        chats: vec![build_tl_channel(ch)],
                        users: Vec::new(),
                    });
                return Some(RpcDispatchOutcome::Reply(encode_rpc_result(
                    req_msg_id,
                    &res.to_bytes(),
                )));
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
                let res =
                    tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
                        peer: tl::enums::Peer::User(tl::types::PeerUser { user_id: u.id }),
                        chats: Vec::new(),
                        users: vec![build_tl_user_with(
                            u,
                            self_ids.contains(&u.id),
                            bot_ids.contains(&u.id),
                        )],
                    });
                return Some(RpcDispatchOutcome::Reply(encode_rpc_result(
                    req_msg_id,
                    &res.to_bytes(),
                )));
            }
            RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "USERNAME_NOT_OCCUPIED"))
        }
        tl::functions::contacts::GetBlocked::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::contacts::GetBlocked::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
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
            let Ok(flags) = u32::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let Ok(channel) = tl::enums::InputChannel::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let q = if flags & 1 != 0 {
                let Ok(s) = String::deserialize(cur) else {
                    return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "BAD_REQUEST",
                    )));
                };
                Some(s)
            } else {
                None
            };
            let Ok(_offset_date) = i32::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let Ok(_offset_id) = i32::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let Ok(offset_topic) = i32::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let Ok(limit) = i32::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let peer_id = match channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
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
        tl::functions::messages::GetFullChat::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetFullChat::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let chats_map = shared.chats.read().await;
            let Some(chat_spec) = chats_map.get(&req.chat_id) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "CHAT_ID_INVALID",
                )));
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
                    participants: tl::enums::ChatParticipants::Participants(
                        tl::types::ChatParticipants {
                            chat_id: req.chat_id,
                            participants,
                            version: 1,
                        },
                    ),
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
                            return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                                req_msg_id,
                                401,
                                "AUTH_KEY_UNREGISTERED",
                            )));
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

#[allow(clippy::too_many_arguments)]
async fn handle_history_or_replies(
    req_msg_id: i64,
    peer: &tl::enums::InputPeer,
    reply_thread_id: Option<i32>,
    offset_id: i32,
    offset_date: i32,
    add_offset: i32,
    limit: i32,
    max_id: i32,
    min_id: i32,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    refresh_expired_file_refs(shared).await;
    let self_uid = shared.auth_cfg.read().await.user_id;
    let target_peer = extract_input_peer_id_with_self(peer, self_uid);
    let is_channel_peer = match target_peer {
        Some(pid) => {
            matches!(peer, tl::enums::InputPeer::Channel(_))
                || shared.channels.read().await.contains_key(&pid)
        }
        None => false,
    };
    let (msgs, total, chats, users) = query_mock_history(
        target_peer,
        reply_thread_id,
        offset_id,
        offset_date,
        add_offset,
        limit,
        max_id,
        min_id,
        shared,
    )
    .await;
    let res = if is_channel_peer {
        tl::enums::messages::Messages::ChannelMessages(tl::types::messages::ChannelMessages {
            inexact: false,
            pts: 1,
            count: total as i32,
            offset_id_offset: None,
            messages: msgs,
            topics: Vec::new(),
            chats,
            users,
        })
    } else {
        tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
            messages: msgs,
            topics: Vec::new(),
            chats,
            users,
        })
    };
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}

async fn handle_get_participants(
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

pub(super) fn participant_bucket_for_filter(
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

async fn handle_forum_topics_query(
    peer_id: i64,
    q: Option<&str>,
    topic_ids: Option<&HashSet<i32>>,
    offset_topic: i32,
    limit: i32,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::ForumTopics {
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

    tl::enums::messages::ForumTopics::Topics(tl::types::messages::ForumTopics {
        order_by_create_date: false,
        count: total as i32,
        topics,
        messages: Vec::new(),
        chats,
        users: Vec::new(),
        pts: 1,
    })
}

async fn build_mock_messages_for_peer(
    peer_id: i64,
    input_ids: &[tl::enums::InputMessage],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let specs: Vec<MockMessageSpec> = input_ids
        .iter()
        .filter_map(|im| match im {
            tl::enums::InputMessage::Id(m) => map.get(&(peer_id, m.id)).cloned(),
            tl::enums::InputMessage::ReplyTo(m) => map
                .values()
                .find(|s| {
                    s.peer_id == peer_id
                        && extras
                            .get(&(s.peer_id, s.id))
                            .is_some_and(|e| e.reply_to_msg_id == Some(m.id))
                })
                .or_else(|| map.get(&(peer_id, m.id)))
                .cloned(),
            _ => None,
        })
        .collect();
    drop(extras);
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

async fn build_mock_messages_any_peer(
    input_ids: &[tl::enums::InputMessage],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let specs: Vec<MockMessageSpec> = input_ids
        .iter()
        .filter_map(|im| match im {
            tl::enums::InputMessage::Id(m) => map.values().find(|s| s.id == m.id).cloned(),
            tl::enums::InputMessage::ReplyTo(m) => map
                .values()
                .find(|s| {
                    extras
                        .get(&(s.peer_id, s.id))
                        .is_some_and(|e| e.reply_to_msg_id == Some(m.id))
                })
                .or_else(|| map.values().find(|s| s.id == m.id))
                .cloned(),
            _ => None,
        })
        .collect();
    drop(extras);
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

#[allow(clippy::too_many_arguments)]
async fn query_mock_history(
    peer_id: Option<i64>,
    reply_thread_id: Option<i32>,
    offset_id: i32,
    offset_date: i32,
    add_offset: i32,
    limit: i32,
    max_id: i32,
    min_id: i32,
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    usize,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let mut specs: Vec<MockMessageSpec> = map
        .values()
        .filter(|spec| {
            if let Some(pid) = peer_id
                && spec.peer_id != pid
            {
                return false;
            }
            let ex = extras.get(&(spec.peer_id, spec.id));
            if let Some(tid) = reply_thread_id {
                let matches_reply = ex.is_some_and(|e| {
                    e.reply_to_top_id == Some(tid) || e.reply_to_msg_id == Some(tid)
                });
                if !matches_reply {
                    return false;
                }
            }
            let date = ex.and_then(|e| e.date).unwrap_or(1_700_000_000);
            if offset_id > 0 && spec.id >= offset_id {
                return false;
            }
            if offset_date > 0 && date >= offset_date {
                return false;
            }
            if max_id > 0 && spec.id >= max_id {
                return false;
            }
            if min_id > 0 && spec.id <= min_id {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    drop(extras);
    drop(map);

    specs.sort_by_key(|b| std::cmp::Reverse(b.id));
    let total = specs.len();
    let skip = add_offset.max(0) as usize;
    let take = if limit > 0 { limit as usize } else { 100 };
    let sliced: Vec<MockMessageSpec> = specs.into_iter().skip(skip).take(take).collect();
    let (msgs, chats, users) = render_mock_messages_with_peers(&sliced, shared).await;
    (msgs, total, chats, users)
}

async fn render_mock_messages_with_peers(
    specs: &[MockMessageSpec],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let files = shared.files.read().await;
    let per_file_meta = shared.per_file_meta.read().await;
    let extras = shared.message_extras.read().await;
    let fresh_ref = shared.fresh_file_ref.read().await.clone();
    let channels = shared.channels.read().await;
    let forbidden_channels = shared.forbidden_channels.read().await;
    let chats_map = shared.chats.read().await;
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;

    let mut seen_chats = HashSet::new();
    let mut seen_users = HashSet::new();
    let mut tl_chats = Vec::new();
    let mut tl_users = Vec::new();

    let messages = specs
        .iter()
        .map(|spec| {
            let ex = extras
                .get(&(spec.peer_id, spec.id))
                .cloned()
                .unwrap_or_default();
            let date = ex.date.unwrap_or(1_700_000_000);
            let from_id = ex.from_id.map(|uid| {
                if seen_users.insert(uid)
                    && let Some(u) = users_map.get(&uid)
                {
                    tl_users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&uid),
                        bot_ids.contains(&uid),
                    ));
                }
                tl::enums::Peer::User(tl::types::PeerUser { user_id: uid })
            });

            let (peer_id, is_post) = if let Some(ch) = channels.get(&spec.peer_id) {
                if seen_chats.insert(ch.id) {
                    tl_chats.push(build_tl_channel(ch));
                }
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    ch.broadcast,
                )
            } else if let Some(title) = forbidden_channels.get(&spec.peer_id) {
                if seen_chats.insert(spec.peer_id) {
                    tl_chats.push(build_forbidden_channel(spec.peer_id, title.clone()));
                }
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    true,
                )
            } else if let Some(ch) = chats_map.get(&spec.peer_id) {
                if seen_chats.insert(ch.id) {
                    tl_chats.push(build_tl_chat(ch));
                }
                (
                    tl::enums::Peer::Chat(tl::types::PeerChat {
                        chat_id: spec.peer_id,
                    }),
                    false,
                )
            } else if users_map.contains_key(&spec.peer_id) || spec.peer_id == self_uid {
                if seen_users.insert(spec.peer_id)
                    && let Some(u) = users_map.get(&spec.peer_id)
                {
                    tl_users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&spec.peer_id),
                        bot_ids.contains(&spec.peer_id),
                    ));
                }
                (
                    tl::enums::Peer::User(tl::types::PeerUser {
                        user_id: spec.peer_id,
                    }),
                    false,
                )
            } else {
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    true,
                )
            };

            let reply_to = if ex.reply_to_msg_id.is_some() || ex.reply_to_top_id.is_some() {
                Some(tl::enums::MessageReplyHeader::Header(
                    tl::types::MessageReplyHeader {
                        reply_to_scheduled: false,
                        forum_topic: ex.forum_topic || ex.reply_to_top_id.is_some(),
                        quote: false,
                        reply_to_ephemeral: false,
                        reply_to_msg_id: ex.reply_to_msg_id,
                        reply_to_peer_id: None,
                        reply_from: None,
                        reply_media: None,
                        reply_to_top_id: ex.reply_to_top_id,
                        quote_text: None,
                        quote_entities: None,
                        quote_offset: None,
                        todo_item_id: None,
                        poll_option: None,
                        quote_rich: None,
                    },
                ))
            } else {
                None
            };
            if ex.service {
                return tl::enums::Message::Service(tl::types::MessageService {
                    out: false,
                    mentioned: false,
                    media_unread: false,
                    reactions_are_possible: false,
                    silent: false,
                    post: false,
                    legacy: false,
                    id: spec.id,
                    from_id,
                    peer_id,
                    saved_peer_id: None,
                    reply_to,
                    date,
                    action: tl::enums::MessageAction::Empty,
                    reactions: None,
                    ttl_period: None,
                });
            }

            let effective_file_ref = per_file_meta
                .get(&spec.file_id)
                .and_then(|m| m.file_ref.clone())
                .unwrap_or_else(|| fresh_ref.clone());
            let effective_dc_id = per_file_meta
                .get(&spec.file_id)
                .and_then(|m| m.dc_id)
                .unwrap_or(spec.dc_id);

            let media = if !ex.has_media {
                None
            } else if ex.is_photo {
                let file_size = files
                    .get(&spec.file_id)
                    .map(|v| v.len() as i32)
                    .unwrap_or(1024);
                let photo = tl::enums::Photo::Photo(tl::types::Photo {
                    has_stickers: false,
                    id: spec.file_id,
                    access_hash: spec.file_id * 111,
                    file_reference: effective_file_ref,
                    date,
                    sizes: vec![tl::enums::PhotoSize::Size(tl::types::PhotoSize {
                        r#type: "w".to_string(),
                        w: 800,
                        h: 600,
                        size: file_size,
                    })],
                    video_sizes: None,
                    dc_id: effective_dc_id,
                });
                Some(tl::enums::MessageMedia::Photo(
                    tl::types::MessageMediaPhoto {
                        live_photo: false,
                        spoiler: false,
                        photo: Some(photo),
                        ttl_seconds: None,
                        video: None,
                    },
                ))
            } else {
                let file_size = files
                    .get(&spec.file_id)
                    .map(|v| v.len() as i64)
                    .unwrap_or(524_288);
                let mime_type = ex
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let doc = tl::enums::Document::Document(tl::types::Document {
                    id: spec.file_id,
                    access_hash: spec.file_id * 111,
                    file_reference: effective_file_ref,
                    date,
                    mime_type,
                    size: file_size,
                    thumbs: None,
                    video_thumbs: None,
                    dc_id: effective_dc_id,
                    attributes: vec![tl::enums::DocumentAttribute::Filename(
                        tl::types::DocumentAttributeFilename {
                            file_name: spec.file_name.clone(),
                        },
                    )],
                });
                Some(tl::enums::MessageMedia::Document(
                    tl::types::MessageMediaDocument {
                        nopremium: false,
                        spoiler: false,
                        video: false,
                        round: false,
                        voice: false,
                        document: Some(doc),
                        alt_documents: None,
                        video_cover: None,
                        video_timestamp: None,
                        ttl_seconds: None,
                    },
                ))
            };

            build_tl_message(
                spec.id,
                peer_id,
                from_id,
                reply_to,
                date,
                spec.text.clone(),
                media,
                is_post,
                ex.noforwards,
                ex.views,
                ex.forwards,
                spec.grouped_id,
            )
        })
        .collect();

    (messages, tl_chats, tl_users)
}

async fn handle_get_dialogs(
    req: tl::functions::messages::GetDialogs,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::Dialogs {
    let channels = shared.channels.read().await;
    let unjoined = shared.unjoined_channels.read().await;
    let chats = shared.chats.read().await;
    let users = shared.users.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let forbidden = shared.forbidden_channels.read().await;
    let msgs_map = shared.messages.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;

    #[derive(Clone)]
    enum EntryKind {
        Channel(MockChannelSpec),
        ForbiddenChannel(i64, String),
        Chat(MockChatSpec),
        User(MockUserSpec),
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
    let offset_peer_id = extract_input_peer_id_with_self(&req.offset_peer, self_uid);
    let start_idx = offset_peer_id.map_or(0, |pid| {
        entries
            .iter()
            .position(|(id, _)| *id == pid)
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
        let top_msg = msgs_map
            .values()
            .filter(|m| m.peer_id == peer_id)
            .map(|m| m.id)
            .max()
            .unwrap_or(1);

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

fn empty_notify_settings() -> tl::enums::PeerNotifySettings {
    tl::enums::PeerNotifySettings::Settings(tl::types::PeerNotifySettings {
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
    })
}

pub(super) fn extract_input_peer_id_with_self(
    peer: &tl::enums::InputPeer,
    self_uid: i64,
) -> Option<i64> {
    match peer {
        tl::enums::InputPeer::User(u) => Some(u.user_id),
        tl::enums::InputPeer::Chat(c) => Some(c.chat_id),
        tl::enums::InputPeer::Channel(c) => Some(c.channel_id),
        tl::enums::InputPeer::UserFromMessage(u) => Some(u.user_id),
        tl::enums::InputPeer::ChannelFromMessage(c) => Some(c.channel_id),
        tl::enums::InputPeer::PeerSelf => Some(self_uid),
        tl::enums::InputPeer::Empty => None,
    }
}

fn build_forbidden_channel(id: i64, title: String) -> tl::enums::Chat {
    tl::enums::Chat::ChannelForbidden(tl::types::ChannelForbidden {
        broadcast: true,
        megagroup: false,
        monoforum: false,
        id,
        access_hash: 0,
        title,
        until_date: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_tl_message(
    id: i32,
    peer_id: tl::enums::Peer,
    from_id: Option<tl::enums::Peer>,
    reply_to: Option<tl::enums::MessageReplyHeader>,
    date: i32,
    message: String,
    media: Option<tl::enums::MessageMedia>,
    is_post: bool,
    noforwards: bool,
    views: Option<i32>,
    forwards: Option<i32>,
    grouped_id: Option<i64>,
) -> tl::enums::Message {
    tl::enums::Message::Message(tl::types::Message {
        out: false,
        mentioned: false,
        media_unread: false,
        silent: false,
        post: is_post,
        from_scheduled: false,
        legacy: false,
        edit_hide: false,
        pinned: false,
        noforwards,
        invert_media: false,
        offline: false,
        video_processing_pending: false,
        paid_suggested_post_stars: false,
        paid_suggested_post_ton: false,
        id,
        from_id,
        from_boosts_applied: None,
        from_rank: None,
        peer_id,
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        reply_to,
        date,
        message,
        media,
        reply_markup: None,
        entities: None,
        views,
        forwards,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id,
        reactions: None,
        restriction_reason: None,
        ttl_period: None,
        quick_reply_shortcut_id: None,
        effect: None,
        factcheck: None,
        report_delivery_until_date: None,
        paid_message_stars: None,
        suggested_post: None,
        schedule_repeat_period: None,
        summary_from_language: None,
        rich_message: None,
    })
}

pub(super) fn build_tl_user_with(
    spec: &MockUserSpec,
    is_self: bool,
    is_bot: bool,
) -> tl::enums::User {
    tl::enums::User::User(tl::types::User {
        is_self,
        contact: false,
        mutual_contact: false,
        deleted: false,
        bot: is_bot,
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
        id: spec.id,
        access_hash: Some(spec.access_hash),
        first_name: spec.first_name.clone(),
        last_name: spec.last_name.clone(),
        username: spec.username.clone(),
        phone: spec.phone.clone(),
        photo: spec.photo_id.map(|(photo_id, dc_id)| {
            tl::enums::UserProfilePhoto::Photo(tl::types::UserProfilePhoto {
                has_video: false,
                personal: false,
                photo_id,
                stripped_thumb: None,
                dc_id,
            })
        }),
        status: None,
        bot_info_version: is_bot.then_some(1),
        restriction_reason: None,
        bot_inline_placeholder: None,
        lang_code: Some("en".to_string()),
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

pub(super) fn build_tl_chat(spec: &MockChatSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Chat(tl::types::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: spec.noforwards,
        id: spec.id,
        title: spec.title.clone(),
        photo,
        participants_count: 10,
        date: 1_700_000_000,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    })
}

pub(super) fn build_tl_channel(spec: &MockChannelSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Channel(tl::types::Channel {
        creator: false,
        left: false,
        broadcast: spec.broadcast,
        verified: false,
        megagroup: spec.megagroup,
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
        noforwards: spec.noforwards,
        join_to_send: false,
        join_request: false,
        forum: spec.forum,
        stories_hidden: false,
        stories_hidden_min: false,
        stories_unavailable: true,
        signature_profiles: false,
        autotranslation: false,
        broadcast_messages_allowed: false,
        monoforum: false,
        forum_tabs: false,
        in_news: false,
        forum_sidebar: false,
        id: spec.id,
        access_hash: Some(spec.access_hash),
        title: spec.title.clone(),
        username: spec.username.clone(),
        photo,
        date: 1_700_000_000,
        restriction_reason: None,
        admin_rights: None,
        banned_rights: None,
        default_banned_rights: None,
        participants_count: Some(100),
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
    })
}
