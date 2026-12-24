use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use tdl_protocol::FileHashEntry;

/// Action taken when a [`GenericFaultRule`] matches an incoming RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericFaultAction {
    #[serde(alias = "RpcError")]
    RpcError,
    #[serde(alias = "TcpReset")]
    TcpReset,
    #[serde(alias = "Stall")]
    Stall,
    #[serde(alias = "CdnReuploadNeeded")]
    CdnReuploadNeeded,
    #[serde(alias = "Pass")]
    Pass,
}

impl GenericFaultAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RpcError => "rpc_error",
            Self::TcpReset => "tcp_reset",
            Self::Stall => "stall",
            Self::CdnReuploadNeeded => "cdn_reupload_needed",
            Self::Pass => "pass",
        }
    }
}

fn default_generic_remaining() -> Option<usize> {
    Some(1)
}

fn default_generic_code() -> i32 {
    420
}

fn default_generic_message() -> String {
    "FLOOD_WAIT_1".to_string()
}

/// Generic FIFO fault rule matching an RPC by name, optional DC ID, optional file ID, and optional participant filter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GenericFaultRule {
    pub rpc_name: String,
    #[serde(default)]
    pub dc_id: Option<i32>,
    #[serde(default)]
    pub file_id: Option<i64>,
    #[serde(default)]
    pub participant_filter: Option<String>,
    pub action: GenericFaultAction,
    #[serde(default = "default_generic_remaining")]
    pub remaining: Option<usize>,
    #[serde(default = "default_generic_code")]
    pub code: i32,
    #[serde(default = "default_generic_message")]
    pub message: String,
    #[serde(default)]
    pub stall_ms: u64,
    #[serde(default)]
    pub then_rules: Vec<GenericFaultRule>,
}

impl GenericFaultRule {
    /// Apply one action to the next matching RPC, using the wire format defaults.
    pub fn new(rpc_name: &str, action: GenericFaultAction) -> Self {
        Self {
            rpc_name: rpc_name.into(),
            action,
            dc_id: None,
            file_id: None,
            participant_filter: None,
            remaining: default_generic_remaining(),
            code: default_generic_code(),
            message: default_generic_message(),
            stall_ms: 0,
            then_rules: Vec::new(),
        }
    }
}

/// Fault-injection rules applied by [`super::MockTelegramCluster`].
#[derive(Debug, Clone, Default)]
pub struct FaultRule {
    pub chunk_delay: Option<Duration>,
    pub upload_delay: Option<Duration>,
    pub migrate_file_to_dc: HashMap<i64, i32>,
    pub expired_file_refs: HashSet<Vec<u8>>,
    pub expired_peer_photos: HashSet<i64>,
    pub next_flood_wait: Option<(u32, bool)>,
    pub next_forward_flood_waits: Vec<(u32, bool)>,
    pub next_send_media_flood_waits: Vec<(u32, bool)>,
    /// Return only the first N message IDs for the next album or forward.
    pub next_receipt_len: Option<usize>,
    pub constructor_flood_waits: HashMap<u32, Vec<(u32, bool)>>,
    pub next_takeout_init_delay: Option<u32>,
    pub next_slowmode_wait: Option<u32>,
    pub drop_tcp_after_get_file_requests: Option<usize>,
    pub drop_tcp_after_save_part_requests: Option<usize>,
    pub stall_next_get_file: Option<Duration>,
    pub stall_next_cdn_get_file: Option<Duration>,
    pub non_static_dc_options: bool,
    pub ignore_alt_videos: bool,
    pub chat_forwards_restricted: bool,
    pub drop_author_forbidden: bool,
    pub chat_write_forbidden: bool,
    pub chat_admin_required_filters: HashSet<String>,
    pub cdn_redirect_files: HashSet<i64>,
    pub require_reupload_once: bool,
    pub evict_cdn_auth_key_once: bool,
    pub tamper_cdn_offsets: HashSet<i64>,
    pub truncate_cdn_offsets: HashMap<i64, usize>,
    pub omit_cdn_hashes: bool,
    pub partial_cdn_hashes_max_blocks: Option<usize>,
    pub omit_cdn_hashes_from_offset: Option<i64>,
    pub custom_cdn_hashes: Option<Vec<FileHashEntry>>,
    pub generic_rules: Vec<GenericFaultRule>,
    pub triggered_history: Vec<String>,
}

/// Thread-safe handle to mutate fault-injection rules at runtime.
#[derive(Debug, Clone, Default)]
pub struct FaultScript {
    pub(super) inner: Arc<Mutex<FaultRule>>,
}

impl FaultScript {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn update(&self, f: impl FnOnce(&mut FaultRule)) {
        let mut guard = self.inner.lock().await;
        f(&mut guard);
    }

    pub async fn snapshot(&self) -> FaultRule {
        self.inner.lock().await.clone()
    }

    /// Clears all active fault rules while preserving `triggered_history` unless `clear_history` is true.
    pub async fn clear_rules(&self, clear_history: bool) {
        let mut guard = self.inner.lock().await;
        let preserved_history = if clear_history {
            Vec::new()
        } else {
            std::mem::take(&mut guard.triggered_history)
        };
        *guard = FaultRule {
            triggered_history: preserved_history,
            ..FaultRule::default()
        };
    }

    pub(super) async fn match_generic(
        &self,
        rpc_name: &str,
        dc_id: i32,
        req_file_id: Option<i64>,
        participant_bucket: Option<&str>,
    ) -> Option<GenericFaultRule> {
        let mut faults = self.inner.lock().await;
        let match_idx = faults.generic_rules.iter().position(|rule| {
            (rule.rpc_name == rpc_name || rule.rpc_name == "*")
                && rule.dc_id.is_none_or(|d| d == dc_id)
                && rule.file_id.is_none_or(|fid| req_file_id == Some(fid))
                && rule.participant_filter.as_deref().is_none_or(|pf| {
                    participant_bucket.is_some_and(|bucket| {
                        pf.split(',')
                            .any(|part| part.trim().eq_ignore_ascii_case(bucket))
                    })
                })
        })?;

        // A chained rule is queued once, when a finite rule expires or an
        // unlimited rule first fires. Keep the chain out of the returned clone.
        let rules = &mut faults.generic_rules;
        let current = &mut rules[match_idx];
        let mut follow_up = std::mem::take(&mut current.then_rules);
        let rule = match current.remaining {
            Some(0 | 1) => rules.remove(match_idx),
            Some(n) => {
                let fired = current.clone();
                current.remaining = Some(n - 1);
                current.then_rules = std::mem::take(&mut follow_up);
                fired
            }
            None => current.clone(),
        };
        rules.extend(follow_up);
        faults.triggered_history.push(format!(
            "{rpc_name}@{dc_id}:{}:{}",
            rule.action.as_str(),
            rule.message
        ));
        Some(rule)
    }

    pub(super) async fn pop_constructor_flood_wait(&self, cid: u32) -> Option<String> {
        let mut faults = self.inner.lock().await;
        let queue = faults.constructor_flood_waits.get_mut(&cid)?;
        if queue.is_empty() {
            return None;
        }
        let (secs, premium) = queue.remove(0);
        Some(format_flood_wait_message(secs, premium))
    }
}

pub(super) fn format_flood_wait_message(secs: u32, premium: bool) -> String {
    if premium {
        format!("FLOOD_PREMIUM_WAIT_{secs}")
    } else {
        format!("FLOOD_WAIT_{secs}")
    }
}
