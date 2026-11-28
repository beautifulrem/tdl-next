use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use tdl_protocol::{ProxyConfig, validate_download_chunk};

use crate::error::CoreError;

/// Default download filename template.
pub const DEFAULT_DL_TEMPLATE: &str = "{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}";

/// Built-in TDL API ID (`pkg/tclient/app.go`).
pub const BUILTIN_APP_ID: i32 = 15_055_931;
/// Built-in TDL API hash (`pkg/tclient/app.go`).
pub const BUILTIN_APP_HASH: &str = "021d433426cbb920eeb95164498fe3d3";

/// Telegram Desktop API ID (`pkg/tclient/app.go`).
pub const DESKTOP_APP_ID: i32 = 2040;
/// Telegram Desktop API hash (`pkg/tclient/app.go`).
pub const DESKTOP_APP_HASH: &str = "b18441a1ff607e10a989891a5462e627";

/// Validated account/storage namespace (`-n` / `--ns`, `TDL_NS`).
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
        let hash = api_hash.into();
        if api_id <= 0 {
            return Err(CoreError::InvalidConfig(format!(
                "api_id must be positive, got {api_id}"
            )));
        }
        if hash.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "api_hash must not be empty".to_string(),
            ));
        }
        Ok(Self::Custom {
            api_id,
            api_hash: hash,
        })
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
        match self {
            Self::Builtin { api_id, .. } => f
                .debug_struct("Builtin")
                .field("api_id", api_id)
                .field("api_hash", &"[REDACTED]")
                .finish(),
            Self::Desktop { api_id, .. } => f
                .debug_struct("Desktop")
                .field("api_id", api_id)
                .field("api_hash", &"[REDACTED]")
                .finish(),
            Self::Custom { api_id, .. } => f
                .debug_struct("Custom")
                .field("api_id", api_id)
                .field("api_hash", &"[REDACTED]")
                .finish(),
        }
    }
}

/// Storage backend kind (`--storage type=...`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageKind {
    #[default]
    Sqlite,
}

/// Storage configuration parsed from `--storage` / `TDL_STORAGE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    pub kind: StorageKind,
    pub path: Option<PathBuf>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            kind: StorageKind::Sqlite,
            path: None,
        }
    }
}

impl StorageConfig {
    /// Parses `--storage` driver strings like `"type=sqlite,path=/tmp/tdl.sqlite"` or `"sqlite"`.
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
            .field("update_base_url", &self.update_base_url)
            .finish()
    }
}

impl AppConfig {
    /// Sets `proxy`, synchronizes `custom_ca_pem_path` onto `HttpConnect`, and validates.
    pub fn set_proxy(&mut self, proxy: ProxyConfig) -> Result<(), CoreError> {
        self.proxy = proxy;
        self.sync_proxy_ca()?;
        self.validate()
    }

    /// Propagates `custom_ca_pem_path` onto `ProxyConfig::HttpConnect` without altering `tls_verify`.
    pub fn sync_proxy_ca(&mut self) -> Result<(), CoreError> {
        if let ProxyConfig::HttpConnect { custom_ca_pem, .. } = &mut self.proxy {
            match &self.custom_ca_pem_path {
                Some(path) => {
                    let pem_bytes = std::fs::read(path).map_err(|e| {
                        CoreError::InvalidConfig(format!(
                            "failed to read custom CA PEM '{}': {e}",
                            path.display()
                        ))
                    })?;
                    *custom_ca_pem = Some(pem_bytes);
                }
                None => {
                    *custom_ca_pem = None;
                }
            }
        }
        Ok(())
    }

