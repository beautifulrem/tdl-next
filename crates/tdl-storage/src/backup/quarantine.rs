use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::StorageError;
use crate::fs_sec::{
    ensure_secure_dir, open_regular_file_nofollow, path_exists_non_symlink, reject_symlink_entry,
    sidecar_path, symlink_metadata_stable, sync_dir, validate_db_paths,
};

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Checks an existing non-empty SQLite database file header before opening it read-write, so a
/// non-SQLite file fails with [`StorageError::DatabaseCorrupted`] before SQLite can unlink
/// orphaned `-wal`/`-shm`/`-journal` sidecars.
pub fn check_sqlite_file_header(db_path: &Path) -> Result<(), StorageError> {
    if db_path.as_os_str() == ":memory:" || !path_exists_non_symlink(db_path)? {
        return Ok(());
    }
    let (mut file, _) = open_regular_file_nofollow(db_path)?;
    let mut header = [0u8; 16];
    let mut read = 0usize;
    while read < header.len() {
        let n = file.read(&mut header[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    if read == 0 {
        return Ok(());
    }
    if read < SQLITE_HEADER_MAGIC.len() || &header != SQLITE_HEADER_MAGIC {
        return Err(StorageError::DatabaseCorrupted(
            "file is not a database".to_string(),
        ));
    }
    Ok(())
}

/// Lazily created `0o700` quarantine directory inside `<data_dir>` for moving corrupted local
/// store files out of the way during `tdln recover --replace-corrupt`.
#[derive(Debug, Clone)]
pub struct QuarantineDir {
    data_dir: PathBuf,
    stamp: String,
    // Keep an observer in the caller so a subsequent error (including an
    // import or shutdown error) never loses the paths already moved.
    moved: Arc<Mutex<Vec<PathBuf>>>,
}

impl QuarantineDir {
    /// Prepares a lazy quarantine handle rooted in `data_dir`. No directory is created on disk
    /// until a corrupted file is actually quarantined.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let unix_secs = tdl_core::unix_time().as_secs();
        Self {
            data_dir: data_dir.into(),
            stamp: format_utc_quarantine_stamp(unix_secs),
            moved: Arc::default(),
        }
    }

    /// Returns the paths of all files quarantined so far.
    pub fn paths(&self) -> Vec<PathBuf> {
        self.moved.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Moves `db_path` and any existing `-wal`, `-shm`, and `-journal` sidecars into this
    /// quarantine directory.
    pub fn quarantine_sqlite_files(&mut self, db_path: &Path) -> Result<(), StorageError> {
        // The main file may fail the header check before SQLite validates
        // the sidecars. Reject an invalid member before moving any of them.
        validate_db_paths(db_path)?;
        self.quarantine_file(db_path)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            self.quarantine_file(&sidecar_path(db_path, suffix))?;
        }
        Ok(())
    }

    /// Moves a single existing regular non-symlink file into this quarantine directory.
    /// Returns `Ok(None)` if `src` does not exist.
    pub fn quarantine_file(&mut self, src: &Path) -> Result<Option<PathBuf>, StorageError> {
        if !path_exists_non_symlink(src)? {
            return Ok(None);
        }
        let meta = symlink_metadata_stable(src)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(StorageError::UnsafePath(format!(
                "refusing to quarantine non-regular file '{}'",
                src.display()
            )));
        }
        let file_name = src.file_name().ok_or_else(|| {
            StorageError::UnsafePath(format!(
                "cannot quarantine path '{}' without a file name",
                src.display()
            ))
        })?;

        let mut moved = self.moved.lock().unwrap_or_else(|e| e.into_inner());
        let quarantine_dir = match moved.first().and_then(|path| path.parent()) {
            Some(dir) => {
                ensure_secure_dir(dir)?;
                dir.to_owned()
            }
            None => self.create_dir()?,
        };
        let dst = quarantine_dir.join(file_name);
        if path_exists_non_symlink(&dst)? {
            return Err(StorageError::UnsafePath(format!(
                "quarantined file '{}' already exists",
                dst.display()
            )));
        }
        fs::rename(src, &dst).map_err(|e| {
            StorageError::Io(format!(
                "failed to quarantine '{}' to '{}': {e}",
                src.display(),
                dst.display()
            ))
        })?;
        sync_dir(&quarantine_dir);
        sync_dir(&self.data_dir);
        moved.push(dst.clone());
        Ok(Some(dst))
    }

    fn create_dir(&self) -> Result<PathBuf, StorageError> {
        ensure_secure_dir(&self.data_dir)?;
        let mut sequence = 0u64;
        loop {
            let name = if sequence == 0 {
                format!("corrupt-{}", self.stamp)
            } else {
                format!("corrupt-{}-{sequence}", self.stamp)
            };
            let candidate = self.data_dir.join(name);
            reject_symlink_entry(&candidate)?;
            match create_dir_exclusive_0700(&candidate) {
                Ok(()) => {
                    ensure_secure_dir(&candidate)?;
                    sync_dir(&self.data_dir);
                    return Ok(candidate);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    sequence += 1;
                }
                Err(e) => {
                    return Err(StorageError::Io(format!(
                        "cannot create quarantine directory '{}': {e}",
                        candidate.display()
                    )));
                }
            }
        }
    }
}

fn create_dir_exclusive_0700(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn format_utc_quarantine_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}-{hour:02}_{minute:02}_{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_the_complete_sqlite_set_before_moving_any_member() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("tdln.sqlite");
        let wal = sidecar_path(&db, "-wal");
        let shm = sidecar_path(&db, "-shm");
        fs::write(&db, b"damaged").expect("db");
        fs::write(&wal, b"original wal").expect("wal");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&db, &shm).expect("invalid sidecar");
        #[cfg(not(unix))]
        fs::create_dir(&shm).expect("invalid sidecar");
        let mut q = QuarantineDir::new(tmp.path());
        assert!(matches!(
            q.quarantine_sqlite_files(&db),
            Err(StorageError::UnsafePath(_))
        ));
        assert!(q.paths().is_empty());
        assert_eq!(fs::read(&db).expect("unchanged db"), b"damaged");
        assert_eq!(fs::read(&wal).expect("unchanged wal"), b"original wal");
        assert_eq!(fs::read_dir(tmp.path()).expect("directory").count(), 3);
    }

    #[test]
    fn repeated_move_preserves_the_original_and_the_path_on_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("tdln.sqlite");
        fs::write(&db, b"original").expect("db");
        let mut q = QuarantineDir::new(tmp.path());
        let observer = q.clone();
        q.quarantine_sqlite_files(&db).expect("first move");
        fs::write(&db, b"replacement").expect("new db");
        assert!(q.quarantine_sqlite_files(&db).is_err());
        let paths = observer.paths();
        assert_eq!(paths.len(), 1);
        assert_eq!(fs::read(&paths[0]).expect("quarantine"), b"original");
        assert_eq!(fs::read(&db).expect("new db"), b"replacement");
    }
}
