mod selection;
pub mod types;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use tdl_core::{Namespace, TransferId, TransferState, TransferTask};
use tdl_engine::{DcPoolTelemetry, DoctorReport, EngineEvent, QrStepOutcome, TaskProgressSnapshot};
use tdl_protocol::PeerIdKind;
use tdl_storage::TransferHistoryEntry;
use zeroize::{Zeroize as _, Zeroizing};

use crate::config::{TuiConfig, TuiView};
use crate::text::sanitize_single_line;
use crate::theme::TuiTheme;

pub use types::{
    AccountEntry, AuthModal, ChatEntry, ChatsPaneFocus, RateLimitRecord, RenderHitboxes,
    StatusBanner, UiCommand, UpdateOffer, UpdatePhase, UpdateState, WorkerUpdate,
    message_media_name, task_name,
};
use types::{queued_progress, stored_progress};

/// Throughput samples kept for the Network chart, one per tick: enough to fill a wide
/// terminal at two samples per cell.
const MAX_THROUGHPUT_SAMPLES: usize = 600;
/// Info toasts stay for about five seconds at the default 100 ms tick; errors stay until replaced.
const TOAST_TICKS: u64 = 50;
/// Maximum number of rate-limit events retained in diagnostics history.
const MAX_RATE_LIMIT_EVENTS: usize = 50;

/// Synchronous state machine and view-model for the fullscreen TUI.
#[derive(Debug)]
pub struct TuiApp {
    pub config: TuiConfig,
    pub theme: TuiTheme,
    pub active_view: TuiView,
    pub active_namespace: Namespace,

    // Overlay & filter state
    pub show_help: bool,
    /// A submitted login step awaits the worker; the auth modal ignores input until it answers.
    pub auth_pending: bool,
    /// A login step whose dialog was closed with Esc still awaits its answer. Answers carry
    /// no request id, so that answer is dropped when it arrives and a new step waits for it.
    pub(crate) auth_step_abandoned: bool,
    pub(crate) qr_step_abandoned: bool,
    pub(crate) tdata_step_abandoned: bool,
    pub filter_active: bool,
    pub filter_query: String,
    pub auth_modal: Option<AuthModal>,
    pub status: Option<StatusBanner>,
    /// A newer release on offer; it outlives account switches.
    pub update: Option<UpdateState>,
    /// The update dialog is open.
    pub show_update: bool,
    /// The info toast on screen and the tick it appeared on.
    toast: Option<(String, u64)>,
    pub show_transfer_detail: bool,

    // View 1 & 2: Transfers & Queue
    pub live_snapshots: HashMap<TransferId, TaskProgressSnapshot>,
    pub persisted_tasks: HashMap<TransferId, TransferTask>,
    external_transfer_samples: HashMap<TransferId, (u64, Instant)>,
    pub transfers_selected: usize,
    pub queue_selected: usize,

    // View 3: History
    pub history: Vec<TransferHistoryEntry>,
    pub history_selected: usize,

    // View 4: Chats / Media Browser
    pub dialogs: Vec<ChatEntry>,
    pub dialogs_loading: bool,
    pub dialogs_error: Option<String>,
    pub chats_selected: usize,
    pub media_selected: usize,
    pub chats_focus: ChatsPaneFocus,

    // View 5: Network / Diagnostics
    pub pool_telemetry: DcPoolTelemetry,
    pub ntp_offset_ms: Option<i64>,
    pub doctor_report: Option<DoctorReport>,
    pub network_error: Option<String>,
    pub throughput_history: VecDeque<u64>,
    pub rate_limits: VecDeque<RateLimitRecord>,
    pub network_selected: usize,

    // View 6: Accounts / Settings
    pub accounts: Vec<AccountEntry>,
    pub accounts_error: Option<String>,
    pub accounts_selected: usize,

    // Hitboxes recorded by `render()`
    pub hitboxes: RenderHitboxes,

    /// Ticks since start; drives spinners.
    pub ticks: u64,
    pub(crate) fx: crate::fx::Fx,
    pub(crate) fx_regions: crate::fx::Regions,
    /// The last status message an effect has seen, to spot new toasts.
    fx_toast_seen: Option<String>,
    /// A transfer finished since the queue was last idle.
    fx_completed: bool,
    /// Cached Unicode QR code rows for the current `AuthModal::QrLogin` URL so rendering
    /// does not re-encode the matrix every tick.
    qr_cache: Option<(String, Vec<String>)>,

    /// The namespace a switch left, until the switched namespace confirms. Meanwhile
    /// un-namespaced telemetry from the previous engine is suppressed and further switches
    /// wait; a switch command that never reached the worker restores it.
    pub(crate) switching_from: Option<Namespace>,
}

impl TuiApp {
    /// Initializes a new [`TuiApp`] from `config` and resolved `theme`.
    pub fn new(config: TuiConfig, theme: TuiTheme) -> Self {
        let active_view = config.initial_view;
        let active_namespace = config.namespace.clone();
        let initial_account = AccountEntry::signed_out(active_namespace.clone());
        Self {
            config,
            theme,
            active_view,
            active_namespace,
            show_help: false,
            filter_active: false,
            filter_query: String::new(),
            auth_modal: None,
            status: None,
            update: None,
            show_update: false,
            toast: None,
            show_transfer_detail: true,
            auth_pending: false,
            auth_step_abandoned: false,
            qr_step_abandoned: false,
            tdata_step_abandoned: false,
            ticks: 0,
            fx: crate::fx::Fx::default(),
            fx_regions: crate::fx::Regions::default(),
            fx_toast_seen: None,
            fx_completed: false,
            qr_cache: None,
            live_snapshots: HashMap::new(),
            persisted_tasks: HashMap::new(),
            external_transfer_samples: HashMap::new(),
            transfers_selected: 0,
            queue_selected: 0,
            history: Vec::new(),
            history_selected: 0,
            dialogs: Vec::new(),
            dialogs_loading: false,
            dialogs_error: None,
            chats_selected: 0,
            media_selected: 0,
            chats_focus: ChatsPaneFocus::ChatsList,
            pool_telemetry: DcPoolTelemetry::default(),
            ntp_offset_ms: None,
            doctor_report: None,
            network_error: None,
            throughput_history: VecDeque::from([0]),
            rate_limits: VecDeque::new(),
            network_selected: 0,
            accounts: vec![initial_account],
            accounts_error: None,
            accounts_selected: 0,
            hitboxes: RenderHitboxes::default(),
            switching_from: None,
        }
    }

