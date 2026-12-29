use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tdl_core::{AppConfig, StorageKind};
use tdl_protocol::ProxyConfig;
use tdl_storage::{
    LATEST_SCHEMA_VERSION, SecretBackendKind, inspect_data_dir_preflight, verify_strict_db_files,
};

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::DcPoolTelemetry;

/// Redacted proxy configuration summary (never includes credentials or CA key material).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedProxyReport {
    pub kind: String,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub has_auth: bool,
    pub tls: bool,
    pub tls_verify: bool,
    pub custom_ca_configured: bool,
    pub custom_ca_readable: Option<bool>,
}

/// Redacted application configuration summary for `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedConfigReport {
    pub namespace: String,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub data_dir: PathBuf,
    pub storage_kind: String,
    pub app_kind: String,
    pub api_id: i32,
    pub threads: usize,
    pub limit: usize,
    pub pool_size: usize,
    pub part_size: i32,
    pub reconnect_timeout_ms: Option<u64>,
    pub proxy: RedactedProxyReport,
    pub ntp_server: Option<String>,
    pub mtproto_endpoint: Option<String>,
    pub update_base_url: Option<String>,
}

/// SQLite persistence and permissions diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDiagnostics {
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub db_path: PathBuf,
    pub db_strict_perms_ok: bool,
    pub db_perm_error: Option<String>,
    pub integrity_check: String,
    pub journal_mode: String,
    pub schema_version: u32,
    pub pending_overlay_bitmaps: usize,
    pub total_writes: u64,
    pub wal_checkpoint_count: u64,
    pub namespaces_count: usize,
}

/// Secret store backend diagnostics (zero secret values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretDiagnostics {
    pub active_backend: String,
    pub keyring_probe_ok: bool,
    pub fallback_reason: Option<String>,
    pub stored_accounts_count: usize,
    #[serde(default)]
    pub store_error: Option<String>,
}

/// SNTP offset measurements from startup and an optional fresh probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NtpDiagnostics {
    pub configured_server: Option<String>,
    pub cached_offset_ms: Option<i64>,
    pub probe_server: Option<String>,
    pub probe_offset_ms: Option<i64>,
    pub probe_error: Option<String>,
}

/// DC topology and MTProto connectivity diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectivityDiagnostics {
    pub home_dc: i32,
    pub primary_dc_count: usize,
    pub media_only_dc_count: usize,
    pub cdn_dc_count: usize,
    pub dc_options_ok: bool,
    pub dc_options_error: Option<String>,
}

/// Complete secret-free diagnostics snapshot returned by `doctor_diagnostics`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub version: String,
    pub healthy: bool,
    pub config: RedactedConfigReport,
    pub storage: StorageDiagnostics,
    pub secrets: SecretDiagnostics,
    pub pool: DcPoolTelemetry,
    pub ntp: NtpDiagnostics,
    pub connectivity: ConnectivityDiagnostics,
}

const VERSION_MISMATCH_RECOVERY_HINT: &str = "Upgrade `tdln` to a newer version, or restore a pre-upgrade backup with `tdln recover` into a clean data directory.";

