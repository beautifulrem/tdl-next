use std::sync::Arc;
use std::sync::atomic::Ordering;

use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};

use crate::crypto_server::{encode_rpc_error, encode_rpc_result};

use super::faults::format_flood_wait_message;
use super::state::MockClusterShared;
use super::transport::RpcDispatchOutcome;
use super::types::{MockSentEntity, MockSentRecord};

pub(super) async fn try_dispatch_send(
    cid: u32,
    cur: &mut Cursor<'_>,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> Option<RpcDispatchOutcome> {
    let out = match cid {
        tl::functions::messages::UploadMedia::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::UploadMedia::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let media = match req.media {
                tl::enums::InputMedia::UploadedPhoto(_) => {
                    tl::enums::MessageMedia::Photo(tl::types::MessageMediaPhoto {
                        spoiler: false,
                        live_photo: false,
                        photo: Some(tl::enums::Photo::Photo(tl::types::Photo {
                            has_stickers: false,
                            id: 9_000_000_001,
                            access_hash: 1,
                            file_reference: vec![1, 2, 3],
                            date: 1_700_000_000,
                            sizes: Vec::new(),
                            video_sizes: None,
                            dc_id: 1,
                        })),
                        ttl_seconds: None,
                        video: None,
                    })
                }
                tl::enums::InputMedia::UploadedDocument(_) => {
                    tl::enums::MessageMedia::Document(tl::types::MessageMediaDocument {
                        nopremium: false,
                        spoiler: false,
                        video: false,
                        round: false,
                        voice: false,
                        document: Some(tl::enums::Document::Document(tl::types::Document {
                            id: 9_000_000_002,
                            access_hash: 1,
                            file_reference: vec![1, 2, 3],
                            date: 1_700_000_000,
                            mime_type: "application/octet-stream".to_string(),
                            size: 1,
                            thumbs: None,
                            video_thumbs: None,
                            dc_id: 1,
                            attributes: Vec::new(),
                        })),
                        alt_documents: None,
                        video_cover: None,
                        video_timestamp: None,
                        ttl_seconds: None,
                    })
                }
                _ => {
                    return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "MEDIA_INVALID",
                    )));
                }
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &media.to_bytes()))
        }
        tl::functions::messages::SendMessage::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMessage::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            if let Some(err_out) =
                check_write_and_rate_faults(req_msg_id, target_peer_id, false, false, shared).await
            {
                return Some(err_out);
            }
            let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&req.reply_to, None);
            let new_id = next_sent_id(shared);
            let entities = convert_tl_entities(req.entities.as_deref());
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMessage".to_string(),
                msg_id: Some(new_id),
                msg_ids: vec![new_id],
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: Some(req.message),
                media_kind: "text".to_string(),
                has_entities: req.entities.is_some(),
                entities,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_short_sent_updates(new_id).to_bytes(),
            ))
        }
        tl::functions::messages::SendMedia::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMedia::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            if let Some(err_out) =
                check_write_and_rate_faults(req_msg_id, target_peer_id, false, false, shared).await
            {
                return Some(err_out);
            }
            let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&req.reply_to, None);
            let (
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
            ) = inspect_tl_input_media(&req.media);
            let media_kind = inspect_tl_input_media_kind(&req.media).to_string();
            let entities = convert_tl_entities(req.entities.as_deref());
            let new_id = next_sent_id(shared);
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMedia".to_string(),
                msg_id: Some(new_id),
                msg_ids: vec![new_id],
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: Some(req.message),
                media_kind,
                has_entities: req.entities.is_some(),
                entities,
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_short_sent_updates(new_id).to_bytes(),
            ))
        }
        tl::functions::messages::SendMultiMedia::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMultiMedia::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            if req.multi_media.iter().any(|item| {
                let tl::enums::InputSingleMedia::Media(m) = item;
                matches!(
                    m.media,
                    tl::enums::InputMedia::UploadedPhoto(_)
                        | tl::enums::InputMedia::UploadedDocument(_)
                )
            }) {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "MEDIA_INVALID",
                )));
            }
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            if let Some(err_out) =
                check_write_and_rate_faults(req_msg_id, target_peer_id, false, false, shared).await
            {
                return Some(err_out);
            }
            let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&req.reply_to, None);
            let mut has_entities = false;
            let mut has_thumb = false;
            let mut nosound_video = false;
            let mut force_file = false;
            let mut has_video_meta = false;
            let mut has_audio_meta = false;
            let mut existing_media = false;
            let mut album_captions = Vec::with_capacity(req.multi_media.len());
            let mut album_media_kinds = Vec::with_capacity(req.multi_media.len());
            let mut album_has_entities = Vec::with_capacity(req.multi_media.len());
            let mut album_entities = Vec::with_capacity(req.multi_media.len());
            for item in &req.multi_media {
                let tl::enums::InputSingleMedia::Media(m) = item;
                let ent = m.entities.is_some();
                has_entities |= ent;
                album_captions.push(m.message.clone());
                album_media_kinds.push(inspect_tl_input_media_kind(&m.media).to_string());
                album_has_entities.push(ent);
                album_entities.push(convert_tl_entities(m.entities.as_deref()));
                let (th, nsv, ff, vm, am, ex) = inspect_tl_input_media(&m.media);
                has_thumb |= th;
                nosound_video |= nsv;
                force_file |= ff;
                has_video_meta |= vm;
                has_audio_meta |= am;
                existing_media |= ex;
            }
            let new_ids = allocate_sent_ids(shared, req.multi_media.len().max(1));
            let first_msg = album_captions.first().cloned();
            let first_media_kind = album_media_kinds
                .first()
                .cloned()
                .unwrap_or_else(|| "album".to_string());
            let first_entities = album_entities.first().cloned().unwrap_or_default();
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMultiMedia".to_string(),
                msg_id: new_ids.first().copied(),
                msg_ids: new_ids.clone(),
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: first_msg,
                media_kind: first_media_kind,
                has_entities,
                entities: first_entities,
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
                album_captions,
                album_media_kinds,
                album_has_entities,
                album_entities,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_multi_sent_updates(&new_ids).to_bytes(),
            ))
        }
        tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::ForwardMessages::deserialize(cur) else {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "BAD_REQUEST",
                )));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (from_peer_kind, from_peer_id) =
                extract_input_peer_kind_and_id(&req.from_peer, self_uid);
            let (to_peer_kind, to_peer_id) = extract_input_peer_kind_and_id(&req.to_peer, self_uid);
            if let Some(err_out) =
                check_write_and_rate_faults(req_msg_id, to_peer_id, true, req.drop_author, shared)
                    .await
            {
                return Some(err_out);
            }
            if let Some(fid) = from_peer_id {
                let ch_nf = shared
                    .channels
                    .read()
                    .await
                    .get(&fid)
                    .is_some_and(|c| c.noforwards);
                let chat_nf = shared
                    .chats
                    .read()
                    .await
                    .get(&fid)
                    .is_some_and(|c| c.noforwards);
                let extras = shared.message_extras.read().await;
                let msg_nf = req
                    .id
                    .iter()
                    .any(|&mid| extras.get(&(fid, mid)).is_some_and(|e| e.noforwards));
                if ch_nf || chat_nf || msg_nf {
                    return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "CHAT_FORWARDS_RESTRICTED",
                    )));
                }
            }
            let (reply_to_msg_id, reply_to_top_id) =
                extract_reply_ids(&req.reply_to, req.top_msg_id);
            let new_ids = allocate_sent_ids(shared, req.id.len().max(1));
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.forwardMessages".to_string(),
                msg_id: new_ids.first().copied(),
                msg_ids: new_ids.clone(),
                from_peer_kind: Some(from_peer_kind.to_string()),
                from_peer_id,
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some() || req.top_msg_id.is_some(),
                silent: req.silent,
                drop_author: req.drop_author,
                drop_media_captions: req.drop_media_captions,
                forwarded_msg_ids: req.id,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_multi_sent_updates(&new_ids).to_bytes(),
            ))
        }
        _ => return None,
    };
    Some(out)
}