    /// Returns the currently selected top-level view.
    pub const fn active_view(&self) -> TuiView {
        self.active_view
    }

    /// Switches to `view`, dropping the previous view's list filter, and clamps selection indices.
    pub fn set_view(&mut self, view: TuiView) -> Option<UiCommand> {
        if view != self.active_view {
            self.filter_active = false;
            self.filter_query.clear();
            self.fx.view_changed();
        }
        self.active_view = view;
        self.clamp_selections();
        match view {
            TuiView::Chats if self.dialogs.is_empty() && !self.dialogs_loading => {
                self.dialogs_loading = true;
                Some(UiCommand::LoadDialogs)
            }
            TuiView::Network => Some(UiCommand::RefreshNetworkDiagnostics),
            TuiView::Accounts => Some(UiCommand::RefreshAll),
            _ => None,
        }
    }

    /// Clears cached per-account data (`dialogs` with their messages, `history`,
    /// `persisted_tasks`, other accounts' `live_snapshots`, network diagnostics, modals) so
    /// private metadata never leaks across accounts.
    fn clear_active_account_data(&mut self, loading_dialogs: bool) {
        let ns = &self.active_namespace;
        self.live_snapshots.retain(|_, s| &s.namespace == ns);
        self.persisted_tasks.clear();
        self.external_transfer_samples.clear();
        self.history.clear();
        self.dialogs.clear();
        self.dialogs_loading = loading_dialogs;
        self.dialogs_error = None;
        self.chats_focus = ChatsPaneFocus::ChatsList;
        self.auth_modal = None;
        self.auth_pending = false;
        // The abandoned step's answer is tagged with the account left behind and never arrives.
        self.auth_step_abandoned = false;
        self.qr_step_abandoned = false;
        self.tdata_step_abandoned = false;
        self.fx_completed = false;
        self.qr_cache = None;
        self.pool_telemetry = DcPoolTelemetry::default();
        self.ntp_offset_ms = None;
        self.doctor_report = None;
        self.network_error = None;
        self.throughput_history = VecDeque::from([0]);
        self.rate_limits.clear();
        self.accounts_error = None;
        self.transfers_selected = 0;
        self.queue_selected = 0;
        self.history_selected = 0;
        self.chats_selected = 0;
        self.media_selected = 0;
        self.network_selected = 0;
    }

    /// Switches the active account namespace, purging cached per-account UI state
    /// (`dialogs` with their messages, `history`, `persisted_tasks`, modals) so private data
    /// from the previous namespace never leaks across accounts.
    pub fn switch_namespace(&mut self, ns: Namespace) -> UiCommand {
        let previous = std::mem::replace(&mut self.active_namespace, ns.clone());
        // A switch made while another is pending keeps the namespace the worker still runs.
        self.switching_from.get_or_insert(previous);
        self.clear_active_account_data(true);
        self.set_status(false, &format!("Switched active namespace to '{ns}'"));
        self.clamp_selections();
        UiCommand::SwitchNamespace(ns)
    }

    pub(crate) fn command_not_sent(&mut self, command: UiCommand, worker_closed: bool) {
        match command {
            UiCommand::SwitchNamespace(_) => {
                self.namespace_switch_not_sent();
                if !worker_closed {
                    return;
                }
            }
            UiCommand::LoadDialogs => self.dialogs_loading = false,
            UiCommand::LoadChatMedia { peer, .. } => {
                if let Some(entry) = self.dialog_mut(&peer) {
                    entry.loading = false;
                }
            }
            UiCommand::LoginCodeStart { .. }
            | UiCommand::LoginCodeComplete { .. }
            | UiCommand::LoginPassword { .. }
            | UiCommand::LoginQrStart
            | UiCommand::LoginQrStep
            | UiCommand::InspectTdata { .. }
            | UiCommand::ImportTdata { .. } => self.auth_pending = false,
            UiCommand::InstallUpdate { version } => {
                if let Some(update) = self.update.as_mut().filter(|u| {
                    u.offer.latest == version && matches!(u.phase, UpdatePhase::Installing)
                }) {
                    update.phase = UpdatePhase::Offered;
                }
            }
            _ => {}
        }
        self.set_status(
            true,
            if worker_closed {
                "Worker disconnected; restart the TUI to retry"
            } else {
                "Worker queue busy; please retry action"
            },
        );
    }

    /// Undoes [`Self::switch_namespace`] when its command never reached the worker, which
    /// therefore still runs the namespace the switch left.
    fn namespace_switch_not_sent(&mut self) {
        let Some(previous) = self.switching_from.take() else {
            return;
        };
        let target = std::mem::replace(&mut self.active_namespace, previous);
        // Nothing will answer the dialog load the switch started.
        self.dialogs_loading = false;
        self.set_status(
            true,
            &format!("Worker queue busy; did not switch to '{target}', please retry"),
        );
    }

