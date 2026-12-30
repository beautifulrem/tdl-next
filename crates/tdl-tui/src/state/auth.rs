use tdl_engine::{AuthSessionInfo, QrStepOutcome, TdataImportOutcome, TdataInspection};
use tdl_protocol::CodeToken;
use zeroize::Zeroize as _;

use super::TuiApp;
use super::types::{AuthModal, Redacted, SignInIntent, UiCommand};

impl TuiApp {
    /// Whether a sign-in step is currently awaiting a worker reply.
    pub const fn auth_pending(&self) -> bool {
        self.auth.pending.is_some()
    }

    pub(crate) fn next_auth_id(&mut self) -> u64 {
        self.auth.sequence = self.auth.sequence.wrapping_add(1).max(1);
        self.auth.sequence
    }

    pub(crate) fn begin_auth_req(&mut self) -> u64 {
        let id = self.next_auth_id();
        self.auth.pending = Some(id);
        id
    }

    fn take_pending_auth(&mut self, req_id: u64) -> bool {
        self.auth.pending.take_if(|id| *id == req_id).is_some()
    }

    fn accept_auth_reply(&mut self, req_id: u64) -> bool {
        self.take_pending_auth(req_id) || (req_id != 0 && self.auth.qr_poll_token == req_id)
    }

    pub(crate) fn set_auth_error(&mut self, message: &str) {
        self.auth.error = Some(crate::text::sanitize_single_line(message));
    }

    pub(super) fn apply_auth_failed(&mut self, req_id: u64, message: String) {
        if !self.accept_auth_reply(req_id) {
            return;
        }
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
        self.set_auth_error(&message);
    }

    pub(super) fn apply_auth_code_sent(&mut self, req_id: u64, token: CodeToken) {
        if self.take_pending_auth(req_id)
            && matches!(self.auth.modal, Some(AuthModal::PhoneInput { .. }))
        {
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
        if self.take_pending_auth(req_id)
            && matches!(self.auth.modal, Some(AuthModal::CodeInput { .. }))
        {
            self.prompt_for_password(challenge);
        }
    }

    fn prompt_for_password(&mut self, challenge: tdl_engine::TwoFactorChallenge) {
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

    pub(crate) fn clear_auth_modal(&mut self) {
        self.auth.modal = None;
        self.auth.pending = None;
        self.auth.qr_poll_token = 0;
        self.auth.qr_cache = None;
        self.auth.pending_sign_in = None;
        self.auth.queued_command = None;
        self.auth.error = None;
    }

    /// Opens a deferred sign-in modal after a namespace switch or logout completes, queuing
    /// `UiCommand::LoginQrStart` when the intent is QR login.
    pub(crate) fn open_deferred_sign_in(&mut self, intent: SignInIntent) {
        self.show_help = false;
        self.status = None;
        self.auth.error = None;
        self.auth.modal = Some(intent.into_modal());
        if intent == SignInIntent::QrLogin {
            let req_id = self.begin_auth_req();
            self.auth.qr_poll_token = req_id;
            self.auth.queued_command = Some(UiCommand::LoginQrStart { req_id });
        } else {
            self.auth.pending = None;
            self.auth.qr_poll_token = 0;
            self.auth.queued_command = None;
        }
    }

    /// Takes a follow-up auth command queued by a worker update so the event loop can dispatch it.
    pub(crate) fn take_pending_auth_command(&mut self) -> Option<UiCommand> {
        self.auth.queued_command.take()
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
        if !self.accept_auth_reply(req_id) {
            return;
        }
        self.finish_active_auth(
            &info.namespace,
            &format!(
                "Authenticated ns '{}' (user {})",
                info.namespace, info.user_id
            ),
        );
    }

    pub(super) fn apply_tdata_inspected(&mut self, req_id: u64, inspection: TdataInspection) {
        if self.take_pending_auth(req_id)
            && let Some(AuthModal::TdataImport {
                inspection: slot,
                selected_account,
                ..
            }) = self.auth.modal.as_mut()
        {
            *slot = Some(inspection);
            *selected_account = 0;
            self.auth.error = None;
        }
    }

    pub(super) fn apply_tdata_imported(&mut self, req_id: u64, outcome: TdataImportOutcome) {
        if !self.accept_auth_reply(req_id) {
            return;
        }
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
        if !self.accept_auth_reply(req_id) {
            return;
        }
        match step {
            QrStepOutcome::Success(info) => {
                self.finish_active_auth(
                    &info.namespace,
                    &format!(
                        "QR login succeeded for ns '{}' (user {})",
                        info.namespace, info.user_id
                    ),
                );
            }
            _ if !matches!(self.auth.modal, Some(AuthModal::QrLogin { .. })) => {}
            QrStepOutcome::Token {
                login_url,
                expires_unix,
            } => {
                self.show_help = false;
                self.auth.error = None;
                self.auth.modal = Some(AuthModal::QrLogin {
                    login_url: Redacted::from(login_url),
                    expires_unix,
                    status: "Waiting for scan (press Enter to poll, Esc to cancel)".to_string(),
                });
            }
            QrStepOutcome::PasswordRequired(challenge) => self.prompt_for_password(challenge),
        }
    }

    /// Shared tail of the code-sent and password-required steps: open the input modal.
    fn auth_input_required(&mut self, modal: AuthModal, message: &str) {
        self.show_help = false;
        self.auth.error = None;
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
