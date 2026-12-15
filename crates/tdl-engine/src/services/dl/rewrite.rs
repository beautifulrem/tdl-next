use std::collections::{BTreeSet, HashMap};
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
    let mut seed = format!(
        "dl|{}|{}|{}|{}|",
        ns.as_str(),
        peer_kind_tag(peer.kind),
        peer.id,
        msg_id
    )
    .into_bytes();
    seed.extend_from_slice(abs_path.as_os_str().as_encoded_bytes());
    deterministic_transfer_id(&seed)
}

type ExtensionsBySize = HashMap<u64, BTreeSet<String>>;

/// Scan each directory once. Each file size has at most one entry per known rewrite
/// extension, regardless of the number of files or the spelling of their stems.
#[derive(Default)]
pub(super) struct RewriteIndex {
    dirs: HashMap<PathBuf, ExtensionsBySize>,
}

impl RewriteIndex {
    fn lookup(&mut self, original: &Path, stem: &str, expected_size: u64) -> Option<PathBuf> {
        let parent = original.parent()?;
        let extensions = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| scan_extensions(parent))
            .get(&expected_size)?;

        // Probe the actual output name so the filesystem decides case and Unicode
        // equivalence, including for names trimmed or truncated during rewriting.
        extensions
            .iter()
            .filter(|ext| possible_rewrite(original, ext))
            .filter_map(|ext| clamped_rewrite_name(stem, &format!(".{ext}")))
            .map(|name| parent.join(name))
            .find(|path| file_matches_size(path, expected_size))
    }
}

fn scan_extensions(parent: &Path) -> ExtensionsBySize {
    let mut cache = ExtensionsBySize::new();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return cache;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        let ext = ext.to_ascii_lowercase();
        if mime::is_rewrite_extension(&ext)
            && let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_file()
        {
            cache.entry(meta.len()).or_default().insert(ext);
        }
    }
    cache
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

// Some text formats are recognized only by the original name; they cannot be
// alternate outputs for arbitrary files with the same stem.
fn possible_rewrite(original: &Path, ext: &str) -> bool {
    let source = original
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if source.eq_ignore_ascii_case(ext) {
        return false;
    }
    match ext {
        "json" | "log" | "md" | "svg" | "html" | "txt" => {
            let name = original.file_name().and_then(|s| s.to_str());
            [false, true]
                .into_iter()
                .any(|svg| mime::text_type(name, svg).1.strip_prefix('.') == Some(ext))
        }
        _ => mime::is_rewrite_extension(ext),
    }
}

/// A prior attempt may have persisted its sniffed destination before publication.
pub(super) fn is_rewritten_destination(planned: &Path, stored: &Path) -> bool {
    let Some(ext) = stored
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| possible_rewrite(planned, e))
    else {
        return false;
    };
    planned.parent() == stored.parent()
        && planned
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| clamped_rewrite_name(stem, &format!(".{ext}")))
            .is_some_and(|name| stored.file_name() == Some(std::ffi::OsStr::new(&name)))
}

pub(super) fn existing_post_rewrite(
    exact_path: &Path,
    mime_hint: Option<&str>,
    expected_size: Option<u64>,
    rewrite_ext: bool,
    dir_index: &mut RewriteIndex,
) -> Option<PathBuf> {
    let expected_size = expected_size?;
    if !rewrite_ext {
        return file_matches_size(exact_path, expected_size).then(|| exact_path.to_owned());
    }

    let Some(file_name) = exact_path.file_name().and_then(|s| s.to_str()) else {
        return file_matches_size(exact_path, expected_size).then(|| exact_path.to_owned());
    };
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);

    let Some(parent) = exact_path.parent() else {
        return file_matches_size(exact_path, expected_size).then(|| exact_path.to_owned());
    };
    if !parent.exists() {
        return None;
    }

    if let Some(m) = mime_hint {
        let pred_ext = mime::ext_for_mime(m);
        if !pred_ext.is_empty()
            && possible_rewrite(exact_path, pred_ext.trim_start_matches('.'))
            && let Some(cand_name) = clamped_rewrite_name(stem, pred_ext)
        {
            let candidate = parent.join(cand_name);
            if candidate != exact_path && file_matches_size(&candidate, expected_size) {
                return Some(candidate);
            }
        }
    }

    if file_matches_size(exact_path, expected_size) {
        return Some(exact_path.to_owned());
    }

    dir_index.lookup(exact_path, stem, expected_size)
}

fn file_matches_size(path: &Path, expected_size: u64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == expected_size)
}

/// Sniffs the completed staging file and, when the extension should change, resolves and
/// reserves the rewritten destination. The caller publishes the staged bytes at that target
/// while holding the returned reservation and lock; `None` keeps the original destination.
pub(crate) fn prepare_rewrite(
    engine: &EngineHandle,
    paths: &crate::disk::StagingPaths,
    overwrite: bool,
) -> Result<Option<crate::disk::RewriteTarget>, EngineError> {
    let _guard = engine
        .rewrite_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let final_safe = &paths.final_path;
    let downloaded_path = final_safe.as_path();
    paths.part_path.reverify()?;
    let prefix = mime::sniff_file_prefix(paths.part_path.as_path())?;
    let hint_name = downloaded_path.file_name().and_then(|s| s.to_str());
    let (_mime, detected_ext) = mime::detect_mime_and_ext(&prefix, hint_name);
    if detected_ext.is_empty() {
        return Ok(None);
    }

    let current_ext = downloaded_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    if current_ext == detected_ext {
        return Ok(None);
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
        return Ok(None);
    };
    let new_rel = match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(&new_name),
        _ => PathBuf::from(&new_name),
    };

    let target_safe = SafePath::resolve_contained(final_safe.base_dir(), &new_rel)?;
    target_safe.reverify()?;
    final_safe.reverify()?;

    let target_p = target_safe.as_path();
    if target_p == downloaded_path {
        return Ok(None);
    }

    // Reserve the rewritten target against concurrent active downloads before checking
    // existence or publishing so `--rewrite-ext` never races with another download's finalize.
    let path_guard = engine.try_reserve_download_path(target_p)?;
    let target_lock = crate::disk::try_acquire_destination_lock(target_p)?.ok_or_else(|| {
        EngineError::Io(format!(
            "rewrite target '{}' is busy in another process",
            target_p.display()
        ))
    })?;

    if !overwrite && target_p.try_exists()? {
        return Err(EngineError::InvalidInput(format!(
            "rewrite-ext target '{}' already exists and overwrite is disabled",
            target_p.display()
        )));
    }

    Ok(Some((target_safe, path_guard, target_lock)))
}

#[cfg(test)]
mod tests;
