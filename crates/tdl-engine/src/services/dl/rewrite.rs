use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use tdl_core::{Namespace, SafePath, TransferId};
use tdl_protocol::PeerRefData;

use crate::error::EngineError;
use crate::services::{deterministic_transfer_id, mime, peer_kind_tag};

pub(super) fn compute_dl_task_id(
    ns: &Namespace,
    peer: &PeerRefData,
    msg_id: i32,
    abs_path: &Path,
) -> TransferId {
    let seed = format!(
        "dl|{}|{}|{}|{}|{}",
        ns.as_str(),
        peer_kind_tag(peer.kind),
        peer.id,
        msg_id,
        abs_path.display()
    );
    deterministic_transfer_id(seed.as_bytes())
}

pub(super) fn matches_existing_post_rewrite(
    final_safe: &SafePath,
    mime_hint: Option<&str>,
    expected_size: Option<u64>,
    rewrite_ext: bool,
) -> Result<bool, EngineError> {
    let exact_path = final_safe.as_path();
    if !rewrite_ext {
        return Ok(file_matches_size(exact_path, expected_size));
    }

    let Some(file_name) = exact_path.file_name().and_then(|s| s.to_str()) else {
        return Ok(file_matches_size(exact_path, expected_size));
    };
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);

    let Some(parent) = exact_path.parent() else {
        return Ok(file_matches_size(exact_path, expected_size));
    };
    if !parent.exists() {
        return Ok(false);
    }

    if let Some(m) = mime_hint {
        let pred_ext = mime::ext_for_mime(m);
        if !pred_ext.is_empty() {
            let candidate = parent.join(format!("{stem}{pred_ext}"));
            if candidate != exact_path && std::fs::symlink_metadata(&candidate).is_ok() {
                return Ok(file_matches_size(&candidate, expected_size));
            }
        }
    }

    if file_matches_size(exact_path, expected_size) {
        return Ok(true);
    }

    let Ok(entries) = std::fs::read_dir(parent) else {
        return Ok(false);
    };
    let prefix = format!("{stem}.");
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".part") || name.ends_with(".tmp") {
            continue;
        }
        if (name == stem || name.starts_with(&prefix)) && file_matches_size(&p, expected_size) {
            return Ok(true);
        }
    }

    Ok(false)
}

fn file_matches_size(path: &Path, expected_size: Option<u64>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    match expected_size {
        Some(expected) => meta.len() == expected,
        None => true,
    }
}

pub(super) fn maybe_rewrite_ext(
    base_dir: &Path,
    final_safe: &SafePath,
    downloaded_path: &Path,
    overwrite: bool,
    mtime_unix: Option<i32>,
) -> Result<PathBuf, EngineError> {
    let prefix = mime::sniff_file_prefix(downloaded_path)?;
    let hint_name = downloaded_path.file_name().and_then(|s| s.to_str());
    let (_mime, detected_ext) = mime::detect_mime_and_ext(&prefix, hint_name);
    if detected_ext.is_empty() {
        return Ok(downloaded_path.to_path_buf());
    }

    let current_ext = downloaded_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    if current_ext == detected_ext {
        return Ok(downloaded_path.to_path_buf());
    }

    let rel = final_safe.relative_path();
    let old_name = rel
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("invalid destination file name".into()))?;
    let stem = Path::new(old_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(old_name);
    let new_name = format!("{stem}{detected_ext}");
    let new_rel = match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(&new_name),
        _ => PathBuf::from(&new_name),
    };

    let target_safe = SafePath::resolve_contained(base_dir, &new_rel)?;
    target_safe.reverify()?;
    final_safe.reverify()?;

    let target_p = target_safe.as_path();
    if target_p == downloaded_path {
        return Ok(downloaded_path.to_path_buf());
    }
    if !overwrite {
        match std::fs::symlink_metadata(target_p) {
            Ok(_) => {
                return Err(EngineError::InvalidInput(format!(
                    "rewrite-ext target '{}' already exists and overwrite is disabled",
                    target_p.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(EngineError::from_io_with_path(
                    target_p.display().to_string(),
                    e,
                ));
            }
        }
    }

    std::fs::rename(downloaded_path, target_p)
        .map_err(|e| EngineError::from_io_with_path(target_p.display().to_string(), e))?;

    if let Some(ts) = mtime_unix
        && ts >= 0
        && let Ok(f) = std::fs::OpenOptions::new().write(true).open(target_p)
    {
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(ts as u64));
    }

    Ok(target_p.to_path_buf())
}
