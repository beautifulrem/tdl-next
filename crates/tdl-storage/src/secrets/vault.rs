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
    KDF_ARGON2ID_PASSPHRASE, KDF_KEY_FILE_HKDF, VAULT_HEADER_LEN, VAULT_MAGIC, VaultPayload,
};
use crate::error::StorageError;
use crate::fs_sec::{
    atomic_write_secure, atomic_write_secure_noclobber, ensure_secure_dir,
    open_regular_file_nofollow, open_strict_existing_file, path_exists_non_symlink,
    reject_symlink_entry,
};

const MAX_VAULT_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Read-only, non-mutating check of `<data_dir>/vault.enc`'s 9-byte header.
/// Returns `Some(kdf_kind)` when `vault.enc` exists, has valid `VAULT_MAGIC`,
/// and specifies an unrecognized KDF version.
pub(crate) fn inspect_unsupported_vault_kdf(data_dir: &Path) -> Option<u8> {
    let vault_path = data_dir.join(super::VAULT_FILE_NAME);
    if !matches!(path_exists_non_symlink(&vault_path), Ok(true)) {
        return None;
    }
    let (file, _) = open_regular_file_nofollow(&vault_path).ok()?;
    let header = read_vault_header(file).ok()?;
    unsupported_kdf(&header)
}

fn read_vault_header(file: impl std::io::Read) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let mut header = Zeroizing::new(Vec::with_capacity(9));
    file.take(9).read_to_end(&mut header)?;
    Ok(header)
}

fn vault_kdf(header: &[u8]) -> Option<u8> {
    header.strip_prefix(VAULT_MAGIC)?.first().copied()
}

fn unsupported_kdf(header: &[u8]) -> Option<u8> {
    vault_kdf(header).filter(|&kdf| !matches!(kdf, KDF_KEY_FILE_HKDF | KDF_ARGON2ID_PASSPHRASE))
}

fn read_existing_vault_kdf(path: &Path) -> Result<Option<u8>, StorageError> {
    if !path_exists_non_symlink(path)? {
        return Ok(None);
    }
    let header = read_vault_header(open_strict_existing_file(path)?)?;
    Ok(vault_kdf(&header))
}