    /// Periodic tick hook: advances the tick count behind spinners, samples throughput for
    /// the Network chart and starts the fireworks once the last active transfer finishes.
    /// Returns true when an info toast expired, so the caller redraws.
    pub fn on_tick(&mut self) -> bool {
        self.ticks = self.ticks.wrapping_add(1);
        let info = self
            .status
            .as_ref()
            .filter(|b| !b.is_error)
            .map(|b| &b.message);
        let mut expired = false;
        match (&self.toast, info) {
            (Some((shown, since)), Some(msg)) if shown == msg => {
                if self.ticks.wrapping_sub(*since) >= TOAST_TICKS {
                    self.status = None;
                    self.toast = None;
                    expired = true;
                }
            }
            (_, msg) => self.toast = msg.map(|m| (m.clone(), self.ticks)),
        }
        let total_bps = self.total_speed();
        if self.throughput_history.len() >= MAX_THROUGHPUT_SAMPLES {
            self.throughput_history.pop_front();
        }
        self.throughput_history.push_back(total_bps);
        if self.fx_completed
            && !self
                .live_snapshots
                .values()
                .any(|s| s.namespace == self.active_namespace && s.state.is_active())
        {
            self.fx_completed = false;
            self.fx.fireworks();
        }
        expired
    }

    /// Starts the startup banner animation, showing `version` under the title.
    pub fn start_splash(&mut self, version: &str) {
        self.fx.start_splash(
            "Telegram × Rust",
            version,
            "Fast, resumable Telegram media transfers",
        );
    }

    /// Turns on in-app motion (view transitions, toasts, fireworks, plasma).
    pub fn enable_effects(&mut self) {
        self.fx.enable();
    }

    /// Notes effect triggers that only show up in rendered state; called once per frame.
    pub(crate) fn observe_for_effects(&mut self) {
        let msg = self.status.as_ref().map(|b| &b.message);
        if msg != self.fx_toast_seen.as_ref() {
            self.fx_toast_seen = msg.cloned();
            if msg.is_some() {
                self.fx.toast_shown();
            }
        }
    }

    /// Moves effect time forward; the run loop calls this at frame pace while
    /// an effect is live.
    pub fn advance_effects(&mut self, dt: std::time::Duration) {
        self.fx.advance(dt);
    }

    /// Bytes done and total for a task, preferring live progress over the persisted bitmap.
    pub fn task_progress(&self, task: &TransferTask) -> (u64, u64) {
        self.live_snapshots.get(&task.id).map_or_else(
            || (task.bitmap.completed_bytes(), task.bitmap.total_size()),
            |s| (s.bytes_done, s.total_bytes),
        )
    }

    /// Aggregate speed of the active namespace's transfers.
    pub fn total_speed(&self) -> u64 {
        self.live_snapshots
            .values()
            .filter(|s| s.namespace == self.active_namespace && s.state.is_active())
            .map(|s| s.bytes_per_sec)
            .fold(0u64, u64::saturating_add)
    }

    /// Whether the visible screen shows a spinner that needs a redraw every tick.
    pub fn is_animating(&self) -> bool {
        if self
            .update
            .as_ref()
            .is_some_and(|u| u.phase == UpdatePhase::Installing)
        {
            return true;
        }
        match self.active_view {
            TuiView::Transfers | TuiView::Queue => self.live_snapshots.values().any(|s| {
                s.namespace == self.active_namespace
                    && matches!(s.state, TransferState::Running | TransferState::Resolving)
            }),
            TuiView::Chats => self.dialogs_loading || self.dialogs.iter().any(|d| d.loading),
            _ => self.auth_pending,
        }
    }

    /// Applies an [`EngineEvent`] directly (useful in `TestBackend` tests and worker updates).
    pub fn apply_engine_event(&mut self, event: EngineEvent) {
        // Task events name their account; the rest are un-namespaced telemetry that may still
        // come from the engine being replaced while a switch is pending.
        let namespace = match &event {
            EngineEvent::TaskAdded { namespace, .. } => Some(namespace),
            EngineEvent::TransferProgress(snap) => Some(&snap.namespace),
            _ => None,
        };
        match namespace {
            Some(ns) if *ns != self.active_namespace => return,
            Some(_) => self.switching_from = None,
            None if self.switching_from.is_some() => return,
            None => {}
        }
        let mut needs_clamp = false;
        match event {
            EngineEvent::TaskAdded {
                task_id,
                namespace,
                kind,
                total_bytes,
                destination: _,
            } => {
                self.live_snapshots
                    .entry(task_id)
                    .or_insert_with(|| queued_progress(task_id, namespace, kind, total_bytes));
            }
            EngineEvent::TaskStateChanged {
                task_id, to, at_ms, ..
            } => {
                let was_completed = self
                    .live_snapshots
                    .get(&task_id)
                    .map(|s| s.state)
                    .or_else(|| self.persisted_tasks.get(&task_id).map(|t| t.state))
                    == Some(TransferState::Completed);
                self.fx_completed |= to == TransferState::Completed && !was_completed;
                if let Some(snap) = self.live_snapshots.get_mut(&task_id) {
                    snap.state = to;
                    snap.updated_at_ms = at_ms;
                    if to != TransferState::Running {
                        snap.bytes_per_sec = 0;
                        snap.active_workers = 0;
                    }
                }
                if let Some(task) = self.persisted_tasks.get_mut(&task_id) {
                    task.state = to;
                    task.updated_at_ms = at_ms;
                }
                needs_clamp = true;
            }
            EngineEvent::TransferProgress(snap) => {
                let prev_state = self
                    .live_snapshots
                    .get(&snap.task_id)
                    .map(|prev| prev.state);
                let state_changed =
                    prev_state.is_none_or(|prev| prev.is_active() != snap.state.is_active());
                if let Some(task) = self.persisted_tasks.get_mut(&snap.task_id) {
                    task.state = snap.state;
                    task.updated_at_ms = snap.updated_at_ms;
                }
                self.fx_completed |= snap.state == TransferState::Completed
                    && prev_state != Some(TransferState::Completed);
                self.live_snapshots.insert(snap.task_id, snap);
                needs_clamp = state_changed;
            }
            EngineEvent::RateLimitWait {
                dc_id,
                peer_id,
                wait_seconds,
                premium,
                kind,
                ..
            } => {
                if wait_seconds == 0 {
                    return;
                }
                if self.rate_limits.len() >= MAX_RATE_LIMIT_EVENTS {
                    self.rate_limits.pop_front();
                }
                self.rate_limits.push_back(RateLimitRecord {
                    dc_id,
                    peer_id,
                    wait_seconds,
                    premium,
                    kind,
                });
            }
            EngineEvent::LogNotice { message, .. } => self.set_status(false, &message),
            EngineEvent::Error { message, .. } => self.set_status(true, &message),
        }
        if needs_clamp {
            self.clamp_selections();
        }
    }

