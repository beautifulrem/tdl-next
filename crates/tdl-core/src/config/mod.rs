use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use tdl_protocol::{ProxyConfig, validate_download_chunk};
use zeroize::Zeroize as _;

use crate::error::CoreError;

mod duration;
mod http;
#[cfg(test)]
mod tests;

pub use duration::parse_go_duration;
pub use http::{read_bounded_ca_pem, redact_url_credentials};

/// Default download filename template.
pub const DEFAULT_DL_TEMPLATE: &str = "{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}";

/// Built-in TDL Next API ID, registered by beautifulrem. Telegram shows the app title
/// registered for this ID in the active-sessions list.
const BUILTIN_APP_ID: i32 = 32_190_320;
/// Built-in TDL Next API hash.
///
/// Sessions created with an earlier built-in app (Go `tdl`'s 15055931) keep the credentials
/// stored with them, since an authorization stays bound to the app that created it.
const BUILTIN_APP_HASH: &str = "9ed80f256cff03113bf4055ef13fdd18";

/// Telegram Desktop API ID (`pkg/tclient/app.go`).
const DESKTOP_APP_ID: i32 = 2040;
/// Telegram Desktop API hash (`pkg/tclient/app.go`).
const DESKTOP_APP_HASH: &str = "b18441a1ff607e10a989891a5462e627";

/// Validated account/storage namespace (`-n` / `--ns`, `TDLN_NS`).
///
/// Must start with `[A-Za-z0-9]`, contain only `[A-Za-z0-9._-]`, be 1..=64 bytes,
/// and never contain `..`, `/`, `\`, NUL, or whitespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct Namespace(String);

impl Namespace {
    /// Creates and validates a namespace string.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, CoreError> {
        let s = raw.as_ref();
        if s.is_empty() || s.len() > 64 {
            return Err(CoreError::InvalidNamespace(format!(
                "namespace length must be 1..=64, got {}",
                s.len()
            )));
        }
        if s.contains("..") {
            return Err(CoreError::InvalidNamespace(
                "namespace must not contain '..'".to_string(),
            ));
        }
        let mut chars = s.chars();
        let Some(first) = chars.next() else {
            return Err(CoreError::InvalidNamespace(
                "namespace must not be empty".to_string(),
            ));
        };
        if !first.is_ascii_alphanumeric() {
            return Err(CoreError::InvalidNamespace(format!(
                "namespace must start with ASCII alphanumeric, got '{first}'"
            )));
        }
        for ch in chars {
            if !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-') {
                return Err(CoreError::InvalidNamespace(format!(
                    "namespace contains invalid character '{ch}'"
                )));
            }
        }
        Ok(Self(s.to_string()))
    }

    /// Returns the validated namespace slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Namespace {
    fn default() -> Self {
        Self("default".to_string())
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Namespace {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for Namespace {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Telegram API application profile.
///
/// Custom `Debug` implementation redacts `api_hash`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppProfile {
    Builtin { api_id: i32, api_hash: String },
    Desktop { api_id: i32, api_hash: String },
    Custom { api_id: i32, api_hash: String },
}

impl AppProfile {
    /// Built-in default profile matching Go `AppBuiltin`.
    pub fn builtin() -> Self {
        Self::Builtin {
            api_id: BUILTIN_APP_ID,
            api_hash: BUILTIN_APP_HASH.to_string(),
        }
    }

    /// Telegram Desktop profile matching Go `AppDesktop`.
    pub fn desktop() -> Self {
        Self::Desktop {
            api_id: DESKTOP_APP_ID,
            api_hash: DESKTOP_APP_HASH.to_string(),
        }
    }

    /// Custom API credentials profile.
    pub fn custom(api_id: i32, api_hash: impl Into<String>) -> Result<Self, CoreError> {
        let profile = Self::Custom {
            api_id,
            api_hash: api_hash.into(),
        };
        profile.validate()?;
        Ok(profile)
    }

    /// Reconstructs an [`AppProfile`] from persisted `(api_id, api_hash)` credentials.
    pub fn from_stored_credentials(api_id: i32, api_hash: &str) -> Option<Self> {
        if api_id <= 0 || api_hash.trim().is_empty() {
            return None;
        }
        if api_id == BUILTIN_APP_ID && api_hash == BUILTIN_APP_HASH {
            Some(Self::builtin())
        } else if api_id == DESKTOP_APP_ID && api_hash == DESKTOP_APP_HASH {
            Some(Self::desktop())
        } else {
            Self::custom(api_id, api_hash).ok()
        }
    }

    /// Returns the canonical lowercase profile kind (`"builtin"`, `"desktop"`, or `"custom"`).
    pub const fn kind_label(&self) -> &'static str {
        match self {
            Self::Builtin { .. } => "builtin",
            Self::Desktop { .. } => "desktop",
            Self::Custom { .. } => "custom",
        }
    }

    pub fn api_id(&self) -> i32 {
        match self {
            Self::Builtin { api_id, .. }
            | Self::Desktop { api_id, .. }
            | Self::Custom { api_id, .. } => *api_id,
        }
    }

    pub fn api_hash(&self) -> &str {
        match self {
            Self::Builtin { api_hash, .. }
            | Self::Desktop { api_hash, .. }
            | Self::Custom { api_hash, .. } => api_hash,
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.api_id() <= 0 {
            return Err(CoreError::InvalidConfig(format!(
                "api_id must be positive, got {}",
                self.api_id()
            )));
        }
        if self.api_hash().trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "api_hash must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}

impl Default for AppProfile {
    fn default() -> Self {
        Self::builtin()
    }
}

impl fmt::Debug for AppProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Builtin { .. } => "Builtin",
            Self::Desktop { .. } => "Desktop",
            Self::Custom { .. } => "Custom",
        };
        f.debug_struct(name)
            .field("api_id", &self.api_id())
            .field("api_hash", &"[REDACTED]")
            .finish()
    }
}

impl Drop for AppProfile {
    fn drop(&mut self) {
        match self {
            Self::Builtin { api_hash, .. }
            | Self::Desktop { api_hash, .. }
            | Self::Custom { api_hash, .. } => api_hash.zeroize(),
        }
    }
}

/// Storage backend kind (`--storage type=...`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageKind {
    #[default]
    Sqlite,
}

