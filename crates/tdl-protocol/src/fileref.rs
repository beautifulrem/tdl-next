use std::time::Duration;

use grammers_mtsender::SenderPoolHandle;
use grammers_tl_types as tl;

use crate::error::ProtocolError;
use crate::grammers_backend::invoke_dc_with_timeout;
use crate::types::{
    AudioMeta, FileLocation, MediaSummary, MessageEntityData, MessageEntityKind, MessageSummary,
    OriginRef, PeerIdKind, PeerRefData, VideoMeta,
};

pub(crate) fn to_input_peer(peer: &PeerRefData) -> Result<tl::enums::InputPeer, ProtocolError> {
    match peer.kind {
        PeerIdKind::User => Ok(tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id: peer.id,
            access_hash: peer.access_hash.unwrap_or(0),
        })),
        PeerIdKind::Chat => Ok(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: peer.id,
        })),
        PeerIdKind::Channel => Ok(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: peer.id,
            access_hash: peer.access_hash.unwrap_or(0),
        })),
    }
}

pub(crate) fn to_input_channel(
    peer: &PeerRefData,
) -> Result<tl::enums::InputChannel, ProtocolError> {
    match peer.kind {
        PeerIdKind::Channel => Ok(tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id: peer.id,
            access_hash: peer.access_hash.unwrap_or(0),
        })),
        _ => Err(ProtocolError::InvalidLink(
            "expected channel peer for InputChannel".to_string(),
        )),
    }
}

pub(crate) fn to_input_file_location(
    loc: &FileLocation,
) -> Result<tl::enums::InputFileLocation, ProtocolError> {
    match loc {
        FileLocation::Document {
            id,
            access_hash,
            file_reference,
            thumb_size,
            ..
        } => Ok(tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
                thumb_size: thumb_size.clone().unwrap_or_default(),
            },
        )),
        FileLocation::Photo {
            id,
            access_hash,
            file_reference,
            thumb_size,
            ..
        } => Ok(tl::enums::InputFileLocation::InputPhotoFileLocation(
            tl::types::InputPhotoFileLocation {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
                thumb_size: thumb_size.clone(),
            },
        )),
        FileLocation::PeerPhoto {
            peer,
            photo_id,
            big,
            ..
        } => Ok(tl::enums::InputFileLocation::InputPeerPhotoFileLocation(
            tl::types::InputPeerPhotoFileLocation {
                big: *big,
                peer: to_input_peer(peer)?,
                photo_id: *photo_id,
            },
        )),
    }
}

