use std::io::{ErrorKind, Write};
use std::path::Path;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use tdl_core::Namespace;
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use super::store::SecretStore;
use super::{
    KDF_ARGON2ID_PASSPHRASE, KDF_KEY_FILE_HKDF, KEYRING_SERVICE, SecretBackendKind,
    SecretBackendMode, SecretBackendStatus, VAULT_HEADER_LEN, VAULT_MAGIC, VaultPayload,
};
use crate::error::StorageError;
use crate::fs_sec::{
    atomic_write_secure, enforce_secure_file, ensure_secure_dir, reject_symlink_entry, sync_dir,
    verify_strict_existing_file,
};

impl SecretStore {
    pub(super) fn read_existing_vault_or_not_found(
        &self,
        ns: &Namespace,
    ) -> Result<VaultPayload, StorageError> {
        if !vault_path_exists_or_symlink(&self.vault_path)? {
            return Err(StorageError::SecretNotFound(ns.to_string()));
        }
        self.read_or_init_vault()
    }

    pub(super) fn read_or_init_vault(&self) -> Result<VaultPayload, StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        if !vault_path_exists_or_symlink(&self.vault_path)? {
            return Ok(VaultPayload::default());
        }
        verify_strict_existing_file(&self.vault_path)?;
        let raw = std::fs::read(&self.vault_path)?;
        if raw.len() < VAULT_HEADER_LEN + 16 {
            return Err(StorageError::VaultCorrupted(
                "vault file truncated".to_string(),
            ));
        }
        if &raw[0..8] != VAULT_MAGIC {
            return Err(StorageError::VaultCorrupted(
                "invalid vault header magic".to_string(),
            ));
        }
        let kdf_kind = raw[8];
        let salt = &raw[9..41];
        let nonce_bytes = &raw[41..53];
        let ciphertext = &raw[53..];

        let key = match kdf_kind {
            KDF_KEY_FILE_HKDF => self.derive_key_from_keyfile(salt)?,
            KDF_ARGON2ID_PASSPHRASE => {
                let pass = read_vault_passphrase()?.ok_or_else(|| {
                    StorageError::VaultCorrupted(
                        "vault requires TDLN_VAULT_PASSPHRASE to unlock".to_string(),
                    )
                })?;
                derive_argon2_key(pass.as_bytes(), salt)?
            }
            other => {
                return Err(StorageError::VaultCorrupted(format!(
                    "unsupported vault KDF version {other}"
                )));
            }
        };

        let aad = self.vault_aad(&raw[0..41]);
        let cipher = ChaCha20Poly1305::new(&Key::from(*key));
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(nonce_bytes);
        let nonce = Nonce::from(nonce_arr);
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|_| {
                    StorageError::VaultCorrupted(
                        "vault AEAD authentication failed (corrupted or wrong key)".to_string(),
                    )
                })?,
        );
        let payload: VaultPayload = serde_json::from_slice(&plaintext)
            .map_err(|e| StorageError::VaultCorrupted(format!("corrupt vault JSON: {e}")))?;
        Ok(payload)
    }

    pub(super) fn write_vault(&self, payload: &VaultPayload) -> Result<(), StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        reject_symlink_entry(&self.vault_path)?;

        let mut salt = [0u8; 32];
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut salt)
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;

        let (kdf_kind, key) = if let Some(pass) = read_vault_passphrase()? {
            (
                KDF_ARGON2ID_PASSPHRASE,
                derive_argon2_key(pass.as_bytes(), &salt)?,
            )
        } else {
            (
                KDF_KEY_FILE_HKDF,
                self.load_or_create_keyfile_derived(&salt)?,
            )
        };

        let mut header_prefix = Vec::with_capacity(41);
        header_prefix.extend_from_slice(VAULT_MAGIC);
        header_prefix.push(kdf_kind);
        header_prefix.extend_from_slice(&salt);
        let aad = self.vault_aad(&header_prefix);

        let plaintext = Zeroizing::new(
            serde_json::to_vec(payload)
                .map_err(|e| StorageError::VaultCorrupted(format!("serialize vault: {e}")))?,
        );

        let cipher = ChaCha20Poly1305::new(&Key::from(*key));
        let nonce = Nonce::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| StorageError::VaultCorrupted("vault encryption failed".to_string()))?;

        let mut out = Vec::with_capacity(VAULT_HEADER_LEN + ciphertext.len());
        out.extend_from_slice(&header_prefix);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);

        atomic_write_secure(&self.vault_path, &out)?;
        Ok(())
    }

    fn derive_key_from_keyfile(&self, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if !vault_path_exists_or_symlink(&self.vault_key_path)? {
            return Err(StorageError::VaultCorrupted(
                "vault.key missing while vault.enc exists".to_string(),
            ));
        }
        verify_strict_existing_file(&self.vault_key_path)?;
        let raw = Zeroizing::new(std::fs::read(&self.vault_key_path)?);
        if raw.len() != 32 {
            return Err(StorageError::VaultCorrupted(format!(
                "invalid vault.key length {} (expected 32)",
                raw.len()
            )));
        }
        hkdf_expand_vault_key(&raw, salt)
    }

    fn load_or_create_keyfile_derived(
        &self,
        salt: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if vault_path_exists_or_symlink(&self.vault_key_path)? {
            return self.derive_key_from_keyfile(salt);
        }
        let mut master = Zeroizing::new([0u8; 32]);
        getrandom::fill(master.as_mut())
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;
        ensure_secure_dir(&self.canon_dir)?;
        reject_symlink_entry(&self.vault_key_path)?;
        let mut tmp = NamedTempFile::new_in(&self.canon_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        tmp.write_all(master.as_ref())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&self.vault_key_path) {
            Ok(_) => {
                enforce_secure_file(&self.vault_key_path)?;
                sync_dir(&self.canon_dir);
                hkdf_expand_vault_key(master.as_ref(), salt)
            }
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                drop(e);
                self.derive_key_from_keyfile(salt)
            }
            Err(e) => Err(StorageError::Io(e.error.to_string())),
        }
    }

    fn vault_aad(&self, header_prefix: &[u8]) -> Vec<u8> {
        let mut aad = Vec::with_capacity(header_prefix.len() + self.dir_hash16.len() + 16);
        aad.extend_from_slice(b"tdl-storage-vault-v1:");
        aad.extend_from_slice(self.dir_hash16.as_bytes());
        aad.extend_from_slice(header_prefix);
        aad
    }
}

