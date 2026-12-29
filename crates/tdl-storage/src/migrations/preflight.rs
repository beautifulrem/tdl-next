//! Read version metadata without opening SQLite on the user's files. Even
//! SQLITE_OPEN_READ_ONLY can create WAL sidecars, and it cannot roll back a
//! hot DELETE journal. The real writer checks the version again before setup.
use std::fs::File;
use std::io::Read;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use tdl_core::Namespace;

use super::{LATEST_SCHEMA_VERSION, StorageError};
use crate::fs_sec::{open_regular_file_nofollow, path_exists_non_symlink, sidecar_path};
use crate::queries::query_all_namespaces;
use crate::secrets::{SecretBackendKind, SecretStore};

pub(super) struct Header {
    pub version: u32,
    pub journal_mode: String,
}

fn has_data(path: &Path) -> Result<bool, StorageError> {
    Ok(path_exists_non_symlink(path)? && std::fs::symlink_metadata(path)?.len() > 0)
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

/// A committed version may exist only in WAL, or a hot journal can undo
/// an uncommitted version. Let SQLite do the replay in a private directory.
/// The SHM index is disposable and must be rebuilt from the copied WAL.
fn with_private_copy<T>(
    path: &Path,
    inspect: impl FnOnce(&Connection) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.prefix("tdln-preflight-").tempdir()?;
    let copy = dir.path().join("tdln.sqlite");
    for suffix in ["", "-wal", "-journal"] {
        let src = sidecar_path(path, suffix);
        if !suffix.is_empty() && !has_data(&src)? {
            continue;
        }
        let (file, meta) = open_regular_file_nofollow(&src)?;
        let mut dest = File::create_new(sidecar_path(&copy, suffix))?;
        // A live WAL can keep growing. Only copy the bytes observed on open.
        let n = std::io::copy(&mut file.take(meta.len()), &mut dest)?;
        if n != meta.len() {
            return Err(StorageError::Io("database changed during preflight".into()));
        }
    }
    let db = Connection::open_with_flags(
        &copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    inspect(&db)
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