    /// Shows `message` in the status banner, flattened to one line.
    pub(crate) fn set_status(&mut self, is_error: bool, message: &str) {
        self.toast = None;
        self.status = Some(StatusBanner {
            is_error,
            message: sanitize_single_line(message),
        });
    }

    pub(crate) fn dialog_mut(
        &mut self,
        peer: &tdl_protocol::PeerRefData,
    ) -> Option<&mut ChatEntry> {
        self.dialogs
            .iter_mut()
            .find(|d| d.dialog.peer.kind == peer.kind && d.dialog.peer.id == peer.id)
    }

    /// Applies a persisted-task refresh using local receipt time for cross-process rate sampling.
    fn apply_tasks_loaded_at(&mut self, tasks: Vec<TransferTask>, now: Instant) {
        self.persisted_tasks = tasks.into_iter().map(|t| (t.id, t)).collect();
        // A stored-only transfer can disappear (e.g. another process purged its namespace).
        for id in self.external_transfer_samples.keys() {
            if !self.persisted_tasks.contains_key(id)
                && self.live_snapshots.get(id).is_some_and(|snap| {
                    snap.active_workers == 0 && snap.target_workers == 0 && snap.state.is_active()
                })
            {
                self.live_snapshots.remove(id);
            }
        }
        let mut next_samples = HashMap::new();
        for task in self.persisted_tasks.values() {
            let bytes = task.bitmap.completed_bytes();
            let mut rate = None;
            let mut reset = false;
            if task.state.is_active() {
                let mut sample = (bytes, now);
                if let Some(&(prev_bytes, prev_at)) = self.external_transfer_samples.get(&task.id) {
                    if bytes < prev_bytes {
                        reset = true;
                    } else if bytes == prev_bytes {
                        if now.saturating_duration_since(prev_at) >= Duration::from_secs(5) {
                            reset = true;
                        } else {
                            sample = (prev_bytes, prev_at);
                        }
                    } else if let Some(elapsed) =
                        now.checked_duration_since(prev_at).filter(|d| !d.is_zero())
                    {
                        rate = Some((bytes - prev_bytes) as f64 / elapsed.as_secs_f64());
                    }
                }
                next_samples.insert(task.id, sample);
            }

            if let Some(snap) = self.live_snapshots.get_mut(&task.id) {
                if task.updated_at_ms >= snap.updated_at_ms || !task.state.is_active() {
                    snap.state = task.state;
                    snap.updated_at_ms = snap.updated_at_ms.max(task.updated_at_ms);
                }
                if snap.active_workers == 0 && snap.target_workers == 0 {
                    snap.bytes_done = bytes;
                    snap.total_bytes = task.bitmap.total_size();
                    if reset || !snap.state.is_active() {
                        snap.bytes_per_sec = 0;
                        snap.eta_seconds = None;
                    } else if let Some(rate) = rate {
                        snap.bytes_per_sec = if snap.bytes_per_sec == 0 {
                            rate as u64
                        } else {
                            (snap.bytes_per_sec as f64 * 0.65 + rate * 0.35) as u64
                        };
                        snap.eta_seconds = (snap.bytes_per_sec > 0)
                            .then(|| snap.total_bytes.saturating_sub(bytes) / snap.bytes_per_sec);
                    }
                }
            } else if task.state.is_active() {
                self.live_snapshots.insert(task.id, stored_progress(task));
            }
        }
        self.external_transfer_samples = next_samples;
    }

