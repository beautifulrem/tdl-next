use std::fs::File;
use std::path::Path;

use tempfile::{Builder, TempPath};

use crate::error::EngineError;

pub(super) fn open_atomic_json_part(output: &Path) -> Result<(File, TempPath), EngineError> {
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(output)
        && meta.file_type().is_symlink()
    {
        return Err(EngineError::UnsafePath(format!(
            "output path '{}' must not be a symlink",
            output.display()
        )));
    }
    if output.file_name().is_none() {
        return Err(EngineError::UnsafePath(
            "output path missing file name".to_string(),
        ));
    }
    let prefix = format!(".export-{}", tdl_core::TransferId::new().as_uuid().simple());
    Builder::new()
        .prefix(&prefix)
        .rand_bytes(0)
        .suffix(".part")
        .tempfile_in(dir)
        .map(|temp| temp.into_parts())
        .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e))
}

pub(super) fn finalize_atomic_json_file(
    file: File,
    part: TempPath,
    output: &Path,
) -> Result<(), EngineError> {
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(part.display().to_string(), e))?;
    drop(file);
    part.persist(output)
        .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e.error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_export_removes_stage_and_keeps_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        std::fs::write(&output, b"previous output").expect("old output");
        let (file, part) = open_atomic_json_part(&output).expect("stage export");
        let stage = part.to_path_buf();
        assert!(stage.is_file());
        drop(file);
        drop(part);
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read(&output).expect("existing output"),
            b"previous output"
        );
    }

    #[test]
    fn failed_export_rename_removes_stage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        std::fs::create_dir(&output).expect("directory at output path");
        let (file, part) = open_atomic_json_part(&output).expect("stage export");
        let stage = part.to_path_buf();
        finalize_atomic_json_file(file, part, &output).expect_err("cannot replace directory");
        assert!(output.is_dir());
        assert!(!stage.exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_unix_paths_stage_and_serialize_in_service_dtos() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;

        let dir = tempfile::tempdir().expect("tempdir");
        let bad_name = OsString::from_vec(b"export_\xff.json".to_vec());
        let output = dir.path().join(bad_name);
        let (file, part) =
            open_atomic_json_part(&output).expect("non-UTF-8 filename must still stage");
        drop((file, part));

        let non_utf8 = PathBuf::from(OsString::from_vec(b"/tmp/tdln_\xff/state".to_vec()));
        let backup = crate::services::backup::BackupSummary {
            output_path: non_utf8.clone(),
            encrypted: false,
            namespaces_exported: 1,
            bytes_written: 12,
        };
        assert!(serde_json::to_string(&backup).is_ok());

        let inspection = crate::services::auth::TdataInspection {
            tdata_dir: non_utf8.clone(),
            accounts: Vec::new(),
        };
        assert!(serde_json::to_string(&inspection).is_ok());

        let import = crate::services::auth::TdataImportOutcome {
            tdata_dir: non_utf8.clone(),
            account_index: 0,
            file_key: "key".to_string(),
            desktop_logged_out: false,
            session: crate::services::auth::AuthSessionInfo {
                namespace: tdl_core::Namespace::default(),
                user_id: 1,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                home_dc: 2,
            },
        };
        assert!(serde_json::to_string(&import).is_ok());

        let storage = crate::services::doctor::StorageDiagnostics {
            db_path: non_utf8.clone(),
            db_strict_perms_ok: true,
            db_perm_error: None,
            integrity_check: "ok".to_string(),
            journal_mode: "wal".to_string(),
            schema_version: 1,
            pending_overlay_bitmaps: 0,
            total_writes: 0,
            wal_checkpoint_count: 0,
            namespaces_count: 0,
        };
        assert!(serde_json::to_string(&storage).is_ok());

        let config = crate::services::doctor::RedactedConfigReport {
            namespace: "default".to_string(),
            data_dir: non_utf8.clone(),
            storage_kind: "sqlite".to_string(),
            app_kind: "builtin".to_string(),
            api_id: 1,
            threads: 4,
            limit: 2,
            pool_size: 4,
            part_size: 524_288,
            reconnect_timeout_ms: None,
            proxy: crate::services::doctor::RedactedProxyReport {
                kind: "direct".to_string(),
                host: None,
                port: None,
                has_auth: false,
                tls: false,
                tls_verify: true,
                custom_ca_configured: false,
                custom_ca_readable: None,
            },
            ntp_server: None,
            mtproto_endpoint: None,
            update_base_url: None,
        };
        assert!(serde_json::to_string(&config).is_ok());

        let update = crate::services::update::UpdateApplyResult {
            check: crate::services::update::UpdateCheckResult {
                current_version: "0.1.0".to_string(),
                latest_version: "0.1.1".to_string(),
                asset_name: "tdln.tar.gz".to_string(),
                asset_url: "https://example.com/a".to_string(),
                checksum_url: "https://example.com/c".to_string(),
                signature_url: None,
                update_available: true,
                forced: false,
            },
            updated: true,
            binary_path: non_utf8,
            sha256_hex: "0".repeat(64),
            signature_verified: false,
        };
        assert!(serde_json::to_string(&update).is_ok());
    }
}
