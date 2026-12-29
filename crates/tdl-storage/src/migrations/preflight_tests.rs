use super::*;
use crate::fs_sec::sidecar_path;

fn files(path: &Path) -> Vec<Option<Vec<u8>>> {
    ["", "-wal", "-shm", "-journal"]
        .map(|suffix| match std::fs::read(sidecar_path(path, suffix)) {
            Ok(data) => Some(data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("read database file: {e}"),
        })
        .into()
}

fn rejects_future_without_writes(path: &Path) {
    let future = LATEST_SCHEMA_VERSION + 1;
    let before = files(path);
    let report = inspect_data_dir_preflight(
        path.parent().expect("database directory"),
        &tdl_core::Namespace::default(),
    );
    assert_eq!(report.unsupported_schema_version, Some(future));
    assert!(
        files(path) == before,
        "doctor changed the database or a sidecar"
    );
    assert_eq!(
        open_writer_connection(path, 1, None).expect_err("future schema"),
        StorageError::UnsupportedSchemaVersion {
            found: future,
            supported: LATEST_SCHEMA_VERSION
        },
    );
    assert!(
        files(path) == before,
        "writer precheck changed a database file"
    );
}

#[test]
fn clean_future_wal_database_does_not_gain_sidecars() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch("PRAGMA journal_mode = WAL;")?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
    drop(db);
    assert!(!sidecar_path(&path, "-wal").exists());
    rejects_future_without_writes(&path);
    Ok(())
}

#[test]
fn committed_version_in_wal_is_checked_without_rebuilding_the_original_index()
-> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let original = tmp.path().join("source");
    let path = tmp.path().join("tdln.sqlite");
    let db = Connection::open(&original)?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
    // A crash can leave committed frames without a shared memory index.
    std::fs::copy(&original, &path)?;
    std::fs::copy(sidecar_path(&original, "-wal"), sidecar_path(&path, "-wal"))?;
    drop(db);
    rejects_future_without_writes(&path);
    Ok(())
}

#[test]
fn hot_rollback_journal_preserves_future_data_and_recovers_supported_data()
-> Result<(), StorageError> {
    for version in [LATEST_SCHEMA_VERSION, LATEST_SCHEMA_VERSION + 1] {
        let tmp = tempfile::tempdir()?;
        let original = tmp.path().join("source");
        let path = tmp.path().join("tdln.sqlite");
        let db = Connection::open(&original)?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE;
                          CREATE TABLE sentinel(value TEXT);
                          INSERT INTO sentinel VALUES ('original');",
        )?;
        db.pragma_update(None, "user_version", version)?;
        db.execute_batch("BEGIN IMMEDIATE; UPDATE sentinel SET value='uncommitted';")?;
        db.cache_flush()?;
        // Capture the crash image before SQLite can roll it back on close.
        std::fs::copy(&original, &path)?;
        std::fs::copy(
            sidecar_path(&original, "-journal"),
            sidecar_path(&path, "-journal"),
        )?;
        drop(db);
        if version > LATEST_SCHEMA_VERSION {
            rejects_future_without_writes(&path);
        } else {
            let before = files(&path);
            let report = inspect_data_dir_preflight(tmp.path(), &tdl_core::Namespace::default());
            assert!(
                files(&path) == before,
                "hot journal changed during inspection"
            );
            assert_eq!(report.schema_version, version);
            let writer = open_writer_connection(&path, 1, None)?;
            let value: String = writer.query_row("SELECT value FROM sentinel", [], |r| r.get(0))?;
            assert_eq!(value, "original");
            verify_quick_check(&writer)?;
        }
    }
    Ok(())
}

