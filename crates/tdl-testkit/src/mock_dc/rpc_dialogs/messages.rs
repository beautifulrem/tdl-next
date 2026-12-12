use std::collections::HashSet;
use std::sync::Arc;

use grammers_tl_types::{self as tl, Serializable};
use tdl_protocol::PeerIdKind;

use crate::crypto_server::encode_rpc_result;
use crate::mock_dc::rpc_media::refresh_expired_file_refs;
use crate::mock_dc::state::MockClusterShared;
use crate::mock_dc::transport::RpcDispatchOutcome;
use crate::mock_dc::types::{MockFileMeta, MockMessageExtras, MockMessageSpec};

use super::tl_builders::{
    build_forbidden_channel, build_tl_channel, build_tl_chat, build_tl_message, build_tl_user_with,
    extract_input_peer_id_with_self,
};

// Seeded messages carry a raw ID. Resolve its type with the same precedence
// used when rendering the message, including unregistered channel fixtures.
async fn message_peer_kind(shared: &MockClusterShared, id: i64, self_uid: i64) -> PeerIdKind {
    if shared.channels.read().await.contains_key(&id)
        || shared.forbidden_channels.read().await.contains_key(&id)
    {
        PeerIdKind::Channel
    } else if shared.chats.read().await.contains_key(&id) {
        PeerIdKind::Chat
    } else if id == self_uid || shared.users.read().await.contains_key(&id) {
        PeerIdKind::User
    } else {
        PeerIdKind::Channel
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
pub(super) async fn handle_history_or_replies(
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
    let kind = match peer {
        tl::enums::InputPeer::Channel(_) | tl::enums::InputPeer::ChannelFromMessage(_) => {
            PeerIdKind::Channel
        }
        tl::enums::InputPeer::Chat(_) => PeerIdKind::Chat,
        _ => PeerIdKind::User,
    };
    let is_channel_peer = kind == PeerIdKind::Channel;
    let target_peer = match extract_input_peer_id_with_self(peer, self_uid) {
        Some(id) if message_peer_kind(shared, id, self_uid).await == kind => Some(id),
        _ => None,
    };
    // Replies to a broadcast post live in the linked discussion, while forum
    // topics and ordinary history belong to the requested peer itself.
    let history_peer = if let (Some(id), Some(_)) = (target_peer, reply_thread_id) {
        let broadcast = shared
            .channels
            .read()
            .await
            .get(&id)
            .is_some_and(|ch| ch.broadcast);
        if broadcast {
            shared
                .channel_linked_chats
                .read()
                .await
                .get(&id)
                .copied()
                .or(target_peer)
        } else {
            target_peer
        }
    } else {
        target_peer
    };
    let (msgs, total, chats, users) = query_mock_history(
        history_peer,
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

pub(super) async fn build_mock_messages(
    peer_id: Option<i64>,
    input_ids: &[tl::enums::InputMessage],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    // messages.getMessages uses account-wide IDs for users and basic groups.
    // Channel IDs are local to each channel. Match the rendering precedence
    // below, including unknown peers rendered as channels.
    if let Some(id) = peer_id {
        let self_uid = shared.auth_cfg.read().await.user_id;
        if message_peer_kind(shared, id, self_uid).await != PeerIdKind::Channel {
            return (Vec::new(), Vec::new(), Vec::new());
        }
    }
    let mut non_channels = HashSet::new();
    if peer_id.is_none() {
        non_channels.extend(shared.chats.read().await.keys().copied());
        non_channels.extend(shared.users.read().await.keys().copied());
        non_channels.insert(shared.auth_cfg.read().await.user_id);
        let channels = shared.channels.read().await;
        let forbidden = shared.forbidden_channels.read().await;
        non_channels.retain(|id| !channels.contains_key(id) && !forbidden.contains_key(id));
    }
    let matches_peer = |id| peer_id.map_or_else(|| non_channels.contains(&id), |pid| id == pid);
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let specs: Vec<MockMessageSpec> = input_ids
        .iter()
        .filter_map(|im| {
            let lookup_by_id = |id: i32| match peer_id {
                Some(pid) => map.get(&(pid, id)),
                None => map.values().find(|s| s.id == id && matches_peer(s.peer_id)),
            };
            match im {
                tl::enums::InputMessage::Id(m) => lookup_by_id(m.id).cloned(),
                tl::enums::InputMessage::ReplyTo(m) => map
                    .values()
                    .find(|s| {
                        matches_peer(s.peer_id)
                            && extras
                                .get(&(s.peer_id, s.id))
                                .is_some_and(|e| e.reply_to_msg_id == Some(m.id))
                    })
                    .or_else(|| lookup_by_id(m.id))
                    .cloned(),
                _ => None,
            }
        })
        .collect();
    drop(extras);
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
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
            if peer_id != Some(spec.peer_id) {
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

fn build_mock_reply_header(ex: &MockMessageExtras) -> Option<tl::enums::MessageReplyHeader> {
    if ex.reply_to_msg_id.is_none() && ex.reply_to_top_id.is_none() {
        return None;
    }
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
}

fn build_mock_message_media(
    spec: &MockMessageSpec,
    ex: &MockMessageExtras,
    date: i32,
    files: &std::collections::HashMap<i64, Vec<u8>>,
    per_file_meta: &std::collections::HashMap<i64, MockFileMeta>,
    fresh_ref: &[u8],
) -> Option<tl::enums::MessageMedia> {
    if !ex.has_media {
        return None;
    }
    let meta = per_file_meta.get(&spec.file_id);
    let effective_file_ref = meta
        .and_then(|m| m.file_ref.clone())
        .unwrap_or_else(|| fresh_ref.to_vec());
    let effective_dc_id = meta.and_then(|m| m.dc_id).unwrap_or(spec.dc_id);
    if ex.is_photo {
        let file_size = files.get(&spec.file_id).map_or(1024, |v| v.len() as i32);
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
        return Some(tl::enums::MessageMedia::Photo(
            tl::types::MessageMediaPhoto {
                live_photo: false,
                spoiler: false,
                photo: Some(photo),
                ttl_seconds: None,
                video: None,
            },
        ));
    }
    let file_size = files.get(&spec.file_id).map_or(524_288, |v| v.len() as i64);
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
    let mut record_user = |uid: i64| {
        if seen_users.insert(uid)
            && let Some(u) = users_map.get(&uid)
        {
            tl_users.push(build_tl_user_with(
                u,
                self_ids.contains(&uid),
                bot_ids.contains(&uid),
            ));
        }
    };

    let messages = specs
        .iter()
        .map(|spec| {
            let ex = extras
                .get(&(spec.peer_id, spec.id))
                .cloned()
                .unwrap_or_default();
            let date = ex.date.unwrap_or(1_700_000_000);
            let from_id = ex.from_id.map(|uid| {
                record_user(uid);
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
                record_user(spec.peer_id);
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

            let reply_to = build_mock_reply_header(&ex);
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

            let media =
                build_mock_message_media(spec, &ex, date, &files, &per_file_meta, &fresh_ref);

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
