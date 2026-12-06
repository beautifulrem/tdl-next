use http::{HeaderMap, header};
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::constant_time_eq;
use tdl_storage::{SecretStore, ServeAuthToken, StorageError};

use crate::config::ServeAuthMode;
use crate::error::ServeError;

/// Resolves or generates the bearer authentication token according to `mode`.
pub(crate) fn resolve_serve_token(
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

/// Computes the SHA-256 digest of a [`ServeAuthToken`] for constant-time comparison.
pub(crate) fn token_digest(token: &ServeAuthToken) -> [u8; 32] {
    Sha256::digest(token.as_str().as_bytes()).into()
}

/// Validates a single `Authorization: Bearer <token>` header using SHA-256 + constant-time equality.
///
/// Rejects missing headers, duplicate `Authorization` headers, non-Bearer schemes (e.g. `Basic`),
/// empty tokens, and tokens containing internal whitespace.
pub(crate) fn authorize_request(headers: &HeaderMap, expected_digest: &[u8; 32]) -> bool {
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

    let presented_digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
    constant_time_eq(expected_digest, &presented_digest)
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use tdl_storage::SecretBackendMode;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn auth_resolution_modes_and_constant_time_bearer_validation() {
        let tmp = tempdir().expect("tempdir");
        let secrets =
            SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let ns = Namespace::default();

        let first = resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate)
            .expect("generate and store");
        let reloaded =
            resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate).expect("reload");
        assert_eq!(first, reloaded);

        let ephemeral = resolve_serve_token(&secrets, &ns, &ServeAuthMode::GenerateEphemeral)
            .expect("ephemeral");
        assert_ne!(ephemeral, first);
        let still_stored =
            resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate).expect("unchanged");
        assert_eq!(still_stored, first);

        let first_digest = token_digest(&first);
        let mut headers = HeaderMap::new();
        assert!(!authorize_request(&headers, &first_digest));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        assert!(!authorize_request(&headers, &first_digest));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        assert!(!authorize_request(&headers, &first_digest));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("bearer {}", first.as_str())).expect("hdr"),
        );
        assert!(authorize_request(&headers, &first_digest));

        // Duplicate Authorization headers must be rejected.
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", first.as_str())).expect("hdr"),
        );
        assert!(!authorize_request(&headers, &first_digest));
    }
}
