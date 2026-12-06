use std::path::PathBuf;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use zeroize::Zeroizing;

use crate::config::TuiView;
use crate::state::{AuthModal, ChatsPaneFocus, TuiApp, UiCommand, UpdatePhase};
use crate::text::sanitize_single_line;

impl TuiApp {
    pub(crate) fn active_account_authenticated(&self) -> bool {
        self.accounts
            .iter()
            .any(|a| a.namespace == self.active_namespace && a.authenticated)
    }

    /// Brings the Accounts view forward and opens `modal` there, unless the active account is
    /// already signed in. `start` is the command that kicks the flow off, if it needs one.
    fn open_sign_in(&mut self, modal: AuthModal, start: Option<UiCommand>) -> Option<UiCommand> {
        let refresh = self.set_view(TuiView::Accounts);
        if self.active_account_authenticated() {
            self.set_status(
                true,
                &format!(
                    "{} is already signed in. Add another account with `tdln -n <name> tui`.",
                    self.active_namespace
                ),
            );
            return refresh;
        }
        if matches!(start, Some(UiCommand::LoginQrStart)) && self.qr_step_abandoned {
            self.set_status(
                false,
                "Telegram has not answered the closed sign-in step yet; try again in a moment",
            );
            return refresh;
        }
        self.status = None;
        self.auth_modal = Some(modal);
        self.auth_pending = start.is_some();
        start.or(refresh)
    }

