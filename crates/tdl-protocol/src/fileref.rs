use std::collections::HashSet;
use std::time::Duration;

use grammers_tl_types as tl;

use crate::error::ProtocolError;
use crate::grammers_backend::{MainHandle, invoke_dc_with_timeout};
use crate::session::TdlSession;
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
            let msgs = fetch_messages(handle, home_dc, peer, &[*message_id], timeout, None).await?;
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
    session: Option<&TdlSession>,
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
    Ok(extract_messages_from_tl_filtered(
        raw,
        peer,
        verify_peer,
        session,
    ))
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
    session: &TdlSession,
) -> Vec<MessageSummary> {
    extract_messages_from_tl_filtered(raw, fallback_peer, false, Some(session))
}

fn resolve_tl_message_peer(
    peer_id: &tl::enums::Peer,
    fallback_peer: &PeerRefData,
    chats: &[tl::enums::Chat],
    users: &[tl::enums::User],
    session: Option<&TdlSession>,
) -> PeerRefData {
    let (kind, id) = tl_peer_key(peer_id);
    if (kind, id) == (fallback_peer.kind, fallback_peer.id) {
        return fallback_peer.clone();
    }
    let from_payload = match kind {
        PeerIdKind::Channel => chats.iter().find_map(|chat| match chat {
            tl::enums::Chat::Channel(ch) if ch.id == id && !ch.min => ch.access_hash,
            _ => None,
        }),
        PeerIdKind::User => users.iter().find_map(|user| match user {
            tl::enums::User::User(u) if u.id == id && !u.min => u.access_hash,
            _ => None,
        }),
        PeerIdKind::Chat => None,
    };
    if let (Some(session), Some(access_hash)) = (session, from_payload) {
        session.seed_peer(PeerRefData {
            id,
            kind,
            access_hash: Some(access_hash),
        });
    }
    let access_hash = from_payload.or_else(|| {
        session
            .and_then(|s| s.cached_peer(kind, id))
            .and_then(|p| p.access_hash)
    });
    PeerRefData {
        id,
        kind,
        access_hash,
    }
}

fn seed_mentioned_users(
    extracted: &[MessageSummary],
    users: &[tl::enums::User],
    session: &TdlSession,
) {
    let mentioned_user_ids: HashSet<i64> = extracted
        .iter()
        .flat_map(|msg| msg.entities.iter())
        .filter_map(|ent| match ent.kind {
            MessageEntityKind::MentionName { user_id } => Some(user_id),
            _ => None,
        })
        .collect();
    if mentioned_user_ids.is_empty() {
        return;
    }
    for user in users {
        if let tl::enums::User::User(u) = user
            && !u.min
            && mentioned_user_ids.contains(&u.id)
            && let Some(access_hash) = u.access_hash
        {
            session.seed_peer(PeerRefData {
                id: u.id,
                kind: PeerIdKind::User,
                access_hash: Some(access_hash),
            });
        }
    }
}

