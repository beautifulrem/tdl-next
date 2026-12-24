use std::collections::HashSet;

use grammers_tl_types::{self as tl, Serializable};
use tdl_protocol::PeerIdKind;

use crate::crypto_server::encode_rpc_result;
use crate::mock_dc::rpc_media::refresh_expired_file_refs;
use crate::mock_dc::state::{MockClusterShared, SeededMessage, file_access_hash};
use crate::mock_dc::transport::RpcDispatchOutcome;
use crate::mock_dc::types::{MockFileMeta, MockMessageExtras, MockMessageSpec};

use super::tl_builders::{
    build_forbidden_channel, build_tl_channel, build_tl_chat, build_tl_message, build_tl_user_with,
    input_peer_key,
};

// Seeded messages carry a raw ID. Resolve its type with the same precedence
// used when rendering the message, including unregistered channel fixtures.
pub(in crate::mock_dc) async fn message_peer_kind(
    shared: &MockClusterShared,
    id: i64,
    self_uid: i64,
) -> PeerIdKind {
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
    shared: &MockClusterShared,
) -> RpcDispatchOutcome {
    refresh_expired_file_refs(shared).await;
    let self_uid = shared.auth_cfg.read().await.user_id;
    let target_peer = input_peer_key(peer, self_uid);
    let is_channel_peer = matches!(target_peer, Some((PeerIdKind::Channel, _)));
    // Replies to a broadcast post live in the linked discussion, while forum
    // topics and ordinary history belong to the requested peer itself.
    let history_peer =
        if let (Some((PeerIdKind::Channel, id)), Some(_)) = (target_peer, reply_thread_id) {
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
                    .map(|linked| (PeerIdKind::Channel, linked))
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
    shared: &MockClusterShared,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    // messages.getMessages uses account-wide IDs for users and basic groups.
    // Channel IDs are local to each channel. Match the rendering precedence
    // below, including unknown peers rendered as channels.
    let inferred = if let Some(id) = peer_id {
        let self_uid = shared.auth_cfg.read().await.user_id;
        Some(message_peer_kind(shared, id, self_uid).await)
    } else {
        None
    };
    let mut non_channels = HashSet::new();
    if peer_id.is_none() {
        non_channels.extend(shared.chats.read().await.keys().copied());
        non_channels.extend(shared.users.read().await.keys().copied());
        non_channels.insert(shared.auth_cfg.read().await.user_id);
        let channels = shared.channels.read().await;
        let forbidden = shared.forbidden_channels.read().await;
        non_channels.retain(|id| !channels.contains_key(id) && !forbidden.contains_key(id));
    }
    let map = shared.messages.read().await;
    let order = |m: &&SeededMessage| {
        (
            m.spec.peer_id,
            m.kind.is_none(),
            m.kind.map(PeerIdKind::as_str),
        )
    };
    let lookup_by_id = |id: i32| match peer_id.zip(inferred) {
        Some((pid, owner)) => map.get(PeerIdKind::Channel, pid, owner, id),
        None => map
            .account_histories(&non_channels)
            .filter_map(|rows| rows.get(&id))
            .min_by_key(order),
    };
    let lookup_reply = |id: i32| match peer_id.zip(inferred) {
        Some((pid, owner)) => map
            .history(PeerIdKind::Channel, pid, owner)
            .find(|m| m.extras.reply_to_msg_id == Some(id)),
        None => map
            .account_histories(&non_channels)
            .filter_map(|rows| rows.values().find(|m| m.extras.reply_to_msg_id == Some(id)))
            .min_by_key(order),
    };
    let specs: Vec<_> = input_ids
        .iter()
        .filter_map(|im| match im {
            tl::enums::InputMessage::Id(m) => lookup_by_id(m.id),
            tl::enums::InputMessage::ReplyTo(m) => {
                lookup_reply(m.id).or_else(|| lookup_by_id(m.id))
            }
            _ => None,
        })
        .cloned()
        .collect();
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
async fn query_mock_history(
    peer: Option<(PeerIdKind, i64)>,
    reply_thread_id: Option<i32>,
    offset_id: i32,
    offset_date: i32,
    add_offset: i32,
    limit: i32,
    max_id: i32,
    min_id: i32,
    shared: &MockClusterShared,
) -> (
    Vec<tl::enums::Message>,
    usize,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let Some((kind, peer_id)) = peer else {
        return (Vec::new(), 0, Vec::new(), Vec::new());
    };
    let self_uid = shared.auth_cfg.read().await.user_id;
    let inferred = message_peer_kind(shared, peer_id, self_uid).await;
    let map = shared.messages.read().await;
    let mut specs: Vec<_> = map
        .history(kind, peer_id, inferred)
        .filter(|message| {
            let ex = &message.extras;
            if let Some(tid) = reply_thread_id
                && ex.reply_to_top_id != Some(tid)
                && ex.reply_to_msg_id != Some(tid)
            {
                return false;
            }
            let date = ex.date.unwrap_or(1_700_000_000);
            offset_date <= 0 || date < offset_date
        })
        .collect();

    specs.sort_by_key(|b| std::cmp::Reverse(b.spec.id));
    let total = specs.len();
    // Telegram applies relative offsets to positions in the unfiltered
    // history, then filters the selected page by its exclusive ID bounds.
    let cursor = specs.partition_point(|m| offset_id > 0 && m.spec.id >= offset_id);
    let skip = cursor.saturating_add_signed(add_offset as isize);
    let take = if limit > 0 { limit as usize } else { 100 };
    let sliced: Vec<_> = specs
        .into_iter()
        .skip(skip)
        .take(take)
        .filter(|m| (max_id <= 0 || m.spec.id < max_id) && (min_id <= 0 || m.spec.id > min_id))
        .cloned()
        .collect();
    drop(map);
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

fn video_attribute(height: i32) -> tl::enums::DocumentAttribute {
    tl::enums::DocumentAttribute::Video(tl::types::DocumentAttributeVideo {
        round_message: false,
        supports_streaming: true,
        nosound: false,
        duration: 1.0,
        w: height * 16 / 9,
        h: height,
        preload_prefix_size: None,
        video_start_ts: None,
        video_codec: None,
    })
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
    let effective_ref_and_dc = |id: i64| {
        let meta = per_file_meta.get(&id);
        let file_ref = meta
            .and_then(|m| m.file_ref.clone())
            .unwrap_or_else(|| fresh_ref.to_vec());
        (file_ref, meta.and_then(|m| m.dc_id).unwrap_or(spec.dc_id))
    };
    if ex.is_photo {
        let (file_reference, dc_id) = effective_ref_and_dc(spec.file_id);
        let file_size = files.get(&spec.file_id).map_or(1024, |v| v.len() as i32);
        let photo = tl::enums::Photo::Photo(tl::types::Photo {
            has_stickers: false,
            id: spec.file_id,
            access_hash: file_access_hash(spec.file_id),
            file_reference,
            date,
            sizes: vec![tl::enums::PhotoSize::Size(tl::types::PhotoSize {
                r#type: "w".to_string(),
                w: 800,
                h: 600,
                size: file_size,
            })],
            video_sizes: None,
            dc_id,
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
    let document = |id: i64, mime_type: String, attributes| {
        let (file_reference, dc_id) = effective_ref_and_dc(id);
        tl::enums::Document::Document(tl::types::Document {
            id,
            access_hash: file_access_hash(id),
            file_reference,
            date,
            mime_type,
            size: files.get(&id).map_or(524_288, |v| v.len() as i64),
            thumbs: None,
            video_thumbs: None,
            dc_id,
            attributes,
        })
    };
    let mut attributes = vec![tl::enums::DocumentAttribute::Filename(
        tl::types::DocumentAttributeFilename {
            file_name: spec.file_name.clone(),
        },
    )];
    attributes.extend(ex.video_height.map(video_attribute));
    let mime_type = ex
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let doc = document(spec.file_id, mime_type, attributes);
    let alt_documents: Vec<_> = ex
        .alt_videos
        .iter()
        .map(|&(id, height)| document(id, "video/mp4".to_string(), vec![video_attribute(height)]))
        .collect();
    Some(tl::enums::MessageMedia::Document(
        tl::types::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: false,
            document: Some(doc),
            alt_documents: (!alt_documents.is_empty()).then_some(alt_documents),
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        },
    ))
}

async fn render_mock_messages_with_peers(
    specs: &[SeededMessage],
    shared: &MockClusterShared,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let files = shared.files.read().await;
    let per_file_meta = shared.per_file_meta.read().await;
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
        .map(|message| {
            let spec = &message.spec;
            let ex = &message.extras;
            let date = ex.date.unwrap_or(1_700_000_000);
            let from_id = ex.from_id.map(|uid| {
                record_user(uid);
                tl::enums::Peer::User(tl::types::PeerUser { user_id: uid })
            });

            let id = spec.peer_id;
            let kind = message.kind.unwrap_or_else(|| {
                if channels.contains_key(&id) || forbidden_channels.contains_key(&id) {
                    PeerIdKind::Channel
                } else if chats_map.contains_key(&id) {
                    PeerIdKind::Chat
                } else if users_map.contains_key(&id) || id == self_uid {
                    PeerIdKind::User
                } else {
                    PeerIdKind::Channel
                }
            });
            let (peer_id, is_post) = match kind {
                PeerIdKind::Channel => {
                    let channel = channels.get(&id);
                    if seen_chats.insert((kind, id)) {
                        if let Some(ch) = channel {
                            tl_chats.push(build_tl_channel(ch));
                        } else if let Some(title) = forbidden_channels.get(&id) {
                            tl_chats.push(build_forbidden_channel(id, title.clone()));
                        }
                    }
                    (
                        tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: id }),
                        channel.is_none_or(|ch| ch.broadcast),
                    )
                }
                PeerIdKind::Chat => {
                    if seen_chats.insert((kind, id))
                        && let Some(chat) = chats_map.get(&id)
                    {
                        tl_chats.push(build_tl_chat(chat));
                    }
                    (
                        tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: id }),
                        false,
                    )
                }
                PeerIdKind::User => {
                    record_user(id);
                    (
                        tl::enums::Peer::User(tl::types::PeerUser { user_id: id }),
                        false,
                    )
                }
            };

            let reply_to = build_mock_reply_header(ex);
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
                build_mock_message_media(spec, ex, date, &files, &per_file_meta, &fresh_ref);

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
