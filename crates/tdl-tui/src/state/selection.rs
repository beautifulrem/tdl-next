use tdl_core::brand::state_label;
use tdl_core::{TransferId, TransferState, TransferTask};
use tdl_engine::TaskProgressSnapshot;
use tdl_storage::TransferHistoryEntry;

use crate::config::TuiView;

use super::TuiApp;
use super::types::{
    AccountEntry, ChatEntry, ChatsPaneFocus, message_media_name, stored_progress, task_label,
    task_name,
};

/// Row offsets for the current search. Only newly appended pages need matching.
#[derive(Debug)]
pub(super) struct MediaIndex {
    peer: (tdl_protocol::PeerIdKind, i64),
    indexed: usize,
    rows: Vec<usize>,
}

impl TuiApp {
    pub(crate) fn media_focused(&self) -> bool {
        self.active_view == TuiView::Chats && self.chats.focus == ChatsPaneFocus::MediaList
    }

    pub(crate) fn active_filter(&self) -> &str {
        if self.media_focused() {
            &self.chats.media_filter_query
        } else {
            &self.filter_query
        }
    }

    pub(crate) fn active_filter_mut(&mut self) -> &mut String {
        self.stop_media_scan();
        if self.media_focused() {
            self.chats.media_index = None;
            self.chats.media_selected = 0;
            self.chats.media_top = 0;
            &mut self.chats.media_filter_query
        } else {
            &mut self.filter_query
        }
    }

    pub(super) fn index_media(&mut self) {
        let previous = self.chats.media_index.take();
        let query = self.chats.media_filter_query.trim();
        if query.is_empty() {
            return;
        }
        let Some(entry) = self.selected_chat() else {
            return;
        };
        let peer = (entry.dialog.peer.kind, entry.dialog.peer.id);
        let mut index = previous
            .filter(|i| i.peer == peer && i.indexed <= entry.messages.len())
            .unwrap_or_else(|| MediaIndex {
                peer,
                indexed: 0,
                rows: Vec::new(),
            });
        for (offset, msg) in entry.messages[index.indexed..].iter().enumerate() {
            if contains_ascii_ci(&message_media_name(msg), query)
                || format!("#{}", msg.id).contains(query)
            {
                index.rows.push(index.indexed + offset);
            }
        }
        index.indexed = entry.messages.len();
        self.chats.media_index = Some(index);
    }

