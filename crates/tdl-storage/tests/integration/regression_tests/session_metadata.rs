use super::*;

#[tokio::test]
async fn metadata_prefix_is_literal_and_stops_at_the_first_unrelated_key() {
    let dir = tempdir().expect("tempdir");
    let db = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("storage");
    let keys = ["a", "群%X", "群%_", "群%_\0a", "群%_\0b", "群%a"];
    for key in keys {
        db.save_app_metadata(key, "1", 1).await.expect("save");
    }
    for (prefix, expected) in [
        ("", &keys[..]),
        ("群%_", &keys[2..5]),
        ("群%_\0", &keys[3..5]),
        ("群%_x", &keys[..0]),
    ] {
        let rows = db.list_app_metadata_prefix(prefix).await.expect("list");
        assert!(rows.iter().map(|(key, _)| key).eq(expected), "{rows:?}");
    }
    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stale_delivery_cannot_recreate_or_replace_a_newer_receipt() {
    let dir = tempdir().expect("tempdir");
    let db = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("storage");
    let key = "upload_idem:default:file";
    assert!(
        !db.replace_app_metadata_if(key, "pending", "late", 1)
            .await
            .expect("missing")
    );
    assert_eq!(db.get_app_metadata(key).await.expect("empty"), None);
    db.save_app_metadata(key, "pending", 2)
        .await
        .expect("upload");
    assert!(
        db.replace_app_metadata_if(key, "pending", "new", 3)
            .await
            .expect("confirm")
    );
    assert!(
        !db.replace_app_metadata_if(key, "pending", "old", 4)
            .await
            .expect("late rollback")
    );
    assert!(
        !db.delete_app_metadata_if(key, "pending")
            .await
            .expect("late delete")
    );
    assert_eq!(
        db.get_app_metadata(key).await.expect("read").as_deref(),
        Some("new")
    );
    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn purge_removes_only_the_selected_namespaces_transfer_metadata() {
    let tmp = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(tmp.path()).await;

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
        ("dl_position:work:1:channel:2:0:f", "{}"),
        ("dl_position:work_2:1:channel:2:0:f", "{}"),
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
    for (key, expected) in [
        ("upload_idem:work:abc123", None),
        ("dl_position:work:1:channel:2:0:f", None),
        ("dl_position:work_2:1:channel:2:0:f", Some("{}")),
        (&format!("upload_state:{}", task_a.id), None),
        (&format!("dl_retry:{}", task_a.id), None),
        (&format!("task_started:{}", task_a.id), None),
        (&format!("upload_retry:{}", task_a.id), None),
        (&format!("download_rewrite:{}", download_a.id), None),
        (&format!("download_rewrite:{}", download_b.id), Some("true")),
        ("upload_idem:work_2:def456", Some(r#"{"completed":true}"#)),
        (&format!("upload_state:{}", task_b.id), Some("{}")),
        ("global_unrelated", Some("keep")),
    ] {
        assert_eq!(
            storage.get_app_metadata(key).await.expect("get").as_deref(),
            expected,
            "{key}"
        );
    }
    storage.shutdown().await.expect("shutdown");
}

struct Account {
    db: StorageHandle,
    secrets: SecretStore,
    task: TransferTask,
    dir: tempfile::TempDir,
}

impl Account {
    async fn open() -> Self {
        let dir = tempdir().expect("tempdir");
        let (db, secrets) = open_stores(dir.path()).await;
        let task = TransferTask::new(
            Namespace::new("work_2").expect("ns"),
            TransferKind::Upload,
            4096,
            101,
        );
        Self {
            db,
            secrets,
            task,
            dir,
        }
    }

    async fn save(&self, owner: Option<i64>, snapshot: &SessionSnapshot) {
        self.db
            .save_session_split_with_proxy(
                &self.secrets,
                &self.task.namespace,
                &AppProfile::desktop(),
                (owner, None),
                snapshot,
                1000,
            )
            .await
            .expect("save session");
    }

    async fn seed_upload(&self) {
        self.db.upsert_task(&self.task).await.expect("upload");
        self.db
            .save_app_metadata("upload_idem:work_2:receipt", r#"{"completed":true}"#, 1001)
            .await
            .expect("receipt");
        self.db
            .save_app_metadata(&format!("upload_state:{}", self.task.id), "{}", 1001)
            .await
            .expect("state");
    }

    async fn check_upload(&self, step: &str, receipt: bool, progress: bool) {
        for (key, expected) in [
            ("upload_idem:work_2:receipt", receipt),
            (&format!("upload_state:{}", self.task.id), progress),
        ] {
            let value = self.db.get_app_metadata(key).await.expect("metadata");
            assert_eq!(value.is_some(), expected, "{step}: {key}");
        }
        assert_eq!(
            self.db
                .get_task(self.task.id)
                .await
                .expect("task")
                .is_some(),
            receipt,
            "{step}: task"
        );
    }

    async fn profile(&self) -> tdl_storage::NamespaceRecord {
        self.db
            .get_namespace(&self.task.namespace)
            .await
            .expect("get ns")
            .expect("ns")
    }
}

#[tokio::test]
async fn skipped_revision_write_rolls_back_the_restore_and_keeps_uploads() {
    let account = Account::open().await;
    account.save(Some(1001), &snapshot(0x11)).await;
    account.seed_upload().await;
    let ns = &account.task.namespace;
    let db = &account.db;
    let revision = db.session_revision(ns).await.expect("revision");
    let original = account.secrets.load_account(ns).expect("saved account");
    rusqlite::Connection::open(db.db_path())
        .expect("open")
        .execute_batch(
            "CREATE TRIGGER skip_revision BEFORE UPDATE ON app_metadata
             WHEN NEW.key GLOB 'session_revision:*' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("skip revision write");
    let archive = bundle(ns.as_str(), desktop_entry());
    let err = BackupManager::import_bundle(db, &account.secrets, &archive, 1001)
        .await
        .expect_err("a restore must advance the revision");
    assert!(matches!(err, StorageError::Sqlite(_)), "{err}");
    assert_eq!(db.session_revision(ns).await.expect("read"), revision);
    assert_eq!(account.profile().await.user_id, Some(1001));
    assert_eq!(
        account.secrets.load_account(ns).expect("restored"),
        original
    );
    account.check_upload("failed restore", true, true).await;
    account.db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn switching_owners_and_restoring_without_an_owner_clear_uploads() {
    let account = Account::open().await;
    account.seed_upload().await;
    account.save(Some(1001), &snapshot(0x11)).await;
    account.check_upload("first known user", true, true).await;

    account.save(Some(2002), &snapshot(0x22)).await;
    account.check_upload("new user", false, false).await;
    account.seed_upload().await;

    let src_dir = tempdir().expect("src_dir");
    let (src_storage, src_secrets) = open_stores(src_dir.path()).await;
    src_storage
        .upsert_namespace_profile(tdl_storage::NamespaceRecord::new(
            account.task.namespace.clone(),
            "builtin",
            None,
            2,
            1002,
        ))
        .await
        .expect("seed secretless ns");
    rusqlite::Connection::open(src_storage.db_path())
        .expect("open src db")
        .execute(
            "INSERT INTO peer_cache (
                 namespace, peer_kind, peer_id, access_hash, updated_at_ms
             ) VALUES (?1, 'user', 55, 1, 1002);",
            rusqlite::params![account.task.namespace.as_str()],
        )
        .expect("seed secretless peer");
    let bundle = BackupManager::export_bundle(&src_storage, &src_secrets)
        .await
        .expect("export secretless");
    src_storage.shutdown().await.expect("shutdown src");
    BackupManager::import_bundle(&account.db, &account.secrets, &bundle, 1003)
        .await
        .expect("import secretless");
    account
        .check_upload("metadata-only restore", false, false)
        .await;
    account.db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn adding_a_dc_keeps_progress_but_rotating_keys_preserves_only_the_receipt() {
    let account = Account::open().await;
    let mut session = snapshot(0x33);
    account.save(Some(3003), &session).await;
    account.seed_upload().await;
    session.dc_options.push(SnapshotDcOption {
        id: 4,
        ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 91), 443),
        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        auth_key_hex: Some(tdl_protocol::encode_hex_lower(&[0x44; 256])),
    });
    account.save(Some(3003), &session).await;
    account.check_upload("added DC", true, true).await;
    account.save(Some(3003), &snapshot(0x55)).await;
    account.check_upload("rotated keys", true, false).await;
    account.db.shutdown().await.expect("shutdown");
}

fn cached_peer(id: i64) -> CachedPeerRecord {
    CachedPeerRecord {
        kind: PeerIdKind::User,
        id,
        access_hash: Some(id * 100 + 99),
        bot: Some(false),
        is_self: Some(id == 4004),
        username: Some(format!("u{id}")),
        title: Some(format!("User {id}")),
        phone: None,
        contacts_hash: None,
    }
}

#[tokio::test]
async fn anonymous_refresh_keeps_the_owner_only_with_continuous_keys() {
    let account = Account::open().await;
    account.save(Some(3003), &snapshot(0x55)).await;
    account.seed_upload().await;
    account.save(None, &snapshot(0x66)).await;
    assert_eq!(account.profile().await.user_id, None);
    account
        .check_upload("known to anonymous with new key", false, false)
        .await;

    account.seed_upload().await;
    account.save(Some(4004), &snapshot(0x77)).await;
    account
        .check_upload("anonymous to known with new key", false, false)
        .await;

    account.seed_upload().await;
    let ns = &account.task.namespace;
    account
        .db
        .upsert_peers_for_account(ns, 4004, vec![cached_peer(4004)], 1018)
        .await
        .expect("seed peer");
    account.save(None, &snapshot(0x77)).await;
    assert_eq!(account.profile().await.user_id, Some(4004));
    assert!(!query_peer_rows(account.db.db_path(), ns).is_empty());
    account.check_upload("same-key refresh", true, true).await;
    account.db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn anonymous_save_after_a_metadata_only_restore_cannot_inherit_a_profile() {
    for user_id in [Some(4004), None] {
        let account = Account::open().await;
        let ns = &account.task.namespace;
        account.save(Some(4004), &snapshot(0x77)).await;
        account.seed_upload().await;
        let mut entry = desktop_entry();
        entry.user_id = user_id;
        entry.username = Some("stale".into());
        entry.first_name = Some("Stale".into());
        entry.last_name = Some("Profile".into());
        entry.is_bot = true;
        entry.peers.push(cached_peer(user_id.unwrap_or(5005)));
        let archive = bundle(ns.as_str(), entry);
        BackupManager::import_bundle(&account.db, &account.secrets, &archive, 1020)
            .await
            .expect("restore");
        account
            .check_upload("restore", user_id.is_some(), false)
            .await;
        assert!(!query_peer_rows(account.db.db_path(), ns).is_empty());
        account.seed_upload().await;
        account.save(None, &snapshot(0x88)).await;
        let profile = account.profile().await;
        assert_eq!(profile.user_id, None);
        assert_eq!(profile.username, None);
        assert_eq!(profile.first_name, None);
        assert_eq!(profile.last_name, None);
        assert!(!profile.is_bot);
        assert!(query_peer_rows(account.db.db_path(), ns).is_empty());
        account
            .check_upload("anonymous takeover", false, false)
            .await;
        account.db.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn missing_vault_keeps_receipts_only_for_the_same_known_user() {
    let account = Account::open().await;
    account.save(None, &snapshot(0x99)).await;
    for (key, same_user) in [(0xAA, false), (0xBB, true)] {
        account.seed_upload().await;
        std::fs::remove_file(account.dir.path().join("vault.enc")).expect("simulate vault reset");
        account.save(Some(6006), &snapshot(key)).await;
        account.check_upload("vault reset", same_user, false).await;
    }
    account.db.shutdown().await.expect("shutdown");
}