/// Performs a read-only, non-mutating pre-flight check of `tdln.sqlite` and `vault.enc`
/// before full engine bootstrap. Returns `Ok(Some(DoctorReport))` with `healthy: false`
/// when a newer SQLite schema or unsupported vault KDF version is detected, or `Ok(None)`
/// when normal engine bootstrap should proceed.
pub async fn doctor_preflight_diagnostics(
    app: &AppConfig,
) -> Result<Option<DoctorReport>, EngineError> {
    let data_dir = app.data_dir.clone();
    let namespace = app.namespace.clone();
    let ca_path = app.custom_ca_pem_path.clone();
    let (preflight, custom_ca_readable) = tokio::task::spawn_blocking(move || {
        let preflight = inspect_data_dir_preflight(&data_dir, &namespace);
        let ca_ok = ca_path
            .as_ref()
            .map(|p| tdl_core::read_bounded_ca_pem(p).is_ok());
        (preflight, ca_ok)
    })
    .await
    .map_err(|e| EngineError::Io(format!("doctor preflight probe panicked: {e}")))?;

    let preflight = preflight?;
    if !preflight.has_version_mismatch() {
        return Ok(None);
    }

    let config = build_redacted_config_report(app, custom_ca_readable);

    let integrity_check = if let Some(found) = preflight.unsupported_schema_version {
        format!(
            "unsupported schema version v{found} (supported: v{LATEST_SCHEMA_VERSION}); {VERSION_MISMATCH_RECOVERY_HINT}"
        )
    } else if preflight.db_exists {
        "skipped (pre-flight version check)".to_string()
    } else {
        "not initialized".to_string()
    };

    let storage = StorageDiagnostics {
        db_path: preflight.db_path,
        db_strict_perms_ok: preflight.db_strict_perms_ok,
        db_perm_error: preflight.db_perm_error,
        integrity_check,
        journal_mode: preflight.journal_mode,
        schema_version: preflight.schema_version,
        pending_overlay_bitmaps: 0,
        total_writes: 0,
        wal_checkpoint_count: 0,
        namespaces_count: 0,
    };

    let secrets = if let Some(found) = preflight.unsupported_vault_kdf {
        SecretDiagnostics {
            active_backend: "encrypted_file".to_string(),
            keyring_probe_ok: false,
            fallback_reason: Some("pre-flight vault header inspection".to_string()),
            stored_accounts_count: 0,
            store_error: Some(format!(
                "unsupported secret vault KDF version {found}; {VERSION_MISMATCH_RECOVERY_HINT}"
            )),
        }
    } else {
        SecretDiagnostics {
            active_backend: "unknown".to_string(),
            keyring_probe_ok: false,
            fallback_reason: Some(
                "skipped due to incompatible database schema version".to_string(),
            ),
            stored_accounts_count: 0,
            store_error: None,
        }
    };

    let ntp = NtpDiagnostics {
        configured_server: app.ntp_server.clone(),
        cached_offset_ms: None,
        probe_server: None,
        probe_offset_ms: None,
        probe_error: None,
    };

    let connectivity = ConnectivityDiagnostics {
        home_dc: 0,
        primary_dc_count: 0,
        media_only_dc_count: 0,
        cdn_dc_count: 0,
        dc_options_ok: false,
        dc_options_error: Some("skipped due to incompatible local storage version".to_string()),
    };

    Ok(Some(DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        healthy: false,
        config,
        storage,
        secrets,
        pool: DcPoolTelemetry::default(),
        ntp,
        connectivity,
    }))
}

fn build_redacted_config_report(
    app: &AppConfig,
    custom_ca_readable: Option<bool>,
) -> RedactedConfigReport {
    let proxy = redact_proxy_report(app, custom_ca_readable);

    let storage_kind = match app.storage.kind {
        StorageKind::Sqlite => "sqlite",
    }
    .to_string();

    RedactedConfigReport {
        namespace: app.namespace.as_str().to_string(),
        data_dir: app.data_dir.clone(),
        storage_kind,
        app_kind: app.app_profile.kind_label().to_string(),
        api_id: app.app_profile.api_id(),
        threads: app.threads,
        limit: app.limit,
        pool_size: app.pool_size,
        part_size: app.part_size,
        reconnect_timeout_ms: app
            .reconnect_timeout
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        proxy,
        ntp_server: app.ntp_server.clone(),
        mtproto_endpoint: app.mtproto_endpoint.map(|a| a.to_string()),
        update_base_url: app
            .update_base_url
            .as_deref()
            .map(tdl_core::redact_url_credentials),
    }
}

