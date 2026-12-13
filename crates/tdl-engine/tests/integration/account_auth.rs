use std::fs;
use std::path::Path;
use std::sync::Arc;

use tdl_core::{
    AppConfig, AppProfile, DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, Namespace,
    account_data_prefix, create_local_key, encode_tdf_file, encrypt_local, tdesktop_file_key,
};
use tdl_engine::{
    EngineConfig, EngineError, EngineEvent, LoginStepOutcome, NoticeLevel, QrStepOutcome,
    TdataImportOptions, format_accounts_json, format_accounts_jsonl, format_accounts_table,
};
use tdl_protocol::MtprotoBackend;
use tdl_storage::NamespaceRecord;
use tdl_testkit::{InMemBackend, MockTelegramCluster};
use tempfile::tempdir;
use zeroize::Zeroizing;

use crate::common::{open_engine, setup_engine_with_session};

fn wrap_inner_le_padded(payload: &[u8]) -> Vec<u8> {
    let total = 4 + payload.len();
    let padded_len = (total + 15) & !15;
    let mut out = vec![0u8; padded_len];
    let inner_len = padded_len as u32;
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
async fn login_completion_cannot_overwrite_an_account_saved_after_code_request() {
    check_account_saved_after_code_request(Some(2002)).await;
}

#[tokio::test]
async fn login_completion_cannot_overwrite_a_restored_session_without_user_id() {
    check_account_saved_after_code_request(None).await;
}

async fn check_account_saved_after_code_request(owner: Option<i64>) {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.expected_phone_code = "12345".into();
            cfg.user_id = 1001;
        })
        .await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;
    let token = engine
        .login_code_start("+15550001001")
        .await
        .expect("request code");
    let ns = Namespace::default();
    let other = cluster.build_client_session();
    let snapshot = other.export_snapshot();
    engine
        .storage()
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &AppProfile::desktop(),
            (owner, None),
            &snapshot,
            100,
        )
        .await
        .expect("other login completed");
    let prior = engine
        .secrets()
        .load_account(&ns)
        .expect("saved credentials");
    assert!(prior.has_home_dc_key(snapshot.home_dc));
    let result = engine.login_code_complete(&token, "12345").await;
    assert!(
        matches!(&result, Err(EngineError::InvalidInput(msg)) if msg.contains("already signed in")),
        "{result:?}"
    );
    let record = engine
        .storage()
        .get_namespace(&ns)
        .await
        .expect("profile")
        .expect("present");
    assert_eq!(record.user_id, owner);
    let credentials = engine
        .secrets()
        .load_account(&ns)
        .expect("preserved credentials");
    assert_eq!(credentials, prior);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn auth_phone_code_migrate_2fa_srp_and_relogin_guard() {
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

    // Re-login attempts on the already-authenticated namespace are rejected before any RPC.
    cluster.clear_audit_log().await;
    let err = engine
        .login_code_start("+15550002222")
        .await
        .expect_err("relogin code start must be rejected");
    assert!(matches!(err, EngineError::InvalidInput(_)));
    assert!(err.to_string().contains("already signed in"));
    let qr_err = engine
        .login_qr_step(&[])
        .await
        .expect_err("QR relogin must be rejected");
    assert!(matches!(qr_err, EngineError::InvalidInput(_)));
    let audit = cluster.audit_log().await;
    assert!(
        !audit
            .iter()
            .any(|e| e.rpc_name == "auth.sendCode" || e.rpc_name == "auth.exportLoginToken"),
        "guarded login attempts must not send login RPCs: {audit:?}"
    );

    let ns_rec2 = engine
        .storage()
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("namespace exists");
    assert_eq!(ns_rec2.user_id, Some(11_001));
    assert_eq!(ns_rec2.username.as_deref(), Some("alice_old"));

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
    let step1 = engine.login_qr_step(&[]).await.expect("qr start");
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
            user_id: None,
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
        tdl_engine::inspect_tdata(Some(td_tmp.path()), b"desk-pass").expect("inspect tdata");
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

        let sym_err = tdl_engine::inspect_tdata(Some(&tdata_dir), b"desk-pass")
            .expect_err("must reject symlink inside tdata");
        assert!(matches!(sym_err, EngineError::UnsafePath(_)));
        fs::remove_file(&sym_fk).expect("rm symlink");
    }

    // Import account index 1 with logout_desktop = true
    let fk1 = tdesktop_file_key(&account_data_prefix(1));
    assert!(tdata_dir.join(format!("{fk1}s")).exists());
    assert!(tdata_dir.join(&fk1).exists());

    let imported = engine
        .import_inspected_tdata(
            tdl_engine::TdataImportOptions {
                // F2 may have resolved the directory through automatic discovery.
                desktop_path: None,
                passcode: "desk-pass".to_string().into(),
                account_index: Some(1),
                user_id: None,
                logout_desktop: true,
            },
            inspection,
        )
        .await
        .expect("import account 1");
    assert_eq!(imported.session.user_id, 200_002);
    assert_eq!(imported.session.home_dc, 4);
    assert!(imported.desktop_logged_out);
    assert!(!tdata_dir.join(format!("{fk1}s")).exists());
    assert!(!tdata_dir.join(&fk1).exists());

    // The shared index still lists the removed account. Other accounts must
    // remain selectable, while malformed entries must still be reported.
    let remaining =
        tdl_engine::inspect_tdata(Some(&tdata_dir), b"desk-pass").expect("remaining account");
    assert_eq!(remaining.accounts.len(), 1);
    assert_eq!(remaining.accounts[0].index, 0);
    assert_eq!(remaining.accounts[0].user_id, 100_001);
    let missing = tdata_dir.join(format!("{fk1}s"));
    fs::write(&missing, b"bad data").expect("corrupt entry");
    assert!(tdl_engine::inspect_tdata(Some(&tdata_dir), b"desk-pass").is_err());
    fs::remove_file(missing).expect("remove corrupt fixture");
    let fk0 = tdesktop_file_key(&account_data_prefix(0));
    fs::remove_file(tdata_dir.join(format!("{fk0}s"))).expect("remove last fixture");
    assert!(tdl_engine::inspect_tdata(Some(&tdata_dir), b"desk-pass").is_err());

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

    // Profile backfill only trusts a signed-in user that matches the stored record.
    let (snap, creds) = engine
        .storage()
        .load_session_rehydrated(engine.secrets(), &Namespace::default())
        .await
        .expect("rehydrate")
        .expect("present");
    assert_eq!(snap.home_dc, 4);
    assert_eq!(creds.dc_auth_keys.get(&4).expect("dc4 key").as_ref(), &key1);

    engine
        .backfill_profile()
        .await
        .expect("backfill mismatched user");
    let get_ns = || async {
        engine
            .storage()
            .get_namespace(&Namespace::default())
            .await
            .expect("get_namespace")
            .expect("exists")
    };
    assert_eq!(get_ns().await.first_name, None);
    let me = backend
        .get_self_user()
        .await
        .expect("self")
        .expect("self user");
    let mut rec = get_ns().await;
    rec.user_id = Some(me.id);
    engine
        .storage()
        .upsert_namespace_profile(rec)
        .await
        .expect("rebind user");
    engine.backfill_profile().await.expect("backfill");
    let filled = get_ns().await;
    assert_eq!(filled.first_name, me.first_name);
    assert_eq!(filled.username, me.username);
    assert!(filled.first_name.is_some() || filled.username.is_some());

    // The profile-only edit above did not replace the imported credentials.
    assert!(
        engine
            .storage()
            .load_session_rehydrated(engine.secrets(), &Namespace::default())
            .await
            .is_err()
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[test]
fn inspect_tdata_accepts_directory_containing_key_files_regardless_of_name() {
    let td_tmp = tempdir().expect("tempdir");
    // Directory NOT named "tdata" but containing valid tdata files must be accepted.
    let bare = td_tmp.path().join("my-desktop-export");
    fs::create_dir_all(&bare).expect("mkdir bare");
    write_synthetic_tdata(&bare, b"desk-pass", &[(0, 100_001, 2, [0xabu8; 256])]);

    let inspection =
        tdl_engine::inspect_tdata(Some(&bare), b"desk-pass").expect("inspect bare tdata dir");
    assert_eq!(inspection.accounts.len(), 1);
    assert_eq!(inspection.accounts[0].user_id, 100_001);
    assert_eq!(inspection.tdata_dir, bare);

    // A directory with neither key files nor a tdata/ child must explain what was expected.
    let empty = td_tmp.path().join("empty-dir");
    fs::create_dir_all(&empty).expect("mkdir empty");
    let err = tdl_engine::inspect_tdata(Some(&empty), b"").expect_err("empty dir must fail");
    match err {
        EngineError::NotFound(msg) => {
            assert!(
                msg.contains("key_datas"),
                "expected key_datas hint, got: {msg}"
            );
        }
        other => panic!("expected NotFound, got: {other:?}"),
    }
}

#[tokio::test]
async fn auth_tdata_import_refused_when_namespace_already_signed_in() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("engine config");
    let engine = open_engine(&data_dir, cfg, &Arc::new(InMemBackend::new(1))).await;

    engine
        .storage()
        .upsert_namespace_profile(NamespaceRecord {
            namespace: Namespace::default(),
            app_kind: "builtin".to_string(),
            api_id: Some(15_055_931),
            home_dc: 1,
            user_id: Some(42_001),
            username: Some("signed_in_user".to_string()),
            first_name: None,
            last_name: None,
            is_bot: false,
            secret_ref: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .expect("seed signed-in profile");

    let td_tmp = tempdir().expect("tempdir");
    let tdata_dir = td_tmp.path().join("tdata");
    fs::create_dir_all(&tdata_dir).expect("mkdir tdata");
    write_synthetic_tdata(&tdata_dir, b"desk-pass", &[(0, 100_001, 2, [0x12u8; 256])]);

    let err = engine
        .import_tdata(TdataImportOptions {
            desktop_path: Some(tdata_dir.clone()),
            passcode: Zeroizing::new("desk-pass".to_string()),
            ..Default::default()
        })
        .await
        .expect_err("import over a saved profile must fail");
    assert!(matches!(err, EngineError::InvalidInput(_)));
    assert!(err.to_string().contains("without credentials"));
    assert!(err.to_string().contains("tdln logout"));

    let err2 = engine
        .import_tdata(tdl_engine::TdataImportOptions {
            desktop_path: Some(tdata_dir.clone()),
            passcode: "desk-pass".to_string().into(),
            account_index: Some(0),
            user_id: None,
            logout_desktop: false,
        })
        .await
        .expect_err("import_tdata over signed-in namespace must fail");
    assert!(matches!(err2, EngineError::InvalidInput(_)));

    let ns_rec = engine
        .storage()
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("exists");
    assert_eq!(ns_rec.user_id, Some(42_001));
    assert_eq!(ns_rec.username.as_deref(), Some("signed_in_user"));
    assert!(
        engine
            .storage()
            .load_session_rehydrated(engine.secrets(), &Namespace::default())
            .await
            .expect("rehydrate")
            .is_none(),
        "no session must be persisted by the refused import"
    );

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stale_logged_in_engine_cannot_send_or_log_out_a_replacement() {
    use tdl_core::{TransferKind, TransferState, TransferTask};

    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;
    let token = engine.login_code_start("+15550001001").await.expect("code");
    let LoginStepOutcome::Success(info) = engine
        .login_code_complete(&token, "12345")
        .await
        .expect("login")
    else {
        panic!("expected login");
    };
    let ns = Namespace::default();
    let other = tdl_storage::StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("second process");
    other
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &AppProfile::desktop(),
            (Some(info.user_id), None),
            &cluster.build_client_session().export_snapshot(),
            101,
        )
        .await
        .expect("replace even with the same owner");
    let source = tmp.path().join("keep.bin");
    fs::write(&source, b"original").expect("source");
    let upload = engine
        .submit_upload(
            tdl_engine::UploadOptions {
                paths: vec![source.clone()],
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    let logout = engine.logout(None).await;
    assert!(upload.is_err_and(|e| e.to_string().contains("changed")));
    assert!(logout.is_err_and(|e| e.to_string().contains("changed")));
    assert!(source.exists() && cluster.sent_records().await.is_empty());
    let output = tmp.path().join("existing.json");
    fs::write(&output, b"preserve").expect("existing export");
    let chats = engine.list_chats(&engine.cancel_token()).await;
    let messages = engine
        .export_chat(
            tdl_engine::ChatExportOptions {
                chat: Some("testchannel".into()),
                output: output.clone(),
                all: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    let users = engine
        .export_users(
            tdl_engine::ChatUsersOptions {
                chat: "testchannel".into(),
                output: output.clone(),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await;
    for result in [chats.map(drop), messages.map(drop), users.map(drop)] {
        assert!(
            matches!(result, Err(EngineError::InvalidInput(ref message)) if message.contains("changed")),
            "{result:?}"
        );
    }
    assert_eq!(fs::read(output).expect("existing export"), b"preserve");
    assert!(
        other
            .list_tasks(Some(&ns), None)
            .await
            .expect("tasks")
            .is_empty()
    );
    let mut task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
    task.state = TransferState::Paused;
    let paths =
        tdl_engine::resolve_download_paths(tmp.path(), Path::new("replacement.bin"), task.id, true)
            .expect("staging");
    task.destination = Some(paths.final_path.as_path().to_owned());
    task.staging_path = Some(paths.part_path.as_path().to_owned());
    fs::write(paths.part_path.as_path(), b"replacement").expect("staged data");
    other.upsert_task(&task).await.expect("replacement task");
    for result in [
        engine.pause_task(task.id).await,
        engine.resume_task(task.id).await,
        engine.cancel_task(task.id).await,
        engine.get_task(task.id).await.map(drop),
    ] {
        assert!(
            matches!(result, Err(EngineError::InvalidInput(ref message)) if message.contains("changed")),
            "{result:?}"
        );
    }
    assert_eq!(other.get_task(task.id).await.expect("row"), Some(task));
    assert_eq!(
        fs::read(paths.part_path.as_path()).expect("read staged data"),
        b"replacement"
    );
    assert_eq!(
        engine
            .secrets()
            .load_account(&ns)
            .expect("still signed in")
            .user_id,
        Some(info.user_id)
    );
    other.shutdown().await.expect("shutdown peer");
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn delayed_logout_cannot_purge_a_new_session_in_the_same_namespace() {
    use tokio::sync::Notify;
    #[derive(Default)]
    struct LogoutGate {
        entered: Notify,
        release: Notify,
    }
    #[async_trait::async_trait]
    impl tdl_testkit::InMemHooks for LogoutGate {
        async fn on_log_out(&self) -> Option<Result<(), tdl_protocol::ProtocolError>> {
            self.entered.notify_one();
            self.release.notified().await;
            Some(Ok(()))
        }
    }
    let cluster = MockTelegramCluster::start().await;
    let snapshot = cluster.build_client_session().export_snapshot();
    for next_user in [1001, 2002] {
        let tmp = tempdir().expect("tempdir");
        let gate = Arc::new(LogoutGate::default());
        let backend = Arc::new(InMemBackend::with_hooks(1, gate.clone()));
        let engine = open_engine(
            tmp.path(),
            EngineConfig::from_app_config(AppConfig {
                data_dir: tmp.path().to_owned(),
                ..AppConfig::default()
            })
            .expect("config"),
            &backend,
        )
        .await;
        let ns = Namespace::default();
        let app = AppProfile::desktop();
        let save = |id| {
            engine.storage().save_session_split_with_proxy(
                engine.secrets(),
                &ns,
                &app,
                (Some(id), None),
                &snapshot,
                100,
            )
        };
        save(1001).await.expect("first session");
        let old = engine.clone();
        let logout = tokio::spawn(async move { old.logout(None).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("logout entered");
        save(next_user)
            .await
            .expect("new session at the same timestamp");
        let task =
            tdl_core::TransferTask::new(ns.clone(), tdl_core::TransferKind::Download, 2048, 101);
        engine.storage().upsert_task(&task).await.expect("new task");
        gate.release.notify_one();
        let err = logout.await.expect("join").expect_err("stale logout");
        assert!(err.to_string().contains("changed"), "{err}");
        assert_eq!(
            engine.secrets().load_account(&ns).expect("secrets").user_id,
            Some(next_user)
        );
        assert_eq!(
            engine
                .storage()
                .get_namespace(&ns)
                .await
                .expect("query")
                .expect("namespace")
                .user_id,
            Some(next_user)
        );
        assert!(engine.get_task(task.id).await.expect("query").is_some());
        engine.shutdown().await.expect("shutdown");
    }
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
        .upsert_namespace_profile(NamespaceRecord::new(
            ghost_ns.clone(),
            "desktop",
            Some(2040),
            1,
            3000,
        ))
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

    // Logout non-active namespace ("work"): does NOT revoke active backend session,
    // and emits a warning that the remote session was not revoked
    let mut rx_work = engine.subscribe();
    let out_work = engine.logout(Some(&work_ns)).await.expect("logout work");
    assert!(!out_work.remote_logged_out);
    assert!(out_work.local_purged);
    let mut saw_not_revoked_warn = false;
    while let Ok(ev) = rx_work.try_recv() {
        if let EngineEvent::LogNotice { level, message, .. } = ev
            && level == NoticeLevel::Warn
            && message.contains("was not revoked")
            && message.contains("work")
        {
            saw_not_revoked_warn = true;
        }
    }
    assert!(
        saw_not_revoked_warn,
        "non-active logout must warn that the remote session was not revoked"
    );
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
