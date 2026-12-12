use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use pbkdf2::pbkdf2_hmac;
use sha1::{Digest as _, Sha1};
use sha2::Sha512;
use tdl_protocol::{aes_ige_decrypt, aes_ige_encrypt, constant_time_eq};
use zeroize::{Zeroize as _, Zeroizing};

use super::{MAX_TDF_FILE_BYTES, STRONG_ITERATIONS_COUNT, TDF_MAGIC};
use crate::error::CoreError;

/// Decoded `TDF$` container file.
#[derive(Clone, PartialEq, Eq)]
pub struct TdfFile {
    pub version: [u8; 4],
    pub data: Vec<u8>,
}

impl std::fmt::Debug for TdfFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TdfFile")
            .field("version", &self.version)
            .field("data_len", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl Drop for TdfFile {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

/// Computes `MD5(data || uint32_le(data.len()) || version[0..4] || "TDF$")`.
pub fn telegram_file_hash(data: &[u8], version: [u8; 4]) -> [u8; 16] {
    let data_len = u32::try_from(data.len()).expect("TDF payload length must fit in u32");
    let mut ctx = md5::Context::new();
    ctx.consume(data);
    ctx.consume(data_len.to_le_bytes());
    ctx.consume(version);
    ctx.consume(TDF_MAGIC);
    ctx.finalize().0
}

/// Encodes a `TDF$` container (`TDF$` || version || data || md5).
pub fn encode_tdf_file(data: &[u8], version: [u8; 4]) -> Vec<u8> {
    let hash = telegram_file_hash(data, version);
    let mut out = Vec::with_capacity(8 + data.len() + 16);
    out.extend_from_slice(&TDF_MAGIC);
    out.extend_from_slice(&version);
    out.extend_from_slice(data);
    out.extend_from_slice(&hash);
    out
}

const _: () = assert!(MAX_TDF_FILE_BYTES <= u32::MAX as usize);

fn decode_tdf_owned(mut raw: Vec<u8>) -> Result<TdfFile, CoreError> {
    debug_assert!(raw.len() <= MAX_TDF_FILE_BYTES);
    if raw.len() < 24 {
        return Err(CoreError::TdataError(format!(
            "TDF file too short ({} bytes)",
            raw.len()
        )));
    }
    if raw[0..4] != TDF_MAGIC {
        return Err(CoreError::TdataError("invalid TDF$ magic".to_string()));
    }
    let mut version = [0u8; 4];
    version.copy_from_slice(&raw[4..8]);
    let data = &raw[8..raw.len() - 16];
    let expected_hash = &raw[raw.len() - 16..];
    let actual_hash = telegram_file_hash(data, version);
    if !constant_time_eq(&actual_hash, expected_hash) {
        return Err(CoreError::TdataError(
            "TDF$ MD5 checksum mismatch".to_string(),
        ));
    }
    raw.truncate(raw.len() - 16);
    raw.drain(..8);
    Ok(TdfFile { version, data: raw })
}

pub(super) enum TdfOpenError {
    Missing(String),
    PathSafety(String),
    Other(CoreError),
}

impl From<TdfOpenError> for CoreError {
    fn from(err: TdfOpenError) -> Self {
        match err {
            TdfOpenError::Missing(name) => Self::Io(format!("no account file found for '{name}'")),
            TdfOpenError::PathSafety(msg) => Self::TdataError(msg),
            TdfOpenError::Other(err) => err,
        }
    }
}

/// Opens `<dir>/<logical_name>{0,1,s}` in exact TDesktop probe order (`0`, `1`, `s`).
pub fn open_tdf_file(dir: &Path, logical_name: &str) -> Result<TdfFile, CoreError> {
    open_tdf_file_checked(dir, logical_name).map_err(CoreError::from)
}

pub(super) fn open_tdf_file_checked(
    dir: &Path,
    logical_name: &str,
) -> Result<TdfFile, TdfOpenError> {
    let mut last_err: Option<CoreError> = None;
    let record_io = |last_err: &mut Option<CoreError>, err: std::io::Error| {
        let should_store = if err.kind() == ErrorKind::NotFound {
            last_err.is_none()
        } else {
            !matches!(last_err, Some(CoreError::TdataError(_)))
        };
        if should_store {
            *last_err = Some(CoreError::Io(err.to_string()));
        }
    };
    let cap = (MAX_TDF_FILE_BYTES as u64).saturating_add(1);
    for suffix in ['0', '1', 's'] {
        let candidate = dir.join(format!("{logical_name}{suffix}"));
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                record_io(&mut last_err, e);
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            return Err(TdfOpenError::PathSafety(format!(
                "refusing symlink TDF$ file '{}'",
                candidate.display()
            )));
        }
        if !meta.is_file() {
            return Err(TdfOpenError::PathSafety(format!(
                "TDF$ path '{}' is not a regular file",
                candidate.display()
            )));
        }
        let file = match fs::File::open(&candidate) {
            Ok(f) => f,
            Err(e) => {
                record_io(&mut last_err, e);
                continue;
            }
        };
        let fd_meta = file
            .metadata()
            .map_err(|e| TdfOpenError::Other(CoreError::Io(e.to_string())))?;
        if !fd_meta.is_file() {
            return Err(TdfOpenError::PathSafety(format!(
                "TDF$ path '{}' is not a regular file",
                candidate.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if (meta.dev(), meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
                return Err(TdfOpenError::PathSafety(format!(
                    "TDF$ path '{}' changed during open (possible symlink swap)",
                    candidate.display()
                )));
            }
        }
        let mut bytes = Vec::new();
        match file.take(cap).read_to_end(&mut bytes) {
            Ok(_) if bytes.len() > MAX_TDF_FILE_BYTES => {
                last_err = Some(CoreError::TdataError(format!(
                    "TDF$ file '{}' exceeds maximum size of {MAX_TDF_FILE_BYTES} bytes",
                    candidate.display()
                )));
            }
            Ok(_) => match decode_tdf_owned(bytes) {
                Ok(tdf) => return Ok(tdf),
                Err(e) => last_err = Some(e),
            },
            Err(e) => {
                if !matches!(last_err, Some(CoreError::TdataError(_))) {
                    last_err = Some(CoreError::Io(e.to_string()));
                }
            }
        }
    }
    Err(match last_err {
        Some(err) => TdfOpenError::Other(err),
        None => TdfOpenError::Missing(logical_name.to_owned()),
    })
}

/// Modern Telegram Desktop KDF:
/// `PBKDF2-HMAC-SHA512(SHA512(salt || passcode || salt), salt, iters, 256)`
/// where `iters = 1` if `passcode.is_empty()` else `100_000`.
pub fn create_local_key(passcode: &[u8], salt: &[u8]) -> Zeroizing<[u8; 256]> {
    let iters = if passcode.is_empty() {
        1
    } else {
        STRONG_ITERATIONS_COUNT
    };
    let mut hasher = Sha512::new();
    hasher.update(salt);
    hasher.update(passcode);
    hasher.update(salt);
    let mut digest = hasher.finalize();
    let mut hash0 = Zeroizing::new([0u8; 64]);
    hash0.copy_from_slice(&digest);
    digest.as_mut_slice().zeroize();

    let mut out = Zeroizing::new([0u8; 256]);
    pbkdf2_hmac::<Sha512>(hash0.as_ref(), salt, iters, out.as_mut());
    out
}

/// Legacy pre-v2.x Telegram Desktop KDF:
/// `PBKDF2-HMAC-SHA1(passcode, salt, iters, 256)` (`iters = 4` if empty else `4000`).
pub fn create_legacy_local_key(passcode: &[u8], salt: &[u8]) -> Zeroizing<[u8; 256]> {
    let iters = if passcode.is_empty() { 4 } else { 4_000 };
    let mut out = Zeroizing::new([0u8; 256]);
    pbkdf2_hmac::<Sha1>(passcode, salt, iters, out.as_mut());
    out
}

fn sha1_zeroizing(parts: &[&[u8]]) -> Zeroizing<[u8; 20]> {
    let mut hasher = Sha1::new();
    for part in parts {
        hasher.update(part);
    }
    let mut digest = hasher.finalize();
    let mut out = Zeroizing::new([0u8; 20]);
    out.copy_from_slice(&digest);
    digest.as_mut_slice().zeroize();
    out
}

/// MTProto 1.0 `OldKeys` with `Server` direction (`x = 8`).
fn derive_mtproto_v1_old_keys_server(
    local_key: &[u8; 256],
    msg_key: &[u8; 16],
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    const X: usize = 8;

    let a = sha1_zeroizing(&[msg_key, &local_key[X..X + 32]]);
    let b = sha1_zeroizing(&[
        &local_key[32 + X..48 + X],
        msg_key,
        &local_key[48 + X..64 + X],
    ]);
    let c = sha1_zeroizing(&[&local_key[64 + X..96 + X], msg_key]);
    let d = sha1_zeroizing(&[msg_key, &local_key[96 + X..128 + X]]);

    let mut aes_key = Zeroizing::new([0u8; 32]);
    aes_key[0..8].copy_from_slice(&a[0..8]);
    aes_key[8..20].copy_from_slice(&b[8..20]);
    aes_key[20..32].copy_from_slice(&c[4..16]);

    let mut aes_iv = Zeroizing::new([0u8; 32]);
    aes_iv[0..12].copy_from_slice(&a[8..20]);
    aes_iv[12..20].copy_from_slice(&b[0..8]);
    aes_iv[20..24].copy_from_slice(&c[16..20]);
    aes_iv[24..32].copy_from_slice(&d[0..8]);

    (aes_key, aes_iv)
}

/// Decrypts an encrypted `tdata` blob (`msg_key[16] || AES-256-IGE(plaintext)`) and verifies `SHA1(plaintext)[0..16] == msg_key`.
pub fn decrypt_local(
    encrypted: &[u8],
    local_key: &[u8; 256],
) -> Result<Zeroizing<Vec<u8>>, CoreError> {
    if encrypted.len() < 16 {
        return Err(CoreError::TdataError(
            "encrypted tdata blob shorter than 16-byte msg_key".to_string(),
        ));
    }
    let msg_key_slice = &encrypted[0..16];
    let ciphertext = &encrypted[16..];
    if !ciphertext.len().is_multiple_of(16) {
        return Err(CoreError::TdataError(format!(
            "encrypted tdata ciphertext length {} is not 16-byte aligned",
            ciphertext.len()
        )));
    }

    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(msg_key_slice);

    let (aes_key, aes_iv) = derive_mtproto_v1_old_keys_server(local_key, &msg_key);
    let mut plaintext = Zeroizing::new(ciphertext.to_vec());
    aes_ige_decrypt(plaintext.as_mut_slice(), &aes_key, &aes_iv)
        .map_err(|e| CoreError::TdataError(e.to_string()))?;

    let digest = Sha1::digest(plaintext.as_slice());
    if !constant_time_eq(&digest[0..16], &msg_key) {
        return Err(CoreError::TdataError(
            "tdata msg_key verification failed (wrong passcode or corrupted data)".to_string(),
        ));
    }

    Ok(plaintext)
}

/// Encrypts a 16-byte-aligned plaintext using MTProto 1.0 `OldKeys(Server)` + AES-256-IGE.
pub fn encrypt_local(plaintext: &[u8], local_key: &[u8; 256]) -> Result<Vec<u8>, CoreError> {
    if !plaintext.len().is_multiple_of(16) {
        return Err(CoreError::TdataError(format!(
            "plaintext length {} must be a multiple of 16",
            plaintext.len()
        )));
    }

    let digest = Sha1::digest(plaintext);
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&digest[0..16]);

    let (aes_key, aes_iv) = derive_mtproto_v1_old_keys_server(local_key, &msg_key);
    let mut out = Vec::with_capacity(16 + plaintext.len());
    out.extend_from_slice(&msg_key);
    out.extend_from_slice(plaintext);
    aes_ige_encrypt(&mut out[16..], &aes_key, &aes_iv)
        .map_err(|e| CoreError::TdataError(e.to_string()))?;

    Ok(out)
}

/// Computes Telegram Desktop's nibble-swapped MD5 uppercase hex digest (32 chars).
pub fn tdesktop_md5(s: &str) -> String {
    let digest = md5::compute(s.as_bytes()).0;
    let mut out = String::with_capacity(32);
    for byte in digest {
        let swapped = byte.rotate_left(4);
        use std::fmt::Write as _;
        let _ = write!(out, "{swapped:02X}");
    }
    out
}

/// Computes the 16-char TDesktop `fileKey` for an account data prefix (`"data"`, `"data#2"`, ...).
pub fn tdesktop_file_key(s: &str) -> String {
    tdesktop_md5(s)[..16].to_string()
}

/// Returns the logical account key prefix (`"data"` for `idx == 0`, `"data#{idx+1}"` for `idx > 0`).
pub fn account_data_prefix(idx: u32) -> String {
    if idx == 0 {
        "data".to_string()
    } else {
        format!("data#{}", u64::from(idx) + 1)
    }
}

/// Computes Telegram's 64-bit `auth_key_id` (`SHA1(auth_key)[12..20]` LE).
pub(super) fn compute_auth_key_id(auth_key: &[u8; 256]) -> i64 {
    let digest = Sha1::digest(auth_key);
    let mut tail = [0u8; 8];
    tail.copy_from_slice(&digest[12..20]);
    i64::from_le_bytes(tail)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn tdf_debug_redacts_decrypted_payload() {
        let file = TdfFile {
            version: [1, 0, 0, 0],
            data: b"secret-session-material".to_vec(),
        };
        let debug = format!("{file:?}");
        assert!(debug.contains("data_len: 23"));
        assert!(!debug.contains("secret-session-material"));
    }

    #[test]
    fn open_tdf_file_preserves_corruption_error_when_later_suffixes_missing() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("key_data0"), b"not-a-valid-tdf").expect("write corrupt");

        let err = open_tdf_file(dir.path(), "key_data").expect_err("corrupt TDF must fail");
        assert!(
            matches!(err, CoreError::TdataError(_)),
            "expected TdataError rather than NotFound from missing later suffix, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_tdf_file_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("real");
        fs::write(&real, encode_tdf_file(b"payload", [1, 0, 0, 0])).expect("write real");
        symlink(&real, dir.path().join("key_datas")).expect("symlink");

        let err = open_tdf_file(dir.path(), "key_data").expect_err("symlink must be rejected");
        assert!(matches!(err, CoreError::TdataError(_)), "got: {err:?}");
    }
}