fn finish_bounded_read(
    file: std::fs::File,
    mut raw: Zeroizing<Vec<u8>>,
    max_bytes: usize,
    label: &str,
) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let remaining = max_bytes.saturating_sub(raw.len()) as u64;
    file.take(remaining.saturating_add(1))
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
        // Check the version before applying either size bound. Continue
        // on the same file handle so the header and body cannot diverge.
        let mut file = open_strict_existing_file(&self.vault_path)?;
        let header = read_vault_header(&mut file)?;
        if let Some(found) = unsupported_kdf(&header) {
            return Err(StorageError::UnsupportedVaultVersion { found });
        }
        let raw = finish_bounded_read(file, header, MAX_VAULT_FILE_BYTES, "vault.enc")?;
        if raw.len() < VAULT_HEADER_LEN + 16 {
            return Err(StorageError::InvalidVaultFile(
                "vault file truncated".to_string(),
            ));
        }
        if &raw[0..8] != VAULT_MAGIC {
            return Err(StorageError::InvalidVaultFile(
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
                    StorageError::SecretStoreUnavailable(
                        "vault requires TDLN_VAULT_PASSPHRASE to unlock".to_string(),
                    )
                })?;
                derive_argon2_key(pass.as_bytes(), salt)?
            }
            other => {
                return Err(StorageError::UnsupportedVaultVersion { found: other });
            }
        };

        let aad = self.vault_aad(&raw[0..41]);
        let plaintext = aead_open_chacha20(&key, nonce_bytes, &aad, ciphertext)
            .or_else(|| {
                let legacy_hash = compute_legacy_dir_hash16(&self.canon_dir);
                if legacy_hash == self.dir_hash16 {
                    None
                } else {
                    let legacy_aad = Self::vault_aad_with_hash(&raw[0..41], &legacy_hash);
                    aead_open_chacha20(&key, nonce_bytes, &legacy_aad, ciphertext)
                }
            })
            .ok_or_else(|| {
                StorageError::VaultCorrupted(
                    "vault AEAD authentication failed (corrupted or wrong key)".to_string(),
                )
            })?;
        let payload: VaultPayload = serde_json::from_slice(&plaintext)
            .map_err(|e| StorageError::InvalidVaultFile(format!("corrupt vault JSON: {e}")))?;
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
        if let Some(existing_kdf) = read_existing_vault_kdf(&self.vault_path)? {
            if !matches!(existing_kdf, KDF_KEY_FILE_HKDF | KDF_ARGON2ID_PASSPHRASE) {
                return Err(StorageError::UnsupportedVaultVersion {
                    found: existing_kdf,
                });
            }
            if existing_kdf != requested_kdf {
                return Err(StorageError::SecretStoreUnavailable(format!(
                    "vault KDF {existing_kdf} does not match configured KDF {requested_kdf}; explicit vault migration required"
                )));
            }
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

    pub(super) fn validate_keyfile_if_present(&self) -> Result<(), StorageError> {
        if !path_exists_non_symlink(&self.vault_key_path)? {
            return Ok(());
        }
        let length = open_strict_existing_file(&self.vault_key_path)?
            .metadata()?
            .len();
        if length != 32 {
            return Err(StorageError::InvalidVaultFile(format!(
                "invalid vault.key length {length} (expected 32)"
            )));
        }
        Ok(())
    }

    fn derive_key_from_keyfile(&self, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if !path_exists_non_symlink(&self.vault_key_path)? {
            return Err(StorageError::SecretStoreUnavailable(
                "vault.key missing while vault.enc exists".to_string(),
            ));
        }
        self.validate_keyfile_if_present()?;
        let file = open_strict_existing_file(&self.vault_key_path)?;
        let raw = finish_bounded_read(file, Zeroizing::default(), 32, "vault.key")?;
        if raw.len() != 32 {
            return Err(StorageError::InvalidVaultFile(format!(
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
        Self::vault_aad_with_hash(header_prefix, &self.dir_hash16)
    }

    fn vault_aad_with_hash(header_prefix: &[u8], dir_hash: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(header_prefix.len() + dir_hash.len() + 16);
        aad.extend_from_slice(b"tdl-storage-vault-v1:");
        aad.extend_from_slice(dir_hash.as_bytes());
        aad.extend_from_slice(header_prefix);
        aad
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

#[cfg(test)]
mod vault_version_tests {
    use super::*;
    use crate::secrets::SecretBackendMode;

    #[test]
    fn unsupported_vault_kdf_returns_typed_error_and_preflight_detects_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let vault_path = tmp.path().join(super::super::VAULT_FILE_NAME);
        let mut raw = Vec::with_capacity(VAULT_HEADER_LEN + 16);
        raw.extend_from_slice(VAULT_MAGIC);
        raw.push(99);
        raw.extend_from_slice(&[0u8; 32 + 12 + 16]);
        atomic_write_secure(&vault_path, &raw).expect("write synthetic vault");

        assert_eq!(inspect_unsupported_vault_kdf(tmp.path()), Some(99));
        assert_eq!(std::fs::read(&vault_path).expect("read vault"), raw);

        let store = SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open secret store");
        let err = store
            .list_account_namespaces()
            .expect_err("kdf 99 must be rejected");
        assert_eq!(err, StorageError::UnsupportedVaultVersion { found: 99 });
        let display = err.to_string().to_ascii_lowercase();
        assert!(!display.contains("corrupted"), "{display}");
        assert!(!display.contains("authentication failed"), "{display}");
        assert_eq!(std::fs::read(&vault_path).expect("read vault after"), raw);

        // The current minimum size is irrelevant to an unknown format.
        atomic_write_secure(&vault_path, &raw[..9]).expect("short versioned header");
        assert_eq!(
            store.list_account_namespaces().expect_err("new layout"),
            StorageError::UnsupportedVaultVersion { found: 99 },
        );

        // A future format can also exceed the current file-size limit.
        let set_size = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&vault_path)
                .expect("vault file")
                .set_len(MAX_VAULT_FILE_BYTES as u64 + 1)
                .expect("extend synthetic vault");
        };
        set_size();
        assert_eq!(inspect_unsupported_vault_kdf(tmp.path()), Some(99));
        assert_eq!(
            store.list_account_namespaces().expect_err("larger layout"),
            StorageError::UnsupportedVaultVersion { found: 99 },
        );
        assert_eq!(
            std::fs::metadata(&vault_path).expect("vault").len(),
            MAX_VAULT_FILE_BYTES as u64 + 1
        );

        raw[8] = KDF_KEY_FILE_HKDF;
        atomic_write_secure(&vault_path, &raw).expect("supported version");
        set_size();
        assert!(matches!(
            store.list_account_namespaces().expect_err("current size limit"),
            StorageError::VaultCorrupted(reason) if reason.contains("exceeds")
        ));
    }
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
