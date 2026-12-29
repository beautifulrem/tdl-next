use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, params};
use tokio_util::sync::CancellationToken;

use crate::error::StorageError;
use crate::fs_sec::{
    enforce_db_sidecar_permissions, ensure_secure_dir, path_exists_non_symlink, validate_db_paths,
    validate_file_target_path, verify_strict_db_files,
};
use crate::models::StorageOptions;
use crate::secrets::inspect_unsupported_vault_kdf;

/// Latest schema migration version applied when opening storage.
pub const LATEST_SCHEMA_VERSION: u32 = 4;

/// The cumulative schema: every table and index as of [`LATEST_SCHEMA_VERSION`].
const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Versioned migrations, applied in order to databases whose `user_version` is below
/// `version` inside a single `IMMEDIATE` transaction.
///
/// [`SCHEMA_SQL`] only uses `CREATE ... IF NOT EXISTS`, so re-running it creates missing tables
/// and indexes but never alters an existing table: a column change needs its own explicit
/// `ALTER TABLE` step in a new migration.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        steps: &[SCHEMA_SQL],
    },
    Migration {
        version: 2,
        name: "drop_legacy_tables",
        steps: &["DROP TABLE IF EXISTS legacy_kv_extras;
                  DROP TABLE IF EXISTS legacy_resume;"],
    },
    Migration {
        version: 3,
        name: "task_and_audit_indexes",
        steps: &[
            SCHEMA_SQL,
            "DROP INDEX IF EXISTS idx_tasks_ns_state_updated;
             DELETE FROM config_audit
                 WHERE namespace NOT IN (SELECT namespace FROM namespaces);",
        ],
    },
    Migration {
        version: 4,
        name: "lossless_transfer_paths",
        steps: &[],
    },
];

const _: () = assert!(MIGRATIONS[MIGRATIONS.len() - 1].version == LATEST_SCHEMA_VERSION);

struct Migration {
    version: u32,
    name: &'static str,
    steps: &'static [&'static str],
}

fn is_rusqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

pub(crate) fn is_storage_busy(err: &StorageError) -> bool {
    match err {
        StorageError::Sqlite(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("database is locked")
                || lower.contains("database table is locked")
                || lower.contains("schema is locked")
        }
        _ => false,
    }
}

fn busy_backoff(attempt: u32) -> Duration {
    let jitter = u64::from(std::process::id() % 11);
    Duration::from_millis(10 + u64::from(attempt.min(10)) * 5 + jitter)
}

/// Read-only pre-flight version compatibility report for a data directory.
///
/// Populated without creating or mutating `tdln.sqlite`, `-wal`/`-shm` sidecars, or `vault.enc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoragePreflight {
    pub db_path: PathBuf,
    pub db_exists: bool,
    pub db_strict_perms_ok: bool,
    pub db_perm_error: Option<String>,
    pub schema_version: u32,
    pub journal_mode: String,
    pub unsupported_schema_version: Option<u32>,
    pub unsupported_vault_kdf: Option<u8>,
}

impl StoragePreflight {
    /// Returns `true` when either the SQLite schema or the secret vault KDF is unsupported.
    pub fn has_version_mismatch(&self) -> bool {
        self.unsupported_schema_version.is_some() || self.unsupported_vault_kdf.is_some()
    }
}