async fn check_write_and_rate_faults(
    req_msg_id: i64,
    target_peer_id: Option<i64>,
    is_forward: bool,
    drop_author: bool,
    shared: &Arc<MockClusterShared>,
) -> Option<RpcDispatchOutcome> {
    let mut faults = shared.faults.inner.lock().await;
    if is_forward {
        if faults.drop_author_forbidden && drop_author {
            return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "DROP_AUTHOR_FORBIDDEN",
            )));
        }
        if faults.chat_forwards_restricted {
            return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "CHAT_FORWARDS_RESTRICTED",
            )));
        }
    }
    if faults.chat_write_forbidden
        || target_peer_id.is_some_and(|id| faults.chat_write_forbidden_peers.contains(&id))
    {
        return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            403,
            "CHAT_WRITE_FORBIDDEN",
        )));
    }
    let flood_queue = if is_forward {
        &mut faults.next_forward_flood_waits
    } else {
        &mut faults.next_send_media_flood_waits
    };
    if !flood_queue.is_empty() {
        let (secs, premium) = flood_queue.remove(0);
        let err_msg = format_flood_wait_message(secs, premium);
        return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id, 420, &err_msg,
        )));
    }
    if let Some(secs) = faults.next_slowmode_wait.take() {
        return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            420,
            &format!("SLOWMODE_WAIT_{secs}"),
        )));
    }
    None
}

