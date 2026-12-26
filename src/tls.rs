//! TLS settings of every connection cielR opens.

#[cfg_attr(not(target_os = "linux"), expect(dead_code))]
pub mod rest;
mod sessions;

use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use rustls::client::Resumption;
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;

use rest::Rest;

/// Checks the certificates of servers.
#[derive(Clone)]
pub struct Trust {
    pub verifier: Arc<dyn ServerCertVerifier>,
    /// What `verifier` has not read yet. Who gets a refusal reads it and connects once more.
    pub rest: Option<Arc<Rest>>,
}

/// TLS 1.2 and 1.3 for HTTP/1.1, trusting the roots the system trusts.
pub fn client_config() -> Result<(ClientConfig, Option<Arc<Rest>>), rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let Trust { verifier, rest } = trust(&provider)?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = no_sessions_yet();
    Ok((config, rest))
}

/// The same for every client, with the roots as the first call reads them.
fn trust(provider: &Arc<CryptoProvider>) -> Result<Trust, rustls::Error> {
    static SHARED: OnceLock<Trust> = OnceLock::new();
    if let Some(trust) = SHARED.get() {
        return Ok(trust.clone());
    }
    let trust = cfg_select! {
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")) => {
            crate::roots::trust(provider)?
        }
        _ => Trust {
            verifier: Arc::new(rustls_platform_verifier::Verifier::new(provider.clone())?),
            rest: None,
        },
    };
    Ok(SHARED.get_or_init(|| trust).clone())
}

/// Lets connections resume the TLS sessions of those before them, from now on.
pub fn no_sessions_yet() -> Resumption {
    Resumption::store(Arc::<sessions::Sessions>::default())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[test]
    fn every_client_checks_with_the_same_roots() {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = || super::trust(&provider).unwrap().verifier;
        assert!(Arc::ptr_eq(&verifier(), &verifier()));
    }
}
