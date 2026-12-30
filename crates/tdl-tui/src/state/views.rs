use super::{
    AccountEntry, AuthModal, ChatEntry, ChatsPaneFocus, PendingSignIn, RateLimitRecord, Redacted,
    UiCommand, media, selection,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;
use tdl_core::{Namespace, TransferId, TransferTask};
use tdl_engine::{DcPoolTelemetry, DoctorReport, TaskProgressSnapshot};
use tdl_storage::TransferHistoryEntry;

#[derive(Debug, Default)]
pub struct AuthState {
    /// Monotonic counter tagging each interactive auth request so stale replies are ignored.
    pub(crate) sequence: u64,
    /// Pending sign-in step, including an automatic QR poll. Esc can still close the modal.
    pub(crate) pending: Option<u64>,
    /// Token identifying the currently open QR login session for periodic background polls.
    pub(crate) qr_poll_token: u64,
    pub modal: Option<AuthModal>,
    /// Deferred sign-in modal waiting for a namespace switch or logout to finish.
    pub(crate) pending_sign_in: Option<PendingSignIn>,
    /// Follow-up auth command queued by a worker update (such as starting QR login after a
    /// chained namespace switch or logout).
    pub(crate) queued_command: Option<UiCommand>,
    /// Cached Unicode QR code rows for the current `AuthModal::QrLogin` URL so rendering
    /// does not re-encode the matrix every tick.
    pub(super) qr_cache: Option<(Redacted<String>, Vec<String>)>,
    /// Modal-scoped sign-in error shown inside the active auth dialog, cleared on edit,
    /// paste, retry, or modal dismissal.
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct TransferListState {
    pub show_detail: bool,
    pub live_snapshots: HashMap<TransferId, TaskProgressSnapshot>,
    pub persisted_tasks: HashMap<TransferId, TransferTask>,
    pub(super) external_samples: HashMap<TransferId, (u64, Instant)>,
    pub selected: usize,
    pub queue_selected: usize,
    pub history: Vec<TransferHistoryEntry>,
    pub history_selected: usize,
    /// A transfer finished since the queue was last idle.
    pub(super) fx_completed: bool,
}

#[derive(Debug, Default)]
pub struct ChatState {
    pub dialogs: Vec<ChatEntry>,
    pub dialogs_loading: bool,
    pub dialogs_error: Option<String>,
    pub selected: usize,
    pub media_selected: usize,
    pub(crate) top: usize,
    pub(crate) media_top: usize,
    pub(super) media_goal: Option<media::MediaGoal>,
    pub(super) media_index: Option<selection::MediaIndex>,
    pub focus: ChatsPaneFocus,
    pub(crate) media_filter_query: String,
}

#[derive(Debug, Default)]
pub struct NetworkState {
    pub pool_telemetry: DcPoolTelemetry,
    pub ntp_offset_ms: Option<i64>,
    pub doctor_report: Option<DoctorReport>,
    pub error: Option<String>,
    pub throughput_history: VecDeque<u64>,
    pub rate_limits: VecDeque<RateLimitRecord>,
    pub selected: usize,
}

#[derive(Debug, Default)]
pub struct AccountState {
    pub entries: Vec<AccountEntry>,
    pub(crate) revisions: HashMap<Namespace, tdl_storage::SessionRevision>,
    pub error: Option<String>,
    pub selected: usize,
    /// The namespace a switch left, until the switched namespace confirms. Meanwhile
    /// un-namespaced telemetry from the previous engine is suppressed and further switches
    /// wait; a switch command that never reached the worker restores it.
    pub(crate) switching_from: Option<Namespace>,
    /// Ignore responses from an obsolete backend until an explicit reopen succeeds.
    pub(crate) session_changed: bool,
}

impl NetworkState {
    pub(super) fn new() -> Self {
        Self {
            throughput_history: VecDeque::from([0]),
            ..Self::default()
        }
    }

    pub(super) fn metrics(&mut self, pool: DcPoolTelemetry, offset: Option<i64>) {
        self.pool_telemetry = pool;
        self.ntp_offset_ms = self.ntp_offset_ms.or(offset);
    }

    pub(super) fn diagnostics(
        &mut self,
        pool: DcPoolTelemetry,
        offset: Option<i64>,
        doctor: Option<DoctorReport>,
        error: Option<String>,
    ) {
        self.metrics(pool, offset);
        if let Some(report) = doctor {
            self.ntp_offset_ms = report.ntp.probe_offset_ms.or(self.ntp_offset_ms);
            self.doctor_report = Some(report);
        }
        self.error = error;
    }
}

impl AccountState {
    /// Merges the engine's authenticated accounts with the stored namespace list, keeping a
    /// synthetic entry for the active namespace even when nothing is stored for it.
    pub(super) fn merge(
        &mut self,
        active: &Namespace,
        accounts: Vec<tdl_engine::AccountSummary>,
        namespaces: Vec<tdl_storage::NamespaceRecord>,
        error: Option<String>,
    ) {
        self.error = error;
        let mut merged: BTreeMap<Namespace, AccountEntry> = BTreeMap::new();
        for ns in namespaces {
            merged.insert(
                ns.namespace.clone(),
                AccountEntry {
                    namespace: ns.namespace,
                    authenticated: false,
                    app_kind: ns.app_kind,
                    home_dc: ns.home_dc,
                    user_id: ns.user_id,
                    username: ns.username,
                },
            );
        }
        for acc in accounts {
            merged.insert(
                acc.namespace.clone(),
                AccountEntry {
                    namespace: acc.namespace,
                    authenticated: true,
                    app_kind: acc.app_kind,
                    home_dc: acc.home_dc,
                    user_id: acc.user_id,
                    username: acc.username,
                },
            );
        }
        merged
            .entry(active.clone())
            .or_insert_with(|| AccountEntry::signed_out(active.clone()));
        self.entries = merged.into_values().collect();
    }
}
