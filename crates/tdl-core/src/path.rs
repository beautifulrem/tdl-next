use cap_fs_ext::{FollowSymlinks, OpenOptions, OpenOptionsFollowExt, ambient_authority};
use cap_std::fs::Dir;
use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::CoreError;

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

/// Returns true if `segment`'s base stem (case-insensitive) is a Windows reserved DOS device name.
pub(crate) fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .trim_end_matches(['.', ' '])
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    WINDOWS_RESERVED_STEMS
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Validates a single relative path segment (filename or directory name) for cross-platform safety.
pub fn validate_path_segment(seg: &str) -> Result<(), CoreError> {
    if seg.is_empty() {
        return Err(CoreError::UnsafePath(
            "path segment must not be empty".to_string(),
        ));
    }
    if seg == "." || seg == ".." {
        return Err(CoreError::UnsafePath(format!(
            "dot path segment '{seg}' is not allowed"
        )));
    }
    if seg.len() > 255 {
        return Err(CoreError::InvalidFilename(format!(
            "path segment exceeds 255 UTF-8 bytes ({})",
            seg.len()
        )));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(CoreError::InvalidFilename(format!(
            "path segment '{seg}' must not end with '.' or space"
        )));
    }
    for ch in seg.chars() {
        if ch == '\0' || ch.is_control() {
            return Err(CoreError::InvalidFilename(
                "path segment contains NUL or control character".to_string(),
            ));
        }
        if crate::text::is_bidi_control(ch) {
            return Err(CoreError::InvalidFilename(
                "path segment contains Unicode bidirectional control character".to_string(),
            ));
        }
        if is_reserved_filename_char(ch) {
            return Err(CoreError::InvalidFilename(format!(
                "path segment '{seg}' contains illegal character '{ch}'"
            )));
        }
    }
    if is_windows_reserved_name(seg) {
        return Err(CoreError::InvalidFilename(format!(
            "path segment '{seg}' uses a Windows reserved device name"
        )));
    }
    Ok(())
}

/// Path separators and the characters Windows forbids in file names (`/ \ < > : " | ? *`),
/// rejected in every path segment on every platform.
pub(crate) fn is_reserved_filename_char(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
}

/// Sanitizes a single filename component so it passes [`validate_path_segment`] and fits `max_bytes`.
///
/// Replaces illegal characters (`NUL`, controls, `< > : " / \ | ? *`) with `_`, trims outer
/// whitespace and trailing dots/spaces, prefixes Windows reserved device stems with `_`, and
/// truncates cleanly on a UTF-8 boundary (preserving extension when possible).
pub fn sanitize_filename_component(input: &str, max_bytes: usize) -> Result<String, CoreError> {
    let limit = max_bytes.min(255);
    if limit == 0 {
        return Err(CoreError::InvalidFilename(
            "max_bytes must be at least 1".to_string(),
        ));
    }

    let mut cleaned = String::with_capacity(input.len());
    for ch in input.chars() {
        if crate::text::is_bidi_control(ch) {
            continue;
        }
        if ch == '\0' || ch.is_control() || is_reserved_filename_char(ch) {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(CoreError::InvalidFilename(format!(
            "filename '{input}' is empty or invalid after sanitization"
        )));
    }

    let mut safe = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if safe.len() > limit {
        safe = truncate_utf8_preserving_ext(&safe, limit);
        safe = safe.trim_end_matches(['.', ' ']).to_string();
        if safe.is_empty() || safe == "." || safe == ".." {
            return Err(CoreError::InvalidFilename(format!(
                "filename '{input}' cannot fit within {limit} bytes"
            )));
        }
        if is_windows_reserved_name(&safe) {
            safe = format!("_{safe}");
            if safe.len() > limit {
                safe = truncate_utf8_floor(&safe, limit)
                    .trim_end_matches(['.', ' '])
                    .to_string();
                debug_assert!(safe.starts_with('_'));
            }
        }
    }

    validate_path_segment(&safe)?;
    Ok(safe)
}

pub(crate) fn truncate_utf8_floor(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(max_bytes)]
}

fn truncate_utf8_preserving_ext(s: &str, max_bytes: usize) -> String {
    if let Some(dot_idx) = s.rfind('.') {
        let ext = &s[dot_idx..];
        if ext.len() > 1 && ext.len() < max_bytes {
            let stem_budget = max_bytes - ext.len();
            let stem = truncate_utf8_floor(&s[..dot_idx], stem_budget);
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    truncate_utf8_floor(s, max_bytes).to_string()
}

/// Contained, symlink-free, TOCTOU-hardened output path anchored inside a canonical base directory.
#[derive(Clone)]
pub struct SafePath {
    canon_base: PathBuf,
    relative_path: PathBuf,
    resolved_path: PathBuf,
    root: Arc<Dir>,
}

impl fmt::Debug for SafePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SafePath")
            .field("base_dir", &self.canon_base)
            .field("relative_path", &self.relative_path)
            .field("resolved_path", &self.resolved_path)
            .finish_non_exhaustive()
    }
}

impl PartialEq for SafePath {
    fn eq(&self, other: &Self) -> bool {
        self.canon_base == other.canon_base
            && self.relative_path == other.relative_path
            && self.resolved_path == other.resolved_path
    }
}

impl Eq for SafePath {}

