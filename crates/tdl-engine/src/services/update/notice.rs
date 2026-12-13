//! The "a newer release is out" notice shared by the CLI and the TUI.
//!
//! At most once a day `tdln` asks GitHub for the latest *stable* release (never drafts or
//! pre-releases) and remembers the answer in `update-check.json` in the data directory.
//! The notice itself is drawn from that file, so showing it costs no network round trip.
//! A version the user turned down is remembered and never offered again; a newer one is.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tdl_core::AppConfig;
use tempfile::NamedTempFile;

use super::channel::{InstallChannel, UpdateRoute};
use super::client::{
    build_release_url, build_update_http_client, fetch_release_metadata, has_custom_update_base,
};
use super::{UPDATE_REPO_NAME, UPDATE_REPO_OWNER};
use crate::CancelToken;
use crate::error::EngineError;

/// The file in the data directory that caches the last check and the user's answers.
pub const NOTICE_STATE_FILE: &str = "update-check.json";

/// Boolean variable that turns update checks and notices off.
pub const NO_UPDATE_CHECK_ENV: &str = "TDLN_NO_UPDATE_CHECK";

// Cache writes are normally a single rename. A stuck writer must not
// keep an interactive command or a closing TUI waiting indefinitely.
const NOTICE_LOCK_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a successful check is trusted before GitHub is asked again.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long to wait after a failed check (offline, rate-limited) before trying again.
pub(crate) const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60 * 60);

/// How long a started check holds off other `tdln` processes from starting their own.
pub(crate) const CHECK_IN_FLIGHT: Duration = Duration::from_secs(60);