#[test]
fn preflight_retries_when_wal_sidecar_disappears_after_main_copy() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let future = LATEST_SCHEMA_VERSION + 1;

    let db = Connection::open(&path)?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")?;
    db.pragma_update(None, "user_version", future)?;
    assert!(
        sidecar_path(&path, "-wal").exists(),
        "WAL sidecar must exist before simulated writer close"
    );

    let mut live_writer = Some(db);
    let mut attempts = 0u32;
    let version: u32 = preflight::with_private_copy_hook(
        &path,
        |conn| Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?),
        |attempt| {
            attempts = attempt;
            // Simulate a healthy writer checkpointing and removing -wal mid-snapshot.
            if attempt == 1 {
                live_writer.take();
            }
        },
    )?;

    assert_eq!(
        attempts, 2,
        "preflight must retry the full snapshot after -wal vanishes"
    );
    assert_eq!(
        version, future,
        "retried snapshot must observe the checkpointed future schema version"
    );
    assert!(
        !sidecar_path(&path, "-wal").exists(),
        "writer close should have removed -wal"
    );
    Ok(())
}

#[test]
fn preflight_retries_when_wal_is_reset_and_rewritten_after_main_copy() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let future = LATEST_SCHEMA_VERSION + 1;

    let db = Connection::open(&path)?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE sentinel(value INTEGER);
         INSERT INTO sentinel VALUES (1);",
    )?;
    // Move the schema version forward only in the WAL; the main file still holds
    // LATEST_SCHEMA_VERSION until the checkpoint runs below.
    db.pragma_update(None, "user_version", future)?;
    assert!(
        sidecar_path(&path, "-wal").metadata()?.len() > 0,
        "WAL sidecar must be nonempty before simulated reset"
    );

    let mut attempts = 0u32;
    let version: u32 = preflight::with_private_copy_hook(
        &path,
        |conn| Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?),
        |attempt| {
            attempts = attempt;
            // Simulate a concurrent writer running wal_checkpoint(TRUNCATE) and committing
            // a new transaction after the old main file was copied, producing a new nonempty
            // WAL with fresh header salts that does not contain page 1's user_version update.
            if attempt == 1 {
                db.execute_batch(
                    "PRAGMA wal_checkpoint(TRUNCATE);
                     INSERT INTO sentinel VALUES (2);",
                )
                .expect("checkpoint and rewrite WAL");
                assert!(
                    sidecar_path(&path, "-wal")
                        .metadata()
                        .expect("rewritten WAL metadata")
                        .len()
                        > 0,
                    "rewritten WAL must be nonempty"
                );
            }
        },
    )?;

    assert_eq!(
        attempts, 2,
        "preflight must retry the full snapshot after -wal header salts change"
    );
    assert_eq!(
        version, future,
        "retried snapshot must observe the checkpointed future schema version"
    );
    assert!(
        sidecar_path(&path, "-wal").metadata()?.len() > 0,
        "live WAL must remain nonempty"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn preflight_preserves_symlink_db_error_and_does_not_treat_as_absent() -> Result<(), StorageError> {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("real.sqlite");
    std::fs::write(&target, b"placeholder")?;
    symlink(&target, tmp.path().join("tdln.sqlite"))?;
    // Write a short unsupported-version vault header alongside the symlinked DB.
    std::fs::write(tmp.path().join("vault.enc"), b"TDLNV001\x09")?;

    let report = inspect_data_dir_preflight(tmp.path(), &tdl_core::Namespace::default());
    assert!(!report.db_exists);
    assert!(!report.db_strict_perms_ok);
    assert!(
        report
            .db_perm_error
            .as_deref()
            .is_some_and(|msg| msg.contains("symlink")),
        "expected symlink inspection error, got {:?}",
        report.db_perm_error
    );
    assert_eq!(report.unsupported_vault_kdf, None);
    assert!(!report.has_version_mismatch());
    Ok(())
}

#[cfg(unix)]
#[test]
fn preflight_preserves_unsafe_path_for_symlink_sidecar() -> Result<(), StorageError> {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let db = Connection::open(&path)?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
    drop(db);

    let decoy = tmp.path().join("decoy");
    std::fs::write(&decoy, b"not a wal")?;
    symlink(&decoy, sidecar_path(&path, "-wal"))?;

    let err = preflight::read_header(&path)
        .err()
        .expect("symlink -wal must fail preflight");
    assert!(
        matches!(err, StorageError::UnsafePath(_)),
        "expected UnsafePath, got {err:?}"
    );
    Ok(())
}
