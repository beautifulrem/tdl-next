use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tdl_core::Namespace;
use tdl_storage::ServeAuthToken;
use tokio::sync::Semaphore;

use crate::error::ServeError;

/// How `tdl-serve` acquires its mandatory bearer authentication token.
#[derive(Clone, Default)]
pub enum ServeAuthMode {
    /// Load from [`tdl_storage::SecretStore`] for `namespace`, or generate & persist a 256-bit token if absent.
    #[default]
    StoreOrGenerate,
    /// Generate a fresh ephemeral 256-bit token in memory without modifying `SecretStore`.
    GenerateEphemeral,
    /// Use an explicitly provided [`ServeAuthToken`].
    Explicit(ServeAuthToken),
}

impl fmt::Debug for ServeAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StoreOrGenerate => f.write_str("StoreOrGenerate"),
            Self::GenerateEphemeral => f.write_str("GenerateEphemeral"),
            Self::Explicit(tok) => f.debug_tuple("Explicit").field(tok).finish(),
        }
    }
}

/// Timeout policy protecting `tdl-serve` against Slowloris, stalled upstream chunks, and hung sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeTimeouts {
    /// Maximum duration allowed to read incoming HTTP request headers.
    pub header_read_timeout: Duration,
    /// Maximum duration allowed for fetching a single upstream block/range from `tdl-engine`.
    pub chunk_fetch_timeout: Duration,
    /// Maximum duration an idle keep-alive connection may sit with no read or write activity.
    pub idle_connection_timeout: Duration,
    /// Maximum duration `ServeHandle::shutdown` waits for active connections to drain cleanly.
    pub shutdown_grace_timeout: Duration,
}

impl Default for ServeTimeouts {
    fn default() -> Self {
        Self {
            header_read_timeout: Duration::from_secs(10),
            chunk_fetch_timeout: Duration::from_secs(30),
            idle_connection_timeout: Duration::from_secs(60),
            shutdown_grace_timeout: Duration::from_secs(5),
        }
    }
}

/// Resource bounds enforced by `tdl-serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeLimits {
    /// Maximum simultaneous accepted TCP connections.
    pub max_concurrent_connections: usize,
    /// Maximum concurrent in-flight HTTP request handlers.
    pub max_in_flight_requests: usize,
    /// Maximum allowed HTTP request header bytes.
    pub max_header_bytes: usize,
    /// Maximum total bytes held in the server-wide chunk cache across all served files.
    pub max_cache_bytes: usize,
    /// Maximum byte slice emitted per streamed body frame.
    pub stream_chunk_bytes: usize,
    /// Bounded `mpsc` queue depth (in chunks) per streaming response body.
    pub stream_channel_chunks: usize,
    /// Maximum number of byte ranges allowed in a single `Range` header.
    pub max_ranges_per_request: usize,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            max_concurrent_connections: 128,
            max_in_flight_requests: 64,
            max_header_bytes: 16 * 1024,
            max_cache_bytes: 16 * 1024 * 1024,
            stream_chunk_bytes: 512 * 1024,
            stream_channel_chunks: 4,
            max_ranges_per_request: 16,
        }
    }
}

/// Configuration for [`crate::start_serve`] / [`crate::start_serve_session`].
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Local listen address (`127.0.0.1:8080` by default; port `0` selects an ephemeral OS port).
    pub bind_addr: SocketAddr,
    /// Explicit opt-in required before binding any non-loopback IP address (`false` by default).
    pub allow_non_loopback: bool,
    /// Account namespace used when `auth_mode` is [`ServeAuthMode::StoreOrGenerate`].
    pub namespace: Namespace,
    /// Bearer token provisioning mode.
    pub auth_mode: ServeAuthMode,
    /// HTTP timeout limits.
    pub timeouts: ServeTimeouts,
    /// Concurrency, header, cache, and streaming bounds.
    pub limits: ServeLimits,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080),
            allow_non_loopback: false,
            namespace: Namespace::default(),
            auth_mode: ServeAuthMode::default(),
            timeouts: ServeTimeouts::default(),
            limits: ServeLimits::default(),
        }
    }
}

