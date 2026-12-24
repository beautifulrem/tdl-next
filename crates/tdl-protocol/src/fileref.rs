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
            return Ok(msgs
                .into_iter()
                .flat_map(|m| m.media.into_iter().chain(m.alt_videos))
                .collect());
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
                let alt_videos = extract_alt_videos(m.media.as_ref(), &origin);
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
                    alt_videos,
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

fn document_summary(doc: &tl::types::Document, origin: OriginRef) -> MediaSummary {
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
    MediaSummary {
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
    }
}

/// The versions of a video that Telegram converted to other qualities. The same list can hold
/// streaming playlists and preview images, which are not videos.
fn extract_alt_videos(
    media: Option<&tl::enums::MessageMedia>,
    origin: &OriginRef,
) -> Vec<MediaSummary> {
    let Some(tl::enums::MessageMedia::Document(tl::types::MessageMediaDocument {
        alt_documents: Some(documents),
        ..
    })) = media
    else {
        return Vec::new();
    };
    documents
        .iter()
        .filter_map(|document| match document {
            tl::enums::Document::Document(doc) if doc.mime_type.starts_with("video/") => {
                Some(document_summary(doc, origin.clone()))
            }
            _ => None,
        })
        .collect()
}

fn extract_media(media: &tl::enums::MessageMedia, origin: OriginRef) -> Option<MediaSummary> {
    match media {
        tl::enums::MessageMedia::Document(doc_wrap) => match &doc_wrap.document {
            Some(tl::enums::Document::Document(doc)) => Some(document_summary(doc, origin)),
            _ => None,
        },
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
mod tests;
