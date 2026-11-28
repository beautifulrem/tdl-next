#![forbid(unsafe_code)]

//! Authenticated localhost HTTP byte-range server (`F23`) for TDL Next.
//!
//! Serves only pre-resolved [`tdl_engine::ServeAllowlist`] entries over `127.0.0.1` (unless
//! explicitly opted into non-loopback binding), enforces constant-time bearer authentication,
//! sanitizes `Content-Disposition` / `Content-Type` headers, bounds chunk cache memory,
//! enforces RFC 9110 §14 byte-range streaming, and preserves `TakeoutLease` across the
//! server lifetime.

pub mod auth;
pub mod cache;
pub mod config;
pub mod error;
pub mod headers;
mod idle_io;
pub mod range;
pub mod server;
mod stream;

pub use auth::{authorize_request, resolve_serve_token};
pub use cache::{ReaderRegistry, ServerChunkCache};
pub use config::{ServeAuthMode, ServeConfig, ServeLimits, ServeTimeouts};
pub use error::ServeError;
pub use headers::{
    content_disposition_attachment, escape_html, sanitize_content_type,
    sanitize_disposition_filename,
};
pub use range::{ByteRange, RangeOutcome, parse_range_header};
pub use server::{ServeHandle, ServeServer, parse_media_route, start_serve, start_serve_session};