/// Storage configuration parsed from `--storage` / `TDLN_STORAGE`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    pub kind: StorageKind,
    /// `path=` from the spec, kept so old specs still parse. Storage never reads it: the
    /// database always lives in the data directory, and the CLI warns when it is set.
    pub path: Option<PathBuf>,
}

impl StorageConfig {
    /// Parses `--storage` driver strings like `"type=sqlite,path=/tmp/tdln.sqlite"` or `"sqlite"`.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        if !trimmed.contains('=') {
            let kind = parse_storage_kind(trimmed)?;
            return Ok(Self { kind, path: None });
        }

        let mut kind: Option<StorageKind> = None;
        let mut path: Option<PathBuf> = None;
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').ok_or_else(|| {
                CoreError::InvalidConfig(format!("invalid storage segment '{part}'"))
            })?;
            match k.trim().to_ascii_lowercase().as_str() {
                "type" => kind = Some(parse_storage_kind(v.trim())?),
                "path" => {
                    let p = v.trim();
                    if p.is_empty() {
                        return Err(CoreError::InvalidConfig(
                            "storage path must not be empty".to_string(),
                        ));
                    }
                    path = Some(PathBuf::from(p));
                }
                other => {
                    return Err(CoreError::InvalidConfig(format!(
                        "unknown storage option '{other}'"
                    )));
                }
            }
        }
        Ok(Self {
            kind: kind.unwrap_or(StorageKind::Sqlite),
            path,
        })
    }
}

fn parse_storage_kind(s: &str) -> Result<StorageKind, CoreError> {
    match s.to_ascii_lowercase().as_str() {
        "sqlite" => Ok(StorageKind::Sqlite),
        other => Err(CoreError::InvalidConfig(format!(
            "unsupported storage type '{other}' (only 'sqlite' is supported)"
        ))),
    }
}

