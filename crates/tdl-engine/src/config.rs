use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use tdl_core::{AppConfig, ChunkAlign, CoreError};
use tdl_protocol::{BackendConfig, TakeoutConfig};

use crate::error::EngineError;

/// AIMD adaptive concurrency settings per datacenter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveConfig {
    pub enabled: bool,
    pub min_workers: usize,
    pub max_workers: usize,
    pub rtt_spike_factor_num: u64,
    pub rtt_spike_factor_den: u64,
    pub increase_streak: u32,
}

impl Default for AdaptiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_workers: 1,
            max_workers: 4,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 8,
        }
    }
}

/// Bounded disk I/O configuration for `.part` staging and atomic finalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskIoConfig {
    pub write_queue_chunks: usize,
    pub max_buffered_bytes: usize,
    pub preallocate_part: bool,
    pub fsync_on_finalize: bool,
    pub progress_emit_interval: Duration,
}

impl Default for DiskIoConfig {
    fn default() -> Self {
        Self {
            write_queue_chunks: 16,
            max_buffered_bytes: 16 * 1024 * 1024,
            preallocate_part: true,
            fsync_on_finalize: true,
            progress_emit_interval: Duration::from_millis(100),
        }
    }
}

/// Optional test-harness endpoint & RSA public key overrides (`TDLN_MTPROTO_ENDPOINT`, etc.).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestHarnessConfig {
    pub mtproto_endpoint: Option<SocketAddr>,
    pub test_dc_pubkey_pem: Option<String>,
    pub test_cdn_pubkey_pem: Option<String>,
    pub update_base_url: Option<String>,
}

impl TestHarnessConfig {
    /// Parses `TDLN_MTPROTO_ENDPOINT`, `TDLN_TEST_DC_PUBKEY`, `TDLN_TEST_CDN_PUBKEY`,
    /// and `TDLN_UPDATE_BASE_URL` via a pure lookup closure.
    pub fn from_env_with<F>(get_env: F) -> Result<Self, EngineError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mtproto_endpoint = match get_env("TDLN_MTPROTO_ENDPOINT") {
            Some(v) if !v.trim().is_empty() => {
                let addr = SocketAddr::from_str(v.trim()).map_err(|e| {
                    EngineError::InvalidInput(format!(
                        "invalid TDLN_MTPROTO_ENDPOINT '{}': {e}",
                        v.trim()
                    ))
                })?;
                Some(addr)
            }
            _ => None,
        };
        let test_dc_pubkey_pem = get_env("TDLN_TEST_DC_PUBKEY")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let test_cdn_pubkey_pem = get_env("TDLN_TEST_CDN_PUBKEY")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let update_base_url = get_env("TDLN_UPDATE_BASE_URL")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Ok(Self {
            mtproto_endpoint,
            test_dc_pubkey_pem,
            test_cdn_pubkey_pem,
            update_base_url,
        })
    }

    /// Extracts harness overrides from an [`AppConfig`].
    pub fn from_app_config(app: &AppConfig) -> Self {
        Self {
            mtproto_endpoint: app.mtproto_endpoint,
            test_dc_pubkey_pem: app.test_dc_pubkey.clone(),
            test_cdn_pubkey_pem: app.test_cdn_pubkey.clone(),
            update_base_url: app.update_base_url.clone(),
        }
    }
}

/// Top-level headless configuration for [`crate::EngineHandle`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub app: AppConfig,
    pub align: ChunkAlign,
    pub takeout: Option<TakeoutConfig>,
    pub adaptive: AdaptiveConfig,
    pub disk: DiskIoConfig,
    pub event_channel_capacity: usize,
    pub max_file_ref_refreshes: u32,
    pub max_chunk_retries: u32,
    pub test_harness: TestHarnessConfig,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let app = AppConfig::default();
        let adaptive = AdaptiveConfig {
            max_workers: app.threads,
            ..AdaptiveConfig::default()
        };
        let test_harness = TestHarnessConfig::from_app_config(&app);
        Self {
            app,
            align: ChunkAlign::Standard4KiB,
            takeout: None,
            adaptive,
            disk: DiskIoConfig::default(),
            event_channel_capacity: 1024,
            max_file_ref_refreshes: 3,
            max_chunk_retries: 5,
            test_harness,
        }
    }
}

impl EngineConfig {
    /// Builds an [`EngineConfig`] synchronized with a validated [`AppConfig`].
    pub fn from_app_config(app: AppConfig) -> Result<Self, CoreError> {
        app.validate()?;
        let test_harness = TestHarnessConfig::from_app_config(&app);
        Ok(Self {
            adaptive: AdaptiveConfig {
                max_workers: app.threads,
                ..AdaptiveConfig::default()
            },
            app,
            test_harness,
            ..Self::default()
        })
    }

    /// Builds a [`BackendConfig`] wired with `app.app_profile.api_id()`, proxy, and harness overrides.
    pub fn to_backend_config(&self) -> BackendConfig {
        BackendConfig {
            api_id: self.app.app_profile.api_id(),
            max_lanes_per_dc: self.app.pool_size,
            reconnect_timeout: self.app.reconnect_timeout,
            proxy: self.app.proxy.clone(),
            endpoint_override: self.test_harness.mtproto_endpoint.map(|addr| (1, addr)),
            test_dc_pubkey_pem: self.test_harness.test_dc_pubkey_pem.clone(),
            test_cdn_pubkey_pem: self.test_harness.test_cdn_pubkey_pem.clone(),
            ..BackendConfig::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn test_harness_config_parses_env_and_app_config() {
        let env: HashMap<&str, &str> = HashMap::from([
            ("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:12345"),
            ("TDLN_TEST_DC_PUBKEY", "DC_KEY"),
            ("TDLN_TEST_CDN_PUBKEY", "CDN_KEY"),
            ("TDLN_UPDATE_BASE_URL", "http://127.0.0.1:8888"),
        ]);
        let parsed = TestHarnessConfig::from_env_with(|k| env.get(k).map(|v| (*v).to_string()))
            .expect("parse harness env");
        assert_eq!(
            parsed.mtproto_endpoint,
            Some("127.0.0.1:12345".parse().expect("addr"))
        );
        assert_eq!(parsed.test_dc_pubkey_pem.as_deref(), Some("DC_KEY"));
        assert_eq!(parsed.test_cdn_pubkey_pem.as_deref(), Some("CDN_KEY"));
        assert_eq!(
            parsed.update_base_url.as_deref(),
            Some("http://127.0.0.1:8888")
        );
    }
}
