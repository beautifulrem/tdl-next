use super::*;

#[test]
fn checkpoint_restarts_an_inspection_even_when_the_first_read_succeeded() -> Result<(), StorageError>
{
    for close in [false, true] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("tdln.sqlite");
        let wal = sidecar_path(&path, "-wal");
        let db = Connection::open(&path)?;
        db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
        db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
        let mut db = Some(db);
        let mut attempts = 0;
        let version = stable_snapshot(&path, |_| {
            attempts += 1;
            let value = main_header(&path)?.version;
            if attempts == 1 {
                assert_eq!(value, LATEST_SCHEMA_VERSION);
                if close {
                    drop(db.take());
                    assert!(!wal.exists());
                    // The last connection removed the WAL before we opened it.
                    open_regular_file_nofollow(&wal)?;
                } else {
                    db.as_ref()
                        .expect("connection")
                        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
                    assert_eq!(std::fs::metadata(&wal)?.len(), 0);
                    // Return the stale value as though reading had succeeded.
                }
            }
            Ok(value)
        })?;
        assert_eq!(attempts, 2);
        assert_eq!(version, LATEST_SCHEMA_VERSION + 1);
    }
    Ok(())
}

#[test]
fn continuously_changing_files_do_not_trigger_unbounded_retries() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let wal = File::create_new(sidecar_path(&path, "-wal"))?;
    let mut attempts = 0;
    let result = stable_snapshot(&path, |_| {
        attempts += 1;
        wal.set_len(attempts)?;
        Ok(())
    });
    assert!(matches!(result, Err(StorageError::Io(_))));
    assert_eq!(attempts, 4);
    Ok(())
}

#[test]
fn wal_data_writes_need_no_replay_and_sqlite_decides_which_versions_committed()
-> Result<(), StorageError> {
    for page_size in [512, 4096, 65536] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("tdln.sqlite");
        let db = Connection::open(&path)?;
        db.pragma_update(None, "page_size", page_size)?;
        db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE bulk(value BLOB);
            INSERT INTO bulk VALUES(zeroblob(2097152));
            PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO bulk VALUES('small');",
        )?;
        assert!(std::fs::metadata(&path)?.len() > 2_000_000);
        let needs_replay = || {
            let len = std::fs::metadata(sidecar_path(&path, "-wal"))?.len();
            assert!(len > 32);
            wal_may_change_header(&path, len, LATEST_SCHEMA_VERSION)
        };
        db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
        assert!(!needs_replay()?);
        assert_eq!(read_header(&path)?.version, LATEST_SCHEMA_VERSION);

        db.execute_batch("BEGIN IMMEDIATE; INSERT INTO bulk VALUES ('another row');")?;
        db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
        assert_eq!(read_header(&path)?.version, LATEST_SCHEMA_VERSION);
        db.execute_batch("COMMIT;")?;
        assert!(needs_replay()?);
        assert_eq!(read_header(&path)?.version, LATEST_SCHEMA_VERSION + 1);

        // Lose the last frame of this multi-page transaction. An earlier
        // page-one frame in the same transaction must not set the version.
        let partial = tmp.path().join("partial");
        let wal = sidecar_path(&partial, "-wal");
        std::fs::copy(&path, &partial)?;
        let len = std::fs::copy(sidecar_path(&path, "-wal"), &wal)? - 1;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wal)?
            .set_len(len)?;
        assert!(wal_may_change_header(&partial, len, LATEST_SCHEMA_VERSION)?);
        assert_eq!(read_header(&partial)?.version, LATEST_SCHEMA_VERSION);
    }
    Ok(())
}

#[test]
fn sparse_preflight_works_when_the_schema_spans_distant_pages() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch(
        "PRAGMA page_size=4096; PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE bulk(value BLOB);
        INSERT INTO bulk VALUES(zeroblob(1048576));",
    )?;
    // Force overflow pages for sqlite_schema beyond the header copy.
    db.execute_batch(&format!(
        "CREATE TABLE extra(value TEXT DEFAULT '{}'); PRAGMA wal_checkpoint(TRUNCATE);",
        "x".repeat(8192)
    ))?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
    let header = read_header(&path)?;
    assert_eq!(header.version, LATEST_SCHEMA_VERSION + 1);
    assert_eq!(header.journal_mode, "wal");
    Ok(())
}

#[test]
fn a_nonempty_restarted_wal_cannot_be_paired_with_the_previous_main_file()
-> Result<(), StorageError> {
    check_restarted_wal(false)
}

#[test]
fn a_larger_restarted_wal_is_not_an_append() -> Result<(), StorageError> {
    check_restarted_wal(true)
}

