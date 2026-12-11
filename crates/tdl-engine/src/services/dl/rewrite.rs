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

struct DirStemCache {
    by_stem: HashMap<String, Vec<u64>>,
    with_ext: Vec<(String, String, u64)>,
    max_ext_len: usize,
}

/// Per-directory cache of existing regular files with non-empty extensions indexed by `file_stem`,
/// avoiding O(N × M) repeated `read_dir` syscalls during `--skip-same --rewrite-ext` planning.
#[derive(Default)]
pub(super) struct DirStemIndex {
    dirs: HashMap<PathBuf, DirStemCache>,
}

impl DirStemIndex {
    fn lookup(&mut self, parent: &Path, stem: &str, expected_size: Option<u64>) -> bool {
        let cache = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| scan_dir_stems(parent));
        if cache.by_stem.get(stem).is_some_and(|sizes| {
            expected_size.map_or(!sizes.is_empty(), |want| sizes.contains(&want))
        }) {
            return true;
        }
        if stem.ends_with([' ', '.'])
            || stem.len().saturating_add(cache.max_ext_len) > MAX_REWRITE_FILENAME_BYTES
        {
            return cache.with_ext.iter().any(|(name, dot_ext, size)| {
                expected_size.is_none_or(|want| *size == want)
                    && clamped_rewrite_name(stem, dot_ext).as_deref() == Some(name.as_str())
            });
        }
        false
    }
}

fn scan_dir_stems(parent: &Path) -> DirStemCache {
    let mut cache = DirStemCache {
        by_stem: HashMap::new(),
        with_ext: Vec::new(),
        max_ext_len: 0,
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return cache;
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
        if let Some(ext) = p.extension().and_then(|s| s.to_str())
            && !ext.is_empty()
        {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                && stem != name
            {
                cache
                    .by_stem
                    .entry(stem.to_string())
                    .or_default()
                    .push(size);
            }
            let dot_ext = format!(".{ext}");
            cache.max_ext_len = cache.max_ext_len.max(dot_ext.len());
            cache.with_ext.push((name.to_string(), dot_ext, size));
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

pub(crate) fn maybe_rewrite_ext(
    engine: &EngineHandle,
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

    let target_safe = SafePath::resolve_contained(final_safe.base_dir(), &new_rel)?;
    target_safe.reverify()?;
    final_safe.reverify()?;

    let target_p = target_safe.as_path();
    if target_p == downloaded_path {
        return Ok(downloaded_path.to_path_buf());
    }

    // Reserve the rewritten target against concurrent active downloads before checking
    // existence or renaming so `--rewrite-ext` never races with another download's finalize.
    let _path_guard = engine.try_reserve_download_path(target_p)?;
    let _target_lock = tokio::runtime::Handle::current()
        .block_on(crate::disk::try_acquire_destination_lock(target_p))?
        .ok_or_else(|| {
            EngineError::Io(format!(
                "rewrite target '{}' is busy in another process",
                target_p.display()
            ))
        })?;

    crate::disk::move_file_checked(downloaded_path, target_p, overwrite, || {
        format!(
            "rewrite-ext target '{}' already exists and overwrite is disabled",
            target_p.display()
        )
    })?;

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

    #[test]
    fn matches_existing_post_rewrite_finds_clamped_and_trimmed_stems_without_mime_hint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();

        // 1. 255-byte `<251-byte stem>.bin` rewritten to `<250-byte stem>.webp`.
        let stem_251 = "a".repeat(251);
        let original_255 = format!("{stem_251}.bin");
        assert_eq!(original_255.len(), 255);
        let rewritten_255 = clamped_rewrite_name(&stem_251, ".webp").expect("clamped");
        assert_eq!(rewritten_255.len(), 255);
        std::fs::write(base.join(&rewritten_255), vec![0u8; 64]).expect("write clamped");

        let safe_long =
            SafePath::resolve_contained(base, Path::new(&original_255)).expect("safe long");
        let mut idx = DirStemIndex::default();
        assert!(matches_existing_post_rewrite(
            &safe_long,
            None,
            Some(64),
            true,
            &mut idx,
        ));
        assert!(matches_existing_post_rewrite(
            &safe_long,
            Some("application/octet-stream"),
            Some(64),
            true,
            &mut idx,
        ));
        assert!(
            !matches_existing_post_rewrite(&safe_long, None, Some(128), true, &mut idx),
            "mismatched size must not match"
        );

        // 2. Stems with trailing spaces/dots (`report .bin` -> `report.pdf`, `v1..bin` -> `v1.pdf`).
        std::fs::write(base.join("report.pdf"), vec![1u8; 32]).expect("write report.pdf");
        std::fs::write(base.join("v1.pdf"), vec![2u8; 48]).expect("write v1.pdf");
        let safe_space =
            SafePath::resolve_contained(base, Path::new("report .bin")).expect("safe space");
        let safe_dot = SafePath::resolve_contained(base, Path::new("v1..bin")).expect("safe dot");
        let mut idx2 = DirStemIndex::default();
        assert!(matches_existing_post_rewrite(
            &safe_space,
            None,
            Some(32),
            true,
            &mut idx2,
        ));
        assert!(matches_existing_post_rewrite(
            &safe_dot,
            Some("application/octet-stream"),
            Some(48),
            true,
            &mut idx2,
        ));
    }

    #[test]
    fn matches_existing_post_rewrite_ignores_extensionless_and_trailing_dot_collisions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();

        std::fs::write(base.join("photo"), vec![0u8; 64]).expect("write extensionless photo");
        std::fs::write(base.join("archive.tar"), vec![0u8; 64]).expect("write archive.tar");

        let mut idx = DirStemIndex::default();
        let photo_jpg = SafePath::resolve_contained(base, Path::new("photo.jpg")).expect("safe");
        let archive_gz =
            SafePath::resolve_contained(base, Path::new("archive.tar.gz")).expect("safe");
        assert!(
            !matches_existing_post_rewrite(&photo_jpg, None, Some(64), true, &mut idx),
            "extensionless 'photo' must not falsely skip 'photo.jpg'"
        );
        assert!(
            !matches_existing_post_rewrite(&photo_jpg, None, None, true, &mut idx),
            "extensionless 'photo' must not falsely skip unknown-size 'photo.jpg'"
        );
        assert!(
            !matches_existing_post_rewrite(&archive_gz, None, Some(64), true, &mut idx),
            "'archive.tar' must not falsely skip 'archive.tar.gz'"
        );

        // Exact-path match still skips when downloading extensionless 'photo' itself.
        let photo_exact = SafePath::resolve_contained(base, Path::new("photo")).expect("safe");
        assert!(matches_existing_post_rewrite(
            &photo_exact,
            None,
            Some(64),
            true,
            &mut idx
        ));

        #[cfg(unix)]
        {
            std::fs::write(base.join("foo."), vec![0u8; 64]).expect("write trailing dot");
            let mut idx_dot = DirStemIndex::default();
            let foo_jpg = SafePath::resolve_contained(base, Path::new("foo.jpg")).expect("safe");
            assert!(
                !matches_existing_post_rewrite(&foo_jpg, None, Some(64), true, &mut idx_dot),
                "trailing-dot 'foo.' must not falsely skip 'foo.jpg'"
            );
        }
    }
}
