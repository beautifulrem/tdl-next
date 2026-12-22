use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::CancelToken;
use crate::error::EngineError;
use crate::scheduler::UploadChecks;
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum OsIdentity {
    Pair((u64, u64)),
    Hash(u64),
}

impl OsIdentity {
    #[cfg(unix)]
    pub(super) fn directory(dir: &cap_std::fs::Dir) -> std::io::Result<Self> {
        use cap_std::fs::MetadataExt as _;
        let meta = dir.dir_metadata()?;
        Ok(Self::Pair((meta.dev(), meta.ino())))
    }

    #[cfg(windows)]
    pub(super) fn directory(dir: &cap_std::fs::Dir) -> std::io::Result<Self> {
        same_file::Handle::from_file(dir.try_clone()?.into_std_file()).map(Self::from_handle)
    }

    #[cfg(windows)]
    fn from_handle(handle: same_file::Handle) -> Self {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        handle.hash(&mut hasher);
        Self::Hash(hasher.finish())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct FileIdentity {
    os: Option<OsIdentity>,
    pub(super) size: u64,
    mtime_secs: i64,
    mtime_subsec_nanos: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<[u8; 32]>,
}

pub(super) fn metadata(mut id: FileIdentity) -> FileIdentity {
    id.sha256 = None;
    id
}

impl FileIdentity {
    pub(super) fn from_path(_path: &Path, meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let os = {
            use std::os::unix::fs::MetadataExt;
            Some(OsIdentity::Pair((meta.dev(), meta.ino())))
        };
        #[cfg(windows)]
        let os = same_file::Handle::from_path(_path)
            .ok()
            .map(OsIdentity::from_handle);
        #[cfg(not(any(unix, windows)))]
        let os = None;
        Self::from_parts(os, meta.len(), meta.modified())
    }

    fn from_parts(
        os: Option<OsIdentity>,
        size: u64,
        modified: std::io::Result<std::time::SystemTime>,
    ) -> Self {
        let mtime = modified
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        Self {
            os,
            size,
            mtime_secs: mtime.as_secs() as i64,
            mtime_subsec_nanos: mtime.subsec_nanos(),
            sha256: None,
        }
    }

    pub(super) fn from_entry(
        _dir: &cap_std::fs::Dir,
        _name: &std::ffi::OsStr,
        _meta: &cap_std::fs::Metadata,
    ) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            let os = OsIdentity::Pair((_meta.dev(), _meta.ino()));
            Ok(Self::from_parts(
                Some(os),
                _meta.len(),
                _meta.modified().map(|t| t.into_std()),
            ))
        }
        #[cfg(windows)]
        Self::from_open(Self::entry_file(_dir, _name)?)
    }

