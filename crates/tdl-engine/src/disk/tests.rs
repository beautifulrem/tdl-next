use super::*;

#[test]
fn try_acquire_destination_lock_reports_contention() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = &tmp.path().join("destination.bin");
    let lock_path = destination_lock_path(path);
    let first = try_acquire_destination_lock(path)
        .expect("first lock")
        .expect("uncontended");
    assert!(
        try_acquire_destination_lock(path)
            .expect("second lock")
            .is_none()
    );
    drop(first);
    assert!(!lock_path.exists(), "idle lock file left behind");
    assert!(
        try_acquire_destination_lock(path)
            .expect("retry lock")
            .is_some()
    );
}

#[test]
fn destination_lock_key_matches_in_process_case_folding() {
    let upper = Path::new("/tmp/Photo.jpg");
    let lower = Path::new("/tmp/photo.jpg");
    #[cfg(any(target_os = "macos", windows))]
    assert_eq!(
        destination_lock_digest(upper),
        destination_lock_digest(lower)
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        destination_lock_digest(Path::new("/tmp/café.jpg")),
        destination_lock_digest(Path::new("/tmp/cafe\u{301}.jpg"))
    );
    #[cfg(not(any(target_os = "macos", windows)))]
    assert_ne!(
        destination_lock_digest(upper),
        destination_lock_digest(lower)
    );
}

#[test]
fn destination_lock_directory_is_private_and_per_user() {
    let lock_dir = destination_lock_dir();
    assert_eq!(lock_dir.parent(), Some(std::env::temp_dir().as_path()));
    assert!(
        lock_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("tdl-next-locks-"))
    );
}

#[test]
fn resolve_download_paths_handles_255_byte_filename_and_rejects_traversal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let long_name = "a".repeat(255);
    let tid = TransferId::new();

    let paths = resolve_download_paths(dir.path(), Path::new(&long_name), tid, false)
        .expect("255-byte filename staging path should succeed");
    let part_seg = paths
        .part_path
        .as_path()
        .file_name()
        .and_then(|s| s.to_str())
        .expect("part name");
    assert!(part_seg.len() <= 255);
    assert_eq!(
        paths.part_path.as_path().parent(),
        paths.final_path.as_path().parent()
    );

    let traversal = resolve_download_paths(dir.path(), Path::new("../escape.bin"), tid, false);
    assert!(matches!(traversal, Err(EngineError::UnsafePath(_))));
}

#[test]
fn resolve_download_paths_uses_task_isolated_staging_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = TransferId::new();
    let second = TransferId::new();
    let foo =
        resolve_download_paths(dir.path(), Path::new("foo"), first, false).expect("foo paths");
    let foo_part = resolve_download_paths(dir.path(), Path::new("foo.part"), second, false)
        .expect("foo.part paths");
    let foo_again = resolve_download_paths(dir.path(), Path::new("foo"), second, false)
        .expect("second foo paths");

    assert_eq!(
        foo.part_path.as_path().file_name().and_then(|s| s.to_str()),
        Some(format!(".tdln.{}.part", first.as_uuid().simple()).as_str())
    );
    assert_ne!(foo.part_path, foo_again.part_path);
    assert_ne!(foo.part_path, foo_part.final_path);
    assert_ne!(foo.final_path, foo_part.part_path);
}

#[test]
fn resolve_download_paths_for_resume_accepts_only_the_matching_legacy_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let task_id = TransferId::new();
    let paths =
        resolve_download_paths(dir.path(), Path::new("foo"), task_id, false).expect("paths");
    let base = paths.final_path.base_dir();
    let legacy = base.join("foo.part");
    let resumed = resolve_download_paths_for_resume(
        dir.path(),
        Path::new("foo"),
        task_id,
        false,
        Some(&legacy),
    )
    .expect("legacy resume");
    assert_eq!(resumed.part_path.as_path(), legacy);

    let unrelated = resolve_download_paths_for_resume(
        dir.path(),
        Path::new("foo"),
        task_id,
        false,
        Some(&base.join("other.part")),
    )
    .expect("unrelated staging ignored");
    assert_eq!(unrelated.part_path, paths.part_path);
}

#[tokio::test]
async fn reading_a_part_of_a_shrunken_source_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("src.bin");
    std::fs::write(&path, vec![0x42u8; 8192]).expect("write");
    let file = Arc::new(open_regular_file(&path, "upload source").expect("open"));

    let whole = read_part_at_file(Arc::clone(&file), path.clone(), 0, 8192)
        .await
        .expect("read whole part");
    assert_eq!(whole.len(), 8192);

    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("reopen")
        .set_len(4096)
        .expect("shrink");
    let err = read_part_at_file(file, path, 0, 8192)
        .await
        .expect_err("a part cut short by the shrink must not be returned");
    assert!(
        matches!(err, EngineError::Integrity(ref msg) if msg.contains("changed during upload")),
        "got {err:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn upload_checksum_uses_the_open_file_after_path_replacement() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("src.bin");
    std::fs::write(&path, b"original").expect("write");
    let file = Arc::new(open_regular_file(&path, "upload source").expect("open"));
    std::fs::rename(&path, dir.path().join("old.bin")).expect("rename source");
    std::fs::write(&path, b"replaced").expect("replace original path");
    let checksum = stream_md5_hex(file, path, 8).await.expect("hash source");
    assert_eq!(checksum, format!("{:x}", md5::compute(b"original")));
}

