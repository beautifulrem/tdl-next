use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tdl_core::Namespace;
use tdl_storage::NamespaceRecord;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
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

/// Lists authenticated namespaces (joining SQLite `namespaces` and `SecretStore`,
/// excluding secretless placeholders).
pub(crate) async fn list_accounts(
    engine: &EngineHandle,
) -> Result<Vec<AccountSummary>, EngineError> {
    let records = engine.storage().list_namespaces().await?;
    let secrets = engine.secrets().clone();
    let secret_namespaces: HashSet<Namespace> =
        tokio::task::spawn_blocking(move || secrets.list_account_namespaces())
            .await
            .map_err(|e| EngineError::Io(format!("secret store task panicked: {e}")))??
            .into_iter()
            .collect();

    Ok(records
        .into_iter()
        .filter(|rec| secret_namespaces.contains(&rec.namespace))
        .map(AccountSummary::from)
        .collect())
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
        .backfill_profile(ns, user, crate::scheduler::now_unix_ms())
        .await?;
    Ok(())
}

/// Logs out `namespace` (defaulting to `engine.config().app.namespace`):
/// calls `backend.log_out()` under a bounded `<= 5s` timeout when `target_ns` matches the
/// active engine namespace, emits `EngineEvent::LogNotice` on remote failure/timeout rather than
/// failing, and purges local state unless the session changed in the meantime.
pub(crate) async fn logout(
    engine: &EngineHandle,
    namespace: Option<&Namespace>,
) -> Result<LogoutSummary, EngineError> {
    let target_ns = namespace
        .cloned()
        .unwrap_or_else(|| engine.config().app.namespace.clone());

    let lock = account_lock_path(engine.storage(), engine.config(), &target_ns);
    let ExclusiveTransferLock::Acquired(guard) = try_exclusive_transfer_lock(lock).await? else {
        return Err(EngineError::InvalidInput(format!(
            "namespace '{target_ns}' has an active transfer or logout; try again once it finishes"
        )));
    };
    let revision = engine.checked_revision(&target_ns).await?;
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
                engine.bus().emit(EngineEvent::LogNotice {
                    level: NoticeLevel::Warn,
                    task_id: None,
                    message: format!(
                        "remote auth.logOut failed for namespace '{target_ns}': {err}; purging local state"
                    ),
                });
            }
            Err(_) => {
                engine.bus().emit(EngineEvent::LogNotice {
                    level: NoticeLevel::Warn,
                    task_id: None,
                    message: format!(
                        "remote auth.logOut timed out after {}ms for namespace '{target_ns}'; purging local state",
                        timeout.as_millis()
                    ),
                });
            }
        }
    } else {
        engine.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            task_id: None,
            message: format!(
                "remote session for namespace '{target_ns}' was not revoked; purging local state"
            ),
        });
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

    Ok(LogoutSummary {
        namespace: target_ns,
        remote_logged_out,
        local_purged: true,
    })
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