pub(crate) async fn doctor_diagnostics(
    engine: &EngineHandle,
    ntp_probe: Option<&str>,
) -> Result<DoctorReport, EngineError> {
    let ca_path = engine.config().app.custom_ca_pem_path.clone();
    let db_path_probe = engine.storage().db_path().to_path_buf();
    let secrets_handle = engine.secrets().clone();
    let (custom_ca_readable, (db_strict_perms_ok, db_perm_error), secrets) =
        tokio::task::spawn_blocking(move || {
            let ca_ok = ca_path
                .as_ref()
                .map(|p| tdl_core::read_bounded_ca_pem(p).is_ok());
            let db_perms = match verify_strict_db_files(&db_path_probe) {
                Ok(()) => (true, None),
                Err(e) => (false, Some(e.to_string())),
            };
            let secret_status = secrets_handle.status();
            let (stored_accounts_count, store_error) =
                match secrets_handle.list_account_namespaces() {
                    Ok(v) => (v.len(), None),
                    Err(e) => (0, Some(e.to_string())),
                };
            let secret_diag = SecretDiagnostics {
                active_backend: match secret_status.active_backend {
                    SecretBackendKind::OsKeyring => "os_keyring".to_string(),
                    SecretBackendKind::EncryptedFile => "encrypted_file".to_string(),
                },
                keyring_probe_ok: secret_status.keyring_probe_ok,
                fallback_reason: secret_status.reason.clone(),
                stored_accounts_count,
                store_error,
            };
            (ca_ok, db_perms, secret_diag)
        })
        .await
        .map_err(|e| EngineError::Io(format!("doctor blocking probe panicked: {e}")))?;

    let config = build_redacted_config_report(&engine.config().app, custom_ca_readable);

    let storage = probe_storage_diagnostics(engine, db_strict_perms_ok, db_perm_error).await?;

    let pool = engine.pool_metrics().await;
    let ntp = probe_ntp_diagnostics(engine, ntp_probe).await;
    let connectivity = probe_connectivity_diagnostics(engine).await;

    let healthy = storage.db_strict_perms_ok
        && storage.integrity_check.eq_ignore_ascii_case("ok")
        && secrets.store_error.is_none()
        && custom_ca_readable != Some(false)
        && ntp.probe_error.is_none()
        && connectivity.dc_options_ok;

    Ok(DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        healthy,
        config,
        storage,
        secrets,
        pool,
        ntp,
        connectivity,
    })
}

fn format_corrupt_detail(detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ok") {
        "corrupted".to_string()
    } else {
        trimmed.to_string()
    }
}

fn record_storage_probe_error(
    integrity_check: &mut String,
    err: tdl_storage::StorageError,
) -> Result<(), EngineError> {
    match err {
        tdl_storage::StorageError::DatabaseCorrupted(detail)
        | tdl_storage::StorageError::Sqlite(detail) => {
            if integrity_check.eq_ignore_ascii_case("ok") {
                *integrity_check = format_corrupt_detail(&detail);
            }
            Ok(())
        }
        other => Err(other.into()),
    }
}

async fn probe_storage_diagnostics(
    engine: &EngineHandle,
    db_strict_perms_ok: bool,
    db_perm_error: Option<String>,
) -> Result<StorageDiagnostics, EngineError> {
    let s = engine.storage();
    let metrics = s.metrics();
    let mut integrity_check = match s.integrity_check().await {
        Ok(v) => v,
        Err(
            tdl_storage::StorageError::DatabaseCorrupted(detail)
            | tdl_storage::StorageError::Sqlite(detail),
        ) => format_corrupt_detail(&detail),
        Err(e) => return Err(e.into()),
    };
    let journal_mode = match s.journal_mode().await {
        Ok(v) => v,
        Err(e) => {
            record_storage_probe_error(&mut integrity_check, e)?;
            "unknown".to_string()
        }
    };
    let schema_version = match s.schema_version().await {
        Ok(v) => v,
        Err(e) => {
            record_storage_probe_error(&mut integrity_check, e)?;
            0
        }
    };
    let namespaces_count = match s.list_namespaces().await {
        Ok(v) => v.len(),
        Err(e) => {
            record_storage_probe_error(&mut integrity_check, e)?;
            0
        }
    };
    Ok(StorageDiagnostics {
        db_path: s.db_path().to_path_buf(),
        db_strict_perms_ok,
        db_perm_error,
        integrity_check,
        journal_mode,
        schema_version,
        pending_overlay_bitmaps: metrics.pending_overlay_bitmaps,
        total_writes: metrics.total_writes,
        wal_checkpoint_count: metrics.wal_checkpoint_count,
        namespaces_count,
    })
}

