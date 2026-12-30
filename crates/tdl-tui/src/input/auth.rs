use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tdl_core::Namespace;

use crate::config::TuiView;
use crate::state::{
    AuthModal, PendingSignIn, PendingSignInWait, Redacted, SignInIntent, TuiApp, UiCommand,
};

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

    /// Brings the Accounts view forward and starts `intent`. If the active namespace is
    /// already signed in, prompts for a new namespace first; if it has a credential-less
    /// saved profile, confirms clearing that profile first.
    pub(super) fn open_sign_in(&mut self, intent: SignInIntent) -> Option<UiCommand> {
        let refresh = self.set_view(TuiView::Accounts);
        if self.block_while_switching() || self.auth.pending_sign_in.is_some() {
            return refresh;
        }
        if self.accounts.error.is_some() {
            self.set_status(
                true,
                "Could not verify accounts. Refresh before signing in.",
            );
            return refresh;
        }
        if self.active_account_authenticated() {
            self.status = None;
            self.auth.error = None;
            self.auth.pending = None;
            self.auth.qr_poll_token = 0;
            self.auth.pending_sign_in = None;
            self.auth.modal = Some(AuthModal::NewNamespace {
                name: String::new(),
                intent,
            });
            return refresh;
        }
        if self.active_account_has_profile_without_credentials() {
            self.status = None;
            self.auth.error = None;
            self.auth.pending = None;
            self.auth.qr_poll_token = 0;
            self.auth.pending_sign_in = None;
            let revision = self.accounts.revisions.get(&self.active_namespace).cloned();
            self.auth.modal = Some(AuthModal::ConfirmLogout {
                namespace: self.active_namespace.clone(),
                revision,
                next_sign_in: Some(intent),
            });
            return refresh;
        }
        self.status = None;
        self.auth.error = None;
        self.auth.pending_sign_in = None;
        self.auth.modal = Some(intent.into_modal());
        if intent == SignInIntent::QrLogin {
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
            self.auth.error = None;
            return None;
        }
        let next_req = self.auth.sequence.wrapping_add(1).max(1);
        let mut set_qr_token = false;
        let mut validation_error: Option<&'static str> = None;
        let cmd = match modal {
            AuthModal::NewNamespace { .. } => return self.submit_new_namespace(key.code),
            AuthModal::ConfirmLogout { .. } => return self.confirm_logout(key.code),
            AuthModal::PhoneInput { phone } => {
                if key.code == KeyCode::Enter {
                    let phone_val = phone.trim().to_string();
                    if phone_val.is_empty() {
                        validation_error = Some("Enter a phone number.");
                        None
                    } else {
                        Some(UiCommand::LoginCodeStart {
                            req_id: next_req,
                            phone: phone_val,
                        })
                    }
                } else {
                    None
                }
            }
            AuthModal::CodeInput { token, code } => {
                if key.code == KeyCode::Enter {
                    let code_val = Redacted::new(code.trim().to_string());
                    if code_val.is_empty() {
                        validation_error = Some("Enter the login code.");
                        None
                    } else {
                        Some(UiCommand::LoginCodeComplete {
                            req_id: next_req,
                            token: token.clone(),
                            code: code_val,
                        })
                    }
                } else {
                    None
                }
            }
            AuthModal::PasswordInput {
                challenge,
                password,
            } => {
                if key.code == KeyCode::Enter {
                    if password.is_empty() {
                        validation_error = Some("Enter your 2FA password.");
                        None
                    } else {
                        Some(UiCommand::LoginPassword {
                            req_id: next_req,
                            challenge: challenge.clone(),
                            password: Redacted::new(password.as_bytes().to_vec()),
                        })
                    }
                } else {
                    None
                }
            }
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
        if let Some(msg) = validation_error {
            self.set_auth_error(msg);
            return None;
        }
        if let Some(req_id) = cmd.as_ref().and_then(UiCommand::auth_req_id) {
            self.auth.error = None;
            self.auth.sequence = req_id;
            self.auth.pending = Some(req_id);
            if set_qr_token {
                self.auth.qr_poll_token = req_id;
            }
        }
        cmd
    }

    fn submit_new_namespace(&mut self, code: KeyCode) -> Option<UiCommand> {
        if code != KeyCode::Enter {
            return None;
        }
        let Some(AuthModal::NewNamespace { name, intent }) = self.auth.modal.as_ref() else {
            return None;
        };
        let intent = *intent;
        let ns = match Namespace::new(name.trim()) {
            Ok(ns) => ns,
            Err(err) => {
                self.set_auth_error(&err.to_string());
                return None;
            }
        };
        if self
            .accounts
            .entries
            .iter()
            .any(|a| a.namespace == ns && a.authenticated)
        {
            self.set_auth_error(&format!(
                "Namespace '{ns}' is already signed in. Choose another name."
            ));
            return None;
        }
        self.begin_switch(&ns);
        self.auth.pending_sign_in = Some(PendingSignIn {
            namespace: ns.clone(),
            intent,
            wait_for: PendingSignInWait::SessionOpened,
        });
        Some(UiCommand::OpenForSignIn(ns))
    }

    fn confirm_logout(&mut self, code: KeyCode) -> Option<UiCommand> {
        let AuthModal::ConfirmLogout {
            namespace,
            revision,
            next_sign_in,
        } = self.auth.modal.take()?
        else {
            return None;
        };
        if !matches!(code, KeyCode::Char('y' | 'Y')) {
            self.auth.pending_sign_in = None;
            return None;
        }
        // Recovery removes local data. Require the exact, still-unavailable
        // profile the user saw, and never turn a store error into a logout.
        if let Some(intent) = next_sign_in {
            let Some(revision) = revision.filter(|r| {
                namespace == self.active_namespace
                    && self.accounts.revisions.get(&namespace) == Some(r)
                    && self.accounts.error.is_none()
                    && self.active_account_has_profile_without_credentials()
            }) else {
                self.set_status(
                    true,
                    "Could not verify this profile. Refresh and confirm again.",
                );
                return Some(UiCommand::RefreshAll);
            };
            let req_id = self.next_auth_id();
            self.auth.pending_sign_in = Some(PendingSignIn {
                namespace: namespace.clone(),
                intent,
                wait_for: PendingSignInWait::ProfileCleared(req_id),
            });
            return Some(UiCommand::ClearProfile {
                req_id,
                namespace,
                revision,
            });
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
            KeyCode::Char('c') => self.open_sign_in(SignInIntent::PhoneInput),
            KeyCode::Char('Q') => self.open_sign_in(SignInIntent::QrLogin),
            KeyCode::Char('i') => self.open_sign_in(SignInIntent::TdataImport),
            KeyCode::Char('L') if self.active_view == TuiView::Accounts => {
                if self.block_while_switching() || self.auth.pending_sign_in.is_some() {
                    return None;
                }
                let ns = self
                    .filtered_accounts()
                    .get(self.accounts.selected)
                    .map(|a| a.namespace.clone())?;
                self.status = None;
                self.auth.error = None;
                let revision = self.accounts.revisions.get(&ns).cloned();
                if revision.is_none() && ns != self.active_namespace {
                    self.set_status(true, "Refresh accounts before logging out");
                    return Some(UiCommand::RefreshAll);
                }
                self.auth.modal = Some(AuthModal::ConfirmLogout {
                    namespace: ns,
                    revision,
                    next_sign_in: None,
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
