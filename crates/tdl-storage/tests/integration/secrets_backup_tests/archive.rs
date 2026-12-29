use super::*;

async fn seed_accounts(storage: &StorageHandle, secrets: &SecretStore) {
    let default_ns = Namespace::default();
    let work_ns = Namespace::new("work").expect("work ns");

    // Seed default namespace with multi-DC auth keys (DC 1, 2, 4), media/cdn endpoints,
    //    profile metadata, updates_state + channel pts, and peers.
    let mut default_rec = NamespaceRecord::new(default_ns.clone(), "desktop", Some(2040), 2, 1_000);
    default_rec.user_id = Some(1001);
    default_rec.username = Some("mockuser".to_string());
    default_rec.first_name = Some("Mock".to_string());
    default_rec.last_name = Some("User".to_string());
    default_rec.is_bot = false;
    default_rec.secret_ref = Some(secrets.secret_ref_for(&default_ns));
    storage
        .upsert_namespace_profile(default_rec)
        .await
        .expect("upsert default profile");

    secrets
        .store_account(&AccountCredentials {
            namespace: default_ns.clone(),
            user_id: Some(1001),
            app_id: 2040,
            app_hash: Zeroizing::new(AppProfile::desktop().api_hash().to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: BTreeMap::from([
                (1, synthetic_auth_key(0x11)),
                (2, synthetic_auth_key(0x22)),
                (4, synthetic_auth_key(0x44)),
            ]),
            proxy_password: None,
        })
        .expect("store default creds");

    storage
        .save_dc_endpoints(
            &default_ns,
            &[
                DcEndpointRecord {
                    dc_id: 1,
                    ipv4: "127.0.0.1:10001".to_string(),
                    ipv6: "[::1]:10001".to_string(),
                    media_only_addr: Some("127.0.0.1:10002".to_string()),
                    cdn_addr: None,
                },
                DcEndpointRecord {
                    dc_id: 2,
                    ipv4: "127.0.0.1:10003".to_string(),
                    ipv6: "[::1]:10003".to_string(),
                    media_only_addr: Some("127.0.0.1:10004".to_string()),
                    cdn_addr: Some("127.0.0.1:10005".to_string()),
                },
                DcEndpointRecord {
                    dc_id: 4,
                    ipv4: "127.0.0.1:10006".to_string(),
                    ipv6: "[::1]:10006".to_string(),
                    media_only_addr: Some("127.0.0.1:10007".to_string()),
                    cdn_addr: None,
                },
            ],
            1_100,
        )
        .await
        .expect("save dc endpoints");

    rusqlite::Connection::open(storage.db_path())
        .expect("open seed connection")
        .execute_batch(
            "PRAGMA busy_timeout = 5000;
             INSERT INTO updates_state (namespace, pts, qts, date, seq, updated_at_ms)
                 VALUES ('default', 55, 6, 1700000000, 9, 1200);
             INSERT INTO channel_updates_state (namespace, channel_id, pts, updated_at_ms)
                 VALUES ('default', 2001, 77, 1200);",
        )
        .expect("seed updates_state");

    storage
        .upsert_peers_for_account(
            &default_ns,
            1001,
            vec![CachedPeerRecord {
                kind: PeerIdKind::Channel,
                id: 2001,
                access_hash: Some(987_654),
                bot: None,
                is_self: None,
                username: Some("testchannel".to_string()),
                title: Some("Test Channel".to_string()),
                phone: None,
                contacts_hash: None,
            }],
            1_300,
        )
        .await
        .expect("upsert peers");

    // Seed work namespace with custom profile, bot flag, and proxy_password.
    let mut work_rec = NamespaceRecord::new(work_ns.clone(), "custom", Some(99_999), 4, 1_400);
    work_rec.user_id = Some(2002);
    work_rec.username = Some("work_bot".to_string());
    work_rec.is_bot = true;
    work_rec.secret_ref = Some(secrets.secret_ref_for(&work_ns));
    storage
        .upsert_namespace_profile(work_rec)
        .await
        .expect("upsert work profile");
    secrets
        .store_account(&AccountCredentials {
            namespace: work_ns.clone(),
            user_id: Some(2002),
            app_id: 99_999,
            app_hash: Zeroizing::new("work_custom_hash".to_string()),
            app_kind: "custom".to_string(),
            dc_auth_keys: BTreeMap::from([(4, synthetic_auth_key(0xAA))]),
            proxy_password: Some(Zeroizing::new("proxy_pw_secret".to_string())),
        })
        .expect("store work creds");
}

#[tokio::test]
async fn native_backup_recover_multi_dc_custom_profile_encrypted_and_rollback() {
    let tmp = tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src_store");
    let (storage, secrets) = open_stores(&src_dir).await;

    let default_ns = Namespace::default();
    let work_ns = Namespace::new("work").expect("work ns");
    seed_accounts(&storage, &secrets).await;
    // Export native bundle and verify Debug redaction.
    let exported = BackupManager::export_bundle(&storage, &secrets)
        .await
        .expect("export bundle");
    assert_eq!(exported.version, BACKUP_BUNDLE_VERSION);
    assert_eq!(exported.namespaces.len(), 2);
    let dbg_str = format!("{exported:?}");
    assert!(!dbg_str.contains("work_custom_hash"));
    assert!(!dbg_str.contains("proxy_pw_secret"));
    assert!(!dbg_str.contains(&STANDARD.encode(synthetic_auth_key(0x22).as_ref())));

    let plain_bak = tmp.path().join("out.backup.tdln");
    BackupManager::write_backup(&exported, &plain_bak, &BackupOptions::default())
        .expect("write plain backup");
    let plain_bytes = fs::read(&plain_bak).expect("read plain backup");
    let fcs = zstd::zstd_safe::get_frame_content_size(&plain_bytes)
        .expect("valid zstd frame header")
        .expect("Frame_Content_Size must be present in .backup.tdln header");
    assert!(fcs > 0, "Frame_Content_Size must be > 0");

    let enc_bak = tmp.path().join("out.backup.tdln.enc");
    fs::write(&enc_bak, b"previous archive").expect("existing encrypted file");
    let next_bak = BackupManager::write_backup_unique(
        &exported,
        &enc_bak,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("correct-horse-battery".to_string())),
            compression_level: 3,
        },
    )
    .expect("write encrypted backup");
    assert_eq!(
        fs::read(&enc_bak).expect("existing file"),
        b"previous archive"
    );
    assert_eq!(next_bak, tmp.path().join("out-1.backup.tdln.enc"));
    let enc_bak = next_bak;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&plain_bak).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&enc_bak).expect("meta").permissions().mode() & 0o777,
            0o600
        );
    }

    // Wrong passphrase fails closed.
    let err = BackupManager::read_backup(&enc_bak, Some("wrong"), MAX_BACKUP_UNCOMPRESSED_BYTES)
        .expect_err("wrong passphrase must fail");
    assert!(matches!(err, StorageError::BackupAuthFailed));

    // Correct passphrase reads back identically.
    let dec_bundle = BackupManager::read_backup(
        &enc_bak,
        Some("correct-horse-battery"),
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read encrypted backup");
    assert_eq!(dec_bundle, exported);

    // Import into a fresh destination store and verify 100% fidelity (all DC keys + profile + peers).
    let dst_dir = tmp.path().join("dst_store");
    let (dst_storage, dst_secrets) = open_stores(&dst_dir).await;

    let rep = BackupManager::import_bundle(&dst_storage, &dst_secrets, &dec_bundle, 5_000)
        .await
        .expect("import bundle");
    assert_eq!(rep.sessions_imported, 2);
    assert_eq!(rep.peers_imported, 1);
    assert_eq!(
        rep.namespaces_imported,
        vec![default_ns.clone(), work_ns.clone()]
    );

    let (rehydrated, creds) = dst_storage
        .load_session_with_revision(&dst_secrets, &default_ns)
        .await
        .expect("load default")
        .0
        .expect("default present");
    assert_eq!(rehydrated.home_dc, 2);
    assert_eq!(creds.dc_auth_keys.len(), 3);
    assert_eq!(creds.dc_auth_keys[&1], synthetic_auth_key(0x11));
    assert_eq!(creds.dc_auth_keys[&2], synthetic_auth_key(0x22));
    assert_eq!(creds.dc_auth_keys[&4], synthetic_auth_key(0x44));
    let dc2_key_hex: String = synthetic_auth_key(0x22)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        rehydrated
            .dc_options
            .iter()
            .find(|o| o.id == 2)
            .and_then(|o| o.auth_key_hex.as_deref()),
        Some(dc2_key_hex.as_str())
    );
    assert_eq!(rehydrated.updates_state.pts, 55);
    assert_eq!(rehydrated.updates_state.channels.len(), 1);
    assert_eq!(rehydrated.media_only_endpoints.len(), 3);
    assert_eq!(rehydrated.cdn_endpoints.len(), 1);

    let restored_default_rec = dst_storage
        .get_namespace(&default_ns)
        .await
        .expect("get default rec")
        .expect("default rec");
    assert_eq!(restored_default_rec.username.as_deref(), Some("mockuser"));
    assert_eq!(restored_default_rec.first_name.as_deref(), Some("Mock"));
    assert_eq!(restored_default_rec.last_name.as_deref(), Some("User"));
    assert!(!restored_default_rec.is_bot);

    let restored_work_rec = dst_storage
        .get_namespace(&work_ns)
        .await
        .expect("get work rec")
        .expect("work rec");
    assert!(restored_work_rec.is_bot);
    assert_eq!(restored_work_rec.username.as_deref(), Some("work_bot"));
    let work_creds = dst_secrets.load_account(&work_ns).expect("work creds");
    assert_eq!(work_creds.app_kind, "custom");
    assert_eq!(work_creds.app_id, 99_999);
    assert_eq!(work_creds.app_hash.as_str(), "work_custom_hash");
    assert_eq!(
        work_creds.proxy_password.as_ref().map(|p| p.as_str()),
        Some("proxy_pw_secret")
    );
    // The import keeps the custom app hash and the proxy password out of SQLite.
    let dst_db = sqlite_file_bytes(dst_storage.db_path());
    let dst_db = String::from_utf8_lossy(&dst_db);
    assert!(!dst_db.contains("work_custom_hash"));
    assert!(!dst_db.contains("proxy_pw_secret"));

    // The valid entry must sort before the invalid one to exercise all-or-nothing staging.
    let mut valid = exported.namespaces[default_ns.as_str()].clone();
    valid.user_id = Some(777);
    let mut broken = valid.clone();
    broken.dc_auth_keys_b64.insert(2, "!!!not_base64!!!".into());
    let mut bad_bundle = bundle("new_ns", valid);
    bad_bundle.namespaces.insert("z_broken".into(), broken);
    let err = BackupManager::import_bundle(&dst_storage, &dst_secrets, &bad_bundle, 9_000)
        .await
        .expect_err("corrupt bundle must fail");
    assert!(matches!(err, StorageError::BackupFormat(_)));
    let new_ns = Namespace::new("new_ns").expect("ns");
    assert!(
        dst_storage
            .get_namespace(&new_ns)
            .await
            .expect("get")
            .is_none(),
        "atomic validation must prevent partial SQLite import"
    );
    assert!(
        matches!(
            dst_secrets.load_account(&new_ns),
            Err(StorageError::SecretNotFound(_))
        ),
        "atomic validation must prevent partial SecretStore mutation"
    );

    storage.shutdown().await.expect("shutdown src");
    dst_storage.shutdown().await.expect("shutdown dst");
}