    /// Processes a synchronous terminal [`KeyEvent`], updating UI state and optionally
    /// returning a [`UiCommand`] for the async worker.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        // Any key ends the splash and still does its job.
        self.fx.skip_splash();
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            return Some(UiCommand::Quit);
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
            match key.code {
                KeyCode::Esc => {
                    self.filter_active = false;
                    self.filter_query.clear();
                    self.clamp_selections();
                }
                KeyCode::Enter => {
                    self.filter_active = false;
                    self.clamp_selections();
                }
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    self.clamp_selections();
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.filter_query.push(ch);
                    self.clamp_selections();
                }
                _ => {}
            }
            return None;
        }

        // 5. Normal mode keybindings (ignore Ctrl/Alt-modified character shortcuts).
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
            KeyCode::Char('/') => {
                self.filter_active = true;
                None
            }
            KeyCode::Esc => {
                if !self.filter_query.is_empty() {
                    self.filter_query.clear();
                    self.clamp_selections();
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
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection(1);
                None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(-1);
                None
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if self.active_view == TuiView::Chats {
                    self.chats_focus = ChatsPaneFocus::ChatsList;
                }
                None
            }
            KeyCode::Char('l') | KeyCode::Right => {
                if self.active_view == TuiView::Chats {
                    self.chats_focus = ChatsPaneFocus::MediaList;
                    self.clamp_selections();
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
                    self.dialogs_loading = true;
                    self.dialogs_error = None;
                    Some(UiCommand::LoadDialogs)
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
                None,
            ),
            KeyCode::Char('Q') => self.open_sign_in(
                AuthModal::QrLogin {
                    login_url: String::new(),
                    expires_unix: 0,
                    status: "Starting QR login…".to_string(),
                },
                Some(UiCommand::LoginQrStart),
            ),
            KeyCode::Char('i') => self.open_sign_in(
                AuthModal::TdataImport {
                    path: String::new(),
                    passcode: Zeroizing::new(String::with_capacity(64)),
                    editing_passcode: false,
                    inspection: None,
                    selected_account: 0,
                },
                None,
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
                let ns = self
                    .filtered_accounts()
                    .get(self.accounts_selected)
                    .map(|a| a.namespace.clone())
                    .unwrap_or_else(|| self.active_namespace.clone());
                self.status = None;
                self.auth_modal = Some(AuthModal::ConfirmLogout { namespace: ns });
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
        self.fx.skip_splash();
        let clean = Zeroizing::new(sanitize_single_line(text));
        if clean.is_empty() {
            return false;
        }
        if self.auth_pending {
            return false;
        }
        if let Some(modal) = self.auth_modal.as_mut() {
            let Some(field) = modal.field_mut() else {
                return false;
            };
            field.push_str(&clean);
            return true;
        }
        if self.show_help || self.show_update {
            return false;
        }
        if self.filter_active {
            self.filter_query.push_str(&clean);
            self.clamp_selections();
            return true;
        }
        false
    }

    /// Processes a synchronous terminal [`MouseEvent`] using layout hitboxes recorded by [`crate::render`].
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<UiCommand> {
        if !matches!(mouse.kind, MouseEventKind::Moved) {
            self.fx.skip_splash();
        }
        if self.show_help || self.show_update || self.auth_modal.is_some() {
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let col = mouse.column;
                let row = mouse.row;
                for hitbox in self.hitboxes.header_tabs.into_iter().flatten() {
                    let (rect, view) = hitbox;
                    if point_in_rect(col, row, rect) {
                        return self.set_view(view);
                    }
                }
                if let Some(area) = self.hitboxes.primary_list_area
                    && point_in_rect(col, row, area)
                {
                    if self.active_view == TuiView::Chats {
                        self.chats_focus = ChatsPaneFocus::ChatsList;
                    }
                    let clicked =
                        self.hitboxes.primary_list_offset + usize::from(row.saturating_sub(area.y));
                    self.select_primary_index(clicked);
                    return None;
                }
                if let Some(area) = self.hitboxes.secondary_list_area
                    && point_in_rect(col, row, area)
                    && self.active_view == TuiView::Chats
                {
                    self.chats_focus = ChatsPaneFocus::MediaList;
                    let clicked = self.hitboxes.secondary_list_offset
                        + usize::from(row.saturating_sub(area.y));
                    self.media_selected = clicked;
                    self.clamp_selections();
                }
                None
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if self.active_view == TuiView::Chats {
                    let col = mouse.column;
                    let row = mouse.row;
                    if let Some(area) = self.hitboxes.secondary_list_area
                        && point_in_rect(col, row, area)
                    {
                        self.chats_focus = ChatsPaneFocus::MediaList;
                    } else if let Some(area) = self.hitboxes.primary_list_area
                        && point_in_rect(col, row, area)
                    {
                        self.chats_focus = ChatsPaneFocus::ChatsList;
                    }
                }
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    1
                } else {
                    -1
                };
                self.move_selection(delta);
                None
            }
            _ => None,
        }
    }

    fn select_primary_index(&mut self, idx: usize) {
        let prev_chat = self.chats_selected;
        match self.active_view {
            TuiView::Transfers => self.transfers_selected = idx,
            TuiView::Queue => self.queue_selected = idx,
            TuiView::History => self.history_selected = idx,
            TuiView::Chats => self.chats_selected = idx,
            TuiView::Network => self.network_selected = idx,
            TuiView::Accounts => self.accounts_selected = idx,
        }
        self.clamp_selections();
        if self.active_view == TuiView::Chats && self.chats_selected != prev_chat {
            self.media_selected = 0;
        }
    }

    fn handle_enter(&mut self) -> Option<UiCommand> {
        match self.active_view {
            TuiView::Transfers | TuiView::Queue | TuiView::History => {
                self.show_transfer_detail = !self.show_transfer_detail;
                None
            }
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => {
                    let selected_peer = self
                        .filtered_dialogs()
                        .get(self.chats_selected)
                        .filter(|d| !d.loading)
                        .map(|d| (d.dialog.peer.clone(), d.dialog.is_forum));
                    if let Some((peer, is_forum)) = selected_peer {
                        if let Some(entry) = self.dialog_mut(&peer) {
                            entry.loading = true;
                            entry.error = None;
                        }
                        Some(UiCommand::LoadChatMedia { peer, is_forum })
                    } else {
                        None
                    }
                }
                ChatsPaneFocus::MediaList => self.trigger_selected_chat_download(),
            },
            TuiView::Accounts => {
                let target_ns = self
                    .filtered_accounts()
                    .get(self.accounts_selected)
                    .map(|a| a.namespace.clone())?;
                if self.switching_from.is_some() {
                    self.set_status(
                        false,
                        &format!(
                            "Still switching to '{}'; try again once it has loaded",
                            self.active_namespace
                        ),
                    );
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
        if self.active_view != TuiView::Chats {
            return None;
        }
        let dialogs = self.filtered_dialogs();
        let entry = dialogs.get(self.chats_selected)?;
        let media_msgs = entry.media_messages();
        let msg = media_msgs
            .get(self.media_selected)
            .or_else(|| media_msgs.first())?;
        Some(UiCommand::StartMediaDownload {
            peer_title: entry.dialog.title.clone(),
            message: Box::new((*msg).clone()),
        })
    }

    fn handle_auth_modal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.code == KeyCode::Esc {
            let closed = self.auth_modal.take();
            if self.auth_pending {
                match closed {
                    Some(AuthModal::QrLogin { .. }) => self.qr_step_abandoned = true,
                    Some(AuthModal::TdataImport { .. }) => self.tdata_step_abandoned = true,
                    _ => self.auth_step_abandoned = true,
                }
            }
            self.auth_pending = false;
            return None;
        }
        if self.auth_pending {
            return None;
        }
        let modal = self.auth_modal.as_mut()?;
        if let Some(field) = modal.field_mut() {
            match key.code {
                KeyCode::Backspace => {
                    field.pop();
                    return None;
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    field.push(ch);
                    return None;
                }
                _ => {}
            }
        }
        let cmd = match modal {
            AuthModal::ConfirmLogout { namespace } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let ns = namespace.clone();
                    self.auth_modal = None;
                    Some(UiCommand::Logout(Some(ns)))
                }
                _ => {
                    self.auth_modal = None;
                    None
                }
            },
            AuthModal::PhoneInput { phone } => match key.code {
                KeyCode::Enter => {
                    let phone_val = phone.trim().to_string();
                    if phone_val.is_empty() {
                        return None;
                    }
                    Some(UiCommand::LoginCodeStart { phone: phone_val })
                }
                _ => None,
            },
            AuthModal::CodeInput { token, code } => match key.code {
                KeyCode::Enter => {
                    let code_val = Zeroizing::new(code.trim().to_string());
                    if code_val.is_empty() {
                        return None;
                    }
                    Some(UiCommand::LoginCodeComplete {
                        token: token.clone(),
                        code: code_val,
                    })
                }
                _ => None,
            },
            AuthModal::PasswordInput {
                challenge,
                password,
            } => match key.code {
                KeyCode::Enter => {
                    if password.is_empty() {
                        return None;
                    }
                    Some(UiCommand::LoginPassword {
                        challenge: challenge.clone(),
                        password: Zeroizing::new(password.as_bytes().to_vec()),
                    })
                }
                _ => None,
            },
            AuthModal::QrLogin {
                login_url, status, ..
            } => match key.code {
                KeyCode::Enter => {
                    if login_url.is_empty() {
                        *status = "Starting QR login…".to_string();
                        Some(UiCommand::LoginQrStart)
                    } else {
                        *status = "Polling QR login status…".to_string();
                        Some(UiCommand::LoginQrStep)
                    }
                }
                _ => None,
            },
            AuthModal::TdataImport {
                path,
                passcode,
                editing_passcode,
                inspection,
                selected_account,
            } => match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    *editing_passcode = !*editing_passcode;
                    None
                }
                KeyCode::F(2) => {
                    let p = (!path.trim().is_empty()).then(|| PathBuf::from(path.trim()));
                    Some(UiCommand::InspectTdata {
                        path: p,
                        passcode: Zeroizing::new(passcode.as_bytes().to_vec()),
                    })
                }
                KeyCode::Down if inspection.is_some() => {
                    if let Some(insp) = inspection
                        && !insp.accounts.is_empty()
                    {
                        *selected_account = (*selected_account + 1).min(insp.accounts.len() - 1);
                    }
                    None
                }
                KeyCode::Up if inspection.is_some() => {
                    *selected_account = selected_account.saturating_sub(1);
                    None
                }
                KeyCode::Enter => {
                    let p = (!path.trim().is_empty()).then(|| PathBuf::from(path.trim()));
                    let acc_idx = inspection
                        .as_ref()
                        .and_then(|insp| insp.accounts.get(*selected_account))
                        .map(|a| a.index);
                    Some(UiCommand::ImportTdata {
                        path: p,
                        passcode: Zeroizing::new(passcode.as_bytes().to_vec()),
                        account_index: acc_idx,
                    })
                }
                _ => None,
            },
        };
        let sends_step = matches!(
            cmd,
            Some(
                UiCommand::LoginCodeStart { .. }
                    | UiCommand::LoginCodeComplete { .. }
                    | UiCommand::LoginPassword { .. }
                    | UiCommand::LoginQrStart
                    | UiCommand::LoginQrStep
                    | UiCommand::InspectTdata { .. }
                    | UiCommand::ImportTdata { .. }
            )
        );
        let abandoned_for_cmd = match cmd {
            Some(
                UiCommand::LoginCodeStart { .. }
                | UiCommand::LoginCodeComplete { .. }
                | UiCommand::LoginPassword { .. },
            ) => self.auth_step_abandoned,
            Some(UiCommand::LoginQrStart | UiCommand::LoginQrStep) => self.qr_step_abandoned,
            Some(UiCommand::InspectTdata { .. } | UiCommand::ImportTdata { .. }) => {
                self.tdata_step_abandoned
            }
            _ => false,
        };
        // One step at a time: the next answer must belong to the step that is on screen.
        if sends_step && abandoned_for_cmd {
            self.set_status(
                false,
                "Telegram has not answered the closed sign-in step yet; try again in a moment",
            );
            return None;
        }
        // Network round trips take seconds; drop input until the worker answers so a second
        // Enter cannot resend the step (or send text typed into a field that is about to change).
        self.auth_pending = sends_step;
        cmd
    }
}

