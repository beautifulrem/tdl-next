use super::*;

fn account() -> NamespaceBackupEntry {
    let mut entry = desktop_entry();
    entry.user_id = Some(1001);
    entry.app_hash = Some(AppProfile::desktop().api_hash().to_owned());
    entry
        .dc_auth_keys_b64
        .insert(2, STANDARD.encode([0x44u8; 256]));
    entry
}

fn sidecar(dc_id: i32, ipv4: &str, ipv6: &str) -> NamespaceBackupEntry {
    let mut entry = account();
    entry.dc_endpoints.push(DcEndpointRecord {
        dc_id,
        ipv4: ipv4.into(),
        ipv6: ipv6.into(),
        media_only_addr: Some("[2001:db8::2]:443".into()),
        cdn_addr: None,
    });
    entry
}

#[tokio::test]
async fn import_bundle_rejects_duplicate_keys_before_mutating_secrets() {
    let tmp = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(tmp.path()).await;
    let ns = Namespace::default();
    let mut dc = sidecar(2, "198.51.100.1:443", "[::]:0");
    dc.dc_endpoints.push(dc.dc_endpoints[0].clone());
    let mut channel = account();
    channel.updates_state = Some(SnapshotUpdatesState {
        channels: vec![SnapshotChannelState { id: 99, pts: 1 }; 2],
        ..SnapshotUpdatesState::default()
    });
    let mut peer = account();
    peer.peers = vec![
        CachedPeerRecord::from(&SnapshotPeer {
            kind: PeerIdKind::User,
            id: 42,
            access_hash: None,
            bot: None,
            is_self: None,
        });
        2
    ];

    for (reason, entry) in [
        ("duplicate dc_id", dc),
        ("duplicate channel_id", channel),
        ("duplicate peer", peer),
    ] {
        let bad = bundle(ns.as_str(), entry);
        let err = BackupManager::import_bundle(&storage, &secrets, &bad, 100)
            .await
            .expect_err(reason);
        assert!(
            matches!(err, StorageError::BackupFormat(ref msg) if msg.contains(reason)),
            "{err}"
        );
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));
        assert!(storage.get_namespace(&ns).await.expect("lookup").is_none());
    }
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn invalid_backup_entries_leave_metadata_and_vault_untouched() {
    let tmp = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(tmp.path()).await;
    let ns = Namespace::new("work").expect("ns");
    let mut custom = account();
    custom.app_kind = "custom".into();
    custom.app_hash = Some("   ".into());
    let mut cases = vec![
        ("../escape", desktop_entry()),
        ("work", custom),
        ("work", sidecar(i32::MIN, "198.51.100.1:443", "[::]:0")),
        ("work", sidecar(-2, "198.51.100.1:443", "[::]:0")),
        ("work", sidecar(-2, "0.0.0.0:0", "[2001:db8::1]:443")),
    ];
    for dc in [0, -2, i32::MIN] {
        let mut entry = account();
        entry.dc_auth_keys_b64 = BTreeMap::from([(dc, STANDARD.encode([0x44u8; 256]))]);
        cases.push(("work", entry));
    }
    for (name, entry) in cases {
        let bad = bundle(name, entry);
        let err = BackupManager::import_bundle(&storage, &secrets, &bad, 5_000)
            .await
            .expect_err("invalid entry");
        assert!(
            matches!(err, StorageError::BackupFormat(_)),
            "{bad:?}: {err}"
        );
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));
        assert!(storage.get_namespace(&ns).await.expect("lookup").is_none());
    }
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn purge_session_rolls_back_secrets_when_sqlite_delete_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(dir.path()).await;
    let ns = Namespace::default();
    let profile = AppProfile::desktop();
    let snapshot = tdl_protocol::TdlSession::new(2).export_snapshot();
    let revision = storage
        .save_new_login(
            &secrets,
            &ns,
            &profile,
            (auth_outcome(777), None),
            &snapshot,
            100,
        )
        .await
        .expect("seed namespace");
    let serve_token = ServeAuthToken::generate().expect("generate serve token");
    secrets
        .store_serve_token(&ns, &serve_token)
        .expect("store serve token");

    // Let the revision check succeed. The delete runs only after credentials
    // and the serve token have been taken out of the secret store.
    rusqlite::Connection::open(storage.db_path())
        .expect("open second writer")
        .execute_batch(
            "CREATE TRIGGER reject_purge BEFORE DELETE ON namespaces
             BEGIN SELECT RAISE(ABORT, 'forced purge delete failure'); END;",
        )
        .expect("install trigger");
    let err = storage
        .purge_session(&secrets, revision.clone())
        .await
        .expect_err("the namespace delete must fail");
    assert!(
        matches!(&err, StorageError::Sqlite(msg) if msg.contains("forced purge delete failure")),
        "{err:?}"
    );
    assert_eq!(
        storage
            .session_revision(&ns)
            .await
            .expect("revision preserved"),
        revision
    );
    assert_eq!(
        secrets.load_account(&ns).expect("account restored").user_id,
        Some(777)
    );
    assert_eq!(
        secrets.load_serve_token(&ns).expect("serve token restored"),
        serve_token
    );
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_import_reports_both_the_writer_and_the_vault_rollback_error() {
    let tmp = tempdir().expect("tempdir");
    let (db, secrets) = open_stores(tmp.path()).await;
    let conn = rusqlite::Connection::open(db.db_path()).expect("second writer");
    // Hold the transaction until the first vault write has completed.
    conn.execute_batch(
        "CREATE TRIGGER reject_restore BEFORE INSERT ON namespaces
         BEGIN SELECT RAISE(ABORT, 'forced restore failure'); END;
         BEGIN IMMEDIATE;",
    )
    .expect("hold writer");
    let archive = bundle("work", account());
    let import = BackupManager::import_bundle(&db, &secrets, &archive, 1);
    let interrupt = async {
        let path = tmp.path().join("vault.enc");
        tokio::time::timeout(Duration::from_secs(4), async {
            while !path.try_exists().expect("check vault") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("vault was written");
        fs::write(path, b"truncated").expect("simulate disk damage");
        conn.execute_batch("ROLLBACK").expect("release writer");
    };
    let (result, ()) = tokio::join!(import, interrupt);
    let err = result.expect_err("writer failure");
    assert!(
        matches!(&err, StorageError::SecretStoreUnavailable(msg)
        if msg.contains("forced restore failure") && msg.contains("rollback") && msg.contains("truncated")),
        "{err}"
    );
    assert!(
        db.get_namespace(&Namespace::new("work").expect("ns"))
            .await
            .expect("lookup")
            .is_none()
    );
    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn invalid_dc_ids_are_rejected_before_saving() {
    let tmp = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(tmp.path()).await;
    let ns = Namespace::new("work").expect("ns");
    // Write-side symmetry: store_account and save_new_login reject invalid DC IDs
    // before mutating vault or SQLite.
    for bad_dc in [0i32, -2, i32::MIN] {
        let bad_creds = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(1001),
            app_id: 2040,
            app_hash: Zeroizing::new(AppProfile::desktop().api_hash().to_owned()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: BTreeMap::from([(bad_dc, synthetic_auth_key(0x55))]),
            proxy_password: None,
        };
        let err = secrets
            .store_account(&bad_creds)
            .expect_err("store_account must reject non-positive DC id");
        assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
        assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");
    }

    let mut snapshot = SessionSnapshot {
        home_dc: 0,
        dc_options: Vec::new(),
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: std::collections::HashMap::new(),
        cdn_endpoints: std::collections::HashMap::new(),
    };
    for (home_dc, media, cdn) in [
        (0, None, None),
        (2, Some(i32::MIN), None),
        (2, None, Some(i32::MIN)),
    ] {
        snapshot.home_dc = home_dc;
        let addr = "198.51.100.1:443".parse().expect("addr");
        snapshot.media_only_endpoints = media.map(|id| (id, addr)).into_iter().collect();
        snapshot.cdn_endpoints = cdn.map(|id| (id, addr)).into_iter().collect();
        let err = storage
            .save_new_login(
                &secrets,
                &ns,
                &AppProfile::desktop(),
                (auth_outcome(1001), None),
                &snapshot,
                5_000,
            )
            .await
            .expect_err("invalid snapshot");
        assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
    }
    // `upsert_namespace_profile` must reject non-positive `home_dc`.
    for bad_home in [0, -2, i32::MIN] {
        let err = storage
            .upsert_namespace_profile(NamespaceRecord::new(
                ns.clone(),
                "desktop",
                Some(2040),
                bad_home,
                5_000,
            ))
            .await
            .expect_err("upsert_namespace_profile must reject home_dc <= 0");
        assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
    }
    assert!(matches!(
        secrets.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(storage.get_namespace(&ns).await.expect("lookup").is_none());
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ipv6_sidecars_round_trip_but_corrupt_database_rows_fail_closed() {
    let tmp = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(tmp.path()).await;
    let ns = Namespace::new("work").expect("ns");
    let valid_sidecar_bundle = bundle("work", sidecar(-2, "0.0.0.0:0", "[::]:0"));
    BackupManager::import_bundle(&storage, &secrets, &valid_sidecar_bundle, 5_000)
        .await
        .expect("valid negative IPv6 sidecar bundle");
    let (rehydrated, _) = storage
        .load_session_with_revision(&secrets, &ns)
        .await
        .expect("rehydrate sidecar")
        .0
        .expect("present");
    assert!(
        rehydrated.dc_options.iter().all(|o| o.id > 0),
        "rehydrated dc_options must never include negative ids"
    );
    assert_eq!(
        rehydrated.media_only_endpoints.get(&-2),
        Some(&"[2001:db8::2]:443".parse::<SocketAddr>().expect("v6"))
    );
    let roundtrip_ns = Namespace::new("work_roundtrip").expect("ns");
    storage
        .save_new_login(
            &secrets,
            &roundtrip_ns,
            &AppProfile::desktop(),
            (auth_outcome(1001), None),
            &rehydrated,
            5_001,
        )
        .await
        .expect("round-trip rehydrated session");

    // Corrupt SQLite rows must fail closed with DatabaseCorrupted on rehydration.
    let db_path = storage.db_path().to_path_buf();
    let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    for (dc_id, ipv4) in [
        (0, "0.0.0.0:0"),
        (i32::MIN, "0.0.0.0:0"),
        (-3, "198.51.100.9:443"),
    ] {
        conn.execute(
            "INSERT INTO dc_endpoints (namespace, dc_id, ipv4, ipv6, media_only_addr, cdn_addr, updated_at_ms)
             VALUES (?1, ?2, ?3, '[::]:0', NULL, NULL, 5002)",
            rusqlite::params![ns.as_str(), dc_id, ipv4],
        )
        .expect("inject corrupt dc_endpoints row");
        let err = storage
            .load_session_with_revision(&secrets, &ns)
            .await
            .expect_err("corrupt dc_endpoints row must fail closed");
        assert!(
            matches!(err, StorageError::DatabaseCorrupted(_)),
            "dc_id={dc_id} ipv4={ipv4} got {err:?}"
        );
        conn.execute(
            "DELETE FROM dc_endpoints WHERE namespace = ?1 AND dc_id = ?2",
            rusqlite::params![ns.as_str(), dc_id],
        )
        .expect("clean corrupt dc_endpoints row");
    }
    conn.execute(
        "UPDATE namespaces SET home_dc = 0 WHERE namespace = ?1",
        rusqlite::params![ns.as_str()],
    )
    .expect("inject corrupt home_dc");
    let err = storage
        .load_session_with_revision(&secrets, &ns)
        .await
        .expect_err("corrupt home_dc <= 0 must fail closed");
    assert!(
        matches!(err, StorageError::DatabaseCorrupted(_)),
        "got {err:?}"
    );
    drop(conn);

    storage.shutdown().await.expect("shutdown");
}
