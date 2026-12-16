use std::sync::atomic::Ordering;

use grammers_tl_types::{self as tl, Cursor, Identifiable, Serializable};
use tdl_protocol::PeerIdKind;

use crate::crypto_server::{encode_rpc_error, encode_rpc_result};

use super::faults::format_flood_wait_message;
use super::rpc_dialogs::{input_peer_key, message_peer_kind};
use super::state::{MockClusterShared, UploadedMediaFlags};
use super::transport::RpcDispatchOutcome;
use super::types::{MockSentEntity, MockSentRecord};

pub(super) async fn try_dispatch_send(
    cid: u32,
    rpc_name: &str,
    cur: &mut Cursor<'_>,
    req_msg_id: i64,
    shared: &MockClusterShared,
) -> Option<RpcDispatchOutcome> {
    use tl::functions::messages::{
        ForwardMessages, SendMedia, SendMessage, SendMultiMedia, UploadMedia,
    };

    let (peer, reply, silent, text, entities, media) = match cid {
        SendMessage::CONSTRUCTOR_ID => {
            let req = decode_tl!(SendMessage, cur, req_msg_id);
            (
                req.peer,
                req.reply_to,
                req.silent,
                req.message,
                req.entities,
                None,
            )
        }
        SendMedia::CONSTRUCTOR_ID => {
            let req = decode_tl!(SendMedia, cur, req_msg_id);
            (
                req.peer,
                req.reply_to,
                req.silent,
                req.message,
                req.entities,
                Some(req.media),
            )
        }
        UploadMedia::CONSTRUCTOR_ID => {
            let req = decode_tl!(UploadMedia, cur, req_msg_id);
            return Some(handle_upload_media(req, req_msg_id, shared).await);
        }
        SendMultiMedia::CONSTRUCTOR_ID => {
            let req = decode_tl!(SendMultiMedia, cur, req_msg_id);
            return Some(handle_send_multi_media(cid, rpc_name, req, req_msg_id, shared).await);
        }
        ForwardMessages::CONSTRUCTOR_ID => {
            let req = decode_tl!(ForwardMessages, cur, req_msg_id);
            return Some(handle_forward_messages(cid, rpc_name, req, req_msg_id, shared).await);
        }
        _ => return None,
    };
    let self_uid = shared.auth_cfg.read().await.user_id;
    let (kind, to_peer_id) = extract_input_peer_kind_and_id(&peer, self_uid);
    if let Some(error) = check_write_and_rate_faults(req_msg_id, false, false, shared).await {
        return Some(error);
    }
    let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&reply, None);
    let (flags, existing_media) = media
        .as_ref()
        .map(inspect_tl_input_media)
        .unwrap_or_default();
    let new_id = next_sent_id(shared);
    let record = MockSentRecord {
        to_peer_kind: Some(kind.to_string()),
        to_peer_id,
        reply_to_msg_id,
        reply_to_top_id,
        has_reply_to: reply.is_some(),
        silent,
        message: Some(text),
        media_kind: media
            .as_ref()
            .map_or("text", inspect_tl_input_media_kind)
            .into(),
        has_entities: entities.is_some(),
        entities: convert_tl_entities(entities.as_deref(), self_uid),
        existing_media,
        ..sent_record(cid, rpc_name, &[new_id], flags)
    };
    shared.sent_records.lock().await.push(record);
    Some(RpcDispatchOutcome::Reply(encode_rpc_result(
        req_msg_id,
        &mock_short_sent_updates(new_id).to_bytes(),
    )))
}

async fn handle_upload_media(
    req: tl::functions::messages::UploadMedia,
    req_msg_id: i64,
    shared: &MockClusterShared,
) -> RpcDispatchOutcome {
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
            let (flags, _) = inspect_tl_input_media(&req.media);
            let doc_id = shared
                .next_uploaded_media_id
                .fetch_add(1, Ordering::Relaxed);
            shared
                .uploaded_media_flags
                .lock()
                .await
                .insert(doc_id, flags);
            tl::enums::MessageMedia::Document(tl::types::MessageMediaDocument {
                nopremium: false,
                spoiler: false,
                video: false,
                round: false,
                voice: false,
                document: Some(tl::enums::Document::Document(tl::types::Document {
                    id: doc_id,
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
            return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "MEDIA_INVALID"));
        }
    };
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &media.to_bytes()))
}

fn sent_record(cid: u32, name: &str, ids: &[i32], flags: UploadedMediaFlags) -> MockSentRecord {
    MockSentRecord {
        constructor_id: cid,
        rpc_name: name.to_owned(),
        msg_id: ids.first().copied(),
        msg_ids: ids.to_vec(),
        has_thumb: flags.has_thumb,
        nosound_video: flags.nosound_video,
        force_file: flags.force_file,
        has_video_meta: flags.has_video_meta,
        supports_streaming: flags.supports_streaming,
        has_audio_meta: flags.has_audio_meta,
        audio_duration_secs: flags.audio_duration_secs,
        ..MockSentRecord::default()
    }
}

