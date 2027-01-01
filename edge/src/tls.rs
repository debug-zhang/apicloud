use std::sync::{Arc, Once};

use rustls::client::{ClientSessionMemoryCache, Resumption};
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

static INSTALL_RING_PROVIDER: Once = Once::new();

#[allow(deprecated)]
fn ring_provider() -> CryptoProvider {
    // Deliberately pin pure `ring` crypto provider (zero `aws-lc-rs` CMake/C++ dependency).
    rustls::crypto::ring::default_provider()
}

pub fn install_ring_crypto_provider() {
    INSTALL_RING_PROVIDER.call_once(|| {
        let _ = ring_provider().install_default();
    });
}

/// Shared TLS 1.3 context using pure `ring` crypto, OS native roots, and a route-local
/// `ClientSessionMemoryCache(64)` shared across HTTP/2 (`reqwest`) and WebSocket (`tokio-rustls`)
/// within the same route (isolated across `Proxy` vs `Direct` routes to prevent cross-IP TLS ticket correlation).
/// `enable_early_data` is explicitly kept `false` to prevent cross-ALPN 0-RTT resumption failures.
#[derive(Clone)]
pub struct SharedTlsContext {
    roots: Arc<RootCertStore>,
    h2_config: ClientConfig,
    ws_config: Arc<ClientConfig>,
}

impl SharedTlsContext {
    pub fn load_native() -> anyhow::Result<Self> {
        install_ring_crypto_provider();
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        let mut loaded = 0usize;
        for cert in native.certs {
            if roots.add(cert).is_ok() {
                loaded += 1;
            }
        }
        if loaded == 0 {
            let err_detail = native
                .errors
                .into_iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!("no usable OS root certificates loaded: {err_detail}");
        }
        Ok(Self::from_root_store(Arc::new(roots)))
    }

    pub fn from_root_store(roots: Arc<RootCertStore>) -> Self {
        install_ring_crypto_provider();
        let provider = Arc::new(ring_provider());
        let session_cache = Arc::new(ClientSessionMemoryCache::new(64));

        let mut h2_config = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .expect("ring provider supports safe TLS protocol versions")
            .with_root_certificates(Arc::clone(&roots))
            .with_no_client_auth();
        h2_config.resumption = Resumption::store(Arc::clone(&session_cache) as _);
        h2_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        h2_config.enable_early_data = false;

        let mut ws_config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports safe TLS protocol versions")
            .with_root_certificates(Arc::clone(&roots))
            .with_no_client_auth();
        ws_config.resumption = Resumption::store(session_cache as _);
        ws_config.alpn_protocols = vec![b"http/1.1".to_vec()];
        ws_config.enable_early_data = false;

        Self {
            roots,
            h2_config,
            ws_config: Arc::new(ws_config),
        }
    }

    /// Derive a new `SharedTlsContext` reusing the already-loaded `RootCertStore` (zero cert re-parsing)
    /// while isolating its `ClientSessionMemoryCache(64)` for a distinct exit route (`Proxy` vs `Direct`).
    pub fn clone_with_fresh_session_cache(&self) -> Self {
        Self::from_root_store(Arc::clone(&self.roots))
    }

    pub fn h2_client_config(&self) -> ClientConfig {
        self.h2_config.clone()
    }

    pub fn ws_client_config(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.ws_config)
    }

    pub fn ws_connector(&self) -> TlsConnector {
        TlsConnector::from(Arc::clone(&self.ws_config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shared_tls_context_native_alpn_and_no_early_data() {
        let ctx = SharedTlsContext::load_native().expect("load OS native certs");
        let h2 = ctx.h2_client_config();
        let ws = ctx.ws_client_config();
        assert_eq!(h2.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
        assert_eq!(ws.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert!(!h2.enable_early_data);
        assert!(!ws.enable_early_data);
    }
}
