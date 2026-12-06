use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tdl_core::{Namespace, SafePath, TransferId};
use tdl_protocol::PeerRefData;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{deterministic_transfer_id, mime, peer_kind_tag};

const MAX_REWRITE_FILENAME_BYTES: usize = 255;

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

/// Per-directory cache of existing regular files indexed by stem (`file_stem` and exact name),
/// avoiding O(N × M) repeated `read_dir` syscalls during `--skip-same --rewrite-ext` planning.
#[derive(Default)]
pub(super) struct DirStemIndex {
    dirs: HashMap<PathBuf, HashMap<String, Vec<u64>>>,
}

impl DirStemIndex {
    fn lookup(&mut self, parent: &Path, stem: &str, expected_size: Option<u64>) -> bool {
        let map = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| scan_dir_stems(parent));
        map.get(stem).is_some_and(|sizes| {
            expected_size.map_or(!sizes.is_empty(), |want| sizes.contains(&want))
        })
    }
}

fn scan_dir_stems(parent: &Path) -> HashMap<String, Vec<u64>> {
    let mut index: HashMap<String, Vec<u64>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return index;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".part") || name.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        index.entry(name.to_string()).or_default().push(size);
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && stem != name
        {
            index.entry(stem.to_string()).or_default().push(size);
        }
    }
    index
}

fn clamped_rewrite_name(raw_stem: &str, detected_ext: &str) -> Option<String> {
    let budget = MAX_REWRITE_FILENAME_BYTES.saturating_sub(detected_ext.len());
    if budget == 0 {
        return None;
    }
    let truncated = if raw_stem.len() > budget {
        &raw_stem[..raw_stem.floor_char_boundary(budget)]
    } else {
        raw_stem
    };
    let stem = truncated.trim_end_matches([' ', '.']);
    if stem.is_empty() || stem == "." || stem == ".." {
        return None;
    }
    Some(format!("{stem}{detected_ext}"))
}

pub(super) fn matches_existing_post_rewrite(
    final_safe: &SafePath,
    mime_hint: Option<&str>,
    expected_size: Option<u64>,
    rewrite_ext: bool,
    dir_index: &mut DirStemIndex,
) -> bool {
    let exact_path = final_safe.as_path();
    if !rewrite_ext {
        return file_matches_size(exact_path, expected_size);
    }

    let Some(file_name) = exact_path.file_name().and_then(|s| s.to_str()) else {
        return file_matches_size(exact_path, expected_size);
    };
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);

    let Some(parent) = exact_path.parent() else {
        return file_matches_size(exact_path, expected_size);
    };
    if !parent.exists() {
        return false;
    }

    if let Some(m) = mime_hint {
        let pred_ext = mime::ext_for_mime(m);
        if !pred_ext.is_empty()
            && let Some(cand_name) = clamped_rewrite_name(stem, pred_ext)
        {
            let candidate = parent.join(cand_name);
            if candidate != exact_path && file_matches_size(&candidate, expected_size) {
                return true;
            }
        }
    }

    if file_matches_size(exact_path, expected_size) {
        return true;
    }

    dir_index.lookup(parent, stem, expected_size)
}

fn file_matches_size(path: &Path, expected_size: Option<u64>) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| metadata_matches_size(&meta, expected_size))
}

fn metadata_matches_size(meta: &std::fs::Metadata, expected_size: Option<u64>) -> bool {
    meta.is_file() && expected_size.is_none_or(|expected| meta.len() == expected)
}

pub(super) fn maybe_rewrite_ext(
    engine: &EngineHandle,
    base_dir: &Path,
    final_safe: &SafePath,
    downloaded_path: &Path,
    overwrite: bool,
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
    let raw_stem = Path::new(old_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(old_name);
    let Some(new_name) = clamped_rewrite_name(raw_stem, detected_ext) else {
        return Ok(downloaded_path.to_path_buf());
    };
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

    // Reserve the rewritten target against concurrent active downloads before checking
    // existence or renaming so `--rewrite-ext` never races with another download's finalize.
    let _path_guard = engine.try_reserve_download_path(target_p)?;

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

    Ok(target_p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamped_rewrite_name_keeps_utf8_within_255_bytes() {
        let long_stem = "a".repeat(253);
        let rewritten = clamped_rewrite_name(&long_stem, ".webp").expect("clamped");
        assert_eq!(rewritten.len(), 255);
        assert!(rewritten.ends_with(".webp"));

        let multi_byte = "测".repeat(85); // 255 bytes
        let rewritten_utf8 = clamped_rewrite_name(&multi_byte, ".jpeg").expect("clamped utf8");
        assert!(rewritten_utf8.len() <= 255);
        assert!(rewritten_utf8.ends_with(".jpeg"));
    }
}
