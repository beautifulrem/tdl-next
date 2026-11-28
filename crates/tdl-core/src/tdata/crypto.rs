use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use aes::Aes256;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use pbkdf2::pbkdf2_hmac;
use sha1::{Digest as _, Sha1};
use sha2::Sha512;
use zeroize::Zeroizing;

use super::{MAX_TDF_FILE_BYTES, STRONG_ITERATIONS_COUNT, TDF_MAGIC};
use crate::error::CoreError;

/// Decoded `TDF$` container file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdfFile {
    pub version: [u8; 4],
    pub data: Vec<u8>,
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

fn verify_tdf_header_and_hash(raw: &[u8]) -> Result<[u8; 4], CoreError> {
    if raw.len() < 24 {
        return Err(CoreError::TdataError(format!(
            "TDF file too short ({} bytes)",
            raw.len()
        )));
    }
    if raw.len() > MAX_TDF_FILE_BYTES {
        return Err(CoreError::TdataError(format!(
            "TDF file exceeds maximum size of {MAX_TDF_FILE_BYTES} bytes ({} bytes)",
            raw.len()
        )));
    }
    if raw[0..4] != TDF_MAGIC {
        return Err(CoreError::TdataError("invalid TDF$ magic".to_string()));
    }
    let mut version = [0u8; 4];
    version.copy_from_slice(&raw[4..8]);
    let data = &raw[8..raw.len() - 16];
    let _ = u32::try_from(data.len())
        .map_err(|_| CoreError::TdataError("TDF payload exceeds u32::MAX bytes".to_string()))?;
    let expected_hash = &raw[raw.len() - 16..];
    let actual_hash = telegram_file_hash(data, version);
    if !constant_time_eq(&actual_hash, expected_hash) {
        return Err(CoreError::TdataError(
            "TDF$ MD5 checksum mismatch".to_string(),
        ));
    }
    Ok(version)
}

/// Parses and MD5-verifies a `TDF$` container from raw bytes.
pub fn decode_tdf_file(raw: &[u8]) -> Result<TdfFile, CoreError> {
    let version = verify_tdf_header_and_hash(raw)?;
    Ok(TdfFile {
        version,
        data: raw[8..raw.len() - 16].to_vec(),
    })
}

fn decode_tdf_owned(mut raw: Vec<u8>) -> Result<TdfFile, CoreError> {
    let version = verify_tdf_header_and_hash(&raw)?;
    raw.truncate(raw.len() - 16);
    raw.drain(..8);
    Ok(TdfFile { version, data: raw })
}

/// Opens `<dir>/<logical_name>{0,1,s}` in exact TDesktop probe order (`0`, `1`, `s`).
pub fn open_tdf_file(dir: &Path, logical_name: &str) -> Result<TdfFile, CoreError> {
    let mut last_err: Option<CoreError> = None;
    let cap = (MAX_TDF_FILE_BYTES as u64).saturating_add(1);
    for suffix in ['0', '1', 's'] {
        let candidate = dir.join(format!("{logical_name}{suffix}"));
        let file = match fs::File::open(&candidate) {
            Ok(f) => f,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
                last_err = Some(CoreError::Io(e.to_string()));
                continue;
            }
            Err(e) => {
                last_err = Some(CoreError::Io(e.to_string()));
                continue;
            }
        };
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
            Err(e) => last_err = Some(CoreError::Io(e.to_string())),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        CoreError::TdataError(format!("no valid TDF$ file found for '{logical_name}'"))
    }))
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
    let mut hash0_buf = [0u8; 64];
    hash0_buf.copy_from_slice(&hasher.finalize());
    let hash0 = Zeroizing::new(hash0_buf);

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

/// MTProto 1.0 `OldKeys` with `Server` direction (`x = 8`).
fn derive_mtproto_v1_old_keys_server(
    local_key: &[u8; 256],
    msg_key: &[u8; 16],
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    const X: usize = 8;

    let mut sha1_a = Sha1::new();
    sha1_a.update(msg_key);
    sha1_a.update(&local_key[X..X + 32]);
    let a = sha1_a.finalize();

    let mut sha1_b = Sha1::new();
    sha1_b.update(&local_key[32 + X..48 + X]);
    sha1_b.update(msg_key);
    sha1_b.update(&local_key[48 + X..64 + X]);
    let b = sha1_b.finalize();

    let mut sha1_c = Sha1::new();
    sha1_c.update(&local_key[64 + X..96 + X]);
    sha1_c.update(msg_key);
    let c = sha1_c.finalize();

    let mut sha1_d = Sha1::new();
    sha1_d.update(msg_key);
    sha1_d.update(&local_key[96 + X..128 + X]);
    let d = sha1_d.finalize();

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
    let cipher = Aes256::new_from_slice(aes_key.as_ref())
        .map_err(|e| CoreError::TdataError(format!("invalid AES-256 key: {e}")))?;

    let mut plaintext = Zeroizing::new(vec![0u8; ciphertext.len()]);
    let mut c_prev = [0u8; 16];
    let mut m_prev = [0u8; 16];
    c_prev.copy_from_slice(&aes_iv[0..16]);
    m_prev.copy_from_slice(&aes_iv[16..32]);

    for (c_block, p_block) in ciphertext
        .as_chunks::<16>()
        .0
        .iter()
        .zip(plaintext.as_chunks_mut::<16>().0.iter_mut())
    {
        let mut x = [0u8; 16];
        for i in 0..16 {
            x[i] = c_block[i] ^ m_prev[i];
        }
        let mut arr = Array::from(x);
        cipher.decrypt_block(&mut arr);
        for i in 0..16 {
            p_block[i] = arr[i] ^ c_prev[i];
        }
        m_prev = *p_block;
        c_prev = *c_block;
    }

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
    let cipher = Aes256::new_from_slice(aes_key.as_ref())
        .map_err(|e| CoreError::TdataError(format!("invalid AES-256 key: {e}")))?;

    let mut out = Vec::with_capacity(16 + plaintext.len());
    out.extend_from_slice(&msg_key);

    let mut c_prev = [0u8; 16];
    let mut m_prev = [0u8; 16];
    c_prev.copy_from_slice(&aes_iv[0..16]);
    m_prev.copy_from_slice(&aes_iv[16..32]);

    for p_block in plaintext.as_chunks::<16>().0 {
        let mut x = [0u8; 16];
        for i in 0..16 {
            x[i] = p_block[i] ^ c_prev[i];
        }
        let mut arr = Array::from(x);
        cipher.encrypt_block(&mut arr);
        let mut c_block = [0u8; 16];
        for i in 0..16 {
            c_block[i] = arr[i] ^ m_prev[i];
        }
        out.extend_from_slice(&c_block);
        c_prev = c_block;
        m_prev = *p_block;
    }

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
        format!("data#{}", idx + 1)
    }
}

/// Computes Telegram's 64-bit `auth_key_id` (`SHA1(auth_key)[12..20]` LE).
pub fn compute_auth_key_id(auth_key: &[u8; 256]) -> i64 {
    let digest = Sha1::digest(auth_key);
    let mut tail = [0u8; 8];
    tail.copy_from_slice(&digest[12..20]);
    i64::from_le_bytes(tail)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
