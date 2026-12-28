use std::os::unix::fs::symlink;
use std::path::PathBuf;

use super::*;

#[test]
fn trailing_slash_and_dot_do_not_bypass_symlink_checks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let real_dir = tmp.path().join("real");
    std::fs::create_dir(&real_dir).expect("create real dir");
    let link_dir = tmp.path().join("link");
    symlink(&real_dir, &link_dir).expect("create symlink");

    let with_slash = PathBuf::from(format!("{}/", link_dir.display()));
    let with_dot = link_dir.join(".");
    for candidate in [&link_dir, &with_slash, &with_dot] {
        assert!(
            matches!(
                reject_symlink_entry(candidate),
                Err(StorageError::UnsafePath(_))
            ),
            "expected UnsafePath for {}",
            candidate.display()
        );
        assert!(
            matches!(
                ensure_secure_dir(candidate),
                Err(StorageError::UnsafePath(_))
            ),
            "expected UnsafePath for ensure_secure_dir({})",
            candidate.display()
        );
    }
}

#[test]
fn open_secure_rw_and_atomic_write_set_0600_and_reject_symlinks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let secure_dir = tmp.path().join("vault");
    let lock_file = secure_dir.join("vault.lock");
    let f = open_secure_rw(&lock_file).expect("open_secure_rw");
    assert_eq!(
        f.metadata().expect("meta").permissions().mode() & 0o777,
        0o600
    );

    let user_out = tmp.path().join("backup.bin");
    atomic_write_user_file(&user_out, b"payload").expect("atomic_write_user_file");
    assert_eq!(
        std::fs::metadata(&user_out)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let victim = tmp.path().join("victim");
    std::fs::write(&victim, b"keep").expect("write victim");
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))
        .expect("chmod victim");
    let sym = secure_dir.join("sym.lock");
    symlink(&victim, &sym).expect("symlink");
    assert!(matches!(
        open_secure_rw(&sym),
        Err(StorageError::UnsafePath(_))
    ));
    assert!(matches!(
        atomic_write_user_file(&sym, b"x"),
        Err(StorageError::UnsafePath(_))
    ));
    assert_eq!(
        std::fs::metadata(&victim)
            .expect("victim meta")
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[test]
fn open_regular_file_verified_rejects_swapped_inode_and_fchmod_tightens_modes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("secure_dir");
    std::fs::create_dir(&dir).expect("mkdir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");
    ensure_secure_dir(&dir).expect("tighten dir");
    assert_eq!(
        std::fs::metadata(&dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let file_a = dir.join("a.bin");
    let file_b = dir.join("b.bin");
    std::fs::write(&file_a, b"alpha").expect("write a");
    std::fs::write(&file_b, b"beta").expect("write b");
    std::fs::set_permissions(&file_a, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
    enforce_secure_file(&file_a).expect("tighten file");
    assert_eq!(
        std::fs::metadata(&file_a)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let meta_a = symlink_metadata_stable(&file_a).expect("meta a");
    assert!(open_regular_file_verified(&file_a, &meta_a).is_ok());
    assert!(matches!(
        open_regular_file_verified(&file_b, &meta_a),
        Err(StorageError::UnsafePath(_))
    ));
}

#[test]
fn atomic_write_user_file_rejects_invalid_targets_before_creating_parents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing_parent = tmp.path().join("should_not_be_created");
    let existing_dir = tmp.path().join("existing_dir");
    std::fs::create_dir(&existing_dir).expect("mkdir existing_dir");
    let trailing_slash = PathBuf::from(format!("{}/", missing_parent.join("out.bin").display()));
    let trailing_dot = missing_parent.join("out.bin").join(".");
    let missing_name = missing_parent.join("..");

    for bad in [
        existing_dir.as_path(),
        trailing_slash.as_path(),
        trailing_dot.as_path(),
        missing_name.as_path(),
        Path::new(""),
        Path::new("/"),
    ] {
        assert!(
            matches!(
                atomic_write_user_file(bad, b"data"),
                Err(StorageError::UnsafePath(_))
            ),
            "expected UnsafePath for {}",
            bad.display()
        );
    }
    assert!(
        !missing_parent.exists(),
        "parent directory must not be created when target path is invalid"
    );

    // validate_db_paths rejects directory/non-regular DB or WAL/SHM/journal sidecar entries,
    // and open_writer_connection rejects invalid DB targets before creating parents.
    let db_with_dir_wal = tmp.path().join("app.sqlite");
    std::fs::create_dir(sidecar_path(&db_with_dir_wal, "-wal")).expect("mkdir -wal");
    assert!(matches!(
        validate_db_paths(&db_with_dir_wal),
        Err(StorageError::UnsafePath(_))
    ));
    let db_with_dir_journal = tmp.path().join("journal.sqlite");
    std::fs::create_dir(sidecar_path(&db_with_dir_journal, "-journal")).expect("mkdir -journal");
    assert!(matches!(
        validate_db_paths(&db_with_dir_journal),
        Err(StorageError::UnsafePath(_))
    ));
    let bad_db = PathBuf::from(format!("{}/", missing_parent.join("app.sqlite").display()));
    assert!(matches!(
        crate::migrations::open_writer_connection(&bad_db, 0, None),
        Err(StorageError::UnsafePath(_))
    ));
    assert!(
        !missing_parent.exists(),
        "open_writer_connection must not create parent dir for invalid DB path"
    );
}

#[cfg(unix)]
#[test]
fn verify_strict_db_files_rejects_permissive_or_symlink_sidecars() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = tmp.path().join("tdln.sqlite");
    std::fs::write(&db, b"db").expect("write db");
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).expect("chmod db");
    assert!(verify_strict_db_files(&db).is_ok());

    let wal = sidecar_path(&db, "-wal");
    std::fs::write(&wal, b"wal").expect("write wal");
    std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o644)).expect("chmod wal");
    assert!(matches!(
        verify_strict_db_files(&db),
        Err(StorageError::InsecurePermissions { .. })
    ));
    std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o600)).expect("fix wal");
    assert!(verify_strict_db_files(&db).is_ok());

    let journal = sidecar_path(&db, "-journal");
    std::os::unix::fs::symlink(&db, &journal).expect("symlink journal");
    assert!(matches!(
        verify_strict_db_files(&db),
        Err(StorageError::UnsafePath(_))
    ));
}

