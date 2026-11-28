use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use aes::Aes256;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use pbkdf2::pbkdf2_hmac;
use sha1::{Digest as _, Sha1};
use sha2::Sha512;
use zeroize::{Zeroize, Zeroizing};

use crate::config::home_dir;
use crate::error::CoreError;

/// Telegram Desktop `TDF$` file magic header.
pub const TDF_MAGIC: [u8; 4] = *b"TDF$";

/// `dbiMtpAuthorization` tag (`0x4b` = 75).
pub const DBI_MTP_AUTHORIZATION: u32 = 0x4b;

/// Tag indicating 64-bit user IDs follow (`0xffff_ffff_ffff_ffff`).
pub const WIDE_IDS_TAG: u64 = u64::MAX;

/// Salt length in `key_data`.
pub const LOCAL_ENCRYPT_SALT_SIZE: usize = 32;

/// Strong PBKDF2 iteration count when passcode is non-empty.
pub const STRONG_ITERATIONS_COUNT: u32 = 100_000;

/// Hard upper bound (16 MiB) when reading untrusted `TDF$` files from disk.
pub const MAX_TDF_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum DCs/accounts sanity bounds when decoding untrusted files.
const MAX_ACCOUNTS_COUNT: u32 = 1024;
const MAX_KEYS_COUNT: u32 = 256;
const MAX_DC_OPTIONS_COUNT: i32 = 1024;

/// Operating system selector for testable `tdata` path discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    MacOs,
    Linux,
    Windows,
    Other,
}