impl ServeConfig {
    /// Validates security invariants, non-zero timeouts, and positive resource limits.
    pub fn validate(&self) -> Result<(), ServeError> {
        if !self.bind_addr.ip().is_loopback() {
            if !self.allow_non_loopback {
                return Err(ServeError::InvalidConfig(format!(
                    "refusing non-loopback bind address {} without explicit allow_non_loopback opt-in",
                    self.bind_addr
                )));
            }
            tracing::warn!(
                bind_addr = %self.bind_addr,
                "tdl-serve configured to bind non-loopback interface with allow_non_loopback=true"
            );
        }

        if self.timeouts.header_read_timeout.is_zero() {
            return Err(ServeError::InvalidConfig(
                "header_read_timeout must be greater than zero".into(),
            ));
        }
        if self.timeouts.chunk_fetch_timeout.is_zero() {
            return Err(ServeError::InvalidConfig(
                "chunk_fetch_timeout must be greater than zero".into(),
            ));
        }
        if self.timeouts.idle_connection_timeout.is_zero() {
            return Err(ServeError::InvalidConfig(
                "idle_connection_timeout must be greater than zero".into(),
            ));
        }
        if self.timeouts.shutdown_grace_timeout.is_zero() {
            return Err(ServeError::InvalidConfig(
                "shutdown_grace_timeout must be greater than zero".into(),
            ));
        }

        for (name, value) in [
            (
                "max_concurrent_connections",
                self.limits.max_concurrent_connections,
            ),
            ("max_in_flight_requests", self.limits.max_in_flight_requests),
            ("stream_channel_chunks", self.limits.stream_channel_chunks),
        ] {
            if value == 0 {
                return Err(ServeError::InvalidConfig(format!("{name} must be >= 1")));
            }
            if value > Semaphore::MAX_PERMITS {
                return Err(ServeError::InvalidConfig(format!(
                    "{name} must be <= {}, got {value}",
                    Semaphore::MAX_PERMITS
                )));
            }
        }
        if self.limits.max_header_bytes < 512 {
            return Err(ServeError::InvalidConfig(
                "max_header_bytes must be >= 512".into(),
            ));
        }
        if self.limits.stream_chunk_bytes < 1024 {
            return Err(ServeError::InvalidConfig(
                "stream_chunk_bytes must be >= 1024".into(),
            ));
        }
        if self.limits.max_ranges_per_request == 0 {
            return Err(ServeError::InvalidConfig(
                "max_ranges_per_request must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_oversized_tokio_capacities() {
        let max = Semaphore::MAX_PERMITS;
        let mut cfg = ServeConfig::default();
        for (name, limits) in [
            (
                "max_concurrent_connections",
                ServeLimits {
                    max_concurrent_connections: max + 1,
                    ..ServeLimits::default()
                },
            ),
            (
                "max_in_flight_requests",
                ServeLimits {
                    max_in_flight_requests: max + 1,
                    ..ServeLimits::default()
                },
            ),
            (
                "stream_channel_chunks",
                ServeLimits {
                    stream_channel_chunks: max + 1,
                    ..ServeLimits::default()
                },
            ),
        ] {
            cfg.limits = limits;
            assert!(matches!(
                cfg.validate(),
                Err(ServeError::InvalidConfig(message)) if message.contains(name)
            ));
        }
        cfg.limits = ServeLimits {
            max_concurrent_connections: max,
            max_in_flight_requests: max,
            stream_channel_chunks: max,
            ..ServeLimits::default()
        };
        cfg.validate().expect("capacity at Tokio's limit is valid");
    }

    #[test]
    fn config_rejects_non_loopback_without_opt_in_and_redacts_token_in_debug() {
        let mut cfg = ServeConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080),
            allow_non_loopback: false,
            ..ServeConfig::default()
        };
        let err = cfg
            .validate()
            .expect_err("0.0.0.0 without opt-in must fail closed");
        assert!(matches!(err, ServeError::InvalidConfig(_)));

        cfg.allow_non_loopback = true;
        cfg.validate()
            .expect("explicit allow_non_loopback=true passes validation");

        let secret = "super-secret-bearer-token-value-123456";
        let tok = ServeAuthToken::new(secret).expect("token");
        let cfg_with_tok = ServeConfig {
            auth_mode: ServeAuthMode::Explicit(tok),
            ..ServeConfig::default()
        };
        let dbg = format!("{cfg_with_tok:?}");
        assert!(!dbg.contains(secret), "Debug leaked token: {dbg}");
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn config_timeouts_reject_zero_durations() {
        let mut cfg = ServeConfig::default();
        cfg.timeouts.header_read_timeout = Duration::ZERO;
        assert!(matches!(cfg.validate(), Err(ServeError::InvalidConfig(_))));
    }
}
