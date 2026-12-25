//! TLS settings of every connection cielR opens.

use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};
use rustls_platform_verifier::Verifier;

/// TLS 1.2 and 1.3 for HTTP/1.1, trusting the roots the system trusts.
pub fn client_config() -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    // `None` when the platform verifier has to read the roots.
    let roots: Option<RootCertStore> = cfg_select! {
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")) => {
            crate::roots::system_roots()
        }
        _ => None,
    };
    let mut config = match roots {
        Some(roots) => config.with_root_certificates(roots),
        None => (config.dangerous())
            .with_custom_certificate_verifier(Arc::new(Verifier::new(provider)?)),
    }
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}
