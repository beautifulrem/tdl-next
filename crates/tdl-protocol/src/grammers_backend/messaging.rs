use grammers_tl_types as tl;

use super::{GrammersBackend, invoke_dc_with_timeout};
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
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        match takeout_id {
            Some(tid) => {
                invoke_dc_with_timeout(
                    &handle,
                    home_dc,
                    &wrap_with_takeout(tid, req),
                    self.config.reconnect_timeout,
                )
                .await
            }
            None => {
                invoke_dc_with_timeout(&handle, home_dc, &req, self.config.reconnect_timeout).await
            }
        }
    }

    pub(super) async fn get_history_impl(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        let req = tl::functions::messages::GetHistory {
            peer: to_input_peer(peer)?,
            offset_id: query.offset_id,
            offset_date: query.offset_date,
            add_offset: query.add_offset,
            limit: query.limit,
            max_id: query.max_id,
            min_id: query.min_id,
            hash: 0,
        };
        let raw = self
            .invoke_home_with_optional_takeout(req, query.takeout_id)
            .await?;
        Ok(extract_messages_from_tl(raw, peer))
    }

    pub(super) async fn get_replies_impl(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        let req = tl::functions::messages::GetReplies {
            peer: to_input_peer(peer)?,
            msg_id,
            offset_id: query.offset_id,
            offset_date: query.offset_date,
            add_offset: query.add_offset,
            limit: query.limit,
            max_id: query.max_id,
            min_id: query.min_id,
            hash: 0,
        };
        let raw = self
            .invoke_home_with_optional_takeout(req, query.takeout_id)
            .await?;
        Ok(extract_messages_from_tl(raw, peer))
    }

    pub(super) async fn send_text_message_impl(
        &self,
        req: SendTextRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let peer = to_input_peer(&req.target)?;
        let reply_to = build_input_reply_to(req.reply_to_msg_id, req.reply_to_topic_id);
        let entities = (!req.entities.is_empty()).then(|| to_tl_entities(&req.entities));

        let updates = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::messages::SendMessage {
                no_webpage: req.no_webpage,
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
                random_id: next_random_i64()?,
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
            self.config.reconnect_timeout,
        )
        .await?;
        let mut sent_ids = Vec::new();
        collect_update_msg_ids(updates, &mut sent_ids);
        Ok(sent_ids)
    }

    async fn send_media_items_impl(
        &self,
        target: &PeerRefData,
        reply_to_msg_id: Option<i32>,
        reply_to_topic_id: Option<i32>,
        silent: bool,
        items: Vec<PreparedMediaItem>,
    ) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let peer = to_input_peer(target)?;
        let reply_to = build_input_reply_to(reply_to_msg_id, reply_to_topic_id);

        let mut sent_ids = Vec::new();
        if items.len() > 1 {
            let mut multi = Vec::with_capacity(items.len());
            for item in items {
                let media = if matches!(
                    item.media,
                    tl::enums::InputMedia::UploadedPhoto(_)
                        | tl::enums::InputMedia::UploadedDocument(_)
                ) {
                    let uploaded = invoke_dc_with_timeout(
                        &handle,
                        home_dc,
                        &tl::functions::messages::UploadMedia {
                            business_connection_id: None,
                            peer: peer.clone(),
                            media: item.media.clone(),
                        },
                        self.config.reconnect_timeout,
                    )
                    .await?;
                    input_media_from_uploaded_media(uploaded)?
                } else {
                    item.media
                };
                multi.push(tl::enums::InputSingleMedia::Media(
                    tl::types::InputSingleMedia {
                        media,
                        random_id: next_random_i64()?,
                        message: item.caption,
                        entities: item.entities,
                    },
                ));
            }
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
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
                    multi_media: multi,
                    schedule_date: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                },
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        } else if let Some(item) = items.into_iter().next() {
            let updates = invoke_dc_with_timeout(
                &handle,
                home_dc,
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
                    random_id: next_random_i64()?,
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
                self.config.reconnect_timeout,
            )
            .await?;
            collect_update_msg_ids(updates, &mut sent_ids);
        }
        Ok(sent_ids)
    }

    pub(super) async fn send_media_impl(
        &self,
        req: SendMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        let items = req
            .items
            .iter()
            .map(|item| PreparedMediaItem {
                media: build_input_media(item),
                caption: item.caption.clone(),
                entities: (!item.caption_entities.is_empty())
                    .then(|| to_tl_entities(&item.caption_entities)),
            })
            .collect();
        self.send_media_items_impl(
            &req.target,
            req.reply_to_msg_id,
            req.reply_to_topic_id,
            req.silent,
            items,
        )
        .await
    }

    pub(super) async fn send_existing_media_impl(
        &self,
        req: SendExistingMediaRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        let items = req
            .items
            .iter()
            .map(|item| {
                Ok(PreparedMediaItem {
                    media: build_existing_input_media(item)?,
                    caption: item.caption.clone(),
                    entities: (!item.caption_entities.is_empty())
                        .then(|| to_tl_entities(&item.caption_entities)),
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        self.send_media_items_impl(
            &req.target,
            req.reply_to_msg_id,
            req.reply_to_topic_id,
            req.silent,
            items,
        )
        .await
    }

    pub(super) async fn forward_messages_impl(
        &self,
        req: ForwardRequest,
    ) -> Result<Vec<i32>, ProtocolError> {
        self.ensure_home_ready().await?;
        let handle = self.main.read().await.handle.clone();
        let home_dc = self.session.home_dc_id();
        let mut random_id = Vec::with_capacity(req.message_ids.len());
        for _ in &req.message_ids {
            random_id.push(next_random_i64()?);
        }
        let updates = invoke_dc_with_timeout(
            &handle,
            home_dc,
            &tl::functions::messages::ForwardMessages {
                silent: req.silent,
                background: false,
                with_my_score: false,
                drop_author: req.drop_author,
                drop_media_captions: req.drop_captions,
                noforwards: false,
                from_ephemeral: false,
                allow_paid_floodskip: false,
                from_peer: to_input_peer(&req.from)?,
                id: req.message_ids,
                random_id,
                to_peer: to_input_peer(&req.to)?,
                top_msg_id: req.reply_to_topic_id.filter(|&id| id > 0),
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
            self.config.reconnect_timeout,
        )
        .await?;
        let mut ids = Vec::new();
        collect_update_msg_ids(updates, &mut ids);
        Ok(ids)
    }
}

fn to_input_file(desc: &UploadedFileDescriptor) -> tl::enums::InputFile {
    if desc.is_big {
        tl::enums::InputFile::Big(tl::types::InputFileBig {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name.clone(),
        })
    } else {
        tl::enums::InputFile::File(tl::types::InputFile {
            id: desc.file_id,
            parts: desc.parts,
            name: desc.name.clone(),
            md5_checksum: desc.md5_checksum.clone(),
        })
    }
}

fn build_input_reply_to(
    msg_id: Option<i32>,
    topic_id: Option<i32>,
) -> Option<tl::enums::InputReplyTo> {
    let reply_msg = msg_id.filter(|&id| id > 0);
    let top_msg = topic_id.filter(|&id| id > 0);
    reply_msg.or(top_msg).map(|id| {
        tl::enums::InputReplyTo::Message(tl::types::InputReplyToMessage {
            reply_to_msg_id: id,
            top_msg_id: top_msg,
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

fn build_input_media(desc: &UploadedFileDescriptor) -> tl::enums::InputMedia {
    let file = to_input_file(desc);
    if desc.is_photo {
        tl::enums::InputMedia::UploadedPhoto(tl::types::InputMediaUploadedPhoto {
            spoiler: false,
            file,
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
                    nosound: desc.nosound_video,
                    duration: (vm.duration_ms as f64) / 1000.0,
                    w: vm.width,
                    h: vm.height,
                    preload_prefix_size: None,
                    video_start_ts: None,
                    video_codec: None,
                },
            ));
        }
        if let Some(ref am) = desc.audio_meta {
            attributes.push(tl::enums::DocumentAttribute::Audio(
                tl::types::DocumentAttributeAudio {
                    voice: am.voice,
                    duration: am.duration_secs,
                    title: am.title.clone(),
                    performer: am.performer.clone(),
                    waveform: None,
                },
            ));
        }
        tl::enums::InputMedia::UploadedDocument(tl::types::InputMediaUploadedDocument {
            nosound_video: desc.nosound_video,
            force_file: desc.force_file,
            spoiler: false,
            file,
            thumb: desc.thumb.as_deref().map(to_input_file),
            mime_type: desc.mime_type.clone(),
            attributes,
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        })
    }
}

fn input_media_from_uploaded_media(
    media: tl::enums::MessageMedia,
) -> Result<tl::enums::InputMedia, ProtocolError> {
    match media {
        tl::enums::MessageMedia::Photo(msg_media) => {
            let Some(tl::enums::Photo::Photo(photo)) = msg_media.photo else {
                return Err(ProtocolError::ProtocolViolation(
                    "messages.uploadMedia returned no photo".to_string(),
                ));
            };
            Ok(tl::enums::InputMedia::Photo(tl::types::InputMediaPhoto {
                spoiler: false,
                live_photo: false,
                id: tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                    id: photo.id,
                    access_hash: photo.access_hash,
                    file_reference: photo.file_reference,
                }),
                ttl_seconds: None,
                video: None,
            }))
        }
        tl::enums::MessageMedia::Document(msg_media) => {
            let Some(tl::enums::Document::Document(document)) = msg_media.document else {
                return Err(ProtocolError::ProtocolViolation(
                    "messages.uploadMedia returned no document".to_string(),
                ));
            };
            Ok(tl::enums::InputMedia::Document(
                tl::types::InputMediaDocument {
                    spoiler: false,
                    id: tl::enums::InputDocument::Document(tl::types::InputDocument {
                        id: document.id,
                        access_hash: document.access_hash,
                        file_reference: document.file_reference,
                    }),
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                    query: None,
                },
            ))
        }
        _ => Err(ProtocolError::ProtocolViolation(
            "messages.uploadMedia returned unsupported media".to_string(),
        )),
    }
}

fn build_existing_input_media(
    item: &SendExistingMediaItem,
) -> Result<tl::enums::InputMedia, ProtocolError> {
    match &item.location {
        FileLocation::Photo {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(tl::enums::InputMedia::Photo(tl::types::InputMediaPhoto {
            spoiler: item.spoiler,
            live_photo: false,
            id: tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                id: *id,
                access_hash: *access_hash,
                file_reference: file_reference.clone(),
            }),
            ttl_seconds: None,
            video: None,
        })),
        FileLocation::Document {
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(tl::enums::InputMedia::Document(
            tl::types::InputMediaDocument {
                spoiler: item.spoiler,
                id: tl::enums::InputDocument::Document(tl::types::InputDocument {
                    id: *id,
                    access_hash: *access_hash,
                    file_reference: file_reference.clone(),
                }),
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
                query: None,
            },
        )),
        FileLocation::PeerPhoto { .. } => Err(ProtocolError::InvalidLink(
            "cannot send PeerPhoto as existing message media".to_string(),
        )),
    }
}

fn push_unique_id(out: &mut Vec<i32>, id: i32) {
    if !out.contains(&id) {
        out.push(id);
    }
}

fn collect_update_list_msg_ids(updates: Vec<tl::enums::Update>, out: &mut Vec<i32>) {
    for upd in updates {
        match upd {
            tl::enums::Update::MessageId(m) => push_unique_id(out, m.id),
            tl::enums::Update::NewMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message {
                    push_unique_id(out, inner.id);
                }
            }
            tl::enums::Update::NewChannelMessage(m) => {
                if let tl::enums::Message::Message(inner) = m.message {
                    push_unique_id(out, inner.id);
                }
            }
            _ => {}
        }
    }
}

fn collect_update_msg_ids(updates: tl::enums::Updates, out: &mut Vec<i32>) {
    match updates {
        tl::enums::Updates::Updates(u) => collect_update_list_msg_ids(u.updates, out),
        tl::enums::Updates::Combined(u) => collect_update_list_msg_ids(u.updates, out),
        tl::enums::Updates::UpdateShortMessage(m) => push_unique_id(out, m.id),
        tl::enums::Updates::UpdateShortSentMessage(m) => push_unique_id(out, m.id),
        _ => {}
    }
}

fn next_random_i64() -> Result<i64, ProtocolError> {
    let mut buf = [0u8; 8];
    getrandom::fill(&mut buf)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    Ok(i64::from_le_bytes(buf))
}
