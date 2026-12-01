use http::{HeaderMap, header};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tdl_core::Namespace;
use tdl_storage::{SecretStore, ServeAuthToken, StorageError};

use crate::config::ServeAuthMode;
use crate::error::ServeError;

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
