use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::StorageError;

const ENCODED_PATH_PREFIX: &str = "\0tdln-path-v1:";

// Older reconcilers keep the bitmap on an unreadable staging path. Mark
// checked rows so they skip certification and can still inspect later tasks.
pub(crate) const CHECKED_STAGING: &str = "\0tdln-checked-v1:";

/// Encodes a path losslessly in a SQLite TEXT column. The NUL prefix cannot occur in a real
/// filesystem path, so legacy UTF-8 rows remain unambiguous.
pub fn encode_path(path: &Path) -> String {
    if let Some(value) = path.to_str() {
        return value.to_owned();
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(windows)]
    let bytes: &[u8] = &{
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>()
    };
    format!(
        "{ENCODED_PATH_PREFIX}{}",
        tdl_protocol::encode_hex_lower(bytes)
    )
}

/// Decodes a path written by [`encode_path`], accepting legacy unprefixed UTF-8 rows.
pub fn decode_path(value: &str) -> Result<PathBuf, StorageError> {
    let Some(hex) = value.strip_prefix(ENCODED_PATH_PREFIX) else {
        return Ok(PathBuf::from(value));
    };
    let (pairs, tail) = hex.as_bytes().as_chunks::<2>();
    if !tail.is_empty() || (cfg!(windows) && !pairs.len().is_multiple_of(2)) {
        return Err(StorageError::DatabaseCorrupted(
            "invalid encoded path length".into(),
        ));
    }
    let bytes = pairs
        .iter()
        .copied()
        .map(tdl_protocol::decode_hex_byte)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| StorageError::DatabaseCorrupted("invalid encoded path hex".into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect::<Vec<_>>();
        Ok(PathBuf::from(OsString::from_wide(&units)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_utf8_paths_remain_readable() {
        assert_eq!(
            decode_path("/tmp/out.bin").expect("decode"),
            Path::new("/tmp/out.bin")
        );
    }

    #[test]
    fn utf8_paths_keep_the_legacy_text_representation() {
        let path = Path::new("/tmp/out.bin");
        assert_eq!(encode_path(path), "/tmp/out.bin");
    }

    #[test]
    fn malformed_encoded_paths_are_rejected() {
        for value in [
            format!("{ENCODED_PATH_PREFIX}0"),
            format!("{ENCODED_PATH_PREFIX}zz"),
            format!("{ENCODED_PATH_PREFIX}00+1"),
            format!("{ENCODED_PATH_PREFIX}é00"),
        ] {
            assert!(matches!(
                decode_path(&value),
                Err(StorageError::DatabaseCorrupted(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_non_utf8_paths_roundtrip() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_vec(b"/tmp/out-\xff".to_vec()));
        assert_eq!(encode_path(&path), "\0tdln-path-v1:2f746d702f6f75742dff");
        assert_eq!(
            decode_path("\0tdln-path-v1:2F746D702F6F75742DFF").expect("upper-case"),
            path
        );
        assert_eq!(decode_path(&encode_path(&path)).expect("decode"), path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_unpaired_surrogate_paths_roundtrip() {
        use std::os::windows::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_wide(&[b'C' as u16, b':' as u16, 0xD800]));
        assert_eq!(encode_path(&path), "\0tdln-path-v1:0043003ad800");
        assert_eq!(decode_path(&encode_path(&path)).expect("decode"), path);
    }
}
