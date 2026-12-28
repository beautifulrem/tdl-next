use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use tdl_core::Namespace;
use tdl_engine::{AuthSessionInfo, TdataImportOptions, inspect_tdata};

use super::queries::{load_dialogs, refresh_accounts, refresh_tasks_and_history};
use super::{Ctx, Worker, format_engine_error};
use crate::state::{Redacted, WorkerUpdate};

impl Worker {
    pub(super) fn spawn_login_code_start(&mut self, req_id: u64, phone: String) {
        self.spawn(move |c| async move {
            let namespace = c.ns.clone();
            let upd = match c.engine.login_code_start(&phone).await {
                Ok(token) => WorkerUpdate::AuthCodeSent {
                    namespace,
                    req_id,
                    token,
                },
                Err(err) => auth_failed(
                    &c,
                    req_id,
                    format!("Login code start failed: {}", format_engine_error(&err)),
                ),
            };
            c.send(upd).await;
        });
    }

    pub(super) fn spawn_login_code_complete(
        &mut self,
        req_id: u64,
        token: tdl_protocol::CodeToken,
        code: Redacted<String>,
    ) {
        self.spawn(move |c| async move {
            match c.engine.login_code_complete(&token, &code).await {
                Ok(tdl_engine::LoginStepOutcome::Success(info)) => {
                    signed_in(&c, req_id, info).await
                }
                Ok(tdl_engine::LoginStepOutcome::PasswordRequired(challenge)) => {
                    let namespace = c.ns.clone();
                    c.send(WorkerUpdate::AuthPasswordRequired {
                        namespace,
                        req_id,
                        challenge,
                    })
                    .await;
                }
                Err(err) => c.send(login_failed(&c, req_id, &err)).await,
            }
        });
    }

    pub(super) fn spawn_login_password(
        &mut self,
        req_id: u64,
        challenge: tdl_engine::TwoFactorChallenge,
        password: Redacted<Vec<u8>>,
    ) {
        self.spawn(move |c| async move {
            match c.engine.login_password(&challenge, &password).await {
                Ok(info) => signed_in(&c, req_id, info).await,
                Err(err) => c.send(login_failed(&c, req_id, &err)).await,
            }
        });
    }

    pub(super) fn spawn_qr_step(&mut self, req_id: u64, is_start: bool) {
        let gate = Arc::clone(&self.qr_step);
        self.spawn(move |c| async move {
            // A fresh dialog can open while a dismissed dialog's request
            // is still running. Each accepted request needs its own reply.
            let res = {
                let _step = gate.lock().await;
                c.engine.login_qr_step(&[]).await
            };
            match res {
                Ok(step) => {
                    let succeeded = matches!(step, tdl_engine::QrStepOutcome::Success(_));
                    let namespace = c.ns.clone();
                    c.send(WorkerUpdate::AuthQrStep {
                        namespace,
                        req_id,
                        step,
                    })
                    .await;
                    refresh_accounts(&c).await;
                    if succeeded {
                        load_dialogs(&c).await;
                    }
                }
                Err(err) => {
                    let label = if is_start {
                        "QR login start failed"
                    } else {
                        "QR login step failed"
                    };
                    c.send(auth_failed(
                        &c,
                        req_id,
                        format!("{label}: {}", format_engine_error(&err)),
                    ))
                    .await;
                }
            }
        });
    }

    pub(super) fn spawn_inspect_tdata(
        &mut self,
        req_id: u64,
        path: Option<PathBuf>,
        passcode: Redacted<Vec<u8>>,
    ) {
        self.spawn(move |c| async move {
            match tokio::task::spawn_blocking(move || inspect_tdata(path.as_deref(), &passcode))
                .await
            {
                Ok(Ok(inspection)) => {
                    c.send(WorkerUpdate::TdataInspected {
                        namespace: c.ns.clone(),
                        req_id,
                        inspection,
                    })
                    .await;
                }
                Ok(Err(err)) => {
                    c.send(auth_failed(
                        &c,
                        req_id,
                        format!("tdata inspect failed: {}", format_engine_error(&err)),
                    ))
                    .await;
                }
                Err(err) => {
                    c.send(auth_failed(
                        &c,
                        req_id,
                        format!("tdata inspect task failed: {err}"),
                    ))
                    .await;
                }
            }
        });
    }

