use super::super::{KEYRING_SERVICE, fill_random};
use super::{Namespace, SecretStore, StorageError, Zeroizing, fmt};

pub(super) fn keyring_error(err: impl fmt::Display) -> StorageError {
    StorageError::SecretStoreUnavailable(format!(
        "OS keyring unavailable: {err}. Restore keyring access for existing accounts. \
         For a new account, set TDLN_DISABLE_KEYRING=1 to use the encrypted vault."
    ))
}

pub(super) fn with_rollback(
    primary: StorageError,
    rollback: Result<(), StorageError>,
) -> StorageError {
    match rollback {
        Ok(()) => primary,
        Err(err) => {
            tracing::warn!(error = %err, "keyring rollback failed");
            StorageError::SecretStoreUnavailable(format!(
                "{primary}; keyring rollback also failed: {err}"
            ))
        }
    }
}

impl SecretStore {
    pub(super) fn load_keyring_account_raw(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        let entry = Self::keyring_entry(&self.keyring_user("account", namespace.as_str()))?;
        match entry.get_secret() {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keyring_error(e)),
        }
    }

    pub(super) fn load_keyring_serve_token_raw(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<Zeroizing<String>>, StorageError> {
        let entry = Self::keyring_entry(&self.keyring_user("serve_token", namespace.as_str()))?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(Zeroizing::new(pw))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keyring_error(e)),
        }
    }

    pub(super) fn keyring_user(&self, kind: &str, ns: &str) -> String {
        format!("{kind}:{ns}:{}", self.dir_hash16)
    }

    pub(super) fn probe_write() -> Result<(), StorageError> {
        // Secret Service can return an empty search result even without a default
        // collection. Exercise the same create path as an account, never its name.
        let mut nonce = [0_u8; 16];
        fill_random(&mut nonce, StorageError::Io)?;
        let user = format!("__tdln_probe_{}", tdl_protocol::encode_hex_lower(&nonce));
        Self::keyring_set_secret(&user, b"tdln write probe")?;
        Self::keyring_delete_entry(&user)
    }

    fn keyring_entry(user: &str) -> Result<keyring::Entry, StorageError> {
        keyring::Entry::new(KEYRING_SERVICE, user).map_err(keyring_error)
    }

    pub(super) fn keyring_set_secret(user: &str, bytes: &[u8]) -> Result<(), StorageError> {
        Self::keyring_entry(user)?
            .set_secret(bytes)
            .map_err(keyring_error)
    }

    pub(super) fn keyring_set_password(user: &str, password: &str) -> Result<(), StorageError> {
        Self::keyring_entry(user)?
            .set_password(password)
            .map_err(keyring_error)
    }

    pub(super) fn keyring_delete_entry(user: &str) -> Result<(), StorageError> {
        match Self::keyring_entry(user)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keyring_error(e)),
        }
    }

    pub(super) fn keyring_index_list(&self) -> Result<Vec<String>, StorageError> {
        Self::read_keyring_index(&self.dir_hash16)
    }

    pub(super) fn read_keyring_index(hash: &str) -> Result<Vec<String>, StorageError> {
        let entry = Self::keyring_entry(&format!("index:{hash}"))?;
        match entry.get_password() {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| StorageError::VaultCorrupted(format!("corrupt keyring index: {e}"))),
            Err(keyring::Error::NoEntry) => Ok(Vec::new()),
            Err(e) => Err(keyring_error(e)),
        }
    }

    fn keyring_index_write(&self, list: &[String]) -> Result<(), StorageError> {
        let user = format!("index:{}", self.dir_hash16);
        if list.is_empty() {
            return Self::keyring_delete_entry(&user);
        }
        let json =
            serde_json::to_string(list).map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
        Self::keyring_set_password(&user, &json)
    }

    pub(super) fn keyring_index_add(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        if !list.iter().any(|x| x == ns) {
            list.push(ns.to_string());
            list.sort();
            self.keyring_index_write(&list)?;
        }
        Ok(())
    }

    pub(super) fn keyring_index_remove(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        let orig_len = list.len();
        list.retain(|x| x != ns);
        if list.len() != orig_len {
            self.keyring_index_write(&list)?;
        }
        Ok(())
    }
}
