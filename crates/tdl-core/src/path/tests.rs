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

    // The name can also change after the first check, before the move.
    let moved = safe.displace().expect("move actual occupant");
    assert!(!moved.discard_if_same(&original).expect("roll back"));
    assert_eq!(
        std::fs::read(safe.as_path()).expect("restored"),
        b"replacement"
    );
    let moved = safe.displace().expect("move once more");
    std::fs::write(safe.as_path(), b"new arrival").expect("occupy path");
    let preserved = moved.path().to_owned();
    let err = moved.discard_if_same(&original).expect_err("preserve both");
    assert!(err.to_string().contains(&preserved.display().to_string()));
    drop(moved);
    assert_eq!(std::fs::read(&preserved).expect("backup"), b"replacement");
    assert_eq!(
        std::fs::read(safe.as_path()).expect("new file"),
        b"new arrival"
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
    let safe = SafePath::resolve_contained_dir(&base, Path::new("extension")).expect("contained");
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
    let safe = SafePath::resolve_contained_dir(&base, Path::new("extension")).expect("contained");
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
    let writer = std::thread::spawn(move || {
        while !writer_done.load(Ordering::Relaxed) {
            let _ = std::fs::write(&target, b"x");
            let _ = std::fs::remove_file(&target);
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