    /// Rendering, navigation and downloads use the same indexed rows.
    pub(crate) fn filtered_media<'a>(
        &'a self,
        entry: &'a ChatEntry,
    ) -> impl ExactSizeIterator<Item = &'a tdl_protocol::MessageSummary> + Clone + 'a {
        let index = self
            .chats
            .media_index
            .as_ref()
            .filter(|i| i.peer == (entry.dialog.peer.kind, entry.dialog.peer.id));
        let len = index.map_or(entry.messages.len(), |i| i.rows.len());
        (0..len).map(move |n| &entry.messages[index.map_or(n, |i| i.rows[n])])
    }

    /// Active transfers shown in View 1 (`Transfers`), sorted deterministically and filtered.
    pub fn filtered_active_transfers(&self) -> Vec<TaskProgressSnapshot> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        let (live, persisted) = self.active_transfer_rows(&q);
        let mut items: Vec<TaskProgressSnapshot> = live
            .cloned()
            .chain(persisted.map(stored_progress))
            .collect();
        // Creation order keeps rows still while progress updates stream in.
        items.sort_by_key(|s| {
            let created = self
                .transfers
                .persisted_tasks
                .get(&s.task_id)
                .map_or(i64::MAX, |t| t.created_at_ms);
            (created, s.task_id)
        });
        items
    }

    /// Queue tasks shown in View 2 (`Queue`), filtered and sorted deterministically.
    pub(crate) fn filtered_queue_tasks(&self) -> Vec<&TransferTask> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        let mut items: Vec<&TransferTask> = self
            .transfers
            .persisted_tasks
            .values()
            .filter(|t| self.queue_task_matches(t, &q))
            .collect();
        items.sort_by_key(|t| (t.created_at_ms, t.id));
        items
    }

    /// History entries shown in View 3 (`History`), filtered.
    pub(crate) fn filtered_history(&self) -> Vec<&TransferHistoryEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.transfers
            .history
            .iter()
            .filter(|h| history_matches_query(h, &q))
            .collect()
    }

    /// Dialog entries shown in View 4 (`Chats`), filtered.
    pub(crate) fn filtered_dialogs(&self) -> Vec<&ChatEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.chats
            .dialogs
            .iter()
            .filter(|d| dialog_matches_query(d, &q))
            .collect()
    }

    /// Account entries shown in View 6 (`Accounts`), filtered.
    pub(crate) fn filtered_accounts(&self) -> Vec<&AccountEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.accounts
            .entries
            .iter()
            .filter(|a| account_matches_query(a, &q))
            .collect()
    }

    /// Resolves a human-friendly name for `task_id`.
    pub(crate) fn task_display_name(&self, task_id: TransferId) -> String {
        if let Some(task) = self.transfers.persisted_tasks.get(&task_id) {
            return task_name(task);
        }
        task_label(task_id)
    }

    /// Returns the currently selected `TransferId` in `Transfers` or `Queue`.
    pub(crate) fn selected_task_id(&self) -> Option<TransferId> {
        match self.active_view {
            TuiView::Transfers => self
                .filtered_active_transfers()
                .get(self.transfers.selected)
                .map(|s| s.task_id),
            TuiView::Queue => self
                .filtered_queue_tasks()
                .get(self.transfers.queue_selected)
                .map(|t| t.id),
            _ => None,
        }
    }

    /// Moves selection in the active view by `delta` (`+1`, `-1`, etc.).
    pub fn move_selection(&mut self, delta: isize) {
        self.set_current_selection(|cur, len| cur.saturating_add_signed(delta).min(len - 1));
    }

    /// Jumps to top (`0`) or bottom (`len - 1`) of the active list.
    pub(crate) fn jump_selection(&mut self, to_end: bool) {
        self.set_current_selection(|_, len| if to_end { len - 1 } else { 0 });
    }

    fn set_current_selection(&mut self, compute: impl FnOnce(usize, usize) -> usize) {
        self.stop_media_scan();
        let len = self.current_list_len();
        let cur = self.current_selection_mut();
        let prev = *cur;
        let next = if len == 0 { 0 } else { compute(prev, len) };
        *cur = next;
        if next != prev
            && self.active_view == TuiView::Chats
            && self.chats.focus == ChatsPaneFocus::ChatsList
        {
            self.chats.media_selected = 0;
        }
    }

    /// Total rendered diagnostic lines in the `Network` view, matching `ui::network::render`.
    pub fn network_line_count(&self) -> usize {
        let doctor_lines = if self.network.doctor_report.is_some() {
            4
        } else {
            0
        };
        let error_lines = usize::from(self.network.error.is_some());
        2 + doctor_lines
            + error_lines
            + self.network.pool_telemetry.lanes_per_dc.len()
            + self.network.pool_telemetry.active_cooldowns.len()
            + self.network.rate_limits.len()
    }

    /// Clamps only the selection(s) rendered by the currently active view.
    pub(crate) fn clamp_active_selection(&mut self) {
        let q = self.filter_query.trim().to_ascii_lowercase();
        let primary_len = self.primary_list_len(&q);
        let sel = self.primary_selection_mut();
        *sel = clamp_index(*sel, primary_len);
        if self.active_view == TuiView::Chats {
            self.index_media();
            let media_len = self.selected_dialog_media_count();
            self.chats.media_selected = clamp_index(self.chats.media_selected, media_len);
        }
    }

    fn primary_list_len(&self, q_lower: &str) -> usize {
        match self.active_view {
            TuiView::Transfers => {
                let (live, persisted) = self.active_transfer_rows(q_lower);
                live.count() + persisted.count()
            }
            TuiView::Queue => self
                .transfers
                .persisted_tasks
                .values()
                .filter(|t| self.queue_task_matches(t, q_lower))
                .count(),
            TuiView::History => {
                count_matching(&self.transfers.history, q_lower, history_matches_query)
            }
            TuiView::Chats => count_matching(&self.chats.dialogs, q_lower, dialog_matches_query),
            TuiView::Network => self.network_line_count(),
            TuiView::Accounts => {
                count_matching(&self.accounts.entries, q_lower, account_matches_query)
            }
        }
    }

    fn current_list_len(&self) -> usize {
        let q = self.filter_query.trim().to_ascii_lowercase();
        if self.active_view == TuiView::Chats && self.chats.focus == ChatsPaneFocus::MediaList {
            return self.selected_dialog_media_count();
        }
        self.primary_list_len(&q)
    }

    /// The Transfers rows matching `q_lower`: the active account's unfinished tasks with live
    /// progress, then those only stored (another process runs them). Counting walks these
    /// without building the rows, since selections are clamped on every frame.
    fn active_transfer_rows<'a>(
        &'a self,
        q_lower: &'a str,
    ) -> (
        impl Iterator<Item = &'a TaskProgressSnapshot>,
        impl Iterator<Item = &'a TransferTask>,
    ) {
        let live = self.transfers.live_snapshots.values().filter(move |snap| {
            snap.namespace == self.active_namespace
                && snap.state.is_active()
                && self.task_matches_filter(q_lower, snap.task_id, snap.state)
        });
        let persisted = self.transfers.persisted_tasks.values().filter(move |task| {
            !self.transfers.live_snapshots.contains_key(&task.id)
                && task.namespace == self.active_namespace
                && task.state.is_active()
                && self.task_matches_filter(q_lower, task.id, task.state)
        });
        (live, persisted)
    }

    /// Queue lists unfinished tasks only; completed and canceled ones live in History.
    fn queue_task_matches(&self, t: &TransferTask, q_lower: &str) -> bool {
        t.namespace == self.active_namespace
            && !t.state.is_terminal()
            && (q_lower.is_empty()
                || contains_ascii_ci(&task_name(t), q_lower)
                || contains_ascii_ci(state_label(t.state), q_lower)
                || contains_ascii_ci(&t.id.to_string(), q_lower))
    }

    pub(crate) fn selected_chat(&self) -> Option<&ChatEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        if q.is_empty() {
            self.chats.dialogs.get(self.chats.selected)
        } else {
            self.chats
                .dialogs
                .iter()
                .filter(|d| dialog_matches_query(d, &q))
                .nth(self.chats.selected)
        }
    }

    fn selected_dialog_media_count(&self) -> usize {
        self.selected_chat()
            .map_or(0, |d| self.filtered_media(d).len())
    }

    fn task_matches_filter(&self, q_lower: &str, id: TransferId, state: TransferState) -> bool {
        if q_lower.is_empty() {
            return true;
        }
        contains_ascii_ci(&self.task_display_name(id), q_lower)
            || contains_ascii_ci(state_label(state), q_lower)
            || contains_ascii_ci(&id.to_string(), q_lower)
    }

    pub(crate) fn primary_selection_mut(&mut self) -> &mut usize {
        match self.active_view {
            TuiView::Transfers => &mut self.transfers.selected,
            TuiView::Queue => &mut self.transfers.queue_selected,
            TuiView::History => &mut self.transfers.history_selected,
            TuiView::Chats => &mut self.chats.selected,
            TuiView::Network => &mut self.network.selected,
            TuiView::Accounts => &mut self.accounts.selected,
        }
    }

    fn current_selection_mut(&mut self) -> &mut usize {
        if self.active_view == TuiView::Chats && self.chats.focus == ChatsPaneFocus::MediaList {
            return &mut self.chats.media_selected;
        }
        self.primary_selection_mut()
    }
}

