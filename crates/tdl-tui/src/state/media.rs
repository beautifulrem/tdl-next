use tdl_protocol::{ForumTopicSummary, MessageSummary, PeerIdKind, PeerRefData};

use super::{ChatEntry, TuiApp, UiCommand};
use crate::config::TuiView;

/// A single navigation request can span multiple text-only history pages.
#[derive(Debug, Clone, Copy)]
pub(super) struct MediaGoal {
    peer: (PeerIdKind, i64),
    selection: usize,
    wanted: usize,
}

impl TuiApp {
    pub(crate) fn stop_media_scan(&mut self) {
        self.chats.media_goal = None;
    }

    pub(crate) fn scanning_media(&self, entry: &ChatEntry) -> bool {
        self.chats
            .media_goal
            .is_some_and(|goal| goal.peer == (entry.dialog.peer.kind, entry.dialog.peer.id))
    }

    pub(crate) fn request_media_rows(
        &mut self,
        selection: usize,
        wanted: usize,
    ) -> Option<UiCommand> {
        let entry = self.selected_chat()?;
        let peer = &entry.dialog.peer;
        self.chats.media_goal = Some(MediaGoal {
            peer: (peer.kind, peer.id),
            selection,
            wanted,
        });
        self.next_media_page()
    }

    /// Advance at most once per tick. An empty result or a stuck cursor
    /// ends the scan, but a short page can still have older neighbors.
    pub(crate) fn next_media_page(&mut self) -> Option<UiCommand> {
        let goal = self.chats.media_goal?;
        let Some(entry) = self.selected_chat().filter(|e| {
            self.active_view == TuiView::Chats
                && (e.dialog.peer.kind, e.dialog.peer.id) == goal.peer
        }) else {
            self.chats.media_goal = None;
            return None;
        };
        if entry.loading_before.is_some() {
            return None;
        }
        if !entry.loaded
            || entry.error.is_some()
            || entry.next_before.is_none()
            || self.filtered_media(entry).len() >= goal.wanted
        {
            self.chats.media_goal = None;
            return None;
        }
        let before = entry.next_before?;
        let peer = entry.dialog.peer.clone();
        self.dialog_mut(&peer)?.loading_before = Some(before);
        Some(UiCommand::LoadChatMedia {
            peer,
            is_forum: false,
            before,
        })
    }

    pub(super) fn apply_chat_media_loaded(
        &mut self,
        peer: PeerRefData,
        before: i32,
        topics: Vec<ForumTopicSummary>,
        mut messages: Vec<MessageSummary>,
        error: Option<String>,
    ) {
        let Some(entry) = self.dialog_mut(&peer) else {
            return;
        };
        if before != 0 && entry.loading_before != Some(before) {
            return;
        }
        entry.loading_before = None;
        if before == 0
            && entry.loaded
            && let Some(reason) = &error
        {
            if self
                .chats
                .media_goal
                .is_some_and(|g| g.peer == (peer.kind, peer.id))
            {
                self.stop_media_scan();
            }
            self.set_status(true, &format!("Media refresh failed: {reason}"));
            return;
        }
        entry.error = error;
        if before == 0 {
            entry.topics = topics;
            entry.messages.clear();
            entry.next_before = None;
            entry.scanned = 0;
            entry.loaded = entry.error.is_none();
        }
        if entry.error.is_none() {
            messages.retain(|m| m.id > 0 && (before == 0 || m.id < before));
            messages.sort_by_key(|m| std::cmp::Reverse(m.id));
            messages.dedup_by_key(|m| m.id);
            entry.scanned += messages.len();
            entry.next_before = messages.last().map(|m| m.id).filter(|&id| id > 1);
            entry
                .messages
                .extend(messages.into_iter().filter(|m| m.media.is_some()));
        }

        let key = (peer.kind, peer.id);
        if before == 0 {
            self.chats.media_index = None;
            if self
                .selected_chat()
                .is_some_and(|entry| (entry.dialog.peer.kind, entry.dialog.peer.id) == key)
            {
                self.chats.media_selected = 0;
                self.chats.media_top = 0;
            }
        }
        self.index_media();
        if let Some(goal) = self.chats.media_goal.filter(|g| g.peer == key)
            && let Some(current) = self.selected_chat()
            && (current.dialog.peer.kind, current.dialog.peer.id) == key
        {
            let count = self.filtered_media(current).len();
            if count >= goal.wanted || current.next_before.is_none() || current.error.is_some() {
                self.chats.media_goal = None;
            }
            self.chats.media_selected = goal.selection.min(count.saturating_sub(1));
        }
    }
}