    /// Validates configuration invariants including strict TLS verification and chunk bounds.
    pub fn validate(&self) -> Result<(), CoreError> {
        Namespace::new(self.namespace.as_str())?;
        if self.data_dir.as_os_str().is_empty() {
            return Err(CoreError::InvalidConfig(
                "data_dir must not be empty".to_string(),
            ));
        }
        if let ProxyConfig::HttpConnect {
            tls: true,
            tls_verify: false,
            ..
        } = self.proxy
        {
            return Err(CoreError::InvalidConfig(
                "disabling TLS verification for HTTPS proxy is forbidden".to_string(),
            ));
        }
        if !(1..=64).contains(&self.threads) {
            return Err(CoreError::InvalidConfig(format!(
                "threads must be in 1..=64, got {}",
                self.threads
            )));
        }
        if !(1..=64).contains(&self.limit) {
            return Err(CoreError::InvalidConfig(format!(
                "limit must be in 1..=64, got {}",
                self.limit
            )));
        }
        if !(1..=64).contains(&self.pool_size) {
            return Err(CoreError::InvalidConfig(format!(
                "pool_size must be in 1..=64, got {}",
                self.pool_size
            )));
        }
        validate_download_chunk(0, self.part_size, false)?;
        if self.dl_template.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "dl_template must not be empty".to_string(),
            ));
        }
        if let Some(ref url_str) = self.update_base_url {
            let parsed = url::Url::parse(url_str).map_err(|e| {
                CoreError::InvalidConfig(format!("invalid update_base_url '{url_str}': {e}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(CoreError::InvalidConfig(format!(
                    "update_base_url must be http(s) with a host, got '{url_str}'"
                )));
            }
        }
        self.app_profile.validate()?;
        Ok(())
    }

    /// Applies `TDL_*` environment overrides via a pure lookup closure and validates the result.
    pub fn apply_env_with<F>(&mut self, get_env: F) -> Result<(), CoreError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(v) = get_env("TDL_NS")
            && !v.trim().is_empty()
        {
            self.namespace = Namespace::new(v.trim())?;
        }
        if let Some(v) = get_env("TDL_DATA_DIR")
            && !v.trim().is_empty()
        {
            self.data_dir = PathBuf::from(v.trim());
        }
        if let Some(v) = get_env("TDL_STORAGE")
            && !v.trim().is_empty()
        {
            self.storage = StorageConfig::parse(&v)?;
        }
        if let Some(v) = get_env("TDL_PROXY") {
            self.proxy = ProxyConfig::from_url(&v)?;
        }
        let ca_env = match get_env("TDL_PROXY_CA") {
            Some(v) => Some(("TDL_PROXY_CA", v)),
            None => get_env("TDL_PROXY_CA_PEM").map(|v| ("TDL_PROXY_CA_PEM", v)),
        };
        if let Some((var_name, v)) = ca_env {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                self.custom_ca_pem_path = None;
            } else {
                let path = PathBuf::from(trimmed);
                let _ = std::fs::read(&path).map_err(|e| {
                    CoreError::InvalidConfig(format!(
                        "failed to read {var_name} '{}': {e}",
                        path.display()
                    ))
                })?;
                self.custom_ca_pem_path = Some(path);
            }
        }
        if let Some(v) = get_env("TDL_MTPROTO_ENDPOINT") {
            let trimmed = v.trim();
            self.mtproto_endpoint = if trimmed.is_empty() {
                None
            } else {
                Some(SocketAddr::from_str(trimmed).map_err(|e| {
                    CoreError::InvalidConfig(format!(
                        "invalid TDL_MTPROTO_ENDPOINT '{trimmed}': {e}"
                    ))
                })?)
            };
        }
        if let Some(v) = get_env("TDL_TEST_DC_PUBKEY") {
            let trimmed = v.trim();
            self.test_dc_pubkey = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(v) = get_env("TDL_TEST_CDN_PUBKEY") {
            let trimmed = v.trim();
            self.test_cdn_pubkey = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(v) = get_env("TDL_UPDATE_BASE_URL") {
            let trimmed = v.trim();
            self.update_base_url = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(v) = get_env("TDL_NTP") {
            let trimmed = v.trim();
            self.ntp_server = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(v) = get_env("TDL_RECONNECT_TIMEOUT")
            && !v.trim().is_empty()
        {
            let dur = parse_go_duration(&v)?;
            self.reconnect_timeout = if dur.is_zero() { None } else { Some(dur) };
        }
        if let Some(v) = get_env("TDL_THREADS")
            && !v.trim().is_empty()
        {
            self.threads = v
                .trim()
                .parse()
                .map_err(|e| CoreError::InvalidConfig(format!("invalid TDL_THREADS '{v}': {e}")))?;
        }
        if let Some(v) = get_env("TDL_LIMIT")
            && !v.trim().is_empty()
        {
            self.limit = v
                .trim()
                .parse()
                .map_err(|e| CoreError::InvalidConfig(format!("invalid TDL_LIMIT '{v}': {e}")))?;
        }
        if let Some(v) = get_env("TDL_POOL")
            && !v.trim().is_empty()
        {
            self.pool_size = v
                .trim()
                .parse()
                .map_err(|e| CoreError::InvalidConfig(format!("invalid TDL_POOL '{v}': {e}")))?;
        }
        if let Some(v) = get_env("TDL_DELAY")
            && !v.trim().is_empty()
        {
            self.delay = parse_go_duration(&v)?;
        }
        if let Some(v) = get_env("TDL_SIZE")
            && !v.trim().is_empty()
        {
            self.part_size = v
                .trim()
                .parse()
                .map_err(|e| CoreError::InvalidConfig(format!("invalid TDL_SIZE '{v}': {e}")))?;
        }
        if let Some(v) = get_env("TDL_TEMPLATE")
            && !v.trim().is_empty()
        {
            self.dl_template = v;
        }
        if let Some(v) = get_env("TDL_DEBUG")
            && !v.trim().is_empty()
        {
            self.debug = parse_env_bool(&v, "TDL_DEBUG")?;
        }
        if let Some(v) = get_env("TDL_DISABLE_PROGRESS_PS")
            && !v.trim().is_empty()
        {
            self.disable_progress_ps = parse_env_bool(&v, "TDL_DISABLE_PROGRESS_PS")?;
        }

        self.sync_proxy_ca()?;
        self.validate()
    }
}

fn default_data_dir() -> PathBuf {
    home_dir()
        .map(|h| h.join(".tdl"))
        .unwrap_or_else(|| PathBuf::from(".tdl"))
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn parse_env_bool(raw: &str, name: &str) -> Result<bool, CoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid boolean '{raw}' for {name}"
        ))),
    }
}

