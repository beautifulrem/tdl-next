//! Read version metadata without opening SQLite on the user's files. Even
//! SQLITE_OPEN_READ_ONLY can create WAL sidecars, and it cannot roll back a
//! hot DELETE journal. The real writer checks the version again before setup.
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use tdl_core::Namespace;

use super::{LATEST_SCHEMA_VERSION, StorageError};
use crate::fs_sec::{
    open_regular_file_nofollow, open_regular_file_nofollow_if_present, sidecar_path,
    symlink_metadata_stable,
};
use crate::queries::query_all_namespaces;
use crate::secrets::{SecretBackendKind, SecretStore};

const MAX_COPY_ATTEMPTS: u32 = 8;
const WAL_HEADER_LEN: usize = 32;

pub(super) struct Header {
    pub version: u32,
    pub journal_mode: String,
}

fn has_data(path: &Path) -> Result<bool, StorageError> {
    match symlink_metadata_stable(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink at '{}'",
                    path.display()
                )));
            }
            Ok(meta.len() > 0)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(format!(
            "failed to inspect '{}': {e}",
            path.display()
        ))),
    }
}

/// Fast path for checkpointed databases. SQLite's database file format
/// stores the read/write versions at 18/19 and user_version at 60..64.
/// https://sqlite.org/fileformat2.html#the_database_header
pub(super) fn read_header(path: &Path) -> Result<Header, StorageError> {
    if has_data(&sidecar_path(path, "-wal"))? || has_data(&sidecar_path(path, "-journal"))? {
        return with_private_copy(path, |db| {
            Ok(Header {
                version: db.pragma_query_value(None, "user_version", |r| r.get(0))?,
                journal_mode: db.pragma_query_value(None, "journal_mode", |r| r.get(0))?,
            })
        });
    }
    let (mut file, meta) = open_regular_file_nofollow(path)?;
    if meta.len() == 0 {
        return Ok(Header {
            version: 0,
            journal_mode: "delete".into(),
        });
    }
    let mut header = [0u8; 64];
    if meta.len() < 100 {
        return Err(StorageError::DatabaseCorrupted(
            "file is not a database (truncated SQLite header)".into(),
        ));
    }
    file.read_exact(&mut header)?;
    if !header.starts_with(b"SQLite format 3\0") {
        return Err(StorageError::DatabaseCorrupted(
            "file is not a database".into(),
        ));
    }
    Ok(Header {
        version: u32::from_be_bytes([header[60], header[61], header[62], header[63]]),
        journal_mode: if header[18..20] == [2, 2] {
            "wal"
        } else {
            "delete"
        }
        .into(),
    })
}

enum CopyAttempt<T> {
    Done(T),
    Retry(&'static str),
}

/// A committed version may exist only in WAL, or a hot journal can undo
/// an uncommitted version. Let SQLite do the replay in a private directory.
/// The SHM index is disposable and must be rebuilt from the copied WAL.
fn with_private_copy<T>(
    path: &Path,
    inspect: impl FnMut(&Connection) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    with_private_copy_hook(path, inspect, |_| {})
}

pub(super) fn with_private_copy_hook<T>(
    path: &Path,
    mut inspect: impl FnMut(&Connection) -> Result<T, StorageError>,
    mut after_main_copy: impl FnMut(u32),
) -> Result<T, StorageError> {
    for attempt in 1..=MAX_COPY_ATTEMPTS {
        match try_private_copy(path, &mut inspect, || after_main_copy(attempt))? {
            CopyAttempt::Done(value) => return Ok(value),
            CopyAttempt::Retry(reason) if attempt < MAX_COPY_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
                let _ = reason;
            }
            CopyAttempt::Retry(reason) => return Err(StorageError::Io(reason.into())),
        }
    }
    Err(StorageError::Io("database changed during preflight".into()))
}

