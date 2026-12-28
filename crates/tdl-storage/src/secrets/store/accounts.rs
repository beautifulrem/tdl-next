use std::collections::BTreeMap;

use tdl_core::Namespace;

use super::backend::disabled_reason;
use super::{
    AccountCredentials, NamespaceRecord, SecretBackendKind, SharedSecretGuard, StorageError,
    wrong_store,
};

pub(crate) enum AccountScope<'a> {
    /// Single-session reads and writes must use the store the engine opened.
    Active,
    /// Only authenticated profiles are listed.
    List(&'a mut Vec<String>),
    /// Every binding must resolve before any archive can be written.
    Backup,
}

impl SharedSecretGuard<'_> {
    pub(crate) fn bound_accounts<'a>(
        &self,
        records: impl IntoIterator<Item = &'a NamespaceRecord>,
        scope: AccountScope<'_>,
    ) -> Result<BTreeMap<Namespace, AccountCredentials>, StorageError> {
        self.read_accounts(records, scope, |ns| {
            if let Some(reason) = disabled_reason(self.store.mode)? {
                return Err(StorageError::SecretStoreUnavailable(format!(
                    "namespace '{ns}' requires the OS keyring, but {reason}"
                )));
            }
            self.store
                .load_account_inner(ns, SecretBackendKind::OsKeyring)
        })
    }

    // Both backends are scoped to the same directory and covered by the same
    // vault.lock. Opening a second store while holding it could deadlock.
    fn read_accounts<'a>(
        &self,
        records: impl IntoIterator<Item = &'a NamespaceRecord>,
        mut scope: AccountScope<'_>,
        keyring: impl Fn(&Namespace) -> Result<AccountCredentials, StorageError>,
    ) -> Result<BTreeMap<Namespace, AccountCredentials>, StorageError> {
        let mut loaded = BTreeMap::new();
        let mut vault = None;
        for record in records {
            let ns = &record.namespace;
            if record.secret_ref.is_none() {
                continue;
            }
            let Some(kind) = SecretBackendKind::bound_to(&self.store.dir_hash16, record) else {
                if matches!(scope, AccountScope::List(_)) {
                    continue;
                }
                return Err(wrong_store(ns));
            };
            if matches!(scope, AccountScope::Active) && kind != self.store.status.active_backend {
                return Err(wrong_store(ns));
            }
            let result = match kind {
                SecretBackendKind::OsKeyring => keyring(ns),
                SecretBackendKind::EncryptedFile => vault
                    .get_or_insert_with(|| {
                        self.store.read_or_init_vault().map(|data| data.accounts)
                    })
                    .as_mut()
                    .map_err(|err| err.clone())
                    .and_then(|accounts| {
                        accounts
                            .remove(ns.as_str())
                            .ok_or_else(|| StorageError::SecretNotFound(ns.to_string()))
                    })
                    .and_then(|dto| dto.into_domain()),
            };
            let creds = match result {
                Ok(creds) => creds,
                Err(StorageError::SecretNotFound(_)) if !matches!(scope, AccountScope::Backup) => {
                    continue;
                }
                Err(err @ StorageError::SecretStoreUnavailable(_)) => {
                    let AccountScope::List(warnings) = &mut scope else {
                        return Err(err);
                    };
                    warnings.push(format!("account '{ns}' unavailable: {err}"));
                    continue;
                }
                Err(err) => return Err(err),
            };
            if creds.namespace != *ns
                || record
                    .user_id
                    .zip(creds.user_id)
                    .is_some_and(|(a, b)| a != b)
            {
                return Err(StorageError::SecretStoreUnavailable(format!(
                    "credentials do not match the saved profile for namespace '{ns}'"
                )));
            }
            loaded.insert(ns.clone(), creds);
        }
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SecretBackendMode, SecretStore};
    use zeroize::Zeroizing;

    fn account(ns: &Namespace, id: i64) -> AccountCredentials {
        AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(id),
            app_id: 2040,
            app_hash: Zeroizing::new("fixture".into()),
            app_kind: "desktop".into(),
            dc_auth_keys: BTreeMap::from([(2, Zeroizing::new([42; 256]))]),
            proxy_password: None,
        }
    }

    #[tokio::test]
    async fn unavailable_binding_prevents_partial_export_until_explicit_recovery() {
        use crate::{BackupManager, StorageHandle};
        let dir = tempfile::tempdir().expect("directory");
        let vault =
            || SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
        let store = vault();
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("storage");
        let a = Namespace::new("a").expect("namespace");
        let b = Namespace::new("b").expect("namespace");
        for (ns, id) in [(&a, 1), (&b, 2)] {
            let mut creds = account(ns, id);
            creds.app_hash = Zeroizing::new(tdl_core::AppProfile::desktop().api_hash().to_owned());
            store.store_account(&creds).expect("save vault");
            let mut record = NamespaceRecord::new(ns.clone(), "desktop", Some(2040), 2, 1);
            record.secret_ref = Some(store.secret_ref_for(ns));
            record.user_id = Some(id);
            storage
                .upsert_namespace_profile(record)
                .await
                .expect("profile");
        }
        let backup = BackupManager::export_bundle(&storage, &store)
            .await
            .expect("initial export");
        // A stale copy in the vault must not satisfy a later keyring binding.
        let mut record = storage
            .get_namespace(&b)
            .await
            .expect("read")
            .expect("profile");
        record.secret_ref = Some(SecretBackendKind::OsKeyring.reference(&store.dir_hash16, &b));
        storage
            .upsert_namespace_profile(record)
            .await
            .expect("rebind");
        storage.shutdown().await.expect("shutdown");

        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("reopen");
        let store = vault();
        let (listed, _) = storage
            .list_session_profiles_with_warnings(&store)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].namespace, a);
        assert!(matches!(
            BackupManager::export_bundle(&storage, &store).await,
            Err(StorageError::SecretStoreUnavailable(_))
        ));
        let report = BackupManager::import_bundle(&storage, &store, &backup, 2)
            .await
            .expect("restore");
        assert_eq!(report.sessions_imported, 2);
        let restored = BackupManager::export_bundle(&storage, &store)
            .await
            .expect("full export");
        assert_eq!(restored.namespaces.len(), 2);
        assert_eq!(restored.namespaces[b.as_str()].user_id, Some(2));
        storage.shutdown().await.expect("shutdown");
    }

    fn mixed_profiles() -> (
        tempfile::TempDir,
        SecretStore,
        NamespaceRecord,
        NamespaceRecord,
    ) {
        let dir = tempfile::tempdir().expect("directory");
        let store =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("store");
        let a = Namespace::new("a").expect("namespace");
        let b = Namespace::new("b").expect("namespace");
        store.store_account(&account(&a, 1)).expect("save vault");
        let mut first = NamespaceRecord::new(a.clone(), "desktop", None, 2, 0);
        first.secret_ref = Some(store.secret_ref_for(&a));
        first.user_id = Some(1);
        let mut second = NamespaceRecord::new(b.clone(), "desktop", None, 2, 0);
        second.secret_ref = Some(SecretBackendKind::OsKeyring.reference(&store.dir_hash16, &b));
        second.user_id = Some(2);

        (dir, store, first, second)
    }

    #[test]
    fn missing_vault_key_does_not_hide_readable_keyring_profiles() {
        let (dir, store, first, second) = mixed_profiles();
        let b = second.namespace.clone();
        std::fs::rename(&store.vault_key_path, dir.path().join("unavailable"))
            .expect("set aside key");
        let guard = store.lock_shared().expect("lock");
        for records in [[&first, &second], [&second, &first]] {
            let read = |ns: &Namespace| Ok(account(ns, 2));
            let mut warnings = Vec::new();
            let listed = guard
                .read_accounts(records, AccountScope::List(&mut warnings), read)
                .expect("list keyring");
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("vault.key missing"));
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[&b].user_id, Some(2));
            for scope in [AccountScope::Active, AccountScope::Backup] {
                assert!(guard.read_accounts([&first], scope, read).is_err());
            }
        }
    }

    #[test]
    fn mixed_profiles_use_their_own_backend_under_one_lock() {
        let (_dir, store, first, second) = mixed_profiles();
        let (a, b) = (first.namespace.clone(), second.namespace.clone());
        let guard = store.lock_shared().expect("lock");
        for records in [[&first, &second], [&second, &first]] {
            for scope in [AccountScope::List(&mut Vec::new()), AccountScope::Backup] {
                let result = guard
                    .read_accounts(records, scope, |ns| {
                        assert_eq!(ns, &b);
                        Ok(account(&b, 2))
                    })
                    .expect("read both stores");
                assert_eq!(result.len(), 2);
                assert_eq!(result[&a].user_id, Some(1));
                assert_eq!(result[&b].user_id, Some(2));
            }
            assert_eq!(
                guard
                    .bound_accounts(records, AccountScope::List(&mut Vec::new()))
                    .expect("vault only")
                    .len(),
                1
            );
            assert!(guard.bound_accounts(records, AccountScope::Backup).is_err());
            assert!(
                guard
                    .read_accounts(records, AccountScope::Backup, |_| Ok(account(&b, 3)))
                    .is_err()
            );
            assert!(
                guard
                    .read_accounts(records, AccountScope::Backup, |_| Err(
                        StorageError::SecretNotFound(b.to_string())
                    ))
                    .is_err()
            );
            assert!(
                guard
                    .read_accounts(records, AccountScope::Active, |_| panic!("must not switch"))
                    .is_err()
            );
        }
    }
}
