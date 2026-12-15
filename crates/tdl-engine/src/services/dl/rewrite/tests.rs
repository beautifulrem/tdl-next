use super::*;

fn matches_existing_post_rewrite(
    exact_path: &Path,
    mime_hint: Option<&str>,
    expected_size: Option<u64>,
    rewrite_ext: bool,
    dir_index: &mut RewriteIndex,
) -> bool {
    existing_post_rewrite(exact_path, mime_hint, expected_size, rewrite_ext, dir_index).is_some()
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
        &mut RewriteIndex::default()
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
                &mut RewriteIndex::default()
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
    let mut idx = RewriteIndex::default();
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
    let mut idx2 = RewriteIndex::default();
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

    let safe_long = SafePath::resolve_contained(base, Path::new(&original_255)).expect("safe long");
    let mut idx = RewriteIndex::default();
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
    let mut idx2 = RewriteIndex::default();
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

    let mut idx = RewriteIndex::default();
    let photo_jpg = SafePath::resolve_contained(base, Path::new("photo.jpg")).expect("safe");
    let archive_gz = SafePath::resolve_contained(base, Path::new("archive.tar.gz")).expect("safe");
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
        let mut idx_dot = RewriteIndex::default();
        let foo_jpg = SafePath::resolve_contained(base, Path::new("foo.jpg")).expect("safe");
        assert!(
            !matches_existing_post_rewrite(foo_jpg.as_path(), None, Some(64), true, &mut idx_dot),
            "trailing-dot 'foo.' must not falsely skip 'foo.jpg'"
        );
    }
}

#[test]
fn skip_same_requires_a_known_size_even_after_rewriting() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("image.png"), b"abc").expect("write existing image");
    let mut index = RewriteIndex::default();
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