impl TargetOs {
    /// Returns the compile-time host OS.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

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

/// Cursor for big-endian `QDataStream` records used in `tdata` files.
struct QtReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> QtReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CoreError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| CoreError::TdataError("QDataStream offset overflow".to_string()))?;
        if end > self.buf.len() {
            return Err(CoreError::TdataError(format!(
                "unexpected EOF reading {n} bytes at offset {} (len {})",
                self.pos,
                self.buf.len()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u32_be(&mut self) -> Result<u32, CoreError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i32_be(&mut self) -> Result<i32, CoreError> {
        let b = self.take(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64_be(&mut self) -> Result<u64, CoreError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_array_be(&mut self) -> Result<&'a [u8], CoreError> {
        let len = self.read_u32_be()?;
        if len == u32::MAX {
            return Ok(&[]);
        }
        self.take(len as usize)
    }

    fn read_sub_array_be(&mut self) -> Result<QtReader<'a>, CoreError> {
        let bytes = self.read_array_be()?;
        Ok(QtReader::new(bytes))
    }

    fn read_string_bytes(&mut self) -> Result<String, CoreError> {
        let bytes = self.read_array_be()?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Decoded `key_data` contents (local encryption key + account index list).
pub struct TdataKeyData {
    pub local_key: Zeroizing<[u8; 256]>,
    pub account_indices: Vec<u32>,
}

impl fmt::Debug for TdataKeyData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TdataKeyData")
            .field("local_key", &"[REDACTED]")
            .field("account_indices", &self.account_indices)
            .finish()
    }
}

/// Decodes and decrypts `key_data` (`TDF$` payload) with `passcode`, trying modern SHA-512 KDF
/// first and falling back to legacy SHA-1 KDF if decryption fails.
pub fn parse_key_data(tdf: &TdfFile, passcode: &[u8]) -> Result<TdataKeyData, CoreError> {
    let mut reader = QtReader::new(&tdf.data);
    let salt = reader.read_array_be()?;
    if salt.len() != LOCAL_ENCRYPT_SALT_SIZE {
        return Err(CoreError::TdataError(format!(
            "invalid key_data salt length {} (expected {LOCAL_ENCRYPT_SALT_SIZE})",
            salt.len()
        )));
    }
    let key_encrypted = reader.read_array_be()?;
    let info_encrypted = reader.read_array_be()?;

    let modern_pass_key = create_local_key(passcode, salt);
    let key_inner = match decrypt_local(key_encrypted, &modern_pass_key) {
        Ok(plain) => plain,
        Err(modern_err) => {
            let legacy_pass_key = create_legacy_local_key(passcode, salt);
            decrypt_local(key_encrypted, &legacy_pass_key).map_err(|_| modern_err)?
        }
    };

    if key_inner.len() < 4 {
        return Err(CoreError::TdataError(
            "key_inner shorter than 4-byte LE header".to_string(),
        ));
    }
    let inner_len = u32::from_le_bytes([key_inner[0], key_inner[1], key_inner[2], key_inner[3]]);
    if inner_len == u32::MAX
        || (inner_len as usize) < 256
        || 4usize + (inner_len as usize) > key_inner.len()
    {
        return Err(CoreError::TdataError(format!(
            "invalid key_inner length {inner_len} (total {})",
            key_inner.len()
        )));
    }
    let mut local_key = Zeroizing::new([0u8; 256]);
    local_key.copy_from_slice(&key_inner[4..4 + 256]);

    let info_decrypted = decrypt_local(info_encrypted, &local_key)?;
    if info_decrypted.len() < 4 {
        return Err(CoreError::TdataError(
            "info_decrypted shorter than 4-byte LE header".to_string(),
        ));
    }
    let mut info_reader = QtReader::new(&info_decrypted[4..]);
    let count = info_reader.read_u32_be()?;
    if count > MAX_ACCOUNTS_COUNT {
        return Err(CoreError::TdataError(format!(
            "account count {count} exceeds limit {MAX_ACCOUNTS_COUNT}"
        )));
    }
    let mut account_indices = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let idx = info_reader.read_u32_be()?;
        if !account_indices.contains(&idx) {
            account_indices.push(idx);
        }
    }

    Ok(TdataKeyData {
        local_key,
        account_indices,
    })
}

/// 256-byte MTProto authorization key with zeroization and redacted `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct TdataAuthKey(Zeroizing<[u8; 256]>);

impl TdataAuthKey {
    /// Wraps a 256-byte key.
    pub fn new(bytes: [u8; 256]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Returns the raw 256-byte key slice.
    pub fn as_bytes(&self) -> &[u8; 256] {
        &self.0
    }

    /// Computes Telegram's 64-bit `auth_key_id`.
    pub fn key_id(&self) -> i64 {
        compute_auth_key_id(&self.0)
    }
}

impl Zeroize for TdataAuthKey {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for TdataAuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TdataAuthKey")
            .field("key_id", &format_args!("{:#018x}", self.key_id()))
            .field("key", &"[REDACTED]")
            .finish()
    }
}

/// Decoded `MTPAuthorization` payload for one Telegram Desktop account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdataAuthorization {
    pub user_id: u64,
    pub main_dc: i32,
    pub keys: BTreeMap<i32, TdataAuthKey>,
}

/// Parses `MTPAuthorization` from a `QDataStream` payload (after skipping the 4-byte LE header).
pub fn parse_mtp_authorization_body(body: &[u8]) -> Result<TdataAuthorization, CoreError> {
    let mut r = QtReader::new(body);
    let dbi_id = r.read_u32_be()?;
    if dbi_id != DBI_MTP_AUTHORIZATION {
        return Err(CoreError::TdataError(format!(
            "unexpected DBI id 0x{dbi_id:x} (expected 0x{DBI_MTP_AUTHORIZATION:x})"
        )));
    }
    let _main_length = r.read_u32_be()?;
    let legacy_user_id = r.read_u32_be()?;
    let legacy_main_dc = r.read_u32_be()?;

    let (user_id, main_dc) =
        if (((legacy_user_id as u64) << 32) | (legacy_main_dc as u64)) == WIDE_IDS_TAG {
            let uid = r.read_u64_be()?;
            let dc = r.read_i32_be()?;
            (uid, dc)
        } else {
            (u64::from(legacy_user_id), legacy_main_dc as i32)
        };

    let keys_count = r.read_u32_be()?;
    if keys_count > MAX_KEYS_COUNT {
        return Err(CoreError::TdataError(format!(
            "MTPAuthorization keys_count {keys_count} exceeds limit {MAX_KEYS_COUNT}"
        )));
    }

    let mut keys = BTreeMap::new();
    for _ in 0..keys_count {
        let dc_id = r.read_i32_be()?;
        let key_slice = r.take(256)?;
        let mut key_arr = [0u8; 256];
        key_arr.copy_from_slice(key_slice);
        keys.insert(dc_id, TdataAuthKey::new(key_arr));
    }

    Ok(TdataAuthorization {
        user_id,
        main_dc,
        keys,
    })
}

/// Decodes an account's `<file_key>{0,1,s}` `TDF$` container.
pub fn parse_mtp_authorization(
    tdf: &TdfFile,
    local_key: &[u8; 256],
) -> Result<TdataAuthorization, CoreError> {
    let mut outer = QtReader::new(&tdf.data);
    let encrypted = outer.read_array_be()?;
    let decrypted = decrypt_local(encrypted, local_key)?;
    if decrypted.len() < 4 {
        return Err(CoreError::TdataError(
            "MTPAuthorization decrypted payload shorter than 4-byte LE header".to_string(),
        ));
    }
    parse_mtp_authorization_body(&decrypted[4..])
}

/// Parsed DC option from Telegram Desktop's `MTPConfig`.
#[derive(Clone, PartialEq, Eq)]
pub struct TdataDcOption {
    pub id: i32,
    pub flags: u32,
    pub port: i32,
    pub ip: String,
    pub secret: Vec<u8>,
}

impl TdataDcOption {
    pub const fn ipv6(&self) -> bool {
        (self.flags & (1 << 0)) != 0
    }
    pub const fn media_only(&self) -> bool {
        (self.flags & (1 << 1)) != 0
    }
    pub const fn tcpo_only(&self) -> bool {
        (self.flags & (1 << 2)) != 0
    }
    pub const fn cdn(&self) -> bool {
        (self.flags & (1 << 3)) != 0
    }
    pub const fn is_static(&self) -> bool {
        (self.flags & (1 << 4)) != 0
    }
}

impl fmt::Debug for TdataDcOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TdataDcOption")
            .field("id", &self.id)
            .field("flags", &self.flags)
            .field("port", &self.port)
            .field("ip", &self.ip)
            .field(
                "secret",
                &if self.secret.is_empty() {
                    "none"
                } else {
                    "[REDACTED]"
                },
            )
            .finish()
    }
}

