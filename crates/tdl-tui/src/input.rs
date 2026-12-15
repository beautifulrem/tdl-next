mod auth;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;
use zeroize::Zeroizing;

use crate::config::TuiView;
use crate::state::{AuthModal, ChatsPaneFocus, Redacted, TuiApp, UiCommand, UpdatePhase};
use crate::text::sanitize_single_line;

impl TuiApp {
    pub(crate) fn active_account_authenticated(&self) -> bool {
        self.accounts
            .entries
            .iter()
            .any(|a| a.namespace == self.active_namespace && a.authenticated)
    }

    /// Processes a synchronous terminal [`KeyEvent`], updating UI state and optionally
    /// returning a [`UiCommand`] for the async worker.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        // Any key ends the splash and still does its job.
        self.fx.skip_splash();
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            return Some(UiCommand::Quit);
        }

        if self.accounts.session_changed {
            return match key.code {
                KeyCode::Char('q') => Some(UiCommand::Quit),
                KeyCode::Enter if self.accounts.switching_from.is_none() => {
                    Some(self.switch_namespace(self.active_namespace.clone()))
                }
                _ => None,
            };
        }

        // 1. Auth modal captures input first when active.
        if self.auth.modal.is_some() {
            return self.handle_auth_modal_key(key);
        }

        // 2. The update dialog captures every key.
        if self.show_update {
            return self.handle_update_key(key);
        }

        // 3. Help overlay captures `?`, `Esc`, and `q`.
        if self.show_help {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('?') => {
                    self.show_help = false;
                    None
                }
                KeyCode::Char('q') => Some(UiCommand::Quit),
                _ => None,
            };
        }

        // 4. Filter input bar captures printable keys until Enter/Esc.
        if self.filter_active {
            self.handle_filter_key(key);
            if key.code == KeyCode::Enter
                && self.media_focused()
                && !self.chats.media_filter_query.trim().is_empty()
            {
                let entry = self.selected_chat()?;
                if !entry.loaded && !entry.loading {
                    return self.reload_selected_chat_media();
                }
                let peer = entry.dialog.peer.clone();
                self.dialog_mut(&peer)?.error = None;
                return self.request_media_rows(0, self.search_rows());
            }
            return None;
        }

        // 5. Normal mode keybindings (ignore Ctrl/Alt-modified character shortcuts).
        self.handle_normal_key(key)
    }

    fn handle_filter_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.filter_active = false;
                self.active_filter_mut().clear();
                self.clamp_active_selection();
            }
            KeyCode::Enter => {
                self.filter_active = false;
                self.clamp_active_selection();
            }
            KeyCode::Backspace => {
                self.active_filter_mut().pop();
                self.clamp_active_selection();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.active_filter_mut().push(ch);
                self.clamp_active_selection();
            }
            _ => {}
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if matches!(key.code, KeyCode::Char(_))
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match key.code {
            KeyCode::Char('q') => Some(UiCommand::Quit),
            KeyCode::Char('?') => {
                self.show_help = !self.show_help;
                None
            }
            KeyCode::Char('/') if self.active_view != TuiView::Network => {
                self.stop_media_scan();
                self.filter_active = true;
                None
            }
            KeyCode::Esc => {
                self.stop_media_scan();
                if !self.active_filter().is_empty() {
                    self.active_filter_mut().clear();
                    self.clamp_active_selection();
                } else {
                    self.transfers.show_detail = false;
                }
                None
            }
            KeyCode::Char('1') => self.set_view(TuiView::Transfers),
            KeyCode::Char('2') => self.set_view(TuiView::Queue),
            KeyCode::Char('3') => self.set_view(TuiView::History),
            KeyCode::Char('4') => self.set_view(TuiView::Chats),
            KeyCode::Char('5') => self.set_view(TuiView::Network),
            KeyCode::Char('6') => self.set_view(TuiView::Accounts),
            KeyCode::Tab => self.set_view(self.active_view.next()),
            KeyCode::BackTab => self.set_view(self.active_view.prev()),
            KeyCode::Char('j') | KeyCode::Down => self.scroll_rows(1),
            KeyCode::PageDown | KeyCode::PageUp if self.active_view == TuiView::Chats => {
                self.page_chats(key.code == KeyCode::PageDown)
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(-1);
                None
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.stop_media_scan();
                if self.active_view == TuiView::Chats {
                    self.chats.focus = ChatsPaneFocus::ChatsList;
                }
                None
            }
            KeyCode::Char('l') | KeyCode::Right => {
                if self.active_view == TuiView::Chats {
                    self.chats.focus = ChatsPaneFocus::MediaList;
                    self.clamp_active_selection();
                }
                None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.jump_selection(false);
                None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.jump_selection(true);
                None
            }
            KeyCode::Char('t') => {
                self.theme = self.theme.toggled();
                self.set_status(
                    false,
                    &format!("Theme switched to {}", self.theme.color_mode.label()),
                );
                None
            }
            KeyCode::Char('R') => match self.active_view {
                TuiView::Network => Some(UiCommand::RefreshNetworkDiagnostics),
                TuiView::Chats => {
                    if self.chats.focus == ChatsPaneFocus::MediaList
                        && self.filtered_dialogs().get(self.chats.selected).is_some()
                    {
                        self.reload_selected_chat_media()
                    } else {
                        self.chats.dialogs_loading = true;
                        self.chats.dialogs_error = None;
                        Some(UiCommand::LoadDialogs)
                    }
                }
                _ => Some(UiCommand::RefreshAll),
            },
            KeyCode::Char('p') => self.selected_task_id().map(UiCommand::PauseTask),
            KeyCode::Char('r') => self.selected_task_id().map(UiCommand::ResumeTask),
            KeyCode::Char('x') => self.selected_task_id().map(UiCommand::CancelTask),
            KeyCode::Char('d') => self.trigger_selected_chat_download(),
            KeyCode::Enter => self.handle_enter(),
            // Sign-in keys work from every view: they bring the Accounts view forward and
            // open the flow there, so a signed-out user never has to find view 6 first.
            KeyCode::Char('c') => self.open_sign_in(
                AuthModal::PhoneInput {
                    phone: String::new(),
                },
                false,
            ),
            KeyCode::Char('Q') => self.open_sign_in(
                AuthModal::QrLogin {
                    login_url: Redacted::new(String::new()),
                    expires_unix: 0,
                    status: "Starting QR login…".to_string(),
                },
                true,
            ),
            KeyCode::Char('i') => self.open_sign_in(
                AuthModal::TdataImport {
                    path: String::new(),
                    passcode: Redacted::new(String::with_capacity(64)),
                    editing_passcode: false,
                    inspection: None,
                    selected_account: 0,
                },
                false,
            ),
            // Release notice: `u` opens it, `U` puts the banner away for this session.
            KeyCode::Char('u') => {
                if let Some(update) = self.update.as_mut() {
                    update.dismissed = false;
                    self.show_update = true;
                }
                None
            }
            KeyCode::Char('U') => {
                if let Some(update) = self.update.as_mut() {
                    update.dismissed = true;
                }
                None
            }
            KeyCode::Char('L') if self.active_view == TuiView::Accounts => {
                if self.block_while_switching() {
                    return None;
                }
                let ns = self
                    .filtered_accounts()
                    .get(self.accounts.selected)
                    .map(|a| a.namespace.clone())?;
                self.status = None;
                let revision = self.accounts.revisions.get(&ns).cloned();
                if revision.is_none() && ns != self.active_namespace {
                    self.set_status(true, "Refresh accounts before logging out");
                    return Some(UiCommand::RefreshAll);
                }
                self.auth.modal = Some(AuthModal::ConfirmLogout {
                    namespace: ns,
                    revision,
                });
                None
            }
            _ => None,
        }
    }

    /// Keys in the update dialog: install or retry, skip this release, close, or quit.
    fn handle_update_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        let Some(update) = self.update.as_mut() else {
            self.show_update = false;
            return None;
        };
        let can_install = update.installs_itself()
            && matches!(update.phase, UpdatePhase::Offered | UpdatePhase::Failed(_));
        let can_skip = matches!(update.phase, UpdatePhase::Offered | UpdatePhase::Failed(_));
        match key.code {
            KeyCode::Char('q') => Some(UiCommand::Quit),
            KeyCode::Enter | KeyCode::Char('y') if can_install => {
                update.phase = UpdatePhase::Installing;
                Some(UiCommand::InstallUpdate {
                    version: update.offer.latest.clone(),
                })
            }
            KeyCode::Char('s') if can_skip => {
                let version = update.offer.latest.clone();
                self.update = None;
                self.show_update = false;
                self.set_status(false, &format!("Not offering tdln {version} again"));
                Some(UiCommand::SkipUpdate { version })
            }
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('u') => {
                self.show_update = false;
                None
            }
            _ => None,
        }
    }

    /// Processes pasted text into an active auth modal field or the filter bar.
    ///
    /// Returns `true` when UI state changed and a redraw is needed.
    pub fn handle_paste(&mut self, text: &str) -> bool {
        if self.accounts.session_changed {
            return false;
        }
        self.fx.skip_splash();
        let clean = Zeroizing::new(sanitize_single_line(text.trim_end_matches(['\r', '\n'])));
        if clean.is_empty() {
            return false;
        }
        if self.auth_pending() {
            return false;
        }
        if let Some(modal) = self.auth.modal.as_mut() {
            let Some(field) = modal.field_mut() else {
                return false;
            };
            field.push_str(&clean);
            modal.invalidate_tdata_inspection();
            return true;
        }
        if self.show_help || self.show_update {
            return false;
        }
        if self.filter_active {
            self.active_filter_mut().push_str(&clean);
            self.clamp_active_selection();
            return true;
        }
        false
    }

    /// Processes a synchronous terminal [`MouseEvent`] using layout hitboxes recorded by [`crate::render`].
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<UiCommand> {
        if self.accounts.session_changed {
            return None;
        }
        if !matches!(mouse.kind, MouseEventKind::Moved) {
            self.fx.skip_splash();
        }
        if self.show_help || self.show_update || self.auth.modal.is_some() {
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.stop_media_scan();
                let pos = Position::new(mouse.column, mouse.row);
                for (rect, view) in self.hitboxes.header_tabs.into_iter().flatten() {
                    if rect.contains(pos) {
                        return self.set_view(view);
                    }
                }
                if let Some(area) = self.hitboxes.primary_list_area
                    && area.contains(pos)
                {
                    if self.active_view == TuiView::Chats {
                        self.chats.focus = ChatsPaneFocus::ChatsList;
                    }
                    let clicked = self.hitboxes.primary_list_offset
                        + usize::from(pos.y.saturating_sub(area.y));
                    self.select_primary_index(clicked);
                    return None;
                }
                if let Some(area) = self.hitboxes.secondary_list_area
                    && area.contains(pos)
                    && self.active_view == TuiView::Chats
                {
                    self.chats.focus = ChatsPaneFocus::MediaList;
                    let clicked = self.hitboxes.secondary_list_offset
                        + usize::from(pos.y.saturating_sub(area.y));
                    self.chats.media_selected = clicked;
                    self.clamp_active_selection();
                }
                None
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if self.active_view == TuiView::Chats {
                    let pos = Position::new(mouse.column, mouse.row);
                    if let Some(area) = self.hitboxes.secondary_list_area
                        && area.contains(pos)
                    {
                        self.chats.focus = ChatsPaneFocus::MediaList;
                    } else if let Some(area) = self.hitboxes.primary_list_area
                        && area.contains(pos)
                    {
                        self.chats.focus = ChatsPaneFocus::ChatsList;
                    }
                }
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    1
                } else {
                    -1
                };
                self.scroll_rows(delta)
            }
            _ => None,
        }
    }

    fn search_rows(&self) -> usize {
        // Fill a screen plus one result so a common query doesn't cause
        // an unbounded scan while the user is reading the first page.
        self.hitboxes
            .secondary_list_area
            .map_or(20, |r| usize::from(r.height) + 1)
    }

    fn page_chats(&mut self, down: bool) -> Option<UiCommand> {
        let (area, offset) = if self.media_focused() {
            (
                self.hitboxes.secondary_list_area,
                self.hitboxes.secondary_list_offset,
            )
        } else {
            (
                self.hitboxes.primary_list_area,
                self.hitboxes.primary_list_offset,
            )
        };
        let rows = area.map_or(1, |rect| rect.height.max(1) as isize);
        let delta = if down { rows } else { -rows };
        if self.media_focused() {
            self.chats.media_top = offset.saturating_add_signed(delta);
        } else {
            self.chats.top = offset.saturating_add_signed(delta);
        }
        self.scroll_rows(delta)
    }

    fn scroll_rows(&mut self, delta: isize) -> Option<UiCommand> {
        let target = self.chats.media_selected.saturating_add_signed(delta);
        self.move_selection(delta);
        if delta > 0 && self.media_focused() {
            let entry = self.selected_chat().filter(|e| e.loaded)?;
            let target = if self.filtered_media(entry).next().is_none() {
                0
            } else {
                target
            };
            let peer = entry.dialog.peer.clone();
            self.dialog_mut(&peer)?.error = None;
            let mut wanted = target.saturating_add(2);
            if delta > 1 {
                wanted = wanted.max(self.chats.media_top.saturating_add(delta as usize));
            }
            return self.request_media_rows(target, wanted);
        }
        None
    }

    fn select_primary_index(&mut self, idx: usize) {
        let prev_chat = self.chats.selected;
        *self.primary_selection_mut() = idx;
        self.clamp_active_selection();
        if self.active_view == TuiView::Chats && self.chats.selected != prev_chat {
            self.chats.media_selected = 0;
        }
    }

    fn reload_selected_chat_media(&mut self) -> Option<UiCommand> {
        let (peer, is_forum) = self
            .selected_chat()
            .filter(|d| !d.loading)
            .map(|d| (d.dialog.peer.clone(), d.dialog.is_forum))?;
        if let Some(entry) = self.dialog_mut(&peer) {
            entry.loading = true;
            entry.loaded = false;
            entry.next_before = None;
            entry.error = None;
        }
        self.chats.media_selected = 0;
        self.chats.media_top = 0;
        let wanted = if self.chats.media_filter_query.trim().is_empty() {
            1
        } else {
            self.search_rows()
        };
        self.request_media_rows(0, wanted);
        Some(UiCommand::LoadChatMedia {
            peer,
            is_forum,
            before: 0,
        })
    }

    fn handle_enter(&mut self) -> Option<UiCommand> {
        match self.active_view {
            TuiView::Transfers | TuiView::Queue | TuiView::History => {
                self.transfers.show_detail = !self.transfers.show_detail;
                None
            }
            TuiView::Chats => match self.chats.focus {
                ChatsPaneFocus::ChatsList => self.reload_selected_chat_media(),
                ChatsPaneFocus::MediaList => self.trigger_selected_chat_download(),
            },
            TuiView::Accounts => {
                let target_ns = self
                    .filtered_accounts()
                    .get(self.accounts.selected)
                    .map(|a| a.namespace.clone())?;
                if self.block_while_switching() {
                    return None;
                }
                if target_ns == self.active_namespace {
                    self.set_status(
                        false,
                        &format!("'{target_ns}' is already the active namespace"),
                    );
                    return None;
                }
                Some(self.switch_namespace(target_ns))
            }
            TuiView::Network => None,
        }
    }

    fn trigger_selected_chat_download(&mut self) -> Option<UiCommand> {
        if self.active_view != TuiView::Chats || self.chats.focus != ChatsPaneFocus::MediaList {
            return None;
        }
        let dialogs = self.filtered_dialogs();
        let entry = dialogs.get(self.chats.selected)?;
        if !entry.loaded {
            return None;
        }
        let msg = self.filtered_media(entry).nth(self.chats.media_selected)?;
        Some(UiCommand::StartMediaDownload {
            peer_title: entry.dialog.title.clone(),
            message: Box::new(msg.clone()),
        })
    }
}

#[cfg(test)]
mod tests;
