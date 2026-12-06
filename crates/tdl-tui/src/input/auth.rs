use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::Zeroizing;

use crate::config::TuiView;
use crate::state::{AuthModal, TuiApp, UiCommand};

impl TuiApp {
    /// Brings the Accounts view forward and opens `modal` there, unless the active account is
    /// already signed in. `start` is the command that kicks the flow off, if it needs one.
    pub(super) fn open_sign_in(
        &mut self,
        modal: AuthModal,
        start: Option<UiCommand>,
    ) -> Option<UiCommand> {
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

    pub(super) fn handle_auth_modal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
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
                KeyCode::Char('y' | 'Y') => {
                    let ns = namespace.clone();
                    self.auth_modal = None;
                    Some(UiCommand::Logout(Some(ns)))
                }
                _ => {
                    self.auth_modal = None;
                    None
                }
            },
            AuthModal::PhoneInput { phone } => (key.code == KeyCode::Enter).then(|| {
                let phone_val = phone.trim().to_string();
                (!phone_val.is_empty()).then_some(UiCommand::LoginCodeStart { phone: phone_val })
            })?,
            AuthModal::CodeInput { token, code } => (key.code == KeyCode::Enter).then(|| {
                let code_val = Zeroizing::new(code.trim().to_string());
                (!code_val.is_empty()).then_some(UiCommand::LoginCodeComplete {
                    token: token.clone(),
                    code: code_val,
                })
            })?,
            AuthModal::PasswordInput {
                challenge,
                password,
            } => (key.code == KeyCode::Enter && !password.is_empty()).then(|| {
                UiCommand::LoginPassword {
                    challenge: challenge.clone(),
                    password: Zeroizing::new(password.as_bytes().to_vec()),
                }
            }),
            AuthModal::QrLogin {
                login_url, status, ..
            } => (key.code == KeyCode::Enter).then(|| {
                if login_url.is_empty() {
                    *status = "Starting QR login…".to_string();
                    UiCommand::LoginQrStart
                } else {
                    *status = "Polling QR login status…".to_string();
                    UiCommand::LoginQrStep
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
                path,
                passcode,
                editing_passcode,
                inspection.as_ref(),
                selected_account,
            ),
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

fn handle_tdata_modal_key(
    code: KeyCode,
    path: &str,
    passcode: &Zeroizing<String>,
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
                .and_then(|insp| insp.accounts.get(*selected_account))
                .map(|a| a.index);
            Some(UiCommand::ImportTdata {
                path: p,
                passcode: Zeroizing::new(passcode.as_bytes().to_vec()),
                account_index: acc_idx,
            })
        }
        _ => None,
    }
}
