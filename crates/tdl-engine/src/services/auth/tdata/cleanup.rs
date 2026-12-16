use super::reject_tdata_symlinks;
use crate::error::EngineError;
use cap_std::fs::Dir;
use std::io::ErrorKind;
use std::path::Path;
use tdl_core::open_dir_nofollow_deletable;

#[derive(Clone, Copy)]
enum Phase {
    Check,
    Remove,
}

pub(super) fn remove_tdata_account_files_safe(
    tdata_dir: &Path,
    file_key: &str,
) -> Result<(), EngineError> {
    reject_tdata_symlinks(tdata_dir)?;
    let root = open_tdata_root(tdata_dir)?;
    let account = Path::new(file_key);
    let files = ['0', '1', 's'].map(|suffix| format!("{file_key}{suffix}"));
    // Check the whole tree before touching the Desktop files. Repeat checks
    // during removal against the retained root, since entries can change.
    for phase in [Phase::Check, Phase::Remove] {
        for file in &files {
            visit_entry(&root, Path::new(file), None, phase)?;
        }
        visit_entry(&root, account, Some(0), phase)?;
    }
    Ok(())
}

fn open_tdata_root(tdata_dir: &Path) -> Result<Dir, EngineError> {
    let path = crate::disk::strip_trailing_for_lstat(tdata_dir);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        EngineError::UnsafePath(format!(
            "tdata path '{}' has no directory name",
            path.display()
        ))
    })?;
    let parent_dir = Dir::open_ambient_dir(parent, cap_std::ambient_authority())
        .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    open_dir_nofollow_deletable(&parent_dir, Path::new(name))
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))
}

const MAX_TDATA_DIR_DEPTH: usize = 32;

// Only the account directory can be traversed. Its sibling files never
// authorize a recursive removal, even if a directory has the same name.
fn visit_entry(
    parent: &Dir,
    name: &Path,
    depth: Option<usize>,
    phase: Phase,
) -> Result<(), EngineError> {
    let io_error = |e| EngineError::from_io_with_path(name.display().to_string(), e);
    let meta = match parent.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(e)),
    };
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing to delete symlink '{}'",
            name.display()
        )));
    }
    if meta.is_dir() {
        let Some(depth) = depth else { return Ok(()) };
        if depth > MAX_TDATA_DIR_DEPTH {
            return Err(EngineError::UnsafePath(format!(
                "tdata directory nesting exceeded limit ({MAX_TDATA_DIR_DEPTH}) at '{}'",
                name.display()
            )));
        }
        let dir = open_dir_nofollow_deletable(parent, name).map_err(io_error)?;
        let children = dir
            .entries()
            .map_err(io_error)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(io_error)?;
        for child in children {
            visit_entry(&dir, Path::new(&child), Some(depth + 1), phase)?;
        }
        if matches!(phase, Phase::Remove) {
            parent.remove_dir(name).map_err(io_error)?;
        }
    } else if matches!(phase, Phase::Remove) && (meta.is_file() || depth.is_some_and(|d| d > 0)) {
        parent.remove_file(name).map_err(io_error)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejected_desktop_cleanup_preserves_the_entire_account() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let nested = root.join("account/cache");
        fs::create_dir_all(&nested).expect("nested directory");
        fs::write(root.join("accounts"), b"primary").expect("primary");
        fs::write(root.join("account0"), b"backup").expect("backup");
        fs::write(root.join("account/settings"), b"settings").expect("settings");
        let link = nested.join("link");
        std::os::unix::fs::symlink(root.join("outside"), &link).expect("symlink");

        let err = remove_tdata_account_files_safe(root, "account").expect_err("reject nested link");
        assert!(matches!(err, EngineError::UnsafePath(_)), "{err}");
        for name in ["accounts", "account0", "account/settings"] {
            assert!(root.join(name).is_file(), "missing {name}");
        }
        fs::remove_file(link).expect("remove link");
        remove_tdata_account_files_safe(root, "account").expect("retry cleanup");
        assert_eq!(fs::read_dir(root).expect("dir").count(), 0);
    }
}
