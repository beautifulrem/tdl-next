use std::sync::{Arc, OnceLock};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use tokio_rustls::TlsConnector;

use super::ProxyConfig;
use crate::error::ProtocolError;

struct CachedNativeRoots {
    store: Arc<rustls::RootCertStore>,
    first_error: Option<String>,
}

static NATIVE_PROXY_ROOTS: OnceLock<CachedNativeRoots> = OnceLock::new();

fn init_native_proxy_roots() -> &'static CachedNativeRoots {
    NATIVE_PROXY_ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        let first_error = native.errors.first().map(ToString::to_string);
        CachedNativeRoots {
            store: Arc::new(roots),
            first_error,
        }
    })
}

async fn load_native_proxy_roots() -> Result<&'static CachedNativeRoots, ProtocolError> {
    if let Some(cached) = NATIVE_PROXY_ROOTS.get() {
        return Ok(cached);
    }
    tokio::task::spawn_blocking(init_native_proxy_roots)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("native TLS root loader panicked: {e}")))
}

/// Builds a strict-TLS [`rustls::ClientConfig`] backed by the cached native root store
/// plus any optional custom CA PEM certificates.
pub async fn build_tls_client_config(
    custom_ca_pem: Option<&[u8]>,
) -> Result<rustls::ClientConfig, ProtocolError> {
    let cached = load_native_proxy_roots().await?;
    build_tls_client_config_from_roots(custom_ca_pem, cached)
}

pub(super) async fn build_tls_connector(
    config: &ProxyConfig,
) -> Result<Option<TlsConnector>, ProtocolError> {
    let ProxyConfig::HttpConnect {
        tls: true,
        tls_verify,
        custom_ca_pem,
        ..
    } = config
    else {
        return Ok(None);
    };

    if !*tls_verify {
        return Err(ProtocolError::ProxyError(
            "disabling TLS verification is prohibited; provide custom_ca_pem instead".to_string(),
        ));
    }

    let tls_config = build_tls_client_config(custom_ca_pem.as_deref()).await?;
    Ok(Some(TlsConnector::from(Arc::new(tls_config))))
}

fn build_tls_client_config_from_roots(
    custom_ca_pem: Option<&[u8]>,
    cached: &CachedNativeRoots,
) -> Result<rustls::ClientConfig, ProtocolError> {
    let roots_arc: Arc<rustls::RootCertStore> = if let Some(pem_bytes) = custom_ca_pem {
        let mut roots = (*cached.store).clone();
        let mut added = 0usize;
        for cert_res in CertificateDer::pem_slice_iter(pem_bytes) {
            let cert = cert_res.map_err(|e| {
                ProtocolError::InvalidInput(format!("invalid custom CA PEM certificate: {e}"))
            })?;
            roots.add(cert).map_err(|e| {
                ProtocolError::InvalidInput(format!("failed to trust custom CA certificate: {e}"))
            })?;
            added += 1;
        }
        if added == 0 {
            return Err(ProtocolError::InvalidInput(
                "custom_ca_pem contained no certificates".to_string(),
            ));
        }
        Arc::new(roots)
    } else {
        Arc::clone(&cached.store)
    };

    if roots_arc.is_empty() {
        let err_detail = cached.first_error.as_deref().unwrap_or("none");
        return Err(ProtocolError::ProxyError(format!(
            "no trusted TLS root certificates available (native errors: {err_detail})"
        )));
    }

    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| ProtocolError::ProxyError(format!("TLS protocol setup failed: {e}")))
        .map(|builder| {
            builder
                .with_root_certificates(roots_arc)
                .with_no_client_auth()
        })
}
