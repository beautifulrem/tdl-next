use tdl_core::Namespace;
use tdl_protocol::{
    CodeToken, DialogSummary, ForumTopicSummary, HistoryQuery, MessageSummary, PeerRefData,
    ProtocolError,
};
use tdl_storage::RecoverReport;

use super::EngineHandle;
use crate::CancelToken;
use crate::error::EngineError;
use crate::services::account::{AccountSummary, LogoutSummary, Removal};
use crate::services::auth::{
    AuthSessionInfo, LoginStepOutcome, QrStepOutcome, TdataImportOptions, TdataImportOutcome,
    TdataInspection, TwoFactorChallenge,
};
use crate::services::backup::{BackupOptions, BackupSummary, RecoverOptions};
use crate::services::chat::{
    ChatDialogRecord, ChatExportOptions, ChatExportSummary, ChatUsersOptions, ChatUsersSummary,
};
use crate::services::dl::{DownloadOptions, DownloadPreviewItem, DownloadSummary, ServeSession};
use crate::services::doctor::DoctorReport;
use crate::services::forward::{ForwardOptions, ForwardSummary};
use crate::services::up::{UploadOptions, UploadPreviewItem, UploadSummary};
use crate::services::{chat_allowed, ensure_chat_allowed};

impl EngineHandle {
    pub(crate) fn weak_inner(&self) -> std::sync::Weak<super::EngineInner> {
        std::sync::Arc::downgrade(&self.inner)
    }

    /// Link a request to engine shutdown even if its caller created a separate token.
    /// Let the service finish its cancellation path, including pending delivery receipts.
    pub(super) async fn run_service<T, F: Future<Output = Result<T, EngineError>>>(
        &self,
        caller: &CancelToken,
        start: impl FnOnce(CancelToken) -> F,
    ) -> Result<T, EngineError> {
        let cancel = self.cancel_token();
        if cancel.is_cancelled() || caller.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let _cancel_on_drop = cancel.drop_guard_ref();
        let service = start(cancel.clone());
        tokio::pin!(service);
        tokio::select! {
            biased;
            () = caller.cancelled() => {
                cancel.cancel();
                service.await
            }
            result = &mut service => result,
        }
    }

    /// Executes the headless `dl` pipeline (URLs, JSON exports, `--group`, filters, templates,
    /// `--rewrite-ext`, post-rewrite `--skip-same`, `--continue`/`--restart`, takeout).
    pub async fn submit_download(
        &self,
        opts: DownloadOptions,
        cancel: CancelToken,
    ) -> Result<DownloadSummary, EngineError> {
        let mut summary = DownloadSummary::default();
        self.submit_download_into(opts, cancel, &mut summary)
            .await?;
        Ok(summary)
    }

    /// Like [`Self::submit_download`], but `summary` keeps the finished items if the batch
    /// fails or this future is dropped.
    pub async fn submit_download_into(
        &self,
        opts: DownloadOptions,
        cancel: CancelToken,
        summary: &mut DownloadSummary,
    ) -> Result<(), EngineError> {
        *summary = DownloadSummary::default();
        self.run_service(&cancel, |cancel| async move {
            let _locks = self
                .acquire_transfer_locks(&opts.namespace, &cancel)
                .await?;
            crate::services::dl::submit_download(self, opts, cancel, None, summary).await
        })
        .await
    }

    /// Resolves messages and checks destinations without starting or resetting transfers.
    /// Runs the same planning pipeline as [`Self::submit_download`] but holds no transfer
    /// lock and never starts transfers, resets retries, or creates destination files
    /// (metadata reads may affect caches).
    pub async fn preview_download(
        &self,
        opts: DownloadOptions,
        cancel: CancelToken,
    ) -> Result<(Vec<DownloadPreviewItem>, DownloadSummary), EngineError> {
        self.run_service(&cancel, |cancel| async move {
            self.validate_transfer_namespace(&opts.namespace)?;
            self.ensure_current_session().await?;
            let mut items = Vec::new();
            let mut summary = DownloadSummary::default();
            crate::services::dl::submit_download(
                self,
                opts,
                cancel,
                Some(&mut items),
                &mut summary,
            )
            .await?;
            self.ensure_current_session().await?;
            Ok((items, summary))
        })
        .await
    }

