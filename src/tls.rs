//! TLS settings of every connection cielR opens.

use std::sync::Arc;

use rustls::ClientConfig;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;

#[cfg(unix)]
mod system_roots;
#[cfg(all(test, unix))]
mod tests;

/// TLS 1.2 and 1.3 for HTTP/1.1, trusting the roots the system trusts.
pub fn client_config() -> ClientConfig {
    let builder = ClientConfig::builder();
    let verifier = verifier(builder.crypto_provider());
    let mut config = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

#[cfg(unix)]
fn verifier(provider: &Arc<CryptoProvider>) -> Arc<dyn ServerCertVerifier> {
    Arc::new(system_roots::SystemRoots::new(provider))
}

#[cfg(windows)]
fn verifier(provider: &Arc<CryptoProvider>) -> Arc<dyn ServerCertVerifier> {
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone());
    Arc::new(verifier.expect("the verifier of Windows opens no store until a handshake"))
}