/// Parses a non-negative Go-style duration string (`"0"`, `"5m"`, `"1h30m"`, `"200ms"`, `"1.5s"`).
pub fn parse_go_duration(raw: &str) -> Result<Duration, CoreError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CoreError::InvalidConfig(
            "empty duration string".to_string(),
        ));
    }
    let s = if let Some(rest) = s.strip_prefix('+') {
        rest
    } else if s.starts_with('-') {
        return Err(CoreError::InvalidConfig(format!(
            "duration cannot be negative: '{raw}'"
        )));
    } else {
        s
    };

    if s == "0" {
        return Ok(Duration::ZERO);
    }

    let mut total_ns: u128 = 0;
    let mut rest = s;
    let mut parsed_any = false;

    while !rest.is_empty() {
        // Parse integer or decimal magnitude
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| CoreError::InvalidConfig(format!("missing unit in duration '{raw}'")))?;
        if num_end == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "invalid duration syntax '{raw}'"
            )));
        }
        let num_str = &rest[..num_end];
        if num_str == "." || num_str.bytes().filter(|&b| b == b'.').count() > 1 {
            return Err(CoreError::InvalidConfig(format!(
                "invalid numeric magnitude '{num_str}' in duration '{raw}'"
            )));
        }
        rest = &rest[num_end..];

        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        rest = &rest[unit_end..];

        let unit_ns: u128 = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3_600 * 1_000_000_000,
            _ => {
                return Err(CoreError::InvalidConfig(format!(
                    "unknown unit '{unit}' in duration '{raw}'"
                )));
            }
        };

        let seg_ns = scale_decimal_ns(num_str, unit_ns)
            .ok_or_else(|| CoreError::InvalidConfig(format!("duration overflow in '{raw}'")))?;
        total_ns = total_ns
            .checked_add(seg_ns)
            .ok_or_else(|| CoreError::InvalidConfig(format!("duration overflow in '{raw}'")))?;
        parsed_any = true;
    }

    if !parsed_any {
        return Err(CoreError::InvalidConfig(format!(
            "invalid duration '{raw}'"
        )));
    }

    let secs = u64::try_from(total_ns / 1_000_000_000)
        .map_err(|_| CoreError::InvalidConfig(format!("duration too large: '{raw}'")))?;
    let nanos = (total_ns % 1_000_000_000) as u32;
    Ok(Duration::new(secs, nanos))
}