/// Inspects `<data_dir>/tdln.sqlite` (`SQLITE_OPEN_READ_ONLY`) and `<data_dir>/vault.enc`
/// (first 9 bytes) without mutating files or creating `-wal`/`-shm` sidecars.
pub fn inspect_data_dir_preflight(data_dir: &Path) -> StoragePreflight {
    let db_path = StorageOptions::in_data_dir(data_dir).db_path;
    let db_exists = matches!(path_exists_non_symlink(&db_path), Ok(true));
    let (db_strict_perms_ok, db_perm_error) = if db_exists {
        match verify_strict_db_files(&db_path) {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        }
    } else {
        (true, None)
    };

    let mut schema_version = 0u32;
    let mut journal_mode = "unknown".to_string();
    let mut unsupported_schema_version = None;

    if db_exists && validate_db_paths(&db_path).is_ok() {
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if let Ok(conn) = Connection::open_with_flags(&db_path, ro_flags) {
            if let Ok(v) = conn.query_row("PRAGMA user_version;", [], |row| row.get::<_, u32>(0)) {
                schema_version = v;
                if v > LATEST_SCHEMA_VERSION {
                    unsupported_schema_version = Some(v);
                }
            }
            if let Ok(mode) =
                conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
            {
                journal_mode = mode;
            }
        }
    }

    let unsupported_vault_kdf = inspect_unsupported_vault_kdf(data_dir);

    StoragePreflight {
        db_path,
        db_exists,
        db_strict_perms_ok,
        db_perm_error,
        schema_version,
        journal_mode,
        unsupported_schema_version,
        unsupported_vault_kdf,
    }
}

/// Reads `PRAGMA user_version` and rejects databases created by a newer binary.
fn check_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    let v: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if v > LATEST_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            found: v,
            supported: LATEST_SCHEMA_VERSION,
        });
    }
    Ok(v)
}

