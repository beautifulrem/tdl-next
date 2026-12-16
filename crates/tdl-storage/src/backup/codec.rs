use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use super::{BackupManager, BackupOptions, NamespaceBackupBundle};
use crate::error::StorageError;
use crate::fs_sec::{
    atomic_write_user_file, atomic_write_user_file_noclobber, open_regular_file_verified,
    symlink_metadata_stable, validate_file_target_path,
};
use crate::secrets::{aead_open_chacha20, aead_seal_chacha20, derive_argon2_key, fill_random};

/// Native backup JSON bundle format version.
pub const BACKUP_BUNDLE_VERSION: u32 = 1;

/// Default hard cap on uncompressed `.backup.tdln` archive payload (64 MiB).
pub const MAX_BACKUP_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Header magic written at byte 0 of encrypted `.backup.tdln.enc` archives.
const ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"TDLNBK01";
const LEGACY_ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"TDLBK1\0\0";
const ENCRYPTED_BACKUP_HEADER_LEN: usize = 8 + 32 + 12; // magic(8) + salt(32) + nonce(12)
const ENCRYPTED_BACKUP_TAG_LEN: usize = 16;

/// Returns `true` if `prefix` matches the encrypted `.backup.tdln.enc` magic (or legacy `TDLBK1\0\0`).
pub fn has_encrypted_backup_magic(prefix: &[u8; 8]) -> bool {
    prefix == ENCRYPTED_BACKUP_MAGIC || prefix == LEGACY_ENCRYPTED_BACKUP_MAGIC
}

pub(super) fn validate_bundle_version(version: u32) -> Result<(), StorageError> {
    if version != BACKUP_BUNDLE_VERSION {
        return Err(StorageError::BackupFormat(format!(
            "unsupported backup bundle version {version} (expected {BACKUP_BUNDLE_VERSION})"
        )));
    }
    Ok(())
}

impl BackupManager {
    /// Parses and validates a UTF-8 JSON [`NamespaceBackupBundle`].
    pub fn parse_bundle_json(json_bytes: &[u8]) -> Result<NamespaceBackupBundle, StorageError> {
        let bundle: NamespaceBackupBundle = serde_json::from_slice(json_bytes)
            .map_err(|e| StorageError::BackupFormat(format!("invalid backup JSON: {e}")))?;
        validate_bundle_version(bundle.version)?;
        Ok(bundle)
    }

    /// Serializes a [`NamespaceBackupBundle`] into UTF-8 JSON bytes.
    fn encode_bundle_json(bundle: &NamespaceBackupBundle) -> Result<Vec<u8>, StorageError> {
        validate_bundle_version(bundle.version)?;
        serde_json::to_vec(bundle)
            .map_err(|e| StorageError::BackupFormat(format!("failed to encode backup JSON: {e}")))
    }

    /// Checks the header without decoding the archive or opening the destination store.
    pub fn is_encrypted(path: &Path) -> Result<bool, StorageError> {
        let (_, _, magic) = open_archive(path)?;
        Ok(magic.is_some())
    }

    /// Reads a `.backup.tdln` (raw zstd) or encrypted `.backup.tdln.enc` archive
    /// with strict bounded zstd decompression (`max_uncompressed_bytes`).
    pub fn read_backup(
        path: &Path,
        passphrase: Option<&str>,
        max_uncompressed_bytes: usize,
    ) -> Result<NamespaceBackupBundle, StorageError> {
        let cap_bytes = max_uncompressed_bytes.min(MAX_BACKUP_UNCOMPRESSED_BYTES);
        let (mut file, file_len, magic) = open_archive(path)?;
        if let Some(prefix) = magic {
            decrypt_and_decompress(&mut file, file_len, &prefix, passphrase, cap_bytes)
        } else {
            let max_compressed =
                zstd::compress_bound(cap_bytes).max(cap_bytes.saturating_add(1024));
            if file_len > max_compressed as u64 {
                return Err(StorageError::BackupTooLarge {
                    limit_bytes: cap_bytes,
                });
            }
            file.seek(SeekFrom::Start(0))?;
            decompress_bounded_zstd(file.take(max_compressed as u64), cap_bytes)
        }
    }

    /// Writes a backup archive atomically with `0o600` file permissions without altering parent
    /// directory permissions. The uncompressed JSON must fit within [`MAX_BACKUP_UNCOMPRESSED_BYTES`].
    pub fn write_backup(
        bundle: &NamespaceBackupBundle,
        dst: &Path,
        options: &BackupOptions,
    ) -> Result<(), StorageError> {
        validate_file_target_path(dst)?;
        atomic_write_user_file(dst, &Self::archive_bytes(bundle, options)?)
    }