impl SafePath {
    /// Resolves `rel_path` strictly inside existing directory `base_dir`.
    ///
    /// Rejects `..`, absolute paths, Windows drive/UNC prefixes, `\` traversal tricks,
    /// symlinks anywhere inside `base_dir` (including dangling symlinks), illegal characters,
    /// and Windows reserved names.
    pub fn resolve_contained(base_dir: &Path, rel_path: &Path) -> Result<Self, CoreError> {
        let segments = parse_and_validate_relative(rel_path)?;
        Self::resolve_contained_segments(base_dir, &segments, false)
    }

    /// Resolves `rel_path` to an existing directory strictly inside `base_dir`, with the same
    /// traversal and symlink protections as [`Self::resolve_contained`].
    pub fn resolve_contained_dir(base_dir: &Path, rel_path: &Path) -> Result<Self, CoreError> {
        let segments = parse_and_validate_relative(rel_path)?;
        Self::resolve_contained_segments(base_dir, &segments, true)
    }

    /// Validates `rel_path`, creates `base_dir` if it does not yet exist, then resolves `rel_path`
    /// strictly inside it without touching disk when `rel_path` is invalid.
    pub fn resolve_contained_or_create_base(
        base_dir: &Path,
        rel_path: &Path,
    ) -> Result<Self, CoreError> {
        let segments = parse_and_validate_relative(rel_path)?;
        std::fs::create_dir_all(base_dir)?;
        Self::resolve_contained_segments(base_dir, &segments, false)
    }

    /// Preview a contained file without creating missing base directories. The result is
    /// advisory only; writers must still resolve a SafePath at execution time.
    pub fn preview_contained(base: &Path, relative: &Path) -> Result<PathBuf, CoreError> {
        let segments = parse_and_validate_relative(relative)?;
        let absolute = std::path::absolute(base)?;
        let mut ancestor = absolute.as_path();
        while !ancestor.try_exists()? {
            ancestor = ancestor
                .parent()
                .ok_or_else(|| CoreError::UnsafePath("no existing output ancestor".into()))?;
        }
        let mut root = std::fs::canonicalize(ancestor)?;
        let check_dir = |root: &Path| -> Result<(), CoreError> {
            if !root.is_dir() {
                return Err(CoreError::UnsafePath(format!(
                    "base path '{}' is not a directory",
                    root.display()
                )));
            }
            Ok(())
        };
        check_dir(&root)?;
        // Preserve native components in -d, including Unix backslashes and non-UTF-8 names.
        for component in absolute
            .strip_prefix(ancestor)
            .map_err(|e| CoreError::UnsafePath(e.to_string()))?
            .components()
        {
            match component {
                std::path::Component::ParentDir => {
                    root.pop();
                }
                std::path::Component::Normal(name) => {
                    root.push(name);
                    if root.try_exists()? {
                        root = std::fs::canonicalize(&root)?;
                        check_dir(&root)?;
                    }
                }
                std::path::Component::CurDir => {}
                _ => return Err(CoreError::UnsafePath("unexpected root component".into())),
            }
        }
        walk_and_verify_contained(&root, &segments, false)
    }

    fn resolve_contained_segments(
        base_dir: &Path,
        segments: &[String],
        allow_dir_last: bool,
    ) -> Result<Self, CoreError> {
        let canon_base = std::fs::canonicalize(base_dir).map_err(|e| {
            CoreError::UnsafePath(format!(
                "cannot canonicalize base directory '{}': {e}",
                base_dir.display()
            ))
        })?;
        let base_meta = std::fs::metadata(&canon_base)?;
        if !base_meta.is_dir() {
            return Err(CoreError::UnsafePath(format!(
                "base path '{}' is not a directory",
                canon_base.display()
            )));
        }

        let root = Dir::open_ambient_dir(&canon_base, ambient_authority())?;
        let resolved_path = walk_and_verify_contained(&canon_base, segments, allow_dir_last)?;
        let mut clean_rel = PathBuf::new();
        for seg in segments {
            clean_rel.push(seg);
        }

        Ok(Self {
            canon_base,
            relative_path: clean_rel,
            resolved_path,
            root: Arc::new(root),
        })
    }

    /// Canonicalized base directory.
    pub fn base_dir(&self) -> &Path {
        &self.canon_base
    }

    /// Normalized relative path inside `base_dir`.
    pub fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    /// Full resolved path anchored under `base_dir`.
    pub fn as_path(&self) -> &Path {
        &self.resolved_path
    }

