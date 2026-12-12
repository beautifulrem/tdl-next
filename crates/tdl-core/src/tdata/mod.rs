mod crypto;
mod discover;
mod qt;

use std::path::Path;

use crate::error::CoreError;

pub use crypto::{
    TdfFile, account_data_prefix, create_legacy_local_key, create_local_key, decrypt_local,
    encode_tdf_file, encrypt_local, open_tdf_file, tdesktop_file_key, tdesktop_md5,
    telegram_file_hash,
};
use crypto::{TdfOpenError, open_tdf_file_checked};
pub use discover::{TargetOs, discover_tdata_paths, discover_tdata_paths_for};
pub(crate) use qt::parse_mtp_authorization;
pub use qt::{
    TdataAuthKey, TdataAuthorization, TdataDcOption, TdataKeyData, TdataMtpConfig, parse_key_data,
    parse_mtp_authorization_body, parse_mtp_config,
};

/// Telegram Desktop `TDF$` file magic header.
pub(crate) const TDF_MAGIC: [u8; 4] = *b"TDF$";

/// `dbiMtpAuthorization` tag (`0x4b` = 75).
pub const DBI_MTP_AUTHORIZATION: u32 = 0x4b;

/// Tag indicating 64-bit user IDs follow (`0xffff_ffff_ffff_ffff`).
pub(crate) const WIDE_IDS_TAG: u64 = u64::MAX;

/// Salt length in `key_data`.
pub const LOCAL_ENCRYPT_SALT_SIZE: usize = 32;

/// Strong PBKDF2 iteration count when passcode is non-empty.
pub(crate) const STRONG_ITERATIONS_COUNT: u32 = 100_000;

/// Hard upper bound (16 MiB) when reading untrusted `TDF$` files from disk.
pub const MAX_TDF_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum DCs/accounts sanity bounds when decoding untrusted files.
pub(super) const MAX_ACCOUNTS_COUNT: u32 = 1024;
pub(super) const MAX_KEYS_COUNT: u32 = 256;
pub(super) const MAX_DC_OPTIONS_COUNT: i32 = 1024;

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
    /// Reads and decrypts all accounts using a previously decrypted [`TdataKeyData`].
    pub fn read_dir_with_key_data(
        tdata_dir: &Path,
        key_data: &TdataKeyData,
    ) -> Result<Vec<TdataAccount>, CoreError> {
        let mut accounts = Vec::with_capacity(key_data.account_indices.len());
        for &idx in &key_data.account_indices {
            let prefix = account_data_prefix(idx);
            let file_key = tdesktop_file_key(&prefix);
            // Removing a Desktop account leaves its index in the shared
            // key_data file. Skip only slots with no remaining file variants.
            let auth_tdf = match open_tdf_file_checked(tdata_dir, &file_key) {
                Ok(file) => file,
                Err(TdfOpenError::Missing(_)) => continue,
                Err(err) => return Err(err.into()),
            };
            let authorization = parse_mtp_authorization(&auth_tdf, &key_data.local_key)?;

            let config_dir = tdata_dir.join(&file_key);
            let config = match std::fs::symlink_metadata(&config_dir) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(CoreError::TdataError(format!(
                        "refusing symlink tdata config directory '{}'",
                        config_dir.display()
                    )));
                }
                Ok(meta) if meta.is_dir() => match open_tdf_file_checked(&config_dir, "config") {
                    Ok(cfg_tdf) => parse_mtp_config(&cfg_tdf, &key_data.local_key).ok(),
                    Err(TdfOpenError::PathSafety(msg)) => {
                        return Err(CoreError::TdataError(msg));
                    }
                    Err(TdfOpenError::Missing(_) | TdfOpenError::Other(_)) => None,
                },
                Ok(_) | Err(_) => None,
            };

            accounts.push(TdataAccount {
                index: idx,
                file_key,
                authorization,
                config,
            });
        }
        if accounts.is_empty() {
            return Err(CoreError::TdataError(
                "no Desktop account files remain".into(),
            ));
        }
        Ok(accounts)
    }
}