    /// Publishes a timestamped archive without replacing a previous backup.
    /// A collision adds a sequence number before the full archive suffix.
    pub fn write_backup_unique(
        bundle: &NamespaceBackupBundle,
        dst: &Path,
        options: &BackupOptions,
    ) -> Result<PathBuf, StorageError> {
        validate_file_target_path(dst)?;
        let (stamp, suffix) = dst
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|name| name.split_once('.'))
            .ok_or_else(|| StorageError::UnsafePath("expected a timestamped backup name".into()))?;
        let bytes = Self::archive_bytes(bundle, options)?;
        let mut candidate = dst.to_owned();
        let mut sequence = 0u64;
        loop {
            // The preliminary check avoids rewriting large archives for occupied
            // names. The atomic publish also handles writers racing this check.
            if !candidate.try_exists()? && atomic_write_user_file_noclobber(&candidate, &bytes)? {
                return Ok(candidate);
            }
            sequence += 1;
            candidate = dst.with_file_name(format!("{stamp}-{sequence}.{suffix}"));
        }
    }

    fn archive_bytes(
        bundle: &NamespaceBackupBundle,
        options: &BackupOptions,
    ) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let json = Zeroizing::new(Self::encode_bundle_json(bundle)?);
        if json.len() > MAX_BACKUP_UNCOMPRESSED_BYTES {
            return Err(StorageError::BackupTooLarge {
                limit_bytes: MAX_BACKUP_UNCOMPRESSED_BYTES,
            });
        }
        let level = if options.compression_level == 0 {
            3
        } else {
            options.compression_level.clamp(1, 22)
        };
        let compressed = Zeroizing::new(
            zstd::bulk::compress(&json, level)
                .map_err(|e| StorageError::Io(format!("zstd compression failed: {e}")))?,
        );

        if let Some(ref pass) = options.passphrase {
            if pass.trim().is_empty() {
                return Err(StorageError::BackupAuthFailed);
            }
            encrypt_compressed_backup(&compressed, pass.as_bytes()).map(Zeroizing::new)
        } else {
            Ok(compressed)
        }
    }
}

fn open_archive(path: &Path) -> Result<(File, u64, Option<[u8; 8]>), StorageError> {
    let meta = symlink_metadata_stable(path)?;
    if meta.file_type().is_symlink() {
        return Err(StorageError::UnsafePath(format!(
            "refusing symlink at '{}'",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(StorageError::BackupFormat(format!(
            "backup '{}' is not a regular file",
            path.display()
        )));
    }
    let (mut file, meta) = open_regular_file_verified(path, &meta)?;
    let mut prefix = [0; 8];
    let magic = match file.read_exact(&mut prefix) {
        Ok(()) => has_encrypted_backup_magic(&prefix).then_some(prefix),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => None,
        Err(e) => return Err(e.into()),
    };
    Ok((file, meta.len(), magic))
}

fn decrypt_and_decompress(
    file: &mut File,
    file_len: u64,
    prefix: &[u8; 8],
    passphrase: Option<&str>,
    cap_bytes: usize,
) -> Result<NamespaceBackupBundle, StorageError> {
    let pass = passphrase
        .filter(|s| !s.is_empty())
        .ok_or(StorageError::BackupAuthFailed)?;
    let total_hdr_rest = ENCRYPTED_BACKUP_HEADER_LEN - prefix.len();
    let max_encrypted_rest =
        (total_hdr_rest + zstd::compress_bound(cap_bytes) + ENCRYPTED_BACKUP_TAG_LEN)
            .max(cap_bytes + 1024);
    if file_len > (prefix.len() as u64).saturating_add(max_encrypted_rest as u64) {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: cap_bytes,
        });
    }
    let mut rest = Vec::new();
    file.by_ref()
        .take((max_encrypted_rest as u64).saturating_add(1))
        .read_to_end(&mut rest)?;
    if rest.len() > max_encrypted_rest {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: cap_bytes,
        });
    }
    if rest.len() < total_hdr_rest + ENCRYPTED_BACKUP_TAG_LEN {
        return Err(StorageError::BackupAuthFailed);
    }
    let salt = &rest[0..32];
    let nonce_bytes = &rest[32..44];
    let ciphertext = &rest[44..];
    let key = derive_argon2_key(pass.as_bytes(), salt)?;
    let aad = encrypted_backup_aad(prefix, salt);
    let compressed = aead_open_chacha20(&key, nonce_bytes, &aad, ciphertext)
        .ok_or(StorageError::BackupAuthFailed)?;
    decompress_bounded_zstd(std::io::Cursor::new(&compressed[..]), cap_bytes)
}