#[test]
fn non_overwriting_move_is_atomic_under_concurrency() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().expect("tempdir");
    let dst = dir.path().join("dest.bin");
    let successes = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let src = dir.path().join(format!("src-{index}.bin"));
                std::fs::write(&src, format!("payload-{index}")).expect("write src");
                let dst = &dst;
                let successes = &successes;
                scope.spawn(move || {
                    match move_file_checked(&src, dst, false, || "already exists".into()) {
                        Ok(()) => {
                            successes.fetch_add(1, Ordering::Relaxed);
                            assert_eq!(
                                std::fs::read_to_string(dst).expect("winner"),
                                format!("payload-{index}")
                            );
                        }
                        Err(EngineError::InvalidInput(_)) => {
                            assert_eq!(
                                std::fs::read_to_string(src).expect("loser"),
                                format!("payload-{index}")
                            );
                        }
                        Err(err) => panic!("unexpected publication error: {err}"),
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("rename thread");
        }
    });
    assert_eq!(successes.load(Ordering::Relaxed), 1);
    assert!(dst.is_file());
    assert_eq!(
        (0..8)
            .filter(|index| dir.path().join(format!("src-{index}.bin")).exists())
            .count(),
        7
    );
}

#[tokio::test]
async fn destination_lock_serializes_processes() {
    use std::time::Duration;

    const PATH_ENV: &str = "TDLN_DEST_LOCK_TEST_PATH";
    const READY_ENV: &str = "TDLN_DEST_LOCK_TEST_READY";
    const GATE_ENV: &str = "TDLN_DEST_LOCK_TEST_GATE";
    if let Ok(path) = std::env::var(PATH_ENV) {
        let path = PathBuf::from(path);
        let ready = PathBuf::from(std::env::var_os(READY_ENV).expect("ready path"));
        let gate = PathBuf::from(std::env::var_os(GATE_ENV).expect("gate path"));
        let cancel = CancelToken::new();
        let _lock = acquire_destination_lock(&path, &cancel)
            .await
            .expect("child lock");
        std::fs::write(ready, b"ready").expect("ready");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !gate.exists() {
            assert!(std::time::Instant::now() < deadline, "gate timeout");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path().join("out.bin");
    let ready = tmp.path().join("ready");
    let gate = tmp.path().join("gate");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "disk::tests::destination_lock_serializes_processes",
        ])
        .env(PATH_ENV, &dest)
        .env(READY_ENV, &ready)
        .env(GATE_ENV, &gate)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn lock holder");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(std::time::Instant::now() < deadline, "child lock timeout");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // The gate keeps the child inside its critical section. A real lock
    // attempt distinguishes contention from a delayed blocking worker,
    // and cannot outlive the gate release.
    assert!(
        try_acquire_destination_lock(&dest)
            .expect("try held lock")
            .is_none(),
        "second process must not acquire an active destination lock"
    );
    std::fs::write(gate, b"go").expect("release lock holder");
    assert!(child.wait().expect("wait lock holder").success());
    let cancel = CancelToken::new();
    let _lock = tokio::time::timeout(
        Duration::from_secs(5),
        acquire_destination_lock(&dest, &cancel),
    )
    .await
    .expect("lock after holder exit")
    .expect("acquire released lock");
}

#[test]
fn placeholder_rename_never_replaces_or_leaves_a_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("staged.part");
    let dst = dir.path().join("dest.bin");
    std::fs::write(&src, b"new-bytes").expect("write src");
    std::fs::write(&dst, b"existing-bytes").expect("write dst");
    let err = rename_over_placeholder(&src, &dst).expect_err("occupied");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"existing-bytes");

    std::fs::remove_file(&dst).expect("free the name");
    rename_over_placeholder(&src, &dst).expect("move");
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"new-bytes");

    // The source is gone now, so a failed move must release the name again.
    let unused = dir.path().join("unused.bin");
    rename_over_placeholder(&src, &unused).expect_err("missing source");
    assert!(!unused.exists());
}

#[test]
fn move_file_checked_refuses_to_clobber_existing_destination_without_overwrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("staged.part");
    let dst = dir.path().join("dest.bin");
    std::fs::write(&src, b"new-bytes").expect("write src");
    std::fs::write(&dst, b"existing-bytes").expect("write dst");

    let err = move_file_checked(&src, &dst, false, || "already exists".to_string())
        .expect_err("must reject existing destination when overwrite=false");
    assert!(matches!(err, EngineError::InvalidInput(ref m) if m == "already exists"));
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"existing-bytes");
    assert_eq!(std::fs::read(&src).expect("read src"), b"new-bytes");

    // Moving to an unoccupied destination succeeds atomically and removes src.
    let dst2 = dir.path().join("fresh.bin");
    move_file_checked(&src, &dst2, false, || "unexpected".to_string())
        .expect("non-overwrite move to absent target succeeds");
    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst2).expect("read dst2"), b"new-bytes");

    // Moving with overwrite=true replaces existing target.
    move_file_checked(&dst2, &dst, true, || "unexpected".to_string())
        .expect("overwrite move succeeds");
    assert!(!dst2.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"new-bytes");
}
