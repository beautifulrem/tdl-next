use std::time::Duration;

use tdl_core::{AppConfig, ChunkAlign, CoreError};
use tdl_protocol::{BackendConfig, TakeoutConfig};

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
}

impl Default for EngineConfig {
    fn default() -> Self {
        let app = AppConfig::default();
        let adaptive = AdaptiveConfig {
            max_workers: app.threads,
            ..AdaptiveConfig::default()
        };
        Self {
            app,
            align: ChunkAlign::Standard4KiB,
            takeout: None,
            adaptive,
            disk: DiskIoConfig::default(),
            event_channel_capacity: 1024,
            max_file_ref_refreshes: 3,
            max_chunk_retries: 5,
        }
    }
}

impl EngineConfig {
    /// Builds an [`EngineConfig`] synchronized with a validated [`AppConfig`].
    pub fn from_app_config(app: AppConfig) -> Result<Self, CoreError> {
        app.validate()?;
        Ok(Self {
            adaptive: AdaptiveConfig {
                max_workers: app.threads,
                ..AdaptiveConfig::default()
            },
            app,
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
            endpoint_override: self.app.mtproto_endpoint.map(|addr| (1, addr)),
            test_dc_pubkey_pem: self.app.test_dc_pubkey.clone(),
            test_cdn_pubkey_pem: self.app.test_cdn_pubkey.clone(),
            ..BackendConfig::default()
        }
    }
}