fn redact_proxy_report(app: &AppConfig, custom_ca_readable: Option<bool>) -> RedactedProxyReport {
    let (host, port) = app.proxy.host_port().unzip();
    let mut report = RedactedProxyReport {
        kind: app.proxy.scheme().into(),
        host: host.map(str::to_owned),
        port,
        has_auth: match &app.proxy {
            ProxyConfig::Direct => false,
            ProxyConfig::Socks5 {
                username, password, ..
            }
            | ProxyConfig::HttpConnect {
                username, password, ..
            } => username.is_some() || password.is_some(),
        },
        tls: false,
        tls_verify: true,
        custom_ca_configured: app.custom_ca_pem_path.is_some(),
        custom_ca_readable,
    };
    if let ProxyConfig::HttpConnect {
        tls,
        tls_verify,
        custom_ca_pem,
        ..
    } = &app.proxy
    {
        report.tls = *tls;
        report.tls_verify = *tls_verify;
        report.custom_ca_configured |= custom_ca_pem.is_some();
    }
    report
}

async fn probe_ntp_diagnostics(engine: &EngineHandle, ntp_probe: Option<&str>) -> NtpDiagnostics {
    let (probe_server, probe_offset_ms, probe_error) = match ntp_probe.map(str::trim) {
        Some(server) if !server.is_empty() => match engine.backend().ntp_offset(server).await {
            Ok(ms) => (Some(server.to_string()), Some(ms), None),
            Err(e) => (Some(server.to_string()), None, Some(e.to_string())),
        },
        _ => (None, None, None),
    };
    NtpDiagnostics {
        configured_server: engine.config().app.ntp_server.clone(),
        cached_offset_ms: engine.ntp_offset_ms(),
        probe_server,
        probe_offset_ms,
        probe_error,
    }
}

async fn probe_connectivity_diagnostics(engine: &EngineHandle) -> ConnectivityDiagnostics {
    let home_dc = engine.backend().home_dc();
    match engine.backend().dc_options().await {
        Ok(table) => {
            // A key-only restore can leave the home DC without an address
            // even though the table still contains other data centers.
            let reachable_target = engine.config().app.mtproto_endpoint.is_some()
                || table.primary_addr(home_dc, false).is_some();
            ConnectivityDiagnostics {
                home_dc,
                primary_dc_count: distinct_dc_count(&table.primary_v4, &table.primary_v6),
                media_only_dc_count: distinct_dc_count(&table.media_only_v4, &table.media_only_v6),
                cdn_dc_count: distinct_dc_count(&table.cdn_v4, &table.cdn_v6),
                dc_options_ok: reachable_target,
                dc_options_error: (!reachable_target)
                    .then(|| format!("no usable primary address for home DC {home_dc}")),
            }
        }
        Err(e) => ConnectivityDiagnostics {
            home_dc,
            primary_dc_count: 0,
            media_only_dc_count: 0,
            cdn_dc_count: 0,
            dc_options_ok: false,
            dc_options_error: Some(e.to_string()),
        },
    }
}

fn distinct_dc_count(
    v4: &std::collections::HashMap<i32, std::net::SocketAddr>,
    v6: &std::collections::HashMap<i32, std::net::SocketAddr>,
) -> usize {
    v4.len() + v6.keys().filter(|k| !v4.contains_key(*k)).count()
}

