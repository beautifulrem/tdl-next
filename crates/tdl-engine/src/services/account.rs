use std::time::Duration;

use serde::{Deserialize, Serialize};
use tdl_core::Namespace;
use tdl_storage::NamespaceRecord;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::transfer_lock::{ExclusiveTransferLock, account_lock_path, try_exclusive_transfer_lock};

/// Non-secret persisted account summary for a namespace.
///
/// Intentionally separate from [`NamespaceRecord`] so internal persistence fields
/// (`secret_ref`, `created_at_ms`) cannot serialize into CLI/JSON output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub namespace: Namespace,
    pub app_kind: String,
    pub api_id: Option<i32>,
    pub home_dc: i32,
    pub user_id: Option<i64>,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
    pub updated_at_ms: i64,
}

impl From<NamespaceRecord> for AccountSummary {
    fn from(rec: NamespaceRecord) -> Self {
        let NamespaceRecord {
            namespace,
            app_kind,
            api_id,
            home_dc,
            user_id,
            username,
            first_name,
            last_name,
            is_bot,
            secret_ref: _,
            created_at_ms: _,
            updated_at_ms,
        } = rec;
        Self {
            namespace,
            app_kind,
            api_id,
            home_dc,
            user_id,
            username,
            first_name,
            last_name,
            is_bot,
            updated_at_ms,
        }
    }
}

/// Result of logging out and purging a namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutSummary {
    pub namespace: Namespace,
    pub remote_logged_out: bool,
    pub local_purged: bool,
}

impl LogoutSummary {
    /// Plain-language headline for CLI and TUI logout receipts.
    pub fn headline(&self) -> String {
        format!("Logged out of namespace '{}'", self.namespace)
    }

    /// Plain-language detail clauses describing remote revocation and local cleanup.
    pub fn detail_clauses(&self) -> Vec<&'static str> {
        let mut clauses = Vec::with_capacity(2);
        clauses.push(if self.remote_logged_out {
            "Telegram session ended"
        } else {
            "local only"
        });
        if self.local_purged {
            clauses.push("local data removed");
        }
        clauses
    }

    /// Concise single-line plain-language summary for status banners.
    pub fn plain_summary(&self) -> String {
        format!("{} ({})", self.headline(), self.detail_clauses().join(", "))
    }
}

/// Lists authenticated namespaces (joining SQLite `namespaces` and `SecretStore`,
/// excluding secretless placeholders).
pub async fn list_local_accounts(
    storage: &tdl_storage::StorageHandle,
    secrets: &tdl_storage::SecretStore,
) -> Result<(Vec<AccountSummary>, Vec<String>), EngineError> {
    let (profiles, warnings) = storage.list_session_profiles_with_warnings(secrets).await?;
    Ok((
        profiles.into_iter().map(AccountSummary::from).collect(),
        warnings,
    ))
}

/// Formats account summaries as a plain-text table without ANSI escapes.
pub fn format_accounts_table(accounts: &[AccountSummary]) -> String {
    let mut lines = Vec::with_capacity(accounts.len() + 2);
    lines.push(format!(
        "{:<16} {:<10} {:<14} {:<16} {:<8}",
        "NAMESPACE", "APP", "USER_ID", "USERNAME", "HOME_DC"
    ));
    lines.push("-".repeat(68));
    for a in accounts {
        let uid = a
            .user_id
            .map_or_else(|| "-".to_string(), |id| id.to_string());
        let app_kind = tdl_core::text::sanitize_single_line(&a.app_kind);
        let uname = a
            .username
            .as_deref()
            .map_or_else(|| "-".to_string(), tdl_core::text::sanitize_single_line);
        lines.push(format!(
            "{:<16} {:<10} {:<14} {:<16} {:<8}",
            a.namespace.as_str(),
            app_kind,
            uid,
            uname,
            a.home_dc
        ));
    }
    lines.join("\n")
}

/// Formats account summaries as pretty JSON array (`[]` when empty).
pub fn format_accounts_json(accounts: &[AccountSummary]) -> Result<String, EngineError> {
    super::format_json_pretty(accounts, "accounts")
}

/// Formats account summaries as JSONL (one JSON object per line).
pub fn format_accounts_jsonl(accounts: &[AccountSummary]) -> Result<String, EngineError> {
    super::format_jsonl(accounts, "account")
}

/// Fills in the active namespace's username and display name from Telegram when they were
/// never recorded (as after a Telegram Desktop `tdata` import).
pub(crate) async fn backfill_profile(engine: &EngineHandle) -> Result<(), EngineError> {
    let ns = &engine.config().app.namespace;
    let Some(rec) = engine.storage().get_namespace(ns).await? else {
        return Ok(());
    };
    if rec.user_id.is_none() || rec.username.is_some() || rec.first_name.is_some() {
        return Ok(());
    }
    let Some(user) = engine.backend().get_self_user().await? else {
        return Ok(());
    };
    engine
        .storage()
        .backfill_profile(ns, user, tdl_core::now_unix_ms())
        .await?;
    Ok(())
}

