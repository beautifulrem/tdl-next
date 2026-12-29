//! Paged reads of a chat or one of its threads, newest message first.

use tdl_protocol::{HistoryQuery, MessageSummary, PeerIdKind, PeerRefData};

use super::{linked_discussion, retry_rpc};
use crate::{CancelToken, EngineError, EngineHandle};

pub(crate) struct HistoryPages<'a> {
    pub(crate) engine: &'a EngineHandle,
    pub(crate) peer: &'a PeerRefData,
    /// A forum topic, or a channel post whose comments to read.
    pub(crate) thread: Option<i32>,
    pub(crate) query: HistoryQuery,
    pub(crate) cancel: &'a CancelToken,
}

impl HistoryPages<'_> {
    /// The next page, empty at the end. A short page can still have a successor.
    pub(crate) async fn next(&mut self) -> Result<Vec<MessageSummary>, EngineError> {
        let query = self.query;
        let page = retry_rpc(self.engine, None, self.cancel, || match self.thread {
            Some(id) => self.engine.backend().get_replies_page(self.peer, id, query),
            None => self.engine.backend().get_history_page(self.peer, query),
        })
        .await?;
        if let Some(next_id) = page
            .next_offset_id
            .or_else(|| page.messages.last().map(|m| m.id))
        {
            if next_id <= 0 || (query.offset_id != 0 && next_id >= query.offset_id) {
                return Err(EngineError::Protocol(
                    "message pagination did not advance".to_string(),
                ));
            }
            // Clear offset_date after page 1 so same-timestamp messages are never skipped.
            self.query.offset_date = 0;
            self.query.offset_id = next_id;
        }
        Ok(page.messages)
    }
}

/// The chat that holds the messages of `thread`. Comments on a channel post are in the
/// linked discussion group.
pub(crate) async fn thread_chat(
    engine: &EngineHandle,
    peer: &PeerRefData,
    thread: Option<i32>,
    cancel: &CancelToken,
) -> Result<PeerRefData, EngineError> {
    if thread.is_some()
        && peer.kind == PeerIdKind::Channel
        && retry_rpc(engine, None, cancel, || {
            engine.backend().get_channel_summary(peer)
        })
        .await?
        .is_some_and(|s| s.is_broadcast)
    {
        return linked_discussion(engine, peer, cancel).await;
    }
    Ok(peer.clone())
}
