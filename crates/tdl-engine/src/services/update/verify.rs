use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, UnparsedPublicKey};

use super::client::{download_bounded_bytes, parse_and_validate_asset_url};
use super::{CHECKSUM_ASSET_NAME, MAX_SIG_BYTES};
use crate::CancelToken;
use crate::error::EngineError;

const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Ed25519 public key formats accepted by `services::update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePublicKey {
    Raw32([u8; 32]),
    Base64(String),
    SpkiPem(String),
}

impl UpdatePublicKey {
    /// Decodes this key into raw 32-byte Ed25519 public key material.
    pub(crate) fn to_raw_32(&self) -> Result<[u8; 32], EngineError> {
        match self {
            Self::Raw32(bytes) => Ok(*bytes),
            Self::Base64(b64) => {
                let raw = STANDARD.decode(b64.trim()).map_err(|e| {
                    EngineError::InvalidInput(format!("invalid base64 Ed25519 public key: {e}"))
                })?;
                if raw.len() != 32 {
                    return Err(EngineError::InvalidInput(format!(
                        "Ed25519 public key must be 32 bytes, got {}",
                        raw.len()
                    )));
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(&raw);
                Ok(out)
            }
            Self::SpkiPem(pem) => {
                let der = decode_pem_block(pem, "PUBLIC KEY")?;
                if der.len() == 44 && der.starts_with(ED25519_SPKI_PREFIX) {
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&der[12..44]);
                    Ok(out)
                } else {
                    Err(EngineError::InvalidInput(
                        "invalid Ed25519 SPKI PEM public key".to_string(),
                    ))
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VersionCompare {
    UpdateAvailable,
    UpToDate,
    UnknownCurrent,
}

/// `(os, arch, release_archive_name, inner_binary_name)` for every asset the release
/// workflow actually publishes. Kept in sync with `.github/workflows/release.yml` and
/// `tdl-testkit`'s `SUPPORTED_ASSETS`; unit tests in both crates assert equality.
const RELEASE_ASSETS: &[(&str, &str, &str, &str)] = &[
    ("macos", "aarch64", "tdln_MacOS_arm64.tar.gz", "tdln"),
    ("macos", "x86_64", "tdln_MacOS_64bit.tar.gz", "tdln"),
    ("linux", "x86_64", "tdln_Linux_64bit.tar.gz", "tdln"),
    ("linux", "aarch64", "tdln_Linux_arm64.tar.gz", "tdln"),
    ("windows", "x86_64", "tdln_Windows_64bit.zip", "tdln.exe"),
];

/// Maps `(os, arch)` to `(release_archive_name, inner_binary_name)`.
pub(super) fn asset_name_for(
    os: &str,
    arch: &str,
) -> Result<(&'static str, &'static str), EngineError> {
    RELEASE_ASSETS
        .iter()
        .find(|(asset_os, asset_arch, _, _)| *asset_os == os && *asset_arch == arch)
        .map(|(_, _, archive, binary)| (*archive, *binary))
        .ok_or_else(|| {
            EngineError::InvalidInput(format!("unsupported platform for self-update: {os}/{arch}"))
        })
}

/// Compares `current` vs `target` semver versions (ignoring a single optional leading `'v'`).
pub(super) fn compare_update_versions(
    current: &str,
    target: &str,
) -> Result<VersionCompare, EngineError> {
    let target_clean = super::strip_v_prefix(target);
    let target_ver = semver::Version::parse(target_clean).map_err(|e| {
        EngineError::InvalidResponse(format!("invalid release tag semver '{target}': {e}"))
    })?;

    let cur_clean = super::strip_v_prefix(current);
    let Ok(cur_ver) = semver::Version::parse(cur_clean) else {
        return Ok(VersionCompare::UnknownCurrent);
    };

    if cur_ver.cmp_precedence(&target_ver).is_lt() {
        Ok(VersionCompare::UpdateAvailable)
    } else {
        Ok(VersionCompare::UpToDate)
    }
}

/// Parses `tdln_checksums.txt` (`<64-hex>  [*]<filename>`).
pub(super) fn parse_checksums_txt(raw: &str) -> Result<HashMap<String, String>, EngineError> {
    let mut map = HashMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((hash, filename)) = trimmed.split_once(char::is_whitespace) else {
            return Err(EngineError::Integrity(format!(
                "malformed checksum line {} in {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(EngineError::Integrity(format!(
                "invalid SHA-256 hex digest on line {} of {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        }
        let filename = filename.trim_start();
        let filename = filename.strip_prefix('*').unwrap_or(filename);
        let filename = filename.strip_prefix("./").unwrap_or(filename);
        if filename.is_empty() {
            return Err(EngineError::Integrity(format!(
                "missing filename on line {} of {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        }
        if map
            .insert(filename.to_string(), hash.to_ascii_lowercase())
            .is_some()
        {
            return Err(EngineError::Integrity(format!(
                "duplicate checksum entry for '{filename}' on line {} of {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        }
    }
    Ok(map)
}

pub(super) async fn verify_release_signature(
    client: &reqwest::Client,
    checksums_bytes: &[u8],
    signature_url: Option<&str>,
    signing_key: Option<&UpdatePublicKey>,
    require_signature: bool,
    allow_custom_base: bool,
    cancel: &CancelToken,
) -> Result<bool, EngineError> {
    if require_signature && signing_key.is_none() {
        return Err(EngineError::InvalidInput(
            "require_signature is enabled without a signing_public_key".to_string(),
        ));
    }

    let Some(key) = signing_key else {
        if signature_url.is_some() {
            tracing::warn!(
                "release provides Ed25519 signature asset, but no signing_public_key is configured; verifying SHA-256 only"
            );
        }
        return Ok(false);
    };

    let Some(sig_url_str) = signature_url else {
        return Err(EngineError::Integrity(
            "release missing required Ed25519 signature asset".to_string(),
        ));
    };

    let sig_url = parse_and_validate_asset_url(sig_url_str, allow_custom_base)?;
    let sig_raw = download_bounded_bytes(client, &sig_url, MAX_SIG_BYTES, cancel).await?;
    let sig_64 = decode_signature_bytes(&sig_raw)?;
    let pk_32 = key.to_raw_32()?;

    UnparsedPublicKey::new(&ED25519, &pk_32)
        .verify(checksums_bytes, &sig_64)
        .map_err(|_| {
            EngineError::Integrity("release Ed25519 signature verification failed".to_string())
        })?;

    Ok(true)
}

fn decode_signature_bytes(raw: &[u8]) -> Result<[u8; 64], EngineError> {
    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains("-----BEGIN TDLN ED25519 SIGNATURE-----")
    {
        let decoded = decode_pem_block(text, "TDLN ED25519 SIGNATURE")
            .map_err(|e| EngineError::Integrity(e.to_string()))?;
        if decoded.len() != 64 {
            return Err(EngineError::Integrity(format!(
                "armored Ed25519 signature must decode to 64 bytes, got {}",
                decoded.len()
            )));
        }
        let mut out = [0u8; 64];
        out.copy_from_slice(&decoded);
        return Ok(out);
    }

    if raw.len() == 64 {
        let mut out = [0u8; 64];
        out.copy_from_slice(raw);
        return Ok(out);
    }

    Err(EngineError::Integrity(format!(
        "invalid Ed25519 signature payload ({} bytes)",
        raw.len()
    )))
}

fn decode_pem_block(pem: &str, label: &str) -> Result<Vec<u8>, EngineError> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start_idx = pem
        .find(&begin)
        .ok_or_else(|| EngineError::InvalidInput(format!("missing '{begin}' marker")))?;
    let after_begin = &pem[start_idx + begin.len()..];
    let end_idx = after_begin
        .find(&end)
        .ok_or_else(|| EngineError::InvalidInput(format!("missing '{end}' marker")))?;
    let body: String = after_begin[..end_idx]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    STANDARD
        .decode(body)
        .map_err(|e| EngineError::InvalidInput(format!("invalid PEM base64 body: {e}")))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn release_assets_match_release_workflow_matrix() {
        let assets_pairs: BTreeSet<(String, String)> = RELEASE_ASSETS
            .iter()
            .map(|(_, _, archive, binary)| (archive.to_string(), binary.to_string()))
            .collect();
        assert_eq!(assets_pairs, tdl_testkit::release_workflow_assets());
    }

    #[test]
    fn asset_name_for_supports_exactly_the_published_platforms() {
        for (os, arch, archive, binary) in RELEASE_ASSETS {
            assert_eq!(
                asset_name_for(os, arch).expect("published platform"),
                (*archive, *binary)
            );
        }
        for (os, arch) in [
            ("linux", "x86"),
            ("linux", "riscv64"),
            ("linux", "loongarch64"),
            ("windows", "x86"),
            ("windows", "aarch64"),
        ] {
            assert!(asset_name_for(os, arch).is_err(), "{os}/{arch}");
        }
    }

    #[test]
    fn checksum_parser_uses_the_whole_filename_and_reports_bad_records() {
        let hash = "B".repeat(64);
        let input = format!(" # release\r\n\n{hash}\t*./tdln copy\r\n");
        let entries = parse_checksums_txt(&input).expect("binary checksum");
        assert!(!entries.contains_key("tdln"));
        assert_eq!(entries["tdln copy"], hash.to_ascii_lowercase());

        for record in [
            hash.clone(),
            format!("{hash}  *./"),
            format!("{}  tdln", "z".repeat(64)),
            "aa  tdln".to_string(),
        ] {
            let error =
                parse_checksums_txt(&format!("# release\n{record}")).expect_err("malformed record");
            assert!(
                matches!(error, EngineError::Integrity(ref msg) if msg.contains("line 2")),
                "{error}"
            );
        }
    }

    #[test]
    fn checksum_parser_rejects_duplicate_filenames() {
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);
        let raw =
            format!("{hash_a}  tdln_Linux_64bit.tar.gz\n{hash_b}  ./tdln_Linux_64bit.tar.gz\n");
        let err = parse_checksums_txt(&raw).expect_err("duplicate filename must be rejected");
        assert!(matches!(err, EngineError::Integrity(_)), "got {err:?}");

        let parsed = parse_checksums_txt(&format!("{hash_a}  ./tdln_Linux_64bit.tar.gz\n"))
            .expect("relative ./ filename should normalize like installer scripts");
        assert_eq!(
            parsed.get("tdln_Linux_64bit.tar.gz").map(String::as_str),
            Some(hash_a.as_str())
        );
    }
}