fn next_sent_id(shared: &MockClusterShared) -> i32 {
    shared.next_sent_msg_id.fetch_add(1, Ordering::Relaxed) as i32
}

fn allocate_sent_ids(shared: &MockClusterShared, count: usize) -> Vec<i32> {
    (0..count).map(|_| next_sent_id(shared)).collect()
}

fn extract_reply_ids(
    reply_to: &Option<tl::enums::InputReplyTo>,
    fallback_top_id: Option<i32>,
) -> (Option<i32>, Option<i32>) {
    match reply_to {
        Some(tl::enums::InputReplyTo::Message(m)) => {
            (Some(m.reply_to_msg_id), m.top_msg_id.or(fallback_top_id))
        }
        _ => (None, fallback_top_id),
    }
}

fn extract_input_peer_kind_and_id(
    peer: &tl::enums::InputPeer,
    self_uid: i64,
) -> (&'static str, Option<i64>) {
    match peer {
        tl::enums::InputPeer::User(u) => ("user", Some(u.user_id)),
        tl::enums::InputPeer::Chat(c) => ("chat", Some(c.chat_id)),
        tl::enums::InputPeer::Channel(c) => ("channel", Some(c.channel_id)),
        tl::enums::InputPeer::UserFromMessage(u) => ("user", Some(u.user_id)),
        tl::enums::InputPeer::ChannelFromMessage(c) => ("channel", Some(c.channel_id)),
        tl::enums::InputPeer::PeerSelf => ("self", Some(self_uid)),
        tl::enums::InputPeer::Empty => ("empty", None),
    }
}

