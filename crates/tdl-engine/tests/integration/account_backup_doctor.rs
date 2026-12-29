use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, Namespace, ProxyConfig};
use tdl_engine::{
    BackupOptions, CancelToken, EngineConfig, EngineError, EngineHandle, QrStepOutcome,
    RecoverOptions, format_doctor_table, recover_backup_in_data_dir,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{InMemBackend, MockNtpServer, MockTelegramCluster};
use tempfile::tempdir;
use zeroize::Zeroizing;

use crate::common::{open_engine, setup_engine_with_session};

#[tokio::test]
async fn backup_and_recover_roundtrip_and_safety() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.qr_polls_before_success = 1;
            cfg.require_2fa = false;
            cfg.user_id = 44_004;
            cfg.username = Some("bak_user".to_string());
        })
        .await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    // Seed a stored namespace session + credentials via QR login for the round trip.
    let step1 = engine.login_qr_step(&[]).await.expect("qr start");
    assert!(matches!(step1, QrStepOutcome::Token { .. }));
    let step2 = engine.login_qr_step(&[]).await.expect("qr step");
    assert!(matches!(step2, QrStepOutcome::Success(_)));
    assert!(
        !engine
            .list_accounts_with_warnings()
            .await
            .expect("list")
            .0
            .is_empty()
    );

    // Encrypted backup + recover (wrong passphrase rejected, right passphrase restores)
    let enc_bak = tmp.path().join("archive.backup.tdln.enc");
    let bak_sum = engine
        .backup(BackupOptions {
            dst: Some(enc_bak.clone()),
            passphrase: Some(Zeroizing::new("bak-pass-123".to_string())),
            compression_level: 3,
        })
        .await
        .expect("encrypted backup");
    assert!(bak_sum.encrypted);
    assert!(bak_sum.bytes_written > 0);
    assert_eq!(bak_sum.namespaces_exported, 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&enc_bak).expect("meta").permissions().mode() & 0o777,
            0o600
        );
    }

    // Symlink dst rejected
    #[cfg(unix)]
    {
        let target = tmp.path().join("real_target.tdln");
        fs::write(&target, b"x").expect("write");
        let sym_bak = tmp.path().join("sym.backup.tdln");
        std::os::unix::fs::symlink(&target, &sym_bak).expect("symlink");
        let sym_err = engine
            .backup(BackupOptions {
                dst: Some(sym_bak),
                ..Default::default()
            })
            .await
            .expect_err("symlink backup dst must fail");
        assert!(matches!(sym_err, EngineError::UnsafePath(_)));
    }

    // Directory dst writes the default-named backup file inside it
    let dir_dst = tmp.path().join("backup-dir");
    std::fs::create_dir(&dir_dst).expect("create dir dst");
    let dir_sum = engine
        .backup(BackupOptions {
            dst: Some(dir_dst.clone()),
            ..Default::default()
        })
        .await
        .expect("directory backup");
    assert_eq!(dir_sum.output_path.parent(), Some(dir_dst.as_path()));
    assert!(dir_sum.output_path.is_file());

    let recover = |pass: &str| {
        engine.recover(RecoverOptions {
            file: enc_bak.clone(),
            passphrase: Some(Zeroizing::new(pass.to_owned())),
            max_uncompressed_bytes: None,
            replace_corrupt: false,
        })
    };
    let bad_rec = recover("wrong-pass").await.expect_err("wrong passphrase");
    assert!(matches!(bad_rec, EngineError::Storage(_)));

    let lock = tdl_storage::open_secure_rw(
        &engine
            .storage()
            .db_path()
            .with_file_name("tdln.transfer.lock"),
    )
    .expect("transfer lock");
    lock.lock_shared().expect("simulate active transfer");
    let busy = recover("bak-pass-123")
        .await
        .expect_err("recovery must not replace an active transfer's account");
    assert!(matches!(busy, EngineError::InvalidInput(msg) if msg.contains("transfer")));
    lock.unlock().expect("release transfer lock");
    assert_eq!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("account untouched")
            .0
            .len(),
        1
    );

    // Purge then recover with right passphrase
    for acc in engine.list_accounts_with_warnings().await.expect("list").0 {
        engine.logout(Some(&acc.namespace)).await.expect("purge");
    }
    assert!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("list empty")
            .0
            .is_empty()
    );
    let rec_rep = recover("bak-pass-123")
        .await
        .expect("recover encrypted backup");
    assert_eq!(rec_rep.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(rec_rep.sessions_imported, 1);
    assert_eq!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("list restored")
            .0
            .len(),
        1
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[test]
fn backup_supports_a_bare_relative_destination() {
    let rel_tmp = tempdir().expect("rel tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let status = Command::new(exe)
        .args([
            "--exact",
            "account_backup_doctor::backup_bare_relative_child_worker",
            "--nocapture",
        ])
        .current_dir(rel_tmp.path())
        .env("TDLN_BACKUP_REL_CHILD", "1")
        .status()
        .expect("spawn relative backup worker");
    assert!(status.success(), "bare relative backup child failed");
    assert!(rel_tmp.path().join("bare_rel.backup.tdln").exists());
}

#[tokio::test]
async fn backup_bare_relative_child_worker() {
    if std::env::var("TDLN_BACKUP_REL_CHILD").is_err() {
        return;
    }
    let cwd = std::env::current_dir().expect("cwd");
    let data_dir = cwd.join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = open_engine(&data_dir, cfg, &Arc::new(InMemBackend::new(1))).await;

    let sum = engine
        .backup(BackupOptions {
            dst: Some(PathBuf::from("bare_rel.backup.tdln")),
            ..Default::default()
        })
        .await
        .expect("bare relative backup succeeds");
    assert_eq!(sum.output_path, cwd.join("bare_rel.backup.tdln"));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unreachable_ntp_fails_before_opening_the_engine() {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("bad_ntp");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir,
        ntp_server: Some("127.0.0.1:1".to_string()),
        ..AppConfig::default()
    })
    .expect("cfg");
    let err = tokio::time::timeout(
        Duration::from_secs(6),
        EngineHandle::open(
            cfg,
            storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend) as Arc<dyn MediaPool>,
        ),
    )
    .await
    .expect("must not hang on unreachable NTP")
    .expect_err("unreachable NTP must fail");
    assert!(matches!(err, EngineError::Protocol(_)));
    backend.shutdown().await;
}

