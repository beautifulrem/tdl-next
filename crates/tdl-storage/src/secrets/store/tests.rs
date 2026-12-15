use std::collections::BTreeMap;
use std::sync::Barrier;

use super::backend::{saved_backend, select_backend};
use super::keyring::keyring_error;
use super::*;
use crate::StorageHandle;
use tdl_core::AppProfile;
use tdl_protocol::{AuthOutcome, TdlSession, encode_hex_lower};

fn unexpected_probe() -> Result<(), StorageError> {
    panic!("unexpected keyring access")
}

#[tokio::test]
async fn readable_keyring_without_default_collection_saves_and_reopens_login() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ns = Namespace::new("work").expect("namespace");
    let storage = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("storage");
    let secrets = SecretStore::open_with(dir.path(), SecretBackendMode::Auto, |_| {
        select_backend(
            None,
            None,
            || Ok(()),
            || Err(keyring_error("SS error: result not returned from SS API")),
        )
    })
    .expect("fall back before saving");
    let status = secrets.status();
    assert_eq!(status.active_backend, SecretBackendKind::EncryptedFile);
    assert!(!status.keyring_probe_ok);
    let reason = status.reason.as_deref().expect("diagnostic");
    assert!(reason.contains("SS error"));
    assert!(reason.contains("TDLN_DISABLE_KEYRING=1"));

    let mut snapshot = TdlSession::new(2).export_snapshot();
    for option in &mut snapshot.dc_options {
        if option.id == 2 {
            option.auth_key_hex = Some(encode_hex_lower(&[42; 256]));
        }
    }
    let profile = AuthOutcome {
        user_id: 7,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
    };
    storage
        .save_new_login(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (profile, None),
            &snapshot,
            1,
        )
        .await
        .expect("save first login");
    assert!(dir.path().join("vault.enc").is_file());
    storage.shutdown().await.expect("shutdown");

    let storage = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("reopen");
    let records = storage.list_namespaces().await.expect("saved bindings");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].secret_ref, Some(secrets.secret_ref_for(&ns)));
    let reopened = storage
        .open_secret_store(&ns, SecretStoreUse::Existing)
        .await
        .expect("keep vault");
    assert_eq!(
        reopened.status().active_backend,
        SecretBackendKind::EncryptedFile
    );
    let (_, account) = storage
        .load_session_rehydrated(&reopened, &ns)
        .await
        .expect("read vault")
        .expect("stored login");
    assert_eq!(account.user_id, Some(7));
    assert!(account.has_home_dc_key(2));
    let mut other = reopened.clone();
    other.status.active_backend = SecretBackendKind::OsKeyring;
    let rebound = other.for_namespace(&storage, &ns).await.expect("rebind");
    assert_eq!(rebound.secret_ref_for(&ns), reopened.secret_ref_for(&ns));
    storage.shutdown().await.expect("shutdown");
}

#[test]
fn bound_vault_skips_all_keyring_access() {
    let bound = Some(SecretBackendKind::EncryptedFile);
    let status = select_backend(bound, None, unexpected_probe, unexpected_probe)
        .expect("use saved vault even when keyring is enabled");
    assert_eq!(status.active_backend, SecretBackendKind::EncryptedFile);
}

#[test]
fn bound_keyring_never_switches_on_probe_failure_or_disable() {
    let bound = Some(SecretBackendKind::OsKeyring);
    let status = select_backend(bound, None, || Ok(()), unexpected_probe).expect("reuse");
    assert_eq!(status.active_backend, SecretBackendKind::OsKeyring);
    let err = select_backend(
        bound,
        None,
        || Err(keyring_error("locked")),
        unexpected_probe,
    )
    .expect_err("must not switch stores");
    assert!(err.to_string().contains("TDLN_DISABLE_KEYRING=1"));
    assert!(select_backend(bound, Some("disabled"), unexpected_probe, unexpected_probe).is_err());
}