pub(super) fn vault_path_exists_or_symlink(path: &Path) -> Result<bool, StorageError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink at '{}'",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(e.to_string())),
    }
}

pub(super) fn resolve_backend(
    mode: SecretBackendMode,
    vault_path: &Path,
) -> Result<SecretBackendStatus, StorageError> {
    if mode == SecretBackendMode::EncryptedFileOnly {
        return Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::EncryptedFile,
            keyring_probe_ok: false,
            reason: Some("configured for encrypted file vault".to_string()),
            vault_path: Some(vault_path.to_path_buf()),
        });
    }

    // Read like every boolean `TDLN_*` variable. An unknown value is rejected: ignoring it
    // would put the secrets in the OS keychain the user asked to keep them out of.
    let disabled_by_env = match std::env::var("TDLN_DISABLE_KEYRING") {
        Ok(v) if mode == SecretBackendMode::Auto && !v.trim().is_empty() => {
            tdl_core::parse_env_bool(&v, "TDLN_DISABLE_KEYRING")?
        }
        _ => false,
    };
    let empty_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| v.is_empty());

    if (disabled_by_env || empty_dbus) && mode == SecretBackendMode::Auto {
        let reason = if disabled_by_env {
            "TDLN_DISABLE_KEYRING is set".to_string()
        } else {
            "DBUS_SESSION_BUS_ADDRESS is empty (headless sandbox)".to_string()
        };
        return Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::EncryptedFile,
            keyring_probe_ok: false,
            reason: Some(reason),
            vault_path: Some(vault_path.to_path_buf()),
        });
    }

    let probe_err = match keyring::Entry::store_status() {
        Err(err) => Some(err.to_string()),
        Ok(()) => match keyring::Entry::new(KEYRING_SERVICE, "__tdln_keyring_probe__") {
            Ok(entry) => match entry.get_password() {
                Ok(_) | Err(keyring::Error::NoEntry) => None,
                Err(err) => Some(err.to_string()),
            },
            Err(err) => Some(err.to_string()),
        },
    };
    match probe_err {
        None => Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::OsKeyring,
            keyring_probe_ok: true,
            reason: None,
            vault_path: None,
        }),
        Some(err) => {
            if mode == SecretBackendMode::KeyringOnly {
                return Err(StorageError::SecretStoreUnavailable(err));
            }
            Ok(SecretBackendStatus {
                active_backend: SecretBackendKind::EncryptedFile,
                keyring_probe_ok: false,
                reason: Some(format!("OS keyring unavailable: {err}")),
                vault_path: Some(vault_path.to_path_buf()),
            })
        }
    }
}

fn read_vault_passphrase() -> Result<Option<Zeroizing<String>>, StorageError> {
    match std::env::var("TDLN_VAULT_PASSPHRASE") {
        Ok(val) if !val.is_empty() => Ok(Some(Zeroizing::new(val))),
        _ => Ok(None),
    }
}

fn hkdf_expand_vault_key(ikm: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(b"tdl-storage-vault-v1", okm.as_mut())
        .map_err(|_| StorageError::VaultCorrupted("HKDF expansion failed".to_string()))?;
    Ok(okm)
}

pub(crate) fn derive_argon2_key(
    passphrase: &[u8],
    salt: &[u8],
) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let params = Params::new(19_456, 2, 1, Some(32))
        .map_err(|e| StorageError::VaultCorrupted(format!("argon2 params error: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase, salt, out.as_mut())
        .map_err(|e| StorageError::VaultCorrupted(format!("argon2id KDF failed: {e}")))?;
    Ok(out)
}

pub(super) fn compute_dir_hash16(canon_dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canon_dir.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut s = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}