/// Parsed `MTPConfig` stored in `<tdata>/<file_key>/config{0,1,s}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdataMtpConfig {
    pub is_test: bool,
    pub dc_options: Vec<TdataDcOption>,
    pub internal_links_domain: String,
    pub web_file_dc_id: i32,
    pub txt_domain_string: String,
    pub caption_length_max: i32,
}

/// Parses a single `MTPDCOption` record at `version`.
pub fn parse_mtp_dc_option_bytes(bytes: &[u8], version: i32) -> Result<TdataDcOption, CoreError> {
    let mut r = QtReader::new(bytes);
    parse_mtp_dc_option_reader(&mut r, version)
}

fn parse_mtp_dc_option_reader(
    r: &mut QtReader<'_>,
    version: i32,
) -> Result<TdataDcOption, CoreError> {
    let id = r.read_i32_be()?;
    let flags = r.read_u32_be()?;
    let port = r.read_i32_be()?;
    let ip = r.read_string_bytes()?;
    if ip.len() > 45 {
        return Err(CoreError::TdataError(format!(
            "DCOption IP too long ({} > 45)",
            ip.len()
        )));
    }
    let secret = if version > 0 {
        let s = r.read_array_be()?;
        if s.len() > 32 {
            return Err(CoreError::TdataError(format!(
                "DCOption secret too long ({} > 32)",
                s.len()
            )));
        }
        s.to_vec()
    } else {
        Vec::new()
    };

    Ok(TdataDcOption {
        id,
        flags,
        port,
        ip,
        secret,
    })
}

/// Parses `MTPConfig` from `<tdata>/<file_key>/config{0,1,s}`.
pub fn parse_mtp_config(tdf: &TdfFile, local_key: &[u8; 256]) -> Result<TdataMtpConfig, CoreError> {
    let mut outer = QtReader::new(&tdf.data);
    let encrypted = outer.read_array_be()?;
    let decrypted = decrypt_local(encrypted, local_key)?;
    if decrypted.len() < 4 {
        return Err(CoreError::TdataError(
            "MTPConfig decrypted payload shorter than 4-byte LE header".to_string(),
        ));
    }
    let mut root = QtReader::new(&decrypted[4..]);
    let mut cfg = root.read_sub_array_be()?;

    let version = cfg.read_i32_be()?;
    if version != 1 {
        return Err(CoreError::TdataError(format!(
            "unsupported MTPConfig version {version}"
        )));
    }
    let env = cfg.read_i32_be()?;
    if env != 0 && env != 1 {
        return Err(CoreError::TdataError(format!(
            "invalid MTPConfig environment {env}"
        )));
    }

    let mut dc_reader = cfg.read_sub_array_be()?;
    let minus_version = dc_reader.read_i32_be()?;
    let (dc_ver, count) = if minus_version < 0 {
        let ver = minus_version.checked_neg().ok_or_else(|| {
            CoreError::TdataError("invalid DCOptions minus_version overflow".to_string())
        })?;
        (ver, dc_reader.read_i32_be()?)
    } else {
        (0, minus_version)
    };
    if !(0..=MAX_DC_OPTIONS_COUNT).contains(&count) {
        return Err(CoreError::TdataError(format!(
            "invalid DCOptions count {count}"
        )));
    }
    let mut dc_options = Vec::with_capacity(count as usize);
    for _ in 0..count {
        dc_options.push(parse_mtp_dc_option_reader(&mut dc_reader, dc_ver)?);
    }

    // 14 i32/u32 fields before internalLinksDomain
    for _ in 0..14 {
        let _ = cfg.read_i32_be()?;
    }
    let _revoke_private_inbox = cfg.read_u32_be()?;
    for _ in 0..4 {
        let _ = cfg.read_i32_be()?;
    }
    let internal_links_domain = cfg.read_string_bytes()?;
    for _ in 0..5 {
        let _ = cfg.read_i32_be()?;
    }
    let web_file_dc_id = cfg.read_i32_be()?;
    let txt_domain_string = cfg.read_string_bytes()?;
    let _phone_calls_enabled = cfg.read_u32_be()?;
    let _blocked_mode = cfg.read_u32_be()?;
    let caption_length_max = cfg.read_i32_be()?;

    Ok(TdataMtpConfig {
        is_test: env == 1,
        dc_options,
        internal_links_domain,
        web_file_dc_id,
        txt_domain_string,
        caption_length_max,
    })
}

/// Decrypted Telegram Desktop account extracted from `tdata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdataAccount {
    pub index: u32,
    pub file_key: String,
    pub authorization: TdataAuthorization,
    pub config: Option<TdataMtpConfig>,
}

impl TdataAccount {
    /// Returns the authorization key for `authorization.main_dc`, if present.
    pub fn main_auth_key(&self) -> Option<&TdataAuthKey> {
        self.authorization.keys.get(&self.authorization.main_dc)
    }
}

/// Clean-room reader/decrypter for Telegram Desktop `tdata` directories.
#[derive(Debug, Clone, Copy, Default)]
pub struct TdataReader;