fn check_restarted_wal(grow: bool) -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let wal = sidecar_path(&path, "-wal");
    let copy = tmp.path().join("inspection");
    let db = Connection::open(&path)?;
    db.execute_batch("CREATE TABLE data (n); INSERT INTO data VALUES (1);")?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;

    let mut attempts = 0;
    let mut rewritten = Vec::new();
    let version: u32 = stable_snapshot(&path, |_| {
        attempts += 1;
        std::fs::copy(&path, &copy)?;
        if attempts == 1 {
            let main_time = std::fs::metadata(&path)?.modified()?;
            let old_wal = std::fs::metadata(&wal)?;
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); UPDATE data SET n=2;")?;
            if grow {
                db.execute_batch("UPDATE data SET n=3;")?;
            }
            rewritten = std::fs::read(&wal)?;
            let new_len = rewritten.len() as u64;
            assert!(new_len > 32);
            if grow {
                assert!(new_len > old_wal.len());
            } else {
                assert_eq!(new_len, old_wal.len());
            }
            // Model a filesystem whose timestamps cannot distinguish these writes.
            for (file, time) in [(&path, main_time), (&wal, old_wal.modified()?)] {
                File::options().write(true).open(file)?.set_modified(time)?;
            }
        }
        std::fs::copy(&wal, sidecar_path(&copy, "-wal"))?;
        let snapshot = Connection::open(&copy)?;
        let value = snapshot.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if attempts == 1 {
            assert_eq!(value, LATEST_SCHEMA_VERSION);
        }
        Ok(value)
    })?;
    assert_eq!(version, LATEST_SCHEMA_VERSION + 1);
    assert_eq!(attempts, 2);
    assert_eq!(std::fs::read(&wal)?, rewritten);
    Ok(())
}

#[test]
fn data_only_appends_keep_the_observed_wal_prefix_readable() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let writer = Connection::open(&path)?;
    writer.execute_batch(
        "CREATE TABLE log (value); PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
    )?;
    writer.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION + 1)?;
    let mut attempts = 0;
    let version: u32 = stable_snapshot(&path, |files| {
        attempts += 1;
        writer.execute("INSERT INTO log VALUES (42)", [])?;
        // Copy the prefix whose length was captured before the append.
        with_private_copy(&path, files, CopyMode::Header, |db, _| {
            Ok(db.pragma_query_value(None, "user_version", |r| r.get(0))?)
        })
    })?;
    assert_eq!(version, LATEST_SCHEMA_VERSION + 1);
    assert_eq!(attempts, 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn preflight_preserves_posix_locks_held_by_active_rollback_connection() -> Result<(), StorageError>
{
    // A second connection in the same process would consult SQLite's own
    // lock table and hide any loss of the actual POSIX lock.
    // Re-enter this test in a separate process so SQLite cannot satisfy
    // the probe from its in-process lock table. Require a marker from the
    // child so a stale --exact filter cannot pass with zero tests.
    const CHILD_DB: &str = "TDLN_TEST_PREFLIGHT_LOCK_DB";
    if let Some(path) = std::env::var_os(CHILD_DB) {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        match db.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {
                db.execute_batch("ROLLBACK")?;
                println!("LOCK_AVAILABLE");
            }
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                println!("LOCK_BUSY");
            }
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    let busy = || {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "migrations::preflight::tests::preflight_preserves_posix_locks_held_by_active_rollback_connection",
                "--nocapture",
            ])
            .env(CHILD_DB, &path)
            .output()
            .expect("start independent SQLite writer");
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && (out.contains("LOCK_BUSY") || out.contains("LOCK_AVAILABLE")),
            "{output:?}"
        );
        out.contains("LOCK_BUSY")
    };
    let db = Connection::open(&path)?;
    db.execute_batch(
        "PRAGMA journal_mode = DELETE;
         CREATE TABLE sentinel(value TEXT);
         INSERT INTO sentinel VALUES ('initial');",
    )?;
    db.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;

    // The first write creates the journal, so read the raw header first.
    db.execute_batch("BEGIN EXCLUSIVE;")?;
    assert!(!sidecar_path(&path, "-journal").exists());
    assert!(busy(), "the transaction must exclude another writer");
    assert_eq!(read_header(&path)?.version, LATEST_SCHEMA_VERSION);
    assert!(busy(), "main_header released the writer lock");

    db.execute_batch("UPDATE sentinel SET value = 'from_tx';")?;
    db.cache_flush()?;
    assert!(
        std::fs::metadata(sidecar_path(&path, "-journal"))?.len() > 0,
        "expected non-empty rollback journal after cache_flush"
    );
    assert_eq!(read_header(&path)?.version, LATEST_SCHEMA_VERSION);
    assert!(busy(), "sparse copy released the writer lock");

    // Resolving a vault binding needs a full copy of the database.
    let files = observe(&path)?;
    let v: u32 = with_private_copy(&path, &files, CopyMode::Namespaces, |copy_db, _| {
        Ok(copy_db.pragma_query_value(None, "user_version", |r| r.get(0))?)
    })?;
    assert_eq!(v, LATEST_SCHEMA_VERSION);
    assert!(busy(), "full copy released the writer lock");

    db.execute_batch("COMMIT;")?;
    assert!(!busy(), "a writer must succeed after commit");
    let final_val: String = db.query_row("SELECT value FROM sentinel", [], |r| r.get(0))?;
    assert_eq!(final_val, "from_tx");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_short_header_is_not_evidence_of_corruption() -> Result<(), StorageError> {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("tdln.sqlite");
    std::fs::write(&path, b"short")?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
    // Root can still read the file in some build environments.
    if File::open(&path).is_err() {
        assert!(matches!(read_header(&path), Err(StorageError::Io(_))));
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    assert!(matches!(
        read_header(&path),
        Err(StorageError::DatabaseCorrupted(_))
    ));
    Ok(())
}
