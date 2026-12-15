use std::io::Read as _;
use std::path::Path;

use argon2::{Algorithm, Argon2, Params, Version};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hkdf};
use tdl_core::Namespace;
use zeroize::{Zeroize, Zeroizing};

use super::store::SecretStore;
use super::{
    KDF_ARGON2ID_PASSPHRASE, KDF_KEY_FILE_HKDF, SecretBackendKind, SecretBackendMode,
    SecretBackendStatus, VAULT_HEADER_LEN, VAULT_MAGIC, VaultPayload,
};
use crate::error::StorageError;
use crate::fs_sec::{
    atomic_write_secure, atomic_write_secure_noclobber, ensure_secure_dir,
    open_regular_file_verified, path_exists_non_symlink, reject_symlink_entry,
    verify_strict_existing_file_meta,
};

const MAX_VAULT_FILE_BYTES: usize = 16 * 1024 * 1024;

fn ensure_private_file_permissions(
    path: &Path,
    meta: &std::fs::Metadata,
) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(StorageError::InsecurePermissions {
                path: path.display().to_string(),
                detail: format!("mode {mode:04o} exposes group/world access (expected 0600)"),
            });
        }
    }
    #[cfg(not(unix))]
    let _ = (path, meta);
    Ok(())
}

fn read_existing_vault_kdf(path: &Path) -> Result<Option<u8>, StorageError> {
    if !path_exists_non_symlink(path)? {
        return Ok(None);
    }
    let lstat_meta = verify_strict_existing_file_meta(path)?;
    let (file, fd_meta) = open_regular_file_verified(path, &lstat_meta)?;
    ensure_private_file_permissions(path, &fd_meta)?;
    let mut header = Vec::with_capacity(9);
    file.take(9).read_to_end(&mut header)?;
    if header.len() < 9 || &header[0..8] != VAULT_MAGIC {
        return Ok(None);
    }
    Ok(Some(header[8]))
}

fn read_strict_bounded_file(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let lstat_meta = verify_strict_existing_file_meta(path)?;
    let (file, fd_meta) = open_regular_file_verified(path, &lstat_meta)?;
    ensure_private_file_permissions(path, &fd_meta)?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut raw)?;
    if raw.len() > max_bytes {
        return Err(StorageError::VaultCorrupted(format!(
            "{label} exceeds {max_bytes} byte limit"
        )));
    }
    Ok(raw)
}

impl SecretStore {
    pub(super) fn read_existing_vault_or_not_found(
        &self,
        ns: &Namespace,
    ) -> Result<VaultPayload, StorageError> {
        if !path_exists_non_symlink(&self.vault_path)? {
            return Err(StorageError::SecretNotFound(ns.to_string()));
        }
        self.read_or_init_vault()
    }

