use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use sha2::{Digest, Sha256};
use tdl_core::{
    AppConfig, AppProfile, ChunkBitmap, Namespace, ProxyConfig, TransferKind, TransferState,
    TransferTask,
};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotPeer,
    SnapshotUpdatesState,
};
use tdl_storage::{
    AccountCredentials, BackupOptions, BboltReader, LegacyMeta, LegacyMigrator,
    MAX_BACKUP_UNCOMPRESSED_BYTES, SecretBackendKind, SecretBackendMode, SecretStore,
    ServeAuthToken, StorageError, StorageHandle, StorageOptions, compute_part_header_crc32,
    encode_legacy_meta_json, parse_gotd_session, parse_legacy_meta_json,
};
use tempfile::tempdir;
use zeroize::Zeroizing;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn synthetic_auth_key(byte: u8) -> Zeroizing<[u8; 256]> {
    Zeroizing::new([byte; 256])
}

fn copy_dir_files(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        if entry.file_type().expect("ft").is_file() {
            fs::copy(entry.path(), dst.join(entry.file_name())).expect("copy");
        }
    }
}

#[tokio::test]
async fn sqlite_wal_migrations_overlay_concurrency_and_redacted_audit() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("store");

    let opts = StorageOptions {
        bitmap_flush_interval: std::time::Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(&data_dir)
    };
    let handle = StorageHandle::open(opts).await.expect("open storage");

    assert_eq!(handle.journal_mode().await.expect("wal"), "wal");
    assert_eq!(handle.schema_version().await.expect("ver"), 1);
    assert_eq!(handle.integrity_check().await.expect("integrity"), "ok");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&data_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let db_mode = fs::metadata(handle.db_path())
            .expect("db meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600);
    }

    let ns = Namespace::default();
    let mut task = TransferTask::new(ns.clone(), TransferKind::Download, 16_384, 1_000);
    task.destination = Some(tmp.path().join("out.bin"));
    task.staging_path = Some(tmp.path().join("out.bin.part"));
    handle.upsert_task(&task).await.expect("upsert");

    // Mark chunk done without flushing yet; overlay must make it immediately readable.
    let crc = compute_part_header_crc32(&[0xABu8; 4096]);
    handle
        .mark_chunk_done(task.id, 16_384, 0, 4096, Some(crc), 1_100)
        .await
        .expect("mark chunk 0");
    let overlay_bm = handle
        .get_resume_bitmap(task.id)
        .await
        .expect("get_resume_bitmap")
        .expect("bitmap present");
    assert_eq!(overlay_bm.completed_bytes(), 4096);

    // Concurrent WAL readers while marking another chunk.
    let reader_tasks: Vec<_> = (0..6)
        .map(|_| {
            let h = handle.clone();
            let id = task.id;
            tokio::spawn(async move {
                let t = h.get_task(id).await.expect("read").expect("exists");
                assert!(t.bitmap.completed_bytes() >= 4096);
            })
        })
        .collect();
    handle
        .mark_chunk_done(task.id, 16_384, 4096, 4096, None, 1_200)
        .await
        .expect("mark chunk 1");
    for rt in reader_tasks {
        rt.await.expect("join");
    }

    handle.flush().await.expect("flush");
    let (bm_with_crc, stored_crc) = handle
        .get_bitmap_with_crc(task.id)
        .await
        .expect("get_bitmap_with_crc")
        .expect("exists");
    assert_eq!(bm_with_crc.completed_bytes(), 8192);
    assert_eq!(stored_crc, Some(crc));

    // Config audit must NEVER persist api_hash or proxy password.
    let cfg = AppConfig {
        proxy: ProxyConfig::from_url("https://alice:super_secret_pw@proxy.example:8443")
            .expect("proxy"),
        app_profile: AppProfile::custom(9999, "super_secret_api_hash_12345").expect("profile"),
        ..AppConfig::default()
    };
    handle
        .save_config_audit(&ns, &cfg, 1_300)
        .await
        .expect("audit");
    let audits = handle
        .list_config_audits(&ns, 10)
        .await
        .expect("list audits");
    assert_eq!(audits.len(), 1);
    assert!(!audits[0].summary_json.contains("super_secret_pw"));
    assert!(
        !audits[0]
            .summary_json
            .contains("super_secret_api_hash_12345")
    );

    // State transition & history recording.
    handle
        .update_task_state(task.id, TransferState::Running, None, None, 1_400)
        .await
        .expect("running");
    handle
        .update_task_state(task.id, TransferState::Completed, None, None, 2_000)
        .await
        .expect("completed");
    let hist = handle.query_history(&ns, 10).await.expect("history");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].final_state, TransferState::Completed);

    handle.shutdown().await.expect("shutdown");

    // Reopen and verify persistence survived shutdown & WAL truncate.
    let reopened = StorageHandle::open_in_dir(&data_dir).await.expect("reopen");
    let loaded = reopened
        .get_task(task.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(loaded.state, TransferState::Completed);
    assert_eq!(loaded.bitmap.completed_bytes(), 8192);
    reopened.shutdown().await.expect("shutdown 2");
}

