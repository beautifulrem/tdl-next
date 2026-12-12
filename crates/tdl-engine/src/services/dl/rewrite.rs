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

struct DirStemCache {
    by_stem: HashMap<String, Vec<(u64, String)>>,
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
    fn lookup(&mut self, original: &Path, stem: &str, expected_size: u64) -> Option<PathBuf> {
        let parent = original.parent()?;
        let cache = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| scan_dir_stems(parent));
        // Rewrite output is always a clamped+trimmed name, so a trailing space/dot or an
        // overlong stem must only compare via `with_ext` — the literal stem index would
        // match siblings the rewrite could never have produced.
        if stem.ends_with([' ', '.'])
            || stem.len().saturating_add(cache.max_ext_len) > MAX_REWRITE_FILENAME_BYTES
        {
            return cache
                .with_ext
                .iter()
                .find(|(name, dot_ext, size)| {
                    *size == expected_size
                        && possible_rewrite(original, dot_ext.trim_start_matches('.'))
                        && clamped_rewrite_name(stem, dot_ext).as_deref() == Some(name.as_str())
                })
                .map(|(name, ..)| parent.join(name));
        }
        cache
            .by_stem
            .get(stem)?
            .iter()
            .find(|(size, ext)| *size == expected_size && possible_rewrite(original, ext))
            .map(|(_, ext)| parent.join(format!("{stem}.{ext}")))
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
        let Some(ext) = p
            .extension()
            .and_then(|s| s.to_str())
            .filter(|ext| mime::is_rewrite_extension(ext))
        else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && stem != name
        {
            cache
                .by_stem
                .entry(stem.to_string())
                .or_default()
                .push((size, ext.to_owned()));
        }
        let dot_ext = format!(".{ext}");
        cache.max_ext_len = cache.max_ext_len.max(dot_ext.len());
        cache.with_ext.push((name.to_string(), dot_ext, size));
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
    dir_index: &mut DirStemIndex,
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
    let target_lock = tokio::runtime::Handle::current()
        .block_on(crate::disk::try_acquire_destination_lock(target_p))?
        .ok_or_else(|| {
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
mod tests {
    use super::*;

    fn matches_existing_post_rewrite(
        exact_path: &Path,
        mime_hint: Option<&str>,
        expected_size: Option<u64>,
        rewrite_ext: bool,
        dir_index: &mut DirStemIndex,
    ) -> bool {
        existing_post_rewrite(exact_path, mime_hint, expected_size, rewrite_ext, dir_index)
            .is_some()
    }

    #[test]
    fn is_rewritten_destination_requires_same_dir_stem_and_rewrite_ext() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let planned = base.join("video.bin");
        assert!(is_rewritten_destination(&planned, &base.join("video.mp4")));
        assert!(is_rewritten_destination(&planned, &base.join("video.png")));
        assert!(
            !is_rewritten_destination(&planned, &base.join("video.bak")),
            ".bak is not a rewrite extension"
        );
        assert!(
            !is_rewritten_destination(&planned, &base.join("other.mp4")),
            "unrelated stem must not match"
        );
        assert!(
            !is_rewritten_destination(&planned, &tmp.path().join("sub").join("video.mp4")),
            "different parent must not match"
        );

        // A stem clamped to the 255-byte budget during rewrite still matches.
        let long_stem = "a".repeat(253);
        let long_planned = base.join(format!("{long_stem}.bin"));
        let clamped = clamped_rewrite_name(&long_stem, ".webp").expect("clamped");
        assert_eq!(clamped.len(), 255);
        assert!(is_rewritten_destination(
            &long_planned,
            &base.join(&clamped)
        ));
        assert!(
            !is_rewritten_destination(&long_planned, &base.join(format!("{long_stem}.webp"))),
            "unclamped overlong name can never be a persisted destination"
        );
    }

    #[test]
    fn rewrite_dotfile_candidate_matches_actual_text_detection() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let (_, suffix) = mime::detect_mime_and_ext(b"{}", Some(".json"));
        assert_eq!(suffix, ".json");
        let target = base.join(".json.json");
        std::fs::write(&target, b"{}").expect("target");
        assert!(matches_existing_post_rewrite(
            &base.join(".json"),
            None,
            Some(2),
            true,
            &mut DirStemIndex::default()
        ));
        assert!(is_rewritten_destination(&base.join(".json"), &target));
    }

    #[test]
    fn rewrite_index_rejects_untrimmed_siblings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        for (planned, wrong) in [("report .bin", "report .pdf"), ("v1..bin", "v1..pdf")] {
            std::fs::write(base.join(wrong), vec![0u8; 64]).expect("write sibling");
            assert!(
                !matches_existing_post_rewrite(
                    &base.join(planned),
                    Some("application/pdf"),
                    Some(64),
                    true,
                    &mut DirStemIndex::default()
                ),
                "untrimmed sibling {wrong} must not match planned {planned}"
            );
        }
    }

    #[test]
    fn rewrite_candidates_require_compatible_filename_hints() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        for name in [
            "sample.log",
            "sample.md",
            "sample.html",
            "sample.json",
            "sample.svg",
        ] {
            std::fs::write(base.join(name), vec![0u8; 64]).expect("write sibling");
        }
        let mut idx = DirStemIndex::default();
        for hint in [
            None,
            Some("application/json"),
            Some("text/html"),
            Some("image/svg+xml"),
        ] {
            assert!(
                !matches_existing_post_rewrite(
                    &base.join("sample.bin"),
                    hint,
                    Some(64),
                    true,
                    &mut idx
                ),
                "hint {hint:?} must not treat an impossible sibling as a rewrite"
            );
        }

