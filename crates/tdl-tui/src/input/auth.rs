use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::config::TuiView;
use crate::state::{AuthModal, Redacted, TuiApp, UiCommand};

impl TuiApp {
    /// Sets a wait banner and returns `true` when an account switch is still in flight.
    pub(super) fn block_while_switching(&mut self) -> bool {
        if self.accounts.switching_from.is_some() {
            self.set_status(
                false,
                &format!(
                    "Still switching to '{}'; try again once it has loaded",
                    self.active_namespace
                ),
            );
            return true;
        }
        false
    }

    /// Brings the Accounts view forward and opens `modal` there, unless the active account is
    /// already signed in. When `start_qr` is true, starts a fresh QR sign-in request.
    pub(super) fn open_sign_in(&mut self, modal: AuthModal, start_qr: bool) -> Option<UiCommand> {
        let refresh = self.set_view(TuiView::Accounts);
        if self.block_while_switching() {
            return refresh;
        }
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
        if self
            .accounts
            .entries
            .iter()
            .any(|a| a.namespace == self.active_namespace && a.user_id.is_some())
        {
            self.set_status(true, "Saved profile without credentials. Use another namespace or run `tdln logout` first.");
            return refresh;
        }
        self.status = None;
        self.auth.modal = Some(modal);
        if start_qr {
            let req_id = self.begin_auth_req();
            self.auth.qr_poll_token = req_id;
            Some(UiCommand::LoginQrStart { req_id })
        } else {
            self.auth.pending = None;
            self.auth.qr_poll_token = 0;
            refresh
        }
    }

    pub(super) fn handle_auth_modal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.code == KeyCode::Esc {
            self.clear_auth_modal();
            return None;
        }
        if self.auth_pending() {
            return None;
        }
        let modal = self.auth.modal.as_mut()?;
        if edit_auth_field(modal, key) {
            return None;
        }
        let next_req = self.auth.sequence.wrapping_add(1).max(1);
        let mut set_qr_token = false;
        let cmd = match modal {
            AuthModal::ConfirmLogout { .. } => return self.confirm_logout(key.code),
            AuthModal::PhoneInput { phone } => (key.code == KeyCode::Enter).then(|| {
                let phone_val = phone.trim().to_string();
                (!phone_val.is_empty()).then_some(UiCommand::LoginCodeStart {
                    req_id: next_req,
                    phone: phone_val,
                })
            })?,
            AuthModal::CodeInput { token, code } => (key.code == KeyCode::Enter).then(|| {
                let code_val = Redacted::new(code.trim().to_string());
                (!code_val.is_empty()).then_some(UiCommand::LoginCodeComplete {
                    req_id: next_req,
                    token: token.clone(),
                    code: code_val,
                })
            })?,
            AuthModal::PasswordInput {
                challenge,
                password,
            } => (key.code == KeyCode::Enter && !password.is_empty()).then(|| {
                UiCommand::LoginPassword {
                    req_id: next_req,
                    challenge: challenge.clone(),
                    password: Redacted::new(password.as_bytes().to_vec()),
                }
            }),
            AuthModal::QrLogin {
                login_url, status, ..
            } => (key.code == KeyCode::Enter).then(|| {
                set_qr_token = true;
                if login_url.is_empty() {
                    *status = "Starting QR login…".to_string();
                    UiCommand::LoginQrStart { req_id: next_req }
                } else {
                    *status = "Polling QR login status…".to_string();
                    UiCommand::LoginQrStep {
                        req_id: next_req,
                        background: false,
                    }
                }
            }),
            AuthModal::TdataImport {
                path,
                passcode,
                editing_passcode,
                inspection,
                selected_account,
            } => handle_tdata_modal_key(
                key.code,
                next_req,
                path,
                passcode,
                editing_passcode,
                inspection.as_ref(),
                selected_account,
            ),
        };
        if let Some(req_id) = cmd.as_ref().and_then(UiCommand::auth_req_id) {
            self.auth.sequence = req_id;
            self.auth.pending = Some(req_id);
            if set_qr_token {
                self.auth.qr_poll_token = req_id;
            }
        }
        cmd
    }

    fn confirm_logout(&mut self, code: KeyCode) -> Option<UiCommand> {
        let AuthModal::ConfirmLogout {
            namespace,
            revision,
        } = self.auth.modal.take()?
        else {
            return None;
        };
        if !matches!(code, KeyCode::Char('y' | 'Y')) {
            return None;
        }
        match revision {
            Some(revision) => Some(UiCommand::LogoutSession {
                namespace,
                revision,
            }),
            None if namespace == self.active_namespace => Some(UiCommand::Logout(Some(namespace))),
            None => Some(UiCommand::RefreshAll),
        }
    }

    pub(super) fn account_shortcut(&mut self, code: KeyCode) -> Option<UiCommand> {
        match code {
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
}

fn edit_auth_field(modal: &mut AuthModal, key: KeyEvent) -> bool {
    let Some(field) = modal.field_mut() else {
        return false;
    };
    match key.code {
        KeyCode::Backspace => {
            field.pop();
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            field.push(ch)
        }
        _ => return false,
    }
    modal.invalidate_tdata_inspection();
    true
}

fn handle_tdata_modal_key(
    code: KeyCode,
    req_id: u64,
    path: &str,
    passcode: &Redacted<String>,
    editing_passcode: &mut bool,
    inspection: Option<&tdl_engine::TdataInspection>,
    selected_account: &mut usize,
) -> Option<UiCommand> {
    match code {
        KeyCode::Tab | KeyCode::BackTab => {
            *editing_passcode = !*editing_passcode;
            None
        }
        KeyCode::F(2) => {
            let p = (!path.trim().is_empty()).then(|| PathBuf::from(path.trim()));
            Some(UiCommand::InspectTdata {
                req_id,
                path: p,
                passcode: Redacted::new(passcode.as_bytes().to_vec()),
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
                .and_then(|insp| insp.accounts.get(*selected_account))
                .map(|a| a.index);
            Some(UiCommand::ImportTdata {
                req_id,
                path: p,
                passcode: passcode.clone(),
                account_index: acc_idx,
                inspection: inspection.cloned(),
            })
        }
        _ => None,
    }
}