#[tokio::test]
async fn corrupt_sqlite_db_fails_closed_and_symlinks_rejected() {
    let tmp = tempdir().expect("tempdir");
    let db_path = tmp.path().join("corrupt.sqlite");
    fs::write(&db_path, b"not a valid sqlite database header!!").expect("write junk");
    let err = StorageHandle::open(StorageOptions {
        db_path,
        ..StorageOptions::in_data_dir(tmp.path())
    })
    .await
    .expect_err("corrupt DB must fail closed");
    assert!(matches!(
        err,
        StorageError::DatabaseCorrupted(_) | StorageError::Sqlite(_)
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_dir = tmp.path().join("sym_test");
        fs::create_dir_all(&sym_dir).expect("mkdir");
        let real_target = tmp.path().join("outside.sqlite");
        fs::write(&real_target, b"").expect("create target");
        let link_db = sym_dir.join("tdl.sqlite");
        symlink(&real_target, &link_db).expect("symlink");
        let err = StorageHandle::open_in_dir(&sym_dir)
            .await
            .expect_err("symlink DB must be rejected");
        assert!(matches!(err, StorageError::UnsafePath(_)));
    }
}

#[tokio::test]
async fn secret_store_encrypted_vault_and_session_split_rehydrate_zero_key_in_sqlite() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("vault_dir");
    let secrets = SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly)
        .expect("open encrypted vault");
    assert_eq!(
        secrets.status().active_backend,
        SecretBackendKind::EncryptedFile
    );

    let storage = StorageHandle::open_in_dir(&data_dir)
        .await
        .expect("open storage");

    let ns = Namespace::new("acct_one").expect("ns");
    let auth_key = synthetic_auth_key(0xAB);
    let auth_key_hex: String = auth_key.iter().map(|b| format!("{b:02x}")).collect();

    let mut media_only = std::collections::HashMap::new();
    media_only.insert(2, "149.154.167.52:443".parse::<SocketAddr>().expect("addr"));
    let mut cdn = std::collections::HashMap::new();
    cdn.insert(4, "149.154.167.91:443".parse::<SocketAddr>().expect("addr"));

    let snapshot = SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(auth_key_hex.clone()),
        }],
        updates_state: SnapshotUpdatesState {
            pts: 10,
            qts: 20,
            date: 1_700_000_000,
            seq: 30,
            channels: vec![SnapshotChannelState { id: 777, pts: 88 }],
        },
        peers: vec![SnapshotPeer {
            id: 12345,
            kind: PeerIdKind::User,
            access_hash: Some(998877),
            bot: Some(false),
            is_self: Some(true),
        }],
        media_only_endpoints: media_only,
        cdn_endpoints: cdn,
    };

    let profile = AppProfile::custom(4242, "very_secret_custom_app_hash").expect("profile");
    let proxy_pw = Some(Zeroizing::new("secret_proxy_pw".to_string()));
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &profile,
            (Some(555), proxy_pw),
            &snapshot,
            10_000,
        )
        .await
        .expect("save split");

    let token = ServeAuthToken::generate().expect("gen token");
    secrets.store_serve_token(&ns, &token).expect("store token");
    assert_eq!(secrets.load_serve_token(&ns).expect("load token"), token);

    // Verify Debug redacts all secrets.
    let loaded_creds = secrets.load_account(&ns).expect("load creds");
    let creds_dbg = format!("{loaded_creds:?}");
    assert!(!creds_dbg.contains("very_secret_custom_app_hash"));
    assert!(!creds_dbg.contains("secret_proxy_pw"));
    assert!(!creds_dbg.contains(&auth_key_hex));
    assert!(creds_dbg.contains("[REDACTED]"));
    let tok_dbg = format!("{token:?}");
    assert!(!tok_dbg.contains(token.as_str()));
    assert!(tok_dbg.contains("[REDACTED]"));

    // Flush & checkpoint SQLite, then assert ZERO auth_key bytes or hex appear in SQLite or vault.enc plaintext!
    storage.checkpoint_truncate().await.expect("checkpoint");
    let db_bytes = fs::read(storage.db_path()).expect("read sqlite bytes");
    assert!(
        !db_bytes.windows(256).any(|w| w == auth_key.as_ref()),
        "raw auth_key bytes leaked into SQLite!"
    );
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(!db_lossy.contains(&auth_key_hex));
    assert!(!db_lossy.contains("very_secret_custom_app_hash"));
    assert!(!db_lossy.contains("secret_proxy_pw"));

    let vault_bytes = fs::read(data_dir.join("vault.enc")).expect("read vault.enc");
    assert!(
        !vault_bytes.windows(256).any(|w| w == auth_key.as_ref()),
        "plaintext auth_key leaked into vault.enc!"
    );

    // Rehydrate SessionSnapshot cleanly.
    let (rehydrated, creds_back) = storage
        .load_session_rehydrated(&secrets, &ns)
        .await
        .expect("rehydrate")
        .expect("session exists");
    assert_eq!(rehydrated.home_dc, 2);
    assert_eq!(
        rehydrated.dc_options[0].auth_key_hex.as_deref(),
        Some(auth_key_hex.as_str())
    );
    assert_eq!(rehydrated.updates_state, snapshot.updates_state);
    assert_eq!(
        rehydrated.media_only_endpoints,
        snapshot.media_only_endpoints
    );
    assert_eq!(rehydrated.cdn_endpoints, snapshot.cdn_endpoints);
    assert_eq!(creds_back.app_id, 4242);

    // Purge namespace cleans everything.
    storage
        .purge_namespace_all(&secrets, &ns)
        .await
        .expect("purge");
    assert!(matches!(
        secrets.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(matches!(
        secrets.load_serve_token(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(storage.get_namespace(&ns).await.expect("ns").is_none());

    storage.shutdown().await.expect("shutdown");
}

#[test]
fn secret_store_rejects_permissive_mode_symlinks_and_corrupt_vault() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("sec_vault");
    let store = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("open");
    let ns = Namespace::default();
    let creds = AccountCredentials {
        namespace: ns.clone(),
        user_id: Some(1),
        app_id: 2040,
        app_hash: Zeroizing::new("hash_val".to_string()),
        app_kind: "desktop".to_string(),
        dc_auth_keys: BTreeMap::from([(2, synthetic_auth_key(0x11))]),
        proxy_password: None,
    };
    store.store_account(&creds).expect("store");

    // Corrupt vault.enc -> fails closed.
    let vault_path = dir.join("vault.enc");
    let mut bytes = fs::read(&vault_path).expect("read");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&vault_path, &bytes).expect("tamper");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let err = store
        .load_account(&ns)
        .expect_err("corrupted vault must fail closed");
    assert!(matches!(err, StorageError::VaultCorrupted(_)));

    // Permissive file mode -> fails closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let err = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly)
            .expect_err("0644 vault must be rejected");
        assert!(matches!(err, StorageError::InsecurePermissions { .. }));

        // Symlink vault -> rejected.
        let sym_dir = tmp.path().join("sym_vault");
        fs::create_dir_all(&sym_dir).expect("mkdir");
        let outside = tmp.path().join("outside.enc");
        fs::write(&outside, b"123").expect("write");
        std::os::unix::fs::symlink(&outside, sym_dir.join("vault.enc")).expect("symlink");
        let err = SecretStore::open(&sym_dir, SecretBackendMode::EncryptedFileOnly)
            .expect_err("symlink vault must be rejected");
        assert!(matches!(err, StorageError::UnsafePath(_)));
    }
}

#[tokio::test]
async fn legacy_go_fixtures_bbolt_boltdir_file_and_backup_recover() {
    let fix = fixtures_dir();
    let tmp = tempdir().expect("tempdir");

    // 1. Legacy single bbolt file (data.kv) with multi-level B+tree + 36KiB overflow value.
    let legacy_meta =
        LegacyMigrator::read_legacy_bbolt(&fix.join("legacy_data.kv")).expect("read legacy bbolt");
    assert!(legacy_meta.contains_key("default"));
    assert!(legacy_meta.contains_key("work"));
    assert_eq!(legacy_meta["default"]["extra:big"], vec![b'X'; 36_000]);
    assert_eq!(legacy_meta["work"].len(), 301);

    // 2. Bolt directory with .DS_Store safely skipped.
    let bolt_copy = tmp.path().join("bolt_copy");
    copy_dir_files(&fix.join("bolt_dir"), &bolt_copy);
    fs::write(bolt_copy.join(".DS_Store"), [0u8, 1, 2, 3]).expect("write .DS_Store");
    let bolt_meta = LegacyMigrator::read_bolt_dir(&bolt_copy).expect("read bolt_dir");
    assert!(bolt_meta.contains_key("default"));
    assert!(!bolt_meta.contains_key(".DS_Store"));

    // 3. Go file KV (with empty and null values).
    let file_meta = LegacyMigrator::read_file_kv(&fix.join("file_kv.json")).expect("read file kv");
    assert_eq!(file_meta["default"]["empty_val"], Vec::<u8>::new());
    assert_eq!(file_meta["default"]["nil_val"], Vec::<u8>::new());

    // 4. Real Go .backup.tdl archive -> import -> export -> encrypted & unencrypted backup roundtrip.
    let backup_meta = LegacyMigrator::read_backup(
        &fix.join("go.backup.tdl"),
        None,
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read go backup");
    assert!(backup_meta.contains_key("default"));

    let store_dir = tmp.path().join("migrated");
    let storage = StorageHandle::open_in_dir(&store_dir)
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&store_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let report = LegacyMigrator::import_meta(&storage, &secrets, &legacy_meta, 5_000)
        .await
        .expect("import legacy_data.kv");
    assert_eq!(report.sessions_imported, 1);
    assert_eq!(report.resume_entries_imported, 1);
    assert_eq!(report.extras_imported, 2);

    let (rehydrated, _) = storage
        .load_session_rehydrated(&secrets, &Namespace::default())
        .await
        .expect("load session")
        .expect("session imported");
    assert_eq!(rehydrated.home_dc, 2);
    assert!(!rehydrated.peers.iter().any(|p| p.id == 0));
    assert_eq!(
        rehydrated.dc_options[0].auth_key_hex.as_deref(),
        Some("42".repeat(256).as_str())
    );

    // Export back and write both unencrypted 0o600 and Argon2id-encrypted backups.
    let exported = LegacyMigrator::export_meta(&storage, &secrets)
        .await
        .expect("export");
    assert!(exported["default"].contains_key("peers:contacts:hash"));
    let plain_bak = tmp.path().join("out.backup.tdl");
    LegacyMigrator::write_backup(&exported, &plain_bak, &BackupOptions::default())
        .expect("write plain backup");
    let plain_bytes = fs::read(&plain_bak).expect("read plain backup");
    let fcs = zstd::zstd_safe::get_frame_content_size(&plain_bytes)
        .expect("valid zstd frame header")
        .expect("Frame_Content_Size must be present in .backup.tdl header");
    assert!(fcs > 0, "Frame_Content_Size must be > 0");
    let enc_bak = tmp.path().join("out.backup.tdl.enc");
    LegacyMigrator::write_backup(
        &exported,
        &enc_bak,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("correct-horse-battery".to_string())),
            compression_level: 3,
        },
    )
    .expect("write encrypted backup");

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
    let err = LegacyMigrator::read_backup(&enc_bak, Some("wrong"), MAX_BACKUP_UNCOMPRESSED_BYTES)
        .expect_err("wrong passphrase must fail");
    assert!(matches!(err, StorageError::BackupAuthFailed));

    // Correct passphrase succeeds and preserves session.
    let dec_meta = LegacyMigrator::read_backup(
        &enc_bak,
        Some("correct-horse-battery"),
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read encrypted backup");
    assert!(dec_meta.contains_key("default"));
    assert!(dec_meta["default"].contains_key("session"));

    // Auto-detection must NEVER create empty data.kv or data/!
    let empty_dir = tmp.path().join("fresh_install");
    fs::create_dir_all(&empty_dir).expect("mkdir");
    assert!(LegacyMigrator::detect_sources(&empty_dir).is_empty());
    assert!(!empty_dir.join("data.kv").exists());
    assert!(!empty_dir.join("data").exists());

    // Auto-detection finds non-empty legacy data.kv and data/ without altering them.
    let populated_dir = tmp.path().join("legacy_install");
    fs::create_dir_all(&populated_dir).expect("mkdir");
    fs::copy(fix.join("legacy_data.kv"), populated_dir.join("data.kv")).expect("copy data.kv");
    copy_dir_files(&fix.join("bolt_dir"), &populated_dir.join("data"));
    let detected = LegacyMigrator::detect_sources(&populated_dir);
    assert_eq!(detected.len(), 2);

    // Failed/corrupt import_meta must NOT partially mutate existing storage/vault state!
    let mut bad_meta = LegacyMeta::new();
    bad_meta.insert(
        "new_ns".to_string(),
        [("app".to_string(), b"builtin".to_vec())].into(),
    );
    bad_meta.insert(
        "broken_ns".to_string(),
        [("session".to_string(), b"{not valid json".to_vec())].into(),
    );
    let err = LegacyMigrator::import_meta(&storage, &secrets, &bad_meta, 9_000)
        .await
        .expect_err("corrupt bundle must fail");
    assert!(matches!(err, StorageError::LegacyFormat(_)));
    assert!(
        storage
            .get_namespace(&Namespace::new("new_ns").expect("ns"))
            .await
            .expect("get")
            .is_none(),
        "atomic validation must prevent partial import"
    );

    storage.shutdown().await.expect("shutdown");
}

#[test]
fn recover_rejects_zstd_decompression_bomb_without_oom() {
    let tmp = tempdir().expect("tempdir");
    let bomb_path = tmp.path().join("bomb.backup.tdl");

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

    let err = LegacyMigrator::read_backup(&bomb_path, None, 1024 * 1024)
        .expect_err("zstd bomb exceeding cap must be rejected");
    assert!(matches!(
        err,
        StorageError::BackupTooLarge {
            limit_bytes: 1_048_576
        }
    ));
}

#[test]
fn gotd_tdesktop_bare_ip_and_null_slices_parse_cleanly() {
    let raw = br#"{
        "Version": 1,
        "Data": {
            "Config": {
                "ThisDC": 2,
                "DCOptions": null
            },
            "DC": 2,
            "Addr": "149.154.167.51",
            "AuthKey": null,
            "AuthKeyID": null,
            "Salt": 0
        }
    }"#;
    let snap = parse_gotd_session(raw).expect("parse bare ip TDesktop session");
    assert_eq!(snap.home_dc, 2);
    assert_eq!(snap.dc_options.len(), 1);
    assert_eq!(
        snap.dc_options[0].ipv4,
        SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443)
    );
    assert!(snap.dc_options[0].auth_key_hex.is_none());
}