fn extract_messages_from_tl_filtered(
    raw: tl::enums::messages::Messages,
    fallback_peer: &PeerRefData,
    verify_peer: bool,
    session: Option<&TdlSession>,
) -> Vec<MessageSummary> {
    let (msgs, chats, users) = match raw {
        tl::enums::messages::Messages::Messages(m) => (m.messages, m.chats, m.users),
        tl::enums::messages::Messages::Slice(m) => (m.messages, m.chats, m.users),
        tl::enums::messages::Messages::ChannelMessages(m) => (m.messages, m.chats, m.users),
        tl::enums::messages::Messages::NotModified(_) => (Vec::new(), Vec::new(), Vec::new()),
    };

    // A group-wide restriction can be present on the peer alone. Keep
    // the peer kind so a same-numbered user or channel stays independent.
    let protected_peers: HashSet<_> = chats
        .iter()
        .filter_map(|chat| match chat {
            tl::enums::Chat::Chat(c) if c.noforwards => Some((PeerIdKind::Chat, c.id)),
            tl::enums::Chat::Channel(c) if c.noforwards => Some((PeerIdKind::Channel, c.id)),
            _ => None,
        })
        .collect();
    let extracted: Vec<MessageSummary> = msgs
        .into_iter()
        .filter_map(|msg| match msg {
            tl::enums::Message::Message(m) => {
                let key = tl_peer_key(&m.peer_id);
                if verify_peer && key != (fallback_peer.kind, fallback_peer.id) {
                    return None;
                }
                let peer =
                    resolve_tl_message_peer(&m.peer_id, fallback_peer, &chats, &users, session);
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
                    noforwards: m.noforwards || protected_peers.contains(&key),
                    entities,
                })
            }
            _ => None,
        })
        .collect();

    if let Some(session) = session {
        seed_mentioned_users(&extracted, &users, session);
    }

    extracted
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
        let (slot, w, h, byte_size, r#type) = match entry {
            tl::enums::PhotoSize::Size(ps) => (
                &mut best,
                ps.w,
                ps.h,
                u64::try_from(ps.size).ok(),
                ps.r#type.as_str(),
            ),
            tl::enums::PhotoSize::Progressive(ps) => (
                &mut best,
                ps.w,
                ps.h,
                ps.sizes.iter().filter_map(|&v| u64::try_from(v).ok()).max(),
                ps.r#type.as_str(),
            ),
            tl::enums::PhotoSize::PhotoCachedSize(ps) => (
                &mut cached_best,
                ps.w,
                ps.h,
                u64::try_from(ps.bytes.len()).ok(),
                ps.r#type.as_str(),
            ),
            _ => continue,
        };
        let area = u64::try_from(w)
            .unwrap_or(0)
            .saturating_mul(u64::try_from(h).unwrap_or(0));
        let key = (area, byte_size.unwrap_or(0));
        if slot.as_ref().is_none_or(|b| key > (b.0, b.1)) {
            *slot = Some((key.0, key.1, r#type.to_string(), byte_size));
        }
    }

    best.or(cached_best)
        .map_or_else(|| ("w".to_string(), None), |(_, _, t, sz)| (t, sz))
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

    fn dummy_tl_user(id: i64, access_hash: Option<i64>, min: bool) -> tl::enums::User {
        tl::enums::User::User(tl::types::User {
            is_self: false,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min,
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
            stories_unavailable: false,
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
            access_hash,
            first_name: None,
            last_name: None,
            username: None,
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

    #[test]
    fn extract_messages_seeds_only_non_min_mentioned_users_for_outbound_entities() {
        let session = crate::session::TdlSession::new(2);
        let peer = PeerRefData {
            id: 1001,
            kind: PeerIdKind::Channel,
            access_hash: Some(555),
        };
        let raw = tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
            messages: vec![tl::enums::Message::Message(tl::types::Message {
                out: false,
                mentioned: false,
                media_unread: false,
                silent: false,
                post: false,
                from_scheduled: false,
                legacy: false,
                edit_hide: false,
                pinned: false,
                noforwards: false,
                invert_media: false,
                offline: false,
                video_processing_pending: false,
                paid_suggested_post_stars: false,
                paid_suggested_post_ton: false,
                id: 7,
                from_id: None,
                from_boosts_applied: None,
                saved_peer_id: None,
                peer_id: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 1001 }),
                fwd_from: None,
                via_bot_id: None,
                via_business_bot_id: None,
                reply_to: None,
                date: 1_700_000_000,
                message: "hi alice bob".to_string(),
                media: None,
                reply_markup: None,
                entities: Some(vec![
                    tl::enums::MessageEntity::MentionName(tl::types::MessageEntityMentionName {
                        offset: 3,
                        length: 5,
                        user_id: 42,
                    }),
                    tl::enums::MessageEntity::MentionName(tl::types::MessageEntityMentionName {
                        offset: 9,
                        length: 3,
                        user_id: 43,
                    }),
                ]),
                views: None,
                forwards: None,
                replies: None,
                edit_date: None,
                post_author: None,
                grouped_id: None,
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
                from_rank: None,
                guestchat_via_from: None,
                rich_message: None,
            })],
            topics: Vec::new(),
            chats: Vec::new(),
            users: vec![
                dummy_tl_user(42, Some(111_222), false),
                dummy_tl_user(43, Some(333_444), true),
                dummy_tl_user(44, Some(555_666), false),
            ],
        });

        let msgs = extract_messages_from_tl(raw, &peer, &session);
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            session
                .cached_peer(PeerIdKind::User, 42)
                .and_then(|p| p.access_hash),
            Some(111_222)
        );
        assert!(session.cached_peer(PeerIdKind::User, 43).is_none());
        assert!(session.cached_peer(PeerIdKind::User, 44).is_none());

        let outbound = to_tl_entities(&msgs[0].entities, &session);
        assert_eq!(
            outbound,
            vec![
                tl::enums::MessageEntity::InputMessageEntityMentionName(
                    tl::types::InputMessageEntityMentionName {
                        offset: 3,
                        length: 5,
                        user_id: tl::enums::InputUser::User(tl::types::InputUser {
                            user_id: 42,
                            access_hash: 111_222,
                        }),
                    },
                ),
                tl::enums::MessageEntity::InputMessageEntityMentionName(
                    tl::types::InputMessageEntityMentionName {
                        offset: 9,
                        length: 3,
                        user_id: tl::enums::InputUser::User(tl::types::InputUser {
                            user_id: 43,
                            access_hash: 0,
                        }),
                    },
                ),
            ]
        );
    }

    #[test]
    fn extract_messages_resolves_cross_peer_channel_replies_and_media_origin() {
        let session = crate::session::TdlSession::new(2);
        let broadcast_channel = PeerRefData {
            id: 1001,
            kind: PeerIdKind::Channel,
            access_hash: Some(555),
        };
        let linked_channel = tl::enums::Chat::Channel(tl::types::Channel {
            creator: false,
            left: false,
            broadcast: false,
            verified: false,
            megagroup: true,
            restricted: false,
            signatures: false,
            min: false,
            scam: false,
            has_link: true,
            has_geo: false,
            slowmode_enabled: false,
            call_active: false,
            call_not_empty: false,
            fake: false,
            gigagroup: false,
            noforwards: false,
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
            id: 2002,
            access_hash: Some(888_999),
            title: "Discussion".to_string(),
            username: None,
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
        let doc = tl::enums::Document::Document(tl::types::Document {
            id: 9001,
            access_hash: 4242,
            file_reference: vec![1, 2, 3],
            date: 1_700_000_000,
            mime_type: "application/octet-stream".to_string(),
            size: 1024,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes: vec![tl::enums::DocumentAttribute::Filename(
                tl::types::DocumentAttributeFilename {
                    file_name: "reply.bin".to_string(),
                },
            )],
        });
        let raw =
            tl::enums::messages::Messages::ChannelMessages(tl::types::messages::ChannelMessages {
                inexact: false,
                pts: 1,
                count: 1,
                offset_id_offset: None,
                messages: vec![tl::enums::Message::Message(tl::types::Message {
                    out: false,
                    mentioned: false,
                    media_unread: false,
                    silent: false,
                    post: false,
                    from_scheduled: false,
                    legacy: false,
                    edit_hide: false,
                    pinned: false,
                    noforwards: false,
                    invert_media: false,
                    offline: false,
                    video_processing_pending: false,
                    paid_suggested_post_stars: false,
                    paid_suggested_post_ton: false,
                    id: 77,
                    from_id: None,
                    from_boosts_applied: None,
                    saved_peer_id: None,
                    peer_id: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 2002 }),
                    fwd_from: None,
                    via_bot_id: None,
                    via_business_bot_id: None,
                    reply_to: None,
                    date: 1_700_000_000,
                    message: "comment".to_string(),
                    media: Some(tl::enums::MessageMedia::Document(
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
                    )),
                    reply_markup: None,
                    entities: None,
                    views: None,
                    forwards: None,
                    replies: None,
                    edit_date: None,
                    post_author: None,
                    grouped_id: None,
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
                    from_rank: None,
                    guestchat_via_from: None,
                    rich_message: None,
                })],
                topics: Vec::new(),
                chats: vec![linked_channel],
                users: Vec::new(),
            });

        let msgs = extract_messages_from_tl(raw, &broadcast_channel, &session);
        let expected_linked = PeerRefData {
            id: 2002,
            kind: PeerIdKind::Channel,
            access_hash: Some(888_999),
        };
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].peer, expected_linked);
        let media = msgs[0].media.as_ref().expect("media extracted");
        assert_eq!(
            media.origin,
            OriginRef::Message {
                peer: expected_linked.clone(),
                message_id: 77,
            }
        );
        assert_eq!(
            session.cached_peer(PeerIdKind::Channel, 2002),
            Some(expected_linked)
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
