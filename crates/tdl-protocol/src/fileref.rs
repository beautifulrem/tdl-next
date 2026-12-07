use std::time::Duration;

use grammers_tl_types as tl;

use crate::error::ProtocolError;
use crate::grammers_backend::{MainHandle, invoke_dc_with_timeout};
use crate::types::{
    AudioMeta, FileLocation, MediaSummary, MessageEntityData, MessageEntityKind, MessageSummary,
    OriginRef, PeerIdKind, PeerRefData, VideoMeta,
};

pub(crate) fn to_input_peer(peer: &PeerRefData) -> tl::enums::InputPeer {
    match peer.kind {
        PeerIdKind::User => tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id: peer.id,
            access_hash: peer.access_hash.unwrap_or(0),
        }),
        PeerIdKind::Chat => {
            tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: peer.id })
        }
        PeerIdKind::Channel => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: peer.id,
            access_hash: peer.access_hash.unwrap_or(0),
        }),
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

pub(crate) fn to_input_file_location(loc: &FileLocation) -> tl::enums::InputFileLocation {
    match loc {
        FileLocation::Document {
            id,
            access_hash,
            file_reference,
            thumb_size,
            ..
        } => tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
                thumb_size: thumb_size.clone().unwrap_or_default(),
            },
        ),
        FileLocation::Photo {
            id,
            access_hash,
            file_reference,
            thumb_size,
            ..
        } => tl::enums::InputFileLocation::InputPhotoFileLocation(
            tl::types::InputPhotoFileLocation {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
                thumb_size: thumb_size.clone(),
            },
        ),
        FileLocation::PeerPhoto {
            peer,
            photo_id,
            big,
            ..
        } => tl::enums::InputFileLocation::InputPeerPhotoFileLocation(
            tl::types::InputPeerPhotoFileLocation {
                big: *big,
                peer: to_input_peer(peer),
                photo_id: *photo_id,
            },
        ),
    }
}

pub(crate) fn unwrap_chats(res: tl::enums::messages::Chats) -> Vec<tl::enums::Chat> {
    match res {
        tl::enums::messages::Chats::Chats(c) => c.chats,
        tl::enums::messages::Chats::Slice(c) => c.chats,
    }
}

/// Refreshes expired `file_reference` tokens from their stored [`OriginRef`].
pub(crate) async fn refresh_origin_media(
    handle: &MainHandle,
    home_dc: i32,
    origin: &OriginRef,
    timeout: Option<Duration>,
) -> Result<Vec<MediaSummary>, ProtocolError> {
    let found = match origin {
        OriginRef::Message { peer, message_id } => {
            let msgs = fetch_messages(handle, home_dc, peer, &[*message_id], timeout).await?;
            return Ok(msgs.into_iter().filter_map(|m| m.media).collect());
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
            let hit = users.into_iter().find_map(|entry| match entry {
                tl::enums::User::User(u) if u.id == user.id => {
                    let Some(tl::enums::UserProfilePhoto::Photo(p)) = u.photo else {
                        return None;
                    };
                    Some((
                        format!("user_{}_{}.jpg", u.id, p.photo_id),
                        p.dc_id,
                        PeerRefData {
                            id: u.id,
                            kind: PeerIdKind::User,
                            access_hash: u.access_hash.or(user.access_hash),
                        },
                        p.photo_id,
                    ))
                }
                _ => None,
            });
            (hit, format!("user {} profile photo not found", user.id))
        }
        OriginRef::ChatPhoto { chat } => {
            let (res, kind_label) = match chat.kind {
                PeerIdKind::Chat => (
                    invoke_dc_with_timeout(
                        handle,
                        home_dc,
                        &tl::functions::messages::GetChats { id: vec![chat.id] },
                        timeout,
                    )
                    .await?,
                    "chat",
                ),
                PeerIdKind::Channel => (
                    invoke_dc_with_timeout(
                        handle,
                        home_dc,
                        &tl::functions::channels::GetChannels {
                            id: vec![to_input_channel(chat)?],
                        },
                        timeout,
                    )
                    .await?,
                    "channel",
                ),
                PeerIdKind::User => {
                    return Err(ProtocolError::InvalidLink(
                        "expected Chat or Channel peer for ChatPhoto origin".to_string(),
                    ));
                }
            };
            (
                find_chat_photo(unwrap_chats(res), chat),
                format!("{kind_label} {} photo not found", chat.id),
            )
        }
        OriginRef::Unknown => return Err(ProtocolError::FileReferenceExpired),
    };

    match found {
        (Some((name, dc_id, peer, photo_id)), _) => Ok(vec![peer_photo_summary(
            name, dc_id, peer, photo_id, origin,
        )]),
        (None, msg) => Err(ProtocolError::NotFound(msg)),
    }
}

