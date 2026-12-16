mod archive;
mod channel;
mod client;
mod notice;
mod verify;

use archive::extract_binary_from_targz;
pub use archive::extract_binary_from_zip;
pub use channel::{InstallChannel, NodeManager, NodeScope, UpdateRoute, detect_install_channel};
pub use notice::{
    NOTICE_STATE_FILE, NoticeState, UpdateNotice, UpdateNotifier, fetch_latest_stable,
    update_check_disabled_by_env,
};
pub use verify::UpdatePublicKey;
use verify::{VersionCompare, asset_name_for, compare_update_versions, parse_checksums_txt};

use std::io::Seek;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tdl_core::AppConfig;
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::CancelToken;
use crate::error::EngineError;
use archive::{resolve_and_preflight_executable, swap_executable_atomically};
use client::{
    build_release_list_url, build_release_url, build_update_http_client, download_bounded_bytes,
    fetch_release_metadata, has_custom_update_base, parse_and_validate_asset_url,
    stream_download_and_hash,
};
use tdl_protocol::constant_time_eq;
use verify::verify_release_signature;

pub(crate) const UPDATE_REPO_OWNER: &str = "beautifulrem";
pub(crate) const UPDATE_REPO_NAME: &str = "tdl-next";
pub(crate) const DEFAULT_UPDATE_BASE_URL: &str = "https://api.github.com";
pub(crate) const CHECKSUM_ASSET_NAME: &str = "tdln_checksums.txt";
pub(crate) const SIG_ASSET_NAME: &str = "tdln_checksums.txt.sig";
pub(crate) const ASC_ASSET_NAME: &str = "tdln_checksums.txt.asc";

pub(super) const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
pub(super) const MAX_SIG_BYTES: usize = 16 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

/// Options controlling `check_update` and `apply_update`.
#[derive(Clone, Default)]
pub struct UpdateOptions {
    pub target_version: Option<String>,
    pub force: bool,
    pub current_version: Option<String>,
    pub base_url: Option<String>,
    pub target_executable: Option<PathBuf>,
    pub signing_public_key: Option<UpdatePublicKey>,
    pub require_signature: bool,
    pub github_token: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for UpdateOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_base = self
            .base_url
            .as_deref()
            .map(tdl_core::redact_url_credentials);
        f.debug_struct("UpdateOptions")
            .field("target_version", &self.target_version)
            .field("force", &self.force)
            .field("current_version", &self.current_version)
            .field("base_url", &redacted_base)
            .field("target_executable", &self.target_executable)
            .field("has_signing_key", &self.signing_public_key.is_some())
            .field("require_signature", &self.require_signature)
            .field("has_github_token", &self.github_token.is_some())
            .finish()
    }
}

/// Result of checking GitHub Releases for a newer `beautifulrem/tdl-next` build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksum_url: String,
    pub signature_url: Option<String>,
    pub update_available: bool,
    pub forced: bool,
}

/// Result of applying a verified self-update binary swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateApplyResult {
    pub check: UpdateCheckResult,
    pub updated: bool,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub binary_path: PathBuf,
    pub sha256_hex: String,
    pub signature_verified: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct GithubRelease {
    pub(super) tag_name: String,
    #[serde(default)]
    pub(super) draft: bool,
    #[serde(default)]
    pub(super) assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GithubAsset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
}

/// Trims surrounding whitespace and strips at most one leading `'v'` prefix.
pub(super) fn strip_v_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix('v').unwrap_or(trimmed)
}

fn require_tdln_release(tag: &str) -> Result<(), EngineError> {
    if matches!(strip_v_prefix(tag), "0.1.0" | "0.1.0-rc.1" | "0.1.0-rc.2") {
        return Err(EngineError::InvalidInput(format!(
            "{tag} ships the legacy tdl binary. tdln starts at v0.1.1. Download tdl separately and set TDL_DATA_DIR to an isolated directory before running it"
        )));
    }
    Ok(())
}

/// Picks the highest-semver non-draft release (pre-releases included); tags that are not
/// valid semver are ignored.
pub(super) fn select_newest_release(releases: Vec<GithubRelease>) -> Option<GithubRelease> {
    releases
        .into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| {
            let ver = semver::Version::parse(strip_v_prefix(&r.tag_name)).ok()?;
            Some((ver, r))
        })
        .max_by(|(a, _), (b, _)| a.cmp_precedence(b))
        .map(|(_, r)| r)
}

/// Checks releases for an available update without opening an engine or storage.
pub async fn check_update(
    app: &AppConfig,
    opts: UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateCheckResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let has_custom_base = has_custom_update_base(app, opts.base_url.as_deref());
    let client = build_update_http_client(app, has_custom_base).await?;
    check_update_with_client(app, &client, &opts, cancel).await
}