    #[cfg(windows)]
    fn from_open(file: File) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        let os = OsIdentity::from_handle(same_file::Handle::from_file(file)?);
        Ok(Self::from_parts(Some(os), meta.len(), meta.modified()))
    }

    #[cfg(windows)]
    pub(super) fn entry_file(
        dir: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<File> {
        use cap_std::fs::{OpenOptions, OpenOptionsExt as _};
        let mut options = OpenOptions::new();
        options
            .access_mode(0)
            .custom_flags(winx::file::Flags::FILE_FLAG_OPEN_REPARSE_POINT.bits());
        Ok(dir.open_with(name, &options)?.into_std())
    }

    pub(super) fn same_file(&self, path: &Path, meta: &std::fs::Metadata) -> bool {
        meta.is_file() && self.os.is_some() && self.os == Self::from_path(path, meta).os
    }

    /// A hard link identifies the file, but cannot identify its original parent.
    pub(super) fn unique_entry_at(
        &self,
        dir: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<bool> {
        let meta = match dir.symlink_metadata(name) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            Ok(meta.nlink() == 1 && self.same_entry(&meta))
        }
        #[cfg(windows)]
        {
            if !meta.is_file() {
                return Ok(false);
            }
            let file = Self::entry_file(dir, name)?;
            let info = winx::winapi_util::file::information(&file)?;
            Ok(info.number_of_links() == 1 && self.same_entry(&file)?)
        }
    }

    #[cfg(unix)]
    pub(super) fn same_entry(&self, meta: &cap_std::fs::Metadata) -> bool {
        use cap_std::fs::MetadataExt as _;
        meta.is_file() && self.os == Some(OsIdentity::Pair((meta.dev(), meta.ino())))
    }

    #[cfg(windows)]
    pub(super) fn same_entry(&self, file: &std::fs::File) -> std::io::Result<bool> {
        let handle = same_file::Handle::from_file(file.try_clone()?)?;
        Ok(self.os == Some(OsIdentity::from_handle(handle)))
    }

    /// The upload receipt key predates content digests. Keep its field order
    /// stable so a retry can find confirmations written by earlier releases.
    pub(super) fn hash_metadata(&self, hasher: &mut Sha256) {
        hasher.update(self.size.to_le_bytes());
        hasher.update(self.mtime_secs.to_le_bytes());
        hasher.update(self.mtime_subsec_nanos.to_le_bytes());
    }

    /// Hashes the file's current contents into `sha256`, failing if the metadata captured in
    /// `self` no longer describes the file when the read finishes. When `part_size` is given,
    /// the same single pass also records a per-part digest so wire payloads can be verified
    /// before every send without a second read.
    pub(super) fn fingerprint(
        &mut self,
        path: &Path,
        cancel: Option<&CancelToken>,
        part_size: Option<i32>,
    ) -> Result<Option<UploadChecks>, EngineError> {
        let file = crate::disk::open_regular_file(path, "upload input")?;
        self.fingerprint_open(path, file, cancel, part_size)
    }

    pub(super) fn fingerprint_open(
        &mut self,
        path: &Path,
        mut f: File,
        cancel: Option<&CancelToken>,
        part_size: Option<i32>,
    ) -> Result<Option<UploadChecks>, EngineError> {
        let mut checks = part_size.map(|part_size| UploadChecks {
            size: self.size,
            part_size,
            hashes: Vec::new(),
        });
        let mut h = Sha256::new();
        let mut buf = vec![0_u8; part_size.unwrap_or(128 * 1024) as usize];
        let mut remaining = self.size;
        let changed = || {
            EngineError::Integrity(format!(
                "upload input '{}' changed during inspection",
                path.display()
            ))
        };
        while remaining > 0 {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(EngineError::Canceled);
            }
            let n = remaining.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n]).map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => changed(),
                _ => EngineError::from_io_with_path(path.display().to_string(), e),
            })?;
            h.update(&buf[..n]);
            if let Some(c) = checks.as_mut() {
                c.hashes.push(Sha256::digest(&buf[..n]).into());
            }
            remaining -= n as u64;
        }
        #[cfg(unix)]
        let current = Self::from_path(path, &f.metadata()?);
        #[cfg(windows)]
        let current = Self::from_open(f)?;
        if current != metadata(*self) {
            return Err(changed());
        }
        self.sha256 = Some(h.finalize().into());
        Ok(checks)
    }

    /// A changed identity is conclusive. Failed reads must leave removal
    /// pending so recovery can retry without losing the delivery record.
    pub(super) fn matches(
        &self,
        path: &Path,
        meta: &std::fs::Metadata,
        cancel: Option<&CancelToken>,
    ) -> Result<bool, EngineError> {
        self.matches_with(path, Self::from_path(path, meta), cancel, || {
            crate::disk::open_regular_file(path, "upload input")
        })
    }

    pub(super) fn matches_with(
        &self,
        path: &Path,
        mut current: Self,
        cancel: Option<&CancelToken>,
        open: impl FnOnce() -> Result<File, EngineError>,
    ) -> Result<bool, EngineError> {
        if self.sha256.is_none() {
            return Ok(false);
        }
        if self.os.is_some() && current.os.is_none() {
            return Err(EngineError::Io(format!(
                "cannot verify upload file identity at '{}'",
                path.display()
            )));
        }
        if current != metadata(*self) {
            return Ok(false);
        }
        current.fingerprint_open(path, open()?, cancel, None)?;
        Ok(self == &current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_recheck_honors_cancellation_and_detects_truncation_after_stat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"original").expect("write");
        let meta = std::fs::metadata(&path).expect("stat");
        let mut identity = FileIdentity::from_path(&path, &meta);
        identity
            .fingerprint(&path, None, None)
            .expect("fingerprint");
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(
            identity.matches(&path, &meta, Some(&cancel)),
            Err(EngineError::Canceled)
        );
        std::fs::write(&path, b"short").expect("truncate");
        assert!(matches!(
            identity.matches(&path, &meta, None),
            Err(EngineError::Integrity(_))
        ));
    }

    #[test]
    fn file_identity_accepts_legacy_pair_records() {
        let legacy: FileIdentity = serde_json::from_value(serde_json::json!({
            "os": [1, 2],
            "size": 3,
            "mtime_secs": 4,
            "mtime_subsec_nanos": 5
        }))
        .expect("legacy identity");
        assert_eq!(legacy.os, Some(OsIdentity::Pair((1, 2))));
        let hashed: FileIdentity = serde_json::from_value(serde_json::json!({
            "os": 99,
            "size": 3,
            "mtime_secs": 4,
            "mtime_subsec_nanos": 5
        }))
        .expect("hashed identity");
        assert_eq!(hashed.os, Some(OsIdentity::Hash(99)));
    }
}