const fn point_in_rect(col: u16, row: u16, rect: Rect) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(UiCommand::LoginCodeStart { .. })
        ));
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
    fn tdata_import_modal_allows_typing_j_and_k_after_inspection() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::TdataImport {
            path: String::new(),
            passcode: Zeroizing::new(String::new()),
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
            passcode: Zeroizing::new("super-secret-passcode".to_string()),
            editing_passcode: true,
            inspection: None,
            selected_account: 0,
        };
        let modal_dbg = format!("{modal:?}");
        assert!(!modal_dbg.contains("super-secret-passcode"));
        assert!(modal_dbg.contains("[REDACTED]"));

        let cmd = UiCommand::ImportTdata {
            path: Some(PathBuf::from("/tmp/tdata")),
            passcode: Zeroizing::new(b"super-secret-passcode".to_vec()),
            account_index: Some(0),
        };
        let cmd_dbg = format!("{cmd:?}");
        assert!(!cmd_dbg.contains("super-secret-passcode"));
        assert!(!cmd_dbg.contains("115, 117, 112"));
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
            assert!(matches!(cmd, Some(UiCommand::LoginQrStart)));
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

        assert!(matches!(
            app.handle_key(key(KeyCode::Char('Q'))),
            Some(UiCommand::LoginQrStart)
        ));
        app.handle_key(key(KeyCode::Esc));
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            step: tdl_engine::QrStepOutcome::Token {
                token: vec![1, 2, 3],
                login_url: "tg://login?token=AQID".to_string(),
                expires_unix: 1_800_000_000,
            },
        });
        assert!(
            app.auth_modal.is_none(),
            "a late QR token reopened the dialog"
        );

        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.handle_paste("+15550100"));
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(UiCommand::LoginCodeStart { .. })
        ));
        app.handle_key(key(KeyCode::Esc));
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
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
        let late_answers = [
            WorkerUpdate::AuthCodeSent {
                namespace: Namespace::default(),
                token: token("abandoned"),
            },
            WorkerUpdate::AuthFailed {
                namespace: Namespace::default(),
                message: "Login failed: answer to the abandoned step".to_string(),
            },
        ];
        for late in late_answers {
            let label = format!("{late:?}");
            let mut app = TuiApp::new(
                TuiConfig::default(),
                TuiTheme::from_mode(TuiColorMode::Mono),
            );
            app.handle_key(key(KeyCode::Char('c')));
            assert!(app.handle_paste("+15550100"));
            assert!(app.handle_key(key(KeyCode::Enter)).is_some(), "{label}");
            app.handle_key(key(KeyCode::Esc));

            // Sending again waits for the closed step's answer, keeping what was typed.
            app.handle_key(key(KeyCode::Char('c')));
            assert!(app.handle_paste("+15550100"));
            assert!(app.handle_key(key(KeyCode::Enter)).is_none(), "{label}");
            assert!(!app.auth_pending, "{label}");

            app.apply_worker_update(late);
            assert!(
                matches!(app.auth_modal, Some(AuthModal::PhoneInput { ref phone }) if phone == "+15550100"),
                "{label}"
            );
            assert!(!app.status.as_ref().is_some_and(|s| s.is_error), "{label}");

            assert!(matches!(
                app.handle_key(key(KeyCode::Enter)),
                Some(UiCommand::LoginCodeStart { .. })
            ));
            app.apply_worker_update(WorkerUpdate::AuthCodeSent {
                namespace: Namespace::default(),
                token: token("current"),
            });
            assert!(
                matches!(
                    app.auth_modal,
                    Some(AuthModal::CodeInput { ref token, .. }) if token.phone_code_hash == "current"
                ),
                "{label}"
            );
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
            code: Zeroizing::new(String::new()),
        });
        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Backspace);
        assert!(app.handle_paste("34"));
        match press(&mut app, KeyCode::Enter) {
            Some(UiCommand::LoginCodeComplete { code, .. }) => assert_eq!(code.as_str(), "134"),
            other => panic!("expected the typed code, got {other:?}"),
        }
        app.auth_pending = false;

        app.auth_modal = Some(AuthModal::TdataImport {
            path: String::new(),
            passcode: Zeroizing::new(String::new()),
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
                assert_eq!(passcode.as_slice(), b"xy");
            }
            other => panic!("expected the typed path and passcode, got {other:?}"),
        }

        for modal in [
            AuthModal::QrLogin {
                login_url: "tg://login?token=AQ".to_string(),
                expires_unix: 1,
                status: "waiting".to_string(),
            },
            AuthModal::ConfirmLogout {
                namespace: Namespace::default(),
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

        assert!(matches!(
            app.handle_key(key(KeyCode::Char('Q'))),
            Some(UiCommand::LoginQrStart)
        ));
        assert!(app.auth_pending);
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "second Enter while LoginQrStart is in flight must be ignored"
        );
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: Namespace::default(),
            step: tdl_engine::QrStepOutcome::Token {
                token: vec![1, 2],
                login_url: "tg://login?token=AQ".to_string(),
                expires_unix: 1_800_000_000,
            },
        });
        assert!(!app.auth_pending);
        app.handle_key(key(KeyCode::Esc));

        app.handle_key(key(KeyCode::Char('i')));
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(UiCommand::ImportTdata { .. })
        ));
        assert!(app.auth_pending);
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "duplicate Enter while ImportTdata is in flight must be ignored"
        );
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            message: "tdata import failed: wrong passcode".to_string(),
        });
        assert!(!app.auth_pending);
    }
}