        // `.htm` is the one source that legitimately rewrites to `.html`.
        assert!(matches_existing_post_rewrite(
            &base.join("sample.htm"),
            None,
            Some(64),
            true,
            &mut idx
        ));
        // The exact path still matches, even for a hint-only extension.
        assert!(matches_existing_post_rewrite(
            &base.join("sample.log"),
            None,
            Some(64),
            true,
            &mut idx
        ));

        // An ordinary rewritten extension keeps matching (fresh index sees the new file).
        std::fs::write(base.join("sample.png"), vec![0u8; 64]).expect("write png");
        let mut idx2 = DirStemIndex::default();
        assert!(matches_existing_post_rewrite(
            &base.join("sample.bin"),
            None,
            Some(64),
            true,
            &mut idx2
        ));
    }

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
            safe_long.as_path(),
            None,
            Some(64),
            true,
            &mut idx,
        ));
        assert!(matches_existing_post_rewrite(
            safe_long.as_path(),
            Some("application/octet-stream"),
            Some(64),
            true,
            &mut idx,
        ));
        assert!(
            !matches_existing_post_rewrite(safe_long.as_path(), None, Some(128), true, &mut idx),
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
            safe_space.as_path(),
            None,
            Some(32),
            true,
            &mut idx2,
        ));
        assert!(matches_existing_post_rewrite(
            safe_dot.as_path(),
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
        std::fs::write(base.join("backup.bak"), [0u8; 64]).expect("write backup");

        let mut idx = DirStemIndex::default();
        let photo_jpg = SafePath::resolve_contained(base, Path::new("photo.jpg")).expect("safe");
        let archive_gz =
            SafePath::resolve_contained(base, Path::new("archive.tar.gz")).expect("safe");
        assert!(
            !matches_existing_post_rewrite(photo_jpg.as_path(), None, Some(64), true, &mut idx),
            "extensionless 'photo' must not falsely skip 'photo.jpg'"
        );
        assert!(
            !matches_existing_post_rewrite(photo_jpg.as_path(), None, None, true, &mut idx),
            "extensionless 'photo' must not falsely skip unknown-size 'photo.jpg'"
        );
        assert!(
            !matches_existing_post_rewrite(archive_gz.as_path(), None, Some(64), true, &mut idx),
            "'archive.tar' must not falsely skip 'archive.tar.gz'"
        );

        // Exact-path match still skips when downloading extensionless 'photo' itself.
        let photo_exact = SafePath::resolve_contained(base, Path::new("photo")).expect("safe");
        assert!(matches_existing_post_rewrite(
            photo_exact.as_path(),
            None,
            Some(64),
            true,
            &mut idx
        ));

        let original = SafePath::resolve_contained(base, Path::new("backup.bin")).expect("safe");
        assert!(
            !matches_existing_post_rewrite(original.as_path(), None, Some(64), true, &mut idx),
            ".bak is never a rewritten extension"
        );

        #[cfg(unix)]
        {
            std::fs::write(base.join("foo."), vec![0u8; 64]).expect("write trailing dot");
            let mut idx_dot = DirStemIndex::default();
            let foo_jpg = SafePath::resolve_contained(base, Path::new("foo.jpg")).expect("safe");
            assert!(
                !matches_existing_post_rewrite(
                    foo_jpg.as_path(),
                    None,
                    Some(64),
                    true,
                    &mut idx_dot
                ),
                "trailing-dot 'foo.' must not falsely skip 'foo.jpg'"
            );
        }
    }

    #[test]
    fn skip_same_requires_a_known_size_even_after_rewriting() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("image.png"), b"abc").expect("write existing image");
        let mut index = DirStemIndex::default();
        for (name, rewrite, mime) in [
            ("image.png", false, None),
            ("image.bin", true, Some("image/png")),
            ("image.bin", true, None),
        ] {
            let path =
                SafePath::resolve_contained(dir.path(), Path::new(name)).expect("safe destination");
            assert!(!matches_existing_post_rewrite(
                path.as_path(),
                mime,
                None,
                rewrite,
                &mut index
            ));
            assert!(matches_existing_post_rewrite(
                path.as_path(),
                mime,
                Some(3),
                rewrite,
                &mut index
            ));
            assert!(!matches_existing_post_rewrite(
                path.as_path(),
                mime,
                Some(4),
                rewrite,
                &mut index
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn download_task_ids_distinguish_non_utf8_paths_without_changing_utf8_ids() {
        use std::os::unix::ffi::OsStrExt;
        let ns = Namespace::default();
        let peer = PeerRefData {
            kind: tdl_protocol::PeerIdKind::Channel,
            id: 123,
            access_hash: Some(7),
        };
        let id = |path: &[u8]| {
            compute_dl_task_id(&ns, &peer, 11, Path::new(std::ffi::OsStr::from_bytes(path)))
        };
        assert_ne!(id(b"/dir_\xff/file"), id(b"/dir_\xfe/file"));
        assert_eq!(
            id(b"/dir/file"),
            deterministic_transfer_id(format!("dl|{}|3|123|11|/dir/file", ns.as_str()).as_bytes())
        );
    }
}