    /// Resolves `dl` sources into a [`ServeSession`], retaining any active [`crate::TakeoutLease`] for `tdl-serve`.
    pub async fn prepare_serve_session(
        &self,
        sources: &[String],
        takeout: bool,
        cancel: &CancelToken,
    ) -> Result<ServeSession, EngineError> {
        self.run_service(cancel, |cancel| async move {
            crate::services::dl::prepare_serve_session(self, sources, takeout, &cancel).await
        })
        .await
    }

    /// Executes the headless `up` pipeline (directory walk, `.thumb` pairing/validation, MP4 metadata,
    /// `--chat`/`--topic`/`--caption`, `--group` albums <= 10, idempotency, post-confirm `--rm`).
    pub async fn submit_upload(
        &self,
        opts: UploadOptions,
        cancel: CancelToken,
    ) -> Result<UploadSummary, EngineError> {
        let mut summary = UploadSummary::default();
        self.submit_upload_into(opts, cancel, &mut summary).await?;
        Ok(summary)
    }

    /// Like [`Self::submit_upload`], but `summary` keeps what was sent if the run fails
    /// or this future is dropped.
    pub async fn submit_upload_into(
        &self,
        opts: UploadOptions,
        cancel: CancelToken,
        summary: &mut UploadSummary,
    ) -> Result<(), EngineError> {
        *summary = UploadSummary::default();
        self.run_service(&cancel, |cancel| async move {
            let _locks = self
                .acquire_transfer_locks(&opts.namespace, &cancel)
                .await?;
            crate::services::up::submit_upload(self, opts, cancel, None, summary).await
        })
        .await
    }

    /// Resolves batches and checks idempotency without uploading, sending, or removing
    /// files. Runs the same planning pipeline as [`Self::submit_upload`] but holds no
    /// transfer or idempotency locks and performs no recovery or removal work.
    pub async fn preview_upload(
        &self,
        opts: UploadOptions,
        cancel: CancelToken,
    ) -> Result<(Vec<UploadPreviewItem>, UploadSummary), EngineError> {
        self.run_service(&cancel, |cancel| async move {
            self.validate_transfer_namespace(&opts.namespace)?;
            self.ensure_current_session().await?;
            let mut items = Vec::new();
            let mut summary = UploadSummary::default();
            crate::services::up::submit_upload(self, opts, cancel, Some(&mut items), &mut summary)
                .await?;
            self.ensure_current_session().await?;
            Ok((items, summary))
        })
        .await
    }

    /// Executes the headless `forward` pipeline (`direct` -> `clone` fallback, `--edit`, `--dry-run`,
    /// `--single`, `--desc`, `thread=0` guard, engine-scoped staging with RAII cleanup).
    pub async fn submit_forward(
        &self,
        opts: ForwardOptions,
        cancel: CancelToken,
    ) -> Result<ForwardSummary, EngineError> {
        let mut summary = ForwardSummary::default();
        self.submit_forward_into(opts, cancel, &mut summary).await?;
        Ok(summary)
    }

    /// Like [`Self::submit_forward`], but `summary` keeps what was sent if the batch fails
    /// or this future is dropped.
    pub async fn submit_forward_into(
        &self,
        opts: ForwardOptions,
        cancel: CancelToken,
        summary: &mut ForwardSummary,
    ) -> Result<(), EngineError> {
        *summary = ForwardSummary::default();
        self.run_service(&cancel, |cancel| async move {
            if opts.dry_run {
                self.validate_transfer_namespace(&opts.namespace)?;
                self.ensure_current_session().await?;
                crate::services::forward::submit_forward(self, opts, cancel, summary).await?;
                return self.ensure_current_session().await;
            }
            let _locks = self
                .acquire_transfer_locks(&opts.namespace, &cancel)
                .await?;
            crate::services::forward::submit_forward(self, opts, cancel, summary).await
        })
        .await
    }

    async fn chat_query<T, F: Future<Output = Result<T, ProtocolError>>>(
        &self,
        cancel: &CancelToken,
        op: impl Fn() -> F,
    ) -> Result<T, EngineError> {
        self.run_service(cancel, |cancel| async move {
            // A different process may replace the account during a flood wait.
            // Check after each wait and only retry errors from the protocol.
            let result = crate::services::retry_rpc(self, None, &cancel, || async {
                if let Err(err) = self.ensure_current_session().await {
                    return Ok(Err(err));
                }
                op().await.map(Ok)
            })
            .await??;
            self.ensure_current_session().await?;
            Ok(result)
        })
        .await
    }