async fn requested_release(
    app: &AppConfig,
    client: &reqwest::Client,
    opts: &UpdateOptions,
    cancel: &CancelToken,
) -> Result<GithubRelease, EngineError> {
    let release_url = build_release_url(
        app,
        opts.base_url.as_deref(),
        opts.target_version.as_deref(),
    )?;
    let token: Option<Zeroizing<String>> = opts.github_token.clone().or_else(|| {
        std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .map(Zeroizing::new)
    });

    let release = match fetch_release_metadata::<GithubRelease>(
        client,
        &release_url,
        token.as_deref().map(String::as_str),
        cancel,
    )
    .await
    {
        Err(EngineError::NotFound(_)) if opts.target_version.is_none() => {
            let list_url = build_release_list_url(app, opts.base_url.as_deref())?;
            let releases = fetch_release_metadata::<Vec<GithubRelease>>(
                client,
                &list_url,
                token.as_deref().map(String::as_str),
                cancel,
            )
            .await?;
            select_newest_release(releases).ok_or_else(|| {
                EngineError::NotFound(format!(
                    "no published releases found for {UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}"
                ))
            })?
        }
        other => other?,
    };
    if release.draft {
        return Err(EngineError::InvalidResponse(
            "update source returned an unpublished draft".into(),
        ));
    }
    if let Some(requested) = &opts.target_version
        && strip_v_prefix(requested) != strip_v_prefix(&release.tag_name)
    {
        return Err(EngineError::InvalidResponse(
            "release tag does not match the requested version".into(),
        ));
    }
    Ok(release)
}

async fn check_update_with_client(
    app: &AppConfig,
    client: &reqwest::Client,
    opts: &UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateCheckResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    if let Some(tag) = &opts.target_version {
        require_tdln_release(tag)?;
    }
    let (asset_name, _) = asset_name_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let release = requested_release(app, client, opts, cancel).await?;
    require_tdln_release(&release.tag_name)?;
    let current_version = opts
        .current_version
        .clone()
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let cmp = compare_update_versions(&current_version, &release.tag_name)?;
    let update_available = matches!(
        cmp,
        VersionCompare::UpdateAvailable | VersionCompare::UnknownCurrent
    );

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "release '{}' missing asset '{asset_name}'",
                release.tag_name
            ))
        })?;
    let checksum = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUM_ASSET_NAME)
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "release '{}' missing checksum asset '{CHECKSUM_ASSET_NAME}'",
                release.tag_name
            ))
        })?;
    let sig_asset = release
        .assets
        .iter()
        .find(|a| a.name == SIG_ASSET_NAME)
        .or_else(|| release.assets.iter().find(|a| a.name == ASC_ASSET_NAME));

    Ok(UpdateCheckResult {
        current_version,
        latest_version: strip_v_prefix(&release.tag_name).to_string(),
        asset_name: asset_name.to_string(),
        asset_url: asset.browser_download_url.clone(),
        checksum_url: checksum.browser_download_url.clone(),
        signature_url: sig_asset.map(|a| a.browser_download_url.clone()),
        update_available,
        forced: opts.force,
    })
}

/// Downloads, verifies, and atomically replaces the executable without opening an engine.
pub async fn apply_update(
    app: &AppConfig,
    opts: UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateApplyResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    let target_exe_opt = opts.target_executable.clone();
    let force_preflight = opts.force;
    let (exe_path, parent_dir) = tokio::task::spawn_blocking(move || {
        resolve_and_preflight_executable(target_exe_opt.as_deref(), force_preflight)
    })
    .await
    .map_err(|e| EngineError::Io(format!("preflight executable task panicked: {e}")))??;

    let has_custom_base = has_custom_update_base(app, opts.base_url.as_deref());
    let client = build_update_http_client(app, has_custom_base).await?;
    let check = check_update_with_client(app, &client, &opts, cancel).await?;

    if !check.update_available && !opts.force {
        return Ok(UpdateApplyResult {
            check,
            updated: false,
            binary_path: exe_path,
            sha256_hex: String::new(),
            signature_verified: false,
        });
    }

    let (expected_sha256, signature_verified) =
        fetch_verified_asset_sha256(&client, &check, &opts, has_custom_base, cancel).await?;

    let asset_url = parse_and_validate_asset_url(&check.asset_url, has_custom_base)?;

    let parent_for_tmp = parent_dir.clone();
    let mut archive_tmp = tokio::task::spawn_blocking(move || {
        NamedTempFile::new_in(&parent_for_tmp)
            .map_err(|e| EngineError::from_io_with_path(parent_for_tmp.display().to_string(), e))
    })
    .await
    .map_err(|e| EngineError::Io(format!("create temp archive task panicked: {e}")))??;

    let actual_sha256 = stream_download_and_hash(
        &client,
        &asset_url,
        archive_tmp.as_file_mut(),
        MAX_ARCHIVE_BYTES,
        cancel,
    )
    .await?;

    if !constant_time_eq(actual_sha256.as_bytes(), expected_sha256.as_bytes()) {
        return Err(EngineError::Integrity(format!(
            "SHA-256 mismatch for '{}': expected {expected_sha256}, got {actual_sha256}",
            check.asset_name
        )));
    }

    let (_, bin_name) = asset_name_for(std::env::consts::OS, std::env::consts::ARCH)?;
    // Dropping the async caller detaches a running blocking task. Stop it at
    // the pre-swap check without canceling other work that uses the caller's token.
    let cancel = cancel.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let staged = stage_executable(archive_tmp, &check.asset_name, bin_name, &parent_dir)?;
        swap_executable_atomically(staged, &exe_path, &parent_dir, &cancel)?;
        Ok(UpdateApplyResult {
            check,
            updated: true,
            binary_path: exe_path,
            sha256_hex: actual_sha256,
            signature_verified,
        })
    })
    .await
    .map_err(|e| EngineError::Io(format!("update archive extract/swap task panicked: {e}")))?
}