#[test]
fn backup_writer_rejects_bundles_exceeding_restore_limit() {
    let tmp = tempdir().expect("tempdir");
    let mut bundle = BackupManager::parse_bundle_json(
        br#"{"version":1,"namespaces":{"sample":{"app_kind":"builtin","home_dc":2}}}"#,
    )
    .expect("parse");
    bundle
        .namespaces
        .get_mut("sample")
        .expect("entry")
        .first_name = Some("x".repeat(MAX_BACKUP_UNCOMPRESSED_BYTES));
    let dst = tmp.path().join("huge.backup.tdln");
    let err = BackupManager::write_backup(&bundle, &dst, &BackupOptions::default())
        .expect_err("oversized bundle");
    assert!(matches!(
        err,
        StorageError::BackupTooLarge {
            limit_bytes: MAX_BACKUP_UNCOMPRESSED_BYTES
        }
    ));
    assert!(!dst.exists());
}

#[test]
fn recover_rejects_zstd_decompression_bomb_without_oom() {
    let tmp = tempdir().expect("tempdir");
    let bomb_path = tmp.path().join("bomb.backup.tdln");

    // Compress 8 MiB of zeros and enforce a 1 MiB cap to verify bounded streaming rejection.
    {
        let f = fs::File::create(&bomb_path).expect("create bomb");
        let mut enc = zstd::stream::Encoder::new(f, 3).expect("zstd");
        let chunk = vec![0u8; 64 * 1024];
        for _ in 0..128 {
            enc.write_all(&chunk).expect("write");
        }
        enc.finish().expect("finish");
    }

    let err = BackupManager::read_backup(&bomb_path, None, 1024 * 1024)
        .expect_err("zstd bomb exceeding cap must be rejected");
    assert!(matches!(
        err,
        StorageError::BackupTooLarge {
            limit_bytes: 1_048_576
        }
    ));
}