    /// Creates missing parent directories one segment at a time, verifying no symlink swaps.
    pub fn create_parent_dirs_checked(&self) -> Result<(), CoreError> {
        let components: Vec<_> = self.relative_path.iter().collect();
        let mut relative = PathBuf::new();
        for seg in &components[..components.len().saturating_sub(1)] {
            relative.push(seg);
            match self.root.symlink_metadata(&relative) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(CoreError::UnsafePath(format!(
                            "parent directory '{}' is a symlink",
                            relative.display()
                        )));
                    }
                    if !meta.is_dir() {
                        return Err(CoreError::UnsafePath(format!(
                            "parent path '{}' exists and is not a directory",
                            relative.display()
                        )));
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if let Err(create_err) = self.root.create_dir(&relative) {
                        if create_err.kind() == ErrorKind::AlreadyExists {
                            let meta = self.root.symlink_metadata(&relative)?;
                            if meta.file_type().is_symlink() || !meta.is_dir() {
                                return Err(CoreError::UnsafePath(format!(
                                    "parent path '{}' raced with unsafe entry",
                                    relative.display()
                                )));
                            }
                        } else {
                            return Err(CoreError::Io(create_err.to_string()));
                        }
                    }
                }
                Err(e) => return Err(CoreError::Io(e.to_string())),
            }
        }
        Ok(())
    }

    /// Re-verifies every existing segment inside `base_dir` to detect symlink swaps prior to rename/open.
    pub fn reverify(&self) -> Result<(), CoreError> {
        let segments = parse_and_validate_relative(&self.relative_path)?;
        let verified = walk_and_verify_contained(&self.canon_base, &segments, false)?;
        if verified != self.resolved_path {
            return Err(CoreError::UnsafePath(
                "resolved path changed during reverification".to_string(),
            ));
        }
        Ok(())
    }

    /// Removes an existing regular file through capability-relative parent handles.
    /// Symlinks and non-regular files are refused.
    pub fn remove_existing_file_checked(&self) -> Result<bool, CoreError> {
        self.remove_file_checked(None)
    }

    /// Removes an existing regular file only when it still has the expected identity.
    pub fn remove_existing_file_if_same(
        &self,
        expected: &std::fs::Metadata,
    ) -> Result<bool, CoreError> {
        self.remove_file_checked(Some(expected))
    }

    fn remove_file_checked(&self, expected: Option<&std::fs::Metadata>) -> Result<bool, CoreError> {
        let segments = parse_and_validate_relative(&self.relative_path)?;
        let (name, parents) = segments
            .split_last()
            .ok_or_else(|| CoreError::UnsafePath("empty relative path".to_string()))?;
        let mut parent = self.root.try_clone()?;
        for segment in parents {
            parent = open_dir_nofollow_deletable(&parent, Path::new(segment))?;
        }
        let name = Path::new(name);
        let meta = match parent.symlink_metadata(name) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(CoreError::UnsafePath(format!(
                "staged path '{}' is not a regular file",
                self.resolved_path.display()
            )));
        }
        #[cfg(unix)]
        if let Some(expected) = expected {
            use std::os::unix::fs::MetadataExt as _;
            let same_identity = (
                cap_fs_ext::MetadataExt::dev(&meta),
                cap_fs_ext::MetadataExt::ino(&meta),
            ) == (expected.dev(), expected.ino());
            let same_modified = match (meta.modified(), expected.modified()) {
                (Ok(actual), Ok(original)) => actual.into_std() == original,
                _ => false,
            };
            let same_created = match (meta.created(), expected.created()) {
                (Ok(actual), Ok(original)) => actual.into_std() == original,
                _ => false,
            };
            if !same_identity || !same_modified || !same_created || meta.len() != expected.len() {
                return Ok(false);
            }
        }
        #[cfg(not(unix))]
        if expected.is_some() {
            // Unix exposes a stable inode identity here. On other platforms, preserve the
            // file when identity cannot be proven rather than risk deleting a replacement.
            return Ok(false);
        }
        parent.remove_file(name)?;
        Ok(true)
    }

    /// Removes an existing directory tree through capability-relative handles, refusing
    /// symlinks at every level. Returns `false` when the directory is already absent.
    pub fn remove_dir_tree_checked(&self) -> Result<bool, CoreError> {
        let segments = parse_and_validate_relative(&self.relative_path)?;
        let (name, parents) = segments
            .split_last()
            .ok_or_else(|| CoreError::UnsafePath("empty relative path".to_string()))?;
        let mut parent = self.root.try_clone()?;
        for segment in parents {
            parent = open_dir_nofollow_deletable(&parent, Path::new(segment))?;
        }
        remove_dir_tree_at(&parent, Path::new(name), 0)
    }

    /// Creates parent directories safely, reverifies containment, and atomically creates a new file
    /// for reading and writing. Existing files and final-path symlinks are refused.
    pub fn open_staged_new(&self) -> Result<File, CoreError> {
        self.create_parent_dirs_checked()?;
        self.reverify()?;
        self.open_staged_new_verified()
    }

    fn open_staged_new_verified(&self) -> Result<File, CoreError> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        Ok(self
            .root
            .open_with(&self.relative_path, &options)?
            .into_std())
    }
}

fn open_dir_nofollow_deletable(parent: &Dir, name: &Path) -> std::io::Result<Dir> {
    #[cfg(unix)]
    {
        use cap_fs_ext::DirExt as _;
        parent.open_dir_nofollow(name)
    }
    #[cfg(windows)]
    {
        use cap_primitives::fs::{OpenOptions, OpenOptionsExt as _, open};
        use io_lifetimes::AsFilelike as _;
        use std::os::windows::fs::MetadataExt;

        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;

        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        let file = open(&parent.as_filelike_view::<std::fs::File>(), name, &options)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "directory changed to a non-directory or reparse point during open",
            ));
        }
        Ok(Dir::from_std_file(file))
    }
    #[cfg(not(any(unix, windows)))]
    {
        use cap_fs_ext::DirExt as _;
        parent.open_dir_nofollow(name)
    }
}

#[cfg(windows)]
fn clear_windows_readonly(dir: &Dir, name: &Path) -> std::io::Result<()> {
    let meta = match dir.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        dir.set_permissions(name, permissions)?;
    }
    Ok(())
}

const MAX_REMOVED_TREE_DEPTH: usize = 64;

