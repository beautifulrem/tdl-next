//! Read the committed version without letting SQLite change the user's
//! files. Even a read-only connection can create or rebuild WAL sidecars.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use rusqlite::{Connection, OpenFlags};
use tdl_core::Namespace;

use super::{LATEST_SCHEMA_VERSION, StorageError};
use crate::fs_sec::{open_regular_file_nofollow, sidecar_path, symlink_metadata_stable};
use crate::queries::query_all_namespaces;
use crate::secrets::{SecretBackendKind, SecretStore};

pub(super) struct Header {
    pub version: u32,
    pub journal_mode: String,
}

const SUFFIXES: [&str; 3] = ["", "-wal", "-journal"];
const WAL_HEADER: u64 = 32;

#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl Stamp {
    fn get(path: &Path) -> Result<Option<Self>, StorageError> {
        let meta = match symlink_metadata_stable(path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => {
                return Err(StorageError::UnsafePath(format!(
                    "expected a regular file at '{}'",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt as _;
                (meta.dev(), meta.ino())
            },
        }))
    }
}

type Files = [Option<Stamp>; 3];

fn observe(path: &Path) -> Result<Files, StorageError> {
    let [db, wal, journal] = SUFFIXES.map(|suffix| Stamp::get(&sidecar_path(path, suffix)));
    Ok([db?, wal?, journal?])
}

/// A checkpoint can restart the WAL in place with the same length and
/// modification time. SQLite changes the two header salts on every restart.
/// https://sqlite.org/fileformat2.html#walreset
fn wal_generation(path: &Path, files: &Files) -> Result<Option<[u8; 8]>, StorageError> {
    let [_, wal, _] = files;
    if wal.as_ref().is_none_or(|f| f.len <= WAL_HEADER) {
        return Ok(None);
    }
    let (mut file, _) = open_regular_file_nofollow(&sidecar_path(path, "-wal"))?;
    file.seek(SeekFrom::Start(16))?;
    let mut salts = [0; 8];
    file.read_exact(&mut salts)?;
    Ok(Some(salts))
}

/// Both the scan and the private copy stop at the observed WAL length.
/// Appending frames to that generation leaves its committed prefix intact.
/// The caller checks the generation separately, even for identical stamps.
fn same_inputs_or_wal_append(before: &Files, after: &Files) -> bool {
    let [db, wal, journal] = before;
    let [new_db, new_wal, new_journal] = after;
    if db != new_db || journal != new_journal {
        return false;
    }
    if wal == new_wal {
        return true;
    }
    let (Some(old), Some(new)) = (wal, new_wal) else {
        return false;
    };
    #[cfg(unix)]
    if old.identity != new.identity {
        return false;
    }
    old.len > WAL_HEADER && new.len > old.len
}

/// A checkpoint can replace or unlink a sidecar after we start reading the
/// main file. Discard even a successful inspection if its inputs changed.
fn stable_snapshot<T>(
    path: &Path,
    mut inspect: impl FnMut(&Files) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    for _ in 0..4 {
        let before = observe(path)?;
        // Compare generations around the whole inspection, including the
        // main-file read. A mismatched pair can look valid or corrupt. Check
        // metadata before propagating any error from a disappearing WAL.
        let checked = wal_generation(path, &before).and_then(|generation| {
            let result = inspect(&before);
            let same = generation == wal_generation(path, &before)?;
            Ok(same.then_some(result))
        });
        if same_inputs_or_wal_append(&before, &observe(path)?)
            && let Some(result) = checked?
        {
            return result;
        }
    }
    Err(StorageError::Io(
        "database changed repeatedly during preflight; retry the operation".into(),
    ))
}

pub(super) fn read_header(path: &Path) -> Result<Header, StorageError> {
    stable_snapshot(path, |files| {
        let [_, wal, journal] = files;
        if journal.as_ref().is_none_or(|f| f.len == 0) {
            let main = main_header(path);
            let Some(wal) = wal.as_ref().filter(|f| f.len > 0) else {
                return main;
            };
            if let Ok(header) = &main
                && header.journal_mode == "wal"
                && !wal_may_change_header(path, wal.len, header.version)?
            {
                return main;
            }
        }
        // Only user_version reads the metadata without loading the schema.
        // PRAGMA journal_mode can traverse pages intentionally omitted from
        // the sparse file. Read the mode directly after recovery instead.
        with_private_copy(path, files, CopyMode::Header, |db, copy| {
            let version = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
            drop(db);
            let journal_mode = main_header_local(copy)?.journal_mode;
            Ok(Header {
                version,
                journal_mode,
            })
        })
    })
}

/// Read up to `bytes` from the main database file without opening it in this
/// process on Unix. Closing any file descriptor for an inode releases every
/// POSIX `fcntl` advisory lock held by the current process on that inode,
/// including locks held by an active SQLite connection in rollback-journal mode.
#[cfg(unix)]
fn copy_main_file_prefix(
    path: &Path,
    bytes: u64,
    dest: &mut impl std::io::Write,
) -> Result<u64, StorageError> {
    if bytes == 0 {
        return Ok(0);
    }
    let mut child = spawn_head(path, bytes)?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(StorageError::Io(
            "preflight reader missing stdout pipe".into(),
        ));
    };
    let copied = std::io::copy(&mut stdout.take(bytes), dest);
    let output = child.wait_with_output()?;
    let copied = copied?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("preflight reader exited with {}", output.status)
        } else {
            format!("preflight reader failed: {detail}")
        };
        return Err(StorageError::Io(msg));
    }
    Ok(copied)
}

#[cfg(unix)]
fn spawn_head(path: &Path, bytes: u64) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};

    let count = bytes.to_string();
    let mut last_err = None;
    for program in ["head", "/usr/bin/head", "/bin/head"] {
        match Command::new(program)
            .arg("-c")
            .arg(&count)
            .arg("--")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => last_err = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "head utility not found for preflight inspection",
        )
    }))
}