#[test]
fn strict_open_rechecks_permissions_after_the_path_check() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("account.bin");
    std::fs::write(&path, b"fixture").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("private");
    let checked = verify_strict_existing_file_meta(&path).expect("initial check");

    // Same inode, different mode. Only the descriptor check can reject the change.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("relax mode");
    assert!(matches!(
        open_strict_file_verified(&path, &checked),
        Err(StorageError::InsecurePermissions { .. })
    ));
}

#[test]
fn open_strict_existing_file_accepts_0600_and_rejects_symlinks_and_permissive_modes() {
    use std::io::Read as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let secret = tmp.path().join("secret.bin");
    std::fs::write(&secret, b"top-secret").expect("write secret");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");

    let mut file = open_strict_existing_file(&secret).expect("open 0600 file");
    let mut content = Vec::new();
    file.read_to_end(&mut content).expect("read secret");
    assert_eq!(content, b"top-secret");

    let link = tmp.path().join("secret.link");
    symlink(&secret, &link).expect("create symlink");
    assert!(matches!(
        open_strict_existing_file(&link),
        Err(StorageError::UnsafePath(_))
    ));

    let permissive = tmp.path().join("permissive.bin");
    std::fs::write(&permissive, b"exposed").expect("write permissive");
    std::fs::set_permissions(&permissive, std::fs::Permissions::from_mode(0o644))
        .expect("chmod 644");
    match open_strict_existing_file(&permissive) {
        Err(StorageError::InsecurePermissions { path, detail }) => {
            assert_eq!(path, permissive.display().to_string());
            assert_eq!(
                detail,
                "mode 0644 exposes group/world access (expected 0600)"
            );
        }
        other => panic!("expected InsecurePermissions, got {other:?}"),
    }
}