/// Refreshes expired `file_reference` tokens from their stored [`OriginRef`].
pub(crate) async fn refresh_origin_media(
    handle: &SenderPoolHandle,
    home_dc: i32,
    origin: &OriginRef,
    timeout: Option<Duration>,
) -> Result<Vec<MediaSummary>, ProtocolError> {
    match origin {
        OriginRef::Message { peer, message_id } => {
            let msgs = fetch_messages(handle, home_dc, peer, &[*message_id], timeout).await?;
            Ok(msgs.into_iter().filter_map(|m| m.media).collect())
        }
        OriginRef::UserProfile { user } => {
            if user.kind != PeerIdKind::User {
                return Err(ProtocolError::InvalidLink(format!(
                    "expected User peer for UserProfile origin, got {:?}",
                    user.kind
                )));
            }
            let req = tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::User(tl::types::InputUser {
                    user_id: user.id,
                    access_hash: user.access_hash.unwrap_or(0),
                })],
            };
            let users = invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?;
            for entry in users {
                if let tl::enums::User::User(u) = entry
                    && u.id == user.id
                    && let Some(tl::enums::UserProfilePhoto::Photo(p)) = u.photo
                {
                    let updated_peer = PeerRefData {
                        id: u.id,
                        kind: PeerIdKind::User,
                        access_hash: u.access_hash.or(user.access_hash),
                    };
                    return Ok(vec![MediaSummary {
                        file_name: Some(format!("user_{}_{}.jpg", u.id, p.photo_id)),
                        mime_type: Some("image/jpeg".to_string()),
                        size: None,
                        location: FileLocation::PeerPhoto {
                            dc_id: p.dc_id,
                            peer: updated_peer,
                            photo_id: p.photo_id,
                            big: true,
                        },
                        origin: origin.clone(),
                        video_meta: None,
                        audio_meta: None,
                    }]);
                }
            }
            Err(ProtocolError::NotFound(format!(
                "user {} profile photo not found",
                user.id
            )))
        }
        OriginRef::ChatPhoto { chat } => match chat.kind {
            PeerIdKind::Chat => {
                let req = tl::functions::messages::GetChats { id: vec![chat.id] };
                let res = invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?;
                let chats = match res {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                for entry in chats {
                    if let tl::enums::Chat::Chat(c) = entry
                        && c.id == chat.id
                        && let tl::enums::ChatPhoto::Photo(p) = c.photo
                    {
                        return Ok(vec![MediaSummary {
                            file_name: Some(format!("chat_{}_{}.jpg", c.id, p.photo_id)),
                            mime_type: Some("image/jpeg".to_string()),
                            size: None,
                            location: FileLocation::PeerPhoto {
                                dc_id: p.dc_id,
                                peer: chat.clone(),
                                photo_id: p.photo_id,
                                big: true,
                            },
                            origin: origin.clone(),
                            video_meta: None,
                            audio_meta: None,
                        }]);
                    }
                }
                Err(ProtocolError::NotFound(format!(
                    "chat {} photo not found",
                    chat.id
                )))
            }
            PeerIdKind::Channel => {
                let req = tl::functions::channels::GetChannels {
                    id: vec![to_input_channel(chat)?],
                };
                let res = invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?;
                let chats = match res {
                    tl::enums::messages::Chats::Chats(c) => c.chats,
                    tl::enums::messages::Chats::Slice(c) => c.chats,
                };
                for entry in chats {
                    if let tl::enums::Chat::Channel(c) = entry
                        && c.id == chat.id
                        && let tl::enums::ChatPhoto::Photo(p) = c.photo
                    {
                        let updated_peer = PeerRefData {
                            id: c.id,
                            kind: PeerIdKind::Channel,
                            access_hash: c.access_hash.or(chat.access_hash),
                        };
                        return Ok(vec![MediaSummary {
                            file_name: Some(format!("channel_{}_{}.jpg", c.id, p.photo_id)),
                            mime_type: Some("image/jpeg".to_string()),
                            size: None,
                            location: FileLocation::PeerPhoto {
                                dc_id: p.dc_id,
                                peer: updated_peer,
                                photo_id: p.photo_id,
                                big: true,
                            },
                            origin: origin.clone(),
                            video_meta: None,
                            audio_meta: None,
                        }]);
                    }
                }
                Err(ProtocolError::NotFound(format!(
                    "channel {} photo not found",
                    chat.id
                )))
            }
            PeerIdKind::User => Err(ProtocolError::InvalidLink(
                "expected Chat or Channel peer for ChatPhoto origin".to_string(),
            )),
        },
        OriginRef::Unknown => Err(ProtocolError::FileReferenceExpired),
    }
}

pub(crate) async fn fetch_messages(
    handle: &SenderPoolHandle,
    home_dc: i32,
    peer: &PeerRefData,
    ids: &[i32],
    timeout: Option<Duration>,
) -> Result<Vec<MessageSummary>, ProtocolError> {
    let input_ids: Vec<tl::enums::InputMessage> = ids
        .iter()
        .map(|&id| tl::enums::InputMessage::Id(tl::types::InputMessageId { id }))
        .collect();

    let raw = match peer.kind {
        PeerIdKind::Channel => {
            let req = tl::functions::channels::GetMessages {
                channel: to_input_channel(peer)?,
                id: input_ids,
            };
            invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?
        }
        PeerIdKind::User | PeerIdKind::Chat => {
            let req = tl::functions::messages::GetMessages { id: input_ids };
            invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?
        }
    };

    Ok(extract_messages_from_tl(raw, peer))
}

pub(crate) fn from_tl_entities(raw: &[tl::enums::MessageEntity]) -> Vec<MessageEntityData> {
    raw.iter()
        .map(|ent| match ent {
            tl::enums::MessageEntity::Bold(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Bold,
            },
            tl::enums::MessageEntity::Italic(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Italic,
            },
            tl::enums::MessageEntity::Code(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Code,
            },
            tl::enums::MessageEntity::Pre(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Pre {
                    language: e.language.clone(),
                },
            },
            tl::enums::MessageEntity::TextUrl(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::TextUrl { url: e.url.clone() },
            },
            tl::enums::MessageEntity::MentionName(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::MentionName { user_id: e.user_id },
            },
            tl::enums::MessageEntity::Underline(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Underline,
            },
            tl::enums::MessageEntity::Strike(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Strike,
            },
            tl::enums::MessageEntity::Blockquote(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Blockquote {
                    collapsed: e.collapsed,
                },
            },
            tl::enums::MessageEntity::Spoiler(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Spoiler,
            },
            tl::enums::MessageEntity::Unknown(e) => MessageEntityData {
                offset: e.offset,
                length: e.length,
                kind: MessageEntityKind::Unknown,
            },
            _ => MessageEntityData {
                offset: 0,
                length: 0,
                kind: MessageEntityKind::Unknown,
            },
        })
        .collect()
}