/// Pure-domain application configuration with Go `tdl` flag/env defaults and strict TLS.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub namespace: Namespace,
    pub data_dir: PathBuf,
    pub storage: StorageConfig,
    pub proxy: ProxyConfig,
    pub custom_ca_pem_path: Option<PathBuf>,
    pub ntp_server: Option<String>,
    pub reconnect_timeout: Option<Duration>,
    pub threads: usize,
    pub limit: usize,
    pub pool_size: usize,
    pub delay: Duration,
    pub part_size: i32,
    pub dl_template: String,
    pub debug: bool,
    pub disable_progress_ps: bool,
    pub app_profile: AppProfile,
    #[serde(default)]
    pub mtproto_endpoint: Option<SocketAddr>,
    #[serde(default)]
    pub test_dc_pubkey: Option<String>,
    #[serde(default)]
    pub test_cdn_pubkey: Option<String>,
    #[serde(default)]
    pub update_base_url: Option<String>,
    /// `TDLN_READ_ONLY`: the engine refuses uploads and forwards.
    #[serde(default)]
    pub read_only: bool,
    /// `TDLN_ALLOWED_CHATS`: the only chats to read from or send to, as targets of `chat ls`.
    #[serde(default)]
    pub allowed_chats: Option<Vec<String>>,
    /// `TDLN_ALLOWED_DIRS`: the only folders to upload from or write files into.
    #[serde(default)]
    pub allowed_dirs: Option<Vec<PathBuf>>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            namespace: Namespace::default(),
            data_dir: default_data_dir(),
            storage: StorageConfig::default(),
            proxy: ProxyConfig::Direct,
            custom_ca_pem_path: None,
            ntp_server: None,
            reconnect_timeout: Some(Duration::from_secs(300)),
            threads: 4,
            limit: 2,
            pool_size: 8,
            delay: Duration::ZERO,
            part_size: 524_288,
            dl_template: DEFAULT_DL_TEMPLATE.to_string(),
            debug: false,
            disable_progress_ps: false,
            app_profile: AppProfile::builtin(),
            mtproto_endpoint: None,
            test_dc_pubkey: None,
            test_cdn_pubkey: None,
            update_base_url: None,
            read_only: false,
            allowed_chats: None,
            allowed_dirs: None,
        }
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("namespace", &self.namespace)
            .field("data_dir", &self.data_dir)
            .field("storage", &self.storage)
            .field("proxy", &self.proxy)
            .field("custom_ca_pem_path", &self.custom_ca_pem_path)
            .field("ntp_server", &self.ntp_server)
            .field("reconnect_timeout", &self.reconnect_timeout)
            .field("threads", &self.threads)
            .field("limit", &self.limit)
            .field("pool_size", &self.pool_size)
            .field("delay", &self.delay)
            .field("part_size", &self.part_size)
            .field("dl_template", &self.dl_template)
            .field("debug", &self.debug)
            .field("disable_progress_ps", &self.disable_progress_ps)
            .field("app_profile", &self.app_profile)
            .field("mtproto_endpoint", &self.mtproto_endpoint)
            .field(
                "test_dc_pubkey_len",
                &self.test_dc_pubkey.as_ref().map(String::len),
            )
            .field(
                "test_cdn_pubkey_len",
                &self.test_cdn_pubkey.as_ref().map(String::len),
            )
            .field(
                "update_base_url",
                &self.update_base_url.as_deref().map(redact_url_credentials),
            )
            .field("read_only", &self.read_only)
            .field("allowed_chats", &self.allowed_chats)
            .field("allowed_dirs", &self.allowed_dirs)
            .finish()
    }
}

impl AppConfig {
    /// Validates configuration invariants including strict TLS verification and chunk bounds.
    pub fn validate(&self) -> Result<(), CoreError> {
        Namespace::new(self.namespace.as_str())?;
        if self.data_dir.as_os_str().is_empty() {
            return Err(CoreError::InvalidConfig(
                "data_dir must not be empty".to_string(),
            ));
        }
        self.proxy.validate()?;
        for (name, value) in [
            ("threads", self.threads),
            ("limit", self.limit),
            ("pool_size", self.pool_size),
        ] {
            if !(1..=64).contains(&value) {
                return Err(CoreError::InvalidConfig(format!(
                    "{name} must be in 1..=64, got {value}"
                )));
            }
        }
        validate_download_chunk(0, self.part_size, false)?;
        if self.dl_template.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "dl_template must not be empty".to_string(),
            ));
        }
        if let Some(ref url_str) = self.update_base_url {
            let safe = redact_url_credentials(url_str);
            let parsed = url::Url::parse(url_str).map_err(|e| {
                CoreError::InvalidConfig(format!("invalid update_base_url '{safe}': {e}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(CoreError::InvalidConfig(format!(
                    "update_base_url must be http(s) with a host, got '{safe}'"
                )));
            }
        }
        self.app_profile.validate()?;
        Ok(())
    }

    /// Applies the `TDLN_*` variables that have no command-line flag (data directory, proxy CA,
    /// test harness and update overrides) via a pure lookup closure, then validates.
    /// A read or validation error leaves the original configuration intact.
    ///
    /// Variables backing a flag (`TDLN_NS`, `TDLN_PROXY`, `TDLN_THREADS`, ...) are read by
    /// the CLI parser together with their flag, so a flag always overrides its variable.
    pub fn apply_env_with<F>(&mut self, get_env: F) -> Result<(), CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut next = self.clone();
        if let Some(v) = get_env("TDLN_DATA_DIR")
            && !v.trim().is_empty()
        {
            next.data_dir = PathBuf::from(v.trim());
        }
        let ca = get_env("TDLN_PROXY_CA")
            .map(|v| ("TDLN_PROXY_CA", v))
            .or_else(|| get_env("TDLN_PROXY_CA_PEM").map(|v| ("TDLN_PROXY_CA_PEM", v)));
        if let Some((source, value)) = ca {
            let value = value.trim();
            next.custom_ca_pem_path = (!value.is_empty()).then(|| PathBuf::from(value));
            let pem = next
                .custom_ca_pem_path
                .as_deref()
                .map(|path| http::load_ca(path, source))
                .transpose()?;
            if let ProxyConfig::HttpConnect { custom_ca_pem, .. } = &mut next.proxy {
                *custom_ca_pem = pem;
            }
        } else {
            next.sync_proxy_ca()?;
        }
        if let Some(v) = get_env("TDLN_MTPROTO_ENDPOINT") {
            let trimmed = v.trim();
            next.mtproto_endpoint = if trimmed.is_empty() {
                None
            } else {
                Some(SocketAddr::from_str(trimmed).map_err(|e| {
                    CoreError::InvalidConfig(format!(
                        "invalid TDLN_MTPROTO_ENDPOINT '{trimmed}': {e}"
                    ))
                })?)
            };
        }
        for (name, field) in [
            ("TDLN_TEST_DC_PUBKEY", &mut next.test_dc_pubkey),
            ("TDLN_TEST_CDN_PUBKEY", &mut next.test_cdn_pubkey),
            ("TDLN_UPDATE_BASE_URL", &mut next.update_base_url),
        ] {
            if let Some(value) = get_env(name) {
                let trimmed = value.trim();
                *field = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            }
        }
        if let Some(value) = get_env("TDLN_READ_ONLY")
            && !value.trim().is_empty()
        {
            next.read_only = parse_env_bool(&value, "TDLN_READ_ONLY")?;
        }
        if let Some(value) = get_env("TDLN_ALLOWED_CHATS") {
            next.allowed_chats = Some(parse_allowed_chats(&value)?);
        }
        if let Some(value) = get_env("TDLN_ALLOWED_DIRS") {
            next.allowed_dirs = Some(parse_allowed_dirs(&value)?);
        }
        next.validate()?;
        *self = next;
        Ok(())
    }
}