    /// Lists dialogs without eagerly fetching each forum's topics.
    pub async fn list_dialogs(
        &self,
        cancel: &CancelToken,
    ) -> Result<Vec<DialogSummary>, EngineError> {
        let dialogs = self
            .chat_query(cancel, || self.backend().list_dialogs())
            .await?;
        Ok(dialogs
            .into_iter()
            .filter(|d| chat_allowed(self, d.peer.kind, d.peer.id))
            .collect())
    }

    /// Fetches the topics for one open forum.
    pub async fn list_forum_topics(
        &self,
        peer: &PeerRefData,
        cancel: &CancelToken,
    ) -> Result<Vec<ForumTopicSummary>, EngineError> {
        ensure_chat_allowed(self, peer)?;
        self.chat_query(cancel, || self.backend().list_forum_topics(peer))
            .await
    }

    /// Fetches a page of message history with shared DC flood handling.
    pub async fn get_history(
        &self,
        peer: &PeerRefData,
        query: HistoryQuery,
        cancel: &CancelToken,
    ) -> Result<Vec<MessageSummary>, EngineError> {
        ensure_chat_allowed(self, peer)?;
        self.chat_query(cancel, || self.backend().get_history(peer, query))
            .await
    }

    /// Lists accessible dialogs and fetches topics only for the selected forums.
    pub async fn list_chats(
        &self,
        name: Option<&str>,
        max: Option<usize>,
        cancel: &CancelToken,
    ) -> Result<Vec<ChatDialogRecord>, EngineError> {
        self.run_service(cancel, |cancel| async move {
            self.ensure_current_session().await?;
            let chats = crate::services::chat::list_chats(self, name, max, &cancel).await?;
            self.ensure_current_session().await?;
            Ok(chats)
        })
        .await
    }

    /// Streams chat history/replies to an atomic JSON export (`time`/`id`/`last`, `--topic`/`--reply`,
    /// `--with-content`, `--raw`, `--all`, short-batch pagination).
    pub async fn export_chat(
        &self,
        opts: ChatExportOptions,
        cancel: CancelToken,
    ) -> Result<ChatExportSummary, EngineError> {
        self.run_service(&cancel, |cancel| async move {
            let _locks = self
                .acquire_transfer_locks(&self.config().app.namespace, &cancel)
                .await?;
            crate::services::chat::export_chat(self, opts, &cancel).await
        })
        .await
    }

    /// Exports chat/channel participant buckets (`users`, `admins`, `kicked`, `banned`, `bots`),
    /// skipping individual `CHAT_ADMIN_REQUIRED` buckets without failing the export.
    pub async fn export_users(
        &self,
        opts: ChatUsersOptions,
        cancel: CancelToken,
    ) -> Result<ChatUsersSummary, EngineError> {
        self.run_service(&cancel, |cancel| async move {
            let _locks = self
                .acquire_transfer_locks(&self.config().app.namespace, &cancel)
                .await?;
            crate::services::chat::export_users(self, opts, &cancel).await
        })
        .await
    }

    /// Returns the NTP clock offset in milliseconds measured at startup, if configured.
    pub fn ntp_offset_ms(&self) -> Option<i64> {
        self.inner.ntp_offset_ms
    }

    /// Refuses login/import when the active namespace is already signed in.
    pub async fn ensure_namespace_not_signed_in(&self) -> Result<(), EngineError> {
        self.ensure_running()?;
        crate::services::auth::ensure_namespace_not_signed_in(self).await
    }

    /// Starts phone/SMS code login (`auth.sendCode`, handling `PHONE_MIGRATE_X`).
    pub async fn login_code_start(&self, phone: &str) -> Result<CodeToken, EngineError> {
        self.ensure_running()?;
        crate::services::auth::login_code_start(self, phone).await
    }

    /// Completes phone/SMS code sign-in (`auth.signIn`), persisting on success or returning
    /// a [`TwoFactorChallenge`] when `SESSION_PASSWORD_NEEDED` is signaled.
    pub async fn login_code_complete(
        &self,
        token: &CodeToken,
        code: &str,
    ) -> Result<LoginStepOutcome, EngineError> {
        self.ensure_running()?;
        crate::services::auth::login_code_complete(self, token, code).await
    }

