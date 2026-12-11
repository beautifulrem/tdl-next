use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::StorageError;

const ENCODED_PATH_PREFIX: &str = "\0tdln-path-v1:";

/// Encodes a path losslessly in a SQLite TEXT column. The NUL prefix cannot occur in a real
/// filesystem path, so legacy UTF-8 rows remain unambiguous.
pub(crate) fn encode_path(path: &Path) -> String {
    if let Some(value) = path.to_str() {
        return value.to_owned();
    }
    let mut out = String::with_capacity(ENCODED_PATH_PREFIX.len() + path.as_os_str().len() * 2);
    out.push_str(ENCODED_PATH_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        for byte in path.as_os_str().as_bytes() {
            push_hex(&mut out, u64::from(*byte), 2);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in path.as_os_str().encode_wide() {
            push_hex(&mut out, u64::from(unit), 4);
        }
    }
    out
}

/// Decodes a path written by [`encode_path`], accepting legacy unprefixed UTF-8 rows.
pub(crate) fn decode_path(value: &str) -> Result<PathBuf, StorageError> {
    let Some(hex) = value.strip_prefix(ENCODED_PATH_PREFIX) else {
        return Ok(PathBuf::from(value));
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let bytes: Vec<u8> = decode_hex(hex, 2)?
            .into_iter()
            .map(|unit| unit as u8)
            .collect();
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let units: Vec<u16> = decode_hex(hex, 4)?
            .into_iter()
            .map(|unit| unit as u16)
            .collect();
        Ok(PathBuf::from(OsString::from_wide(&units)))
    }
}

fn push_hex(out: &mut String, value: u64, digits: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for shift in (0..digits).rev() {
        let nibble = (value >> (shift * 4)) & 0xf;
        out.push(HEX[nibble as usize] as char);
    }
}

fn decode_hex(hex: &str, digits: usize) -> Result<Vec<u64>, StorageError> {
    if !hex.len().is_multiple_of(digits) {
        return Err(StorageError::DatabaseCorrupted(
            "invalid encoded path length".into(),
        ));
    }
    hex.as_bytes()
        .chunks_exact(digits)
        .map(|chunk| {
            chunk
                .iter()
                .try_fold(0u64, |value, byte| {
                    let nibble = match byte {
                        b'0'..=b'9' => u64::from(byte - b'0'),
                        b'a'..=b'f' => u64::from(byte - b'a') + 10,
                        b'A'..=b'F' => u64::from(byte - b'A') + 10,
                        _ => return None,
                    };
                    Some((value << 4) | nibble)
                })
                .ok_or_else(|| StorageError::DatabaseCorrupted("invalid encoded path hex".into()))
        })
        .collect()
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
        assert_eq!(decode_path(&encode_path(&path)).expect("decode"), path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_unpaired_surrogate_paths_roundtrip() {
        use std::os::windows::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_wide(&[b'C' as u16, b':' as u16, 0xD800]));
        assert_eq!(decode_path(&encode_path(&path)).expect("decode"), path);
    }
}
