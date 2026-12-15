use super::*;

#[tokio::test]
async fn purge_namespace_and_user_switch_clean_namespace_app_metadata() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path())
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let ns_a = Namespace::new("work").expect("ns_a");
    let ns_b = Namespace::new("work_2").expect("ns_b");

    let task_a = TransferTask::new(ns_a.clone(), TransferKind::Upload, 4096, 100);
    let task_b = TransferTask::new(ns_b.clone(), TransferKind::Upload, 4096, 101);
    let download_a = TransferTask::new(ns_a.clone(), TransferKind::Download, 4096, 102);
    let download_b = TransferTask::new(ns_b.clone(), TransferKind::Download, 4096, 103);
    storage.upsert_task(&task_a).await.expect("upsert a");
    storage.upsert_task(&task_b).await.expect("upsert b");
    for task in [&download_a, &download_b] {
        storage.upsert_task(task).await.expect("upsert download");
    }

    for (k, v) in [
        ("upload_idem:work:abc123", "{\"completed\":true}"),
        ("upload_idem:work_2:def456", "{\"completed\":true}"),
        (&format!("upload_state:{}", task_a.id), "{}"),
        (&format!("dl_retry:{}", task_a.id), "x"),
        (&format!("task_started:{}", task_a.id), "100"),
        (&format!("upload_retry:{}", task_a.id), "y"),
        (&format!("upload_state:{}", task_b.id), "{}"),
        (&format!("download_rewrite:{}", download_a.id), "true"),
        (&format!("download_rewrite:{}", download_b.id), "true"),
        ("global_unrelated", "keep"),
    ] {
        storage
            .save_app_metadata(k, v, 200)
            .await
            .expect("save meta");
    }

    // Purging `work` deletes its upload_idem and task-scoped metadata, never touching `work_2`.
    storage
        .purge_namespace_all(&secrets, &ns_a)
        .await
        .expect("purge work");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work:abc123")
            .await
            .expect("get"),
        None
    );
    for prefix in [
        "upload_state:",
        "dl_retry:",
        "upload_retry:",
        "task_started:",
    ] {
        assert_eq!(
            storage
                .get_app_metadata(&format!("{prefix}{}", task_a.id))
                .await
                .expect("get"),
            None
        );
    }
    for (task, expected) in [(&download_a, None), (&download_b, Some("true"))] {
        assert_eq!(
            storage
                .get_app_metadata(&format!("download_rewrite:{}", task.id))
                .await
                .expect("get rewrite policy")
                .as_deref(),
            expected
        );
    }
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get"),
        Some("{\"completed\":true}".to_string())
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        Some("{}".to_string())
    );
    assert_eq!(
        storage
            .get_app_metadata("global_unrelated")
            .await
            .expect("get"),
        Some("keep".to_string())
    );

    // Switching user_id inside `work_2` also clears `upload_idem:work_2:*`.
    let make_snap = |seed: u8| SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(
                synthetic_auth_key(seed)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            ),
        }],
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: Default::default(),
        cdn_endpoints: Default::default(),
    };
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(1001), None),
            &make_snap(0x11),
            1000,
        )
        .await
        .expect("save user 1001");
    // Initial user_id None -> Some(1001) does not wipe same-account upload_idem.
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get")
            .is_some()
    );

    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(2002), None),
            &make_snap(0x22),
            1001,
        )
        .await
        .expect("save user 2002");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get"),
        None,
        "switching Telegram user inside a namespace must clear upload_idem records"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "switching Telegram user inside a namespace must clear auth_key-scoped upload_state"
    );

    // Re-seed metadata under user 2002, then import a secretless backup with user_id = None:
    // both upload_idem and upload_state must be purged.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 2002 task");
    storage
        .save_app_metadata("upload_idem:work_2:user2002", "{\"completed\":true}", 1002)
        .await
        .expect("reseed idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1002)
        .await
        .expect("reseed state");
    let src_dir = tempdir().expect("src_dir");
    let src_storage = StorageHandle::open_in_dir(src_dir.path())
        .await
        .expect("src storage");
    let src_secrets = SecretStore::open(src_dir.path(), SecretBackendMode::EncryptedFileOnly)
        .expect("src secrets");
    src_storage
        .upsert_peers(
            &ns_b,
            vec![CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 55,
                access_hash: Some(1),
                bot: None,
                is_self: None,
                username: None,
                title: None,
                phone: None,
                contacts_hash: None,
            }],
            1002,
        )
        .await
        .expect("seed secretless ns");
    let bundle = BackupManager::export_bundle(&src_storage, &src_secrets)
        .await
        .expect("export secretless");
    src_storage.shutdown().await.expect("shutdown src");
    BackupManager::import_bundle(&storage, &secrets, &bundle, 1003)
        .await
        .expect("import secretless");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:user2002")
            .await
            .expect("get"),
        None,
        "secretless backup import with user_id=None must clear previous user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "secretless backup import removing credentials must clear upload_state"
    );

    // Auth-key replacement edge cases under `save_session_split_with_proxy`:
    // (a) Same-user additive DC key preserves both upload_idem and upload_state.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &make_snap(0x33),
            1010,
        )
        .await
        .expect("save user 3003 K1");
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 3003 task");
    storage
        .save_app_metadata("upload_idem:work_2:u3003", "{\"completed\":true}", 1011)
        .await
        .expect("seed idem 3003");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1011)
        .await
        .expect("seed state 3003");
    let mut additive_snap = make_snap(0x33);
    additive_snap.dc_options.push(SnapshotDcOption {
        id: 4,
        ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 91), 443),
        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        auth_key_hex: Some(
            synthetic_auth_key(0x44)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ),
    });
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &additive_snap,
            1012,
        )
        .await
        .expect("additive foreign DC key");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get")
            .is_some(),
        "additive DC key must preserve upload_idem"
    );
    assert!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get")
            .is_some(),
        "additive DC key must preserve upload_state"
    );

    // (b) Same-user key rotation (K1 -> K2) clears auth_key-scoped upload_state while keeping upload_idem.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &make_snap(0x55),
            1013,
        )
        .await
        .expect("same-user key rotation");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get")
            .is_some(),
        "same-user key rotation must preserve upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "same-user key rotation must clear auth_key-scoped upload_state"
    );

    // (c) Replacing existing key K2 (user 3003) with anonymous K3 (user_id=None) clears user_id,
    //     upload_idem, and upload_state.
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1014)
        .await
        .expect("reseed state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x66),
            1015,
        )
        .await
        .expect("anonymous key replacement");
    assert_eq!(
        storage
            .get_namespace(&ns_b)
            .await
            .expect("get ns")
            .expect("ns")
            .user_id,
        None,
        "anonymous key replacement must not inherit prior user_id"
    );
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get"),
        None,
        "anonymous key replacement must clear prior user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "anonymous key replacement must clear prior auth_key's upload_state"
    );

    // (d) Replacing anonymous existing key K3 (prev.user_id=None) with user 4004 key K4 clears both.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("anonymous task");
    storage
        .save_app_metadata("upload_idem:work_2:anon", "{\"completed\":true}", 1016)
        .await
        .expect("seed anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1016)
        .await
        .expect("seed anon state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(4004), None),
            &make_snap(0x77),
            1017,
        )
        .await
        .expect("anon K3 -> user 4004 K4");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:anon")
            .await
            .expect("get"),
        None,
        "replacing prior anonymous auth key with new user must clear upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "replacing prior anonymous auth key with new user must clear upload_state"
    );

    // (e) Same-session anonymous refresh (user_id=None, unchanged prior auth keys) preserves
    //     existing user_id, peers, upload_idem, and upload_state.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 4004 task");
    storage
        .upsert_peers(
            &ns_b,
            vec![CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 4004,
                access_hash: Some(400_499),
                bot: Some(false),
                is_self: Some(true),
                username: Some("u4004".to_string()),
                title: Some("User 4004".to_string()),
                phone: None,
                contacts_hash: None,
            }],
            1018,
        )
        .await
        .expect("seed peer 4004");
    storage
        .save_app_metadata("upload_idem:work_2:u4004", "{\"completed\":true}", 1018)
        .await
        .expect("seed idem 4004");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1018)
        .await
        .expect("seed state 4004");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x77),
            1019,
        )
        .await
        .expect("same-key anonymous refresh");
    assert_eq!(
        storage
            .get_namespace(&ns_b)
            .await
            .expect("get ns")
            .expect("ns")
            .user_id,
        Some(4004),
        "same-key anonymous refresh must preserve existing user_id"
    );
    assert!(
        !query_peer_rows(storage.db_path(), &ns_b).is_empty(),
        "same-key anonymous refresh must preserve peers"
    );
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u4004")
            .await
            .expect("get")
            .is_some(),
        "same-key anonymous refresh must preserve upload_idem"
    );
    assert!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get")
            .is_some(),
        "same-key anonymous refresh must preserve upload_state"
    );

    // (f) Secretless WithoutSession import retaining user_id=Some(4004) followed by an anonymous
    //     session save (user_id=None, no prior auth keys in SecretStore) must NOT inherit user_id,
    //     peers, upload_idem, or upload_state.
    let secretless_keep_uid = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns_b.to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(2040),
                app_hash: None,
                proxy_password: None,
                home_dc: 2,
                user_id: Some(4004),
                username: Some("u4004".to_string()),
                first_name: Some("User".to_string()),
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64: BTreeMap::new(),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers: vec![CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 4004,
                    access_hash: Some(400_499),
                    bot: Some(false),
                    is_self: Some(true),
                    username: Some("u4004".to_string()),
                    title: Some("User 4004".to_string()),
                    phone: None,
                    contacts_hash: None,
                }],
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &secretless_keep_uid, 1020)
        .await
        .expect("import secretless keep uid");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1021)
        .await
        .expect("reseed state after secretless");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x88),
            1022,
        )
        .await
        .expect("anonymous takeover after secretless import");
    let after_takeover = storage
        .get_namespace(&ns_b)
        .await
        .expect("get ns")
        .expect("ns");
    assert_eq!(
        after_takeover.user_id, None,
        "anonymous save without prior auth keys must not inherit prior user_id"
    );
    assert_eq!(after_takeover.username, None);
    assert_eq!(after_takeover.first_name, None);
    assert!(
        query_peer_rows(storage.db_path(), &ns_b).is_empty(),
        "anonymous save without prior auth keys must clear stale peers"
    );
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:u4004")
            .await
            .expect("get"),
        None,
        "anonymous save without prior auth keys must clear prior user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "anonymous save without prior auth keys must clear upload_state"
    );

    // (g) Secretless WithoutSession import with user_id=None + profile/peers followed by anonymous
    //     session save must NOT inherit stale profile, peers, upload_idem, or upload_state.
    let secretless_anon_profile = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns_b.to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(2040),
                app_hash: None,
                proxy_password: None,
                home_dc: 2,
                user_id: None,
                username: Some("stale_anon".to_string()),
                first_name: Some("Stale".to_string()),
                last_name: Some("Anon".to_string()),
                is_bot: true,
                dc_auth_keys_b64: BTreeMap::new(),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers: vec![CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 5005,
                    access_hash: Some(500_599),
                    bot: Some(false),
                    is_self: Some(false),
                    username: Some("stale_peer".to_string()),
                    title: Some("Stale Peer".to_string()),
                    phone: None,
                    contacts_hash: None,
                }],
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &secretless_anon_profile, 1025)
        .await
        .expect("import secretless anon profile");
    storage.upsert_task(&task_b).await.expect("secretless task");
    storage
        .save_app_metadata(
            "upload_idem:work_2:stale_anon",
            "{\"completed\":true}",
            1026,
        )
        .await
        .expect("seed stale_anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1026)
        .await
        .expect("seed stale_anon state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x99),
            1027,
        )
        .await
        .expect("anonymous takeover over user_id=None row");
    let after_anon_takeover = storage
        .get_namespace(&ns_b)
        .await
        .expect("get ns")
        .expect("ns");
    assert_eq!(after_anon_takeover.username, None);
    assert_eq!(after_anon_takeover.first_name, None);
    assert_eq!(after_anon_takeover.last_name, None);
    assert!(!after_anon_takeover.is_bot);
    assert!(query_peer_rows(storage.db_path(), &ns_b).is_empty());
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:stale_anon")
            .await
            .expect("get"),
        None
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None
    );

    // (h) Vanished secret entry on prior anonymous session (prev.secret_ref=Some, prev.user_id=None)
    //     followed by known user 6006 must clear both upload_idem and upload_state.
    storage
        .upsert_task(&task_b)
        .await
        .expect("prior anonymous task");
    storage
        .save_app_metadata("upload_idem:work_2:vanished_anon", "{}", 1028)
        .await
        .expect("seed vanished_anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1028)
        .await
        .expect("seed vanished_anon state");
    std::fs::remove_file(tmp.path().join("vault.enc")).expect("simulate vanished vault");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(6006), None),
            &make_snap(0xAA),
            1029,
        )
        .await
        .expect("known user after vanished anon secret");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:vanished_anon")
            .await
            .expect("get"),
        None,
        "vanished prior anonymous secret must clear upload_idem on user login"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "vanished prior anonymous secret must clear upload_state on user login"
    );

    // (i) Same-user re-login after vanished secret entry (prev.secret_ref=Some, same user_id=6006)
    //     clears auth_key-scoped upload_state while preserving user-scoped upload_idem.
    storage.upsert_task(&task_b).await.expect("user 6006 task");
    storage
        .save_app_metadata("upload_idem:work_2:u6006", "{}", 1030)
        .await
        .expect("seed u6006 idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1030)
        .await
        .expect("seed u6006 state");
    std::fs::remove_file(tmp.path().join("vault.enc")).expect("simulate vault reset");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(6006), None),
            &make_snap(0xBB),
            1031,
        )
        .await
        .expect("same-user relogin after vault reset");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u6006")
            .await
            .expect("get")
            .is_some(),
        "same-user relogin after vault reset must preserve upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "same-user relogin after vault reset must clear auth_key-scoped upload_state"
    );

    storage.shutdown().await.expect("shutdown");
}