fn remove_dir_tree_at(parent: &Dir, name: &Path, depth: usize) -> Result<bool, CoreError> {
    if depth > MAX_REMOVED_TREE_DEPTH {
        return Err(CoreError::UnsafePath(format!(
            "directory removal nesting exceeded limit ({MAX_REMOVED_TREE_DEPTH}) at '{}'",
            name.display()
        )));
    }
    let meta = match parent.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CoreError::UnsafePath(format!(
            "refusing to remove non-directory or symlink '{}'",
            name.display()
        )));
    }
    let dir = open_dir_nofollow_deletable(parent, name)?;
    let entries = dir.entries()?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry?;
        let child_name = PathBuf::from(entry.file_name());
        let child_type = entry.file_type()?;
        children.push((child_name, child_type));
    }
    for (child_name, child_type) in children {
        if child_type.is_dir() && !child_type.is_symlink() {
            remove_dir_tree_at(&dir, &child_name, depth + 1)?;
        } else {
            #[cfg(windows)]
            clear_windows_readonly(&dir, &child_name)?;
            match dir.remove_file(&child_name) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    #[cfg(windows)]
                    {
                        // Directory symlinks require RemoveDirectoryW on Windows. Both
                        // operations act on the link itself and never follow its target.
                        match dir.remove_dir(&child_name) {
                            Ok(()) => {}
                            Err(_) => return Err(err.into()),
                        }
                    }
                    #[cfg(not(windows))]
                    return Err(err.into());
                }
            }
        }
    }
    #[cfg(windows)]
    clear_windows_readonly(parent, name)?;
    match parent.remove_dir(name) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn parse_and_validate_relative(rel_path: &Path) -> Result<Vec<String>, CoreError> {
    let raw = rel_path
        .to_str()
        .ok_or_else(|| CoreError::UnsafePath("relative path must be valid UTF-8".to_string()))?;
    if raw.is_empty() {
        return Err(CoreError::UnsafePath(
            "relative path must not be empty".to_string(),
        ));
    }
    if rel_path.is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        return Err(CoreError::UnsafePath(format!(
            "absolute path '{raw}' is not allowed"
        )));
    }
    if has_windows_drive_prefix(raw) {
        return Err(CoreError::UnsafePath(format!(
            "Windows drive path '{raw}' is not allowed"
        )));
    }

    // Split on BOTH `/` and `\` so backslashes cannot smuggle traversal across platforms.
    let mut segments = Vec::new();
    for seg in raw.split(['/', '\\']) {
        validate_path_segment(seg)?;
        segments.push(seg.to_string());
    }
    debug_assert!(!segments.is_empty());
    Ok(segments)
}

fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(windows)]
fn is_windows_delete_pending(err: &std::io::Error) -> bool {
    // On NTFS, `DeleteFileW` briefly marks a directory entry DELETE_PENDING while another handle
    // closes; concurrent `symlink_metadata`/`canonicalize` observes `ERROR_ACCESS_DENIED` (5).
    err.kind() == ErrorKind::PermissionDenied && err.raw_os_error() == Some(5)
}

#[cfg(not(windows))]
fn is_windows_delete_pending(_err: &std::io::Error) -> bool {
    false
}

#[cfg(windows)]
fn is_windows_ntfs_deleted_path(path: &Path) -> bool {
    use std::path::Component;

    // Windows 10+ NTFS POSIX unlink moves open handles into `\\?\<vol>:\$Extend\$Deleted\<id>`
    // so the original name can be unlinked immediately; `GetFinalPathNameByHandleW` inside
    // `canonicalize` then reports that transient system path.
    let mut comps = path.components();
    matches!(
        (
            comps.next(),
            comps.next(),
            comps.next(),
            comps.next(),
            comps.next(),
        ),
        (
            Some(Component::Prefix(_)),
            Some(Component::RootDir),
            Some(Component::Normal(a)),
            Some(Component::Normal(b)),
            Some(Component::Normal(_)),
        ) if a.to_str().is_some_and(|s| s.eq_ignore_ascii_case("$Extend"))
            && b.to_str().is_some_and(|s| s.eq_ignore_ascii_case("$Deleted"))
    )
}

#[cfg(not(windows))]
fn is_windows_ntfs_deleted_path(_path: &Path) -> bool {
    false
}

fn retry_transient_path_race(attempts: &mut u8) -> bool {
    if *attempts >= 8 {
        return false;
    }
    *attempts += 1;
    std::thread::yield_now();
    if *attempts >= 4 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    true
}

enum SegmentStep {
    Verified,
    Missing,
    Retry,
}

fn retry_or_io(attempts: &mut u8, err: &std::io::Error) -> Result<SegmentStep, CoreError> {
    if retry_transient_path_race(attempts) {
        Ok(SegmentStep::Retry)
    } else {
        Err(CoreError::Io(err.to_string()))
    }
}

