use super::*;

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
    let found = existing_post_rewrite(
        &base.join(".json"),
        None,
        Some(2),
        true,
        &mut RewriteIndex::default(),
    );
    assert_eq!(found.as_ref(), Some(&target));
    assert!(is_rewritten_destination(&base.join(".json"), &target));
}

#[test]
fn rewrite_index_rejects_untrimmed_siblings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();
    for (planned, wrong) in [("report .bin", "report .pdf"), ("v1..bin", "v1..pdf")] {
        std::fs::write(base.join(wrong), vec![0u8; 64]).expect("write sibling");
        assert!(
            existing_post_rewrite(
                &base.join(planned),
                Some("application/pdf"),
                Some(64),
                true,
                &mut RewriteIndex::default()
            )
            .is_none(),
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
            existing_post_rewrite(&base.join("sample.bin"), hint, Some(64), true, &mut idx)
                .is_none(),
            "hint {hint:?} must not treat an impossible sibling as a rewrite"
        );
    }

    for (name, expected) in [("sample.htm", "sample.html"), ("sample.log", "sample.log")] {
        let found = existing_post_rewrite(&base.join(name), None, Some(64), true, &mut idx);
        assert_eq!(found, Some(base.join(expected)));
    }

    // An ordinary rewritten extension keeps matching (fresh index sees the new file).
    std::fs::write(base.join("sample.png"), vec![0u8; 64]).expect("write png");
    let mut idx2 = RewriteIndex::default();
    let found = existing_post_rewrite(&base.join("sample.bin"), None, Some(64), true, &mut idx2);
    assert_eq!(found, Some(base.join("sample.png")));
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
    for hint in [None, Some("application/octet-stream")] {
        let found = existing_post_rewrite(safe_long.as_path(), hint, Some(64), true, &mut idx);
        assert_eq!(
            found,
            Some(safe_long.as_path().with_file_name(&rewritten_255))
        );
    }
    assert!(
        existing_post_rewrite(safe_long.as_path(), None, Some(128), true, &mut idx).is_none(),
        "mismatched size must not match"
    );

    // 2. Stems with trailing spaces/dots (`report .bin` -> `report.pdf`, `v1..bin` -> `v1.pdf`).
    std::fs::write(base.join("report.pdf"), vec![1u8; 32]).expect("write report.pdf");
    std::fs::write(base.join("v1.pdf"), vec![2u8; 48]).expect("write v1.pdf");
    let mut idx2 = RewriteIndex::default();
    for (name, expected, hint, size) in [
        ("report .bin", "report.pdf", None, 32),
        ("v1..bin", "v1.pdf", Some("application/octet-stream"), 48),
    ] {
        let planned = SafePath::resolve_contained(base, Path::new(name)).expect("safe path");
        let found = existing_post_rewrite(planned.as_path(), hint, Some(size), true, &mut idx2);
        assert_eq!(found, Some(planned.as_path().with_file_name(expected)));
    }
}

#[test]
fn matches_existing_post_rewrite_ignores_extensionless_and_trailing_dot_collisions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();

    std::fs::write(base.join("photo"), vec![0u8; 64]).expect("write extensionless photo");
    std::fs::write(base.join("archive.tar"), vec![0u8; 64]).expect("write archive.tar");
    std::fs::write(base.join("backup.bak"), [0u8; 64]).expect("write backup");

    let mut idx = RewriteIndex::default();
    for (name, size) in [
        ("photo.jpg", Some(64)),
        ("photo.jpg", None),
        ("archive.tar.gz", Some(64)),
        ("backup.bin", Some(64)),
    ] {
        let original = SafePath::resolve_contained(base, Path::new(name)).expect("safe");
        let found = existing_post_rewrite(original.as_path(), None, size, true, &mut idx);
        assert_eq!(found, None, "unrelated sibling for {name} ({size:?})");
    }

    let exact = SafePath::resolve_contained(base, Path::new("photo")).expect("safe");
    let found = existing_post_rewrite(exact.as_path(), None, Some(64), true, &mut idx);
    assert_eq!(found.as_deref(), Some(exact.as_path()));

    #[cfg(unix)]
    {
        std::fs::write(base.join("foo."), vec![0u8; 64]).expect("write trailing dot");
        let mut idx_dot = RewriteIndex::default();
        let planned = SafePath::resolve_contained(base, Path::new("foo.jpg")).expect("safe");
        let found = existing_post_rewrite(planned.as_path(), None, Some(64), true, &mut idx_dot);
        assert_eq!(found, None, "trailing-dot 'foo.' must not skip 'foo.jpg'");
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
        for size in [None, Some(3), Some(4)] {
            let found = existing_post_rewrite(path.as_path(), mime, size, rewrite, &mut index);
            let expected = (size == Some(3)).then(|| path.as_path().with_file_name("image.png"));
            assert_eq!(found, expected, "{name}, hint {mime:?}, size {size:?}");
        }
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