fn count_matching<T>(items: &[T], q_lower: &str, pred: impl Fn(&T, &str) -> bool) -> usize {
    if q_lower.is_empty() {
        return items.len();
    }
    items.iter().filter(|item| pred(item, q_lower)).count()
}

fn clamp_index(idx: usize, len: usize) -> usize {
    if len == 0 { 0 } else { idx.min(len - 1) }
}

fn history_matches_query(h: &TransferHistoryEntry, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    let dest_match = h
        .destination
        .as_ref()
        .is_some_and(|p| contains_ascii_ci(&p.display().to_string(), q_lower));
    let state_match = contains_ascii_ci(state_label(h.final_state), q_lower);
    let err_match = h
        .error_summary
        .as_deref()
        .is_some_and(|e| contains_ascii_ci(e, q_lower));
    dest_match || state_match || err_match
}

fn dialog_matches_query(d: &ChatEntry, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    contains_ascii_ci(&d.dialog.title, q_lower)
        || d.dialog
            .username
            .as_deref()
            .is_some_and(|u| contains_ascii_ci(u, q_lower))
}

fn account_matches_query(a: &AccountEntry, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    contains_ascii_ci(a.namespace.as_str(), q_lower)
        || a.username
            .as_deref()
            .is_some_and(|u| contains_ascii_ci(u, q_lower))
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let nb = needle_lower.as_bytes();
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|win| win.eq_ignore_ascii_case(nb))
}
