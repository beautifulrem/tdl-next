use tdl_engine::{AuthSessionInfo, QrStepOutcome, TdataImportOutcome, TdataInspection};
use tdl_protocol::CodeToken;
use zeroize::Zeroize as _;

use super::TuiApp;
use super::types::{AuthModal, Redacted};

impl TuiApp {
    /// Whether a sign-in step is currently awaiting a worker reply.
    pub const fn auth_pending(&self) -> bool {
        self.auth.pending.is_some()
    }

    pub(crate) fn begin_auth_req(&mut self) -> u64 {
        self.auth.sequence = self.auth.sequence.wrapping_add(1).max(1);
        let id = self.auth.sequence;
        self.auth.pending = Some(id);
        id
    }

    fn is_auth_reply_current(&self, req_id: u64) -> bool {
        self.auth.pending == Some(req_id) || (req_id != 0 && self.auth.qr_poll_token == req_id)
    }

    fn settle_auth_req(&mut self, req_id: u64) {
        if self.auth.pending == Some(req_id) {
            self.auth.pending = None;
        }
    }

    pub(super) fn apply_auth_failed(&mut self, req_id: u64, message: String) {
        if !self.is_auth_reply_current(req_id) {
            return;
        }
        self.settle_auth_req(req_id);
        match &mut self.auth.modal {
            Some(AuthModal::CodeInput { code, .. }) => code.zeroize(),
            Some(AuthModal::PasswordInput { password, .. }) => password.zeroize(),
            Some(modal @ AuthModal::TdataImport { .. }) => {
                if let AuthModal::TdataImport { passcode, .. } = modal {
                    passcode.zeroize();
                }
                modal.invalidate_tdata_inspection();
            }
            Some(AuthModal::QrLogin { status, .. }) => {
                *status = "QR sign-in failed — press Enter to retry".to_string();
                self.auth.qr_poll_token = 0;
            }
            _ => {}
        }
        self.set_status(true, &message);
    }

    pub(super) fn apply_auth_code_sent(&mut self, req_id: u64, token: CodeToken) {
        if self.auth.pending != Some(req_id) {
            return;
        }
        self.settle_auth_req(req_id);
        if matches!(self.auth.modal, Some(AuthModal::PhoneInput { .. })) {
            self.auth_input_required(
                AuthModal::CodeInput {
                    token,
                    code: Redacted::new(String::with_capacity(32)),
                },
                "Login code requested; enter code to complete sign-in",
            );
        }
    }

    pub(super) fn apply_auth_password_required(
        &mut self,
        req_id: u64,
        challenge: tdl_engine::TwoFactorChallenge,
    ) {
        if self.auth.pending != Some(req_id) {
            return;
        }
        self.settle_auth_req(req_id);
        if matches!(self.auth.modal, Some(AuthModal::CodeInput { .. })) {
            self.auth_input_required(
                AuthModal::PasswordInput {
                    challenge,
                    password: Redacted::new(String::with_capacity(128)),
                },
                "2FA password required",
            );
        }
    }

    pub(crate) fn clear_auth_modal(&mut self) {
        self.auth.modal = None;
        self.auth.pending = None;
        self.auth.qr_poll_token = 0;
        self.auth.qr_cache = None;
    }

    fn finish_active_auth(&mut self, namespace: &tdl_core::Namespace, status: &str) {
        if *namespace == self.active_namespace {
            self.clear_auth_modal();
            self.chats.dialogs_error = None;
            for d in &mut self.chats.dialogs {
                d.loading_before = None;
            }
        }
        self.set_status(false, status);
    }

    pub(super) fn apply_auth_completed(&mut self, req_id: u64, info: AuthSessionInfo) {
        if !self.is_auth_reply_current(req_id) {
            return;
        }
        self.settle_auth_req(req_id);
        self.finish_active_auth(
            &info.namespace,
            &format!(
                "Authenticated ns '{}' (user {})",
                info.namespace, info.user_id
            ),
        );
    }