pub(crate) fn to_tl_entities(entities: &[MessageEntityData]) -> Vec<tl::enums::MessageEntity> {
    entities
        .iter()
        .map(|ent| match &ent.kind {
            MessageEntityKind::Bold => {
                tl::enums::MessageEntity::Bold(tl::types::MessageEntityBold {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Italic => {
                tl::enums::MessageEntity::Italic(tl::types::MessageEntityItalic {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Code => {
                tl::enums::MessageEntity::Code(tl::types::MessageEntityCode {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Pre { language } => {
                tl::enums::MessageEntity::Pre(tl::types::MessageEntityPre {
                    offset: ent.offset,
                    length: ent.length,
                    language: language.clone(),
                })
            }
            MessageEntityKind::TextUrl { url } => {
                tl::enums::MessageEntity::TextUrl(tl::types::MessageEntityTextUrl {
                    offset: ent.offset,
                    length: ent.length,
                    url: url.clone(),
                })
            }
            MessageEntityKind::MentionName { user_id } => {
                tl::enums::MessageEntity::MentionName(tl::types::MessageEntityMentionName {
                    offset: ent.offset,
                    length: ent.length,
                    user_id: *user_id,
                })
            }
            MessageEntityKind::Underline => {
                tl::enums::MessageEntity::Underline(tl::types::MessageEntityUnderline {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Strike => {
                tl::enums::MessageEntity::Strike(tl::types::MessageEntityStrike {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Blockquote { collapsed } => {
                tl::enums::MessageEntity::Blockquote(tl::types::MessageEntityBlockquote {
                    collapsed: *collapsed,
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Spoiler => {
                tl::enums::MessageEntity::Spoiler(tl::types::MessageEntitySpoiler {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
            MessageEntityKind::Unknown => {
                tl::enums::MessageEntity::Unknown(tl::types::MessageEntityUnknown {
                    offset: ent.offset,
                    length: ent.length,
                })
            }
        })
        .collect()
}

fn peer_id_i64(peer: &tl::enums::Peer) -> i64 {
    match peer {
        tl::enums::Peer::User(u) => u.user_id,
        tl::enums::Peer::Chat(c) => c.chat_id,
        tl::enums::Peer::Channel(ch) => ch.channel_id,
    }
}

pub(crate) fn extract_messages_from_tl(
    raw: tl::enums::messages::Messages,
    fallback_peer: &PeerRefData,
) -> Vec<MessageSummary> {
    let msgs = match raw {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    };

    msgs.into_iter()
        .filter_map(|msg| match msg {
            tl::enums::Message::Message(m) => {
                let peer = fallback_peer.clone();
                let origin = OriginRef::Message {
                    peer: peer.clone(),
                    message_id: m.id,
                };
                let from_id = m.from_id.as_ref().map(peer_id_i64);
                let (reply_to_msg_id, reply_to_top_id) = match &m.reply_to {
                    Some(tl::enums::MessageReplyHeader::Header(hdr)) => {
                        (hdr.reply_to_msg_id, hdr.reply_to_top_id)
                    }
                    _ => (None, None),
                };
                let entities = m
                    .entities
                    .as_deref()
                    .map(from_tl_entities)
                    .unwrap_or_default();
                let media = m.media.as_ref().and_then(|med| extract_media(med, origin));
                let raw_json = Some(serde_json::json!({
                    "id": m.id,
                    "peer_id": peer.id,
                    "from_id": from_id,
                    "date": m.date,
                    "edit_date": m.edit_date,
                    "message": m.message,
                    "grouped_id": m.grouped_id,
                    "reply_to_msg_id": reply_to_msg_id,
                    "reply_to_top_id": reply_to_top_id,
                    "views": m.views,
                    "forwards": m.forwards,
                    "mentioned": m.mentioned,
                    "silent": m.silent,
                    "from_scheduled": m.from_scheduled,
                    "pinned": m.pinned,
                    "noforwards": m.noforwards,
                    "post": m.post,
                    "out": m.out,
                }));
                Some(MessageSummary {
                    id: m.id,
                    peer,
                    from_id,
                    reply_to_msg_id,
                    reply_to_top_id,
                    grouped_id: m.grouped_id,
                    date: m.date,
                    text: m.message,
                    media,
                    views: m.views,
                    forwards: m.forwards,
                    mentioned: m.mentioned,
                    silent: m.silent,
                    from_scheduled: m.from_scheduled,
                    pinned: m.pinned,
                    noforwards: m.noforwards,
                    entities,
                    raw_json,
                })
            }
            _ => None,
        })
        .collect()
}

fn extract_media(media: &tl::enums::MessageMedia, origin: OriginRef) -> Option<MediaSummary> {
    match media {
        tl::enums::MessageMedia::Document(doc_wrap) => {
            let Some(tl::enums::Document::Document(doc)) = &doc_wrap.document else {
                return None;
            };
            let mut file_name = None;
            let mut video_meta = None;
            let mut audio_meta = None;
            for attr in &doc.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Filename(f) => {
                        file_name = Some(f.file_name.clone());
                    }
                    tl::enums::DocumentAttribute::Video(v) => {
                        let duration_ms = if v.duration.is_finite() && v.duration >= 0.0 {
                            (v.duration * 1000.0).round() as u64
                        } else {
                            0
                        };
                        video_meta = Some(VideoMeta {
                            duration_ms,
                            width: v.w,
                            height: v.h,
                            supports_streaming: v.supports_streaming,
                            round_message: v.round_message,
                        });
                    }
                    tl::enums::DocumentAttribute::Audio(a) => {
                        audio_meta = Some(AudioMeta {
                            duration_secs: a.duration,
                            title: a.title.clone(),
                            performer: a.performer.clone(),
                            voice: a.voice,
                        });
                    }
                    _ => {}
                }
            }
            Some(MediaSummary {
                file_name,
                mime_type: Some(doc.mime_type.clone()),
                size: u64::try_from(doc.size).ok(),
                location: FileLocation::Document {
                    dc_id: doc.dc_id,
                    id: doc.id,
                    access_hash: doc.access_hash,
                    file_reference: doc.file_reference.clone(),
                    thumb_size: None,
                },
                origin,
                video_meta,
                audio_meta,
            })
        }
        tl::enums::MessageMedia::Photo(photo_wrap) => {
            let Some(tl::enums::Photo::Photo(photo)) = &photo_wrap.photo else {
                return None;
            };
            let (thumb_size, size) = photo
                .sizes
                .iter()
                .rev()
                .find_map(|s| match s {
                    tl::enums::PhotoSize::Size(ps) => {
                        Some((ps.r#type.clone(), u64::try_from(ps.size).ok()))
                    }
                    tl::enums::PhotoSize::Progressive(ps) => Some((
                        ps.r#type.clone(),
                        ps.sizes.last().copied().and_then(|v| u64::try_from(v).ok()),
                    )),
                    _ => None,
                })
                .unwrap_or_else(|| ("w".to_string(), None));

            Some(MediaSummary {
                file_name: Some(format!("photo_{}.jpg", photo.id)),
                mime_type: Some("image/jpeg".to_string()),
                size,
                location: FileLocation::Photo {
                    dc_id: photo.dc_id,
                    id: photo.id,
                    access_hash: photo.access_hash,
                    file_reference: photo.file_reference.clone(),
                    thumb_size,
                },
                origin,
                video_meta: None,
                audio_meta: None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use grammers_mtproto::transport;
    use grammers_mtsender::{ConnectionParams, SenderPool};

    use super::*;
    use crate::session::TdlSession;

    #[tokio::test]
    async fn invalid_origin_ref_returns_explicit_error_not_empty_vec() {
        let session = TdlSession::new(1);
        let pool = SenderPool::with_configuration(
            std::sync::Arc::new(session.adapter()),
            2040,
            ConnectionParams::default(),
        );
        let handle = pool.handle.thin.clone();
        drop(pool.runner);

        let err_unknown = refresh_origin_media(&handle, 1, &OriginRef::Unknown, None)
            .await
            .expect_err("Unknown refresh should error explicitly");
        assert!(matches!(err_unknown, ProtocolError::FileReferenceExpired));

        let err_user = refresh_origin_media(
            &handle,
            1,
            &OriginRef::UserProfile {
                user: PeerRefData {
                    id: 42,
                    kind: PeerIdKind::Channel,
                    access_hash: Some(77),
                },
            },
            None,
        )
        .await
        .expect_err("UserProfile with non-User peer should error explicitly");
        assert!(matches!(err_user, ProtocolError::InvalidLink(_)));

        let err_chat = refresh_origin_media(
            &handle,
            1,
            &OriginRef::ChatPhoto {
                chat: PeerRefData {
                    id: 99,
                    kind: PeerIdKind::User,
                    access_hash: Some(123),
                },
            },
            None,
        )
        .await
        .expect_err("ChatPhoto with User peer should error explicitly");
        assert!(matches!(err_chat, ProtocolError::InvalidLink(_)));

        let _ = transport::Full::new();
    }
}
