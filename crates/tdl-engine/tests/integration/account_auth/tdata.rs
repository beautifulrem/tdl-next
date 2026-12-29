use super::*;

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
        .load_session_with_revision(engine.secrets(), &Namespace::default())
        .await
        .expect("rehydrate")
        .0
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
            .load_session_with_revision(engine.secrets(), &Namespace::default())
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
            .load_session_with_revision(engine.secrets(), &Namespace::default())
            .await
            .expect("rehydrate")
            .0
            .is_none(),
        "no session must be persisted by the refused import"
    );

    engine.shutdown().await.expect("shutdown");
}
