use super::super::run_secret_blocking;
use super::keyring::keyring_error;
use super::{
    Namespace, NamespaceRecord, SecretBackendKind, SecretBackendMode, SecretBackendStatus,
    SecretStore, SecretStoreUse, StorageError,
};
use crate::StorageHandle;

impl SecretBackendKind {
    pub(super) fn bound_to(hash: &str, record: &NamespaceRecord) -> Option<Self> {
        let reference = record.secret_ref.as_deref()?;
        [Self::EncryptedFile, Self::OsKeyring]
            .into_iter()
            .find(|kind| kind.reference(hash, &record.namespace) == reference)
    }

    pub(super) fn reference(self, hash: &str, ns: &Namespace) -> String {
        let prefix = match self {
            Self::EncryptedFile => "vault",
            Self::OsKeyring => "keyring",
        };
        format!("{prefix}:{hash}:{ns}")
    }
}

pub(super) fn wrong_store(ns: &Namespace) -> StorageError {
    StorageError::SecretStoreUnavailable(format!(
        "namespace '{ns}' belongs to a different credential store. Select the original store or recover a backup"
    ))
}

// An explicit binding wins. With no selected session, keep a vault-only directory
// together so account listing and backups also work outside the original environment.
pub(super) fn saved_backend(
    hash: &str,
    namespace: &Namespace,
    records: &[NamespaceRecord],
) -> Result<Option<SecretBackendKind>, StorageError> {
    let mut has_vault = false;
    let mut has_keyring = false;
    for record in records {
        if record.secret_ref.is_none() {
            continue;
        }
        let kind = SecretBackendKind::bound_to(hash, record);
        if &record.namespace == namespace {
            return kind.map(Some).ok_or_else(|| wrong_store(namespace));
        }
        match kind {
            Some(SecretBackendKind::EncryptedFile) => has_vault = true,
            Some(SecretBackendKind::OsKeyring) => has_keyring = true,
            None => {}
        }
    }
    Ok((has_vault && !has_keyring).then_some(SecretBackendKind::EncryptedFile))
}

pub(super) fn resolve_backend(
    mode: SecretBackendMode,
    hash: &str,
    binding: Option<SecretBackendKind>,
    usage: SecretStoreUse,
) -> Result<SecretBackendStatus, StorageError> {
    select_backend(
        binding,
        disabled_reason(mode)?,
        || {
            keyring::Entry::store_status()
                .as_ref()
                .map_err(keyring_error)?;
            SecretStore::read_keyring_index(hash).map(drop)
        },
        || match usage {
            SecretStoreUse::Existing | SecretStoreUse::List => Ok(()),
            SecretStoreUse::Login | SecretStoreUse::Recover => SecretStore::probe_write(),
        },
    )
}

impl StorageHandle {
    /// Open the store next to this database. Normal startup honors saved bindings.
    pub async fn open_secret_store(
        &self,
        namespace: &Namespace,
        usage: SecretStoreUse,
    ) -> Result<SecretStore, StorageError> {
        let data_dir = self
            .db_path()
            .parent()
            .ok_or_else(|| StorageError::UnsafePath("database has no parent directory".into()))?
            .to_owned();
        let ns = namespace.clone();
        let records = if usage == SecretStoreUse::Recover {
            Vec::new()
        } else {
            self.list_namespaces().await?
        };
        run_secret_blocking(move || {
            SecretStore::open_with(&data_dir, SecretBackendMode::Auto, |hash| {
                let binding = saved_backend(hash, &ns, &records)?.filter(|kind| {
                    usage != SecretStoreUse::List || *kind != SecretBackendKind::OsKeyring
                });
                resolve_backend(SecretBackendMode::Auto, hash, binding, usage)
            })
        })
        .await
    }
}

pub(super) fn disabled_reason(
    mode: SecretBackendMode,
) -> Result<Option<&'static str>, StorageError> {
    if mode == SecretBackendMode::EncryptedFileOnly {
        return Ok(Some("configured for encrypted file vault"));
    }
    // Read like every boolean `TDLN_*` variable. Unknown or non-UTF-8 values are rejected:
    // ignoring them would put secrets in the OS keychain the user asked to keep them out of.
    let disabled_by_env = match std::env::var_os("TDLN_DISABLE_KEYRING") {
        Some(raw) => {
            let s = raw.into_string().map_err(|_| {
                StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                    "invalid TDLN_DISABLE_KEYRING: value is not valid UTF-8".to_string(),
                ))
            })?;
            if s.trim().is_empty() {
                false
            } else {
                tdl_core::parse_env_bool(&s, "TDLN_DISABLE_KEYRING")?
            }
        }
        None => false,
    };
    let empty_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| v.is_empty());

    Ok(if disabled_by_env {
        Some("TDLN_DISABLE_KEYRING is set")
    } else if empty_dbus {
        Some("DBUS_SESSION_BUS_ADDRESS is empty (headless sandbox)")
    } else {
        None
    })
}

pub(super) fn select_backend(
    binding: Option<SecretBackendKind>,
    disabled: Option<&str>,
    read: impl FnOnce() -> Result<(), StorageError>,
    write: impl FnOnce() -> Result<(), StorageError>,
) -> Result<SecretBackendStatus, StorageError> {
    let vault = |reason: String| SecretBackendStatus {
        active_backend: SecretBackendKind::EncryptedFile,
        keyring_probe_ok: false,
        reason: Some(reason),
    };
    if let Some(reason) = disabled {
        if binding == Some(SecretBackendKind::OsKeyring) {
            return Err(StorageError::SecretStoreUnavailable(format!(
                "this account uses the OS keyring, but {reason}. Restore keyring access and unset TDLN_DISABLE_KEYRING"
            )));
        }
        return Ok(vault(reason.into()));
    }
    if binding == Some(SecretBackendKind::EncryptedFile) {
        return Ok(vault("using the saved encrypted vault".into()));
    }

    // A bound keyring can still read an existing account without a default
    // collection for new items. Never switch it on a transient failure.
    let result = read().and_then(|()| if binding.is_none() { write() } else { Ok(()) });
    match result {
        Ok(()) => Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::OsKeyring,
            keyring_probe_ok: true,
            reason: None,
        }),
        Err(StorageError::SecretStoreUnavailable(reason)) if binding.is_none() => Ok(vault(reason)),
        Err(err) => Err(err),
    }
}
