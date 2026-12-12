use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tdl_core::Namespace;
use tdl_engine::{AuthSessionInfo, TdataImportOptions, inspect_tdata};

use super::queries::{InFlightReset, load_dialogs, refresh_accounts, refresh_tasks_and_history};
use super::{Ctx, Worker};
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
                Err(err) => auth_failed(&c, req_id, format!("Login code start failed: {err}")),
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

    pub(super) fn spawn_qr_step(&mut self, req_id: u64, is_start: bool, background: bool) {
        let poll_guard = if background {
            match self.qr_poll_in_flight.compare_exchange(
                false,
                true,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => Some(InFlightReset(Arc::clone(&self.qr_poll_in_flight))),
                Err(_) => return,
            }
        } else {
            None
        };
        self.spawn(move |c| async move {
            let poll_guard = poll_guard;
            let res = c.engine.login_qr_step(&[]).await;
            // Release poll gate before follow-up account/dialog refreshes run.
            drop(poll_guard);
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
                    c.send(auth_failed(&c, req_id, format!("{label}: {err}")))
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
                        format!("tdata inspect failed: {err}"),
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
                let reconnect_err = match self.reconnect_namespace(&ns, true).await {
                    ControlFlow::Break(()) => return ControlFlow::Break(()),
                    ControlFlow::Continue(res) => res.err(),
                };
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
                        format!("tdata import failed: {err}"),
                    ))
                    .await;
            }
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
                let reconnect_err = if target_is_active {
                    let cur_ns = self.ctx.ns.clone();
                    match self.reconnect_namespace(&cur_ns, false).await {
                        ControlFlow::Break(()) => return ControlFlow::Break(()),
                        ControlFlow::Continue(res) => res.err(),
                    }
                } else {
                    None
                };
                self.ctx.send(WorkerUpdate::LoggedOut(summary)).await;
                if let Some(err) = reconnect_err {
                    self.ctx
                        .banner(true, format!("Logged out, but session reset failed: {err}"))
                        .await;
                }
                self.spawn(move |c| async move {
                    refresh_accounts(&c).await;
                    if target_is_active {
                        refresh_tasks_and_history(&c).await;
                    }
                });
            }
            Err(err) => {
                if target_is_active {
                    self.ctx
                        .send(WorkerUpdate::LogoutFailed {
                            namespace: self.ctx.ns.clone(),
                            message: format!("Logout failed: {err}"),
                        })
                        .await;
                    self.spawn(|c| async move {
                        refresh_accounts(&c).await;
                        refresh_tasks_and_history(&c).await;
                    });
                } else {
                    self.ctx.banner(true, format!("Logout failed: {err}")).await;
                    self.spawn(|c| async move { refresh_accounts(&c).await });
                }
            }
        }
        ControlFlow::Continue(())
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
    let message = match err {
        tdl_engine::EngineError::AuthError(inner) => format!("Login failed: {inner}"),
        other => format!("Login failed: {other}"),
    };
    auth_failed(c, req_id, message)
}
