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

        if self.session_changed {
            return match key.code {
                KeyCode::Char('q') => Some(UiCommand::Quit),
                KeyCode::Enter if self.switching_from.is_none() => {
                    Some(self.switch_namespace(self.active_namespace.clone()))
                }
                _ => None,
            };
        }

        // 1. Auth modal captures input first when active.
        if self.auth_modal.is_some() {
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
                && !self.media_filter_query.trim().is_empty()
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
                    self.show_transfer_detail = false;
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
                    self.chats_focus = ChatsPaneFocus::ChatsList;
                }
                None
            }
            KeyCode::Char('l') | KeyCode::Right => {
                if self.active_view == TuiView::Chats {
                    self.chats_focus = ChatsPaneFocus::MediaList;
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
                    if self.chats_focus == ChatsPaneFocus::MediaList
                        && self.filtered_dialogs().get(self.chats_selected).is_some()
                    {
                        self.reload_selected_chat_media()
                    } else {
                        self.dialogs_loading = true;
                        self.dialogs_error = None;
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
                    .get(self.accounts_selected)
                    .map(|a| a.namespace.clone())?;
                self.status = None;
                let revision = self.account_revisions.get(&ns).cloned();
                if revision.is_none() && ns != self.active_namespace {
                    self.set_status(true, "Refresh accounts before logging out");
                    return Some(UiCommand::RefreshAll);
                }
                self.auth_modal = Some(AuthModal::ConfirmLogout {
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
        if self.session_changed {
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
        if let Some(modal) = self.auth_modal.as_mut() {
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
        if self.session_changed {
            return None;
        }
        if !matches!(mouse.kind, MouseEventKind::Moved) {
            self.fx.skip_splash();
        }
        if self.show_help || self.show_update || self.auth_modal.is_some() {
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
                        self.chats_focus = ChatsPaneFocus::ChatsList;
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
                    self.chats_focus = ChatsPaneFocus::MediaList;
                    let clicked = self.hitboxes.secondary_list_offset
                        + usize::from(pos.y.saturating_sub(area.y));
                    self.media_selected = clicked;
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
                        self.chats_focus = ChatsPaneFocus::MediaList;
                    } else if let Some(area) = self.hitboxes.primary_list_area
                        && area.contains(pos)
                    {
                        self.chats_focus = ChatsPaneFocus::ChatsList;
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
            self.media_top = offset.saturating_add_signed(delta);
        } else {
            self.chats_top = offset.saturating_add_signed(delta);
        }
        self.scroll_rows(delta)
    }

    fn scroll_rows(&mut self, delta: isize) -> Option<UiCommand> {
        let target = self.media_selected.saturating_add_signed(delta);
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
                wanted = wanted.max(self.media_top.saturating_add(delta as usize));
            }
            return self.request_media_rows(target, wanted);
        }
        None
    }

    fn select_primary_index(&mut self, idx: usize) {
        let prev_chat = self.chats_selected;
        *self.primary_selection_mut() = idx;
        self.clamp_active_selection();
        if self.active_view == TuiView::Chats && self.chats_selected != prev_chat {
            self.media_selected = 0;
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
        self.media_selected = 0;
        self.media_top = 0;
        let wanted = if self.media_filter_query.trim().is_empty() {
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
                self.show_transfer_detail = !self.show_transfer_detail;
                None
            }
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => self.reload_selected_chat_media(),
                ChatsPaneFocus::MediaList => self.trigger_selected_chat_download(),
            },
            TuiView::Accounts => {
                let target_ns = self
                    .filtered_accounts()
                    .get(self.accounts_selected)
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
        if self.active_view != TuiView::Chats || self.chats_focus != ChatsPaneFocus::MediaList {
            return None;
        }
        let dialogs = self.filtered_dialogs();
        let entry = dialogs.get(self.chats_selected)?;
        if !entry.loaded {
            return None;
        }
        let msg = self.filtered_media(entry).nth(self.media_selected)?;
        Some(UiCommand::StartMediaDownload {
            peer_title: entry.dialog.title.clone(),
            message: Box::new(msg.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;
    use tdl_core::Namespace;
    use tdl_engine::{TdataAccountSummary, TdataInspection};

    use super::*;
    use crate::config::{TuiColorMode, TuiConfig};
    use crate::state::WorkerUpdate;
    use crate::theme::TuiTheme;

    #[test]
    fn login_step_ignores_input_until_the_worker_answers() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+15550100".to_string(),
        });
        let Some(UiCommand::LoginCodeStart { req_id, .. }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected LoginCodeStart");
        };
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "Enter resent the step"
        );
        app.handle_key(key(KeyCode::Char('9')));
        assert!(!app.handle_paste("123"));
        assert!(matches!(
            &app.auth_modal,
            Some(AuthModal::PhoneInput { phone }) if phone == "+15550100"
        ));

        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id,
            message: "Login code start failed: flood".to_string(),
        });
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(UiCommand::LoginCodeStart { .. })
        ));
    }

    #[test]
    fn switching_views_drops_the_list_filter() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        app.handle_key(key('4'));
        for c in "/remi".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.filter_query, "remi");
        app.handle_key(key('3'));
        assert!(app.filter_query.is_empty());
        assert!(!app.filter_active);
    }

    #[test]
    fn desktop_import_keeps_the_inspected_directory_and_account() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let inspection = TdataInspection {
            tdata_dir: PathBuf::from("resolved/tdata"),
            accounts: vec![TdataAccountSummary {
                index: 3,
                user_id: 1003,
                main_dc: 4,
                file_key: "key3".into(),
            }],
        };
        app.auth_modal = Some(AuthModal::TdataImport {
            path: String::new(),
            passcode: Redacted::new(String::new()),
            editing_passcode: false,
            inspection: Some(inspection.clone()),
            selected_account: 0,
        });
        let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(cmd, Some(UiCommand::ImportTdata {
            account_index: Some(3), inspection: Some(view), ..
        }) if view == inspection));
    }

    #[test]
    fn tdata_import_modal_allows_typing_j_and_k_after_inspection() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::TdataImport {
            path: String::new(),
            passcode: Redacted::new(String::new()),
            editing_passcode: false,
            inspection: Some(TdataInspection {
                tdata_dir: PathBuf::from("/tmp/tdata"),
                accounts: vec![
                    TdataAccountSummary {
                        index: 0,
                        user_id: 1001,
                        main_dc: 1,
                        file_key: "key0".to_string(),
                    },
                    TdataAccountSummary {
                        index: 1,
                        user_id: 1002,
                        main_dc: 2,
                        file_key: "key1".to_string(),
                    },
                ],
            }),
            selected_account: 0,
        });

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));

        match app.auth_modal.as_ref().expect("modal") {
            AuthModal::TdataImport {
                path,
                passcode,
                selected_account,
                ..
            } => {
                assert_eq!(path, "jk");
                assert_eq!(passcode.as_str(), "j");
                assert_eq!(*selected_account, 0);
            }
            other => panic!("unexpected modal: {other:?}"),
        }
    }

    #[test]
    fn auth_modal_and_ui_command_debug_redact_secrets() {
        let modal = AuthModal::TdataImport {
            path: "/tmp/tdata".to_string(),
            passcode: Redacted::new("super-secret-passcode".to_string()),
            editing_passcode: true,
            inspection: None,
            selected_account: 0,
        };
        let modal_dbg = format!("{modal:?}");
        assert!(!modal_dbg.contains("super-secret-passcode"));
        assert!(modal_dbg.contains("[REDACTED]"));

        let qr_modal = AuthModal::QrLogin {
            login_url: Redacted::new("tg://login?token=SECRET_QR_TOKEN".to_string()),
            expires_unix: 1_800_000_000,
            status: "waiting".to_string(),
        };
        let qr_dbg = format!("{qr_modal:?}");
        assert!(!qr_dbg.contains("SECRET_QR_TOKEN"));
        assert!(qr_dbg.contains("[REDACTED]"));

        let cmd = UiCommand::ImportTdata {
            req_id: 1,
            path: Some(PathBuf::from("/tmp/tdata")),
            passcode: Redacted::new("super-secret-passcode".to_string()),
            account_index: Some(0),
            inspection: None,
        };
        let cmd_dbg = format!("{cmd:?}");
        assert!(!cmd_dbg.contains("super-secret-passcode"));
        assert!(cmd_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn authenticated_accounts_keys_do_not_start_login_flows() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        app.accounts[0].authenticated = true;

        for code in [KeyCode::Char('c'), KeyCode::Char('Q'), KeyCode::Char('i')] {
            app.auth_modal = None;
            app.status = None;
            let cmd = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            assert!(matches!(cmd, None | Some(UiCommand::RefreshAll)));
            assert!(app.auth_modal.is_none());
            let status = app.status.as_ref().expect("guidance banner");
            assert!(status.is_error);
            assert!(status.message.contains("already signed in"));
        }
    }

    #[test]
    fn sign_in_keys_work_from_any_view() {
        for view in [
            TuiView::Transfers,
            TuiView::Queue,
            TuiView::Chats,
            TuiView::Network,
        ] {
            let mut app = TuiApp::new(
                TuiConfig::default(),
                TuiTheme::from_mode(TuiColorMode::Mono),
            );
            app.set_view(view);
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
            assert_eq!(app.active_view, TuiView::Accounts);
            assert!(matches!(app.auth_modal, Some(AuthModal::PhoneInput { .. })));

            app.auth_modal = None;
            app.set_view(view);
            let cmd = app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT));
            assert!(matches!(cmd, Some(UiCommand::LoginQrStart { .. })));
            assert!(matches!(app.auth_modal, Some(AuthModal::QrLogin { .. })));

            app.auth_modal = None;
            app.set_view(view);
            app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
            assert!(matches!(
                app.auth_modal,
                Some(AuthModal::TdataImport { .. })
            ));
        }
    }

    #[test]
    fn logout_does_not_target_a_hidden_account() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        app.accounts[0].authenticated = true;
        app.filter_query = "absent".into();
        assert!(app.filtered_accounts().is_empty());
        for c in ['L', 'y'] {
            let cmd = app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            assert!(!matches!(cmd, Some(UiCommand::Logout(_))));
            assert!(app.auth_modal.is_none());
        }
    }

    #[test]
    fn metadata_only_account_explains_why_login_is_blocked() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        app.accounts[0].user_id = Some(42);
        for c in ['c', 'Q', 'i'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            assert!(app.auth_modal.is_none());
            let banner = &app.status.as_ref().expect("guidance").message;
            assert!(banner.contains("credentials") && banner.contains("logout"));
        }
    }

    #[test]
    fn logout_requires_y_confirmation() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        let ns = app.active_namespace.clone();
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE))
                .is_none()
        );
        assert!(matches!(
            app.auth_modal,
            Some(AuthModal::ConfirmLogout { .. })
        ));

        let cancelled = app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(cancelled.is_none());
        assert!(app.auth_modal.is_none());

        app.auth_modal = Some(AuthModal::ConfirmLogout {
            namespace: ns.clone(),
            revision: None,
        });
        let confirmed = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(confirmed, Some(UiCommand::Logout(Some(target))) if target == ns));
    }

    #[test]
    fn enter_on_active_namespace_is_noop_with_banner() {
        use crate::state::AccountEntry;
        use tdl_core::Namespace;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(cmd.is_none());
        let status = app.status.as_ref().expect("active namespace banner");
        assert!(!status.is_error);
        assert!(status.message.contains("already the active namespace"));

        let other = Namespace::new("other").expect("namespace");
        app.accounts.push(AccountEntry {
            namespace: other.clone(),
            authenticated: false,
            app_kind: "builtin".to_string(),
            home_dc: 0,
            user_id: None,
            username: None,
        });
        app.accounts_selected = 1;
        let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(cmd, Some(UiCommand::SwitchNamespace(target)) if target == other));
    }

    #[test]
    fn sign_in_steps_answered_after_esc_do_not_reopen_the_dialog() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let Some(UiCommand::LoginQrStart { req_id: qr_req }) =
            app.handle_key(key(KeyCode::Char('Q')))
        else {
            panic!("expected LoginQrStart");
        };
        app.handle_key(key(KeyCode::Esc));
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            req_id: qr_req,
            step: tdl_engine::QrStepOutcome::Token {
                login_url: zeroize::Zeroizing::new("tg://login?token=AQID".to_string()),
                expires_unix: 1_800_000_000,
            },
        });
        assert!(
            app.auth_modal.is_none(),
            "a late QR token reopened the dialog"
        );

        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.handle_paste("+15550100"));
        let Some(UiCommand::LoginCodeStart {
            req_id: code_req, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected LoginCodeStart");
        };
        app.handle_key(key(KeyCode::Esc));
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            req_id: code_req,
            token: tdl_protocol::CodeToken {
                phone: "+15550100".to_string(),
                phone_code_hash: "h".to_string(),
            },
        });
        assert!(
            app.auth_modal.is_none(),
            "a late code step reopened the dialog"
        );

        // Starting over does not pick up the answer to the abandoned request either.
        app.handle_key(key(KeyCode::Char('c')));
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            req_id: code_req,
            token: tdl_protocol::CodeToken {
                phone: "+15550100".to_string(),
                phone_code_hash: "h".to_string(),
            },
        });
        assert!(matches!(
            app.auth_modal,
            Some(AuthModal::PhoneInput { ref phone }) if phone.is_empty()
        ));
    }

    #[test]
    fn a_step_sent_again_after_esc_gets_its_own_answer() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let token = |hash: &str| tdl_protocol::CodeToken {
            phone: "+15550100".to_string(),
            phone_code_hash: hash.to_string(),
        };
        for is_error in [false, true] {
            let mut app = TuiApp::new(
                TuiConfig::default(),
                TuiTheme::from_mode(TuiColorMode::Mono),
            );
            app.handle_key(key(KeyCode::Char('c')));
            assert!(app.handle_paste("+15550100"));
            let Some(UiCommand::LoginCodeStart {
                req_id: old_req, ..
            }) = app.handle_key(key(KeyCode::Enter))
            else {
                panic!("expected initial LoginCodeStart");
            };
            app.handle_key(key(KeyCode::Esc));

            // Reopening and submitting immediately gets a new req_id; stale answers are ignored.
            app.handle_key(key(KeyCode::Char('c')));
            assert!(app.handle_paste("+15550100"));
            let Some(UiCommand::LoginCodeStart {
                req_id: new_req, ..
            }) = app.handle_key(key(KeyCode::Enter))
            else {
                panic!("expected retry LoginCodeStart");
            };
            assert_ne!(old_req, new_req);
            assert!(app.auth_pending());

            let late = if is_error {
                WorkerUpdate::AuthFailed {
                    namespace: Namespace::default(),
                    req_id: old_req,
                    message: "Login failed: answer to the abandoned step".to_string(),
                }
            } else {
                WorkerUpdate::AuthCodeSent {
                    namespace: Namespace::default(),
                    req_id: old_req,
                    token: token("abandoned"),
                }
            };
            app.apply_worker_update(late);
            assert!(matches!(
                app.auth_modal,
                Some(AuthModal::PhoneInput { ref phone }) if phone == "+15550100"
            ));
            assert!(app.auth_pending());
            assert!(!app.status.as_ref().is_some_and(|s| s.is_error));

            app.apply_worker_update(WorkerUpdate::AuthCodeSent {
                namespace: Namespace::default(),
                req_id: new_req,
                token: token("current"),
            });
            assert!(matches!(
                app.auth_modal,
                Some(AuthModal::CodeInput { ref token, .. }) if token.phone_code_hash == "current"
            ));
            assert!(!app.auth_pending());
        }
    }

    #[test]
    fn enter_waits_for_a_pending_switch_before_starting_another() {
        use crate::state::AccountEntry;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.set_view(TuiView::Accounts);
        for name in ["b", "c"] {
            app.accounts.push(AccountEntry {
                namespace: Namespace::new(name).expect("namespace"),
                authenticated: false,
                app_kind: "builtin".to_string(),
                home_dc: 0,
                user_id: None,
                username: None,
            });
        }
        let enter = || KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.accounts_selected = 1;
        assert!(matches!(
            app.handle_key(enter()),
            Some(UiCommand::SwitchNamespace(_))
        ));

        app.accounts_selected = 2;
        assert!(
            app.handle_key(enter()).is_none(),
            "a second switch must wait for the first"
        );
        assert_eq!(app.active_namespace.as_str(), "b");
        assert!(
            app.status
                .as_ref()
                .is_some_and(|s| s.message.contains("'b'"))
        );

        // Once b's own data arrives the switch is confirmed and Enter works again.
        app.apply_worker_update(WorkerUpdate::HistoryLoaded {
            namespace: app.active_namespace.clone(),
            history: Vec::new(),
        });
        assert!(matches!(
            app.handle_key(enter()),
            Some(UiCommand::SwitchNamespace(target)) if target.as_str() == "c"
        ));
    }

    #[test]
    fn typing_and_pasting_edit_the_open_dialogs_field() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let press =
            |app: &mut TuiApp, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));

        app.auth_modal = Some(AuthModal::CodeInput {
            token: tdl_protocol::CodeToken {
                phone: "+1000".to_string(),
                phone_code_hash: "h".to_string(),
            },
            code: Redacted::new(String::new()),
        });
        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Backspace);
        assert!(app.handle_paste("34"));
        match press(&mut app, KeyCode::Enter) {
            Some(UiCommand::LoginCodeComplete { code, .. }) => assert_eq!(code.as_str(), "134"),
            other => panic!("expected the typed code, got {other:?}"),
        }
        app.auth_req = None;

        app.auth_modal = Some(AuthModal::TdataImport {
            path: String::new(),
            passcode: Redacted::new(String::new()),
            editing_passcode: false,
            inspection: None,
            selected_account: 0,
        });
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('b'));
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.handle_paste("yz"));
        press(&mut app, KeyCode::Backspace);
        match press(&mut app, KeyCode::Enter) {
            Some(UiCommand::ImportTdata { path, passcode, .. }) => {
                assert_eq!(path, Some(PathBuf::from("a")));
                assert_eq!(passcode.as_str(), "xy");
            }
            other => panic!("expected the typed path and passcode, got {other:?}"),
        }

        for modal in [
            AuthModal::QrLogin {
                login_url: Redacted::new("tg://login?token=AQ".to_string()),
                expires_unix: 1,
                status: "waiting".to_string(),
            },
            AuthModal::ConfirmLogout {
                namespace: Namespace::default(),
                revision: None,
            },
        ] {
            app.auth_modal = Some(modal);
            assert!(!app.handle_paste("text"), "{:?}", app.auth_modal);
        }
    }

    #[test]
    fn tdata_import_and_qr_login_gate_duplicate_submits_with_auth_pending() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let Some(UiCommand::LoginQrStart { req_id: qr_req }) =
            app.handle_key(key(KeyCode::Char('Q')))
        else {
            panic!("expected LoginQrStart");
        };
        assert!(app.auth_pending());
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "second Enter while LoginQrStart is in flight must be ignored"
        );
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            req_id: qr_req,
            step: tdl_engine::QrStepOutcome::Token {
                login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
                expires_unix: 1_800_000_000,
            },
        });
        assert!(!app.auth_pending());
        app.handle_key(key(KeyCode::Esc));

        app.handle_key(key(KeyCode::Char('i')));
        let Some(UiCommand::ImportTdata {
            req_id: tdata_req, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected ImportTdata");
        };
        assert!(app.auth_pending());
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "duplicate Enter while ImportTdata is in flight must be ignored"
        );
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id: tdata_req,
            message: "tdata import failed: wrong passcode".to_string(),
        });
        assert!(!app.auth_pending());
    }

    #[test]
    fn qr_auth_failure_stops_auto_polling() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::QrLogin {
            login_url: Redacted::new("tg://login?token=failed".to_string()),
            expires_unix: i32::MAX,
            status: "Waiting for scan".to_string(),
        });
        app.qr_poll_token = 9;
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id: 9,
            message: "QR poll failed".to_string(),
        });
        assert_eq!(app.qr_poll_token, 0);
        assert!(app.status.as_ref().is_some_and(|status| status.is_error));
    }

    #[test]
    fn stale_auth_req_id_reply_does_not_affect_superseded_flow() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let Some(UiCommand::LoginQrStart { req_id: stale_id }) =
            app.handle_key(key(KeyCode::Char('Q')))
        else {
            panic!("expected initial LoginQrStart");
        };
        assert!(app.auth_pending());
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.auth_pending());

        // Start a brand-new QR attempt immediately without waiting for the old one.
        let Some(UiCommand::LoginQrStart { req_id: current_id }) =
            app.handle_key(key(KeyCode::Char('Q')))
        else {
            panic!("expected new LoginQrStart");
        };
        assert_ne!(current_id, stale_id);
        assert!(app.auth_pending());

        // Late failure from the superseded request is ignored.
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id: stale_id,
            message: "stale failure".to_string(),
        });
        assert!(app.auth_pending());
        assert!(app.status.is_none());

        let stale_info = tdl_engine::AuthSessionInfo {
            namespace: Namespace::default(),
            user_id: 999,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            home_dc: 2,
        };
        app.apply_worker_update(WorkerUpdate::AuthCompleted {
            req_id: stale_id,
            info: stale_info.clone(),
        });
        assert!(app.auth_pending());
        assert!(app.status.is_none());

        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            req_id: stale_id,
            step: tdl_engine::QrStepOutcome::Success(stale_info.clone()),
        });
        assert!(app.auth_pending());
        assert!(app.status.is_none());

        app.apply_worker_update(WorkerUpdate::TdataImported {
            req_id: stale_id,
            outcome: tdl_engine::TdataImportOutcome {
                tdata_dir: std::path::PathBuf::from("/tmp/stale-tdata"),
                account_index: 0,
                file_key: "stale-key".to_string(),
                desktop_logged_out: false,
                session: stale_info,
            },
        });
        assert!(app.auth_pending());
        assert!(app.status.is_none());

        // Matching reply settles the active request.
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            req_id: current_id,
            step: tdl_engine::QrStepOutcome::Token {
                login_url: zeroize::Zeroizing::new("tg://login?token=fresh".to_string()),
                expires_unix: 1_800_000_000,
            },
        });
        assert!(!app.auth_pending());
        assert!(matches!(
            app.auth_modal.as_ref(),
            Some(AuthModal::QrLogin { login_url, .. }) if login_url.as_str() == "tg://login?token=fresh"
        ));
    }

    #[test]
    fn sign_in_keys_wait_for_pending_namespace_switch_and_failed_switch_clears_modal() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let target = Namespace::new("work").expect("valid namespace");
        let _ = app.switch_namespace(target.clone());
        assert!(app.switching_from.is_some());

        for ch in ['c', 'Q', 'i', 'L'] {
            let cmd = app.handle_key(key(KeyCode::Char(ch)));
            assert!(
                !matches!(
                    cmd,
                    Some(
                        UiCommand::LoginQrStart { .. }
                            | UiCommand::LoginCodeStart { .. }
                            | UiCommand::ImportTdata { .. }
                    )
                ),
                "key '{ch}' must not emit auth command while switching: {cmd:?}"
            );
            assert!(app.auth_modal.is_none());
            assert!(
                app.status
                    .as_ref()
                    .is_some_and(|s| s.message.contains("Still switching"))
            );
        }

        // Defense-in-depth: a failed switch also clears any stale modal/request state.
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+1".to_string(),
        });
        app.auth_req = Some(99);
        app.qr_poll_token = 99;
        app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
            requested: target,
            active_namespace: Namespace::default(),
            message: "connect failed".to_string(),
        });
        assert_eq!(app.active_namespace, Namespace::default());
        assert!(app.auth_modal.is_none());
        assert!(!app.auth_pending());
        assert_eq!(app.qr_poll_token, 0);
    }

    #[test]
    fn chats_reload_key_reloads_media_when_media_pane_focused_and_dialogs_otherwise() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.active_view = TuiView::Chats;
        let peer = tdl_protocol::PeerRefData {
            id: 2001,
            kind: tdl_protocol::PeerIdKind::Channel,
            access_hash: Some(42),
        };
        app.apply_worker_update(WorkerUpdate::DialogsLoaded {
            namespace: Namespace::default(),
            dialogs: vec![tdl_protocol::DialogSummary {
                peer: peer.clone(),
                title: "Channel".to_string(),
                username: Some("chan".to_string()),
                is_broadcast: true,
                is_megagroup: false,
                is_forum: true,
                noforwards: false,
            }],
            error: None,
        });

        let r_key = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE);
        app.chats_focus = ChatsPaneFocus::ChatsList;
        assert!(matches!(
            app.handle_key(r_key),
            Some(UiCommand::LoadDialogs)
        ));

        app.chats_focus = ChatsPaneFocus::MediaList;
        assert!(matches!(
            app.handle_key(r_key),
            Some(UiCommand::LoadChatMedia { peer: p, is_forum: true, before: 0 }) if p == peer
        ));
    }

    #[test]
    fn paste_strips_trailing_newlines_without_corrupting_masked_passwords() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::TdataImport {
            path: "/tmp/tdata".to_string(),
            passcode: crate::state::Redacted::new(String::new()),
            editing_passcode: true,
            inspection: None,
            selected_account: 0,
        });

        assert!(!app.handle_paste("\r\n"));
        assert!(app.handle_paste("s3cret\r\n"));
        let Some(AuthModal::TdataImport { passcode, .. }) = &app.auth_modal else {
            panic!("expected TdataImport");
        };
        assert_eq!(passcode.as_str(), "s3cret");

        // Intentional trailing space is preserved when followed by newline.
        assert!(app.handle_paste(" \n"));
        let Some(AuthModal::TdataImport { passcode, .. }) = &app.auth_modal else {
            panic!("expected TdataImport");
        };
        assert_eq!(passcode.as_str(), "s3cret ");
    }

    #[test]
    fn uppercase_ctrl_c_quits_and_slash_is_ignored_on_network_view() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        assert!(matches!(
            app.handle_key(KeyEvent::new(
                KeyCode::Char('C'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(UiCommand::Quit)
        ));

        app.active_view = TuiView::Network;
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE))
                .is_none()
        );
        assert!(
            !app.filter_active,
            "Network view does not filter diagnostics and must ignore '/'"
        );

        app.active_view = TuiView::Transfers;
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.filter_active);
    }
}