fn default_data_dir() -> PathBuf {
    home_dir()
        .map(|h| h.join(".tdl-next"))
        .unwrap_or_else(|| PathBuf::from(".tdl-next"))
}

fn home_dir_from(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    get("HOME")
        .filter(|s| !s.is_empty())
        .or_else(|| get("USERPROFILE").filter(|s| !s.is_empty()))
        .map(PathBuf::from)
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    home_dir_from(|k| std::env::var_os(k))
}

/// Parses `TDLN_ALLOWED_CHATS`: targets as `chat ls` prints them, separated by commas.
/// A user is `user:<ID>`, a group or channel is a negative number. A value that names no
/// chat is an error: a launcher that fills it in from nothing must not lift the limit.
fn parse_allowed_chats(raw: &str) -> Result<Vec<String>, CoreError> {
    let chats: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let id = entry
                .strip_prefix("user:")
                .or_else(|| entry.strip_prefix('-'))
                .unwrap_or("");
            // An ID that Telegram cannot have would be an entry that matches no chat.
            let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            if !digits || !id.parse::<i64>().is_ok_and(|id| id > 0) {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid chat '{entry}' in TDLN_ALLOWED_CHATS: use the Target column of `tdln chat ls`"
                )));
            }
            Ok(entry.to_owned())
        })
        .collect::<Result<_, _>>()?;
    if chats.is_empty() {
        return Err(CoreError::InvalidConfig(
            "TDLN_ALLOWED_CHATS names no chat: list at least one, or do not set the variable"
                .into(),
        ));
    }
    Ok(chats)
}

/// Parses `TDLN_ALLOWED_DIRS`: absolute folders, separated like the entries of `PATH`.
/// As with the chats, a value that names no folder is an error.
fn parse_allowed_dirs(raw: &str) -> Result<Vec<PathBuf>, CoreError> {
    let dirs: Vec<PathBuf> = std::env::split_paths(raw)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| {
            if !dir.is_absolute() {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid folder '{}' in TDLN_ALLOWED_DIRS: use absolute paths",
                    dir.display()
                )));
            }
            Ok(dir)
        })
        .collect::<Result<_, _>>()?;
    if dirs.is_empty() {
        return Err(CoreError::InvalidConfig(
            "TDLN_ALLOWED_DIRS names no folder: list at least one, or do not set the variable"
                .into(),
        ));
    }
    Ok(dirs)
}

/// Parses a boolean `TDLN_*` value: `1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`,
/// case-insensitive and trimmed; anything else is an [`CoreError::InvalidConfig`] naming `name`.
pub fn parse_env_bool(raw: &str, name: &str) -> Result<bool, CoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid boolean '{raw}' for {name}"
        ))),
    }
}