#[test]
fn new_store_probes_write_only_after_successful_read() {
    let status = select_backend(None, None, || Ok(()), || Ok(())).expect("writable");
    assert_eq!(status.active_backend, SecretBackendKind::OsKeyring);
    assert!(status.keyring_probe_ok);
    let status = select_backend(
        None,
        None,
        || Err(keyring_error("offline")),
        unexpected_probe,
    )
    .expect("fallback");
    assert_eq!(status.active_backend, SecretBackendKind::EncryptedFile);
    let corrupt = StorageError::VaultCorrupted("corrupt keyring index".into());
    assert_eq!(
        select_backend(None, None, || Err(corrupt.clone()), unexpected_probe),
        Err(corrupt)
    );
}

#[test]
fn saved_backend_checks_directory_and_prefers_selected_namespace() {
    let ns = Namespace::default();
    let work = Namespace::new("work").expect("namespace");
    let mut records = [
        NamespaceRecord::new(ns.clone(), "desktop", None, 2, 1),
        NamespaceRecord::new(work.clone(), "desktop", None, 2, 1),
    ];
    records[1].secret_ref = Some("vault:here:work".into());
    let vault = Some(SecretBackendKind::EncryptedFile);
    assert_eq!(saved_backend("here", &ns, &records), Ok(vault));
    records[0].secret_ref = Some("keyring:here:default".into());
    assert_eq!(
        saved_backend("here", &ns, &records),
        Ok(Some(SecretBackendKind::OsKeyring))
    );
    assert_eq!(saved_backend("here", &work, &records), Ok(vault));
    assert!(saved_backend("elsewhere", &work, &records).is_err());
    records[1].secret_ref = Some("vault:here:other".into());
    assert!(saved_backend("here", &work, &records).is_err());
}

#[test]
fn canceled_vault_waits_leave_the_holder_and_other_readers_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cancel = CancellationToken::new();
    let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
        .expect("open")
        .with_lock_cancellation(cancel.clone());
    let held = open_secure_rw(&store.vault_lock_path).expect("open lock");
    held.lock().expect("hold lock");
    let (reader, guard) = store.scoped_lock_wait();
    let (tx, rx) = std::sync::mpsc::channel();
    let done = tx.clone();
    let read = std::thread::spawn(move || {
        done.send(reader.lock_shared().is_err())
            .expect("report read");
    });
    let write = std::thread::spawn(move || {
        tx.send(store.lock_exclusive().is_err())
            .expect("report write");
    });
    drop(guard);
    let stopped = rx.recv_timeout(Duration::from_secs(3));
    assert!(!cancel.is_cancelled());
    cancel.cancel();
    let canceled = rx.recv_timeout(Duration::from_secs(3));
    held.unlock().expect("unlock");
    read.join().expect("read");
    write.join().expect("write");
    assert_eq!(stopped, Ok(true));
    assert_eq!(canceled, Ok(true));
    let other =
        SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("reopen");
    let _lock = other.lock_exclusive().expect("reuse lock");
}

#[test]
fn concurrent_load_or_create_serve_token_is_atomic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ns = Namespace::default();
    let barrier = Barrier::new(3);
    let (first, second) = std::thread::scope(|scope| {
        let mut handles: Vec<_> = (0..2)
            .map(|_| {
                let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
                    .expect("open");
                let barrier = &barrier;
                let ns = &ns;
                scope.spawn(move || {
                    barrier.wait();
                    store.load_or_create_serve_token(ns).expect("token")
                })
            })
            .collect();
        barrier.wait();
        (
            handles.remove(0).join().expect("first thread"),
            handles.remove(0).join().expect("second thread"),
        )
    });
    assert_eq!(first, second);
    let store =
        SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("reopen");
    assert_eq!(store.load_serve_token(&ns).expect("load"), first);
}