fn find_chat_photo(
    chats: Vec<tl::enums::Chat>,
    chat: &PeerRefData,
) -> Option<(String, i32, PeerRefData, i64)> {
    chats.into_iter().find_map(|entry| {
        let (prefix, id, photo, peer) = match (chat.kind, entry) {
            (PeerIdKind::Chat, tl::enums::Chat::Chat(c)) if c.id == chat.id => {
                ("chat", c.id, c.photo, chat.clone())
            }
            (PeerIdKind::Channel, tl::enums::Chat::Channel(c)) if c.id == chat.id => (
                "channel",
                c.id,
                c.photo,
                PeerRefData {
                    id: c.id,
                    kind: PeerIdKind::Channel,
                    access_hash: c.access_hash.or(chat.access_hash),
                },
            ),
            _ => return None,
        };
        let tl::enums::ChatPhoto::Photo(p) = photo else {
            return None;
        };
        Some((
            format!("{prefix}_{id}_{}.jpg", p.photo_id),
            p.dc_id,
            peer,
            p.photo_id,
        ))
    })
}

fn peer_photo_summary(
    file_name: String,
    dc_id: i32,
    peer: PeerRefData,
    photo_id: i64,
    origin: &OriginRef,
) -> MediaSummary {
    MediaSummary {
        file_name: Some(file_name),
        mime_type: Some("image/jpeg".to_string()),
        size: None,
        location: FileLocation::PeerPhoto {
            dc_id,
            peer,
            photo_id,
            big: true,
        },
        origin: origin.clone(),
        video_meta: None,
        audio_meta: None,
    }
}

pub(crate) async fn fetch_messages(
    handle: &MainHandle,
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

    let verify_peer = !matches!(peer.kind, PeerIdKind::Channel);
    Ok(extract_messages_from_tl_filtered(raw, peer, verify_peer))
}

pub(crate) fn from_tl_entities(raw: &[tl::enums::MessageEntity]) -> Vec<MessageEntityData> {
    use MessageEntityKind as K;
    use tl::enums::MessageEntity as E;
    raw.iter()
        .filter_map(|ent| {
            let (offset, length, kind) = match ent {
                E::Bold(e) => (e.offset, e.length, K::Bold),
                E::Italic(e) => (e.offset, e.length, K::Italic),
                E::Code(e) => (e.offset, e.length, K::Code),
                E::Pre(e) => (
                    e.offset,
                    e.length,
                    K::Pre {
                        language: e.language.clone(),
                    },
                ),
                E::TextUrl(e) => (e.offset, e.length, K::TextUrl { url: e.url.clone() }),
                E::MentionName(e) => (e.offset, e.length, K::MentionName { user_id: e.user_id }),
                E::Underline(e) => (e.offset, e.length, K::Underline),
                E::Strike(e) => (e.offset, e.length, K::Strike),
                E::Blockquote(e) => (
                    e.offset,
                    e.length,
                    K::Blockquote {
                        collapsed: e.collapsed,
                    },
                ),
                E::Spoiler(e) => (e.offset, e.length, K::Spoiler),
                _ => return None,
            };
            Some(MessageEntityData {
                offset,
                length,
                kind,
            })
        })
        .collect()
}

