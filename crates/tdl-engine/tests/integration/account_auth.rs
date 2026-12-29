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
use tdl_protocol::AuthBackend;
use tdl_storage::NamespaceRecord;
use tdl_testkit::{InMemBackend, MockTelegramCluster};
use tempfile::tempdir;
use zeroize::Zeroizing;

use crate::common::{open_engine, setup_engine_with_session};

fn test_auth(user_id: i64) -> tdl_protocol::AuthOutcome {
    tdl_protocol::AuthOutcome {
        user_id,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
    }
}

fn desktop_bundle(
    ns: &Namespace,
    owner: Option<i64>,
    snapshot: &tdl_protocol::SessionSnapshot,
) -> tdl_storage::NamespaceBackupBundle {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    let dc_auth_keys_b64 = snapshot
        .dc_options
        .iter()
        .filter_map(|dc| {
            let key = tdl_protocol::decode_hex_256(dc.auth_key_hex.as_deref()?)?;
            Some((dc.id, STANDARD.encode(&key[..])))
        })
        .collect();
    let dc_endpoints = snapshot
        .dc_options
        .iter()
        .map(|dc| tdl_storage::DcEndpointRecord {
            dc_id: dc.id,
            ipv4: dc.ipv4.to_string(),
            ipv6: dc.ipv6.to_string(),
            media_only_addr: None,
            cdn_addr: None,
        })
        .collect();
    tdl_storage::NamespaceBackupBundle {
        version: tdl_storage::BACKUP_BUNDLE_VERSION,
        namespaces: std::collections::BTreeMap::from([(
            ns.to_string(),
            tdl_storage::NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(AppProfile::desktop().api_id()),
                app_hash: None,
                proxy_password: None,
                home_dc: snapshot.home_dc,
                user_id: owner,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64,
                dc_endpoints,
                updates_state: Some(snapshot.updates_state.clone()),
                peers: snapshot
                    .peers
                    .iter()
                    .map(tdl_storage::CachedPeerRecord::from)
                    .collect(),
            },
        )]),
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
    if let Some(uid) = owner {
        engine
            .storage()
            .save_new_login(
                engine.secrets(),
                &ns,
                &AppProfile::desktop(),
                (test_auth(uid), None),
                &snapshot,
                100,
            )
            .await
            .expect("other login completed");
    } else {
        let bundle = desktop_bundle(&ns, None, &snapshot);
        tdl_storage::BackupManager::import_bundle(engine.storage(), engine.secrets(), &bundle, 100)
            .await
            .expect("other restore completed");
    }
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
        .load_session_with_revision(engine.secrets(), &Namespace::default())
        .await
        .expect("rehydrate")
        .0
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

mod logout;
mod tdata;
