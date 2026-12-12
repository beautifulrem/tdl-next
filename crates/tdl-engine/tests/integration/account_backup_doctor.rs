#[cfg(unix)]
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, Namespace, ProxyConfig};
use tdl_engine::{
    BackupOptions, EngineConfig, EngineError, EngineHandle, QrStepOutcome, RecoverOptions,
    format_doctor_table,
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

    // 1. Seed a stored namespace session + credentials via QR login so backup/recover has real state.
    let step1 = engine.login_qr_step(&[]).await.expect("qr start");
    assert!(matches!(step1, QrStepOutcome::Token { .. }));
    let step2 = engine.login_qr_step(&[]).await.expect("qr step");
    assert!(matches!(step2, QrStepOutcome::Success(_)));
    assert!(!engine.list_accounts().await.expect("list").is_empty());

    // 2. Encrypted backup + recover (wrong passphrase rejected, right passphrase restores)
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

    // Wrong passphrase fails
    let bad_rec = engine
        .recover(RecoverOptions {
            file: enc_bak.clone(),
            passphrase: Some(Zeroizing::new("wrong-pass".to_string())),
            max_uncompressed_bytes: None,
        })
        .await
        .expect_err("wrong passphrase");
    assert!(matches!(bad_rec, EngineError::Storage(_)));

    let lock = tdl_storage::open_secure_rw(
        &engine
            .storage()
            .db_path()
            .with_file_name("tdln.transfer.lock"),
    )
    .expect("transfer lock");
    lock.lock_shared().expect("simulate active transfer");
    let busy = engine
        .recover(RecoverOptions {
            file: enc_bak.clone(),
            passphrase: Some(Zeroizing::new("bak-pass-123".to_string())),
            max_uncompressed_bytes: None,
        })
        .await
        .expect_err("recovery must not replace an active transfer's account");
    assert!(matches!(busy, EngineError::InvalidInput(msg) if msg.contains("transfer")));
    lock.unlock().expect("release transfer lock");

    // Purge then recover with right passphrase
    for acc in engine.list_accounts().await.expect("list") {
        let _ = engine.logout(Some(&acc.namespace)).await;
    }
    assert!(engine.list_accounts().await.expect("list empty").is_empty());

    let rec_rep = engine
        .recover(RecoverOptions {
            file: enc_bak,
            passphrase: Some(Zeroizing::new("bak-pass-123".to_string())),
            max_uncompressed_bytes: None,
        })
        .await
        .expect("recover encrypted backup");
    assert_eq!(rec_rep.namespaces_imported, vec![Namespace::default()]);
    assert_eq!(rec_rep.sessions_imported, 1);
    assert_eq!(
        engine.list_accounts().await.expect("list restored").len(),
        1
    );

    // 3. Verify bare relative dst backup in an isolated CWD subprocess (no parent() ENOENT!)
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

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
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
async fn doctor_diagnostics_redacts_secrets_and_ntp_sync_works() {
    let cluster = MockTelegramCluster::start().await;
    let ntp = MockNtpServer::start(4_200).await;

    // 1. EngineHandle::open with unreachable NTP fails fast without hanging
    {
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

    // 2. EngineHandle::open with reachable MockNtpServer syncs offset & doctor redacts all secrets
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