    /// Completes 2FA SRP password verification (`auth.checkPassword`) and persists the session.
    pub async fn login_password(
        &self,
        challenge: &TwoFactorChallenge,
        password: &[u8],
    ) -> Result<AuthSessionInfo, EngineError> {
        self.ensure_running()?;
        crate::services::auth::login_password(self, challenge, password).await
    }

    /// Starts or polls QR login (`auth.exportLoginToken` / `auth.importLoginToken`), persisting on success.
    pub async fn login_qr_step(&self, except_ids: &[i64]) -> Result<QrStepOutcome, EngineError> {
        self.ensure_running()?;
        crate::services::auth::login_qr_step(self, except_ids).await
    }

    /// Auto-discovers or opens `opts.desktop_path` and imports the selected `tdata` account.
    pub async fn import_tdata(
        &self,
        opts: TdataImportOptions,
    ) -> Result<TdataImportOutcome, EngineError> {
        self.ensure_running()?;
        crate::services::auth::import_tdata(self, opts, None).await
    }

    /// Import only a Desktop account from the inspected directory with the
    /// same user, account slot and file key the user was shown.
    pub async fn import_inspected_tdata(
        &self,
        opts: TdataImportOptions,
        inspection: TdataInspection,
    ) -> Result<TdataImportOutcome, EngineError> {
        self.ensure_running()?;
        crate::services::auth::import_tdata(self, opts, Some(inspection)).await
    }

    /// Lists authenticated account namespaces (joined with `SecretStore`).
    pub async fn list_accounts(&self) -> Result<Vec<AccountSummary>, EngineError> {
        let (accounts, warnings) = self.list_accounts_with_warnings().await?;
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        Ok(accounts)
    }

    /// Includes diagnostics for profiles omitted because a store could not be opened.
    pub async fn list_accounts_with_warnings(
        &self,
    ) -> Result<(Vec<AccountSummary>, Vec<String>), EngineError> {
        crate::list_local_accounts(self.storage(), self.secrets()).await
    }

    /// Records the active account's username and name if they are missing (best effort).
    pub async fn backfill_profile(&self) -> Result<(), EngineError> {
        self.ensure_running()?;
        crate::services::account::backfill_profile(self).await
    }

    /// Logs out a namespace (calling bounded `auth.logOut` when targeting the active namespace)
    /// and purges its local SQLite and `SecretStore` records.
    pub async fn logout(
        &self,
        namespace: Option<&Namespace>,
    ) -> Result<LogoutSummary, EngineError> {
        self.ensure_running()?;
        crate::services::account::logout(self, namespace, Removal::Logout(None)).await
    }

    /// Log out only the session the user confirmed, checking its revision
    /// under the account lock before contacting Telegram or removing data.
    pub async fn logout_if_current(
        &self,
        namespace: Option<&Namespace>,
        expected: &tdl_storage::SessionRevision,
    ) -> Result<LogoutSummary, EngineError> {
        self.ensure_running()?;
        crate::services::account::logout(self, namespace, Removal::Logout(Some(expected))).await
    }

    /// Clear only the confirmed local profile of the active namespace. Recovery
    /// stops if credentials are present or their absence cannot be verified.
    pub async fn clear_empty_profile_if_current(
        &self,
        expected: &tdl_storage::SessionRevision,
    ) -> Result<LogoutSummary, EngineError> {
        self.ensure_running()?;
        crate::services::account::logout(self, None, Removal::EmptyProfile(expected)).await
    }

    /// Exports all namespaces into a native `.backup.tdln` or encrypted `.backup.tdln.enc` archive.
    pub async fn backup(&self, opts: BackupOptions) -> Result<BackupSummary, EngineError> {
        self.ensure_running()?;
        crate::services::backup::backup(self, opts).await
    }

    /// Restores a `.backup.tdln` or encrypted `.backup.tdln.enc` archive into SQLite + `SecretStore`.
    pub async fn recover(&self, opts: RecoverOptions) -> Result<RecoverReport, EngineError> {
        self.ensure_running()?;
        crate::recover_backup(self.config(), self.storage(), self.secrets(), opts).await
    }

    /// Collects secret-free diagnostics across config, SQLite, secrets, pool, NTP, and DCs.
    pub async fn doctor_diagnostics(
        &self,
        ntp_probe: Option<&str>,
    ) -> Result<DoctorReport, EngineError> {
        self.ensure_running()?;
        crate::services::doctor::doctor_diagnostics(self, ntp_probe).await
    }
}