/// Formats a [`DoctorReport`] as plain human-readable text without ANSI escapes or secrets.
pub fn format_doctor_table(report: &DoctorReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!("TDL Next Doctor v{}", report.version));
    lines.push(format!(
        "Status: {}",
        if report.healthy { "OK" } else { "WARN" }
    ));
    lines.push(format!(
        "Namespace: {} (app={}, api_id={})",
        report.config.namespace, report.config.app_kind, report.config.api_id
    ));
    lines.push(format!(
        "Storage: {} ({}, journal={}, schema=v{}, integrity={}, strict_perms={})",
        tdl_core::text::sanitize_single_line(&report.storage.db_path.display().to_string()),
        report.config.storage_kind,
        report.storage.journal_mode,
        report.storage.schema_version,
        tdl_core::text::sanitize_single_line(&report.storage.integrity_check),
        report.storage.db_strict_perms_ok
    ));
    lines.push(format!(
        "Secrets: backend={}, keyring_ok={}, accounts={}{}",
        report.secrets.active_backend,
        report.secrets.keyring_probe_ok,
        report.secrets.stored_accounts_count,
        report
            .secrets
            .store_error
            .as_deref()
            .map(|e| format!(" [error: {}]", tdl_core::text::sanitize_single_line(e)))
            .unwrap_or_default()
    ));
    lines.push(format!(
        "Proxy: {} (auth={}, tls={}, tls_verify={}, custom_ca={})",
        report.config.proxy.kind,
        report.config.proxy.has_auth,
        report.config.proxy.tls,
        report.config.proxy.tls_verify,
        report.config.proxy.custom_ca_configured
    ));
    lines.push(format!(
        "Pool: lanes={}, in_flight={}, cooldowns={}",
        report.pool.total_lanes,
        report.pool.total_in_flight,
        report.pool.active_cooldowns.len()
    ));
    let conn = &report.connectivity;
    lines.push(format!(
        "Connectivity: home_dc={}, primary_dcs={}, media_dcs={}, cdn_dcs={}{}",
        conn.home_dc,
        conn.primary_dc_count,
        conn.media_only_dc_count,
        conn.cdn_dc_count,
        conn.dc_options_error
            .as_deref()
            .map(|e| format!(", error={}", tdl_core::text::sanitize_single_line(e)))
            .unwrap_or_default()
    ));
    if let Some(ref srv) = report.ntp.probe_server {
        let clean_srv = tdl_core::text::sanitize_single_line(srv);
        lines.push(format!(
            "NTP Probe ({clean_srv}): offset_ms={:?}, error={:?}",
            report.ntp.probe_offset_ms, report.ntp.probe_error
        ));
    }
    let has_schema_mismatch = report.storage.schema_version > LATEST_SCHEMA_VERSION;
    let has_vault_mismatch = report
        .secrets
        .store_error
        .as_deref()
        .is_some_and(|e| e.contains("unsupported secret vault KDF version"));
    if has_schema_mismatch || has_vault_mismatch {
        lines.push(format!("Hint: {VERSION_MISMATCH_RECOVERY_HINT}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;

    use super::*;

    #[test]
    fn distinct_dc_count_unions_v4_and_v6_dc_ids() {
        let v4_addr: SocketAddr = "149.154.167.50:443".parse().expect("v4");
        let v6_addr: SocketAddr = "[2001:67c:4e8:f002::a]:443".parse().expect("v6");
        let v4 = HashMap::from([(1, v4_addr), (2, v4_addr)]);
        let v6 = HashMap::from([(2, v6_addr), (4, v6_addr), (5, v6_addr)]);
        assert_eq!(distinct_dc_count(&v4, &v6), 4);
    }

    #[test]
    fn storage_probe_corruption_helpers_never_report_ok_and_propagate_actor_closed() {
        assert_eq!(format_corrupt_detail(""), "corrupted");
        assert_eq!(format_corrupt_detail("   "), "corrupted");
        assert_eq!(format_corrupt_detail("ok"), "corrupted");
        assert_eq!(format_corrupt_detail(" OK\n"), "corrupted");
        assert_eq!(format_corrupt_detail(" malformed "), "malformed");

        let mut integrity = "ok".to_string();
        record_storage_probe_error(
            &mut integrity,
            tdl_storage::StorageError::Sqlite("database disk image is malformed".to_string()),
        )
        .expect("sqlite error should degrade doctor probe");
        assert_eq!(integrity, "database disk image is malformed");

        // Existing corruption reason is preserved across subsequent secondary query failures.
        record_storage_probe_error(
            &mut integrity,
            tdl_storage::StorageError::DatabaseCorrupted("invalid namespace".to_string()),
        )
        .expect("secondary corruption should not overwrite primary reason");
        assert_eq!(integrity, "database disk image is malformed");

        // Non-corruption lifecycle errors still propagate.
        assert!(matches!(
            record_storage_probe_error(&mut integrity, tdl_storage::StorageError::ActorClosed),
            Err(EngineError::Storage(msg)) if msg.contains("actor")
        ));
    }

    #[tokio::test]
    async fn preflight_doctor_reports_future_schema_without_mutating_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdln.sqlite");
        let future_version = LATEST_SCHEMA_VERSION + 1;
        {
            let conn = rusqlite::Connection::open(&db_path).expect("create db");
            conn.execute_batch(&format!(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE sentinel (id INTEGER PRIMARY KEY);
                 PRAGMA user_version = {future_version};"
            ))
            .expect("set user_version");
        }
        let before = std::fs::read(&db_path).expect("read before");

        let app = AppConfig {
            data_dir: tmp.path().to_path_buf(),
            ..AppConfig::default()
        };
        let report = doctor_preflight_diagnostics(&app)
            .await
            .expect("preflight succeeds")
            .expect("mismatch report");
        assert!(!report.healthy);
        assert_eq!(report.storage.schema_version, future_version);
        assert!(
            report
                .storage
                .integrity_check
                .contains(&format!("v{future_version}"))
        );
        assert!(report.storage.integrity_check.contains("tdln recover"));
        assert!(
            !report
                .storage
                .integrity_check
                .to_ascii_lowercase()
                .contains("corrupt")
        );

        let table = format_doctor_table(&report);
        assert!(table.contains("Status: WARN"), "{table}");
        assert!(
            table.contains(&format!("schema=v{future_version}")),
            "{table}"
        );
        assert!(table.contains("Hint:"), "{table}");
        assert!(table.contains("tdln recover"), "{table}");

        assert_eq!(std::fs::read(&db_path).expect("read after"), before);
        assert!(!tmp.path().join("tdln.sqlite-wal").exists());
        assert!(!tmp.path().join("tdln.sqlite-shm").exists());
    }

    async fn bind_store(data_dir: &std::path::Path, keyring: bool) {
        use tdl_storage::{
            NamespaceRecord, SecretBackendMode, SecretStore, StorageHandle, StorageOptions,
        };
        let ns = tdl_core::Namespace::default();
        let vault =
            SecretStore::open(data_dir, SecretBackendMode::EncryptedFileOnly).expect("vault");
        let reference = vault.secret_ref_for(&ns);
        let mut record = NamespaceRecord::new(ns, "builtin", None, 2, 1);
        record.secret_ref = Some(if keyring {
            reference.replacen("vault:", "keyring:", 1)
        } else {
            reference
        });
        let storage = StorageHandle::open(StorageOptions::in_data_dir(data_dir))
            .await
            .expect("open");
        storage
            .upsert_namespace_profile(record)
            .await
            .expect("bind store");
        storage.shutdown().await.expect("close");
    }

    #[tokio::test]
    async fn preflight_ignores_a_leftover_vault_for_a_keyring_account() {
        let tmp = tempfile::tempdir().expect("tempdir");
        bind_store(tmp.path(), true).await;
        let vault = tmp.path().join("vault.enc");
        std::fs::write(&vault, b"TDLVLT01\x63").expect("vault header");
        let app = AppConfig {
            data_dir: tmp.path().to_owned(),
            ..AppConfig::default()
        };
        // Normal bootstrap will check access to the selected keyring. Its
        // availability must never determine the interpretation of this file.
        assert!(
            doctor_preflight_diagnostics(&app)
                .await
                .expect("probe")
                .is_none()
        );
        assert_eq!(std::fs::read(vault).expect("read"), b"TDLVLT01\x63");
    }

    #[tokio::test]
    async fn preflight_doctor_reports_unsupported_vault_kdf_without_mutating_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        bind_store(tmp.path(), false).await;
        let vault_path = tmp.path().join("vault.enc");
        let mut raw = Vec::with_capacity(8 + 1 + 32 + 12 + 16);
        raw.extend_from_slice(b"TDLVLT01");
        raw.push(99);
        raw.extend_from_slice(&[0u8; 32 + 12 + 16]);
        std::fs::write(&vault_path, &raw).expect("write vault");

        let app = AppConfig {
            data_dir: tmp.path().to_path_buf(),
            ..AppConfig::default()
        };
        let report = doctor_preflight_diagnostics(&app)
            .await
            .expect("preflight succeeds")
            .expect("mismatch report");
        assert!(!report.healthy);
        let store_err = report.secrets.store_error.as_deref().expect("store_error");
        assert!(store_err.contains("99"), "{store_err}");
        assert!(store_err.contains("tdln recover"), "{store_err}");
        assert!(
            !store_err.to_ascii_lowercase().contains("corrupt"),
            "{store_err}"
        );

        let table = format_doctor_table(&report);
        assert!(table.contains("Status: WARN"), "{table}");
        assert!(table.contains("KDF version 99"), "{table}");
        assert!(table.contains("Hint:"), "{table}");
        assert_eq!(std::fs::read(&vault_path).expect("read after"), raw);
    }
}
