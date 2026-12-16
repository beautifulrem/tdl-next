use super::*;

#[cfg(unix)]
#[test]
fn umask_child_driver() {
    if std::env::var_os("TDLN_STORAGE_UMASK_CHILD").is_none() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use tdl_storage::{BackupManager, BackupOptions};

    let dir = PathBuf::from(std::env::var_os("TDLN_UMASK_DIR").expect("dir"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");

    rt.block_on(async move {
        let storage = StorageHandle::open_in_dir(&dir)
            .await
            .expect("open storage");
        let secrets = SecretStore::open_auto(&dir).expect("open auto secret store");
        assert_eq!(
            secrets.status().active_backend,
            SecretBackendKind::EncryptedFile,
            "headless DBUS='' / TDLN_DISABLE_KEYRING=1 must select EncryptedFile even on macOS"
        );

        let ns = Namespace::default();
        let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
        storage.upsert_task(&task).await.expect("upsert");
        storage
            .mark_chunk_done(task.id, 4096, 0, 4096, None, 200)
            .await
            .expect("mark");
        storage.flush().await.expect("flush");

        let creds = tdl_storage::AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(77),
            app_id: 2040,
            app_hash: zeroize::Zeroizing::new("secret_hash".to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: std::collections::BTreeMap::from([(
                2,
                zeroize::Zeroizing::new([0x55; 256]),
            )]),
            proxy_password: None,
        };
        secrets.store_account(&creds).expect("store creds");

        let bak_path = dir.join("test.backup.tdln");
        let bundle = BackupManager::export_bundle(&storage, &secrets)
            .await
            .expect("export bundle");
        BackupManager::write_backup(&bundle, &bak_path, &BackupOptions::default())
            .expect("write backup");

        // Verify strict 0o700 dir and 0o600 files even under umask 0000!
        assert_eq!(
            fs::metadata(&dir).expect("dir").permissions().mode() & 0o777,
            0o700
        );
        for file_path in [
            dir.join("tdln.sqlite"),
            dir.join("tdln.sqlite-wal"),
            dir.join("tdln.sqlite-shm"),
            dir.join("vault.enc"),
            dir.join("vault.key"),
            bak_path,
        ] {
            if file_path.exists() {
                let mode = fs::metadata(&file_path).expect("file").permissions().mode() & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected 0600 on '{}' under umask 0000, got {mode:04o}",
                    file_path.display()
                );
            }
        }

        storage.shutdown().await.expect("shutdown");
    });
    println!("CHILD-OK umask_child_driver");
}

#[cfg(unix)]
#[test]
fn umask_0000_and_headless_dbus_env_enforces_strict_permissions_and_encrypted_vault() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("umask_sandbox");
    let exe = std::env::current_exe().expect("current_exe");

    let mut umask_child = Command::new("sh");
    umask_child
        .arg("-c")
        .arg("umask 0000 && exec \"$1\" --exact crash_recovery::vault::umask_child_driver --nocapture")
        .arg("sh")
        .arg(&exe)
        .env("TDLN_STORAGE_UMASK_CHILD", "1")
        .env("TDLN_UMASK_DIR", &dir)
        .env("DBUS_SESSION_BUS_ADDRESS", "")
        .env_remove("TDLN_DISABLE_KEYRING");
    assert_child_test_ran(umask_child, "umask_child_driver");
}

