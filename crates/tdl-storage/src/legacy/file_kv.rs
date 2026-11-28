use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::error::StorageError;
use crate::fs_sec::reject_symlink_entry;

/// Maximum JSON size accepted for Go `kv/file` or decoded `.backup.tdl` metadata (64 MiB).
pub const MAX_LEGACY_META_JSON_BYTES: usize = 64 * 1024 * 1024;

/// Go `pkg/kv.Meta`: `namespace -> key -> raw_bytes`.
pub type LegacyMeta = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

/// Reads a Go `pkg/kv/file` JSON KV store (`map[string]map[string][]byte`),
/// handling base64 strings and `null` values cleanly.
pub fn read_file_kv(path: &Path) -> Result<LegacyMeta, StorageError> {
    reject_symlink_entry(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(StorageError::LegacyFormat(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_LEGACY_META_JSON_BYTES as u64 {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: MAX_LEGACY_META_JSON_BYTES,
        });
    }

    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take((MAX_LEGACY_META_JSON_BYTES as u64) + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_LEGACY_META_JSON_BYTES {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: MAX_LEGACY_META_JSON_BYTES,
        });
    }
    parse_legacy_meta_json(&buf)
}

type RawMetaJson = Option<BTreeMap<String, Option<BTreeMap<String, Option<String>>>>>;

/// Parses Go `encoding/json`-marshaled `kv.Meta` JSON bytes into [`LegacyMeta`].
pub fn parse_legacy_meta_json(json_bytes: &[u8]) -> Result<LegacyMeta, StorageError> {
    let raw: RawMetaJson = serde_json::from_slice(json_bytes)
        .map_err(|e| StorageError::LegacyFormat(format!("invalid kv.Meta JSON: {e}")))?;
    let Some(outer) = raw else {
        return Ok(LegacyMeta::new());
    };

    let mut out = LegacyMeta::new();
    for (ns, inner_opt) in outer {
        let mut inner_map = BTreeMap::new();
        if let Some(inner) = inner_opt {
            for (k, v_opt) in inner {
                let bytes = match v_opt {
                    Some(b64) => STANDARD.decode(b64.as_bytes()).map_err(|e| {
                        StorageError::LegacyFormat(format!(
                            "invalid base64 value for '{ns}/{k}': {e}"
                        ))
                    })?,
                    None => Vec::new(),
                };
                inner_map.insert(k, bytes);
            }
        }
        out.insert(ns, inner_map);
    }
    Ok(out)
}

/// Serializes [`LegacyMeta`] into Go `encoding/json`-compatible `kv.Meta` JSON bytes.
pub fn encode_legacy_meta_json(meta: &LegacyMeta) -> Result<Vec<u8>, StorageError> {
    let mut outer: BTreeMap<&str, BTreeMap<&str, String>> = BTreeMap::new();
    for (ns, inner) in meta {
        let mut inner_b64 = BTreeMap::new();
        for (k, v) in inner {
            inner_b64.insert(k.as_str(), STANDARD.encode(v));
        }
        outer.insert(ns.as_str(), inner_b64);
    }
    serde_json::to_vec(&outer)
        .map_err(|e| StorageError::LegacyFormat(format!("failed to encode kv.Meta JSON: {e}")))
}
