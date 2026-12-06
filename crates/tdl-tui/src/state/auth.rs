use tdl_engine::{AuthSessionInfo, QrStepOutcome, TdataImportOutcome, TdataInspection};
use tdl_protocol::CodeToken;
use zeroize::{Zeroize as _, Zeroizing};

use super::TuiApp;
use super::types::AuthModal;
use crate::text::sanitize_single_line;

impl TuiApp {
    pub(super) fn apply_auth_failed(&mut self, message: String) {
        if !self.auth_pending
            && (self.auth_step_abandoned || self.qr_step_abandoned || self.tdata_step_abandoned)
        {
            self.auth_step_abandoned = false;
            self.qr_step_abandoned = false;
            self.tdata_step_abandoned = false;
            return;
        }
        self.auth_pending = false;
        match &mut self.auth_modal {
            Some(AuthModal::CodeInput { code, .. }) => code.zeroize(),
            Some(AuthModal::PasswordInput { password, .. }) => password.zeroize(),
            Some(AuthModal::QrLogin { status, .. }) => {
                *status = sanitize_single_line(&message);
            }
            _ => {}
        }
        self.set_status(true, &message);
    }

    pub(super) fn apply_auth_code_sent(&mut self, token: CodeToken) {
        if self.auth_step_abandoned {
            self.auth_step_abandoned = false;
            return;
        }
        if self.awaiting_step_from_phone() {
            self.auth_input_required(
                AuthModal::CodeInput {
                    token,
                    code: Zeroizing::new(String::with_capacity(32)),
                },
                "Login code requested; enter code to complete sign-in",
            );
        }
    }

    pub(super) fn apply_auth_password_required(
        &mut self,
        challenge: tdl_engine::TwoFactorChallenge,
    ) {
        if self.auth_step_abandoned {
            self.auth_step_abandoned = false;
            return;
        }
        if self.awaiting_step_from_code() {
            self.auth_input_required(
                AuthModal::PasswordInput {
                    challenge,
                    password: Zeroizing::new(String::with_capacity(128)),
                },
                "2FA password required",
            );
        }
    }

    pub(super) fn apply_auth_completed(&mut self, info: AuthSessionInfo) {
        if info.namespace == self.active_namespace {
            self.auth_pending = false;
            self.auth_step_abandoned = false;
            self.auth_modal = None;
            self.dialogs_error = None;
        }
        self.set_status(
            false,
            &format!(
                "Authenticated ns '{}' (user {})",
                info.namespace, info.user_id
            ),
        );
    }

    pub(super) fn apply_tdata_inspected(&mut self, inspection: TdataInspection) {
        if self.tdata_step_abandoned {
            self.tdata_step_abandoned = false;
            return;
        }
        self.auth_pending = false;
        if let Some(AuthModal::TdataImport {
            inspection: slot,
            selected_account,
            ..
        }) = self.auth_modal.as_mut()
        {
            *slot = Some(inspection);
            *selected_account = 0;
        }
    }

    pub(super) fn apply_tdata_imported(&mut self, outcome: TdataImportOutcome) {
        if outcome.session.namespace == self.active_namespace {
            self.auth_pending = false;
            self.tdata_step_abandoned = false;
            self.auth_modal = None;
        }
        self.set_status(
            false,
            &format!(
                "Imported tdata account {} into ns '{}'",
                outcome.session.user_id, outcome.session.namespace
            ),
        );
    }

    /// Drives the QR dialog. A token or 2FA step for a dialog the user closed is dropped.
    pub(super) fn apply_qr_step(&mut self, step: QrStepOutcome) {
        if self.qr_step_abandoned
            && matches!(
                step,
                QrStepOutcome::Token { .. } | QrStepOutcome::PasswordRequired(_)
            )
        {
            self.qr_step_abandoned = false;
            return;
        }
        self.auth_pending = false;
        self.qr_step_abandoned = false;
        let qr_open = matches!(self.auth_modal, Some(AuthModal::QrLogin { .. }));
        match step {
            QrStepOutcome::Token { .. } | QrStepOutcome::PasswordRequired(_) if !qr_open => {}
            QrStepOutcome::Token {
                login_url,
                expires_unix,
                ..
            } => {
                self.show_help = false;
                self.auth_modal = Some(AuthModal::QrLogin {
                    login_url,
                    expires_unix,
                    status: "Waiting for scan (press Enter to poll, Esc to cancel)".to_string(),
                });
            }
            QrStepOutcome::PasswordRequired(challenge) => {
                self.show_help = false;
                self.auth_modal = Some(AuthModal::PasswordInput {
                    challenge,
                    password: Zeroizing::new(String::with_capacity(128)),
                });
            }
            QrStepOutcome::Success(info) => {
                self.auth_modal = None;
                self.dialogs_error = None;
                self.set_status(
                    false,
                    &format!(
                        "QR login succeeded for ns '{}' (user {})",
                        info.namespace, info.user_id
                    ),
                );
            }
        }
    }

    /// The phone dialog sent its number and waits for the code step. A step that answers a
    /// dialog the user closed (or reopened since) must not bring a dialog back.
    fn awaiting_step_from_phone(&self) -> bool {
        self.auth_pending && matches!(self.auth_modal, Some(AuthModal::PhoneInput { .. }))
    }

    /// The code dialog sent its code and waits for the next step.
    fn awaiting_step_from_code(&self) -> bool {
        self.auth_pending && matches!(self.auth_modal, Some(AuthModal::CodeInput { .. }))
    }

    /// Shared tail of the code-sent and password-required steps: open the input modal.
    fn auth_input_required(&mut self, modal: AuthModal, message: &str) {
        self.auth_pending = false;
        self.show_help = false;
        self.auth_modal = Some(modal);
        self.set_status(false, message);
    }

    pub(crate) fn ensure_qr_lines(&mut self, login_url: &str) {
        if login_url.is_empty() {
            self.qr_cache = None;
            return;
        }
        if self.qr_cache.as_ref().is_none_or(|(u, _)| u != login_url) {
            let lines = crate::ui::qr_render_lines(login_url);
            self.qr_cache = Some((login_url.to_string(), lines));
        }
    }

    pub(crate) fn cached_qr_lines(&self) -> &[String] {
        self.qr_cache
            .as_ref()
            .map_or(&[], |(_, lines)| lines.as_slice())
    }
}
