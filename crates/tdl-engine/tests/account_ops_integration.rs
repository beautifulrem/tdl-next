use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{
    AppConfig, AppProfile, DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, Namespace, ProxyConfig,
    account_data_prefix, create_local_key, encode_tdf_file, encrypt_local, tdesktop_file_key,
};
use tdl_engine::{
    BackupOptions, EngineConfig, EngineError, EngineEvent, EngineHandle, LoginStepOutcome,
    MigrateOptions, MigrateSource, NoticeLevel, QrStepOutcome, RecoverOptions,
    TdataAccountSelector, TdataImportOptions, UpdateOptions, UpdatePublicKey,
    extract_binary_from_zip, format_accounts_json, format_accounts_jsonl, format_accounts_table,
    format_doctor_json, format_doctor_table,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, MtprotoBackend, TdlSession};
use tdl_storage::{NamespaceRecord, SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{
    MockHttpsProxy, MockNtpServer, MockSocks5Proxy, MockTelegramCluster, MockUpdateServer,
};
use tempfile::tempdir;
use zeroize::Zeroizing;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

fn storage_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .join("tdl-storage/tests/fixtures")
}

async fn setup_engine_with_session(
    session: Arc<TdlSession>,
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = data_dir.clone();

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let cfg = EngineConfig::from_app_config(app_cfg).expect("engine cfg");
    let backend_cfg = BackendConfig {
        endpoint_override: Some((1, cluster.dc1_primary.addr)),
        test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
        test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
        ..cfg.to_backend_config()
    };

    let backend = Arc::new(
        GrammersBackend::connect(session, backend_cfg)
            .await
            .expect("connect backend"),
    );

    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

fn wrap_inner_le_padded(payload: &[u8]) -> Vec<u8> {
    let total = 4 + payload.len();
    let padded_len = (total + 15) & !15;
    let mut out = vec![0u8; padded_len];
    let inner_len = (padded_len - 4) as u32;
    out[0..4].copy_from_slice(&inner_len.to_le_bytes());
    out[4..4 + payload.len()].copy_from_slice(payload);
    out
}

fn write_array_be(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn write_synthetic_tdata(dir: &Path, passcode: &[u8], accounts: &[(u32, u64, i32, [u8; 256])]) {
    let salt = [0x42u8; LOCAL_ENCRYPT_SALT_SIZE];
    let passcode_key = create_local_key(passcode, &salt);
    let local_key = create_local_key(b"synthetic_local_master", &salt);

    let key_inner = wrap_inner_le_padded(local_key.as_slice());
    let key_encrypted = encrypt_local(&key_inner, &passcode_key).expect("encrypt key");

    let mut info_payload = Vec::new();
    info_payload.extend_from_slice(&(accounts.len() as u32).to_be_bytes());
    for (idx, _, _, _) in accounts {
        info_payload.extend_from_slice(&idx.to_be_bytes());
    }
    let info_inner = wrap_inner_le_padded(&info_payload);
    let info_encrypted = encrypt_local(&info_inner, &local_key).expect("encrypt info");

    let mut key_data_buf = Vec::new();
    write_array_be(&mut key_data_buf, &salt);
    write_array_be(&mut key_data_buf, &key_encrypted);
    write_array_be(&mut key_data_buf, &info_encrypted);
    fs::write(
        dir.join("key_datas"),
        encode_tdf_file(&key_data_buf, [1, 0, 0, 0]),
    )
    .expect("write key_datas");

    for (idx, user_id, main_dc, key) in accounts {
        let mut auth_body = Vec::new();
        auth_body.extend_from_slice(&DBI_MTP_AUTHORIZATION.to_be_bytes());
        auth_body.extend_from_slice(&0u32.to_be_bytes());
        auth_body.extend_from_slice(&u32::MAX.to_be_bytes());
        auth_body.extend_from_slice(&u32::MAX.to_be_bytes());
        auth_body.extend_from_slice(&user_id.to_be_bytes());
        auth_body.extend_from_slice(&(*main_dc as u32).to_be_bytes());
        auth_body.extend_from_slice(&1u32.to_be_bytes());
        auth_body.extend_from_slice(&(*main_dc as u32).to_be_bytes());
        auth_body.extend_from_slice(key);

        let auth_inner = wrap_inner_le_padded(&auth_body);
        let auth_encrypted = encrypt_local(&auth_inner, &local_key).expect("encrypt auth");
        let mut auth_file_payload = Vec::new();
        write_array_be(&mut auth_file_payload, &auth_encrypted);

        let file_key = tdesktop_file_key(&account_data_prefix(*idx));
        fs::write(
            dir.join(format!("{file_key}s")),
            encode_tdf_file(&auth_file_payload, [1, 0, 0, 0]),
        )
        .expect("write auth");

        // Also create <tdata>/<file_key>/ directory to test logout_desktop cleanup.
        fs::create_dir_all(dir.join(&file_key)).expect("mkdir account dir");
    }
}

#[tokio::test]
async fn auth_phone_code_migrate_2fa_srp_and_relogin_profile_overwrite() {
    let cluster = MockTelegramCluster::start().await;
    let secret_pwd = b"SuperSecret2FA!Pass";
    cluster
        .configure_auth(|cfg| {
            cfg.expected_phone_code = "54321".to_string();
            cfg.phone_migrate_dc = Some(2);
            cfg.require_2fa = true;
            cfg.srp_password = Some(secret_pwd.to_vec());
            cfg.srp_hint = Some("my-hint".to_string());
            cfg.enforce_auth_for_self = true;
            cfg.user_id = 11_001;
            cfg.username = Some("alice_old".to_string());
            cfg.first_name = Some("Alice".to_string());
            cfg.last_name = Some("Old".to_string());
        })
        .await;

    let session = cluster.build_unauthed_client_session();
    let (_tmp, engine, backend) = setup_engine_with_session(
        session,
        &cluster,
        AppConfig {
            app_profile: AppProfile::desktop(),
            ..AppConfig::default()
        },
    )
    .await;

    assert_eq!(engine.backend().home_dc(), 1);
    let token = engine
        .login_code_start("+15550001111")
        .await
        .expect("login_code_start with PHONE_MIGRATE_2");
    assert_eq!(
        engine.backend().home_dc(),
        2,
        "PHONE_MIGRATE_2 must update home_dc to 2"
    );

    // Wrong SMS code -> AuthError without leaking code
    let bad_code = engine
        .login_code_complete(&token, "99999")
        .await
        .expect_err("wrong SMS code");
    assert!(matches!(bad_code, EngineError::AuthError(_)));
    assert!(!bad_code.to_string().contains("99999"));

    // Correct SMS code -> PasswordRequired
    let step = engine
        .login_code_complete(&token, "54321")
        .await
        .expect("code complete");
    let LoginStepOutcome::PasswordRequired(challenge) = step else {
        panic!("expected PasswordRequired");
    };
    assert_eq!(challenge.hint.as_deref(), Some("my-hint"));

    // Wrong 2FA password -> InvalidPassword with zero leaked secrets
    let wrong_pwd = b"WrongPasswordXYZ";
    let bad_pwd_err = engine
        .login_password(&challenge, wrong_pwd)
        .await
        .expect_err("wrong password");
    assert!(
        matches!(bad_pwd_err, EngineError::InvalidPassword { ref hint } if hint.as_deref() == Some("my-hint")),
        "expected InvalidPassword, got {bad_pwd_err:?}"
    );
    let err_msg = bad_pwd_err.to_string();
    assert!(!err_msg.contains("WrongPasswordXYZ"));
    assert!(!err_msg.contains("SuperSecret2FA"));

    // Correct 2FA password -> persisted session & profile
    let info = engine
        .login_password(&challenge, secret_pwd)
        .await
        .expect("login_password succeeds");
    assert_eq!(info.user_id, 11_001);
    assert_eq!(info.username.as_deref(), Some("alice_old"));
    assert_eq!(info.home_dc, 2);

    let ns_rec = engine
        .storage()
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("namespace exists");
    assert_eq!(ns_rec.api_id, Some(2040));
    assert_eq!(ns_rec.user_id, Some(11_001));
    assert_eq!(ns_rec.username.as_deref(), Some("alice_old"));
    assert_eq!(ns_rec.home_dc, 2);

    let (rehydrated, creds) = engine
        .storage()
        .load_session_rehydrated(engine.secrets(), &Namespace::default())
        .await
        .expect("rehydrate")
        .expect("session stored");
    assert_eq!(rehydrated.home_dc, 2);
    assert_eq!(creds.user_id, Some(11_001));
    assert_eq!(creds.app_id, 2040);

    // Re-login on same namespace with a DIFFERENT user overwrites user_id & profile cleanly!
    cluster
        .configure_auth(|cfg| {
            cfg.phone_migrate_dc = None;
            cfg.require_2fa = false;
            cfg.user_id = 22_002;
            cfg.username = Some("bob_new".to_string());
            cfg.first_name = Some("Bob".to_string());
            cfg.last_name = None;
        })
        .await;
    let tok2 = engine
        .login_code_start("+15550002222")
        .await
        .expect("relogin code start");
    let step2 = engine
        .login_code_complete(&tok2, "54321")
        .await
        .expect("relogin code complete");
    let LoginStepOutcome::Success(info2) = step2 else {
        panic!("expected immediate Success");
    };
    assert_eq!(info2.user_id, 22_002);
    assert_eq!(info2.username.as_deref(), Some("bob_new"));

    let ns_rec2 = engine
        .storage()
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("namespace exists");
    assert_eq!(ns_rec2.user_id, Some(22_002));
    assert_eq!(ns_rec2.username.as_deref(), Some("bob_new"));
    assert_eq!(ns_rec2.last_name, None);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn auth_qr_poll_migrate_to_and_2fa() {
    let cluster = MockTelegramCluster::start().await;
    let qr_pwd = b"qr-2fa-secret";
    cluster
        .configure_auth(|cfg| {
            cfg.qr_polls_before_success = 1;
            cfg.qr_migrate_dc = Some(2);
            cfg.qr_requires_2fa = true;
            cfg.srp_password = Some(qr_pwd.to_vec());
            cfg.srp_hint = Some("qr-hint".to_string());
            cfg.enforce_auth_for_self = true;
            cfg.user_id = 33_003;
            cfg.username = Some("qr_user".to_string());
        })
        .await;

    let session = cluster.build_unauthed_client_session();
    let (_tmp, engine, backend) =
        setup_engine_with_session(session, &cluster, AppConfig::default()).await;

    // Poll 1 -> QR Token URL
    let step1 = engine.login_qr_start(&[]).await.expect("qr start");
    let QrStepOutcome::Token { login_url, .. } = step1 else {
        panic!("expected QrStepOutcome::Token");
    };
    assert!(login_url.starts_with("tg://login?token="));

    // Poll 2 -> MigrateTo(DC 2) -> ImportLoginToken -> SESSION_PASSWORD_NEEDED -> PasswordRequired
    let step2 = engine.login_qr_step(&[]).await.expect("qr step");
    let QrStepOutcome::PasswordRequired(challenge) = step2 else {
        panic!("expected PasswordRequired after MigrateTo");
    };
    assert_eq!(engine.backend().home_dc(), 2);
    assert_eq!(challenge.hint.as_deref(), Some("qr-hint"));

    let info = engine
        .login_password(&challenge, qr_pwd)
        .await
        .expect("qr 2fa password");
    assert_eq!(info.user_id, 33_003);
    assert_eq!(info.username.as_deref(), Some("qr_user"));
    assert_eq!(info.home_dc, 2);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn auth_tdata_passcode_multi_account_symlink_rejection_and_logout() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    // Seed an existing stale profile in default namespace to prove import_tdata clears stale username!
    engine
        .storage()
        .upsert_namespace_profile(NamespaceRecord {
            namespace: Namespace::default(),
            app_kind: "builtin".to_string(),
            api_id: Some(15_055_931),
            home_dc: 1,
            user_id: Some(999),
            username: Some("stale_user".to_string()),
            first_name: Some("Stale".to_string()),
            last_name: Some("Name".to_string()),
            is_bot: true,
            secret_ref: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .expect("seed stale");

    let td_tmp = tempdir().expect("tempdir");
    let tdata_dir = td_tmp.path().join("tdata");
    fs::create_dir_all(&tdata_dir).expect("mkdir tdata");

    let key0 = [0x12u8; 256];
    let key1 = [0x34u8; 256];
    write_synthetic_tdata(
        &tdata_dir,
        b"desk-pass",
        &[(0, 100_001, 2, key0), (1, 200_002, 4, key1)],
    );

    // Inspect multi-account tdata without exposing keys
    let inspection =
        EngineHandle::inspect_tdata(Some(td_tmp.path()), b"desk-pass").expect("inspect tdata");
    assert_eq!(inspection.accounts.len(), 2);
    assert_eq!(inspection.accounts[1].user_id, 200_002);

    // Ambiguous import without selector must fail cleanly
    let ambig = engine
        .import_tdata(TdataImportOptions {
            desktop_path: Some(tdata_dir.clone()),
            passcode: Zeroizing::new("desk-pass".to_string()),
            ..Default::default()
        })
        .await
        .expect_err("multiple accounts without selector");
    assert!(matches!(ambig, EngineError::InvalidInput(_)));

    // Symlink rejection on key_data0 / <file_key>0 even if key_datas exists
    #[cfg(unix)]
    {
        let outside = td_tmp.path().join("outside_secret");
        fs::write(&outside, b"secret").expect("write outside");
        let fk0 = tdesktop_file_key(&account_data_prefix(0));
        let sym_fk = tdata_dir.join(format!("{fk0}0"));
        std::os::unix::fs::symlink(&outside, &sym_fk).expect("symlink");

        let sym_err = EngineHandle::inspect_tdata(Some(&tdata_dir), b"desk-pass")
            .expect_err("must reject symlink inside tdata");
        assert!(matches!(sym_err, EngineError::UnsafePath(_)));
        fs::remove_file(&sym_fk).expect("rm symlink");
    }

    // Import account index 1 with logout_desktop = true
    let fk1 = tdesktop_file_key(&account_data_prefix(1));
    assert!(tdata_dir.join(format!("{fk1}s")).exists());
    assert!(tdata_dir.join(&fk1).exists());

    let imported = engine
        .import_tdata_account(
            &tdata_dir,
            b"desk-pass",
            TdataAccountSelector::ByIndex(1),
            true,
        )
        .await
        .expect("import account 1");
    assert_eq!(imported.session.user_id, 200_002);
    assert_eq!(imported.session.home_dc, 4);
    assert!(imported.desktop_logged_out);
    assert!(!tdata_dir.join(format!("{fk1}s")).exists());
    assert!(!tdata_dir.join(&fk1).exists());

    // Verify stale profile cleared and DC4 key persisted
    let ns_rec = engine
        .storage()
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("exists");
    assert_eq!(ns_rec.user_id, Some(200_002));
    assert_eq!(ns_rec.username, None);
    assert_eq!(ns_rec.first_name, None);
    assert!(!ns_rec.is_bot);

    let (snap, creds) = engine
        .storage()
        .load_session_rehydrated(engine.secrets(), &Namespace::default())
        .await
        .expect("rehydrate")
        .expect("present");
    assert_eq!(snap.home_dc, 4);
    assert_eq!(creds.dc_auth_keys.get(&4).expect("dc4 key").as_ref(), &key1);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn account_list_namespaces_and_logout_isolation_and_unreachable_graceful() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.enforce_auth_for_self = true;
            cfg.user_id = 42_001;
            cfg.username = Some("active_ns".to_string());
        })
        .await;

    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    // Empty initially
    let empty_list = engine.list_accounts().await.expect("list empty");
    assert!(empty_list.is_empty());
    assert_eq!(format_accounts_json(&empty_list).expect("json"), "[]");

    // Persist active namespace ("default") + secondary namespace ("work") + secretless placeholder ("ghost")
    let snap = engine.backend().snapshot_session().await.expect("snap");
    let default_ns = Namespace::default();
    let work_ns = Namespace::new("work").expect("work ns");
    let ghost_ns = Namespace::new("ghost").expect("ghost ns");
    let profile = AppProfile::desktop();

    engine
        .storage()
        .save_session_split_with_proxy(
            engine.secrets(),
            &default_ns,
            &profile,
            (Some(42_001), None),
            &snap,
            1000,
        )
        .await
        .expect("save default");
    engine
        .storage()
        .upsert_namespace_profile(NamespaceRecord {
            namespace: default_ns.clone(),
            app_kind: "desktop".to_string(),
            api_id: Some(2040),
            home_dc: 1,
            user_id: Some(42_001),
            username: Some("active_ns".to_string()),
            first_name: Some("Active".to_string()),
            last_name: None,
            is_bot: false,
            secret_ref: Some(engine.secrets().secret_ref_for(&default_ns)),
            created_at_ms: 1000,
            updated_at_ms: 1000,
        })
        .await
        .expect("upsert default");

    engine
        .storage()
        .save_session_split_with_proxy(
            engine.secrets(),
            &work_ns,
            &profile,
            (Some(99_009), None),
            &snap,
            2000,
        )
        .await
        .expect("save work");
    engine
        .storage()
        .ensure_namespace(&ghost_ns, "desktop", Some(2040), 1, 3000)
        .await
        .expect("seed ghost");

    let list = engine.list_accounts().await.expect("list");
    assert_eq!(list.len(), 2, "secretless ghost must be excluded");
    assert_eq!(list[0].namespace, default_ns);
    assert_eq!(list[1].namespace, work_ns);
    assert!(format_accounts_table(&list).contains("active_ns"));
    assert_eq!(
        format_accounts_jsonl(&list).expect("jsonl").lines().count(),
        2
    );

    // Logout non-active namespace ("work"): does NOT revoke active backend session
    let out_work = engine.logout(Some(&work_ns)).await.expect("logout work");
    assert!(!out_work.remote_logged_out);
    assert!(out_work.local_purged);
    assert!(
        engine
            .backend()
            .get_self_user()
            .await
            .expect("self ok")
            .is_some()
    );
    assert_eq!(engine.list_accounts().await.expect("list").len(), 1);

    // Logout missing namespace -> NotFound
    let missing_err = engine
        .logout(Some(&Namespace::new("nope").expect("ns")))
        .await
        .expect_err("missing ns");
    assert!(matches!(missing_err, EngineError::NotFound(_)));

    // Logout active namespace ("default"): calls auth.logOut -> revokes key on mock server & purges local
    let out_def = engine.logout(None).await.expect("logout default");
    assert!(out_def.remote_logged_out);
    assert!(out_def.local_purged);
    assert!(engine.list_accounts().await.expect("list").is_empty());
    let self_after = engine.backend().get_self_user().await;
    assert!(
        self_after.is_err(),
        "AUTH_KEY_UNREGISTERED expected after auth.logOut, got {self_after:?}"
    );

    // Re-save default, shut down backend so remote log_out fails/unreachable -> logout still succeeds gracefully + emits LogNotice(Warn)!
    engine
        .storage()
        .save_session_split_with_proxy(
            engine.secrets(),
            &default_ns,
            &profile,
            (Some(42_001), None),
            &snap,
            4000,
        )
        .await
        .expect("resave default");
    let mut rx = engine.subscribe();
    backend.shutdown().await;
    drop(cluster);

    let out_offline = engine
        .logout(None)
        .await
        .expect("logout must succeed locally when remote unreachable");
    assert!(!out_offline.remote_logged_out);
    assert!(out_offline.local_purged);
    assert!(engine.list_accounts().await.expect("list").is_empty());

    let mut saw_warn = false;
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            ..
        } = ev
        {
            saw_warn = true;
        }
    }
    assert!(
        saw_warn,
        "expected LogNotice(Warn) when remote logOut failed"
    );

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn migrate_backup_recover_and_startup_auto_import_idempotent() {
    let cluster = MockTelegramCluster::start().await;
    let fix = storage_fixtures_dir();
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    // 1. Place legacy_data.kv into data_dir/data.kv and run auto_import_legacy_on_startup twice
    let data_kv = engine.config().app.data_dir.join("data.kv");
    fs::copy(fix.join("legacy_data.kv"), &data_kv).expect("copy data.kv");

    let first_auto = engine
        .auto_import_legacy_on_startup()
        .await
        .expect("auto import 1")
        .expect("imported report");
    assert_eq!(first_auto.sessions_imported, 1);
    assert!(
        first_auto
            .namespaces_imported
            .contains(&Namespace::default())
    );

    // Second startup auto-import is idempotent (Ok(None)), even after logout!
    engine.logout(None).await.expect("logout default");
    let second_auto = engine
        .auto_import_legacy_on_startup()
        .await
        .expect("auto import 2");
    assert!(
        second_auto.is_none(),
        "auto_import_legacy_on_startup must not re-import after marker set"
    );

    // 2. Explicit migrate_legacy from FileKv
    let file_rep = engine
        .migrate_legacy(MigrateOptions {
            source: Some(MigrateSource::FileKv(fix.join("file_kv.json"))),
            ..Default::default()
        })
        .await
        .expect("migrate file_kv");
    assert!(file_rep.extras_imported > 0);

    // 3. Encrypted backup + recover (wrong passphrase rejected, right passphrase restores)
    let enc_bak = tmp.path().join("archive.backup.tdl.enc");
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
        let target = tmp.path().join("real_target.tdl");
        fs::write(&target, b"x").expect("write");
        let sym_bak = tmp.path().join("sym.backup.tdl");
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

    // Purge then recover with right passphrase
    for acc in engine.list_accounts().await.expect("list") {
        let _ = engine.logout(Some(&acc.namespace)).await;
    }
    let rec_rep = engine
        .recover(RecoverOptions {
            file: enc_bak,
            passphrase: Some(Zeroizing::new("bak-pass-123".to_string())),
            max_uncompressed_bytes: None,
        })
        .await
        .expect("recover encrypted backup");
    assert!(!rec_rep.namespaces_imported.is_empty());

    // 4. Verify bare relative dst backup in an isolated CWD subprocess (no parent() ENOENT!)
    let rel_tmp = tempdir().expect("rel tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let status = Command::new(exe)
        .args([
            "--exact",
            "backup_bare_relative_child_worker",
            "--nocapture",
        ])
        .current_dir(rel_tmp.path())
        .env("TDL_BACKUP_REL_CHILD", "1")
        .status()
        .expect("spawn relative backup worker");
    assert!(status.success(), "bare relative backup child failed");
    assert!(rel_tmp.path().join("bare_rel.backup.tdl").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn backup_bare_relative_child_worker() {
    if std::env::var("TDL_BACKUP_REL_CHILD").is_err() {
        return;
    }
    let cwd = std::env::current_dir().expect("cwd");
    let data_dir = cwd.join("state");
    let cluster = MockTelegramCluster::start().await;
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir,
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open");

    let sum = engine
        .backup(BackupOptions {
            dst: Some(PathBuf::from("bare_rel.backup.tdl")),
            ..Default::default()
        })
        .await
        .expect("bare relative backup succeeds");
    assert_eq!(sum.output_path, cwd.join("bare_rel.backup.tdl"));
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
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
    let json = format_doctor_json(&report).expect("doctor json");
    for output in [&table, &json] {
        assert!(!output.contains('\x1b'), "no ANSI escapes in doctor output");
        assert!(!output.contains("proxypass_TOP_SECRET"));
        assert!(!output.contains("proxyuser_secret"));
        assert!(!output.contains("021d433426cbb920eeb95164498fe3d3"));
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

#[tokio::test]
async fn update_check_falls_back_to_newest_prerelease_when_latest_404s() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let http_srv = MockUpdateServer::start(false).await;
    http_srv.set_tag("v0.2.0-rc.1").await;
    http_srv
        .configure_faults(|f| f.prerelease_only = true)
        .await;

    // No stable release: `/releases/latest` 404s, so the list is used; the `v99.0.0` draft is ignored.
    let check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update falls back to pre-release list");
    assert!(check.update_available);
    assert_eq!(check.latest_version, "v0.2.0-rc.1");
    let paths = http_srv.requested_paths().await;
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases/latest".to_string()));
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases".to_string()));

    // An explicit `--version` that 404s must NOT silently fall back to another release.
    let missing_tag = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("v0.3.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("missing explicit tag must fail");
    assert!(matches!(missing_tag, EngineError::NotFound(_)));

    // No releases at all: still a clean NotFound.
    http_srv.configure_faults(|f| f.return_404 = true).await;
    let none = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("no releases must fail");
    assert!(matches!(none, EngineError::NotFound(_)));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn update_check_and_apply_with_ed25519_tls_proxy_and_faults() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let http_srv = MockUpdateServer::start(false).await;
    let payload_v9 = b"#!/bin/sh\necho upgraded-v9.9.9\n".to_vec();
    http_srv.set_binary_payload(payload_v9.clone()).await;

    // 1. check_update targets beautifulrem/tdl-next, validates tags, and NEVER leaks GITHUB_TOKEN to TDL_UPDATE_BASE_URL
    let check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                github_token: Some("ghp_must_not_leak".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update latest");
    assert!(check.update_available);
    assert_eq!(check.latest_version, "v9.9.9");
    assert!(!http_srv.saw_authorization_header(), "GITHUB_TOKEN leaked!");
    let paths = http_srv.requested_paths().await;
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases/latest".to_string()));

    let tag_check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("v9.9.9".to_string()),
                current_version: Some("v9.9.9".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update tag");
    assert!(!tag_check.update_available);
    assert!(
        http_srv
            .requested_paths()
            .await
            .contains(&"/repos/beautifulrem/tdl-next/releases/tags/v9.9.9".to_string())
    );

    let bad_tag = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("../evil".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("path injection tag must fail");
    assert!(matches!(bad_tag, EngineError::InvalidInput(_)));

    // 2. apply_update succeeds on SHA-256 alone when neither key nor signature asset is configured
    let exe_tmp = tempdir().expect("exe tmp");
    let exe_dir = exe_tmp.path().join("bin");
    fs::create_dir_all(&exe_dir).expect("mkdir bin");
    let exe_path = exe_dir.join("tdl");
    let original_bytes = b"original-tdl-binary".to_vec();
    fs::write(&exe_path, &original_bytes).expect("write exe");

    let apply_sha_only = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("apply sha256 only");
    assert!(apply_sha_only.updated);
    assert!(!apply_sha_only.signature_verified);
    assert_eq!(fs::read(&exe_path).expect("read"), payload_v9);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&exe_path).expect("meta").permissions().mode() & 0o777,
            0o755
        );
    }

    // 3. Ed25519 signature verification (.sig & .asc, Raw32/Base64/SpkiPem) + fail-closed faults
    fs::write(&exe_path, &original_bytes).expect("reset exe");
    // 3a. Fail closed when signing_public_key is set but release has no signature asset
    let missing_sig = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::Raw32(http_srv.public_key_bytes())),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("missing sig must fail closed");
    assert!(matches!(missing_sig, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    // 3b. Enable signature + tamper signature -> fails closed
    http_srv
        .configure_faults(|f| {
            f.include_signature = true;
            f.tamper_signature = true;
        })
        .await;
    let bad_sig = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::Base64(http_srv.public_key_b64())),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("tampered sig must fail");
    assert!(matches!(bad_sig, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    // 3c. Valid .asc armored signature + SPKI PEM key -> succeeds!
    http_srv
        .configure_faults(|f| {
            f.tamper_signature = false;
            f.use_asc_only = true;
        })
        .await;
    let ok_asc = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::SpkiPem(http_srv.public_key_pem())),
                require_signature: true,
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("valid .asc + SPKI PEM");
    assert!(ok_asc.updated);
    assert!(ok_asc.signature_verified);
    assert_eq!(fs::read(&exe_path).expect("updated"), payload_v9);

    // 4. Tampered archive, tampered checksum, 404, traversal, symlink, unwritable dir, /Cellar/
    fs::write(&exe_path, &original_bytes).expect("reset exe");
    http_srv
        .configure_faults(|f| {
            f.include_signature = false;
            f.use_asc_only = false;
            f.tamper_archive = true;
        })
        .await;
    let err_archive = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("tampered archive");
    assert!(matches!(err_archive, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    http_srv
        .configure_faults(|f| {
            f.tamper_archive = false;
            f.traversal_entry_name = Some("../evil".to_string());
        })
        .await;
    let err_trav = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("traversal entry must fail");
    assert!(matches!(err_trav, EngineError::UnsafePath(_)));

    http_srv
        .configure_faults(|f| {
            f.traversal_entry_name = None;
            f.symlink_entry = true;
        })
        .await;
    let err_sym = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("symlink entry must fail");
    assert!(matches!(err_sym, EngineError::UnsafePath(_)));

    http_srv
        .configure_faults(|f| {
            f.symlink_entry = false;
            f.return_404 = true;
        })
        .await;
    let err_404 = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("404 must fail");
    assert!(matches!(err_404, EngineError::NotFound(_)));
    http_srv.configure_faults(|f| f.return_404 = false).await;

    // Homebrew /Cellar/ guard
    let cellar_exe = exe_tmp.path().join("Cellar/tdl/0.1.0/bin/tdl");
    fs::create_dir_all(cellar_exe.parent().expect("parent")).expect("mkdir cellar");
    fs::write(&cellar_exe, b"brew").expect("write cellar");
    let err_cellar = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(cellar_exe),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("Cellar path rejected");
    assert!(matches!(err_cellar, EngineError::PermissionDenied(_)));

    // Unwritable directory (0o555) -> PermissionDenied without root check
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_dir = exe_tmp.path().join("ro_bin");
        fs::create_dir_all(&ro_dir).expect("mkdir ro");
        let ro_exe = ro_dir.join("tdl");
        fs::write(&ro_exe, &original_bytes).expect("write ro_exe");
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
        let err_ro = engine
            .apply_update(
                UpdateOptions {
                    base_url: Some(http_srv.base_url().to_string()),
                    current_version: Some("v0.1.0".to_string()),
                    target_executable: Some(ro_exe),
                    ..Default::default()
                },
                &engine.cancel_token(),
            )
            .await;
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).expect("restore perms");
        assert!(
            matches!(err_ro, Err(EngineError::PermissionDenied(_))),
            "expected PermissionDenied on 0o555 dir, got {err_ro:?}"
        );
    }

    // 5. Strict TLS HTTPS MockUpdateServer + TDL_PROXY_CA + MockHttpsProxy + MockSocks5Proxy
    let https_srv = MockUpdateServer::start(true).await;
    https_srv.set_binary_payload(payload_v9.clone()).await;

    // 5a. Strict TLS rejects self-signed HTTPS server when CA is NOT trusted
    let tls_reject = engine
        .check_update(
            UpdateOptions {
                base_url: Some(https_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(tls_reject, Err(EngineError::Protocol(_))),
        "strict TLS must reject untrusted self-signed cert: {tls_reject:?}"
    );

    // 5b. With custom CA PEM + MockHttpsProxy -> succeeds!
    let https_proxy = MockHttpsProxy::start().await;
    let combined_ca_path = exe_tmp.path().join("combined_ca.pem");
    let mut combined_pem = https_srv.ca_cert_pem().expect("srv ca").to_vec();
    combined_pem.extend_from_slice(https_proxy.ca_cert_pem());
    fs::write(&combined_ca_path, &combined_pem).expect("write combined CA");

    let proxy_tmp = tempdir().expect("proxy tmp");
    let proxy_data_dir = proxy_tmp.path().join("state");
    let proxy_storage = StorageHandle::open(StorageOptions::in_data_dir(&proxy_data_dir))
        .await
        .expect("storage");
    let proxy_secrets =
        SecretStore::open(&proxy_data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let mut proxy_app = AppConfig {
        data_dir: proxy_data_dir,
        custom_ca_pem_path: Some(combined_ca_path.clone()),
        proxy: ProxyConfig::HttpConnect {
            host: "127.0.0.1".to_string(),
            port: https_proxy.addr().port(),
            username: None,
            password: None,
            tls: true,
            tls_verify: true,
            custom_ca_pem: Some(combined_pem.clone()),
        },
        ..AppConfig::default()
    };
    proxy_app.sync_proxy_ca().expect("sync ca");
    let proxy_cfg = EngineConfig::from_app_config(proxy_app).expect("proxy cfg");
    let proxy_engine = EngineHandle::open(
        proxy_cfg,
        proxy_storage,
        proxy_secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("proxy engine");

    fs::write(&exe_path, &original_bytes).expect("reset exe");
    let via_https_proxy = proxy_engine
        .apply_update(
            UpdateOptions {
                base_url: Some(https_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &proxy_engine.cancel_token(),
        )
        .await
        .expect("apply_update via HTTPS proxy + custom CA");
    assert!(via_https_proxy.updated);
    assert!(https_proxy.tunneled_connections() >= 1);
    assert_eq!(fs::read(&exe_path).expect("updated"), payload_v9);
    proxy_engine
        .shutdown()
        .await
        .expect("shutdown proxy engine");

    // 5c. Also test via MockSocks5Proxy!
    let socks_proxy = MockSocks5Proxy::start(None).await;
    let socks_tmp = tempdir().expect("socks tmp");
    let socks_data_dir = socks_tmp.path().join("state");
    let socks_storage = StorageHandle::open(StorageOptions::in_data_dir(&socks_data_dir))
        .await
        .expect("storage");
    let socks_secrets =
        SecretStore::open(&socks_data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let socks_app = AppConfig {
        data_dir: socks_data_dir,
        proxy: ProxyConfig::Socks5 {
            host: "127.0.0.1".to_string(),
            port: socks_proxy.addr().port(),
            username: None,
            password: None,
            remote_dns: true,
        },
        ..AppConfig::default()
    };
    let socks_cfg = EngineConfig::from_app_config(socks_app).expect("socks cfg");
    let socks_engine = EngineHandle::open(
        socks_cfg,
        socks_storage,
        socks_secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("socks engine");

    let via_socks = socks_engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &socks_engine.cancel_token(),
        )
        .await
        .expect("check_update via SOCKS5 proxy");
    assert!(via_socks.update_available);
    assert!(socks_proxy.tunneled_connections() >= 1);
    socks_engine
        .shutdown()
        .await
        .expect("shutdown socks engine");

    // 6. Direct zip extraction safety verification (valid, traversal, symlink)
    let zip_tmp = tempdir().expect("zip tmp");
    let good_zip_path = zip_tmp.path().join("good.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&good_zip_path).expect("create"));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("tdl.exe", opts).expect("start");
        zw.write_all(b"windows-pe-payload").expect("write");
        zw.finish().expect("finish");
    }
    let mut out_zip_bin = tempfile::NamedTempFile::new_in(zip_tmp.path()).expect("tmp");
    extract_binary_from_zip(
        &fs::File::open(&good_zip_path).expect("open"),
        "tdl.exe",
        out_zip_bin.as_file_mut(),
    )
    .expect("extract good zip");
    assert_eq!(
        fs::read(out_zip_bin.path()).expect("read"),
        b"windows-pe-payload"
    );

    let sym_zip_path = zip_tmp.path().join("sym.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&sym_zip_path).expect("create"));
        let opts = SimpleFileOptions::default();
        zw.add_symlink("evil_sym", "/etc/passwd", opts)
            .expect("add symlink");
        zw.start_file("tdl.exe", opts).expect("start");
        zw.write_all(b"x").expect("write");
        zw.finish().expect("finish");
    }
    let mut dummy_out = tempfile::NamedTempFile::new_in(zip_tmp.path()).expect("tmp");
    let zip_sym_err = extract_binary_from_zip(
        &fs::File::open(&sym_zip_path).expect("open"),
        "tdl.exe",
        dummy_out.as_file_mut(),
    )
    .expect_err("zip symlink rejected");
    assert!(matches!(zip_sym_err, EngineError::UnsafePath(_)));

    let trav_zip_path = zip_tmp.path().join("trav.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&trav_zip_path).expect("create"));
        let opts = SimpleFileOptions::default();
        zw.start_file("../evil.exe", opts).expect("start");
        zw.write_all(b"x").expect("write");
        zw.finish().expect("finish");
    }
    let zip_trav_err = extract_binary_from_zip(
        &fs::File::open(&trav_zip_path).expect("open"),
        "tdl.exe",
        dummy_out.as_file_mut(),
    )
    .expect_err("zip traversal rejected");
    assert!(matches!(zip_trav_err, EngineError::UnsafePath(_)));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
