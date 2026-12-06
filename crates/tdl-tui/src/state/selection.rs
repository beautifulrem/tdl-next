use tdl_core::brand::state_label;
use tdl_core::{TransferId, TransferState, TransferTask};
use tdl_engine::TaskProgressSnapshot;
use tdl_storage::TransferHistoryEntry;

use crate::config::TuiView;

use super::TuiApp;
use super::types::{
    AccountEntry, ChatEntry, ChatsPaneFocus, stored_progress, task_label, task_name,
};

impl TuiApp {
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
                .persisted_tasks
                .get(&s.task_id)
                .map_or(i64::MAX, |t| t.created_at_ms);
            (created, s.task_id)
        });
        items
    }

    /// Queue tasks shown in View 2 (`Queue`), filtered and sorted deterministically.
    pub fn filtered_queue_tasks(&self) -> Vec<&TransferTask> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        let mut items: Vec<&TransferTask> = self
            .persisted_tasks
            .values()
            .filter(|t| self.queue_task_matches(t, &q))
            .collect();
        items.sort_by_key(|t| (t.created_at_ms, t.id));
        items
    }

    /// History entries shown in View 3 (`History`), filtered.
    pub fn filtered_history(&self) -> Vec<&TransferHistoryEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.history
            .iter()
            .filter(|h| history_matches_query(h, &q))
            .collect()
    }

    /// Dialog entries shown in View 4 (`Chats`), filtered.
    pub fn filtered_dialogs(&self) -> Vec<&ChatEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.dialogs
            .iter()
            .filter(|d| dialog_matches_query(d, &q))
            .collect()
    }

    /// Account entries shown in View 6 (`Accounts`), filtered.
    pub fn filtered_accounts(&self) -> Vec<&AccountEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.accounts
            .iter()
            .filter(|a| account_matches_query(a, &q))
            .collect()
    }

    /// Resolves a human-friendly name for `task_id`.
    pub fn task_display_name(&self, task_id: TransferId) -> String {
        if let Some(task) = self.persisted_tasks.get(&task_id) {
            return task_name(task);
        }
        task_label(task_id)
    }

    /// Returns the currently selected `TransferId` in `Transfers` or `Queue`.
    pub fn selected_task_id(&self) -> Option<TransferId> {
        match self.active_view {
            TuiView::Transfers => self
                .filtered_active_transfers()
                .get(self.transfers_selected)
                .map(|s| s.task_id),
            TuiView::Queue => self
                .filtered_queue_tasks()
                .get(self.queue_selected)
                .map(|t| t.id),
            _ => None,
        }
    }

    /// Moves selection in the active view by `delta` (`+1`, `-1`, etc.).
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.current_list_len();
        let prev = *self.current_selection_mut();
        let cur = self.current_selection_mut();
        if len == 0 {
            *cur = 0;
            return;
        }
        let next = (*cur as isize + delta).clamp(0, (len - 1) as isize) as usize;
        *cur = next;
        self.reset_media_selection_on_chats_move(next != prev);
    }

    /// Jumps to top (`0`) or bottom (`len - 1`) of the active list.
    pub fn jump_selection(&mut self, to_end: bool) {
        let len = self.current_list_len();
        let prev = *self.current_selection_mut();
        let cur = self.current_selection_mut();
        let next = if to_end && len > 0 { len - 1 } else { 0 };
        *cur = next;
        self.reset_media_selection_on_chats_move(next != prev);
    }

    /// Moving the chats-list cursor resets the media pane cursor back to its first row.
    fn reset_media_selection_on_chats_move(&mut self, moved: bool) {
        if moved
            && self.active_view == TuiView::Chats
            && self.chats_focus == ChatsPaneFocus::ChatsList
        {
            self.media_selected = 0;
        }
    }

    /// Total rendered diagnostic lines in the `Network` view, matching `ui::network::render`.
    pub fn network_line_count(&self) -> usize {
        let doctor_lines = if self.doctor_report.is_some() { 3 } else { 0 };
        let error_lines = usize::from(self.network_error.is_some());
        2 + doctor_lines
            + error_lines
            + self.pool_telemetry.lanes_per_dc.len()
            + self.pool_telemetry.active_cooldowns.len()
            + self.rate_limits.len()
    }

    pub(crate) fn clamp_selections(&mut self) {
        let q = self.filter_query.trim().to_ascii_lowercase();

        let active_len = self.active_transfer_count(&q);
        self.transfers_selected = clamp_index(self.transfers_selected, active_len);

        let queue_len = self.queue_task_count(&q);
        self.queue_selected = clamp_index(self.queue_selected, queue_len);

        let history_len = self.history_count(&q);
        self.history_selected = clamp_index(self.history_selected, history_len);

        let dialogs_len = self.dialog_count(&q);
        self.chats_selected = clamp_index(self.chats_selected, dialogs_len);

        let media_len = self.selected_dialog_media_count(&q);
        self.media_selected = clamp_index(self.media_selected, media_len);

        let net_len = self.network_line_count();
        self.network_selected = clamp_index(self.network_selected, net_len);

        let acc_len = self.account_count(&q);
        self.accounts_selected = clamp_index(self.accounts_selected, acc_len);
    }

    /// Clamps only the selection(s) rendered by the currently active view.
    pub(crate) fn clamp_active_selection(&mut self) {
        let q = self.filter_query.trim().to_ascii_lowercase();
        match self.active_view {
            TuiView::Transfers => {
                let len = self.active_transfer_count(&q);
                self.transfers_selected = clamp_index(self.transfers_selected, len);
            }
            TuiView::Queue => {
                let len = self.queue_task_count(&q);
                self.queue_selected = clamp_index(self.queue_selected, len);
            }
            TuiView::History => {
                let len = self.history_count(&q);
                self.history_selected = clamp_index(self.history_selected, len);
            }
            TuiView::Chats => {
                let dialogs_len = self.dialog_count(&q);
                self.chats_selected = clamp_index(self.chats_selected, dialogs_len);
                let media_len = self.selected_dialog_media_count(&q);
                self.media_selected = clamp_index(self.media_selected, media_len);
            }
            TuiView::Network => {
                let len = self.network_line_count();
                self.network_selected = clamp_index(self.network_selected, len);
            }
            TuiView::Accounts => {
                let len = self.account_count(&q);
                self.accounts_selected = clamp_index(self.accounts_selected, len);
            }
        }
    }

    fn current_list_len(&self) -> usize {
        let q = self.filter_query.trim().to_ascii_lowercase();
        match self.active_view {
            TuiView::Transfers => self.active_transfer_count(&q),
            TuiView::Queue => self.queue_task_count(&q),
            TuiView::History => self.history_count(&q),
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => self.dialog_count(&q),
                ChatsPaneFocus::MediaList => self.selected_dialog_media_count(&q),
            },
            TuiView::Network => self.network_line_count(),
            TuiView::Accounts => self.account_count(&q),
        }
    }

    fn active_transfer_count(&self, q_lower: &str) -> usize {
        let (live, persisted) = self.active_transfer_rows(q_lower);
        live.count() + persisted.count()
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
        let live = self.live_snapshots.values().filter(move |snap| {
            snap.namespace == self.active_namespace
                && snap.state.is_active()
                && self.task_matches_filter(q_lower, snap.task_id, snap.state)
        });
        let persisted = self.persisted_tasks.values().filter(move |task| {
            !self.live_snapshots.contains_key(&task.id)
                && task.namespace == self.active_namespace
                && task.state.is_active()
                && self.task_matches_filter(q_lower, task.id, task.state)
        });
        (live, persisted)
    }

    fn queue_task_count(&self, q_lower: &str) -> usize {
        self.persisted_tasks
            .values()
            .filter(|t| self.queue_task_matches(t, q_lower))
            .count()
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

    fn history_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.history.len();
        }
        self.history
            .iter()
            .filter(|h| history_matches_query(h, q_lower))
            .count()
    }

    fn dialog_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.dialogs.len();
        }
        self.dialogs
            .iter()
            .filter(|d| dialog_matches_query(d, q_lower))
            .count()
    }

    fn selected_dialog_media_count(&self, q_lower: &str) -> usize {
        let entry = if q_lower.is_empty() {
            self.dialogs.get(self.chats_selected)
        } else {
            self.dialogs
                .iter()
                .filter(|d| dialog_matches_query(d, q_lower))
                .nth(self.chats_selected)
        };
        entry.map_or(0, |d| {
            d.messages.iter().filter(|m| m.media.is_some()).count()
        })
    }

    fn account_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.accounts.len();
        }
        self.accounts
            .iter()
            .filter(|a| account_matches_query(a, q_lower))
            .count()
    }

    fn task_matches_filter(&self, q_lower: &str, id: TransferId, state: TransferState) -> bool {
        if q_lower.is_empty() {
            return true;
        }
        contains_ascii_ci(&self.task_display_name(id), q_lower)
            || contains_ascii_ci(state_label(state), q_lower)
            || contains_ascii_ci(&id.to_string(), q_lower)
    }

    fn current_selection_mut(&mut self) -> &mut usize {
        match self.active_view {
            TuiView::Transfers => &mut self.transfers_selected,
            TuiView::Queue => &mut self.queue_selected,
            TuiView::History => &mut self.history_selected,
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => &mut self.chats_selected,
                ChatsPaneFocus::MediaList => &mut self.media_selected,
            },
            TuiView::Network => &mut self.network_selected,
            TuiView::Accounts => &mut self.accounts_selected,
        }
    }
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
