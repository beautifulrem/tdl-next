use std::collections::BTreeMap;
use std::fmt;

use zeroize::{Zeroize, Zeroizing};

use super::crypto::{
    TdfFile, compute_auth_key_id, create_legacy_local_key, create_local_key, decrypt_local,
};
use super::{
    DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, MAX_ACCOUNTS_COUNT, MAX_DC_OPTIONS_COUNT,
    MAX_KEYS_COUNT, WIDE_IDS_TAG,
};
use crate::error::CoreError;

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

    if key_inner.len() < 4 + 256 {
        return Err(CoreError::TdataError(format!(
            "key_inner too short ({} bytes, need at least 260)",
            key_inner.len()
        )));
    }
    let inner_len = u32::from_le_bytes([key_inner[0], key_inner[1], key_inner[2], key_inner[3]]);
    // Telegram Desktop's DecryptLocal encodes `dataLen = 4 + payload_len` (260..=272 for a
    // padded 256-byte local key); legacy synthetic fixtures may encode payload_len (256).
    let inner_len_usize = usize::try_from(inner_len).unwrap_or(usize::MAX);
    if !(256..=key_inner.len()).contains(&inner_len_usize) {
        return Err(CoreError::TdataError(format!(
            "invalid key_inner length {inner_len} (total {})",
            key_inner.len()
        )));
    }
    let mut local_key = Zeroizing::new([0u8; 256]);
    local_key.copy_from_slice(&key_inner[4..4 + 256]);

    let info_decrypted = decrypt_local(info_encrypted, &local_key)?;
    let info_body = strip_local_le_frame(&info_decrypted, "info_decrypted")?;
    let mut info_reader = QtReader::new(info_body);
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
        let mut key_arr = Zeroizing::new([0u8; 256]);
        key_arr.copy_from_slice(key_slice);
        keys.insert(dc_id, TdataAuthKey(key_arr));
    }

    Ok(TdataAuthorization {
        user_id,
        main_dc,
        keys,
    })
}

/// Validates a `DecryptLocal` 4-byte LE `dataLen` header (`4 <= dataLen <= decrypted.len()`)
/// and returns the framed payload slice `&decrypted[4..dataLen]`.
fn strip_local_le_frame<'a>(decrypted: &'a [u8], label: &str) -> Result<&'a [u8], CoreError> {
    if decrypted.len() < 4 {
        return Err(CoreError::TdataError(format!(
            "{label} decrypted payload shorter than 4-byte LE header"
        )));
    }
    let data_len = u32::from_le_bytes([decrypted[0], decrypted[1], decrypted[2], decrypted[3]]);
    let data_len_usize = usize::try_from(data_len).unwrap_or(usize::MAX);
    if !(4..=decrypted.len()).contains(&data_len_usize) {
        return Err(CoreError::TdataError(format!(
            "{label} invalid LE frame length {data_len} (total {})",
            decrypted.len()
        )));
    }
    Ok(&decrypted[4..data_len_usize])
}

fn decrypt_tdf_payload(
    tdf: &TdfFile,
    local_key: &[u8; 256],
    label: &str,
) -> Result<Zeroizing<Vec<u8>>, CoreError> {
    let mut outer = QtReader::new(&tdf.data);
    let encrypted = outer.read_array_be()?;
    let decrypted = decrypt_local(encrypted, local_key)?;
    let _ = strip_local_le_frame(&decrypted, label)?;
    Ok(decrypted)
}

/// Decodes an account's `<file_key>{0,1,s}` `TDF$` container.
pub fn parse_mtp_authorization(
    tdf: &TdfFile,
    local_key: &[u8; 256],
) -> Result<TdataAuthorization, CoreError> {
    let decrypted = decrypt_tdf_payload(tdf, local_key, "MTPAuthorization")?;
    let body = strip_local_le_frame(&decrypted, "MTPAuthorization")?;
    parse_mtp_authorization_body(body)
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
    let decrypted = decrypt_tdf_payload(tdf, local_key, "MTPConfig")?;
    let body = strip_local_le_frame(&decrypted, "MTPConfig")?;
    let mut root = QtReader::new(body);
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
    let _txt_domain_string = cfg.read_string_bytes()?;
    let _phone_calls_enabled = cfg.read_u32_be()?;
    let _blocked_mode = cfg.read_u32_be()?;
    let caption_length_max = cfg.read_i32_be()?;

    Ok(TdataMtpConfig {
        is_test: env == 1,
        dc_options,
        internal_links_domain,
        web_file_dc_id,
        caption_length_max,
    })
}
