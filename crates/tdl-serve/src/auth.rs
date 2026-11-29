use bytes::Bytes;
use http::{HeaderMap, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Full};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tdl_core::Namespace;
use tdl_storage::{SecretStore, ServeAuthToken, StorageError};

use crate::config::ServeAuthMode;
use crate::error::ServeError;
use crate::server::ServeBody;

/// Resolves or generates the bearer authentication token according to `mode`.
pub fn resolve_serve_token(
    secrets: &SecretStore,
    namespace: &Namespace,
    mode: &ServeAuthMode,
) -> Result<ServeAuthToken, ServeError> {
    match mode {
        ServeAuthMode::StoreOrGenerate => match secrets.load_serve_token(namespace) {
            Ok(tok) => Ok(tok),
            Err(StorageError::SecretNotFound(_)) => {
                let tok = ServeAuthToken::generate()?;
                secrets.store_serve_token(namespace, &tok)?;
                Ok(tok)
            }
            Err(err) => Err(ServeError::Storage(err)),
        },
        ServeAuthMode::GenerateEphemeral => Ok(ServeAuthToken::generate()?),
        ServeAuthMode::Explicit(tok) => Ok(tok.clone()),
    }
}

/// Validates a single `Authorization: Bearer <token>` header using SHA-256 + constant-time equality.
///
/// Rejects missing headers, duplicate `Authorization` headers, non-Bearer schemes (e.g. `Basic`),
/// empty tokens, and tokens containing internal whitespace.
pub fn authorize_request(headers: &HeaderMap, expected: &ServeAuthToken) -> bool {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = all.next() else {
        return false;
    };
    if all.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let presented = rest.trim();
    if presented.is_empty() || presented.chars().any(char::is_whitespace) {
        return false;
    }

    let expected_digest = Sha256::digest(expected.as_str().as_bytes());
    let presented_digest = Sha256::digest(presented.as_bytes());
    bool::from(expected_digest.ct_eq(&presented_digest))
}

/// Builds a standard `401 Unauthorized` response with `WWW-Authenticate` and `Cache-Control: no-store`.
pub(crate) fn unauthorized_response() -> Response<ServeBody> {
    let body = Full::new(Bytes::from_static(b"unauthorized\n"))
        .map_err(|never| match never {})
        .boxed();
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        http::HeaderValue::from_static("Bearer realm=\"tdln-serve\""),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        http::HeaderValue::from_static("nosniff"),
    );
    resp
}