#[test]
fn argon2id_passphrase_vault_subprocess_roundtrips_without_vault_key() {
    let tmp = tempdir().expect("tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let argon_dir = tmp.path().join("argon_sandbox");
    let mut argon_child = Command::new(&exe);
    argon_child
        .args([
            "--exact",
            "crash_recovery::vault::argon_vault_child_driver",
            "--nocapture",
        ])
        .env("TDLN_STORAGE_ARGON_CHILD", "1")
        .env("TDLN_ARGON_DIR", &argon_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_VAULT_PASSPHRASE", "my-strong-vault-pass");
    assert_child_test_ran(argon_child, "argon_vault_child_driver");
}

/// Runs `child`, a re-run of this binary filtered to the test `name`, and checks that test ran
/// to its end. libtest exits 0 when `--exact` matches nothing, so the exit status alone would
/// pass a renamed or moved child without running it; the child prints `CHILD-OK <name>` last.
fn assert_child_test_ran(mut child: Command, name: &str) {
    let out = child
        .output()
        .unwrap_or_else(|e| panic!("spawn {name}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{name} failed: {}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    // libtest may print `test <path> ... ` on the same line first (`RUST_TEST_THREADS=1`).
    let sentinel = format!("CHILD-OK {name}");
    assert!(
        stdout.lines().any(|line| line.ends_with(&sentinel)),
        "{name} never ran to its end (no `{sentinel}` line); stdout:\n{stdout}"
    );
}

#[test]
fn argon_vault_child_driver() {
    if std::env::var_os("TDLN_STORAGE_ARGON_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_ARGON_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    assert_eq!(
        store.status().active_backend,
        SecretBackendKind::EncryptedFile
    );
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    store.store_serve_token(&ns, &tok).expect("store");
    assert!(
        !dir.join("vault.key").exists(),
        "Argon2id mode should not write vault.key"
    );
    let loaded = store.load_serve_token(&ns).expect("load");
    assert_eq!(loaded, tok);
    println!("CHILD-OK argon_vault_child_driver");
}

fn vault_child_command(test_name: &str, dir: &Path, passphrase: Option<&str>) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("current_exe"));
    command
        .args(["--exact", test_name, "--nocapture"])
        .env("TDLN_STORAGE_VAULT_CHILD", "1")
        .env("TDLN_STORAGE_ARGON_CHILD", "1")
        .env("TDLN_VAULT_DIR", dir)
        .env("TDLN_ARGON_DIR", dir)
        .env("TDLN_DISABLE_KEYRING", "1");
    if let Some(passphrase) = passphrase {
        command.env("TDLN_VAULT_PASSPHRASE", passphrase);
    } else {
        command.env_remove("TDLN_VAULT_PASSPHRASE");
    }
    command
}

#[test]
fn keyfile_vault_rejects_passphrase_rewrite_without_mutation() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("keyfile_vault");
    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault::keyfile_vault_child_driver",
            &dir,
            None,
        ),
        "keyfile_vault_child_driver",
    );
    let vault_path = dir.join("vault.enc");
    let before = fs::read(&vault_path).expect("read vault before");

    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault::vault_kdf_mismatch_child_driver",
            &dir,
            Some("different-passphrase"),
        ),
        "vault_kdf_mismatch_child_driver",
    );
    assert_eq!(fs::read(&vault_path).expect("read vault after"), before);
}

#[test]
fn argon_vault_rejects_keyfile_rewrite_without_mutation() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("argon_vault");
    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault::argon_vault_child_driver",
            &dir,
            Some("my-strong-vault-pass"),
        ),
        "argon_vault_child_driver",
    );
    let vault_path = dir.join("vault.enc");
    let before = fs::read(&vault_path).expect("read vault before");

    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault::vault_kdf_mismatch_child_driver",
            &dir,
            None,
        ),
        "vault_kdf_mismatch_child_driver",
    );
    assert_eq!(fs::read(&vault_path).expect("read vault after"), before);
}

#[test]
fn keyfile_vault_child_driver() {
    if std::env::var_os("TDLN_STORAGE_VAULT_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_VAULT_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    store.store_serve_token(&ns, &tok).expect("store");
    assert!(
        dir.join("vault.key").exists(),
        "keyfile mode must write vault.key"
    );
    println!("CHILD-OK keyfile_vault_child_driver");
}

#[test]
fn vault_kdf_mismatch_child_driver() {
    if std::env::var_os("TDLN_STORAGE_VAULT_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_VAULT_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    let err = store
        .store_serve_token(&ns, &tok)
        .expect_err("KDF mismatch must reject write");
    let message = err.to_string();
    assert!(
        message.contains("explicit vault migration required")
            || message.contains("requires TDLN_VAULT_PASSPHRASE"),
        "unexpected error: {err}"
    );
    println!("CHILD-OK vault_kdf_mismatch_child_driver");
}