    pub(super) fn apply_tdata_inspected(&mut self, req_id: u64, inspection: TdataInspection) {
        if self.auth.pending != Some(req_id) {
            return;
        }
        self.auth.pending = None;
        if let Some(AuthModal::TdataImport {
            inspection: slot,
            selected_account,
            ..
        }) = self.auth.modal.as_mut()
        {
            *slot = Some(inspection);
            *selected_account = 0;
            self.clear_error_status();
        }
    }

    pub(super) fn apply_tdata_imported(&mut self, req_id: u64, outcome: TdataImportOutcome) {
        if !self.is_auth_reply_current(req_id) {
            return;
        }
        self.settle_auth_req(req_id);
        self.finish_active_auth(
            &outcome.session.namespace,
            &format!(
                "Imported tdata account {} into ns '{}'",
                outcome.session.user_id, outcome.session.namespace
            ),
        );
    }

    /// Drives the QR dialog. A token or 2FA step for a closed or superseded dialog is dropped.
    pub(super) fn apply_qr_step(&mut self, req_id: u64, step: QrStepOutcome) {
        match step {
            QrStepOutcome::Success(info) => {
                if !self.is_auth_reply_current(req_id) {
                    return;
                }
                self.settle_auth_req(req_id);
                self.finish_active_auth(
                    &info.namespace,
                    &format!(
                        "QR login succeeded for ns '{}' (user {})",
                        info.namespace, info.user_id
                    ),
                );
            }
            QrStepOutcome::Token {
                login_url,
                expires_unix,
            } => {
                if !self.accept_qr_modal_reply(req_id) {
                    return;
                }
                self.show_help = false;
                self.clear_error_status();
                self.auth.modal = Some(AuthModal::QrLogin {
                    login_url: Redacted::from(login_url),
                    expires_unix,
                    status: "Waiting for scan (press Enter to poll, Esc to cancel)".to_string(),
                });
            }
            QrStepOutcome::PasswordRequired(challenge) => {
                if !self.accept_qr_modal_reply(req_id) {
                    return;
                }
                self.auth.qr_poll_token = 0;
                self.auth.qr_cache = None;
                self.auth_input_required(
                    AuthModal::PasswordInput {
                        challenge,
                        password: Redacted::new(String::with_capacity(128)),
                    },
                    "2FA password required",
                );
            }
        }
    }

    fn accept_qr_modal_reply(&mut self, req_id: u64) -> bool {
        if !self.is_auth_reply_current(req_id) {
            return false;
        }
        self.settle_auth_req(req_id);
        matches!(self.auth.modal, Some(AuthModal::QrLogin { .. }))
    }

    fn clear_error_status(&mut self) {
        if self.status.as_ref().is_some_and(|s| s.is_error) {
            self.status = None;
        }
    }

    /// Shared tail of the code-sent and password-required steps: open the input modal.
    fn auth_input_required(&mut self, modal: AuthModal, message: &str) {
        self.show_help = false;
        self.auth.modal = Some(modal);
        self.set_status(false, message);
    }

    pub(crate) fn ensure_qr_cache(&mut self) {
        let Some(AuthModal::QrLogin { login_url, .. }) = self.auth.modal.as_ref() else {
            return;
        };
        let url = login_url.as_str();
        if url.is_empty() {
            self.auth.qr_cache = None;
            return;
        }
        if self
            .auth
            .qr_cache
            .as_ref()
            .is_none_or(|(u, _)| u.as_str() != url)
        {
            let lines = crate::ui::qr_render_lines(url);
            self.auth.qr_cache = Some((Redacted::new(url.to_string()), lines));
        }
    }

    pub(crate) fn cached_qr_lines(&self) -> &[String] {
        self.auth
            .qr_cache
            .as_ref()
            .map_or(&[], |(_, lines)| lines.as_slice())
    }
}