pub(crate) enum Removal<'a> {
    Logout(Option<&'a tdl_storage::SessionRevision>),
    EmptyProfile(&'a tdl_storage::SessionRevision),
}

/// Logs out `namespace` (defaulting to `engine.config().app.namespace`):
/// calls `backend.log_out()` under a bounded `<= 5s` timeout when `target_ns` matches the
/// active engine namespace, emits `EngineEvent::LogNotice` on remote failure/timeout rather than
/// failing, and purges local state unless the session changed in the meantime.
pub(crate) async fn logout(
    engine: &EngineHandle,
    namespace: Option<&Namespace>,
    expected: Option<&tdl_storage::SessionRevision>,
) -> Result<LogoutSummary, EngineError> {
    let target = namespace.unwrap_or(&engine.config().app.namespace);
    try_remove(engine, target, Removal::Logout(expected))
        .await?
        .ok_or_else(|| {
            EngineError::InvalidInput(format!(
                "namespace '{target}' has an active transfer or logout; try again once it finishes"
            ))
        })
}

/// Lock contention happens before any mutation. Keep it distinct from failures
/// that could leave the installed backend out of sync with the account.
pub(crate) async fn try_remove(
    engine: &EngineHandle,
    namespace: &Namespace,
    removal: Removal<'_>,
) -> Result<Option<LogoutSummary>, EngineError> {
    let lock = account_lock_path(engine.storage(), engine.config(), namespace);
    let ExclusiveTransferLock::Acquired(guard) = try_exclusive_transfer_lock(lock).await? else {
        return Ok(None);
    };
    let target_ns = namespace.clone();
    let revision = engine.checked_revision(&target_ns).await?;
    let expected = match removal {
        Removal::Logout(expected) => expected,
        Removal::EmptyProfile(expected) => Some(expected),
    };
    if expected.is_some_and(|observed| observed != &revision) {
        return Err(EngineError::InvalidInput(format!(
            "session for namespace '{target_ns}' changed. Refresh the account list and confirm again"
        )));
    }
    if matches!(removal, Removal::EmptyProfile(_)) {
        // Recovery confirmed only local cleanup. Never send auth.logOut here.
        let engine = engine.clone();
        tokio::spawn(async move {
            let _guard = guard;
            engine
                .storage()
                .purge_empty_profile(engine.secrets(), revision)
                .await
        })
        .await
        .map_err(|err| EngineError::Io(format!("profile cleanup task failed: {err}")))??;
        return Ok(Some(LogoutSummary {
            namespace: target_ns,
            remote_logged_out: false,
            local_purged: true,
        }));
    }
    let in_sqlite = engine.storage().get_namespace(&target_ns).await?.is_some();
    let secrets = engine.secrets().clone();
    let ns_probe = target_ns.clone();
    let in_secrets = tokio::task::spawn_blocking(move || {
        secrets
            .list_account_namespaces()
            .map(|list| list.iter().any(|ns| ns == &ns_probe))
    })
    .await
    .map_err(|e| EngineError::Io(format!("secret store task panicked: {e}")))??;
    if !in_sqlite && !in_secrets {
        return Err(EngineError::NotFound(format!(
            "account namespace '{}' not found",
            target_ns
        )));
    }

    let mut remote_logged_out = false;
    if target_ns == engine.config().app.namespace {
        let timeout = engine
            .config()
            .app
            .reconnect_timeout
            .unwrap_or(Duration::from_secs(5))
            .min(Duration::from_secs(5));
        match tokio::time::timeout(timeout, engine.backend().log_out()).await {
            Ok(Ok(())) => {
                remote_logged_out = true;
            }
            Ok(Err(err)) => {
                engine.bus().warn(format!(
                        "remote auth.logOut failed for namespace '{target_ns}': {err}; purging local state"
                    ));
            }
            Err(_) => {
                engine.bus().warn(format!(
                        "remote auth.logOut timed out after {}ms for namespace '{target_ns}'; purging local state",
                        timeout.as_millis()
                    ));
            }
        }
    } else {
        engine.bus().warn(format!(
            "remote session for namespace '{target_ns}' was not revoked; purging local state"
        ));
    }

    let engine = engine.clone();
    tokio::spawn(async move {
        let _guard = guard;
        engine
            .storage()
            .purge_session(engine.secrets(), revision)
            .await
    })
    .await
    .map_err(|err| EngineError::Io(format!("logout cleanup task failed: {err}")))??;

    Ok(Some(LogoutSummary {
        namespace: target_ns,
        remote_logged_out,
        local_purged: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::{AccountSummary, format_accounts_json};
    use tdl_core::Namespace;
    use tdl_storage::NamespaceRecord;

    #[test]
    fn account_summary_projection_excludes_secret_ref() {
        let mut rec = NamespaceRecord::new(
            Namespace::new("work").expect("ns"),
            "desktop",
            Some(2040),
            2,
            1_700_000_000_000,
        );
        rec.secret_ref = Some("secret://sensitive-keyring-id".to_string());
        let summary = AccountSummary::from(rec);
        let json = format_accounts_json(&[summary]).expect("json");
        assert!(!json.contains("secret_ref"));
        assert!(!json.contains("sensitive-keyring-id"));
        assert!(json.contains("\"namespace\": \"work\""));
    }
}