fn read_wal_header(path: &Path) -> Result<CopyAttempt<Option<Vec<u8>>>, StorageError> {
    let Some((mut file, meta)) = open_regular_file_nofollow_if_present(path)? else {
        return Ok(CopyAttempt::Done(None));
    };
    if meta.len() == 0 {
        return Ok(CopyAttempt::Done(None));
    }
    let head_len = usize::try_from(meta.len().min(WAL_HEADER_LEN as u64)).unwrap_or(WAL_HEADER_LEN);
    let mut header = vec![0u8; head_len];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(CopyAttempt::Done(Some(header))),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(CopyAttempt::Retry(
            "database sidecar changed during preflight",
        )),
        Err(err) => Err(err.into()),
    }
}

fn try_private_copy<T>(
    path: &Path,
    inspect: &mut impl FnMut(&Connection) -> Result<T, StorageError>,
    after_main_copy: impl FnOnce(),
) -> Result<CopyAttempt<T>, StorageError> {
    let wal_header_before = match read_wal_header(&sidecar_path(path, "-wal"))? {
        CopyAttempt::Done(header) => header,
        CopyAttempt::Retry(reason) => return Ok(CopyAttempt::Retry(reason)),
    };
    let had_journal = has_data(&sidecar_path(path, "-journal"))?;

    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.prefix("tdln-preflight-").tempdir()?;
    let copy = dir.path().join("tdln.sqlite");

    let (file, meta) = open_regular_file_nofollow(path)?;
    let mut dest = File::create_new(&copy)?;
    // A live database can keep growing. Only copy the bytes observed on open.
    let n = std::io::copy(&mut file.take(meta.len()), &mut dest)?;
    if n != meta.len() {
        return Ok(CopyAttempt::Retry("database changed during preflight"));
    }

    after_main_copy();

    for (suffix, expected_present, expected_header) in [
        (
            "-wal",
            wal_header_before.is_some(),
            wal_header_before.as_deref(),
        ),
        ("-journal", had_journal, None),
    ] {
        let src = sidecar_path(path, suffix);
        let Some((file, meta)) = open_regular_file_nofollow_if_present(&src)? else {
            if expected_present {
                return Ok(CopyAttempt::Retry(
                    "database sidecar disappeared during preflight",
                ));
            }
            continue;
        };
        if meta.len() == 0 {
            if expected_present {
                return Ok(CopyAttempt::Retry(
                    "database sidecar changed during preflight",
                ));
            }
            continue;
        }
        if !expected_present {
            return Ok(CopyAttempt::Retry(
                "database sidecar appeared during preflight",
            ));
        }
        let mut dest = File::create_new(sidecar_path(&copy, suffix))?;
        let mut limited = file.take(meta.len());
        let mut copied = 0u64;
        if let Some(expected_header) = expected_header {
            let head_len =
                usize::try_from(meta.len().min(WAL_HEADER_LEN as u64)).unwrap_or(WAL_HEADER_LEN);
            let mut actual_header = vec![0u8; head_len];
            if let Err(err) = limited.read_exact(&mut actual_header) {
                if err.kind() == ErrorKind::UnexpectedEof {
                    return Ok(CopyAttempt::Retry(
                        "database sidecar changed during preflight",
                    ));
                }
                return Err(err.into());
            }
            if actual_header != expected_header {
                return Ok(CopyAttempt::Retry(
                    "database WAL was reset during preflight",
                ));
            }
            dest.write_all(&actual_header)?;
            copied = head_len as u64;
        }
        let rest = std::io::copy(&mut limited, &mut dest)?;
        if copied + rest != meta.len() {
            return Ok(CopyAttempt::Retry(
                "database sidecar changed during preflight",
            ));
        }
    }

    let db = Connection::open_with_flags(
        &copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(CopyAttempt::Done(inspect(&db)?))
}

/// Look up the same saved binding as Inspect bootstrap. If the schema is
/// incompatible or the backend cannot be resolved, let that error take
/// precedence over an unrelated vault left in the data directory.
pub(super) fn uses_vault(
    path: &Path,
    data_dir: &Path,
    namespace: &Namespace,
    version: u32,
) -> Result<bool, StorageError> {
    if version > LATEST_SCHEMA_VERSION {
        return Ok(false);
    }
    let records = if version == 0 {
        Vec::new()
    } else {
        with_private_copy(path, query_all_namespaces)?
    };
    Ok(SecretStore::inspect_backend(data_dir, namespace, &records)?
        == SecretBackendKind::EncryptedFile)
}