async fn fetch_verified_asset_sha256(
    client: &reqwest::Client,
    check: &UpdateCheckResult,
    opts: &UpdateOptions,
    has_custom_base: bool,
    cancel: &CancelToken,
) -> Result<(String, bool), EngineError> {
    let checksums_url = parse_and_validate_asset_url(&check.checksum_url, has_custom_base)?;
    let checksums_bytes =
        download_bounded_bytes(client, &checksums_url, MAX_CHECKSUM_BYTES, cancel).await?;
    let signature_verified = verify_release_signature(
        client,
        &checksums_bytes,
        check.signature_url.as_deref(),
        opts.signing_public_key.as_ref(),
        opts.require_signature,
        has_custom_base,
        cancel,
    )
    .await?;
    let checksums_str = std::str::from_utf8(&checksums_bytes)
        .map_err(|_| EngineError::Integrity(format!("{CHECKSUM_ASSET_NAME} is not valid UTF-8")))?;
    let checksums = parse_checksums_txt(checksums_str)?;
    let expected = checksums.get(&check.asset_name).cloned().ok_or_else(|| {
        EngineError::Integrity(format!(
            "{CHECKSUM_ASSET_NAME} missing digest for '{}'",
            check.asset_name
        ))
    })?;
    Ok((expected, signature_verified))
}

fn stage_executable(
    mut archive_tmp: NamedTempFile,
    asset_name: &str,
    bin_name: &str,
    parent_dir: &std::path::Path,
) -> Result<NamedTempFile, EngineError> {
    archive_tmp
        .as_file_mut()
        .rewind()
        .map_err(|e| EngineError::from_io_with_path(archive_tmp.path().display().to_string(), e))?;
    let mut staged_bin = NamedTempFile::new_in(parent_dir)
        .map_err(|e| EngineError::from_io_with_path(parent_dir.display().to_string(), e))?;

    if asset_name.ends_with(".zip") {
        extract_binary_from_zip(archive_tmp.as_file(), bin_name, staged_bin.as_file_mut())?;
    } else if asset_name.ends_with(".tar.gz") {
        extract_binary_from_targz(archive_tmp.as_file(), bin_name, staged_bin.as_file_mut())?;
    } else {
        return Err(EngineError::InvalidInput(format!(
            "unsupported update archive format '{asset_name}'"
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged_bin
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(|e| {
                EngineError::from_io_with_path(staged_bin.path().display().to_string(), e)
            })?;
    }
    staged_bin
        .as_file()
        .sync_all()
        .map_err(|e| EngineError::from_io_with_path(staged_bin.path().display().to_string(), e))?;

    Ok(staged_bin)
}

#[cfg(test)]
mod release_selection_tests {
    use super::{GithubRelease, select_newest_release};

    fn rel(tag: &str, draft: bool) -> GithubRelease {
        GithubRelease {
            tag_name: tag.to_string(),
            draft,
            assets: Vec::new(),
        }
    }

    #[test]
    fn picks_highest_semver_including_prereleases() {
        let picked = select_newest_release(vec![
            rel("v0.1.0-rc.1", false),
            rel("v0.1.0-rc.2", false),
            rel("v0.0.9", false),
        ])
        .map(|r| r.tag_name);
        assert_eq!(picked.as_deref(), Some("v0.1.0-rc.2"));
    }

    #[test]
    fn skips_drafts_and_non_semver_tags() {
        let picked = select_newest_release(vec![
            rel("v9.0.0", true),
            rel("nightly", false),
            rel("v0.1.0-rc.1", false),
        ])
        .map(|r| r.tag_name);
        assert_eq!(picked.as_deref(), Some("v0.1.0-rc.1"));
    }

    #[test]
    fn empty_or_all_drafts_yields_none() {
        assert!(select_newest_release(Vec::new()).is_none());
        assert!(select_newest_release(vec![rel("v1.0.0", true)]).is_none());
    }
}