async fn handle_send_multi_media(
    cid: u32,
    rpc_name: &str,
    req: tl::functions::messages::SendMultiMedia,
    req_msg_id: i64,
    shared: &MockClusterShared,
) -> RpcDispatchOutcome {
    if req.multi_media.iter().any(|item| {
        let tl::enums::InputSingleMedia::Media(m) = item;
        matches!(
            m.media,
            tl::enums::InputMedia::UploadedPhoto(_) | tl::enums::InputMedia::UploadedDocument(_)
        )
    }) {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "MEDIA_INVALID"));
    }
    let self_uid = shared.auth_cfg.read().await.user_id;
    let (to_peer_kind, target_peer_id) = extract_input_peer_kind_and_id(&req.peer, self_uid);
    if let Some(err_out) = check_write_and_rate_faults(req_msg_id, false, false, shared).await {
        return err_out;
    }
    let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&req.reply_to, None);
    let mut has_entities = false;
    let mut flags = UploadedMediaFlags::default();
    let mut existing_media = false;
    let mut album_captions = Vec::with_capacity(req.multi_media.len());
    let mut album_media_kinds = Vec::with_capacity(req.multi_media.len());
    let mut album_entities = Vec::with_capacity(req.multi_media.len());
    let uploaded_flags = shared.uploaded_media_flags.lock().await;
    for item in &req.multi_media {
        let tl::enums::InputSingleMedia::Media(m) = item;
        has_entities |= m.entities.is_some();
        album_captions.push(m.message.clone());
        album_media_kinds.push(inspect_tl_input_media_kind(&m.media).to_string());
        album_entities.push(convert_tl_entities(m.entities.as_deref(), self_uid));
        let (item_flags, ex) = inspect_tl_input_media(&m.media);
        merge_media_flags(&mut flags, item_flags);
        existing_media |= ex;
        if let tl::enums::InputMedia::Document(doc) = &m.media
            && let tl::enums::InputDocument::Document(id) = &doc.id
            && let Some(&saved) = uploaded_flags.get(&id.id)
        {
            merge_media_flags(&mut flags, saved);
        }
    }
    drop(uploaded_flags);
    let new_ids = allocate_sent_ids(shared, req.multi_media.len().max(1));
    let first_msg = album_captions.first().cloned();
    let first_media_kind = album_media_kinds
        .first()
        .cloned()
        .unwrap_or_else(|| "album".to_string());
    let first_entities = album_entities.first().cloned().unwrap_or_default();
    let record = MockSentRecord {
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
        existing_media,
        album_captions,
        album_media_kinds,
        album_entities,
        ..sent_record(cid, rpc_name, &new_ids, flags)
    };
    shared.sent_records.lock().await.push(record);
    RpcDispatchOutcome::Reply(encode_rpc_result(
        req_msg_id,
        &mock_multi_sent_updates(
            shared,
            &new_ids,
            req.multi_media.iter().map(|item| {
                let tl::enums::InputSingleMedia::Media(m) = item;
                m.random_id
            }),
        )
        .await
        .to_bytes(),
    ))
}

async fn handle_forward_messages(
    cid: u32,
    rpc_name: &str,
    req: tl::functions::messages::ForwardMessages,
    req_msg_id: i64,
    shared: &MockClusterShared,
) -> RpcDispatchOutcome {
    let self_uid = shared.auth_cfg.read().await.user_id;
    let (from_peer_kind, from_peer_id) = extract_input_peer_kind_and_id(&req.from_peer, self_uid);
    let (to_peer_kind, to_peer_id) = extract_input_peer_kind_and_id(&req.to_peer, self_uid);
    if let Some(err_out) =
        check_write_and_rate_faults(req_msg_id, true, req.drop_author, shared).await
    {
        return err_out;
    }
    if let Some((kind, fid)) = input_peer_key(&req.from_peer, self_uid) {
        let peer_restricted = match kind {
            PeerIdKind::Channel => shared
                .channels
                .read()
                .await
                .get(&fid)
                .is_some_and(|c| c.noforwards),
            PeerIdKind::Chat => shared
                .chats
                .read()
                .await
                .get(&fid)
                .is_some_and(|c| c.noforwards),
            PeerIdKind::User => false,
        };
        // Message extras belong to the same peer as the seeded history.
        let inferred = message_peer_kind(shared, fid, self_uid).await;
        let message_restricted = {
            let messages = shared.messages.read().await;
            req.id.iter().any(|&mid| {
                messages
                    .get(kind, fid, inferred, mid)
                    .is_some_and(|m| m.extras.noforwards)
            })
        };
        if peer_restricted || message_restricted {
            return RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "CHAT_FORWARDS_RESTRICTED",
            ));
        }
    }
    let (reply_to_msg_id, reply_to_top_id) = extract_reply_ids(&req.reply_to, req.top_msg_id);
    let new_ids = allocate_sent_ids(shared, req.id.len().max(1));
    let record = MockSentRecord {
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
        ..sent_record(cid, rpc_name, &new_ids, UploadedMediaFlags::default())
    };
    shared.sent_records.lock().await.push(record);
    RpcDispatchOutcome::Reply(encode_rpc_result(
        req_msg_id,
        &mock_multi_sent_updates(shared, &new_ids, req.random_id.into_iter())
            .await
            .to_bytes(),
    ))
}