/// Opens the single-writer SQLite connection with strict WAL PRAGMAs, integrity verification,
/// versioned migrations, and `0o600` sidecar permissions.
pub(crate) fn open_writer_connection(
    db_path: &Path,
    now_ms: i64,
    cancel: Option<&CancellationToken>,
) -> Result<Connection, StorageError> {
    validate_file_target_path(db_path)?;
    ensure_secure_dir(crate::fs_sec::parent_dir_or_dot(db_path)?)?;
    validate_db_paths(db_path)?;

    if path_exists_non_symlink(db_path)? {
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let ro_conn = open_with_busy_retry(db_path, ro_flags, cancel, |conn| {
            check_schema_version(conn).map(|_| ())
        })?;
        drop(ro_conn);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    open_with_busy_retry(db_path, flags, cancel, |conn| {
        check_schema_version(conn)?;
        configure_writer_pragmas(conn)?;
        verify_quick_check(conn)?;
        run_migrations(conn, now_ms)?;
        enforce_db_sidecar_permissions(db_path)?;
        Ok(())
    })
}

/// Keep the normal five-second busy budget. Dropping the async caller does
/// not stop a blocking SQLite thread, so check for shutdown between retries.
fn configure_busy_wait(
    conn: &mut Connection,
    cancel: Option<&CancellationToken>,
) -> Result<(), StorageError> {
    const BUDGET: Duration = Duration::from_secs(5);
    let Some(cancel) = cancel.cloned() else {
        return Ok(conn.busy_timeout(BUDGET)?);
    };
    let mut start = Instant::now();
    conn.busy_handler(Some(move |count: i32| {
        if count == 0 {
            start = Instant::now();
        }
        let remaining = BUDGET.saturating_sub(start.elapsed());
        if remaining.is_zero() || cancel.is_cancelled() {
            return false;
        }
        let delay = Duration::from_millis(1 << count.clamp(0, 4));
        std::thread::sleep(remaining.min(delay));
        !cancel.is_cancelled()
    }))?;
    Ok(())
}

/// Opens a connection with `flags`, retrying both the open and `init` while SQLite
/// reports busy/locked (WAL checkpoint or schema contention) with jittered backoff.
fn open_with_busy_retry(
    db_path: &Path,
    flags: OpenFlags,
    cancel: Option<&CancellationToken>,
    init: impl Fn(&mut Connection) -> Result<(), StorageError>,
) -> Result<Connection, StorageError> {
    const MAX_ATTEMPTS: u32 = 40;
    let mut attempt = 0u32;
    loop {
        if attempt > 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(StorageError::Io("database lock wait canceled".into()));
        }
        let mut conn = match Connection::open_with_flags(db_path, flags) {
            Ok(c) => c,
            Err(e) if is_rusqlite_busy(&e) && attempt < MAX_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(busy_backoff(attempt));
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        configure_busy_wait(&mut conn, cancel)?;
        match init(&mut conn) {
            Ok(()) => return Ok(conn),
            Err(e) if is_storage_busy(&e) && attempt < MAX_ATTEMPTS => {
                drop(conn);
                attempt += 1;
                std::thread::sleep(busy_backoff(attempt));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Opens a read-only WAL SQLite connection (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`).
pub(crate) fn open_reader_connection(
    db_path: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<Connection, StorageError> {
    validate_db_paths(db_path)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    open_with_busy_retry(db_path, flags, cancel, |conn| {
        configure_reader_pragmas(conn)
    })
}

/// Applies required WAL, foreign-key and synchronous PRAGMAs to a writer connection.
fn configure_writer_pragmas(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA temp_store = MEMORY;",
    )?;
    let mode: String = conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StorageError::Sqlite(format!(
            "failed to enable WAL mode, got '{mode}'"
        )));
    }
    Ok(())
}

/// Applies required WAL, foreign-key and `query_only = ON` PRAGMAs to a reader connection.
fn configure_reader_pragmas(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA query_only = ON;",
    )?;
    Ok(())
}

/// Runs fast `PRAGMA quick_check(1)` on startup and fails closed on structural corruption.
fn verify_quick_check(conn: &Connection) -> Result<(), StorageError> {
    run_pragma_check(conn, "PRAGMA quick_check(1);").map(|_| ())
}

/// Runs full `PRAGMA integrity_check` for explicit diagnostics and fails closed if not `"ok"`.
pub(crate) fn verify_integrity(conn: &Connection) -> Result<String, StorageError> {
    run_pragma_check(conn, "PRAGMA integrity_check;")
}

/// Busy/locked errors stay retryable `Sqlite`; anything else during an integrity
/// check means the database is corrupted.
fn pragma_check_err(e: rusqlite::Error) -> StorageError {
    if is_rusqlite_busy(&e) {
        StorageError::Sqlite(e.to_string())
    } else {
        StorageError::DatabaseCorrupted(e.to_string())
    }
}

fn run_pragma_check(conn: &Connection, sql: &str) -> Result<String, StorageError> {
    let mut stmt = conn.prepare(sql).map_err(pragma_check_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(pragma_check_err)?;

    let mut messages = Vec::new();
    for item in rows {
        let val = item.map_err(pragma_check_err)?;
        messages.push(val);
    }

    if messages.len() == 1 && messages[0].eq_ignore_ascii_case("ok") {
        Ok("ok".to_string())
    } else {
        Err(StorageError::DatabaseCorrupted(messages.join("; ")))
    }
}

/// Applies pending schema migrations inside an immediate transaction and updates `PRAGMA user_version`.
fn run_migrations(conn: &mut Connection, now_ms: i64) -> Result<(), StorageError> {
    if check_schema_version(conn)? == LATEST_SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version       INTEGER PRIMARY KEY,
             name          TEXT NOT NULL,
             applied_at_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    // Re-read inside the IMMEDIATE transaction so a concurrent process cannot race and downgrade.
    let current_version = check_schema_version(&tx)?;

    for migration in MIGRATIONS {
        if current_version >= migration.version {
            continue;
        }
        for step in migration.steps {
            tx.execute_batch(step)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3);",
            params![i64::from(migration.version), migration.name, now_ms],
        )?;
        tx.pragma_update(None, "user_version", migration.version)?;
    }
    tx.commit()?;

    Ok(())
}

#[cfg(test)]
#[test]
fn failed_migration_keeps_legacy_rows_and_schema_version_for_retry() -> Result<(), StorageError> {
    let mut db = Connection::open_in_memory()?;
    // v2 drops legacy_resume. The incomplete tasks schema makes v3's index creation fail.
    db.execute_batch(
        "PRAGMA user_version = 1;
         CREATE TABLE legacy_resume (payload TEXT);
         INSERT INTO legacy_resume VALUES ('saved');
         CREATE TABLE tasks (id TEXT PRIMARY KEY);",
    )?;
    let version = |db: &Connection| db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0));
    assert!(run_migrations(&mut db, 1).is_err());
    assert_eq!(version(&db)?, 1);
    let saved: String = db.query_row("SELECT payload FROM legacy_resume", [], |r| r.get(0))?;
    assert_eq!(saved, "saved");

    db.execute("DROP TABLE tasks", [])?;
    run_migrations(&mut db, 2)?;
    assert_eq!(version(&db)?, LATEST_SCHEMA_VERSION);
    let v2_time: i64 = db.query_row(
        "SELECT applied_at_ms FROM schema_migrations WHERE version=2",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(v2_time, 2);
    Ok(())
}

#[cfg(test)]
#[test]
fn newer_schema_is_left_untouched() -> Result<(), StorageError> {
    let mut db = Connection::open_in_memory()?;
    let future_version = LATEST_SCHEMA_VERSION + 1;
    db.pragma_update(None, "user_version", future_version)?;
    let err = run_migrations(&mut db, 1).expect_err("newer schema must fail");
    assert_eq!(
        err,
        StorageError::UnsupportedSchemaVersion {
            found: future_version,
            supported: LATEST_SCHEMA_VERSION,
        }
    );
    let display = err.to_string().to_ascii_lowercase();
    assert!(!display.contains("integrity check failed"), "{display}");
    assert!(!display.contains("corrupted"), "{display}");
    let tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
    assert_eq!(tables, 0);
    Ok(())
}

#[cfg(test)]
#[test]
fn future_schema_open_writer_leaves_file_bytes_and_sidecars_untouched() -> Result<(), StorageError>
{
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("tdln.sqlite");
    let future_version = LATEST_SCHEMA_VERSION + 1;

    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE sentinel (id INTEGER PRIMARY KEY);
             PRAGMA user_version = {future_version};"
        ))?;
    }

    let before_bytes = std::fs::read(&db_path)?;
    let before_digest = ring::digest::digest(&ring::digest::SHA256, &before_bytes);

    let err = open_writer_connection(&db_path, 1, None)
        .expect_err("open_writer_connection must reject future schema version");
    assert_eq!(
        err,
        StorageError::UnsupportedSchemaVersion {
            found: future_version,
            supported: LATEST_SCHEMA_VERSION,
        }
    );

    let after_bytes = std::fs::read(&db_path)?;
    let after_digest = ring::digest::digest(&ring::digest::SHA256, &after_bytes);
    assert_eq!(
        before_bytes, after_bytes,
        "tdln.sqlite bytes must not change"
    );
    assert_eq!(
        before_digest.as_ref(),
        after_digest.as_ref(),
        "tdln.sqlite SHA-256 digest must not change"
    );
    assert!(
        !crate::fs_sec::sidecar_path(&db_path, "-wal").exists(),
        "-wal sidecar must not be created"
    );
    assert!(
        !crate::fs_sec::sidecar_path(&db_path, "-shm").exists(),
        "-shm sidecar must not be created"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn preflight_detects_future_schema_without_mutating_file() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("tdln.sqlite");
    let future_version = LATEST_SCHEMA_VERSION + 1;

    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE sentinel (id INTEGER PRIMARY KEY);
             PRAGMA user_version = {future_version};"
        ))?;
    }

    let before_bytes = std::fs::read(&db_path)?;
    let preflight = inspect_data_dir_preflight(tmp.path());
    assert!(preflight.has_version_mismatch());
    assert_eq!(preflight.schema_version, future_version);
    assert_eq!(preflight.unsupported_schema_version, Some(future_version));
    assert_eq!(preflight.unsupported_vault_kdf, None);
    assert_eq!(std::fs::read(&db_path)?, before_bytes);
    assert!(!crate::fs_sec::sidecar_path(&db_path, "-wal").exists());
    assert!(!crate::fs_sec::sidecar_path(&db_path, "-shm").exists());
    Ok(())
}