#[tokio::test]
async fn doctor_diagnostics_redacts_secrets_and_reports_ntp_offsets() {
    let cluster = MockTelegramCluster::start().await;
    let ntp = MockNtpServer::start(4_200).await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig {
            ntp_server: Some(ntp.addr().to_string()),
            proxy: ProxyConfig::Socks5 {
                host: "127.0.0.1".to_string(),
                port: 1080,
                username: Some("proxyuser_secret".to_string()),
                password: Some("proxypass_TOP_SECRET".to_string()),
                remote_dns: true,
            },
            ..AppConfig::default()
        },
    )
    .await;

    assert!(ntp.requests_received() >= 1);
    let cached = engine.ntp_offset_ms().expect("ntp offset cached");
    assert!(
        (3000..=5500).contains(&cached),
        "expected ~4200ms NTP offset, got {cached}ms"
    );

    let report = engine
        .doctor_diagnostics(Some(&ntp.addr().to_string()))
        .await
        .expect("doctor");
    assert!(report.healthy);
    assert_eq!(report.storage.journal_mode.to_lowercase(), "wal");
    assert_eq!(report.storage.integrity_check.to_lowercase(), "ok");
    assert!(report.storage.db_strict_perms_ok);
    assert!(report.connectivity.dc_options_ok);
    assert!(report.ntp.probe_offset_ms.is_some());

    let table = format_doctor_table(&report);
    let json = serde_json::to_string_pretty(&report).expect("doctor json");
    for output in [&table, &json] {
        assert!(!output.contains('\x1b'), "no ANSI escapes in doctor output");
        assert!(!output.contains("proxypass_TOP_SECRET"));
        assert!(!output.contains("proxyuser_secret"));
        assert!(!output.contains("9ed80f256cff03113bf4055ef13fdd18"));
    }
    let parsed_json: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert!(parsed_json.is_object());

    // Probing an unreachable NTP inside doctor records probe_error cleanly without failing
    let bad_report = engine
        .doctor_diagnostics(Some("127.0.0.1:1"))
        .await
        .expect("doctor with bad probe still returns report");
    assert!(!bad_report.healthy);
    assert!(bad_report.ntp.probe_error.is_some());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

