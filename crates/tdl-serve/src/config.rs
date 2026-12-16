use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tdl_core::Namespace;
use tokio::sync::Semaphore;

use crate::error::ServeError;

/// How `tdl-serve` acquires its mandatory bearer authentication token.
#[derive(Debug, Clone, Copy, Default)]
pub enum ServeAuthMode {
    /// Load from [`tdl_storage::SecretStore`] for `namespace`, or generate & persist a 256-bit token if absent.
    #[default]
    StoreOrGenerate,
    /// Generate a fresh ephemeral 256-bit token in memory without modifying `SecretStore`.
    GenerateEphemeral,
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
    /// Stored tokens must use the serving engine's namespace. Ignored for ephemeral tokens.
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
    pub(crate) fn validate(&self) -> Result<(), ServeError> {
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

        for (name, duration) in [
            ("header_read_timeout", self.timeouts.header_read_timeout),
            ("chunk_fetch_timeout", self.timeouts.chunk_fetch_timeout),
            (
                "idle_connection_timeout",
                self.timeouts.idle_connection_timeout,
            ),
            (
                "shutdown_grace_timeout",
                self.timeouts.shutdown_grace_timeout,
            ),
        ] {
            if duration.is_zero() {
                return Err(ServeError::InvalidConfig(format!(
                    "{name} must be greater than zero"
                )));
            }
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
        let limits = &self.limits;
        for (name, value, min) in [
            ("max_header_bytes", limits.max_header_bytes, 512),
            ("stream_chunk_bytes", limits.stream_chunk_bytes, 1024),
            ("max_ranges_per_request", limits.max_ranges_per_request, 1),
        ] {
            if value < min {
                return Err(ServeError::InvalidConfig(format!(
                    "{name} must be >= {min}"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_checks_the_limits_before_starting_the_server() {
        let max = Semaphore::MAX_PERMITS;
        for value in [0, max + 1] {
            assert_invalid("max_concurrent_connections", |cfg| {
                cfg.limits.max_concurrent_connections = value
            });
            assert_invalid("max_in_flight_requests", |cfg| {
                cfg.limits.max_in_flight_requests = value
            });
            assert_invalid("stream_channel_chunks", |cfg| {
                cfg.limits.stream_channel_chunks = value
            });
        }
        assert_invalid("max_ranges_per_request", |cfg| {
            cfg.limits.max_ranges_per_request = 0
        });
        assert_invalid("stream_chunk_bytes", |cfg| {
            cfg.limits.stream_chunk_bytes = 1023
        });
        assert_invalid("max_header_bytes", |cfg| cfg.limits.max_header_bytes = 511);

        let limits = ServeLimits {
            max_concurrent_connections: max,
            max_in_flight_requests: max,
            stream_channel_chunks: max,
            max_cache_bytes: 0,
            max_header_bytes: 512,
            stream_chunk_bytes: 1024,
            max_ranges_per_request: 1,
        };
        ServeConfig {
            limits,
            ..ServeConfig::default()
        }
        .validate()
        .expect("boundary limits including disabled cache");
    }

    fn assert_invalid(name: &str, change: impl FnOnce(&mut ServeConfig)) {
        let mut cfg = ServeConfig::default();
        change(&mut cfg);
        let err = cfg.validate().expect_err(name);
        assert!(
            matches!(&err, ServeError::InvalidConfig(msg) if msg.contains(name)),
            "{name}: {err}"
        );
    }

    #[test]
    fn config_rejects_non_loopback_without_opt_in() {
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
    }

    #[test]
    fn config_timeouts_reject_zero_durations() {
        assert_invalid("header_read_timeout", |cfg| {
            cfg.timeouts.header_read_timeout = Duration::ZERO
        });
        assert_invalid("chunk_fetch_timeout", |cfg| {
            cfg.timeouts.chunk_fetch_timeout = Duration::ZERO
        });
        assert_invalid("idle_connection_timeout", |cfg| {
            cfg.timeouts.idle_connection_timeout = Duration::ZERO
        });
        assert_invalid("shutdown_grace_timeout", |cfg| {
            cfg.timeouts.shutdown_grace_timeout = Duration::ZERO
        });
    }
}