fn encrypt_compressed_backup(compressed: &[u8], pass: &[u8]) -> Result<Vec<u8>, StorageError> {
    let mut salt = [0u8; 32];
    let mut nonce_bytes = [0u8; 12];
    fill_random(&mut salt, StorageError::Io)?;
    fill_random(&mut nonce_bytes, StorageError::Io)?;
    let key = derive_argon2_key(pass, &salt)?;
    let aad = encrypted_backup_aad(ENCRYPTED_BACKUP_MAGIC, &salt);
    let ciphertext = aead_seal_chacha20(&key, &nonce_bytes, &aad, compressed)
        .ok_or(StorageError::BackupAuthFailed)?;

    let mut out = Vec::with_capacity(ENCRYPTED_BACKUP_HEADER_LEN + ciphertext.len());
    out.extend_from_slice(ENCRYPTED_BACKUP_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

fn encrypted_backup_aad(magic: &[u8; 8], salt: &[u8]) -> [u8; 40] {
    let mut aad = [0u8; 40];
    aad[..8].copy_from_slice(magic);
    aad[8..].copy_from_slice(salt);
    aad
}

fn decompress_bounded_zstd<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<NamespaceBackupBundle, StorageError> {
    let decoder = zstd::stream::Decoder::new(reader)
        .map_err(|e| StorageError::BackupFormat(format!("invalid zstd stream: {e}")))?;
    let mut buf = Zeroizing::new(Vec::new());
    decoder
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| StorageError::BackupFormat(format!("zstd decompression failed: {e}")))?;
    if buf.len() > max_bytes {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: max_bytes,
        });
    }
    BackupManager::parse_bundle_json(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_backup_preserves_parent_dir_mode_and_allows_symlinked_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("exports");
        std::fs::create_dir(&out_dir).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        let bundle = BackupManager::parse_bundle_json(br#"{"version": 1, "namespaces": {}}"#)
            .expect("bundle");
        let opts = BackupOptions::default();
        let dst = out_dir.join("out.backup.tdln");
        BackupManager::write_backup(&bundle, &dst, &opts).expect("write backup");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let parent_mode = std::fs::metadata(&out_dir)
                .expect("parent meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o755, "parent dir mode must not be tightened");
            let file_mode = std::fs::metadata(&dst)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "backup file must remain 0600");

            let sym_dir = dir.path().join("tmp-link");
            std::os::unix::fs::symlink(&out_dir, &sym_dir).expect("symlink dir");
            let sym_dst = sym_dir.join("via-symlink.backup.tdln");
            BackupManager::write_backup(&bundle, &sym_dst, &opts)
                .expect("symlinked ancestor dir must be allowed");

            let sym_file = out_dir.join("target-link.backup.tdln");
            std::os::unix::fs::symlink(&dst, &sym_file).expect("symlink file");
            assert!(
                BackupManager::write_backup(&bundle, &sym_file, &opts).is_err(),
                "symlink at target file must still be rejected"
            );
        }
    }

    #[test]
    fn encryption_probe_recognizes_both_complete_headers_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("archive");
        assert!(BackupManager::is_encrypted(&path).is_err());
        for prefix in [ENCRYPTED_BACKUP_MAGIC, LEGACY_ENCRYPTED_BACKUP_MAGIC] {
            for len in 0..=prefix.len() {
                std::fs::write(&path, &prefix[..len]).expect("write prefix");
                assert_eq!(
                    BackupManager::is_encrypted(&path).expect("probe"),
                    len == prefix.len()
                );
            }
        }
        std::fs::write(&path, b"plain zstd").expect("write unrelated header");
        assert!(!BackupManager::is_encrypted(&path).expect("probe"));
    }

    #[test]
    fn read_backup_rejects_oversized_encrypted_file_upfront() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("huge.backup.tdln");
        let mut f = File::create(&path).expect("create");
        f.write_all(ENCRYPTED_BACKUP_MAGIC).expect("write magic");
        f.set_len(100 * 1024 * 1024).expect("set sparse len");
        drop(f);

        let err = BackupManager::read_backup(&path, Some("passphrase"), 64)
            .expect_err("oversized encrypted backup must fail");
        assert!(matches!(
            err,
            StorageError::BackupTooLarge { limit_bytes: 64 }
        ));
    }
}