    /// Applies an asynchronous [`WorkerUpdate`] to the UI state.
    pub fn apply_worker_update(&mut self, upd: WorkerUpdate) {
        if let Some(namespace) = upd.namespace() {
            if *namespace != self.active_namespace {
                return;
            }
            self.switching_from = None;
        }
        match upd {
            WorkerUpdate::EngineEvent(ev) => return self.apply_engine_event(*ev),
            WorkerUpdate::AuthCodeSent { .. } | WorkerUpdate::AuthPasswordRequired { .. }
                if self.auth_step_abandoned =>
            {
                self.auth_step_abandoned = false;
            }
            WorkerUpdate::TdataInspected(_) if self.tdata_step_abandoned => {
                self.tdata_step_abandoned = false;
            }
            WorkerUpdate::AuthQrStep {
                step: QrStepOutcome::Token { .. } | QrStepOutcome::PasswordRequired(_),
                ..
            } if self.qr_step_abandoned => {
                self.qr_step_abandoned = false;
            }
            WorkerUpdate::AuthFailed { .. }
                if !self.auth_pending
                    && (self.auth_step_abandoned
                        || self.qr_step_abandoned
                        || self.tdata_step_abandoned) =>
            {
                self.auth_step_abandoned = false;
                self.qr_step_abandoned = false;
                self.tdata_step_abandoned = false;
            }
            WorkerUpdate::AuthFailed { message, .. } => {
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
            WorkerUpdate::AuthCodeSent { token, .. } => {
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
            WorkerUpdate::AuthPasswordRequired { challenge, .. } => {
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
            WorkerUpdate::AuthQrStep { step, .. } => self.apply_qr_step(step),
            WorkerUpdate::AuthCompleted(info) => {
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
            WorkerUpdate::EngineSnapshot(snap) => {
                for t in snap.tasks {
                    if t.namespace == self.active_namespace {
                        self.live_snapshots.insert(t.task_id, t);
                    }
                }
                if self.switching_from.is_none() {
                    self.pool_telemetry = snap.pool;
                }
            }
            WorkerUpdate::TasksLoaded { tasks, .. } => {
                self.apply_tasks_loaded_at(tasks, Instant::now());
            }
            WorkerUpdate::HistoryLoaded { history, .. } => self.history = history,
            WorkerUpdate::DialogsLoaded { dialogs, error, .. } => {
                self.apply_dialogs_loaded(dialogs, error);
            }
            WorkerUpdate::ChatMediaLoaded {
                peer,
                topics,
                messages,
                error,
                ..
            } => self.apply_chat_media_loaded(peer, topics, messages, error),
            WorkerUpdate::NetworkMetricsLoaded {
                pool,
                ntp_offset_ms,
                ..
            } => {
                self.pool_telemetry = pool;
                self.ntp_offset_ms = ntp_offset_ms;
            }
            WorkerUpdate::NetworkDiagnosticsLoaded {
                pool,
                ntp_offset_ms,
                doctor,
                error,
                ..
            } => {
                self.pool_telemetry = pool;
                self.ntp_offset_ms = ntp_offset_ms;
                if let Some(rep) = doctor {
                    self.doctor_report = Some(*rep);
                }
                self.network_error = error;
            }
            WorkerUpdate::AccountsLoaded {
                accounts,
                namespaces,
                error,
            } => {
                self.apply_accounts_loaded(accounts, namespaces, error);
            }
            // Gated on `requested`: a failure for a switch the UI already moved past must not
            // drag it back.
            WorkerUpdate::NamespaceSwitchFailed {
                active_namespace,
                message,
                ..
            } => {
                self.active_namespace = active_namespace;
                self.dialogs_loading = false;
                self.set_status(true, &message);
            }
            WorkerUpdate::TdataInspected(inspection) => {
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
            WorkerUpdate::TdataImported(outcome) => {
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
            WorkerUpdate::LoggedOut(summary) => {
                if summary.namespace == self.active_namespace {
                    self.live_snapshots.clear();
                    self.clear_active_account_data(false);
                }
                self.set_status(
                    false,
                    &format!(
                        "Logged out ns '{}' (remote={}, local_purged={})",
                        summary.namespace, summary.remote_logged_out, summary.local_purged
                    ),
                );
            }
            WorkerUpdate::StatusBanner { is_error, message } => {
                if is_error {
                    if matches!(
                        self.auth_modal,
                        Some(AuthModal::QrLogin { .. } | AuthModal::TdataImport { .. })
                    ) {
                        self.auth_pending = false;
                    }
                    if let Some(AuthModal::QrLogin { status, .. }) = self.auth_modal.as_mut() {
                        *status = sanitize_single_line(&message);
                    }
                }
                self.set_status(is_error, &message);
            }
            WorkerUpdate::UpdateAvailable(offer) => self.offer_update(offer),
            WorkerUpdate::UpdateInstalled { version } => {
                if let Some(update) = self.update.as_mut().filter(|u| u.offer.latest == version) {
                    update.phase = UpdatePhase::Installed;
                    update.dismissed = false;
                }
            }
            WorkerUpdate::UpdateFailed { version, message } => {
                if let Some(update) = self.update.as_mut().filter(|u| u.offer.latest == version) {
                    update.phase = UpdatePhase::Failed(sanitize_single_line(&message));
                    update.dismissed = false;
                }
            }
        }
        self.clamp_selections();
    }

    /// Shows the banner for `offer`, unless an install is already underway or done.
    fn offer_update(&mut self, offer: UpdateOffer) {
        let busy = self
            .update
            .as_ref()
            .is_some_and(|u| matches!(u.phase, UpdatePhase::Installing | UpdatePhase::Installed));
        if busy || self.update.as_ref().is_some_and(|u| u.offer == offer) {
            return;
        }
        self.update = Some(UpdateState {
            offer,
            phase: UpdatePhase::Offered,
            dismissed: false,
        });
    }

    /// Dialog refresh: keeps per-chat topics/messages of entries that survive the reload,
    /// moving them out of the previous list instead of cloning.
    fn apply_dialogs_loaded(
        &mut self,
        dialogs: Vec<tdl_protocol::DialogSummary>,
        error: Option<String>,
    ) {
        self.dialogs_loading = false;
        self.dialogs_error = error;
        if !dialogs.is_empty() || self.dialogs_error.is_none() {
            let mut prev_by_peer: HashMap<(PeerIdKind, i64), ChatEntry> = self
                .dialogs
                .drain(..)
                .map(|e| ((e.dialog.peer.kind, e.dialog.peer.id), e))
                .collect();
            self.dialogs = dialogs
                .into_iter()
                .map(|d| {
                    if let Some(mut existing) = prev_by_peer.remove(&(d.peer.kind, d.peer.id)) {
                        existing.dialog = d;
                        existing
                    } else {
                        ChatEntry {
                            dialog: d,
                            topics: Vec::new(),
                            messages: Vec::new(),
                            loaded: false,
                            loading: false,
                            error: None,
                        }
                    }
                })
                .collect();
        } else if let Some(ref err) = self.dialogs_error {
            let message = format!("Refresh dialogs failed: {err}");
            self.set_status(true, &message);
        }
    }

    fn apply_chat_media_loaded(
        &mut self,
        peer: tdl_protocol::PeerRefData,
        topics: Vec<tdl_protocol::ForumTopicSummary>,
        messages: Vec<tdl_protocol::MessageSummary>,
        error: Option<String>,
    ) {
        if let Some(entry) = self.dialog_mut(&peer) {
            entry.loading = false;
            entry.loaded = error.is_none();
            entry.topics = topics;
            entry.messages = messages;
            entry.error = error;
        }
    }

    /// Merges the engine's authenticated accounts with the stored namespace list, keeping a
    /// synthetic entry for the active namespace even when nothing is stored for it.
    fn apply_accounts_loaded(
        &mut self,
        accounts: Vec<tdl_engine::AccountSummary>,
        namespaces: Vec<tdl_storage::NamespaceRecord>,
        error: Option<String>,
    ) {
        self.accounts_error = error;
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
            .entry(self.active_namespace.clone())
            .or_insert_with(|| AccountEntry::signed_out(self.active_namespace.clone()));
        self.accounts = merged.into_values().collect();
    }

    /// Drives the QR dialog. A token or 2FA step for a dialog the user closed is dropped.
    fn apply_qr_step(&mut self, step: QrStepOutcome) {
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
}

#[cfg(test)]
mod tests {
    use tdl_core::TransferKind;
    use tdl_protocol::{DialogSummary, MessageSummary, PeerIdKind, PeerRefData};

    use super::*;
    use crate::config::TuiColorMode;

    #[test]
    fn queue_lists_only_unfinished_tasks() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let tasks = [
            TransferState::Paused,
            TransferState::Failed,
            TransferState::Completed,
            TransferState::Canceled,
        ]
        .map(|state| {
            let mut task = TransferTask::new(
                Namespace::default(),
                TransferKind::Download,
                10,
                1_700_000_000,
            );
            task.state = state;
            task
        });
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks: tasks.to_vec(),
        });
        app.set_view(TuiView::Queue);
        let mut shown: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.state).collect();
        shown.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(shown, [TransferState::Failed, TransferState::Paused]);
        app.move_selection(10);
        assert_eq!(
            app.queue_selected, 1,
            "selection must clamp to the shown rows"
        );
    }

    #[test]
    fn info_toasts_expire_and_errors_stay() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        for is_error in [false, true] {
            app.status = Some(StatusBanner {
                is_error,
                message: "saved".into(),
            });
            let expired = (0..=TOAST_TICKS).any(|_| app.on_tick());
            assert_eq!(expired, !is_error);
            assert_eq!(app.status.is_none(), !is_error);
        }
    }

    #[test]
    fn state_changes_keep_queue_rows_in_place() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let tasks: Vec<TransferTask> = (0..3)
            .map(|i| {
                let mut task =
                    TransferTask::new(Namespace::default(), TransferKind::Download, 10, 1_000 + i);
                task.state = TransferState::Queued;
                task
            })
            .collect();
        let ids: Vec<_> = tasks.iter().map(|t| t.id).collect();
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks,
        });
        app.set_view(TuiView::Queue);
        app.move_selection(2);
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: ids[2],
            from: Some(TransferState::Queued),
            to: TransferState::Paused,
            reason: None,
            at_ms: 9_999,
        });
        let order: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.id).collect();
        assert_eq!(order, ids, "rows stay in creation order");
        assert_eq!(
            app.selected_task_id(),
            Some(ids[2]),
            "cursor stays on the paused task"
        );
    }

    #[test]
    fn dialogs_and_chat_media_key_by_peer_kind_and_id() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let user_peer = PeerRefData {
            id: 2001,
            kind: PeerIdKind::User,
            access_hash: Some(11),
        };
        let chan_peer = PeerRefData {
            id: 2001,
            kind: PeerIdKind::Channel,
            access_hash: Some(22),
        };

        app.apply_worker_update(WorkerUpdate::DialogsLoaded {
            namespace: Namespace::default(),
            dialogs: vec![
                DialogSummary {
                    peer: user_peer.clone(),
                    title: "User 2001".to_string(),
                    username: None,
                    is_forum: false,
                    is_broadcast: false,
                    is_megagroup: false,
                    noforwards: false,
                    top_message: 1,
                },
                DialogSummary {
                    peer: chan_peer.clone(),
                    title: "Channel 2001".to_string(),
                    username: None,
                    is_forum: false,
                    is_broadcast: true,
                    is_megagroup: false,
                    noforwards: false,
                    top_message: 1,
                },
            ],
            error: None,
        });

        app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
            namespace: Namespace::default(),
            peer: chan_peer.clone(),
            topics: Vec::new(),
            messages: vec![MessageSummary {
                id: 99,
                peer: chan_peer,
                from_id: None,
                reply_to_msg_id: None,
                reply_to_top_id: None,
                grouped_id: None,
                date: 1_700_000_000,
                text: "channel msg".to_string(),
                media: None,
                views: None,
                forwards: None,
                mentioned: false,
                silent: false,
                from_scheduled: false,
                pinned: false,
                noforwards: false,
                entities: Vec::new(),
            }],
            error: None,
        });

        assert!(!app.dialogs[0].loaded, "User 2001 must remain unloaded");
        assert!(app.dialogs[0].messages.is_empty());
        assert!(app.dialogs[1].loaded, "Channel 2001 must receive messages");
        assert_eq!(app.dialogs[1].messages.len(), 1);
        assert_eq!(app.dialogs[1].dialog.peer, user_peer_or_chan(true));
    }

    #[test]
    fn auth_failed_clears_modal_input_and_sets_single_banner() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let token = tdl_protocol::CodeToken {
            phone: "+1000".to_string(),
            phone_code_hash: "h".to_string(),
        };
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+1000".to_string(),
        });
        app.auth_pending = true;
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            token,
        });
        match &mut app.auth_modal {
            Some(AuthModal::CodeInput { code, .. }) => {
                code.push_str("99999");
            }
            other => panic!("expected CodeInput modal, got {other:?}"),
        }
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            message: "Login failed: invalid login code".to_string(),
        });
        match &app.auth_modal {
            Some(AuthModal::CodeInput { code, .. }) => {
                assert!(code.is_empty(), "wrong code must be cleared for retype");
            }
            other => panic!("modal must stay open at CodeInput, got {other:?}"),
        }
        let banner = app.status.as_ref().expect("banner");
        assert!(banner.is_error);
        assert_eq!(banner.message, "Login failed: invalid login code");
    }

    #[test]
    fn vanished_stored_transfer_does_not_leave_an_active_row() {
        use tdl_core::TransferKind;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let now = Instant::now();
        let mut external =
            TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        external.state = TransferState::Running;
        let external_id = external.id;
        let mut local = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        local.state = TransferState::Running;
        let local_id = local.id;

        app.apply_tasks_loaded_at(vec![external, local], now);
        assert_eq!(app.filtered_active_transfers().len(), 2);
        app.live_snapshots
            .get_mut(&local_id)
            .expect("local snapshot")
            .target_workers = 1;

        app.apply_tasks_loaded_at(Vec::new(), now);
        assert!(!app.live_snapshots.contains_key(&external_id));
        assert_eq!(
            app.filtered_active_transfers()
                .iter()
                .map(|t| t.task_id)
                .collect::<Vec<_>>(),
            vec![local_id]
        );
    }

    #[test]
    fn external_transfer_rates_use_local_receipt_time_and_leave_engine_stats_untouched() {
        use std::time::Duration;

        use tdl_core::TransferKind;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let ns = Namespace::default();
        let total = 40 * 1024 * 1024;
        let ten_mib = 10 * 1024 * 1024;
        let task_id = TransferId::new();
        let mut first = TransferTask::new(ns.clone(), TransferKind::Download, total, 10_000);
        first.id = task_id;
        first.state = TransferState::Running;
        first
            .bitmap
            .mark_range_done(0, ten_mib)
            .expect("mark first");

        let t0 = Instant::now();
        app.apply_tasks_loaded_at(vec![first.clone()], t0);
        assert_eq!(app.live_snapshots[&task_id].bytes_per_sec, 0);

        let mut second = first.clone();
        second
            .bitmap
            .mark_range_done(ten_mib, ten_mib)
            .expect("mark second");
        assert_eq!(second.updated_at_ms, first.updated_at_ms);
        app.apply_tasks_loaded_at(vec![second.clone()], t0 + Duration::from_secs(2));

        let snap = &app.live_snapshots[&task_id];
        let expected_bps = 5 * 1024 * 1024;
        assert!(
            snap.bytes_per_sec.abs_diff(expected_bps) <= 1024,
            "bps={} expected≈{}",
            snap.bytes_per_sec,
            expected_bps
        );
        assert_eq!(snap.eta_seconds, Some(4));

        let mut restarted = first;
        restarted.bitmap = tdl_core::ChunkBitmap::new(total);
        app.apply_tasks_loaded_at(vec![restarted.clone()], t0 + Duration::from_secs(3));
        let snap = &app.live_snapshots[&task_id];
        assert_eq!(snap.bytes_done, 0);
        assert_eq!(snap.bytes_per_sec, 0, "reset must clear old rate");
        assert_eq!(snap.eta_seconds, None);

        restarted
            .bitmap
            .mark_range_done(0, ten_mib)
            .expect("new progress");
        app.apply_tasks_loaded_at(vec![restarted], t0 + Duration::from_secs(4));
        let snap = &app.live_snapshots[&task_id];
        assert_eq!(
            snap.bytes_per_sec, ten_mib,
            "measure from the reset, not the old watermark"
        );
        assert_eq!(snap.eta_seconds, Some(3));

        let mut completed = second;
        completed.state = TransferState::Completed;
        app.apply_tasks_loaded_at(vec![completed], t0 + Duration::from_secs(5));
        assert!(!app.external_transfer_samples.contains_key(&task_id));

        let engine_task_id = TransferId::new();
        let mut engine_task = TransferTask::new(ns, TransferKind::Download, total, 20_000);
        engine_task.id = engine_task_id;
        engine_task.state = TransferState::Running;
        engine_task
            .bitmap
            .mark_range_done(0, ten_mib)
            .expect("mark engine task");
        app.live_snapshots.insert(
            engine_task_id,
            TaskProgressSnapshot {
                task_id: engine_task_id,
                namespace: engine_task.namespace.clone(),
                kind: engine_task.kind,
                state: TransferState::Running,
                bytes_done: 111,
                total_bytes: total,
                chunks_done: 7,
                total_chunks: 40,
                bytes_per_sec: 123_456,
                eta_seconds: Some(9),
                active_workers: 4,
                target_workers: 4,
                updated_at_ms: 99_999,
            },
        );
        app.apply_tasks_loaded_at(vec![engine_task], t0 + Duration::from_secs(6));
        let engine_snap = &app.live_snapshots[&engine_task_id];
        assert_eq!(engine_snap.bytes_done, 111);
        assert_eq!(engine_snap.chunks_done, 7);
        assert_eq!(engine_snap.bytes_per_sec, 123_456);
        assert_eq!(engine_snap.eta_seconds, Some(9));
    }

    #[test]
    fn a_failed_earlier_switch_does_not_revert_a_later_one() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let first = app.active_namespace.clone();
        let b = Namespace::new("b").expect("namespace");
        let c = Namespace::new("c").expect("namespace");
        app.switch_namespace(b.clone());
        app.switch_namespace(c.clone());

        // The worker stays on the first account after building `b` fails, then moves to `c`.
        app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
            requested: b.clone(),
            active_namespace: first.clone(),
            message: "Failed to switch engine to 'b': unreachable".to_string(),
        });
        assert_eq!(
            app.active_namespace, c,
            "a stale failure must not undo the switch to c"
        );
        app.apply_worker_update(WorkerUpdate::HistoryLoaded {
            namespace: c.clone(),
            history: Vec::new(),
        });
        assert!(
            app.switching_from.is_none(),
            "c's own data confirms the switch"
        );

        // A failure for the account the UI is waiting on still falls back.
        app.switch_namespace(b.clone());
        app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
            requested: b,
            active_namespace: c.clone(),
            message: "Failed to switch engine to 'b': unreachable".to_string(),
        });
        assert_eq!(app.active_namespace, c);
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    }

    #[test]
    fn the_engine_being_replaced_cannot_reach_the_new_account() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.switch_namespace(Namespace::new("b").expect("namespace"));
        let banner = app.status.clone();
        app.apply_engine_event(EngineEvent::LogNotice {
            level: tdl_engine::NoticeLevel::Info,
            task_id: None,
            message: "notice from the previous account".to_string(),
        });
        app.apply_engine_event(EngineEvent::Error {
            task_id: None,
            message: "error from the previous account".to_string(),
            retryable: false,
        });
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: TransferId::new(),
            from: Some(TransferState::Running),
            to: TransferState::Completed,
            reason: None,
            at_ms: 1,
        });
        assert_eq!(app.status, banner);
        assert!(
            !app.fx_completed,
            "another account's finished task must not set off fireworks"
        );
    }

    #[test]
    fn list_filters_match_the_state_words_on_screen() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.history.push(TransferHistoryEntry {
            id: 1,
            task_id: TransferId::new(),
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            final_state: TransferState::Completed,
            destination: Some(std::path::PathBuf::from("photo.jpg")),
            total_bytes: 10,
            duration_ms: 1_000,
            completed_at_ms: 1_700_000_000,
            error_summary: None,
        });
        let mut waiting = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            10,
            1_700_000_000,
        );
        waiting.state = TransferState::WaitingRateLimit;
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks: vec![waiting],
        });

        app.filter_query = "done".to_string();
        assert_eq!(app.filtered_history().len(), 1, "History shows `done`");
        app.filter_query = "rate limited".to_string();
        assert_eq!(app.filtered_queue_tasks().len(), 1);
        assert_eq!(app.filtered_active_transfers().len(), 1);
        app.filter_query = "completed".to_string();
        assert!(
            app.filtered_history().is_empty(),
            "internal names stay hidden"
        );
    }

    #[test]
    fn tasks_without_a_name_show_the_same_label_in_every_view() {
        for kind in [
            TransferKind::Download,
            TransferKind::Upload,
            TransferKind::Forward,
        ] {
            let task = TransferTask::new(Namespace::default(), kind, 10, 1_700_000_000);
            assert_eq!(
                task_name(&task),
                format!("task-{}", &task.id.to_string()[..8]),
                "{kind:?}"
            );
        }
    }

    /// One update of each namespaced kind, tagged with `ns`. `AuthPasswordRequired` is left
    /// out: its 2FA challenge can only be built by the engine.
    fn namespaced_updates(ns: &Namespace) -> Vec<WorkerUpdate> {
        let namespace = || ns.clone();
        vec![
            WorkerUpdate::TasksLoaded {
                namespace: namespace(),
                tasks: vec![TransferTask::new(
                    ns.clone(),
                    TransferKind::Download,
                    10,
                    1_700_000_000,
                )],
            },
            WorkerUpdate::HistoryLoaded {
                namespace: namespace(),
                history: Vec::new(),
            },
            WorkerUpdate::DialogsLoaded {
                namespace: namespace(),
                dialogs: Vec::new(),
                error: Some("dialogs down".to_string()),
            },
            WorkerUpdate::ChatMediaLoaded {
                namespace: namespace(),
                peer: user_peer_or_chan(false),
                topics: Vec::new(),
                messages: Vec::new(),
                error: None,
            },
            WorkerUpdate::NetworkMetricsLoaded {
                namespace: namespace(),
                pool: DcPoolTelemetry::default(),
                ntp_offset_ms: Some(5),
            },
            WorkerUpdate::NetworkDiagnosticsLoaded {
                namespace: namespace(),
                pool: DcPoolTelemetry::default(),
                ntp_offset_ms: Some(5),
                doctor: None,
                error: Some("probe failed".to_string()),
            },
            WorkerUpdate::AuthFailed {
                namespace: namespace(),
                message: "bad code".to_string(),
            },
            WorkerUpdate::AuthCodeSent {
                namespace: namespace(),
                token: tdl_protocol::CodeToken {
                    phone: "+1000".to_string(),
                    phone_code_hash: "h".to_string(),
                },
            },
            WorkerUpdate::AuthQrStep {
                namespace: namespace(),
                step: QrStepOutcome::Token {
                    token: vec![1],
                    login_url: "tg://login?token=AQ".to_string(),
                    expires_unix: 1,
                },
            },
            WorkerUpdate::NamespaceSwitchFailed {
                requested: namespace(),
                active_namespace: Namespace::new("fallback").expect("namespace"),
                message: "switch failed".to_string(),
            },
        ]
    }

    /// An app mid-switch with a phone dialog waiting, so every namespaced update that is
    /// applied leaves a visible trace.
    fn app_awaiting_switch_and_code() -> TuiApp {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.switching_from = Some(Namespace::new("previous").expect("namespace"));
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+1000".to_string(),
        });
        app.auth_pending = true;
        app
    }

    #[test]
    fn updates_for_another_account_change_nothing() {
        let other = Namespace::new("other").expect("namespace");
        let mut stale = namespaced_updates(&other);
        stale.push(WorkerUpdate::EngineEvent(Box::new(
            EngineEvent::TaskAdded {
                task_id: TransferId::new(),
                namespace: other.clone(),
                kind: TransferKind::Download,
                total_bytes: 10,
                destination: None,
            },
        )));
        for upd in stale {
            let mut app = app_awaiting_switch_and_code();
            let before = format!("{app:?}");
            let label = format!("{upd:?}");
            app.apply_worker_update(upd);
            assert_eq!(format!("{app:?}"), before, "{label}");
        }
    }

    #[test]
    fn updates_for_the_active_account_confirm_a_pending_switch() {
        for upd in namespaced_updates(&Namespace::default()) {
            let mut app = app_awaiting_switch_and_code();
            let label = format!("{upd:?}");
            app.apply_worker_update(upd);
            assert!(app.switching_from.is_none(), "{label}");
        }
    }

    const fn user_peer_or_chan(is_chan: bool) -> PeerRefData {
        PeerRefData {
            id: 2001,
            kind: if is_chan {
                PeerIdKind::Channel
            } else {
                PeerIdKind::User
            },
            access_hash: Some(if is_chan { 22 } else { 11 }),
        }
    }
}