fn scale_decimal_ns(num_str: &str, unit_ns: u128) -> Option<u128> {
    if let Some((int_part, frac_part)) = num_str.split_once('.') {
        let whole: u128 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().ok()?
        };
        let mut frac_ns: u128 = 0;
        let mut scale = unit_ns;
        for b in frac_part.bytes() {
            let digit = (b - b'0') as u128;
            if scale >= 10 {
                scale /= 10;
                frac_ns = frac_ns.checked_add(digit.checked_mul(scale)?)?;
            } else {
                // Sub-nanosecond precision: multiply remaining numerator carefully
                let extra = digit.checked_mul(unit_ns)?;
                let mut denom = 10u128;
                for _ in 0..frac_part.len() {
                    if let Some(d) = denom.checked_mul(10) {
                        denom = d;
                    } else {
                        break;
                    }
                }
                let _ = extra;
                let _ = denom;
                break;
            }
        }
        whole.checked_mul(unit_ns)?.checked_add(frac_ns)
    } else {
        let whole: u128 = num_str.parse().ok()?;
        whole.checked_mul(unit_ns)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn namespace_validation_rejects_traversal_and_invalid_chars() {
        assert_eq!(Namespace::default().as_str(), "default");
        assert!(Namespace::new("work_1.prod-2").is_ok());
        for bad in [
            "",
            "../evil",
            "a/../b",
            "a/b",
            "a\\b",
            ".hidden",
            "-dash",
            "has space",
            "has\0nul",
            &"a".repeat(65),
        ] {
            assert!(Namespace::new(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut cfg = AppConfig {
            proxy: ProxyConfig::from_url("https://alice:topsecret@proxy.example:443")
                .expect("proxy"),
            app_profile: AppProfile::custom(12345, "my_secret_hash_xyz").expect("profile"),
            ..AppConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("topsecret"));
        assert!(!dbg.contains("my_secret_hash_xyz"));
        assert!(dbg.contains("[REDACTED]"));

        cfg.proxy = ProxyConfig::from_url("socks5://bob:hunter2@127.0.0.1:1080").expect("socks");
        let dbg2 = format!("{cfg:?}");
        assert!(!dbg2.contains("hunter2"));
        assert!(!dbg2.contains("my_secret_hash_xyz"));
    }

    #[test]
    fn parses_go_durations_and_env_overrides() {
        assert_eq!(parse_go_duration("0").expect("0"), Duration::ZERO);
        assert_eq!(
            parse_go_duration("5m").expect("5m"),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_go_duration("1h30m15s").expect("1h30m15s"),
            Duration::from_secs(5415)
        );
        assert_eq!(
            parse_go_duration("200ms").expect("200ms"),
            Duration::from_millis(200)
        );
        assert_eq!(
            parse_go_duration("1.5s").expect("1.5s"),
            Duration::from_millis(1500)
        );
        assert!(parse_go_duration("-5s").is_err());

        let env: HashMap<&str, &str> = HashMap::from([
            ("TDL_NS", "prod.account"),
            ("TDL_RECONNECT_TIMEOUT", "0"),
            ("TDL_THREADS", "8"),
            ("TDL_LIMIT", "4"),
            ("TDL_POOL", "16"),
            ("TDL_DELAY", "250ms"),
            ("TDL_SIZE", "262144"),
            ("TDL_DEBUG", "true"),
            ("TDL_PROXY", "https://proxy.example:8443"),
            ("TDL_STORAGE", "type=sqlite,path=/tmp/tdl.db"),
        ]);
        let mut cfg = AppConfig::default();
        cfg.apply_env_with(|k| env.get(k).map(|v| (*v).to_string()))
            .expect("apply env");

        assert_eq!(cfg.namespace.as_str(), "prod.account");
        assert_eq!(cfg.reconnect_timeout, None);
        assert_eq!(cfg.threads, 8);
        assert_eq!(cfg.limit, 4);
        assert_eq!(cfg.pool_size, 16);
        assert_eq!(cfg.delay, Duration::from_millis(250));
        assert_eq!(cfg.part_size, 262_144);
        assert!(cfg.debug);
        assert_eq!(cfg.storage.kind, StorageKind::Sqlite);
        assert_eq!(cfg.storage.path, Some(PathBuf::from("/tmp/tdl.db")));
        assert!(matches!(
            cfg.proxy,
            ProxyConfig::HttpConnect {
                tls: true,
                tls_verify: true,
                ..
            }
        ));
    }

    #[test]
    fn rejects_disabled_tls_verify() {
        let cfg = AppConfig {
            proxy: ProxyConfig::HttpConnect {
                host: "proxy.example".into(),
                port: 443,
                username: None,
                password: None,
                tls: true,
                tls_verify: false,
                custom_ca_pem: None,
            },
            ..AppConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn proxy_ca_precedence_order_independence_and_harness_envs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ca_primary = dir.path().join("ca_primary.pem");
        let ca_fallback = dir.path().join("ca_fallback.pem");
        std::fs::write(&ca_primary, b"PRIMARY_CA_BYTES").expect("write primary");
        std::fs::write(&ca_fallback, b"FALLBACK_CA_BYTES").expect("write fallback");

        // 1. TDL_PROXY_CA takes precedence over TDL_PROXY_CA_PEM and propagates regardless of ordering.
        let env1: HashMap<&str, String> = HashMap::from([
            ("TDL_PROXY", "https://127.0.0.1:8443".to_string()),
            ("TDL_PROXY_CA", ca_primary.display().to_string()),
            ("TDL_PROXY_CA_PEM", ca_fallback.display().to_string()),
            ("TDL_MTPROTO_ENDPOINT", "127.0.0.1:19443".to_string()),
            ("TDL_TEST_DC_PUBKEY", "DC_PEM".to_string()),
            ("TDL_TEST_CDN_PUBKEY", "CDN_PEM".to_string()),
            ("TDL_UPDATE_BASE_URL", "http://127.0.0.1:9000".to_string()),
        ]);
        let mut cfg1 = AppConfig::default();
        cfg1.apply_env_with(|k| env1.get(k).cloned())
            .expect("apply env1");
        assert_eq!(
            cfg1.mtproto_endpoint,
            Some("127.0.0.1:19443".parse().expect("addr"))
        );
        assert_eq!(cfg1.test_dc_pubkey.as_deref(), Some("DC_PEM"));
        assert_eq!(cfg1.test_cdn_pubkey.as_deref(), Some("CDN_PEM"));
        assert_eq!(
            cfg1.update_base_url.as_deref(),
            Some("http://127.0.0.1:9000")
        );
        assert!(matches!(
            &cfg1.proxy,
            ProxyConfig::HttpConnect {
                tls: true,
                tls_verify: true,
                custom_ca_pem: Some(bytes),
                ..
            } if bytes == b"PRIMARY_CA_BYTES"
        ));

        // 2. Fallback to TDL_PROXY_CA_PEM and subsequent CLI set_proxy() retains CA while keeping tls_verify=true.
        let env2: HashMap<&str, String> =
            HashMap::from([("TDL_PROXY_CA_PEM", ca_fallback.display().to_string())]);
        let mut cfg2 = AppConfig::default();
        cfg2.apply_env_with(|k| env2.get(k).cloned())
            .expect("apply env2");
        cfg2.set_proxy(ProxyConfig::from_url("https://proxy.local:9443").expect("proxy"))
            .expect("set_proxy");
        assert!(matches!(
            &cfg2.proxy,
            ProxyConfig::HttpConnect {
                tls: true,
                tls_verify: true,
                custom_ca_pem: Some(bytes),
                ..
            } if bytes == b"FALLBACK_CA_BYTES"
        ));

        // 3. Rejects invalid update_base_url and invalid mtproto_endpoint.
        let bad_url_env: HashMap<&str, String> =
            HashMap::from([("TDL_UPDATE_BASE_URL", "ftp://bad.example/rel".to_string())]);
        let mut bad_cfg = AppConfig::default();
        assert!(
            bad_cfg
                .apply_env_with(|k| bad_url_env.get(k).cloned())
                .is_err()
        );

        let bad_ep_env: HashMap<&str, String> =
            HashMap::from([("TDL_MTPROTO_ENDPOINT", "not-an-addr".to_string())]);
        assert!(
            bad_cfg
                .apply_env_with(|k| bad_ep_env.get(k).cloned())
                .is_err()
        );
    }

    #[test]
    fn storage_config_accepts_sqlite_and_rejects_legacy_kinds() {
        let bare = StorageConfig::parse("sqlite").expect("bare sqlite");
        assert_eq!(bare.kind, StorageKind::Sqlite);
        assert_eq!(bare.path, None);

        let typed = StorageConfig::parse("type=sqlite,path=/tmp/tdl.sqlite").expect("typed sqlite");
        assert_eq!(typed.kind, StorageKind::Sqlite);
        assert_eq!(typed.path, Some(PathBuf::from("/tmp/tdl.sqlite")));

        for legacy in [
            "bolt",
            "bbolt",
            "file",
            "type=bolt,path=/tmp/x",
            "type=bbolt",
            "type=file,path=/tmp/y",
        ] {
            let err =
                StorageConfig::parse(legacy).expect_err("legacy storage kind must be rejected");
            assert!(
                matches!(err, CoreError::InvalidConfig(_)),
                "expected InvalidConfig for {legacy}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_out_of_range_pool_size() {
        for bad_pool in [0usize, 65usize] {
            let cfg = AppConfig {
                pool_size: bad_pool,
                ..AppConfig::default()
            };
            assert!(
                matches!(cfg.validate(), Err(CoreError::InvalidConfig(_))),
                "expected InvalidConfig for pool_size={bad_pool}"
            );
        }
        for ok_pool in [1usize, 64usize] {
            let cfg = AppConfig {
                pool_size: ok_pool,
                ..AppConfig::default()
            };
            cfg.validate().expect("valid pool_size");
        }
    }
}