    pub(super) async fn import_tdata(
        &mut self,
        req_id: u64,
        path: Option<PathBuf>,
        passcode: Redacted<String>,
        account_index: Option<u32>,
        inspection: Option<tdl_engine::TdataInspection>,
    ) -> ControlFlow<()> {
        let opts = TdataImportOptions {
            desktop_path: path,
            passcode: passcode.into_inner(),
            account_index,
            user_id: None,
            logout_desktop: false,
        };
        let import_res = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return ControlFlow::Break(()),
            res = async {
                match inspection {
                    Some(view) => self.ctx.engine.import_inspected_tdata(opts, view).await,
                    None => self.ctx.engine.import_tdata(opts).await,
                }
            } => res,
        };
        match import_res {
            Ok(out) => {
                let ns = self.ctx.ns.clone();
                let reconnect_err = self.reconnect_namespace(&ns, true).await?.err();
                self.ctx
                    .send(WorkerUpdate::TdataImported {
                        req_id,
                        outcome: out,
                    })
                    .await;
                if let Some(err) = reconnect_err {
                    self.ctx
                        .banner(
                            true,
                            format!("Imported tdata, but session reconnect failed: {err}"),
                        )
                        .await;
                }
                self.spawn(|c| async move {
                    refresh_accounts(&c).await;
                    load_dialogs(&c).await;
                });
            }
            Err(err) => {
                self.ctx
                    .send(auth_failed(
                        &self.ctx,
                        req_id,
                        format!("tdata import failed: {}", format_engine_error(&err)),
                    ))
                    .await;
            }
        }
        ControlFlow::Continue(())
    }

    pub(super) async fn clear_profile(
        &mut self,
        req_id: u64,
        namespace: Namespace,
        revision: tdl_storage::SessionRevision,
    ) -> ControlFlow<()> {
        if namespace != self.ctx.ns {
            self.ctx
                .send(WorkerUpdate::LogoutFailed {
                    namespace,
                    message: "Active namespace changed. Refresh and confirm again.".into(),
                })
                .await;
            return ControlFlow::Continue(());
        }
        // A queued download may not own a transfer lock yet. Check both
        // the queue and the engine's atomic lock outcome before quiescing.
        let result = if self.has_pending_downloads().await {
            Ok(None)
        } else {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return ControlFlow::Break(()),
                result = self.ctx.engine.try_clear_empty_profile_if_current(&revision) => result,
            }
        };
        match result {
            Ok(Some(_)) => {}
            Ok(None) => {
                self.ctx.send(WorkerUpdate::LogoutFailed {
                    namespace,
                    message: "Account busy. Finish or pause any active transfer and retry after any logout completes.".into(),
                }).await;
                return ControlFlow::Continue(());
            }
            Err(err) => {
                // Restored credentials can invalidate the installed backend
                // even when the SQLite revision has not changed.
                self.ctx
                    .send(WorkerUpdate::SessionReopenRequired {
                        namespace,
                        message: format!("Profile cleanup failed: {err}"),
                    })
                    .await;
                return ControlFlow::Continue(());
            }
        }
        self.quiesce().await;
        if self
            .reopen_after_removal(&namespace, "Local profile cleared")
            .await?
        {
            self.ctx
                .send(WorkerUpdate::ProfileCleared { namespace, req_id })
                .await;
            self.refresh_after_removal(true);
        }
        ControlFlow::Continue(())
    }

    pub(super) async fn logout(
        &mut self,
        ns: Option<Namespace>,
        expected: Option<tdl_storage::SessionRevision>,
    ) -> ControlFlow<()> {
        let target_is_active = ns.as_ref().is_none_or(|n| n == &self.ctx.ns);
        if target_is_active {
            self.quiesce().await;
            if self.cancel.is_cancelled() {
                return ControlFlow::Break(());
            }
        }
        let temp = if target_is_active {
            None
        } else if let Some(target) = ns.as_ref() {
            self.build_engine_for(target).await.ok()
        } else {
            None
        };
        let (logout_eng, logout_ns) = match &temp {
            Some((e, _)) => (e, None),
            None => (&self.ctx.engine, ns.as_ref()),
        };
        let logout_res = tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            res = async {
                match &expected {
                    Some(revision) => logout_eng.logout_if_current(logout_ns, revision).await,
                    None => logout_eng.logout(logout_ns).await,
                }
            } => Some(res),
        };
        if let Some((temp_eng, temp_backend)) = temp {
            temp_eng.persist_resolved_peers().await;
            temp_backend.shutdown().await;
        }
        let Some(logout_res) = logout_res else {
            return ControlFlow::Break(());
        };
        match logout_res {
            Ok(summary) => {
                let outcome = if summary.remote_logged_out {
                    "Telegram logout confirmed. Local data removed"
                } else {
                    "Telegram logout unconfirmed. Local data removed"
                };
                // The logout already succeeded. Deliver its typed result
                // independently of whether a replacement backend can open.
                let namespace = summary.namespace.clone();
                self.ctx.send(WorkerUpdate::LoggedOut(summary)).await;
                if !target_is_active || self.reopen_after_removal(&namespace, outcome).await? {
                    self.refresh_after_removal(target_is_active);
                }
            }
            Err(err) => {
                let msg = format!("Logout failed: {}", format_engine_error(&err));
                if target_is_active {
                    self.ctx
                        .send(WorkerUpdate::LogoutFailed {
                            namespace: self.ctx.ns.clone(),
                            message: msg,
                        })
                        .await;
                    self.spawn(|c| async move {
                        refresh_accounts(&c).await;
                        refresh_tasks_and_history(&c).await;
                    });
                } else {
                    self.ctx.banner(true, msg).await;
                    self.spawn(|c| async move { refresh_accounts(&c).await });
                }
            }
        }
        ControlFlow::Continue(())
    }

    async fn reopen_after_removal(
        &mut self,
        ns: &Namespace,
        outcome: &str,
    ) -> ControlFlow<(), bool> {
        if let Err(err) = self.reconnect_namespace(ns, false).await? {
            self.ctx
                .send(WorkerUpdate::SessionReopenRequired {
                    namespace: ns.clone(),
                    message: format!("{outcome}. Session reset failed: {err}"),
                })
                .await;
            return ControlFlow::Continue(false);
        }
        ControlFlow::Continue(true)
    }

    fn refresh_after_removal(&mut self, target_is_active: bool) {
        self.spawn(move |c| async move {
            refresh_accounts(&c).await;
            if target_is_active {
                refresh_tasks_and_history(&c).await;
            }
        });
    }
}

/// Publishes a finished sign-in, then loads the signed-in account's list and chats.
async fn signed_in(c: &Ctx, req_id: u64, info: AuthSessionInfo) {
    c.send(WorkerUpdate::AuthCompleted { req_id, info }).await;
    refresh_accounts(c).await;
    load_dialogs(c).await;
}

fn auth_failed(c: &Ctx, req_id: u64, message: String) -> WorkerUpdate {
    WorkerUpdate::AuthFailed {
        namespace: c.ns.clone(),
        req_id,
        message,
    }
}

fn login_failed(c: &Ctx, req_id: u64, err: &tdl_engine::EngineError) -> WorkerUpdate {
    auth_failed(
        c,
        req_id,
        format!("Login failed: {}", format_engine_error(err)),
    )
}