/// How long an unanswered notice stays quiet once shown, so it reads as a daily reminder.
pub(crate) const REMIND_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound on one check, connection and response included.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything `tdln` remembers about update checks, in `update-check.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoticeState {
    /// Unix seconds of the last successful check.
    pub checked_at: u64,
    /// Unix seconds of the last failed check.
    pub failed_at: u64,
    /// Unix seconds a background check last started, so parallel runs start only one.
    pub started_at: u64,
    /// The latest stable version the last successful check saw (`0.1.7`).
    pub latest: Option<String>,
    /// The version the user chose not to update to.
    pub skipped: Option<String>,
    /// The version last shown without an answer, and when.
    pub reminded: Option<String>,
    pub reminded_at: u64,
    /// Notices turned off with `tdln update --notify off`.
    pub disabled: bool,
}

impl NoticeState {
    /// Reads the state at `path`; a missing, symlinked, oversized, or unreadable file is the empty state.
    pub fn load(path: &Path) -> Self {
        const MAX_NOTICE_FILE_BYTES: u64 = 64 * 1024;
        let Ok(file) = crate::disk::open_regular_file(path, "update notice") else {
            return Self::default();
        };
        if file
            .metadata()
            .ok()
            .is_none_or(|m| m.len() > MAX_NOTICE_FILE_BYTES)
        {
            return Self::default();
        }
        let mut bytes = Vec::new();
        if file
            .take(MAX_NOTICE_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_NOTICE_FILE_BYTES
        {
            return Self::default();
        }
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    /// Writes the state to `path` atomically. The data directory is never created here: a
    /// missing directory means `tdln` has not been set up, and the write is skipped.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if path.file_name().is_none()
            || crate::disk::strip_trailing_for_lstat(path).as_os_str() != path.as_os_str()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "notice path '{}' does not name a regular file",
                    path.display()
                ),
            ));
        }
        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = crate::disk::strip_trailing_for_lstat(dir);
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing symlink notice directory '{}'", dir.display()),
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "notice directory '{}' exists and is not a directory",
                        dir.display()
                    ),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing non-regular notice file '{}'", path.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        // A cache, so no fsync: a lost write only means one more check.
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Reloads `path`, applies `change`, and saves under a cross-process lock; every I/O error
    /// is ignored, since a notice is never worth failing a command over.
    pub fn update(path: &Path, change: impl FnOnce(&mut Self)) -> Self {
        let mut state = Self::load(path);
        match lock_notice(path) {
            Ok(_lock) => {
                state = Self::load(path);
                change(&mut state);
                let _ = state.save(path);
            }
            _ => change(&mut state),
        }
        state
    }

    /// Test eligibility and commit the change in one critical section. A false
    /// result leaves the cache untouched.
    fn update_if(path: &Path, change: impl FnOnce(&mut Self) -> bool) -> std::io::Result<bool> {
        let _lock = lock_notice(path)?;
        let mut state = Self::load(path);
        if !change(&mut state) {
            return Ok(false);
        }
        state.save(path)?;
        Ok(true)
    }

    /// Whether GitHub should be asked again at `now` (Unix seconds).
    pub fn check_due(&self, now: u64) -> bool {
        !self.disabled
            && elapsed(self.checked_at, now) >= CHECK_INTERVAL.as_secs()
            && elapsed(self.failed_at, now) >= RETRY_AFTER_FAILURE.as_secs()
            && elapsed(self.started_at, now) >= CHECK_IN_FLIGHT.as_secs()
    }

    /// The notice to show at `now` to a `current` build, if any: the cached latest release is
    /// newer, the user has not turned it down, and it was not shown in the last day.
    pub fn pending(&self, current: &str, now: u64) -> Option<UpdateNotice> {
        if self.disabled {
            return None;
        }
        let latest = self.latest.as_deref()?;
        if !is_newer_stable(current, latest) || same_version(self.skipped.as_deref(), latest) {
            return None;
        }
        if same_version(self.reminded.as_deref(), latest)
            && elapsed(self.reminded_at, now) < REMIND_INTERVAL.as_secs()
        {
            return None;
        }
        Some(UpdateNotice {
            current: super::strip_v_prefix(current).to_string(),
            latest: super::strip_v_prefix(latest).to_string(),
        })
    }
}

fn lock_notice(path: &Path) -> std::io::Result<File> {
    let lock_path = path.with_extension("lock");
    let parent = lock_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "notice lock parent '{}' is not a directory",
                    parent.display()
                ),
            ));
        }
        Err(err) => return Err(err),
    }
    let file = tdl_storage::open_secure_rw(&lock_path)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= NOTICE_LOCK_TIMEOUT => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for the update notice lock",
                ));
            }
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Seconds from `then` to `now`; a `then` in the future (a clock moved back) counts as long ago.
fn elapsed(then: u64, now: u64) -> u64 {
    if then > now { u64::MAX } else { now - then }
}

fn same_version(a: Option<&str>, b: &str) -> bool {
    a.is_some_and(|a| super::strip_v_prefix(a) == super::strip_v_prefix(b))
}

/// Whether `latest` is a stable release newer than `current`. Pre-release tags never count,
/// build metadata is ignored, and an unparsable `current` is never nagged.
pub fn is_newer_stable(current: &str, latest: &str) -> bool {
    let Ok(latest) = semver::Version::parse(super::strip_v_prefix(latest)) else {
        return false;
    };
    let Ok(current) = semver::Version::parse(super::strip_v_prefix(current)) else {
        return false;
    };
    if !latest.pre.is_empty() {
        return false;
    }
    latest.cmp_precedence(&current).is_gt()
}

/// A newer stable release than the running one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateNotice {
    /// The running version (`0.1.6`).
    pub current: String,
    /// The newer stable version (`0.1.7`).
    pub latest: String,
}

impl UpdateNotice {
    /// The GitHub page of the release.
    pub fn release_url(&self) -> String {
        format!(
            "https://github.com/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases/tag/v{}",
            self.latest
        )
    }
}

/// Whether the environment turns update checks off: `TDLN_NO_UPDATE_CHECK` is true, or `CI`
/// is set to anything but an explicit false. A malformed `TDLN_NO_UPDATE_CHECK` counts as
/// off, since staying quiet is the safe reading.
pub fn update_check_disabled_by_env<F>(get_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let off = get_env(NO_UPDATE_CHECK_ENV)
        .filter(|v| !v.trim().is_empty())
        .is_some_and(|v| tdl_core::parse_env_bool(&v, NO_UPDATE_CHECK_ENV).unwrap_or(true));
    let ci = get_env("CI").is_some_and(|v| {
        let v = v.trim().to_ascii_lowercase();
        !v.is_empty() && v != "0" && v != "false" && v != "no" && v != "off"
    });
    off || ci
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Asks GitHub (or `TDLN_UPDATE_BASE_URL`) for the latest stable release over the configured
/// proxy, within ten seconds. `Ok(None)` when there is no stable release yet.
pub async fn fetch_latest_stable(
    app: &AppConfig,
    cancel: &CancelToken,
) -> Result<Option<String>, EngineError> {
    let fetch = async {
        let client = build_update_http_client(app, has_custom_update_base(app, None)).await?;
        let url = build_release_url(app, None, None)?;
        match fetch_release_metadata::<LatestRelease>(&client, &url, None, cancel).await {
            Ok(rel) if !rel.draft && !rel.prerelease => {
                let ver = super::strip_v_prefix(&rel.tag_name);
                Ok(semver::Version::parse(ver)
                    .ok()
                    .filter(|v| v.pre.is_empty())
                    .map(|_| ver.to_string()))
            }
            Ok(_) | Err(EngineError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(EngineError::Canceled),
        res = tokio::time::timeout(FETCH_TIMEOUT, fetch) => res.unwrap_or_else(|_| {
            Err(EngineError::Protocol(format!(
                "update check timed out after {}s",
                FETCH_TIMEOUT.as_secs()
            )))
        }),
    }
}

/// Current Unix time in seconds.
pub(crate) fn unix_now() -> u64 {
    (crate::scheduler::now_unix_ms().max(0) as u64) / 1000
}

/// One install's update notices: where its state lives, which version runs, how it updates.
#[derive(Debug, Clone)]
pub struct UpdateNotifier {
    app: AppConfig,
    state_path: PathBuf,
    current: String,
    channel: InstallChannel,
}

impl UpdateNotifier {
    /// Notices for a `current` build installed through `channel`, using `app` for the data
    /// directory and the network settings (proxy, CA, `TDLN_UPDATE_BASE_URL`).
    pub fn new(app: AppConfig, current: impl Into<String>, channel: InstallChannel) -> Self {
        let state_path = app.data_dir.join(NOTICE_STATE_FILE);
        Self {
            app,
            state_path,
            current: current.into(),
            channel,
        }
    }

    pub fn app(&self) -> &AppConfig {
        &self.app
    }

    pub fn channel(&self) -> &InstallChannel {
        &self.channel
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// Whether this channel shows notices at all (containers do not).
    pub fn applies(&self) -> bool {
        self.channel.route(&self.current) != UpdateRoute::Silent
    }

    pub fn state(&self) -> NoticeState {
        NoticeState::load(&self.state_path)
    }

    /// Whether a check is currently due. Use [`Self::refresh_if_due`] to run it.
    pub fn check_due(&self) -> bool {
        self.applies() && self.state().check_due(unix_now())
    }

    /// Records the start of an externally coordinated check.
    pub fn mark_check_started(&self) {
        let now = unix_now();
        NoticeState::update(&self.state_path, |s| s.started_at = now);
    }

    /// Run the daily check only if this process claims it. The lock protects
    /// the deadline check and the start timestamp, never the HTTP request.
    pub async fn refresh_if_due(&self, cancel: &CancelToken) -> bool {
        if !self.applies() || cancel.is_cancelled() {
            return false;
        }
        let path = self.state_path.clone();
        let claimed = tokio::task::spawn_blocking(move || {
            // Avoid even opening the lock for disabled or fresh caches.
            // Check again under the lock to coordinate concurrent starts.
            if !NoticeState::load(&path).check_due(unix_now()) {
                return Ok(false);
            }
            NoticeState::update_if(&path, |state| {
                let now = unix_now();
                if !state.check_due(now) {
                    return false;
                }
                state.started_at = now;
                true
            })
        })
        .await;
        if !matches!(claimed, Ok(Ok(true))) {
            return false;
        }
        self.refresh(cancel).await;
        true
    }

    /// Runs one check and records its outcome; a canceled check records nothing.
    pub async fn refresh(&self, cancel: &CancelToken) -> NoticeState {
        let result = fetch_latest_stable(&self.app, cancel).await;
        let now = unix_now();
        let state_path = self.state_path.clone();
        match result {
            Ok(latest) => tokio::task::spawn_blocking(move || {
                NoticeState::update(&state_path, |s| {
                    s.checked_at = now;
                    s.failed_at = 0;
                    s.latest = latest;
                })
            })
            .await
            .unwrap_or_default(),
            Err(EngineError::Canceled) => {
                tokio::task::spawn_blocking(move || NoticeState::load(&state_path))
                    .await
                    .unwrap_or_default()
            }
            Err(err) => {
                tracing::debug!("update check failed: {err}");
                tokio::task::spawn_blocking(move || {
                    NoticeState::update(&state_path, |s| s.failed_at = now)
                })
                .await
                .unwrap_or_default()
            }
        }
    }

    /// The notice to show now, if any.
    pub fn pending(&self) -> Option<UpdateNotice> {
        if !self.applies() {
            return None;
        }
        self.state().pending(&self.current, unix_now())
    }

    /// Claim this release's daily reminder immediately before displaying it.
    /// Concurrent commands and newer cached versions can invalidate an earlier
    /// `pending` result. No lock is held while the user considers the offer.
    pub fn claim_notice(&self, expected: &UpdateNotice) -> bool {
        self.applies()
            && NoticeState::update_if(&self.state_path, |state| {
                let now = unix_now();
                if state.pending(&self.current, now).as_ref() != Some(expected) {
                    return false;
                }
                state.reminded = Some(expected.latest.clone());
                state.reminded_at = now;
                true
            })
            .unwrap_or(false)
    }

    /// How to update to `notice`'s release on this install.
    pub fn route(&self, notice: &UpdateNotice) -> UpdateRoute {
        self.channel.route(&notice.latest)
    }

    /// Remembers that the user does not want `version`; a later release is offered again.
    pub fn skip(&self, version: &str) {
        let version = super::strip_v_prefix(version).to_string();
        NoticeState::update(&self.state_path, |s| s.skipped = Some(version));
    }

    /// Notes that `version` was shown and left unanswered, so it waits a day before the
    /// next reminder.
    pub fn remind_later(&self, version: &str) {
        let version = super::strip_v_prefix(version).to_string();
        let now = unix_now();
        NoticeState::update(&self.state_path, |s| {
            s.reminded = Some(version);
            s.reminded_at = now;
        });
    }

    /// Turns notices on or off for this data directory, creating it if needed.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), EngineError> {
        tdl_storage::ensure_secure_dir(&self.app.data_dir)?;
        tdl_storage::validate_file_target_path(&self.state_path)?;
        NoticeState::update_if(&self.state_path, |state| {
            state.disabled = !enabled;
            true
        })
        .map(|_| ())
        .map_err(|e| EngineError::from_io_with_path(self.state_path.display().to_string(), e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 1_800_000_000;

    fn cached(latest: &str) -> NoticeState {
        NoticeState {
            checked_at: NOW,
            latest: Some(latest.to_string()),
            ..NoticeState::default()
        }
    }

    #[test]
    fn only_newer_stable_releases_count() {
        assert!(is_newer_stable("0.1.6", "0.1.7"));
        assert!(is_newer_stable("v0.1.6", "v0.2.0"));
        assert!(is_newer_stable("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer_stable("0.1.6", "0.1.5"));
        assert!(!is_newer_stable("0.1.6", "0.1.6"));
        assert!(!is_newer_stable("0.1.6", "0.1.7-rc.1"));
        assert!(!is_newer_stable("0.1.6+build.1", "0.1.6+build.2"));
        assert!(!is_newer_stable("dev", "0.1.7"));
        assert!(!is_newer_stable("0.1.6", "nightly"));
        assert!(is_newer_stable("0.1.6", "1.0.0"));
        assert!(!is_newer_stable("1.10.0", "1.9.9"));
    }

    #[test]
    fn checks_run_daily_and_back_off_an_hour_after_a_failure() {
        let fresh = NoticeState::default();
        assert!(fresh.check_due(NOW), "a first run checks");
        let checked = cached("0.1.7");
        assert!(!checked.check_due(NOW + DAY - 1));
        assert!(checked.check_due(NOW + DAY));

        let failed = NoticeState {
            failed_at: NOW,
            ..NoticeState::default()
        };
        assert!(!failed.check_due(NOW + 59 * 60));
        assert!(failed.check_due(NOW + 60 * 60));

        // A clock that moved back does not freeze checks for a day.
        assert!(cached("0.1.7").check_due(NOW - 10));

        // A check another process started a moment ago is left to finish.
        let started = NoticeState {
            started_at: NOW,
            ..NoticeState::default()
        };
        assert!(!started.check_due(NOW + 59));
        assert!(started.check_due(NOW + 60));

        let off = NoticeState {
            disabled: true,
            ..NoticeState::default()
        };
        assert!(!off.check_due(NOW));
    }

    #[test]
    fn a_pending_notice_needs_a_newer_unskipped_unreminded_release() {
        assert_eq!(
            cached("0.1.7").pending("0.1.6", NOW),
            Some(UpdateNotice {
                current: "0.1.6".to_string(),
                latest: "0.1.7".to_string()
            })
        );
        assert_eq!(cached("0.1.5").pending("0.1.6", NOW), None);
        assert_eq!(NoticeState::default().pending("0.1.6", NOW), None);

        let skipped = NoticeState {
            skipped: Some("v0.1.7".to_string()),
            ..cached("0.1.7")
        };
        assert_eq!(skipped.pending("0.1.6", NOW), None, "a turned-down version");
        let newer = NoticeState {
            latest: Some("0.1.8".to_string()),
            ..skipped
        };
        assert!(
            newer.pending("0.1.6", NOW).is_some(),
            "the next release asks again"
        );

        let reminded = NoticeState {
            reminded: Some("0.1.7".to_string()),
            reminded_at: NOW,
            ..cached("0.1.7")
        };
        assert_eq!(reminded.pending("0.1.6", NOW + DAY - 1), None);
        assert!(reminded.pending("0.1.6", NOW + DAY).is_some());

        let off = NoticeState {
            disabled: true,
            ..cached("0.1.7")
        };
        assert_eq!(off.pending("0.1.6", NOW), None);
    }

    #[test]
    fn env_switches_turn_checks_off() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert!(!update_check_disabled_by_env(env(&[])));
        assert!(update_check_disabled_by_env(env(&[(
            NO_UPDATE_CHECK_ENV,
            "1"
        )])));
        assert!(update_check_disabled_by_env(env(&[(
            NO_UPDATE_CHECK_ENV,
            "maybe"
        )])));
        assert!(!update_check_disabled_by_env(env(&[(
            NO_UPDATE_CHECK_ENV,
            "off"
        )])));
        assert!(!update_check_disabled_by_env(env(&[(
            NO_UPDATE_CHECK_ENV,
            ""
        )])));
        assert!(update_check_disabled_by_env(env(&[("CI", "true")])));
        assert!(update_check_disabled_by_env(env(&[("CI", "1")])));
        assert!(!update_check_disabled_by_env(env(&[("CI", "false")])));
        assert!(!update_check_disabled_by_env(env(&[("CI", "")])));
    }

    #[test]
    fn state_round_trips_and_never_creates_the_data_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(NOTICE_STATE_FILE);
        let state = NoticeState {
            skipped: Some("0.1.7".to_string()),
            ..cached("0.1.8")
        };
        state.save(&path).expect("save");
        assert_eq!(NoticeState::load(&path), state);

        std::fs::write(&path, b"{not json").expect("corrupt");
        assert_eq!(NoticeState::load(&path), NoticeState::default());

        let missing = tmp.path().join("absent").join(NOTICE_STATE_FILE);
        NoticeState::update(&missing, |s| s.checked_at = NOW);
        assert!(!missing.parent().expect("parent").exists());

        // Unknown and missing fields load leniently, for files from other versions.
        std::fs::write(&path, br#"{"latest":"0.2.0","future_field":1}"#).expect("write");
        assert_eq!(NoticeState::load(&path).latest.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn the_notifier_remembers_answers_and_respects_the_switch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app = AppConfig {
            data_dir: tmp.path().join("data"),
            ..AppConfig::default()
        };
        let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
        notifier.set_enabled(true).expect("creates the data dir");
        NoticeState::update(notifier.state_path(), |s| {
            s.checked_at = unix_now();
            s.latest = Some("0.1.7".to_string());
        });
        assert!(!notifier.check_due());
        assert!(notifier.pending().is_some());
        NoticeState::update(notifier.state_path(), |s| s.checked_at = 0);
        assert!(notifier.check_due());
        notifier.mark_check_started();
        assert!(!notifier.check_due(), "one check at a time");

        notifier.remind_later("0.1.7");
        assert!(notifier.pending().is_none(), "quiet for a day once shown");
        NoticeState::update(notifier.state_path(), |s| s.reminded_at = 0);
        assert!(notifier.pending().is_some());

        notifier.skip("v0.1.7");
        assert!(notifier.pending().is_none());
        NoticeState::update(notifier.state_path(), |s| s.latest = Some("0.1.8".into()));
        assert!(notifier.pending().is_some());

        notifier.set_enabled(false).expect("turn off");
        assert!(notifier.pending().is_none());
        assert!(!notifier.check_due());

        let container = UpdateNotifier::new(
            AppConfig {
                data_dir: tmp.path().join("data"),
                ..AppConfig::default()
            },
            "0.1.6",
            InstallChannel::Container,
        );
        notifier.set_enabled(true).expect("turn on");
        assert!(!container.applies());
        assert!(container.pending().is_none());
        assert!(!container.check_due());
    }

    #[test]
    fn stale_offers_cannot_claim_a_newer_reminder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app = AppConfig {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        };
        let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
        cached("0.1.7").save(notifier.state_path()).expect("seed");
        let old = notifier.pending().expect("pending");
        cached("0.1.8")
            .save(notifier.state_path())
            .expect("refresh");
        assert!(!notifier.claim_notice(&old));
        let new = notifier.pending().expect("newer version");
        assert!(notifier.claim_notice(&new));
        assert!(!notifier.claim_notice(&new));
        assert_eq!(notifier.state().reminded.as_deref(), Some("0.1.8"));
    }

    #[test]
    fn concurrent_notice_updates_preserve_all_fields() {
        const CHILD_ENV: &str = "TDLN_NOTICE_LOCK_TEST_CHILD";
        const PATH_ENV: &str = "TDLN_NOTICE_LOCK_TEST_PATH";
        const GATE_ENV: &str = "TDLN_NOTICE_LOCK_TEST_GATE";
        if let Ok(mode) = std::env::var(CHILD_ENV) {
            let path = PathBuf::from(std::env::var_os(PATH_ENV).expect("child path"));
            let gate = PathBuf::from(std::env::var_os(GATE_ENV).expect("child gate"));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !gate.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for gate"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            for _ in 0..10 {
                NoticeState::update_if(&path, |state| {
                    if mode == "disable" {
                        state.disabled = true;
                    } else {
                        state.skipped = Some("0.1.7".to_string());
                    }
                    true
                })
                .expect("child notice update");
            }
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        for round in 0..5 {
            let path = tmp.path().join(format!("notice-{round}.json"));
            let gate = tmp.path().join(format!("gate-{round}"));
            let children: Vec<_> = ["disable", "skip"]
                .into_iter()
                .map(|mode| {
                    std::process::Command::new(std::env::current_exe().expect("test binary"))
                        .args([
                            "--exact",
                            "services::update::notice::tests::concurrent_notice_updates_preserve_all_fields",
                        ])
                        .env(CHILD_ENV, mode)
                        .env(PATH_ENV, &path)
                        .env(GATE_ENV, &gate)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .expect("spawn notice updater")
                })
                .collect();
            std::fs::write(&gate, b"go").expect("open gate");
            for mut child in children {
                assert!(child.wait().expect("wait notice updater").success());
            }
            let state = NoticeState::load(&path);
            assert!(state.disabled, "disabled update was lost in round {round}");
            assert_eq!(state.skipped.as_deref(), Some("0.1.7"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_and_set_enabled_reject_symlinks_and_trailing_slashes() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).expect("mkdir");
        let sym_dir = tmp.path().join("sym_data");
        symlink(&real_dir, &sym_dir).expect("symlink dir");

        let state = cached("0.1.8");
        let via_sym_dir = sym_dir.join(NOTICE_STATE_FILE);
        assert_eq!(
            state.save(&via_sym_dir).expect_err("symlinked dir").kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(!real_dir.join(NOTICE_STATE_FILE).exists());

        let trailing_slash =
            PathBuf::from(format!("{}/", real_dir.join(NOTICE_STATE_FILE).display()));
        let trailing_dot = real_dir.join(NOTICE_STATE_FILE).join(".");
        for bad in [&trailing_slash, &trailing_dot] {
            assert_eq!(
                state.save(bad).expect_err("invalid target").kind(),
                std::io::ErrorKind::InvalidInput
            );
        }

        let sym_dir_slash = PathBuf::from(format!("{}/", sym_dir.display()));
        for bad_dir in [&sym_dir, &sym_dir_slash] {
            let notifier = UpdateNotifier::new(
                AppConfig {
                    data_dir: bad_dir.clone(),
                    ..AppConfig::default()
                },
                "0.1.6",
                InstallChannel::Standalone,
            );
            assert!(matches!(
                notifier.set_enabled(false),
                Err(EngineError::UnsafePath(_))
            ));
        }

        // A valid data_dir containing a symlinked or directory notice file must also fail with UnsafePath.
        let sym_notice_dir = tmp.path().join("dir_with_sym_notice");
        std::fs::create_dir(&sym_notice_dir).expect("mkdir");
        let victim = tmp.path().join("victim.json");
        std::fs::write(&victim, b"{}").expect("write victim");
        symlink(&victim, sym_notice_dir.join(NOTICE_STATE_FILE)).expect("symlink notice");
        let sym_notifier = UpdateNotifier::new(
            AppConfig {
                data_dir: sym_notice_dir,
                ..AppConfig::default()
            },
            "0.1.6",
            InstallChannel::Standalone,
        );
        assert!(matches!(
            sym_notifier.set_enabled(false),
            Err(EngineError::UnsafePath(_))
        ));

        let dir_notice_dir = tmp.path().join("dir_with_dir_notice");
        std::fs::create_dir_all(dir_notice_dir.join(NOTICE_STATE_FILE)).expect("mkdir notice dir");
        assert_eq!(
            state
                .save(&dir_notice_dir.join(NOTICE_STATE_FILE))
                .expect_err("directory notice")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        let dir_notifier = UpdateNotifier::new(
            AppConfig {
                data_dir: dir_notice_dir,
                ..AppConfig::default()
            },
            "0.1.6",
            InstallChannel::Standalone,
        );
        assert!(matches!(
            dir_notifier.set_enabled(false),
            Err(EngineError::UnsafePath(_))
        ));

        // A regular file where the notice parent directory should be must fail instead of returning Ok(()).
        let file_as_dir = tmp.path().join("not_a_dir");
        std::fs::write(&file_as_dir, b"x").expect("write file_as_dir");
        assert_eq!(
            state
                .save(&file_as_dir.join(NOTICE_STATE_FILE))
                .expect_err("non-dir parent")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
}