pub(crate) fn to_tl_entities(
    entities: &[MessageEntityData],
    session: &crate::session::TdlSession,
) -> Vec<tl::enums::MessageEntity> {
    use MessageEntityKind as K;
    use tl::enums::MessageEntity as E;
    use tl::types as t;
    entities
        .iter()
        .map(|ent| {
            let (offset, length) = (ent.offset, ent.length);
            match &ent.kind {
                K::Bold => E::Bold(t::MessageEntityBold { offset, length }),
                K::Italic => E::Italic(t::MessageEntityItalic { offset, length }),
                K::Code => E::Code(t::MessageEntityCode { offset, length }),
                K::Pre { language } => E::Pre(t::MessageEntityPre {
                    offset,
                    length,
                    language: language.clone(),
                }),
                K::TextUrl { url } => E::TextUrl(t::MessageEntityTextUrl {
                    offset,
                    length,
                    url: url.clone(),
                }),
                K::MentionName { user_id } => {
                    let access_hash = session
                        .cached_peer(PeerIdKind::User, *user_id)
                        .and_then(|p| p.access_hash)
                        .unwrap_or(0);
                    E::InputMessageEntityMentionName(t::InputMessageEntityMentionName {
                        offset,
                        length,
                        user_id: tl::enums::InputUser::User(t::InputUser {
                            user_id: *user_id,
                            access_hash,
                        }),
                    })
                }
                K::Underline => E::Underline(t::MessageEntityUnderline { offset, length }),
                K::Strike => E::Strike(t::MessageEntityStrike { offset, length }),
                K::Blockquote { collapsed } => E::Blockquote(t::MessageEntityBlockquote {
                    collapsed: *collapsed,
                    offset,
                    length,
                }),
                K::Spoiler => E::Spoiler(t::MessageEntitySpoiler { offset, length }),
            }
        })
        .collect()
}

pub(crate) fn tl_peer_key(peer: &tl::enums::Peer) -> (PeerIdKind, i64) {
    match peer {
        tl::enums::Peer::User(u) => (PeerIdKind::User, u.user_id),
        tl::enums::Peer::Chat(c) => (PeerIdKind::Chat, c.chat_id),
        tl::enums::Peer::Channel(ch) => (PeerIdKind::Channel, ch.channel_id),
    }
}

pub(crate) fn extract_messages_from_tl(
    raw: tl::enums::messages::Messages,
    fallback_peer: &PeerRefData,
) -> Vec<MessageSummary> {
    extract_messages_from_tl_filtered(raw, fallback_peer, false)
}

