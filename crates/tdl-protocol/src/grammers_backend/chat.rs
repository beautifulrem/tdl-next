use async_trait::async_trait;
use grammers_tl_types as tl;

use super::{GrammersBackend, tag_flood_dc};
use crate::error::ProtocolError;
use crate::fileref::{
    extract_messages_from_tl, fetch_messages, refresh_origin_media, to_input_peer,
};
use crate::links::LinkTarget;
use crate::takeout::wrap_with_takeout;
use crate::traits::ChatBackend;
use crate::types::{
    DialogSummary, ForumTopicSummary, HistoryPage, HistoryQuery, MediaSummary, MessageSummary,
    OriginRef, ParticipantFilter, PeerRefData, TakeoutSessionId, UserSummary,
};

#[async_trait]
impl ChatBackend for GrammersBackend {
    async fn resolve_peer(&self, target: &LinkTarget) -> Result<PeerRefData, ProtocolError> {
        self.resolve_peer_impl(target).await
    }

    async fn get_messages(
        &self,
        peer: &PeerRefData,
        ids: &[i32],
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        fetch_messages(
            &handle,
            self.session.home_dc_id(),
            peer,
            ids,
            self.config.reconnect_timeout,
            Some(&self.session),
        )
        .await
    }

    async fn get_history(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.get_history_page(peer, query)
            .await
            .map(|page| page.messages)
    }

    async fn get_history_page(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
    ) -> Result<HistoryPage, ProtocolError> {
        self.message_page(peer, None, query).await
    }

    async fn get_replies(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<Vec<MessageSummary>, ProtocolError> {
        self.get_replies_page(peer, msg_id, query)
            .await
            .map(|page| page.messages)
    }

    async fn get_replies_page(
        &self,
        peer: &PeerRefData,
        msg_id: i32,
        query: HistoryQuery,
    ) -> Result<HistoryPage, ProtocolError> {
        self.message_page(peer, Some(msg_id), query).await
    }

    async fn get_linked_chat(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<PeerRefData>, ProtocolError> {
        self.get_linked_chat_impl(peer).await
    }

    async fn get_channel_summary(
        &self,
        peer: &PeerRefData,
    ) -> Result<Option<DialogSummary>, ProtocolError> {
        self.get_channel_summary_impl(peer).await
    }

    async fn refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Result<Vec<MediaSummary>, ProtocolError> {
        let handle = self.home_handle().await?;
        let home_dc = self.session.home_dc_id();
        refresh_origin_media(&handle, home_dc, origin, self.config.reconnect_timeout)
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))
    }

    async fn list_dialogs(&self) -> Result<Vec<DialogSummary>, ProtocolError> {
        self.list_dialogs_impl().await
    }

    async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
    ) -> Result<Vec<ForumTopicSummary>, ProtocolError> {
        self.list_forum_topics_impl(peer).await
    }

    async fn list_participants(
        &self,
        peer: &PeerRefData,
        filter: ParticipantFilter,
    ) -> Result<Vec<UserSummary>, ProtocolError> {
        self.list_participants_impl(peer, filter).await
    }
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

    /// Pages `messages.getHistory` (`thread` `None`) or `messages.getReplies` (`Some(msg_id)`)
    /// until a page yields at least one extracted message or Telegram reports no more raw
    /// entries. A page that extracts to nothing (all service/empty/filtered) is not EOF:
    /// the raw cursor is advanced and the next page is fetched.
    async fn message_page(
        &self,
        peer: &PeerRefData,
        thread: Option<i32>,
        mut query: HistoryQuery,
    ) -> Result<HistoryPage, ProtocolError> {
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
                return Ok(HistoryPage::default());
            };
            let next = match last {
                tl::enums::Message::Message(m) => m.id,
                tl::enums::Message::Service(m) => m.id,
                tl::enums::Message::Empty(m) => m.id,
            };
            let batch = extract_messages_from_tl(raw, peer, &self.session);
            if !batch.is_empty() {
                return Ok(HistoryPage {
                    messages: batch,
                    next_offset_id: Some(next),
                });
            }
            // A page of filtered service/empty messages is not EOF. Advance by the raw cursor.
            if next <= 0 || (add_offset >= 0 && query.offset_id > 0 && next >= query.offset_id) {
                return Err(ProtocolError::ProtocolViolation(
                    "message pagination did not advance".into(),
                ));
            }
            if next <= query.min_id.max(0).saturating_add(1) {
                return Ok(HistoryPage::default());
            }
            query.offset_id = next;
            query.offset_date = 0;
        }
    }
}