fn check_contained_segment(
    canon_base: &Path,
    next: &Path,
    is_last: bool,
    allow_dir_last: bool,
    attempts: &mut u8,
) -> Result<SegmentStep, CoreError> {
    let meta = match std::fs::symlink_metadata(next) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SegmentStep::Missing),
        Err(e) if is_windows_delete_pending(&e) => return retry_or_io(attempts, &e),
        Err(e) => return Err(CoreError::Io(e.to_string())),
    };
    if meta.file_type().is_symlink() {
        return Err(CoreError::UnsafePath(format!(
            "symlink not allowed inside base directory: '{}'",
            next.display()
        )));
    }
    if !is_last && !meta.is_dir() {
        return Err(CoreError::UnsafePath(format!(
            "intermediate component '{}' is not a directory",
            next.display()
        )));
    }
    if is_last && !((allow_dir_last && meta.is_dir()) || (!allow_dir_last && meta.is_file())) {
        let detail = if meta.is_dir() {
            "is a directory"
        } else {
            "is not a regular file"
        };
        return Err(CoreError::UnsafePath(format!(
            "target path '{}' {detail}",
            next.display()
        )));
    }
    let canon_next = match std::fs::canonicalize(next) {
        Ok(p) => p,
        Err(e) if is_windows_delete_pending(&e) => return retry_or_io(attempts, &e),
        Err(e) if e.kind() == ErrorKind::NotFound => match std::fs::symlink_metadata(next) {
            Err(e2) if e2.kind() == ErrorKind::NotFound => return Ok(SegmentStep::Missing),
            Ok(m2) if m2.file_type().is_symlink() => {
                return Err(CoreError::UnsafePath(format!(
                    "symlink not allowed inside base directory: '{}'",
                    next.display()
                )));
            }
            Ok(_) => return retry_or_io(attempts, &e),
            Err(e2) if is_windows_delete_pending(&e2) => return retry_or_io(attempts, &e2),
            Err(e2) => return Err(CoreError::Io(e2.to_string())),
        },
        Err(e) => return Err(CoreError::Io(e.to_string())),
    };
    if !canon_next.starts_with(canon_base) {
        if is_windows_ntfs_deleted_path(&canon_next) && retry_transient_path_race(attempts) {
            return Ok(SegmentStep::Retry);
        }
        return Err(CoreError::UnsafePath(format!(
            "resolved path '{}' escaped base '{}'",
            canon_next.display(),
            canon_base.display()
        )));
    }
    Ok(SegmentStep::Verified)
}