fn merge_media_flags(dst: &mut UploadedMediaFlags, src: UploadedMediaFlags) {
    dst.has_thumb |= src.has_thumb;
    dst.nosound_video |= src.nosound_video;
    dst.force_file |= src.force_file;
    dst.has_video_meta |= src.has_video_meta;
    dst.supports_streaming |= src.supports_streaming;
    dst.has_audio_meta |= src.has_audio_meta;
    dst.audio_duration_secs = dst.audio_duration_secs.or(src.audio_duration_secs);
}

async fn check_write_and_rate_faults(
    req_msg_id: i64,
    is_forward: bool,
    drop_author: bool,
    shared: &MockClusterShared,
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
    if faults.chat_write_forbidden {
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
        tl::enums::InputPeer::PeerSelf => ("self", Some(self_uid)),
        _ => input_peer_key(peer, self_uid)
            .map_or(("empty", None), |(kind, id)| (kind.as_str(), Some(id))),
    }
}

fn convert_tl_entities(
    entities: Option<&[tl::enums::MessageEntity]>,
    self_uid: i64,
) -> Vec<MockSentEntity> {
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
                tl::enums::MessageEntity::InputMessageEntityMentionName(m) => {
                    user_id = match &m.user_id {
                        tl::enums::InputUser::User(u) => Some(u.user_id),
                        tl::enums::InputUser::FromMessage(u) => Some(u.user_id),
                        tl::enums::InputUser::UserSelf => Some(self_uid),
                        tl::enums::InputUser::Empty => None,
                    };
                    "mention_name"
                }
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

fn inspect_tl_input_media(media: &tl::enums::InputMedia) -> (UploadedMediaFlags, bool) {
    match media {
        tl::enums::InputMedia::UploadedDocument(doc) => {
            let mut flags = UploadedMediaFlags {
                has_thumb: doc.thumb.is_some(),
                nosound_video: doc.nosound_video,
                force_file: doc.force_file,
                ..UploadedMediaFlags::default()
            };
            for attr in &doc.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Video(video) => {
                        flags.has_video_meta = true;
                        flags.supports_streaming = video.supports_streaming;
                    }
                    tl::enums::DocumentAttribute::Audio(audio) => {
                        flags.has_audio_meta = true;
                        flags.audio_duration_secs = Some(audio.duration);
                    }
                    _ => {}
                }
            }
            (flags, false)
        }
        tl::enums::InputMedia::Photo(_) | tl::enums::InputMedia::Document(_) => {
            (UploadedMediaFlags::default(), true)
        }
        _ => (UploadedMediaFlags::default(), false),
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

async fn mock_multi_sent_updates(
    shared: &MockClusterShared,
    ids: &[i32],
    random_ids: impl Iterator<Item = i64>,
) -> tl::enums::Updates {
    let count = shared
        .faults
        .inner
        .lock()
        .await
        .next_receipt_len
        .take()
        .unwrap_or(ids.len());
    let updates = ids
        .iter()
        .zip(random_ids)
        .take(count)
        .map(|(&id, random_id)| {
            tl::enums::Update::MessageId(tl::types::UpdateMessageId { id, random_id })
        })
        .collect();
    tl::enums::Updates::Updates(tl::types::Updates {
        updates,
        users: Vec::new(),
        chats: Vec::new(),
        date: 1_700_000_000,
        seq: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_tl_entities_preserves_input_mention_name_user_id() {
        let entities = [
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 0,
                    length: 5,
                    user_id: tl::enums::InputUser::User(tl::types::InputUser {
                        user_id: 42,
                        access_hash: 99,
                    }),
                },
            ),
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 6,
                    length: 4,
                    user_id: tl::enums::InputUser::UserSelf,
                },
            ),
        ];
        let converted = convert_tl_entities(Some(&entities), 777);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].kind, "mention_name");
        assert_eq!(converted[0].user_id, Some(42));
        assert_eq!(converted[1].kind, "mention_name");
        assert_eq!(converted[1].user_id, Some(777));
    }
}