fn extract_messages_from_tl_filtered(
    raw: tl::enums::messages::Messages,
    fallback_peer: &PeerRefData,
    verify_peer: bool,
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
                if verify_peer && tl_peer_key(&m.peer_id) != (fallback_peer.kind, fallback_peer.id)
                {
                    return None;
                }
                let peer = fallback_peer.clone();
                let origin = OriginRef::Message {
                    peer: peer.clone(),
                    message_id: m.id,
                };
                let from_id = m.from_id.as_ref().map(|p| tl_peer_key(p).1);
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
            let (thumb_size, size) = select_largest_photo_size(&photo.sizes);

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

fn select_largest_photo_size(sizes: &[tl::enums::PhotoSize]) -> (String, Option<u64>) {
    let mut best: Option<(u64, u64, String, Option<u64>)> = None;
    let mut cached_best: Option<(u64, u64, String, Option<u64>)> = None;

    for entry in sizes {
        match entry {
            tl::enums::PhotoSize::Size(ps) => {
                let area = u64::try_from(ps.w)
                    .unwrap_or(0)
                    .saturating_mul(u64::try_from(ps.h).unwrap_or(0));
                let byte_size = u64::try_from(ps.size).ok();
                let key = (area, byte_size.unwrap_or(0));
                if best.as_ref().is_none_or(|b| key > (b.0, b.1)) {
                    best = Some((key.0, key.1, ps.r#type.clone(), byte_size));
                }
            }
            tl::enums::PhotoSize::Progressive(ps) => {
                let area = u64::try_from(ps.w)
                    .unwrap_or(0)
                    .saturating_mul(u64::try_from(ps.h).unwrap_or(0));
                let byte_size = ps.sizes.iter().filter_map(|&v| u64::try_from(v).ok()).max();
                let key = (area, byte_size.unwrap_or(0));
                if best.as_ref().is_none_or(|b| key > (b.0, b.1)) {
                    best = Some((key.0, key.1, ps.r#type.clone(), byte_size));
                }
            }
            tl::enums::PhotoSize::PhotoCachedSize(ps) => {
                let area = u64::try_from(ps.w)
                    .unwrap_or(0)
                    .saturating_mul(u64::try_from(ps.h).unwrap_or(0));
                let byte_size = u64::try_from(ps.bytes.len()).ok();
                let key = (area, byte_size.unwrap_or(0));
                if cached_best.as_ref().is_none_or(|b| key > (b.0, b.1)) {
                    cached_best = Some((key.0, key.1, ps.r#type.clone(), byte_size));
                }
            }
            _ => {}
        }
    }

    best.or(cached_best)
        .map(|(_, _, t, sz)| (t, sz))
        .unwrap_or_else(|| ("w".to_string(), None))
}

#[cfg(test)]
mod tests {
    use grammers_mtsender::{ConnectionParams, SenderPool};

    use super::*;
    use crate::session::TdlSession;

    #[tokio::test]
    async fn invalid_origin_ref_returns_explicit_error_not_empty_vec() {
        let session = std::sync::Arc::new(TdlSession::new(1));
        let pool = SenderPool::with_configuration(
            std::sync::Arc::new(session.adapter()),
            2040,
            ConnectionParams::default(),
        );
        let handle = MainHandle::for_test(
            pool.handle.thin.clone(),
            session,
            crate::grammers_backend::BackendConfig::default(),
        );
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
    }

    #[test]
    fn entities_drop_unsupported_variants() {
        let raw = vec![
            tl::enums::MessageEntity::Bold(tl::types::MessageEntityBold {
                offset: 0,
                length: 4,
            }),
            tl::enums::MessageEntity::Mention(tl::types::MessageEntityMention {
                offset: 5,
                length: 6,
            }),
            tl::enums::MessageEntity::Hashtag(tl::types::MessageEntityHashtag {
                offset: 12,
                length: 5,
            }),
            tl::enums::MessageEntity::Url(tl::types::MessageEntityUrl {
                offset: 18,
                length: 12,
            }),
        ];
        let session = crate::session::TdlSession::new(2);
        let parsed = from_tl_entities(&raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].kind, MessageEntityKind::Bold);
        assert_eq!(to_tl_entities(&parsed, &session).len(), 1);
    }

    #[test]
    fn outbound_mention_name_emits_input_entity_with_cached_access_hash() {
        let session = crate::session::TdlSession::new(2);
        session.seed_peer(PeerRefData {
            id: 42,
            kind: PeerIdKind::User,
            access_hash: Some(987_654),
        });

        let entities = vec![
            MessageEntityData {
                offset: 0,
                length: 5,
                kind: MessageEntityKind::MentionName { user_id: 42 },
            },
            MessageEntityData {
                offset: 6,
                length: 3,
                kind: MessageEntityKind::MentionName { user_id: 99 },
            },
        ];
        let tl_entities = to_tl_entities(&entities, &session);
        assert_eq!(
            tl_entities,
            vec![
                tl::enums::MessageEntity::InputMessageEntityMentionName(
                    tl::types::InputMessageEntityMentionName {
                        offset: 0,
                        length: 5,
                        user_id: tl::enums::InputUser::User(tl::types::InputUser {
                            user_id: 42,
                            access_hash: 987_654,
                        }),
                    },
                ),
                tl::enums::MessageEntity::InputMessageEntityMentionName(
                    tl::types::InputMessageEntityMentionName {
                        offset: 6,
                        length: 3,
                        user_id: tl::enums::InputUser::User(tl::types::InputUser {
                            user_id: 99,
                            access_hash: 0,
                        }),
                    },
                ),
            ]
        );
    }

    #[test]
    fn select_largest_photo_size_prefers_max_area_and_falls_back_to_cached() {
        let unsorted = vec![
            tl::enums::PhotoSize::Size(tl::types::PhotoSize {
                r#type: "y".to_string(),
                w: 1280,
                h: 720,
                size: 50_000,
            }),
            tl::enums::PhotoSize::Size(tl::types::PhotoSize {
                r#type: "s".to_string(),
                w: 100,
                h: 100,
                size: 1_500,
            }),
        ];
        assert_eq!(
            select_largest_photo_size(&unsorted),
            ("y".to_string(), Some(50_000))
        );

        let cached_only = vec![tl::enums::PhotoSize::PhotoCachedSize(
            tl::types::PhotoCachedSize {
                r#type: "m".to_string(),
                w: 320,
                h: 240,
                bytes: vec![0u8; 42],
            },
        )];
        assert_eq!(
            select_largest_photo_size(&cached_only),
            ("m".to_string(), Some(42))
        );
    }
}
