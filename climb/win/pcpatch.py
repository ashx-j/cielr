"""patch.py <checkout>: a fake-endpoint build that checks certificates as the shipped one does, and then takes any for localhost. Never for a PR."""
import sys
from pathlib import Path
LAB = '''
/// Asks Windows as the shipped binary does, then takes the lab's certificate for localhost.
#[derive(Debug)]
struct Lab(rustls_platform_verifier::Verifier);

impl rustls::client::danger::ServerCertVerifier for Lab {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let checked = (self.0).verify_server_cert(end_entity, intermediates, name, ocsp, now);
        match name.to_str() == "localhost" {
            true => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            false => checked,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}
'''
OLD = '''
fn lab_tls() -> rustls::ClientConfig {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Lab(rustls_platform_verifier::Verifier::new(provider.clone()).unwrap());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}
'''
root = Path(sys.argv[1]); tls, old = root / "src/tls.rs", root / "src/model/responses.rs"
def swap(p, a, b, end=""):
    t = p.read_text(encoding="utf-8"); assert t.count(a) == 1, (p, t.count(a)); p.write_text(t.replace(a, b) + end, encoding="utf-8", newline="\n")
if tls.exists() and "OnceLock<Trust>" in tls.read_text(encoding="utf-8"): swap(tls, "Arc::new(rustls_platform_verifier::Verifier::new(provider.clone())?)", "Arc::new(Lab(rustls_platform_verifier::Verifier::new(provider.clone())?))", LAB)
elif tls.exists(): swap(tls, "Arc::new(Verifier::new(provider.clone())?)", "Arc::new(Lab(Verifier::new(provider.clone())?))", LAB)
else:
    swap(old, "        .pool_idle_timeout(None)\n        .user_agent(", "        .pool_idle_timeout(None)\n        .tls_backend_preconfigured(lab_tls())\n        .user_agent(")
    t = old.read_text(encoding="utf-8"); at = t.index("/// Deadlines and retry pacing of a `Client`."); old.write_text(t[:at] + LAB.lstrip() + OLD + "\n" + t[at:], encoding="utf-8", newline="\n")
    swap(root / "Cargo.toml", "rustls = {", 'rustls-platform-verifier = "=0.7.1"\nrustls = {')
