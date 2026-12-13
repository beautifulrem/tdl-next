use grammers_tl_types as tl;

use super::GrammersBackend;
use crate::error::ProtocolError;
use crate::fileref::{extract_messages_from_tl, to_input_peer, to_tl_entities};
use crate::takeout::wrap_with_takeout;
use crate::types::{
    FileLocation, ForwardRequest, HistoryQuery, MessageSummary, PeerRefData, SendExistingMediaItem,
    SendExistingMediaRequest, SendMediaRequest, SendTextRequest, TakeoutSessionId,
    UploadedFileDescriptor,
};

struct PreparedMediaItem {
    media: tl::enums::InputMedia,
    caption: String,
    entities: Option<Vec<tl::enums::MessageEntity>>,
}

impl GrammersBackend {
    async fn invoke_home_with_optional_takeout<R>(
        &self,
        req: R,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Result<R::Return, ProtocolError>
    where
        R: tl::RemoteCall,
    {
        match takeout_id {
            Some(tid) => self.invoke_home(&wrap_with_takeout(tid, req)).await,
            None => self.invoke_home(&req).await,
        }
    }

    pub(super) async fn get_history_impl(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.message_page(peer, None, query).await
    }

    pub(super) async fn get_replies_impl(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.message_page(peer, Some(msg_id), query).await
    }

    /// Pages `messages.getHistory` (`thread` `None`) or `messages.getReplies` (`Some(msg_id)`)
    /// until a page yields at least one extracted message or Telegram reports no more raw
    /// entries. A page that extracts to nothing (all service/empty/filtered) is not EOF:
    /// the raw cursor is advanced and the next page is fetched.
    async fn message_page(
        &self,
        peer: &PeerRefData,
        thread: Option<i32>,
        mut query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        loop {
            // Apply a relative offset once. If extraction drops the entire
            // page, continue strictly before its last raw entry.
            let add_offset = std::mem::take(&mut query.add_offset);
            let raw = match thread {
                Some(msg_id) => {
                    let req = tl::functions::messages::GetReplies {
                        peer: to_input_peer(peer),
                        msg_id,
                        offset_id: query.offset_id,
                        offset_date: query.offset_date,
                        add_offset,
                        limit: query.limit,
                        max_id: 0,
                        min_id: query.min_id,
                        hash: 0,
                    };
                    self.invoke_home_with_optional_takeout(req, query.takeout_id)
                        .await?
                }
                None => {
                    let req = tl::functions::messages::GetHistory {
                        peer: to_input_peer(peer),
                        offset_id: query.offset_id,
                        offset_date: query.offset_date,
                        add_offset,
                        limit: query.limit,
                        max_id: 0,
                        min_id: query.min_id,
                        hash: 0,
                    };
                    self.invoke_home_with_optional_takeout(req, query.takeout_id)
                        .await?
                }
            };
            let last = match &raw {
                tl::enums::messages::Messages::Messages(m) => m.messages.last(),
                tl::enums::messages::Messages::Slice(m) => m.messages.last(),
                tl::enums::messages::Messages::ChannelMessages(m) => m.messages.last(),
                tl::enums::messages::Messages::NotModified(_) => None,
            };
            let Some(last) = last else {
                return Ok(Vec::new());
            };
            let next = match last {
                tl::enums::Message::Message(m) => m.id,
                tl::enums::Message::Service(m) => m.id,
                tl::enums::Message::Empty(m) => m.id,
            };
            let batch = extract_messages_from_tl(raw, peer, &self.session);
            if !batch.is_empty() {
                return Ok(batch);
            }
            // A page of filtered service/empty messages is not EOF. Advance by the raw cursor.
            if next <= 0 || (add_offset >= 0 && query.offset_id > 0 && next >= query.offset_id) {
                return Err(ProtocolError::ProtocolViolation(
                    "message pagination did not advance".into(),
                ));
            }
            query.offset_id = next;
            query.offset_date = 0;
        }
    }

    async fn invoke_updates<R: tl::RemoteCall<Return = tl::enums::Updates>>(
        &self,
        req: &R,
        target: &PeerRefData,
        random_ids: &[i64],
    ) -> Result<Vec<i32>, ProtocolError> {
        let updates = self.invoke_home(req).await?;
        Ok(collect_update_msg_ids(updates, target, random_ids))
    }

    pub(super) async fn send_text_message_impl(
        &self,
        req: SendTextRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        let peer = to_input_peer(&req.target);
        let reply_to = build_input_reply_to(req.reply_to_topic_id);
        let entities =
            (!req.entities.is_empty()).then(|| to_tl_entities(&req.entities, &self.session));
        let random_id = next_random_i64()?;

        self.invoke_updates(
            &tl::functions::messages::SendMessage {
                no_webpage: false,
                silent: req.silent,
                background: false,
                clear_draft: false,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                allow_paid_floodskip: false,
                peer,
                reply_to,
                message: req.text,
                random_id,
                reply_markup: None,
                entities,
                schedule_date: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                rich_message: None,
            },
            &req.target,
            &[random_id],
        )
        .await
    }

    pub(super) async fn prepare_media_album_impl(
        &self,
        req: &SendMediaRequest,
    ) -> Result<Option<SendExistingMediaRequest>, ProtocolError> {
        if req.items.len() < 2 {
            return Ok(None);
        }
        let peer = to_input_peer(&req.target);
        let mut items = Vec::with_capacity(req.items.len());
        for item in &req.items {
            let uploaded = self
                .invoke_home(&tl::functions::messages::UploadMedia {
                    business_connection_id: None,
                    peer: peer.clone(),
                    media: build_input_media(item.clone()),
                })
                .await?;
            items.push(SendExistingMediaItem {
                location: uploaded_media_location(uploaded)?,
                caption: item.caption.clone(),
                caption_entities: item.caption_entities.clone(),
            });
        }
        Ok(Some(SendExistingMediaRequest {
            target: req.target.clone(),
            reply_to_topic_id: req.reply_to_topic_id,
            silent: req.silent,
            items,
        }))
    }

    async fn send_media_items_impl(
        &self,
        target: &PeerRefData,
        reply_to_topic_id: Option<i32>,
        silent: bool,
        items: Vec<PreparedMediaItem>,
    ) -> Result<Vec<i32>, ProtocolError> {
        let peer = to_input_peer(target);
        let reply_to = build_input_reply_to(reply_to_topic_id);

        if items.len() > 1 {
            let mut multi_media = Vec::with_capacity(items.len());
            for item in items {
                multi_media.push(tl::enums::InputSingleMedia::Media(
                    tl::types::InputSingleMedia {
                        media: item.media,
                        random_id: next_random_i64()?,
                        message: item.caption,
                        entities: item.entities,
                    },
                ));
            }
            let random_ids: Vec<i64> = multi_media
                .iter()
                .map(|tl::enums::InputSingleMedia::Media(m)| m.random_id)
                .collect();
            self.invoke_updates(
                &tl::functions::messages::SendMultiMedia {
                    silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    multi_media,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                },
                target,
                &random_ids,
            )
            .await
        } else if let Some(item) = items.into_iter().next() {
            let random_id = next_random_i64()?;
            self.invoke_updates(
                &tl::functions::messages::SendMedia {
                    silent,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    peer,
                    reply_to,
                    media: item.media,
                    message: item.caption,
                    random_id,
                    reply_markup: None,
                    entities: item.entities,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                    suggested_post: None,
                    schedule_repeat_period: None,
                },
                target,
                &[random_id],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    }

    pub(super) async fn send_media_impl(
        &self,
        req: SendMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        if let Some(album) = self.prepare_media_album_impl(&req).await? {
            return self.send_existing_media_impl(album).await;
        }
        let items = req
            .items
            .into_iter()
            .map(|mut item| PreparedMediaItem {
                entities: (!item.caption_entities.is_empty())
                    .then(|| to_tl_entities(&item.caption_entities, &self.session)),
                caption: std::mem::take(&mut item.caption),
                media: build_input_media(item),
            })
            .collect();
        self.send_media_items_impl(&req.target, req.reply_to_topic_id, req.silent, items)
            .await
    }

    pub(super) async fn send_existing_media_impl(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        let items = req
            .items
            .into_iter()
            .map(|item| {
                Ok(PreparedMediaItem {
                    media: build_existing_input_media(item.location)?,
                    caption: item.caption,
                    entities: (!item.caption_entities.is_empty())
                        .then(|| to_tl_entities(&item.caption_entities, &self.session)),
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        self.send_media_items_impl(&req.target, req.reply_to_topic_id, req.silent, items)
            .await
    }

    pub(super) async fn forward_messages_impl(
        &self,
        req: ForwardRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        let mut random_id = Vec::with_capacity(req.message_ids.len());
        for _ in &req.message_ids {
            random_id.push(next_random_i64()?);
        }
        let sent_random_ids = random_id.clone();
        self.invoke_updates(
            &tl::functions::messages::ForwardMessages {
                silent: req.silent,
                background: false,
                with_my_score: false,
                drop_author: req.drop_author,
                drop_media_captions: req.drop_captions,
                noforwards: false,
                from_ephemeral: false,
                allow_paid_floodskip: false,
                from_peer: to_input_peer(&req.from),
                id: req.message_ids,
                random_id,
                to_peer: to_input_peer(&req.to),
                top_msg_id: forum_topic_root(req.reply_to_topic_id),
                reply_to: None,
                schedule_date: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                video_timestamp: None,
                allow_paid_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
            },
            &req.to,
            &sent_random_ids,
        )
        .await
    }
}

fn to_input_file(desc: UploadedFileDescriptor) -> tl::enums::InputFile {
    if desc.is_big {
        tl::enums::InputFile::Big(tl::types::InputFileBig {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name,
        })
    } else {
        tl::enums::InputFile::File(tl::types::InputFile {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name,
            md5_checksum: desc.md5_checksum,
        })
    }
}

fn forum_topic_root(topic_id: Option<i32>) -> Option<i32> {
    // Posts to General (topic 1) use ordinary group routing.
    topic_id.filter(|&id| id > 1)
}

fn build_input_reply_to(topic_id: Option<i32>) -> Option<tl::enums::InputReplyTo> {
    forum_topic_root(topic_id).map(|id| {
        tl::enums::InputReplyTo::Message(tl::types::InputReplyToMessage {
            reply_to_msg_id: id,
            // top_msg_id is only set for replies to a different message inside the topic.
            top_msg_id: None,
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            quote_rich: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
        })
    })
}

fn build_input_media(mut desc: UploadedFileDescriptor) -> tl::enums::InputMedia {
    if desc.is_photo {
        tl::enums::InputMedia::UploadedPhoto(tl::types::InputMediaUploadedPhoto {
            spoiler: false,
            file: to_input_file(desc),
            stickers: None,
            ttl_seconds: None,
            video: None,
            live_photo: false,
        })
    } else {
        let mut attributes = vec![tl::enums::DocumentAttribute::Filename(
            tl::types::DocumentAttributeFilename {
                file_name: desc.name.clone(),
            },
        )];
        if let Some(vm) = desc.video_meta {
            attributes.push(tl::enums::DocumentAttribute::Video(
                tl::types::DocumentAttributeVideo {
                    round_message: vm.round_message,
                    supports_streaming: vm.supports_streaming,
                    nosound: false,
                    duration: (vm.duration_ms as f64) / 1000.0,
                    w: vm.width,
                    h: vm.height,
                    preload_prefix_size: None,
                    video_start_ts: None,
                    video_codec: None,
                },
            ));
        }
        if let Some(am) = desc.audio_meta.take() {
            attributes.push(tl::enums::DocumentAttribute::Audio(
                tl::types::DocumentAttributeAudio {
                    voice: am.voice,
                    duration: am.duration_secs,
                    title: am.title,
                    performer: am.performer,
                    waveform: None,
                },
            ));
        }
        let force_file = desc.force_file;
        let thumb = desc.thumb.take().map(|thumb| to_input_file(*thumb));
        let mime_type = std::mem::take(&mut desc.mime_type);
        tl::enums::InputMedia::UploadedDocument(tl::types::InputMediaUploadedDocument {
            nosound_video: false,
            force_file,
            spoiler: false,
            file: to_input_file(desc),
            thumb,
            mime_type,
            attributes,
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        })
    }
}

fn uploaded_media_location(media: tl::enums::MessageMedia) -> Result<FileLocation, ProtocolError> {
    match media {
        tl::enums::MessageMedia::Photo(msg_media) => {
            let Some(tl::enums::Photo::Photo(photo)) = msg_media.photo else {
                return Err(ProtocolError::ProtocolViolation(
                    "messages.uploadMedia returned no photo".to_string(),
                ));
            };
            Ok(FileLocation::Photo {
                dc_id: photo.dc_id,
                id: photo.id,
                access_hash: photo.access_hash,
                file_reference: photo.file_reference,
                thumb_size: String::new(),
            })
        }
        tl::enums::MessageMedia::Document(msg_media) => {
            let Some(tl::enums::Document::Document(document)) = msg_media.document else {
                return Err(ProtocolError::ProtocolViolation(
                    "messages.uploadMedia returned no document".to_string(),
                ));
            };
            Ok(FileLocation::Document {
                dc_id: document.dc_id,
                id: document.id,
                access_hash: document.access_hash,
                file_reference: document.file_reference,
                thumb_size: None,
            })
        }
        _ => Err(ProtocolError::ProtocolViolation(
            "messages.uploadMedia returned unsupported media".to_string(),
        )),
    }
}

fn build_existing_input_media(
    location: FileLocation,
) -> Result<tl::enums::InputMedia, ProtocolError> {
    match location {
        FileLocation::Photo {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(input_photo(id, access_hash, file_reference)),
        FileLocation::Document {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(input_document(id, access_hash, file_reference)),
        FileLocation::PeerPhoto { .. } => Err(ProtocolError::InvalidLink(
            "cannot send PeerPhoto as existing message media".to_string(),
        )),
    }
}

fn input_photo(id: i64, access_hash: i64, file_reference: Vec<u8>) -> tl::enums::InputMedia {
    tl::enums::InputMedia::Photo(tl::types::InputMediaPhoto {
        spoiler: false,
        live_photo: false,
        id: tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
            id,
            access_hash,
            file_reference,
        }),
        ttl_seconds: None,
        video: None,
    })
}

fn input_document(id: i64, access_hash: i64, file_reference: Vec<u8>) -> tl::enums::InputMedia {
    tl::enums::InputMedia::Document(tl::types::InputMediaDocument {
        spoiler: false,
        id: tl::enums::InputDocument::Document(tl::types::InputDocument {
            id,
            access_hash,
            file_reference,
        }),
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
        query: None,
    })
}

fn push_unique_id(out: &mut Vec<i32>, id: i32) {
    if !out.contains(&id) {
        out.push(id);
    }
}

fn collect_update_list_msg_ids(
    updates: Vec<tl::enums::Update>,
    target: &PeerRefData,
    random_ids: &[i64],
) -> Vec<i32> {
    let mut by_random_id = vec![None; random_ids.len()];
    let mut by_target_peer = Vec::new();
    let mut has_mappings = false;

    for upd in updates {
        match upd {
            tl::enums::Update::MessageId(m) => {
                has_mappings = true;
                if let Some(index) = random_ids.iter().position(|&id| id == m.random_id)
                    && let Some(previous) = by_random_id[index].replace(m.id)
                    && previous != m.id
                {
                    // Two assignments for one request cannot confirm two distinct items.
                    return Vec::new();
                }
            }
            tl::enums::Update::NewMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message
                    && inner.out
                    && crate::fileref::tl_peer_key(&inner.peer_id) == (target.kind, target.id)
                {
                    push_unique_id(&mut by_target_peer, inner.id);
                }
            }
            tl::enums::Update::NewChannelMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message
                    && inner.out
                    && crate::fileref::tl_peer_key(&inner.peer_id) == (target.kind, target.id)
                {
                    push_unique_id(&mut by_target_peer, inner.id);
                }
            }
            _ => {}
        }
    }

    if has_mappings {
        // Never fill missing acknowledgements with unrelated bundled updates.
        by_random_id.into_iter().flatten().collect()
    } else {
        by_target_peer
    }
}

fn collect_update_msg_ids(
    updates: tl::enums::Updates,
    target: &PeerRefData,
    random_ids: &[i64],
) -> Vec<i32> {
    match updates {
        tl::enums::Updates::Updates(u) => {
            collect_update_list_msg_ids(u.updates, target, random_ids)
        }
        tl::enums::Updates::Combined(u) => {
            collect_update_list_msg_ids(u.updates, target, random_ids)
        }
        tl::enums::Updates::UpdateShortMessage(m)
            if m.out && target.kind == crate::PeerIdKind::User && m.user_id == target.id =>
        {
            vec![m.id]
        }
        tl::enums::Updates::UpdateShortChatMessage(m)
            if m.out && target.kind == crate::PeerIdKind::Chat && m.chat_id == target.id =>
        {
            vec![m.id]
        }
        tl::enums::Updates::UpdateShortSentMessage(m) => vec![m.id],
        _ => Vec::new(),
    }
}

fn next_random_i64() -> Result<i64, ProtocolError> {
    let mut buf = [0u8; 8];
    getrandom::fill(&mut buf)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    Ok(i64::from_le_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PeerIdKind;

    fn bare_msg(id: i32, peer_id: tl::enums::Peer, out: bool) -> tl::enums::Message {
        tl::enums::Message::Message(tl::types::Message {
            out,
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
            id,
            from_id: None,
            from_boosts_applied: None,
            saved_peer_id: None,
            peer_id,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            reply_to: None,
            date: 100,
            message: String::new(),
            media: None,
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
        })
    }

    #[test]
    fn album_receipts_bind_each_request_id_to_one_message() {
        let target = PeerRefData {
            id: 42,
            kind: PeerIdKind::Channel,
            access_hash: None,
        };
        let mapping = |random_id, id| {
            tl::enums::Update::MessageId(tl::types::UpdateMessageId { random_id, id })
        };
        let collect = |updates| collect_update_list_msg_ids(updates, &target, &[3, 4]);
        assert_eq!(collect(vec![mapping(4, 42), mapping(3, 41)]), vec![41, 42]);
        assert!(collect(vec![mapping(3, 41), mapping(3, 42)]).is_empty());
        assert!(collect(vec![mapping(0, 41), mapping(0, 42)]).is_empty());
    }

    #[test]
    fn collect_update_msg_ids_ignores_unrelated_bundled_messages() {
        let target = PeerRefData {
            id: 42,
            kind: PeerIdKind::Channel,
            access_hash: Some(99),
        };
        let updates = tl::enums::Updates::Updates(tl::types::Updates {
            updates: vec![
                tl::enums::Update::MessageId(tl::types::UpdateMessageId {
                    id: 777,
                    random_id: 12345,
                }),
                tl::enums::Update::NewMessage(tl::types::UpdateNewMessage {
                    message: bare_msg(
                        999,
                        tl::enums::Peer::User(tl::types::PeerUser { user_id: 555 }),
                        true,
                    ),
                    pts: 1,
                    pts_count: 1,
                }),
                tl::enums::Update::NewChannelMessage(tl::types::UpdateNewChannelMessage {
                    message: bare_msg(
                        888,
                        tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 42 }),
                        true,
                    ),
                    pts: 2,
                    pts_count: 1,
                }),
            ],
            users: Vec::new(),
            chats: Vec::new(),
            date: 100,
            seq: 1,
        });
        let ids = collect_update_msg_ids(updates, &target, &[12345]);
        assert_eq!(ids, vec![777]);

        // An incoming message from the right peer still cannot acknowledge our send.
        let peer_only = |out| {
            tl::enums::Updates::Updates(tl::types::Updates {
                updates: vec![
                    tl::enums::Update::NewMessage(tl::types::UpdateNewMessage {
                        message: bare_msg(
                            999,
                            tl::enums::Peer::User(tl::types::PeerUser { user_id: 555 }),
                            true,
                        ),
                        pts: 1,
                        pts_count: 1,
                    }),
                    tl::enums::Update::NewChannelMessage(tl::types::UpdateNewChannelMessage {
                        message: bare_msg(
                            888,
                            tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 42 }),
                            out,
                        ),
                        pts: 2,
                        pts_count: 1,
                    }),
                ],
                users: Vec::new(),
                chats: Vec::new(),
                date: 100,
                seq: 1,
            })
        };
        assert!(collect_update_msg_ids(peer_only(false), &target, &[54321]).is_empty());
        let peer_ids = collect_update_msg_ids(peer_only(true), &target, &[54321]);
        assert_eq!(peer_ids, vec![888]);
    }
}