fn walk_and_verify_contained(
    canon_base: &Path,
    segments: &[String],
    allow_dir_last: bool,
) -> Result<PathBuf, CoreError> {
    let mut cur = canon_base.to_path_buf();
    let last_idx = segments.len() - 1;

    for (idx, seg) in segments.iter().enumerate() {
        let next = cur.join(seg);
        let mut attempts = 0u8;
        let missing_tail = loop {
            match check_contained_segment(
                canon_base,
                &next,
                idx == last_idx,
                allow_dir_last,
                &mut attempts,
            )? {
                SegmentStep::Verified => break false,
                SegmentStep::Missing => break true,
                SegmentStep::Retry => continue,
            }
        };
        cur = next;
        if missing_tail {
            for tail in &segments[idx + 1..] {
                cur.push(tail);
            }
            break;
        }
    }

    if !cur.starts_with(canon_base) || cur == canon_base {
        return Err(CoreError::UnsafePath(format!(
            "resolved path '{}' is not strictly contained in '{}'",
            cur.display(),
            canon_base.display()
        )));
    }
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn blocks_go_iter_test_traversal_escapes() {
        // Reproduces Go app/dl/iter_test.go:146-204 escape cases
        let tmp = tempdir().expect("tempdir");
        let dl_dir = tmp.path().join("downloads");
        std::fs::create_dir_all(&dl_dir).expect("mkdir");

        // Case 1: Template: "../escaped_10"
        let err1 = SafePath::resolve_contained(&dl_dir, Path::new("../escaped_10"))
            .expect_err("must reject parent traversal from template");
        assert!(matches!(err1, CoreError::UnsafePath(_)));

        // Case 2: Un-sanitized FileName: "../by_filename.bin"
        let err2 = SafePath::resolve_contained(&dl_dir, Path::new("../by_filename.bin"))
            .expect_err("must reject raw FileName traversal");
        assert!(matches!(err2, CoreError::UnsafePath(_)));

        // Backslash traversal on POSIX
        let err3 = SafePath::resolve_contained(&dl_dir, Path::new("..\\evil.bin"))
            .expect_err("must reject backslash traversal");
        assert!(matches!(err3, CoreError::UnsafePath(_)));

        // Sanitized filename succeeds and stays contained
        let safe_name = sanitize_filename_component("../by_filename.bin", 255).expect("sanitize");
        let sp = SafePath::resolve_contained(&dl_dir, Path::new(&safe_name)).expect("contained");
        assert!(sp.as_path().starts_with(sp.base_dir()));
        let _f = sp.open_staged_new().expect("create staged");
        assert!(sp.as_path().exists());
    }

    #[test]
    fn remove_existing_file_checked_uses_the_contained_parent() {
        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let parent = base.join("nested");
        std::fs::create_dir_all(&parent).expect("mkdir");
        let safe =
            SafePath::resolve_contained(&base, Path::new("nested/file.part")).expect("contained");
        std::fs::write(safe.as_path(), b"old").expect("write");

        assert!(safe.remove_existing_file_checked().expect("remove"));
        assert!(!safe.as_path().exists());
        assert!(!safe.remove_existing_file_checked().expect("missing"));
    }

    #[cfg(unix)]
    #[test]
    fn remove_existing_file_checked_rejects_a_swapped_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base).expect("base");
        std::fs::write(&outside, b"keep").expect("outside");
        let safe = SafePath::resolve_contained(&base, Path::new("file.part")).expect("contained");
        symlink(&outside, safe.as_path()).expect("symlink");

        assert!(matches!(
            safe.remove_existing_file_checked(),
            Err(CoreError::UnsafePath(_))
        ));
        assert_eq!(std::fs::read(&outside).expect("read outside"), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn remove_existing_file_if_same_preserves_a_replacement() {
        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        std::fs::create_dir_all(&base).expect("base");
        let safe = SafePath::resolve_contained(&base, Path::new("file.part")).expect("contained");
        std::fs::write(safe.as_path(), b"old").expect("write old");
        let original = std::fs::metadata(safe.as_path()).expect("metadata");
        std::fs::remove_file(safe.as_path()).expect("remove old");
        std::fs::write(safe.as_path(), b"replacement").expect("write replacement");

        assert!(
            !safe
                .remove_existing_file_if_same(&original)
                .expect("identity check")
        );
        assert_eq!(
            std::fs::read(safe.as_path()).expect("read replacement"),
            b"replacement"
        );
    }

    #[test]
    fn remove_dir_tree_checked_removes_nested_entries() {
        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let tree = base.join("extension");
        std::fs::create_dir_all(&base).expect("base");
        let safe = SafePath::resolve_contained(&base, Path::new("extension")).expect("contained");
        std::fs::create_dir_all(tree.join("nested")).expect("mkdir");
        std::fs::write(tree.join("nested/file.bin"), b"data").expect("write");

        assert!(safe.remove_dir_tree_checked().expect("remove tree"));
        assert!(!tree.exists());
        assert!(!safe.remove_dir_tree_checked().expect("already absent"));
    }

    #[cfg(unix)]
    #[test]
    fn remove_dir_tree_checked_unlinks_symlinks_without_touching_targets() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let tree = base.join("extension");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base).expect("base");
        let safe =
            SafePath::resolve_contained_dir(&base, Path::new("extension")).expect("contained");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        std::fs::write(outside.join("keep"), b"keep").expect("write keep");
        symlink(&outside, tree.join("link")).expect("symlink");

        assert!(safe.remove_dir_tree_checked().expect("remove tree"));
        assert!(!tree.exists());
        assert_eq!(
            std::fs::read(outside.join("keep")).expect("read keep"),
            b"keep"
        );
    }

    #[cfg(windows)]
    #[test]
    fn remove_dir_tree_checked_clears_windows_readonly_attributes() {
        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let tree = base.join("extension");
        std::fs::create_dir_all(&base).expect("base");
        let safe =
            SafePath::resolve_contained_dir(&base, Path::new("extension")).expect("contained");
        std::fs::create_dir_all(&tree).expect("mkdir tree");
        let file = tree.join("readonly.bin");
        std::fs::write(&file, b"data").expect("write");
        let mut permissions = std::fs::metadata(&file).expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).expect("set readonly");

        assert!(safe.remove_dir_tree_checked().expect("remove tree"));
        assert!(!tree.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_and_dangling_symlinks_inside_base() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base).expect("base");
        std::fs::create_dir_all(&outside).expect("outside");

        symlink(&outside, base.join("linkdir")).expect("symlink dir");
        symlink(outside.join("missing"), base.join("dangling")).expect("dangling symlink");
        symlink(outside.join("target.bin"), base.join("file_link.bin")).expect("file symlink");

        assert!(matches!(
            SafePath::resolve_contained(&base, Path::new("linkdir/sub/file.bin")),
            Err(CoreError::UnsafePath(_))
        ));
        assert!(matches!(
            SafePath::resolve_contained(&base, Path::new("dangling/file.bin")),
            Err(CoreError::UnsafePath(_))
        ));
        assert!(matches!(
            SafePath::resolve_contained(&base, Path::new("file_link.bin")),
            Err(CoreError::UnsafePath(_))
        ));

        let sock_path = base.join("ipc.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind socket");
        assert!(matches!(
            SafePath::resolve_contained(&base, Path::new("ipc.sock")),
            Err(CoreError::UnsafePath(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn staged_open_cannot_escape_through_raced_parent_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let outside = tmp.path().join("outside");
        let parent = base.join("parent");
        std::fs::create_dir_all(&parent).expect("parent");
        std::fs::create_dir_all(&outside).expect("outside");
        let safe = SafePath::resolve_contained(&base, Path::new("parent/file.part"))
            .expect("resolve before race");

        std::fs::remove_dir(&parent).expect("remove parent");
        symlink(&outside, &parent).expect("swap parent for symlink");

        assert!(safe.open_staged_new_verified().is_err());
        assert!(!outside.join("file.part").exists());
    }

    #[cfg(unix)]
    #[test]
    fn staged_open_stays_on_original_root_after_base_swap() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("dl");
        let saved = tmp.path().join("dl-original");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base).expect("base");
        std::fs::create_dir_all(&outside).expect("outside");
        let safe = SafePath::resolve_contained(&base, Path::new("file.part")).expect("resolve");

        std::fs::rename(&base, &saved).expect("rename base");
        symlink(&outside, &base).expect("replace base with symlink");

        safe.open_staged_new_verified()
            .expect("create on original root");
        assert!(saved.join("file.part").is_file());
        assert!(!outside.join("file.part").exists());
    }

    #[test]
    fn rejects_windows_reserved_and_trailing_dots_spaces() {
        for bad in [
            "CON",
            "con.txt",
            "PRN.tar.gz",
            "aux",
            "NUL",
            "COM0",
            "COM1",
            "com9.bin",
            "LPT0.txt",
            "LPT1",
            "lpt9.log",
            "file.",
            "file ",
            "a/b:c",
            "C:\\Windows\\System32",
            "\\\\server\\share\\file",
        ] {
            let tmp = tempdir().expect("tempdir");
            assert!(
                SafePath::resolve_contained(tmp.path(), Path::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn sanitize_filename_component_preserves_utf8_and_extension() {
        let s = sanitize_filename_component("CON.txt", 255).expect("reserved");
        assert_eq!(s, "_CON.txt");

        let long = format!("{}.mp4", "😀".repeat(80));
        let truncated = sanitize_filename_component(&long, 50).expect("truncate");
        assert!(truncated.len() <= 50);
        assert!(truncated.ends_with(".mp4"));
        assert!(validate_path_segment(&truncated).is_ok());

        // Genuinely non-reserved inputs whose stems become reserved only after truncation
        // exercise the post-truncation reserved-name guard.
        let reserved_trunc = sanitize_filename_component("CONx.a", 5).expect("reserved trunc");
        assert_eq!(reserved_trunc, "_CON");
        assert!(validate_path_segment(&reserved_trunc).is_ok());

        let com1_trunc = sanitize_filename_component("COM1x.a", 6).expect("com1 trunc");
        assert_eq!(com1_trunc, "_COM1");
        assert!(validate_path_segment(&com1_trunc).is_ok());

        let com1_ext = sanitize_filename_component("COM1.a", 6).expect("com1 ext");
        assert_eq!(com1_ext, "_COM.a");
        assert!(validate_path_segment(&com1_ext).is_ok());

        let com1_space_trunc = sanitize_filename_component("COM1 .a", 5).expect("com1 space trunc");
        assert!(validate_path_segment(&com1_space_trunc).is_ok());

        // Windows DOS device names with spaces before '.', console handles, and superscript ports
        // must be rejected by validation and safely neutralized by sanitization/resolution.
        let tmp = tempdir().expect("tempdir");
        for reserved in [
            "CON .txt",
            "NUL   .mp4",
            "COM1 .pdf",
            "CONIN$",
            "conout$.log",
            "COM\u{00B9}.txt",
            "lpt\u{00B3}",
        ] {
            assert!(
                matches!(
                    validate_path_segment(reserved),
                    Err(CoreError::InvalidFilename(_))
                ),
                "validate_path_segment must reject {reserved:?}"
            );
            assert!(
                SafePath::resolve_contained(tmp.path(), Path::new(reserved)).is_err(),
                "SafePath must reject {reserved:?}"
            );
            let sanitized = sanitize_filename_component(reserved, 255).expect("sanitize reserved");
            assert!(
                sanitized.starts_with('_'),
                "expected underscore prefix for {reserved:?}, got {sanitized:?}"
            );
            assert!(validate_path_segment(&sanitized).is_ok());
            let filenamified = crate::template::tpl_filenamify(reserved, None);
            assert!(
                validate_path_segment(&filenamified).is_ok(),
                "tpl_filenamify({reserved:?}) = {filenamified:?} must be valid"
            );
        }
    }

    #[test]
    fn reserved_filename_chars_are_rejected_or_replaced_everywhere() {
        for ch in ['/', '\\', '<', '>', ':', '"', '|', '?', '*'] {
            let name = format!("a{ch}b");
            assert!(
                matches!(
                    validate_path_segment(&name),
                    Err(CoreError::InvalidFilename(_))
                ),
                "{ch:?} must be rejected"
            );
            assert_eq!(
                sanitize_filename_component(&name, 64).expect("sanitize"),
                "a_b"
            );
            assert_eq!(crate::template::tpl_filenamify(&name, None), "a!b");
        }
        for ch in ['-', '_', '.', '#', '\'', '[', '(', '+'] {
            let name = format!("a{ch}b");
            assert!(validate_path_segment(&name).is_ok(), "{ch:?} is allowed");
            assert_eq!(
                sanitize_filename_component(&name, 64).expect("sanitize"),
                name
            );
        }
    }

    #[test]
    fn rejects_and_strips_unicode_bidi_controls() {
        let spoofed = "invoice_\u{202E}fdp.exe";
        assert!(matches!(
            validate_path_segment(spoofed),
            Err(CoreError::InvalidFilename(_))
        ));

        for ch in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let seg = format!("doc_{ch}pdf.exe");
            assert!(
                matches!(
                    validate_path_segment(&seg),
                    Err(CoreError::InvalidFilename(_))
                ),
                "expected validate_path_segment to reject bidi control {ch:?}"
            );
            let sanitized = sanitize_filename_component(&seg, 64).expect("sanitize bidi");
            assert!(!sanitized.contains(ch), "bidi control {ch:?} leaked");
            assert!(validate_path_segment(&sanitized).is_ok());
        }

        let stripped = sanitize_filename_component("a\u{2066}b.exe", 64).expect("strip LRI");
        assert_eq!(stripped, "ab.exe");
        assert!(!stripped.contains('\u{2066}'));

        for pure_bidi in [
            "\u{202E}\u{2066}",
            "\u{202E}.\u{2066}",
            "\u{202E}..\u{2066}",
        ] {
            assert!(
                matches!(
                    sanitize_filename_component(pure_bidi, 64),
                    Err(CoreError::InvalidFilename(_))
                ),
                "pure-bidi/dot input {pure_bidi:?} must not produce empty or dot segment"
            );
        }

        assert_eq!(
            sanitize_filename_component("CON\u{202E}", 1).expect("reserved fallback"),
            "_"
        );
    }

    #[test]
    fn open_staged_new_supports_read_and_write() {
        use std::io::{Read, Seek, SeekFrom, Write};

        let tmp = tempdir().expect("tempdir");
        let sp = SafePath::resolve_contained(tmp.path(), Path::new("sub/file.part")).expect("safe");
        let mut f = sp.open_staged_new().expect("open_staged_new");
        f.write_all(b"hello").expect("write");
        f.seek(SeekFrom::Start(0)).expect("seek");
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).expect("read");
        assert_eq!(buf, b"hello");
    }

    #[test]
    fn resolve_contained_tolerates_concurrent_leaf_unlink() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().to_path_buf();
        let target = base.join("transient.part");
        let done = Arc::new(AtomicBool::new(false));
        let writer_done = Arc::clone(&done);
        let writer_target = target.clone();
        let writer = std::thread::spawn(move || {
            while !writer_done.load(Ordering::Relaxed) {
                let _ = std::fs::write(&writer_target, b"x");
                let _ = std::fs::remove_file(&writer_target);
                std::thread::yield_now();
            }
        });
        for _ in 0..200 {
            let sp = SafePath::resolve_contained(&base, Path::new("transient.part"))
                .expect("concurrent leaf create/unlink must not fail resolve_contained");
            assert!(sp.as_path().starts_with(sp.base_dir()));
        }
        done.store(true, Ordering::Relaxed);
        writer.join().expect("writer join");
    }

    #[test]
    fn resolve_contained_or_create_base_rejects_invalid_rel_before_creating_dir() {
        let tmp = tempdir().expect("tempdir");
        let missing_base = tmp.path().join("never_created");
        let err = SafePath::resolve_contained_or_create_base(&missing_base, Path::new("../escape"))
            .expect_err("traversal must fail");
        assert!(matches!(err, CoreError::UnsafePath(_)));
        assert!(
            !missing_base.exists(),
            "invalid relative path must not create base_dir on disk"
        );

        let file_base = tmp.path().join("existing_file");
        std::fs::write(&file_base, b"x").expect("write");
        let err = SafePath::resolve_contained_or_create_base(&file_base, Path::new("../escape"))
            .expect_err("traversal against file base must fail with UnsafePath");
        assert!(matches!(err, CoreError::UnsafePath(_)));
    }

    #[cfg(unix)]
    #[test]
    fn preview_contained_matches_real_resolution_for_missing_bases() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempdir().expect("tempdir");
        for base_rel in [
            PathBuf::from("series:2026"),
            PathBuf::from("Season\\One"),
            Path::new("missing").join("..").join("normal"),
        ] {
            let base = tmp.path().join(&base_rel);
            let preview = SafePath::preview_contained(&base, Path::new("clip.bin"))
                .unwrap_or_else(|e| panic!("preview for {base:?}: {e}"));
            assert!(
                std::fs::canonicalize(&base).is_err(),
                "preview must not create {base:?}"
            );
            let real = SafePath::resolve_contained_or_create_base(&base, Path::new("clip.bin"))
                .unwrap_or_else(|e| panic!("real resolve for {base:?}: {e}"));
            assert_eq!(preview, real.as_path(), "preview diverges for {base:?}");
        }

        // Non-UTF-8 base components survive verbatim; filesystems that reject such names fail
        // only at the real create step.
        let raw = OsStr::from_bytes(b"new-\xff");
        let base = tmp.path().join(raw);
        let preview = SafePath::preview_contained(&base, Path::new("clip.bin")).expect("preview");
        assert!(std::fs::canonicalize(&base).is_err());
        match SafePath::resolve_contained_or_create_base(&base, Path::new("clip.bin")) {
            Ok(real) => assert_eq!(preview, real.as_path()),
            Err(_) => {
                let canon_tmp = std::fs::canonicalize(tmp.path()).expect("canon tmp");
                assert_eq!(preview, canon_tmp.join(raw).join("clip.bin"));
            }
        }

        let missing = tmp.path().join("never-there");
        for bad in ["../escape", "/abs"] {
            assert!(
                SafePath::preview_contained(&missing, Path::new(bad)).is_err(),
                "preview must reject {bad}"
            );
        }
        assert!(!missing.exists());
    }

    proptest! {
        #[test]
        fn safe_path_rejects_traversal_and_reserved(
            raw in ".*",
            prefix in "[a-zA-Z0-9_-]{1,10}",
            reserved in prop_oneof![
                Just("CON"), Just("prn"), Just("AuX"), Just("NUL"),
                Just("COM1"), Just("COM9"), Just("LPT1"), Just("LPT9"),
            ],
            ext in prop_oneof![Just(""), Just(".txt"), Just(".tar.gz")],
        ) {
            let tmp = tempdir().expect("tempdir");
            let base = tmp.path();

            // Traversal / reserved injections must be rejected
            let traversal = format!("../{prefix}");
            prop_assert!(SafePath::resolve_contained(base, Path::new(&traversal)).is_err());

            let reserved_name = format!("{reserved}{ext}");
            prop_assert!(SafePath::resolve_contained(base, Path::new(&reserved_name)).is_err());

            let trailing_dot = format!("{prefix}.");
            prop_assert!(SafePath::resolve_contained(base, Path::new(&trailing_dot)).is_err());

            // Any sanitized filename passes SafePath containment
            if let Ok(sanitized) = sanitize_filename_component(&raw, 255) {
                let sp = SafePath::resolve_contained(base, Path::new(&sanitized)).expect("sanitized passes");
                prop_assert!(sp.as_path().starts_with(sp.base_dir()));
            }
        }
    }
}