#[test]
fn prop_smoke_meta_json_roundtrip() {
    let mut meta = LegacyMeta::new();
    let mut inner = BTreeMap::new();
    inner.insert("app".to_string(), b"builtin".to_vec());
    inner.insert("bin".to_string(), vec![0, 1, 2, 255]);
    meta.insert("default".to_string(), inner);
    let encoded = encode_legacy_meta_json(&meta).expect("encode");
    let decoded = parse_legacy_meta_json(&encoded).expect("decode");
    assert_eq!(meta, decoded);
}

#[tokio::test]
async fn get_tasks_by_ids_batches_and_merges_overlay() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");

    assert!(
        storage
            .get_tasks_by_ids(&[])
            .await
            .expect("empty batch")
            .is_empty()
    );

    let t1 = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let t2 = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 200);
    let missing = tdl_core::TransferId::new();
    storage.upsert_task(&t1).await.expect("upsert t1");
    storage.upsert_task(&t2).await.expect("upsert t2");
    storage
        .mark_chunk_done(t1.id, 8192, 0, 4096, None, 300)
        .await
        .expect("mark chunk");

    let map = storage
        .get_tasks_by_ids(&[t1.id, t1.id, t2.id, missing])
        .await
        .expect("batch query");
    assert_eq!(map.len(), 2);
    assert_eq!(map[&t1.id].bitmap.completed_bytes(), 4096);
    assert_eq!(map[&t2.id].bitmap.completed_bytes(), 0);
    assert!(!map.contains_key(&missing));

    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn immediate_metadata_writes_enforce_sidecar_permissions_after_checkpoint() {
    use std::os::unix::fs::PermissionsExt;
    use tdl_storage::{CachedPeerRecord, DcEndpointRecord, TransferHistoryEntry};

    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let ns = Namespace::default();
    let mut wal_os = storage.db_path().as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let mut shm_os = storage.db_path().as_os_str().to_os_string();
    shm_os.push("-shm");
    let shm_path = PathBuf::from(shm_os);

    let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
    storage.upsert_task(&task).await.expect("upsert task");

    let relax_and_verify = |stage: &str| {
        for p in [&wal_path, &shm_path] {
            if p.exists() {
                let mode = fs::metadata(p).expect("meta").permissions().mode() & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected 0o600 on {} after {stage}, got {mode:o}",
                    p.display()
                );
            }
        }
    };
    let reset_and_relax = |storage_ref: &StorageHandle| {
        let wal = wal_path.clone();
        let shm = shm_path.clone();
        let s = storage_ref.clone();
        async move {
            s.checkpoint_truncate().await.expect("checkpoint_truncate");
            for p in [&wal, &shm] {
                if p.exists() {
                    fs::set_permissions(p, fs::Permissions::from_mode(0o644)).expect("relax perm");
                }
            }
        }
    };

    reset_and_relax(&storage).await;
    storage
        .record_history(TransferHistoryEntry {
            id: 0,
            task_id: task.id,
            namespace: ns.clone(),
            kind: TransferKind::Download,
            final_state: TransferState::Completed,
            destination: None,
            total_bytes: 4096,
            duration_ms: 10,
            completed_at_ms: 200,
            error_summary: None,
        })
        .await
        .expect("record_history");
    relax_and_verify("record_history");

    reset_and_relax(&storage).await;
    storage
        .upsert_peers(
            &ns,
            &[CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 42,
                access_hash: Some(123),
                bot: Some(false),
                is_self: Some(true),
                username: Some("alice".to_string()),
                title: None,
                phone: None,
                contacts_hash: None,
            }],
            300,
        )
        .await
        .expect("upsert_peers");
    relax_and_verify("upsert_peers");

    reset_and_relax(&storage).await;
    storage
        .save_dc_endpoints(
            &ns,
            &[DcEndpointRecord {
                dc_id: 2,
                ipv4: "149.154.167.51:443".to_string(),
                ipv6: "[::]:443".to_string(),
                media_only_addr: None,
                cdn_addr: None,
            }],
            400,
        )
        .await
        .expect("save_dc_endpoints");
    relax_and_verify("save_dc_endpoints");

    reset_and_relax(&storage).await;
    storage
        .save_updates_state(&ns, &SnapshotUpdatesState::default(), 500)
        .await
        .expect("save_updates_state");
    relax_and_verify("save_updates_state");

    reset_and_relax(&storage).await;
    storage
        .save_config_audit(&ns, &AppConfig::default(), 600)
        .await
        .expect("save_config_audit");
    relax_and_verify("save_config_audit");

    reset_and_relax(&storage).await;
    storage
        .save_app_metadata("k1", "{\"ok\":true}", 700)
        .await
        .expect("save_app_metadata");
    relax_and_verify("save_app_metadata");

    reset_and_relax(&storage).await;
    storage
        .save_legacy_extras(&ns, &[("extra".to_string(), vec![1, 2])], &[], 800)
        .await
        .expect("save_legacy_extras");
    relax_and_verify("save_legacy_extras");

    storage.shutdown().await.expect("shutdown");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn proptest_bitmap_sqlite_persistence_roundtrip(
        total_size in 1u64..262_144,
        ops in proptest::collection::vec((0u64..262_144, 0u64..16_384), 1..12),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let tmp = tempdir().expect("tempdir");
            let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
            let task = TransferTask::new(Namespace::default(), TransferKind::Download, total_size, 100);
            storage.upsert_task(&task).await.expect("upsert");

            let mut expected = ChunkBitmap::new(total_size);
            for (off, len) in ops {
                expected.mark_range_done(off, len).expect("mark expected");
                storage
                    .mark_chunk_done(task.id, total_size, off, len, None, 200)
                    .await
                    .expect("mark storage");
            }

            // Overlay must match immediately before flush.
            let overlay = storage.get_resume_bitmap(task.id).await.expect("overlay").expect("bm");
            prop_assert_eq!(&overlay, &expected);

            storage.shutdown().await.expect("shutdown");

            // Reopen and verify SQLite persisted bitmap matches exactly.
            let reopened = StorageHandle::open_in_dir(tmp.path()).await.expect("reopen");
            let persisted = reopened.get_resume_bitmap(task.id).await.expect("persisted").expect("bm");
            prop_assert_eq!(&persisted, &expected);
            reopened.shutdown().await.expect("shutdown 2");
            Ok(())
        })?;
    }

    #[test]
    fn proptest_secret_store_roundtrip_and_tamper_fails_closed(
        ns_raw in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,15}",
        app_id in 1i32..100_000,
        app_hash in "[a-f0-9]{8,32}",
        key_seed in any::<u8>(),
        dc_id in 1i32..=5,
        tamper_idx in 0usize..512,
    ) {
        let tmp = tempdir().expect("tempdir");
        let store = SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
        let ns = Namespace::new(&ns_raw).expect("ns");
        let creds = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(i64::from(app_id)),
            app_id,
            app_hash: Zeroizing::new(app_hash),
            app_kind: "custom".to_string(),
            dc_auth_keys: BTreeMap::from([(dc_id, synthetic_auth_key(key_seed))]),
            proxy_password: Some(Zeroizing::new("pw".to_string())),
        };
        store.store_account(&creds).expect("store");
        let loaded = store.load_account(&ns).expect("load");
        prop_assert_eq!(&loaded, &creds);

        // Mutating any byte in vault.enc must fail closed.
        let vault_path = tmp.path().join("vault.enc");
        let mut raw = fs::read(&vault_path).expect("read");
        let idx = tamper_idx % raw.len();
        raw[idx] ^= 0x01;
        fs::write(&vault_path, &raw).expect("tamper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        prop_assert!(store.load_account(&ns).is_err());
    }

    #[test]
    fn proptest_arbitrary_bytes_never_panic_legacy_parsers(
        junk in proptest::collection::vec(any::<u8>(), 0..4096),
    ) {
        let _ = BboltReader::from_bytes(junk.clone());
        let _ = parse_legacy_meta_json(&junk);
        let _ = parse_gotd_session(&junk);
        let _ = Sha256::digest(&junk);
    }
}
