use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::{Dir, DirBuilder};

use super::{SafePath, open_dir_nofollow_deletable};
use crate::CoreError;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn rename_noreplace_at(
    source_parent: impl std::os::fd::AsFd,
    src: &Path,
    parent: impl std::os::fd::AsFd,
    dst: &Path,
) -> std::io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    use rustix::io::Errno;

    match renameat_with(source_parent, src, parent, dst, RenameFlags::NOREPLACE) {
        // Linux can report EINVAL when the filesystem does not support this flag.
        Err(e @ (Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP)) => {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, e))
        }
        result => result.map_err(Into::into),
    }
}

/// A name moved out of a shared directory. Only the private, pinned directory
/// can be used for disposal. An interrupted operation leaves the file intact.
#[must_use]
#[derive(Debug)]
pub struct DisplacedFile {
    parent: Dir,
    dir: Dir,
    path: PathBuf,
}

impl SafePath {
    /// Preserve the actual occupant for inspection before replacing a file.
    pub fn displace(&self) -> Result<DisplacedFile, CoreError> {
        let (parent, _) = self.removal_target()?;
        DisplacedFile::take(parent, self.as_path()).map_err(Into::into)
    }
}

impl DisplacedFile {
    pub(super) fn take(parent: Dir, original: &Path) -> io::Result<Self> {
        let folder = format!(".tdln-rm-{}.stage", uuid::Uuid::new_v4().simple());
        let builder = &mut DirBuilder::new();
        #[cfg(unix)]
        cap_std::fs::DirBuilderExt::mode(builder, 0o700);
        parent.create_dir_with(&folder, builder)?;
        let dir = open_dir_nofollow_deletable(&parent, Path::new(&folder))?;
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            let meta = dir.dir_metadata()?;
            if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "staging directory is not private",
                ));
            }
        }
        let name = original.file_name().expect("validated file name");
        let path = original.with_file_name(folder).join(name);
        let saved = Self { parent, dir, path };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        match rename_noreplace_at(&saved.parent, Path::new(name), &saved.dir, Path::new(name)) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
            other => return other.map(|()| saved),
        }
        // The destination is inside a freshly created private directory.
        saved.parent.rename(name, &saved.dir, name)?;
        Ok(saved)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entry(&self) -> (&Dir, &Path) {
        (
            &self.dir,
            Path::new(self.path.file_name().expect("saved name")),
        )
    }

    pub fn metadata(&self) -> io::Result<cap_std::fs::Metadata> {
        let (dir, name) = self.entry();
        dir.symlink_metadata(name)
    }

    /// Flush both ends of the move before committing a replacement.
    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.dir.open(".")?.sync_all()?;
            self.parent.open(".")?.sync_all()?;
        }
        Ok(())
    }

    pub fn discard(&self) -> io::Result<()> {
        let (dir, name) = self.entry();
        dir.remove_file(name)
    }

    /// Never overwrite an entry that appeared while the file was held.
    pub fn restore(&self) -> io::Result<()> {
        let (dir, name) = self.entry();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        match rename_noreplace_at(dir, name, &self.parent, name) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
            result => return result,
        }
        dir.hard_link(name, &self.parent, name)?;
        self.discard()
    }

    #[cfg(unix)]
    pub(super) fn discard_if_same(&self, expected: &std::fs::Metadata) -> Result<bool, CoreError> {
        let result = self.metadata().and_then(|meta| {
            if !same_entry(&meta, expected) {
                return Ok(false);
            }
            self.discard().map(|()| true)
        });
        if !matches!(result, Ok(true))
            && let Err(e) = self.restore()
        {
            return Err(CoreError::UnsafePath(format!(
                "could not restore staged file, preserve '{}': {e}",
                self.path.display()
            )));
        }
        Ok(result?)
    }
}

#[cfg(unix)]
pub(super) fn same_entry(meta: &cap_std::fs::Metadata, expected: &std::fs::Metadata) -> bool {
    use cap_std::fs::MetadataExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let same_time = |actual: io::Result<cap_std::time::SystemTime>, original| matches!((actual, original), (Ok(a), Ok(b)) if a.into_std() == b);
    meta.is_file()
        && (meta.dev(), meta.ino()) == (expected.dev(), expected.ino())
        && meta.nlink() == expected.nlink()
        && meta.len() == expected.len()
        && same_time(meta.modified(), expected.modified())
        && same_time(meta.created(), expected.created())
}

impl Drop for DisplacedFile {
    fn drop(&mut self) {
        // Empty directories only. Never recursively remove recovery data.
        let _ = self.dir.try_clone().and_then(Dir::remove_open_dir);
    }
}