impl TdataReader {
    /// Reads and decrypts all accounts from a Telegram Desktop `tdata` directory.
    pub fn read_dir(tdata_dir: &Path, passcode: &[u8]) -> Result<Vec<TdataAccount>, CoreError> {
        let key_tdf = open_tdf_file(tdata_dir, "key_data")?;
        let key_data = parse_key_data(&key_tdf, passcode)?;

        let mut accounts = Vec::with_capacity(key_data.account_indices.len());
        for idx in key_data.account_indices {
            let prefix = account_data_prefix(idx);
            let file_key = tdesktop_file_key(&prefix);
            let auth_tdf = open_tdf_file(tdata_dir, &file_key)?;
            let authorization = parse_mtp_authorization(&auth_tdf, &key_data.local_key)?;

            let config_dir = tdata_dir.join(&file_key);
            let config = open_tdf_file(&config_dir, "config")
                .ok()
                .and_then(|cfg_tdf| parse_mtp_config(&cfg_tdf, &key_data.local_key).ok());

            accounts.push(TdataAccount {
                index: idx,
                file_key,
                authorization,
                config,
            });
        }
        Ok(accounts)
    }
}

/// Discovers candidate Telegram Desktop `tdata` directories for the current OS.
pub fn discover_tdata_paths() -> Vec<PathBuf> {
    let home = home_dir();
    let appdata = std::env::var_os("APPDATA")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    discover_tdata_paths_for(
        TargetOs::current(),
        home.as_deref(),
        appdata.as_deref(),
        xdg.as_deref(),
    )
}

/// Cross-platform `tdata` directory discovery (fixes Go `tpath_linux.go:32` literal `~` snap glob bug).
pub fn discover_tdata_paths_for(
    os: TargetOs,
    home: Option<&Path>,
    appdata: Option<&Path>,
    xdg_data_home: Option<&Path>,
) -> Vec<PathBuf> {
    match os {
        TargetOs::MacOs => home
            .map(|h| {
                vec![append_tdata(
                    h.join("Library/Application Support/Telegram Desktop"),
                )]
            })
            .unwrap_or_default(),
        TargetOs::Linux => {
            let mut paths = Vec::new();
            if let Some(h) = home {
                let legacy_root = h.join(".TelegramDesktop");
                let legacy_tdata = append_tdata(legacy_root);
                if has_any_settings_file(&legacy_tdata) {
                    return vec![legacy_tdata];
                }
                paths.push(append_tdata(h.join(".local/share/Telegram Desktop")));
                paths.push(append_tdata(h.join(".local/share/KotatogramDesktop")));
                paths.push(append_tdata(h.join(".local/share/64Gram")));
                paths.push(append_tdata(h.join(".local/share/TelegramDesktop")));

                // Fix Go `tpath_linux.go:32`: expand `<home>/snap/telegram-desktop/*/...` cleanly
                let snap_base = h.join("snap/telegram-desktop");
                if let Ok(entries) = fs::read_dir(&snap_base) {
                    let mut snap_entries: Vec<PathBuf> = entries
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| append_tdata(e.path().join(".local/share/TelegramDesktop")))
                        .collect();
                    snap_entries.sort();
                    paths.extend(snap_entries);
                }

                // Flatpak candidate
                paths.push(append_tdata(
                    h.join(".var/app/org.telegram.desktop/data/TelegramDesktop"),
                ));
            }
            if let Some(xdg) = xdg_data_home {
                let candidate = append_tdata(xdg.join("TelegramDesktop"));
                if !paths.contains(&candidate) {
                    paths.push(candidate);
                }
            }
            paths
        }
        TargetOs::Windows => {
            let Some(app) = appdata else {
                return Vec::new();
            };
            vec![
                append_tdata(app.join("Telegram Desktop")),
                append_tdata(app.join("Telegram Desktop UWP")),
            ]
        }
        TargetOs::Other => Vec::new(),
    }
}

fn append_tdata(p: PathBuf) -> PathBuf {
    if p.file_name().is_some_and(|n| n == "tdata") {
        p
    } else {
        p.join("tdata")
    }
}