fn find_quarantine_dirs(data_dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(data_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with("corrupt-"))
        })
        .collect()
}

#[cfg(unix)]
fn write_strict_file(path: &std::path::Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, bytes).expect("write file");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
}

#[cfg(not(unix))]
fn write_strict_file(path: &std::path::Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, bytes).expect("write file");
}

#[tokio::test]
async fn recover_replace_corrupt_quarantines_only_corrupt_stores_and_protects_bad_backups() {
    // The entry point must open a fresh database after quarantine, so it
    // selects the backend itself. Isolate this test from the host keyring
    // and passphrase without mutating the environment of sibling tests.
    if std::env::var("TDLN_DISABLE_KEYRING").as_deref() != Ok("1")
        || std::env::var_os("TDLN_VAULT_PASSPHRASE").is_some()
    {
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "account_backup_doctor::recover_replace_corrupt_quarantines_only_corrupt_stores_and_protects_bad_backups",
            ])
            .env("TDLN_DISABLE_KEYRING", "1")
            .env_remove("TDLN_VAULT_PASSPHRASE")
            .output()
            .expect("run recovery test with an encrypted file backend");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated recovery test failed: {output:?}"
        );
        return;
    }
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.qr_polls_before_success = 1;
            cfg.require_2fa = false;
            cfg.user_id = 55_005;
            cfg.username = Some("quarantine_user".to_string());
        })
        .await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let _ = engine.login_qr_step(&[]).await.expect("qr start");
    let step2 = engine.login_qr_step(&[]).await.expect("qr step");
    assert!(matches!(step2, QrStepOutcome::Success(_)));

    let enc_bak = tmp.path().join("recovery.backup.tdln.enc");
    let bak_pass = "recover-quarantine-pass";
    engine
        .backup(BackupOptions {
            dst: Some(enc_bak.clone()),
            passphrase: Some(Zeroizing::new(bak_pass.to_string())),
            compression_level: 3,
        })
        .await
        .expect("create encrypted backup");
    engine.shutdown().await.expect("shutdown seed engine");
    backend.shutdown().await;

    let cancel = CancelToken::new();
    let make_cfg = |dir: &std::path::Path| {
        EngineConfig::from_app_config(AppConfig {
            data_dir: dir.to_path_buf(),
            ..AppConfig::default()
        })
        .expect("engine config")
    };
    let make_opts = |file: &std::path::Path, pass: &str, replace_corrupt: bool| RecoverOptions {
        file: file.to_path_buf(),
        passphrase: Some(Zeroizing::new(pass.to_string())),
        max_uncompressed_bytes: None,
        replace_corrupt,
    };

    // 1. Healthy directory with replace_corrupt=true quarantines zero files.
    let healthy_dir = tmp.path().join("healthy");
    let healthy_cfg = make_cfg(&healthy_dir);
    let rep_first =
        recover_backup_in_data_dir(&healthy_cfg, make_opts(&enc_bak, bak_pass, false), &cancel)
            .await
            .expect("initial seed recovery");
    assert!(rep_first.quarantined_paths.is_empty());
    let rep_healthy =
        recover_backup_in_data_dir(&healthy_cfg, make_opts(&enc_bak, bak_pass, true), &cancel)
            .await
            .expect("healthy recovery with replace_corrupt");
    assert_eq!(rep_healthy.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(rep_healthy.sessions_imported, 1);
    assert!(rep_healthy.quarantined_paths.is_empty());
    assert!(find_quarantine_dirs(&healthy_dir).is_empty());

    // 2. Corrupted tdln.sqlite (+ sidecars): default fails; --replace-corrupt quarantines and restores.
    let corrupt_db_dir = tmp.path().join("corrupt_db");
    let corrupt_db_cfg = make_cfg(&corrupt_db_dir);
    recover_backup_in_data_dir(
        &corrupt_db_cfg,
        make_opts(&enc_bak, bak_pass, false),
        &cancel,
    )
    .await
    .expect("seed corrupt_db dir");
    write_strict_file(&corrupt_db_dir.join("tdln.sqlite"), b"not a sqlite db");
    write_strict_file(&corrupt_db_dir.join("tdln.sqlite-wal"), b"corrupt wal");

    // Wrong backup passphrase with replace_corrupt=true must not touch or quarantine local files.
    let wrong_pass_err = recover_backup_in_data_dir(
        &corrupt_db_cfg,
        make_opts(&enc_bak, "wrong-pass", true),
        &cancel,
    )
    .await
    .expect_err("wrong backup passphrase must fail");
    assert!(matches!(wrong_pass_err, EngineError::Storage(_)));
    assert!(find_quarantine_dirs(&corrupt_db_dir).is_empty());
    assert_eq!(
        std::fs::read(corrupt_db_dir.join("tdln.sqlite")).expect("still intact"),
        b"not a sqlite db"
    );

    // Invalid/truncated backup archive with replace_corrupt=true must not quarantine local files.
    let bad_bak = tmp.path().join("bad.backup.tdln");
    std::fs::write(&bad_bak, b"truncated-garbage").expect("write bad backup");
    let bad_bak_err = recover_backup_in_data_dir(
        &corrupt_db_cfg,
        RecoverOptions {
            file: bad_bak,
            passphrase: None,
            max_uncompressed_bytes: None,
            replace_corrupt: true,
        },
        &cancel,
    )
    .await
    .expect_err("corrupt backup archive must fail");
    assert!(matches!(bad_bak_err, EngineError::Storage(_)));
    assert!(find_quarantine_dirs(&corrupt_db_dir).is_empty());

    // Contended transfer lock with replace_corrupt=true must not quarantine local files.
    let lock = tdl_storage::open_secure_rw(&corrupt_db_dir.join("tdln.transfer.lock"))
        .expect("open transfer lock");
    lock.lock_shared().expect("hold shared transfer lock");
    let busy_err = recover_backup_in_data_dir(
        &corrupt_db_cfg,
        make_opts(&enc_bak, bak_pass, true),
        &cancel,
    )
    .await
    .expect_err("contended lock must fail");
    assert!(matches!(busy_err, EngineError::InvalidInput(_)));
    assert!(find_quarantine_dirs(&corrupt_db_dir).is_empty());
    lock.unlock().expect("release transfer lock");

    // Without replace_corrupt, corrupted tdln.sqlite fails with Storage error and no quarantine.
    let no_flag_err = recover_backup_in_data_dir(
        &corrupt_db_cfg,
        make_opts(&enc_bak, bak_pass, false),
        &cancel,
    )
    .await
    .expect_err("corrupt db without replace_corrupt must fail");
    assert!(matches!(no_flag_err, EngineError::LocalStoreCorrupted(_)));
    assert!(find_quarantine_dirs(&corrupt_db_dir).is_empty());

    // With replace_corrupt=true, corrupted tdln.sqlite + sidecar are quarantined and restored.
    let db_rep = recover_backup_in_data_dir(
        &corrupt_db_cfg,
        make_opts(&enc_bak, bak_pass, true),
        &cancel,
    )
    .await
    .expect("recover corrupt db with replace_corrupt");
    assert_eq!(db_rep.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(db_rep.sessions_imported, 1);
    assert_eq!(
        db_rep.quarantined_paths.len(),
        2,
        "quarantined={:?}",
        db_rep.quarantined_paths
    );
    let q_dirs = find_quarantine_dirs(&corrupt_db_dir);
    assert_eq!(q_dirs.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&q_dirs[0])
                .expect("quarantine dir meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert!(q_dirs[0].join("tdln.sqlite").is_file());
    assert!(q_dirs[0].join("tdln.sqlite-wal").is_file());

    // 3. Corrupted vault.enc only: default fails; replace_corrupt quarantines only vault.enc.
    let corrupt_vault_dir = tmp.path().join("corrupt_vault");
    let corrupt_vault_cfg = make_cfg(&corrupt_vault_dir);
    let vault_storage = StorageHandle::open(StorageOptions::in_data_dir(&corrupt_vault_dir))
        .await
        .expect("open vault_storage");
    let vault_secrets = SecretStore::open(&corrupt_vault_dir, SecretBackendMode::EncryptedFileOnly)
        .expect("open encrypted file vault");
    tdl_engine::recover_backup(
        &corrupt_vault_cfg,
        &vault_storage,
        &vault_secrets,
        make_opts(&enc_bak, bak_pass, false),
    )
    .await
    .expect("seed encrypted file vault");
    write_strict_file(
        &corrupt_vault_dir.join("vault.enc"),
        b"TDLNV001corrupt-vault-ciphertext-bytes-123456789012345678901234567890",
    );

    let vault_no_flag = tdl_engine::recover_backup(
        &corrupt_vault_cfg,
        &vault_storage,
        &vault_secrets,
        make_opts(&enc_bak, bak_pass, false),
    )
    .await
    .expect_err("corrupt vault without replace_corrupt must fail");
    assert!(matches!(vault_no_flag, EngineError::LocalStoreCorrupted(_)));
    assert!(find_quarantine_dirs(&corrupt_vault_dir).is_empty());

    let vault_rep = tdl_engine::recover_backup(
        &corrupt_vault_cfg,
        &vault_storage,
        &vault_secrets,
        make_opts(&enc_bak, bak_pass, true),
    )
    .await
    .expect("recover corrupt vault with replace_corrupt");
    assert_eq!(vault_rep.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(vault_rep.sessions_imported, 1);
    assert_eq!(vault_rep.quarantined_paths.len(), 1);
    assert_eq!(
        vault_rep.quarantined_paths[0]
            .file_name()
            .and_then(|n| n.to_str()),
        Some("vault.enc")
    );
    let restored_creds = vault_secrets
        .load_account(&Namespace::default())
        .expect("load restored credentials");
    assert_eq!(restored_creds.user_id, Some(55_005));
    vault_storage
        .shutdown()
        .await
        .expect("shutdown vault_storage");

    // 4. Both tdln.sqlite and vault.enc corrupted: both land in ONE 0o700 quarantine directory.
    let both_dir = tmp.path().join("corrupt_both");
    let both_cfg = make_cfg(&both_dir);
    let damaged: [(&str, &[u8]); 3] = [
        ("tdln.sqlite", b"corrupt-sqlite-header"),
        ("vault.enc", b"corrupt-vault-bytes"),
        ("vault.key", b"short-key"),
    ];
    for (name, bytes) in damaged {
        write_strict_file(&both_dir.join(name), bytes);
    }
    let both_rep =
        recover_backup_in_data_dir(&both_cfg, make_opts(&enc_bak, bak_pass, true), &cancel)
            .await
            .expect("recover when both stores are corrupt");
    assert_eq!(both_rep.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(both_rep.sessions_imported, 1);
    let both_q_dirs = find_quarantine_dirs(&both_dir);
    assert_eq!(
        both_q_dirs.len(),
        1,
        "all quarantined files must share one quarantine directory"
    );
    assert_eq!(both_rep.quarantined_paths.len(), damaged.len());
    for (name, original) in damaged {
        let path = both_q_dirs[0].join(name);
        assert!(both_rep.quarantined_paths.contains(&path), "{path:?}");
        assert_eq!(fs::read(path).expect("quarantined file"), original);
    }
}

#[tokio::test]
async fn recover_replace_corrupt_protects_newer_schema_and_vault_versions() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.qr_polls_before_success = 1;
            cfg.require_2fa = false;
            cfg.user_id = 77_007;
            cfg.username = Some("future_format_user".to_string());
        })
        .await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let _ = engine.login_qr_step(&[]).await.expect("qr start");
    let step2 = engine.login_qr_step(&[]).await.expect("qr step");
    assert!(matches!(step2, QrStepOutcome::Success(_)));

    let backup_path = tmp.path().join("valid.backup.tdln");
    engine
        .backup(BackupOptions {
            dst: Some(backup_path.clone()),
            passphrase: None,
            compression_level: 3,
        })
        .await
        .expect("create backup");
    engine.shutdown().await.expect("shutdown seed engine");
    backend.shutdown().await;

    let make_opts = || RecoverOptions {
        file: backup_path.clone(),
        passphrase: None,
        max_uncompressed_bytes: None,
        replace_corrupt: true,
    };
    let cancel = CancelToken::new();

    // 1. Newer SQLite schema version: --replace-corrupt must fail with UnsupportedSchemaVersion,
    // leave tdln.sqlite bytes untouched, create no -wal/-shm sidecars, and create no quarantine dir.
    let future_db_dir = tmp.path().join("future_schema");
    fs::create_dir_all(&future_db_dir).expect("mkdir future_db_dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&future_db_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 future_db_dir");
    }
    let db_path = future_db_dir.join("tdln.sqlite");
    let future_version = tdl_storage::LATEST_SCHEMA_VERSION + 1;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("create future db");
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE sentinel (id INTEGER PRIMARY KEY);
             PRAGMA user_version = {future_version};"
        ))
        .expect("set future user_version");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))
            .expect("chmod 0600 tdln.sqlite");
    }
    let before_db_bytes = fs::read(&db_path).expect("read future db");
    let future_db_cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: future_db_dir.clone(),
        ..AppConfig::default()
    })
    .expect("future_db_cfg");
    let db_err = recover_backup_in_data_dir(&future_db_cfg, make_opts(), &cancel)
        .await
        .expect_err("newer schema must not be replaced");
    assert!(
        matches!(
            db_err,
            EngineError::UnsupportedSchemaVersion {
                found,
                supported,
            } if found == future_version && supported == tdl_storage::LATEST_SCHEMA_VERSION
        ),
        "unexpected error: {db_err:?}"
    );
    assert!(find_quarantine_dirs(&future_db_dir).is_empty());
    assert_eq!(
        fs::read(&db_path).expect("read future db after"),
        before_db_bytes
    );
    assert!(!future_db_dir.join("tdln.sqlite-wal").exists());
    assert!(!future_db_dir.join("tdln.sqlite-shm").exists());

    // A crashed writer may have committed the version only to the WAL.
    // Recover must not overwrite the database or rebuild its missing index.
    let source = tmp.path().join("wal_source");
    let conn = rusqlite::Connection::open(&source).expect("create WAL source");
    conn.pragma_update(None, "user_version", tdl_storage::LATEST_SCHEMA_VERSION)
        .expect("supported version");
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .expect("enable WAL");
    conn.pragma_update(None, "user_version", future_version)
        .expect("commit newer version");
    let main = fs::read(&source).expect("read main file");
    let wal = fs::read(tmp.path().join("wal_source-wal")).expect("read WAL");
    drop(conn);
    let wal_path = future_db_dir.join("tdln.sqlite-wal");
    write_strict_file(&db_path, &main);
    write_strict_file(&wal_path, &wal);
    let err = recover_backup_in_data_dir(&future_db_cfg, make_opts(), &cancel)
        .await
        .expect_err("future schema in WAL");
    assert!(
        matches!(err, EngineError::UnsupportedSchemaVersion { found, .. } if found == future_version)
    );
    assert!(find_quarantine_dirs(&future_db_dir).is_empty());
    assert_eq!(fs::read(&db_path).expect("main file after"), main);
    assert_eq!(fs::read(&wal_path).expect("WAL after"), wal);
    assert!(!future_db_dir.join("tdln.sqlite-shm").exists());

    // 2. Newer vault KDF version (both full-length and short 9-byte header): --replace-corrupt
    // must fail with UnsupportedVaultVersion, leave vault.enc untouched, and never quarantine it.
    let future_vault_dir = tmp.path().join("future_vault");
    let vault_storage = StorageHandle::open(StorageOptions::in_data_dir(&future_vault_dir))
        .await
        .expect("open vault_storage");
    let vault_secrets = SecretStore::open(&future_vault_dir, SecretBackendMode::EncryptedFileOnly)
        .expect("open encrypted file vault");
    let future_vault_cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: future_vault_dir.clone(),
        ..AppConfig::default()
    })
    .expect("future_vault_cfg");

    let vault_path = future_vault_dir.join("vault.enc");
    let mut full_v99 = Vec::with_capacity(69);
    full_v99.extend_from_slice(b"TDLVLT01");
    full_v99.push(99);
    full_v99.extend_from_slice(&[0u8; 60]);
    for sample in [full_v99.as_slice(), &b"TDLVLT01\x63"[..]] {
        write_strict_file(&vault_path, sample);
        let err = tdl_engine::recover_backup(
            &future_vault_cfg,
            &vault_storage,
            &vault_secrets,
            make_opts(),
        )
        .await
        .expect_err("newer vault version must not be replaced");
        assert!(
            matches!(err, EngineError::UnsupportedVaultVersion { found: 99 }),
            "unexpected error for len={}: {err:?}",
            sample.len()
        );
        assert!(find_quarantine_dirs(&future_vault_dir).is_empty());
        assert_eq!(
            fs::read(&vault_path).expect("read future vault after"),
            sample
        );
    }

    vault_storage
        .shutdown()
        .await
        .expect("shutdown vault_storage");
}
