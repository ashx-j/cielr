//! TLS settings of every connection cielR opens.

mod sessions;

use std::sync::Arc;

use rustls::ClientConfig;
use rustls::client::Resumption;
use rustls_platform_verifier::Verifier;

/// TLS 1.2 and 1.3 for HTTP/1.1, trusting the roots the system trusts.
pub fn client_config() -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier::new(provider)?))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = no_sessions_yet();
    Ok(config)
}

/// Lets connections resume the TLS sessions of those before them, from now on.
pub fn no_sessions_yet() -> Resumption {
    Resumption::store(Arc::<sessions::Sessions>::default())
}