fn has_any_settings_file(tdata_dir: &Path) -> bool {
    ['0', '1', 's']
        .iter()
        .any(|suf| tdata_dir.join(format!("settings{suf}")).is_file())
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

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        assert!(s.len().is_multiple_of(2));
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    fn hex_encode(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    fn write_array_be(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }

    fn wrap_inner_le_padded(payload: &[u8]) -> Vec<u8> {
        let raw_len = 4 + payload.len();
        let padded_len = raw_len.div_ceil(16) * 16;
        let mut out = vec![0u8; padded_len];
        // Note: gotd's readArray(..., LE) checks `4 + len_le <= total` and `len_le >= 256` for key_inner
        let inner_len = (padded_len - 4) as u32;
        out[0..4].copy_from_slice(&inner_len.to_le_bytes());
        out[4..4 + payload.len()].copy_from_slice(payload);
        out
    }

    struct SyntheticAccountSpec {
        idx: u32,
        user_id: u64,
        main_dc: i32,
        keys: Vec<(i32, [u8; 256])>,
    }

    fn write_synthetic_tdata(dir: &Path, passcode: &[u8], accounts: &[SyntheticAccountSpec]) {
        let salt = [0x42u8; LOCAL_ENCRYPT_SALT_SIZE];
        let passcode_key = create_local_key(passcode, &salt);
        let local_key = create_local_key(b"synthetic_local_master", &salt);

        let key_inner = wrap_inner_le_padded(local_key.as_slice());
        let key_encrypted = encrypt_local(&key_inner, &passcode_key).expect("encrypt key");

        let mut info_payload = Vec::new();
        info_payload.extend_from_slice(&(accounts.len() as u32).to_be_bytes());
        for acc in accounts {
            info_payload.extend_from_slice(&acc.idx.to_be_bytes());
        }
        let info_inner = wrap_inner_le_padded(&info_payload);
        let info_encrypted = encrypt_local(&info_inner, &local_key).expect("encrypt info");

        let mut key_data_buf = Vec::new();
        write_array_be(&mut key_data_buf, &salt);
        write_array_be(&mut key_data_buf, &key_encrypted);
        write_array_be(&mut key_data_buf, &info_encrypted);
        fs::write(
            dir.join("key_datas"),
            encode_tdf_file(&key_data_buf, [1, 0, 0, 0]),
        )
        .expect("write key_datas");

        for acc in accounts {
            let mut auth_body = Vec::new();
            auth_body.extend_from_slice(&DBI_MTP_AUTHORIZATION.to_be_bytes());
            auth_body.extend_from_slice(&0u32.to_be_bytes()); // mainLength
            auth_body.extend_from_slice(&u32::MAX.to_be_bytes()); // legacyUserId
            auth_body.extend_from_slice(&u32::MAX.to_be_bytes()); // legacyMainDcId
            auth_body.extend_from_slice(&acc.user_id.to_be_bytes());
            auth_body.extend_from_slice(&(acc.main_dc as u32).to_be_bytes());
            auth_body.extend_from_slice(&(acc.keys.len() as u32).to_be_bytes());
            for (dc_id, key) in &acc.keys {
                auth_body.extend_from_slice(&(*dc_id as u32).to_be_bytes());
                auth_body.extend_from_slice(key);
            }
            let auth_inner = wrap_inner_le_padded(&auth_body);
            let auth_encrypted = encrypt_local(&auth_inner, &local_key).expect("encrypt auth");

            let mut auth_file_payload = Vec::new();
            write_array_be(&mut auth_file_payload, &auth_encrypted);

            let file_key = tdesktop_file_key(&account_data_prefix(acc.idx));
            fs::write(
                dir.join(format!("{file_key}s")),
                encode_tdf_file(&auth_file_payload, [1, 0, 0, 0]),
            )
            .expect("write auth");

            if acc.idx == 0 {
                // Write synthetic MTPConfig (<file_key>/configs)
                let cfg_dir = dir.join(&file_key);
                fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

                let mut dc_opts_buf = Vec::new();
                dc_opts_buf.extend_from_slice(&(-1i32).to_be_bytes()); // minusVersion = -1 -> version=1
                dc_opts_buf.extend_from_slice(&1i32.to_be_bytes()); // count = 1
                dc_opts_buf.extend_from_slice(&2i32.to_be_bytes()); // id = 2
                dc_opts_buf.extend_from_slice(&((1u32 << 1) | (1u32 << 4)).to_be_bytes()); // MediaOnly | Static
                dc_opts_buf.extend_from_slice(&443i32.to_be_bytes()); // port = 443
                write_array_be(&mut dc_opts_buf, b"149.154.167.50");
                write_array_be(&mut dc_opts_buf, b"secret");

                let mut cfg_sub = Vec::new();
                cfg_sub.extend_from_slice(&1i32.to_be_bytes()); // version = 1
                cfg_sub.extend_from_slice(&0i32.to_be_bytes()); // environment = prod
                write_array_be(&mut cfg_sub, &dc_opts_buf);
                for _ in 0..14 {
                    cfg_sub.extend_from_slice(&100i32.to_be_bytes());
                }
                cfg_sub.extend_from_slice(&0u32.to_be_bytes()); // revokePrivateInbox
                for _ in 0..4 {
                    cfg_sub.extend_from_slice(&50i32.to_be_bytes());
                }
                write_array_be(&mut cfg_sub, b"https://t.me/"); // internalLinksDomain
                for _ in 0..5 {
                    cfg_sub.extend_from_slice(&1000i32.to_be_bytes());
                }
                cfg_sub.extend_from_slice(&4i32.to_be_bytes()); // webFileDCID
                write_array_be(&mut cfg_sub, b"ap.example.org"); // txtDomainString
                cfg_sub.extend_from_slice(&1u32.to_be_bytes()); // phoneCallsEnabled
                cfg_sub.extend_from_slice(&0u32.to_be_bytes()); // blockedMode
                cfg_sub.extend_from_slice(&1024i32.to_be_bytes()); // captionLengthMax

                let mut cfg_outer = Vec::new();
                write_array_be(&mut cfg_outer, &cfg_sub);
                let cfg_inner = wrap_inner_le_padded(&cfg_outer);
                let cfg_encrypted = encrypt_local(&cfg_inner, &local_key).expect("encrypt cfg");
                let mut cfg_file_payload = Vec::new();
                write_array_be(&mut cfg_file_payload, &cfg_encrypted);
                fs::write(
                    cfg_dir.join("configs"),
                    encode_tdf_file(&cfg_file_payload, [1, 0, 0, 0]),
                )
                .expect("write configs");
            }
        }
    }

    #[test]
    fn matches_gotd_telegram_file_hash_and_md5_vectors() {
        let data = vec![b'a'; 100];
        let hash = telegram_file_hash(&data, [0, 0, 0, 1]);
        assert_eq!(hex_encode(&hash), "a8a9a138cf3237a94b78d02d03e01681");

        assert_eq!(tdesktop_md5("data"), "D877F783D5D3EF8C18D5027F940662CD");
        assert_eq!(tdesktop_file_key("data"), "D877F783D5D3EF8C");
        assert_eq!(tdesktop_md5("data#1"), "438B3BB129B86F4E9CA19D4CDF58C398");
        assert_eq!(tdesktop_file_key("data#1"), "438B3BB129B86F4E");
        assert_eq!(tdesktop_md5("data#2"), "A7FDF864FBC10B7772ADA161AE3C900E");
        assert_eq!(tdesktop_file_key("data#2"), "A7FDF864FBC10B77");
    }

    #[test]
    fn matches_gotd_local_key_and_legacy_vectors() {
        let legacy_empty = create_legacy_local_key(b"", b"salt");
        assert_eq!(
            hex_encode(legacy_empty.as_slice()),
            "49c9b4503692e6d97dd4dc009d25f0c3ba18f2c24ba2247\
             63e9e9b7a105defea90a7af133c8877199219be40aad81df80\
             3785f07b4ad88cc4a03be6946a3aca1fc74d6bbb74d39d975c\
             59cda120226493b4937ca99c933423ee15352c8e76efc9c3dc\
             b4f5d4ee9f123ee5e339ccfe3c84909290a002bc91d29fa27f\
             66fb736d22bd6d4ab7a5020d31dcd0d491042d78522f2470a4\
             4281cc9315856e1528d5abbe1d78573230d73516eedce9598c\
             dee1052f73e154fce79d9934a66e1b52b1d598861648a4f9d9\
             5a958a5f527c896db63ff7e1dae0db16c66c36ba984faf65f3\
             36fdb4f7efcbaee7f89bf634ef084bbf6e46d91f8ceaf4052e\
             9ea20f49bf243dc"
        );

        let legacy_pass = create_legacy_local_key(b"pass", b"salt");
        assert_eq!(
            hex_encode(legacy_pass.as_slice()),
            "b08653719bf59a6a7c8eb1abae9c267e6e0252a9ea54683\
             806d093c2f1dff9cea4341b3728bca217389026afe6c7b69eb\
             9affc6e3ced50b07e0168fc4ad2cef468f06def70cc932b7e6\
             024f3c92bf3f650ed49df4460b0fbd30358c57c4db14ac7ddb\
             755dff9d1b0b7c664e11bd3460f0f772a9ac1afd880d3be01c\
             8b39ccd44e96248226cbe5623436abb0ef26071eafbc7b8cfb\
             1db72c982dd7a61baa2669ada459e2c6d67ad5e7c1445ed48e\
             0b8e3ec4fbeb5126bec2175508acb9e0e1f9aa2f7ea888e519\
             85b410e41da33fc38d765cb00ace54860069edfc8a35c9650c\
             754989defefc785772fd7eb017b1ef351cf3abcc839ce2c995\
             5981d555bbaefad"
        );

        let modern_empty = create_local_key(b"", b"salt");
        assert_eq!(
            hex_encode(modern_empty.as_slice()),
            "bd73811ec41b37e1bbe6484bbb42cb775d3aa83a453a80\
             380b35f6773319b789a92ca49a8f4607ce412e7955e5916c8\
             8047b237e60e4bcc28d0a21628f07cefad449f996ac42ab30\
             25b80005f9d5d75c12e4927782b12ed77ce15c96e1a44a6bf\
             65dfa67e8228d7351b12336692223cee72d697f226cfee229\
             54196856100d7e1cfc70b0b04deb30190502f3438e06530e1\
             8253d4c3d87daa1d1a0ad27e537f49baf6835cc6b2cf701e7\
             fb8a457d04bd092372c9fc5d9b4cc8be2a62a979333eb736a\
             2e72b6b6e8da385117092e9a4eb0797098e9f2f156f0cdbcd\
             ea5c27d5e2decf1bb383e7b8568ed1f384bf84de414a07595\
             6498c6903d4ac6612c43b7eea"
        );

        let modern_pass = create_local_key(b"pass", b"salt");
        assert_eq!(
            hex_encode(modern_pass.as_slice()),
            "54f00fbe5fbd1ddbc42f290e892032f780dff189d759fc4\
             5f1bb14d03db1a6a37a7ba27402dd53a3429657afc293ff26f\
             15b4df1351502386844e0ab213f4662ffa7dd5e60b0e06abfd\
             5ee0d6b7a266a86cbf3aa5edaa92ab3e992aa20a31becf860f\
             b48689310144c6d1a9d98f90b84675b7fe00c41782e940db04\
             f6bb84babdd350f1d45fc3bb2073d42f36ba47bdfe93d4c969\
             9291b62d0e7bc01765886a9475f412420d9609903f6a654425\
             63de1dbea16f6c8d758ed43a6ccc3cb7fe9c5f9a0df8285deb\
             db25e1d1dd39ecd584a41b161b39ff1becd42735bc44118d39\
             d71aa4ffce8e8559a6b901a17379620e1fadea76cb51a4ff18\
             b7b962ee6076375"
        );
    }

    #[test]
    fn matches_gotd_crypt_local_vector() {
        let key_hex = "e16f98d9f07e5858da7af3f9d0041aa011d233d17e58a905\
            d0821197a56bd0693d8679ffef6320ecbf56a1f61268d1d8\
            b84d161546e71a4bc38d7a25597aeeef55ed016555f166c5\
            e0655f26ee401cee534ed4a267c77aaf2390312bd2ddb5a9\
            40b5d11d5e6cbf6fe4b866f35bac1c7cb00d1627a397a0dc\
            2bc4188cf1e35c6f9fa2b205870370ece6127c3617fcc25c\
            6c2fcc0f4f2ca5cc08a54e8bb0bab9296c0279b22d73bd8b\
            1e9a49119da888e8b91c32674df22ca472a50add60e3b201\
            52388ee97b96a4bb240a138f7923cc8b821afbaa1ef3be51\
            aaa3148325110ecc7e99ba37604b72698efea4ed56bfe554\
            45e72e2b556b13e3cae9e6a9b989b072";
        let key_bytes = hex_decode(key_hex);
        let mut key = [0u8; 256];
        key.copy_from_slice(&key_bytes);

        let expect_encrypted =
            hex_decode("0a9e69c6d8796912aed6a489e6b9f1dd7aea4e5a497e6ee5c2b4050511d9da9d");
        let expect_decrypted = hex_decode("10000000000000010000000000000000");

        let decrypted = decrypt_local(&expect_encrypted, &key).expect("decrypt");
        assert_eq!(decrypted.as_slice(), expect_decrypted.as_slice());

        let encrypted = encrypt_local(&decrypted, &key).expect("encrypt");
        assert_eq!(encrypted, expect_encrypted);
    }

    #[test]
    fn matches_gotd_mtp_authorization_and_dc_option_vectors() {
        let mut test_data = vec![
            0x00, 0x00, 0x00, 0x4b, // dbiMtpAuthorization
            0x00, 0x00, 0x05, 0x30, // mainLength
            0xff, 0xff, 0xff, 0xff, // legacyUserId
            0xff, 0xff, 0xff, 0xff, // legacyMainDcId
            0x00, 0x00, 0x00, 0x00, 0x12, 0x73, 0xab, 0x45, // UserID = 309570373
            0x00, 0x00, 0x00, 0x02, // DC = 2
            0x00, 0x00, 0x00, 0x05, // 5 keys
        ];
        for i in 0..5u8 {
            test_data.extend_from_slice(&[0, 0, 0, i]);
            test_data.extend_from_slice(&vec![i; 256]);
        }
        let auth = parse_mtp_authorization_body(&test_data).expect("parse auth");
        assert_eq!(auth.user_id, 309_570_373);
        assert_eq!(auth.main_dc, 2);
        assert_eq!(auth.keys.len(), 5);
        for i in 0..5i32 {
            assert_eq!(auth.keys[&i].as_bytes()[0], i as u8);
        }

        let mut opt_data = vec![
            0x00,
            0x00,
            0x00,
            0x02, // ID
            0x00,
            0x00,
            0x00,
            1 << 4, // Flags = Static
            0x00,
            0x00,
            0x00,
            80, // Port
            0x00,
            0x00,
            0x00,
            9, // IP len
        ];
        opt_data.extend_from_slice(b"127.0.0.1");
        opt_data.extend_from_slice(&[0, 0, 0, 0]); // Secret len
        let dc = parse_mtp_dc_option_bytes(&opt_data, 1).expect("dc opt");
        assert_eq!(dc.id, 2);
        assert!(dc.is_static());
        assert_eq!(dc.port, 80);
        assert_eq!(dc.ip, "127.0.0.1");
    }

    #[test]
    fn roundtrips_synthetic_tdata_passcode_multi_account_and_rejects_bad_auth() {
        let tmp = tempdir().expect("tempdir");
        let acc0_key = [0x11u8; 256];
        let acc1_key = [0x22u8; 256];
        let specs = vec![
            SyntheticAccountSpec {
                idx: 0,
                user_id: 100_000_001,
                main_dc: 2,
                keys: vec![(2, acc0_key)],
            },
            SyntheticAccountSpec {
                idx: 1,
                user_id: 200_000_002,
                main_dc: 5,
                keys: vec![(5, acc1_key)],
            },
        ];

        // Empty passcode
        let dir_empty = tmp.path().join("empty_pass");
        fs::create_dir_all(&dir_empty).expect("mkdir");
        write_synthetic_tdata(&dir_empty, b"", &specs);
        let loaded = TdataReader::read_dir(&dir_empty, b"").expect("read empty pass");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].authorization.user_id, 100_000_001);
        assert_eq!(loaded[0].main_auth_key().expect("k0").as_bytes(), &acc0_key);
        let cfg0 = loaded[0].config.as_ref().expect("mtp config");
        assert!(!cfg0.is_test);
        assert_eq!(cfg0.internal_links_domain, "https://t.me/");
        assert_eq!(cfg0.web_file_dc_id, 4);
        assert_eq!(cfg0.caption_length_max, 1024);
        assert_eq!(cfg0.dc_options.len(), 1);
        assert!(cfg0.dc_options[0].media_only());
        assert!(cfg0.dc_options[0].is_static());
        assert_eq!(loaded[1].file_key, tdesktop_file_key("data#2"));
        assert_eq!(loaded[1].authorization.user_id, 200_000_002);
        assert_eq!(loaded[1].main_auth_key().expect("k1").as_bytes(), &acc1_key);

        // Redacted Debug check
        let dbg = format!("{loaded:?}");
        assert!(dbg.contains("[REDACTED]"));

        // Non-empty passcode
        let dir_pass = tmp.path().join("with_pass");
        fs::create_dir_all(&dir_pass).expect("mkdir");
        write_synthetic_tdata(&dir_pass, b"secret-pass", &specs);
        let loaded_pass = TdataReader::read_dir(&dir_pass, b"secret-pass").expect("read pass");
        assert_eq!(loaded_pass.len(), 2);
        assert!(TdataReader::read_dir(&dir_pass, b"wrong-pass").is_err());

        // Corrupted MD5 checksum rejection
        let mut corrupted = fs::read(dir_empty.join("key_datas")).expect("read");
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        fs::write(dir_empty.join("key_datas"), corrupted).expect("corrupt");
        assert!(TdataReader::read_dir(&dir_empty, b"").is_err());
    }

    #[test]
    fn linux_snap_path_expansion_fixes_tilde_bug() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path();
        let snap_rev = home.join("snap/telegram-desktop/5913/.local/share/TelegramDesktop");
        fs::create_dir_all(&snap_rev).expect("mkdir snap");

        let paths = discover_tdata_paths_for(TargetOs::Linux, Some(home), None, None);
        assert!(
            paths.contains(&snap_rev.join("tdata")),
            "expected expanded snap path in {paths:?}"
        );
        for p in &paths {
            assert!(
                p.starts_with(home),
                "expected expanded path {p:?} to start with {home:?}"
            );
        }
    }

    #[test]
    fn parse_mtp_config_rejects_i32_min_minus_version_without_panicking() {
        let local_key = [0x42u8; 256];

        let mut dc_list_inner = Vec::new();
        dc_list_inner.extend_from_slice(&i32::MIN.to_be_bytes());
        dc_list_inner.extend_from_slice(&0i32.to_be_bytes());

        let mut cfg_inner = Vec::new();
        cfg_inner.extend_from_slice(&1i32.to_be_bytes()); // version = 1
        cfg_inner.extend_from_slice(&0i32.to_be_bytes()); // env = 0
        cfg_inner.extend_from_slice(&(dc_list_inner.len() as u32).to_be_bytes());
        cfg_inner.extend_from_slice(&dc_list_inner);

        let mut root = Vec::new();
        root.extend_from_slice(&(cfg_inner.len() as u32).to_be_bytes());
        root.extend_from_slice(&cfg_inner);

        let payload = wrap_inner_le_padded(&root);

        let encrypted = encrypt_local(&payload, &local_key).expect("encrypt");
        let mut tdf_data = Vec::new();
        tdf_data.extend_from_slice(&(encrypted.len() as u32).to_be_bytes());
        tdf_data.extend_from_slice(&encrypted);

        let tdf = TdfFile {
            version: [0, 0, 0, 1],
            data: tdf_data,
        };
        let err = parse_mtp_config(&tdf, &local_key).expect_err("must reject i32::MIN");
        assert!(matches!(err, CoreError::TdataError(_)));
    }

    #[test]
    fn rejects_oversized_tdf_and_deduplicates_account_indices() {
        let tmp = tempdir().expect("tempdir");
        let oversized_path = tmp.path().join("key_datas");
        let f = fs::File::create(&oversized_path).expect("create oversized");
        f.set_len((MAX_TDF_FILE_BYTES as u64) + 128)
            .expect("set_len");
        let err = open_tdf_file(tmp.path(), "key_data").expect_err("must reject >16 MiB TDF");
        assert!(matches!(err, CoreError::TdataError(_)));

        let dup_dir = tmp.path().join("dup_accounts");
        fs::create_dir_all(&dup_dir).expect("mkdir");
        let k0 = [0x33u8; 256];
        let k1 = [0x44u8; 256];
        let specs = vec![
            SyntheticAccountSpec {
                idx: 0,
                user_id: 101,
                main_dc: 2,
                keys: vec![(2, k0)],
            },
            SyntheticAccountSpec {
                idx: 1,
                user_id: 202,
                main_dc: 4,
                keys: vec![(4, k1)],
            },
            SyntheticAccountSpec {
                idx: 0,
                user_id: 101,
                main_dc: 2,
                keys: vec![(2, k0)],
            },
        ];
        write_synthetic_tdata(&dup_dir, b"", &specs);
        let key_tdf = open_tdf_file(&dup_dir, "key_data").expect("open key_data");
        let key_data = parse_key_data(&key_tdf, b"").expect("parse key_data");
        assert_eq!(key_data.account_indices, vec![0, 1]);
        let loaded = TdataReader::read_dir(&dup_dir, b"").expect("read deduped");
        assert_eq!(loaded.len(), 2);
    }
}