#[cfg(not(unix))]
fn copy_main_file_prefix(
    path: &Path,
    bytes: u64,
    dest: &mut impl std::io::Write,
) -> Result<u64, StorageError> {
    if bytes == 0 {
        return Ok(0);
    }
    let (file, _) = open_regular_file_nofollow(path)?;
    Ok(std::io::copy(&mut file.take(bytes), dest)?)
}

fn parse_main_header(header: &[u8]) -> Result<Header, StorageError> {
    if header.len() < 64 || !header.starts_with(b"SQLite format 3\0") {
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

/// https://sqlite.org/fileformat2.html#the_database_header
fn main_header(path: &Path) -> Result<Header, StorageError> {
    let meta = symlink_metadata_stable(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(StorageError::UnsafePath(format!(
            "path '{}' is not a regular non-symlink file",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Ok(Header {
            version: 0,
            journal_mode: "delete".into(),
        });
    }
    if meta.len() < 100 {
        return Err(StorageError::DatabaseCorrupted(
            "file is not a database (truncated SQLite header)".into(),
        ));
    }
    let mut header = Vec::with_capacity(64);
    if copy_main_file_prefix(path, 64, &mut header)? != 64 {
        return Err(StorageError::Io("database changed during preflight".into()));
    }
    parse_main_header(&header)
}

/// Reads the header from a closed private temporary copy directly in-process.
fn main_header_local(path: &Path) -> Result<Header, StorageError> {
    let (mut file, meta) = open_regular_file_nofollow(path)?;
    if meta.len() == 0 {
        return Ok(Header {
            version: 0,
            journal_mode: "delete".into(),
        });
    }
    if meta.len() < 100 {
        return Err(StorageError::DatabaseCorrupted(
            "file is not a database (truncated SQLite header)".into(),
        ));
    }
    let mut header = [0u8; 64];
    file.read_exact(&mut header)?;
    parse_main_header(&header)
}

/// A WAL with no alternate version of page one needs no temporary space.
/// Examine every complete candidate, including uncommitted and stale frames.
/// Any disagreement or unfamiliar format defers to SQLite for actual replay.
/// https://sqlite.org/fileformat2.html#walformat
fn wal_may_change_header(path: &Path, len: u64, version: u32) -> Result<bool, StorageError> {
    const FRAME_HEADER: u64 = 24;
    if len <= WAL_HEADER {
        return Ok(false);
    }
    let (mut file, _) = open_regular_file_nofollow(&sidecar_path(path, "-wal"))?;
    let mut fixed = [0u8; 12];
    file.read_exact(&mut fixed)?;
    let word = |i: usize| u32::from_be_bytes([fixed[i], fixed[i + 1], fixed[i + 2], fixed[i + 3]]);
    let page_size = word(8) as u64;
    if !matches!(word(0), 0x377f0682 | 0x377f0683)
        || word(4) != 3_007_000
        || !(512..=65_536).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Ok(true);
    }
    let frame_size = FRAME_HEADER + page_size;
    for frame in 0..(len - WAL_HEADER) / frame_size {
        let pos = WAL_HEADER + frame * frame_size;
        file.seek(SeekFrom::Start(pos))?;
        let mut number = [0; 4];
        file.read_exact(&mut number)?;
        if u32::from_be_bytes(number) == 1 {
            file.seek(SeekFrom::Start(pos + FRAME_HEADER))?;
            let mut header = [0u8; 64];
            file.read_exact(&mut header)?;
            if !header.starts_with(b"SQLite format 3\0")
                || header[18..20] != [2, 2]
                || header[60..64] != version.to_be_bytes()
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

enum CopyMode {
    Header,
    Namespaces,
}

/// Keep the logical database length for SQLite's page-count checks. Header
/// inspection copies at most one maximum-size page from the main file. Only
/// resolving a namespace binding for an incompatible vault needs all tables.
fn with_private_copy<T>(
    path: &Path,
    files: &Files,
    mode: CopyMode,
    inspect: impl FnOnce(Connection, &Path) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.prefix("tdln-preflight-").tempdir()?;
    let copy = dir.path().join("tdln.sqlite");
    for (suffix, stamp) in SUFFIXES.into_iter().zip(files) {
        let len = stamp.as_ref().map_or(0, |s| s.len);
        if !suffix.is_empty() && len == 0 {
            continue;
        }
        let src = sidecar_path(path, suffix);
        let mut dest = File::create_new(sidecar_path(&copy, suffix))?;
        let bytes = if suffix.is_empty() && matches!(mode, CopyMode::Header) {
            len.min(65_536)
        } else {
            len
        };
        let copied = if suffix.is_empty() {
            copy_main_file_prefix(&src, bytes, &mut dest)?
        } else {
            let (file, _) = open_regular_file_nofollow(&src)?;
            std::io::copy(&mut file.take(bytes), &mut dest)?
        };
        if copied != bytes {
            return Err(StorageError::Io("database changed during preflight".into()));
        }
        if bytes < len {
            dest.set_len(len)?;
        }
    }
    let db = Connection::open_with_flags(
        &copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    inspect(db, &copy)
}

/// Match the selected namespace's Inspect binding. An unavailable binding
/// takes precedence over an unrelated vault left in the data directory.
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
        stable_snapshot(path, |files| {
            with_private_copy(path, files, CopyMode::Namespaces, |db, _| {
                query_all_namespaces(&db)
            })
        })?
    };
    Ok(SecretStore::inspect_backend(data_dir, namespace, &records)?
        == SecretBackendKind::EncryptedFile)
}

#[cfg(test)]
mod tests;