    pub(super) fn read_or_init_vault(&self) -> Result<VaultPayload, StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        if !path_exists_non_symlink(&self.vault_path)? {
            return Ok(VaultPayload::default());
        }
        let raw = read_strict_bounded_file(&self.vault_path, MAX_VAULT_FILE_BYTES, "vault.enc")?;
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
        let plaintext = aead_open_chacha20(&key, nonce_bytes, &aad, ciphertext)
            .or_else(|| {
                let legacy_hash = compute_legacy_dir_hash16(&self.canon_dir);
                if legacy_hash == self.dir_hash16 {
                    None
                } else {
                    let legacy_aad = self.vault_aad_with_hash(&raw[0..41], &legacy_hash);
                    aead_open_chacha20(&key, nonce_bytes, &legacy_aad, ciphertext)
                }
            })
            .ok_or_else(|| {
                StorageError::VaultCorrupted(
                    "vault AEAD authentication failed (corrupted or wrong key)".to_string(),
                )
            })?;
        let payload: VaultPayload = serde_json::from_slice(&plaintext)
            .map_err(|e| StorageError::VaultCorrupted(format!("corrupt vault JSON: {e}")))?;
        Ok(payload)
    }

    pub(super) fn write_vault(&self, payload: &VaultPayload) -> Result<(), StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        reject_symlink_entry(&self.vault_path)?;

        let passphrase = read_vault_passphrase()?;
        let requested_kdf = if passphrase.is_some() {
            KDF_ARGON2ID_PASSPHRASE
        } else {
            KDF_KEY_FILE_HKDF
        };
        if let Some(existing_kdf) = read_existing_vault_kdf(&self.vault_path)?
            && existing_kdf != requested_kdf
        {
            return Err(StorageError::SecretStoreUnavailable(format!(
                "vault KDF {existing_kdf} does not match configured KDF {requested_kdf}; explicit vault migration required"
            )));
        }

        let mut salt = [0u8; 32];
        let mut nonce_bytes = [0u8; 12];
        fill_random(&mut salt, StorageError::SecretStoreUnavailable)?;
        fill_random(&mut nonce_bytes, StorageError::SecretStoreUnavailable)?;

        let (kdf_kind, key) = if let Some(pass) = passphrase {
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

        let ciphertext = aead_seal_chacha20(&key, &nonce_bytes, &aad, &plaintext)
            .ok_or_else(|| StorageError::VaultCorrupted("vault encryption failed".to_string()))?;

        let total_bytes = VAULT_HEADER_LEN + ciphertext.len();
        if total_bytes > MAX_VAULT_FILE_BYTES {
            return Err(StorageError::VaultCorrupted(format!(
                "vault size {total_bytes} exceeds limit {MAX_VAULT_FILE_BYTES}"
            )));
        }

        let mut out = Vec::with_capacity(total_bytes);
        out.extend_from_slice(&header_prefix);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);

        atomic_write_secure(&self.vault_path, &out)?;
        Ok(())
    }

    fn derive_key_from_keyfile(&self, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if !path_exists_non_symlink(&self.vault_key_path)? {
            return Err(StorageError::VaultCorrupted(
                "vault.key missing while vault.enc exists".to_string(),
            ));
        }
        let raw = read_strict_bounded_file(&self.vault_key_path, 32, "vault.key")?;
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
        if path_exists_non_symlink(&self.vault_key_path)? {
            return self.derive_key_from_keyfile(salt);
        }
        let mut master = Zeroizing::new([0u8; 32]);
        fill_random(master.as_mut(), StorageError::SecretStoreUnavailable)?;
        if atomic_write_secure_noclobber(&self.vault_key_path, master.as_ref())? {
            hkdf_expand_vault_key(master.as_ref(), salt)
        } else {
            self.derive_key_from_keyfile(salt)
        }
    }

    fn vault_aad(&self, header_prefix: &[u8]) -> Vec<u8> {
        self.vault_aad_with_hash(header_prefix, &self.dir_hash16)
    }

    fn vault_aad_with_hash(&self, header_prefix: &[u8], dir_hash: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(header_prefix.len() + dir_hash.len() + 16);
        aad.extend_from_slice(b"tdl-storage-vault-v1:");
        aad.extend_from_slice(dir_hash.as_bytes());
        aad.extend_from_slice(header_prefix);
        aad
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

fn read_vault_passphrase() -> Result<Option<Zeroizing<String>>, StorageError> {
    let Some(raw) = std::env::var_os("TDLN_VAULT_PASSPHRASE") else {
        return Ok(None);
    };
    let val = raw.into_string().map_err(|_| {
        StorageError::Domain(tdl_core::CoreError::InvalidConfig(
            "invalid TDLN_VAULT_PASSPHRASE: value is not valid UTF-8".to_string(),
        ))
    })?;
    Ok((!val.is_empty()).then(|| Zeroizing::new(val)))
}

pub(crate) fn aead_seal_chacha20(
    key: &[u8; 32],
    nonce_bytes: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Option<Vec<u8>> {
    let unbound = UnboundKey::new(&aead::CHACHA20_POLY1305, key).ok()?;
    let sealing_key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(*nonce_bytes);
    let mut in_out = Vec::with_capacity(plaintext.len() + aead::CHACHA20_POLY1305.tag_len());
    in_out.extend_from_slice(plaintext);
    if sealing_key
        .seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
        .is_err()
    {
        in_out.zeroize();
        return None;
    }
    Some(in_out)
}

pub(crate) fn aead_open_chacha20(
    key: &[u8; 32],
    nonce_bytes: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    let unbound = UnboundKey::new(&aead::CHACHA20_POLY1305, key).ok()?;
    let opening_key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce_bytes).ok()?;
    let mut in_out = Zeroizing::new(ciphertext.to_vec());
    let plain_len = opening_key
        .open_in_place(nonce, Aad::from(aad), &mut in_out)
        .ok()?
        .len();
    in_out.truncate(plain_len);
    Some(in_out)
}

fn hkdf_expand_vault_key(ikm: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut okm = Zeroizing::new([0u8; 32]);
    prk.expand(&[b"tdl-storage-vault-v1"], hkdf::HKDF_SHA256)
        .and_then(|ok| ok.fill(okm.as_mut()))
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

pub(crate) fn fill_random(
    dest: &mut [u8],
    make_err: fn(String) -> StorageError,
) -> Result<(), StorageError> {
    SystemRandom::new()
        .fill(dest)
        .map_err(|_| make_err("CSPRNG failed".to_string()))
}

/// Hashes the platform-native path encoding so distinct non-UTF-8 directories cannot share a
/// keyring scope. Legacy lossy-hash entries are intentionally not read as a fallback: multiple
/// directories could own the same legacy entry, so doing so would leak credentials across them.
pub(super) fn compute_dir_hash16(canon_dir: &Path) -> String {
    let hash = digest::digest(&digest::SHA256, canon_dir.as_os_str().as_encoded_bytes());
    tdl_protocol::encode_hex_lower(&hash.as_ref()[..8])
}

fn compute_legacy_dir_hash16(canon_dir: &Path) -> String {
    let hash = digest::digest(&digest::SHA256, canon_dir.to_string_lossy().as_bytes());
    tdl_protocol::encode_hex_lower(&hash.as_ref()[..8])
}

#[cfg(all(test, unix))]
mod path_hash_tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    #[test]
    fn non_utf8_directories_have_distinct_keyring_scopes() {
        let first = PathBuf::from(OsString::from_vec(b"/tmp/data-\xff".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/tmp/data-\xfe".to_vec()));
        assert_ne!(compute_dir_hash16(&first), compute_dir_hash16(&second));
        assert_eq!(
            compute_dir_hash16(Path::new("/tmp/data")),
            compute_legacy_dir_hash16(Path::new("/tmp/data"))
        );
    }
}