#[test]
fn oversized_vault_write_preserves_the_existing_vault() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
    let ns = Namespace::default();
    let valid = AccountCredentials {
        namespace: ns.clone(),
        user_id: Some(42),
        app_id: 1,
        app_hash: Zeroizing::new("hash".to_string()),
        app_kind: "builtin".to_string(),
        dc_auth_keys: BTreeMap::from([(1, Zeroizing::new([7u8; 256]))]),
        proxy_password: None,
    };
    store.store_account(&valid).expect("store valid account");

    let mut vault = store.read_or_init_vault().expect("read vault");
    vault
        .accounts
        .get_mut(ns.as_str())
        .expect("account dto")
        .proxy_password = Some("x".repeat(16 * 1024 * 1024));
    let err = store
        .write_vault(&vault)
        .expect_err("oversized vault write must fail");
    assert!(matches!(err, StorageError::VaultCorrupted(_)));
    assert_eq!(
        store.load_account(&ns).expect("load after failed write"),
        valid
    );
}

#[test]
fn corrupt_existing_vault_entry_does_not_block_purge_or_overwrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
    let ns = Namespace::new("broken").expect("ns");

    // Seed a vault containing a corrupted auth key (bad base64) and an empty serve token.
    let mut vault = store.read_or_init_vault().expect("read empty vault");
    vault.accounts.insert(
        ns.as_str().to_string(),
        AccountCredentialsDto {
            namespace: ns.as_str().to_string(),
            user_id: Some(42),
            app_id: 1,
            app_hash: "hash".to_string(),
            app_kind: "builtin".to_string(),
            dc_auth_keys_b64: BTreeMap::from([(1, "!!!bad-b64!!!".to_string())]),
            proxy_password: None,
        },
    );
    vault
        .serve_tokens
        .insert(ns.as_str().to_string(), SecretString::new("   ".into()));
    store.write_vault(&vault).expect("write corrupt vault");

    // Normal load fails with VaultCorrupted...
    assert!(matches!(
        store.load_account(&ns),
        Err(StorageError::VaultCorrupted(_))
    ));

    // ...but purge_namespace_returning_previous succeeds and allows clean rollback.
    let purged = {
        let guard = store.lock_exclusive().expect("lock exclusive");
        guard
            .purge_namespace_returning_previous(&ns)
            .expect("purge must not fail on corrupt prior entry")
    };
    assert!(matches!(
        store.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    {
        let guard = store.lock_exclusive().expect("lock exclusive");
        guard
            .restore_namespace_secrets(&ns, purged)
            .expect("restore raw corrupt entry");
    }
    assert!(matches!(
        store.load_account(&ns),
        Err(StorageError::VaultCorrupted(_))
    ));

    // Overwrite via store_account_returning_previous also recovers the namespace cleanly.
    let replacement = AccountCredentials {
        namespace: ns.clone(),
        user_id: Some(77),
        app_id: 1,
        app_hash: Zeroizing::new("hash".to_string()),
        app_kind: "builtin".to_string(),
        dc_auth_keys: BTreeMap::from([(1, Zeroizing::new([9u8; 256]))]),
        proxy_password: None,
    };
    let prev = {
        let guard = store.lock_exclusive().expect("lock exclusive");
        guard
            .store_account_returning_previous(&replacement)
            .expect("overwrite must not fail on corrupt prior entry")
    };
    assert!(prev.is_some());
    assert_eq!(
        store.load_account(&ns).expect("load fixed").user_id,
        Some(77)
    );
}

#[test]
fn keyring_rollback_keeps_the_original_failure_and_reports_a_second_failure() {
    let primary = StorageError::VaultCorrupted("invalid index".into());
    assert_eq!(keyring::with_rollback(primary.clone(), Ok(())), primary);
    let err = keyring::with_rollback(
        primary,
        Err(StorageError::SecretStoreUnavailable(
            "cannot restore entry".into(),
        )),
    );
    let message = err.to_string();
    assert!(message.contains("invalid index") && message.contains("cannot restore entry"));
}
