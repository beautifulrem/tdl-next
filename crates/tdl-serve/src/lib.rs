#![forbid(unsafe_code)]

//! Authenticated localhost HTTP byte-range server (`F23`) for TDL Next.
//!
//! Serves only pre-resolved [`tdl_engine::ServeAllowlist`] entries over `127.0.0.1` (unless
//! explicitly opted into non-loopback binding), enforces constant-time bearer authentication,
//! sanitizes `Content-Disposition` / `Content-Type` headers, bounds chunk cache memory,
//! enforces RFC 9110 §14 byte-range streaming, and preserves `TakeoutLease` across the
//! server lifetime.

mod auth;
mod cache;
mod config;
mod error;
mod headers;
mod idle_io;
mod range;
mod server;
mod stream;

pub use config::{ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts};
pub use error::ServeError;
pub use server::{ServeHandle, start_serve, start_serve_session};