fn convert_tl_entities(entities: Option<&[tl::enums::MessageEntity]>) -> Vec<MockSentEntity> {
    let Some(list) = entities else {
        return Vec::new();
    };
    list.iter()
        .map(|ent| {
            let mut url = None;
            let mut language = None;
            let mut user_id = None;
            let mut collapsed = None;
            let kind = match ent {
                tl::enums::MessageEntity::Unknown(_) => "unknown",
                tl::enums::MessageEntity::Mention(_) => "mention",
                tl::enums::MessageEntity::Hashtag(_) => "hashtag",
                tl::enums::MessageEntity::BotCommand(_) => "bot_command",
                tl::enums::MessageEntity::Url(_) => "url",
                tl::enums::MessageEntity::Email(_) => "email",
                tl::enums::MessageEntity::Bold(_) => "bold",
                tl::enums::MessageEntity::Italic(_) => "italic",
                tl::enums::MessageEntity::Code(_) => "code",
                tl::enums::MessageEntity::Pre(p) => {
                    language = Some(p.language.clone());
                    "pre"
                }
                tl::enums::MessageEntity::TextUrl(u) => {
                    url = Some(u.url.clone());
                    "text_url"
                }
                tl::enums::MessageEntity::MentionName(m) => {
                    user_id = Some(m.user_id);
                    "mention_name"
                }
                tl::enums::MessageEntity::InputMessageEntityMentionName(_) => "mention_name",
                tl::enums::MessageEntity::Phone(_) => "phone",
                tl::enums::MessageEntity::Cashtag(_) => "cashtag",
                tl::enums::MessageEntity::Underline(_) => "underline",
                tl::enums::MessageEntity::Strike(_) => "strike",
                tl::enums::MessageEntity::BankCard(_) => "bank_card",
                tl::enums::MessageEntity::Spoiler(_) => "spoiler",
                tl::enums::MessageEntity::CustomEmoji(_) => "custom_emoji",
                tl::enums::MessageEntity::Blockquote(b) => {
                    collapsed = Some(b.collapsed);
                    "blockquote"
                }
                tl::enums::MessageEntity::FormattedDate(_) => "formatted_date",
                tl::enums::MessageEntity::DiffInsert(_) => "diff_insert",
                tl::enums::MessageEntity::DiffReplace(_) => "diff_replace",
                tl::enums::MessageEntity::DiffDelete(_) => "diff_delete",
                tl::enums::MessageEntity::TonAddress(_) => "ton_address",
            };
            MockSentEntity {
                kind: kind.to_string(),
                offset: ent.offset(),
                length: ent.length(),
                url,
                language,
                user_id,
                collapsed,
            }
        })
        .collect()
}

fn inspect_tl_input_media_kind(media: &tl::enums::InputMedia) -> &'static str {
    match media {
        tl::enums::InputMedia::Empty => "empty",
        tl::enums::InputMedia::UploadedPhoto(_) | tl::enums::InputMedia::Photo(_) => "photo",
        tl::enums::InputMedia::UploadedDocument(_) | tl::enums::InputMedia::Document(_) => {
            "document"
        }
        _ => "unknown",
    }
}

fn inspect_tl_input_media(media: &tl::enums::InputMedia) -> (bool, bool, bool, bool, bool, bool) {
    match media {
        tl::enums::InputMedia::UploadedPhoto(_) => (false, false, false, false, false, false),
        tl::enums::InputMedia::UploadedDocument(doc) => {
            let has_thumb = doc.thumb.is_some();
            let mut has_video_meta = false;
            let mut has_audio_meta = false;
            for attr in &doc.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Video(_) => has_video_meta = true,
                    tl::enums::DocumentAttribute::Audio(_) => has_audio_meta = true,
                    _ => {}
                }
            }
            (
                has_thumb,
                doc.nosound_video,
                doc.force_file,
                has_video_meta,
                has_audio_meta,
                false,
            )
        }
        tl::enums::InputMedia::Photo(_) | tl::enums::InputMedia::Document(_) => {
            (false, false, false, false, false, true)
        }
        _ => (false, false, false, false, false, false),
    }
}

fn mock_short_sent_updates(id: i32) -> tl::enums::Updates {
    tl::enums::Updates::UpdateShortSentMessage(tl::types::UpdateShortSentMessage {
        out: true,
        id,
        pts: 1,
        pts_count: 1,
        date: 1_700_000_000,
        media: None,
        entities: None,
        ttl_period: None,
    })
}

fn mock_multi_sent_updates(ids: &[i32]) -> tl::enums::Updates {
    let updates = ids
        .iter()
        .map(|&id| tl::enums::Update::MessageId(tl::types::UpdateMessageId { id, random_id: 0 }))
        .collect();
    tl::enums::Updates::Updates(tl::types::Updates {
        updates,
        users: Vec::new(),
        chats: Vec::new(),
        date: 1_700_000_000,
        seq: 1,
    })
}
