use std::fs::File;
use std::io::Seek as _;
use std::path::{Path, PathBuf};

use tempfile::{Builder, TempPath};

use crate::engine::EngineHandle;
use crate::services::allowed_file;
use crate::{CancelToken, EngineError};

/// True for `-`, which asks for the export itself instead of a file with a name.
fn has_no_name(output: &Path) -> bool {
    output.as_os_str() == "-"
}

/// Checks a file to write and returns the path to use for it.
pub(super) async fn validate_output(
    engine: &EngineHandle,
    output: PathBuf,
) -> Result<PathBuf, EngineError> {
    if has_no_name(&output) {
        return Ok(output);
    }
    let output = tokio::task::spawn_blocking(move || {
        tdl_storage::validate_file_target_path(&output).map(|()| output)
    })
    .await
    .map_err(|e| EngineError::Io(format!("validate export output task panicked: {e}")))??;
    allowed_file(engine, &output).await
}

// Field order closes the file before TempPath unlinks it on Windows. Keep
// both in the same blocking task even if the async caller goes away.
#[derive(Debug)]
pub(super) struct JsonPart {
    pub(super) file: File,
    path: Option<TempPath>,
}

impl JsonPart {
    /// Opens the file for an export to `output`. The one for `-` is in `data_dir`, and the
    /// system removes it when it is closed, so nothing is left if the process is killed.
    pub(super) fn create(output: &Path, data_dir: &Path) -> Result<Self, EngineError> {
        if !has_no_name(output) {
            return Self::open(output);
        }
        tdl_storage::ensure_secure_dir(data_dir)?;
        let file = tempfile::tempfile_in(data_dir)
            .map_err(|e| EngineError::from_io_with_path(data_dir.display().to_string(), e))?;
        Ok(Self { file, path: None })
    }

    fn open(output: &Path) -> Result<Self, EngineError> {
        tdl_storage::validate_file_target_path(output)?;
        let dir = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !dir.exists() {
            std::fs::create_dir_all(dir)
                .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
        }
        let prefix = format!(".export-{}", tdl_core::TransferId::new().as_uuid().simple());
        Builder::new()
            .prefix(&prefix)
            .rand_bytes(0)
            .suffix(".part")
            .tempfile_in(dir)
            .map(|temp| {
                let (file, path) = temp.into_parts();
                Self {
                    file,
                    path: Some(path),
                }
            })
            .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e))
    }

    /// Finishes the export. One without a name is returned, ready to be read.
    pub(super) fn publish(
        mut self,
        output: &Path,
        cancel: &CancelToken,
    ) -> Result<Option<File>, EngineError> {
        if let Some(path) = &self.path {
            self.file
                .sync_all()
                .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let Some(path) = self.path else {
            self.file.rewind()?;
            return Ok(Some(self.file));
        };
        drop(self.file);
        path.persist(output)
            .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e.error))?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_export_removes_stage_and_keeps_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        std::fs::write(&output, b"previous output").expect("old output");
        let part = JsonPart::open(&output).expect("stage export");
        let stage = part.path.as_ref().expect("stage has a name").to_path_buf();
        assert!(stage.is_file());
        drop(part);
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read(&output).expect("existing output"),
            b"previous output"
        );
    }

    #[test]
    fn cancelled_export_without_a_name_is_not_returned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = Path::new("-");
        let cancel = CancelToken::new();
        let part = || JsonPart::create(output, dir.path()).expect("stage export");
        assert!(matches!(part().publish(output, &cancel), Ok(Some(_))));
        cancel.cancel();
        assert!(matches!(
            part().publish(output, &cancel),
            Err(EngineError::Canceled)
        ));
    }

    #[test]
    fn failed_export_rename_removes_stage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        let part = JsonPart::open(&output).expect("stage export");
        let stage = part.path.as_ref().expect("stage has a name").to_path_buf();
        // Create a conflicting directory after staging to exercise persist-failure cleanup.
        std::fs::create_dir(&output).expect("directory at output path");
        part.publish(&output, &CancelToken::new())
            .expect_err("cannot replace directory");
        assert!(output.is_dir());
        assert!(!stage.exists());

        // Upfront staging must also reject an existing directory before creating a stage file.
        assert!(matches!(
            JsonPart::open(&output),
            Err(EngineError::UnsafePath(_))
        ));
    }

    #[test]
    fn open_atomic_json_part_rejects_trailing_slash_and_dot_before_creating_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_parent = dir.path().join("nested");
        let trailing_slash =
            std::path::PathBuf::from(format!("{}/", missing_parent.join("out.json").display()));
        let trailing_dot = missing_parent.join("out.json").join(".");
        for bad in [&trailing_slash, &trailing_dot] {
            assert!(
                matches!(JsonPart::open(bad), Err(EngineError::UnsafePath(_))),
                "expected UnsafePath for {}",
                bad.display()
            );
        }
        assert!(
            !missing_parent.exists(),
            "parent dir must not be created for invalid output path"
        );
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
        let part = JsonPart::open(&output).expect("non-UTF-8 filename must still stage");
        drop(part);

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

    #[test]
    fn missing_filename_fails_before_creating_parent_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_parent = tmp.path().join("must_not_be_created");
        let bad_output = missing_parent.join("..");
        let err = JsonPart::open(&bad_output).expect_err("missing filename must fail");
        assert!(matches!(err, EngineError::UnsafePath(_)));
        assert!(!missing_parent.exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_atomic_json_part_rejects_symlinks_with_trailing_slash_or_dot() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real_dir");
        std::fs::create_dir_all(&real_dir).expect("mkdir");
        let real_file = tmp.path().join("real.json");
        std::fs::write(&real_file, b"{}").expect("write");

        let sym_dir = tmp.path().join("sym_dir");
        let sym_file = tmp.path().join("sym_file");
        symlink(&real_dir, &sym_dir).expect("symlink dir");
        symlink(&real_file, &sym_file).expect("symlink file");

        for bad in [
            std::path::PathBuf::from(format!("{}/", sym_dir.display())),
            sym_file.join("."),
        ] {
            let err = JsonPart::open(&bad).expect_err("symlink output must fail upfront");
            assert!(
                matches!(err, EngineError::UnsafePath(_)),
                "expected UnsafePath for {}, got {err:?}",
                bad.display()
            );
        }
    }
}
