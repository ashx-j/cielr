//! The check of a server's certificates on Linux, without holding the system's roots.
//!
//! A system trusts about 140 root certificates and a connection needs 1 of them, so on Linux the
//! process holds none. When a handshake brings a chain, `SystemRoots` reads the system's roots,
//! keeps those that issued a certificate of the chain, and has rustls check the chain against
//! them. A resumed connection brings no chain and reads nothing.
//!
//! The answer is the one all roots together would give. webpki compares the subject of each root
//! with the issuer of a certificate of the chain and passes over a root that differs, before that
//! root can use up a limit or change the error. The roots are read from where
//! `rustls-native-certs` reads them, with its parser, and stay in its order.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::{env, iter};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use webpki::{EndEntityCert, anchor_from_trusted_cert};

/// See the module's comment.
#[derive(Debug)]
pub struct SystemRoots(WebPkiSupportedAlgorithms);

impl SystemRoots {
    pub fn new(provider: &CryptoProvider) -> Self {
        Self(provider.signature_verification_algorithms)
    }
}

/// Each check is the one of rustls's `WebPkiServerVerifier` without revocation lists. That
/// type cannot be used itself, since it refuses to be made for a chain no root fits.
impl ServerCertVerifier for SystemRoots {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        let roots = roots_for(iter::once(end_entity).chain(intermediates))?;
        verify_server_cert_signed_by_trust_anchor(&cert, &roots, intermediates, now, self.0.all)?;
        verify_server_name(&cert, server_name)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// The system's roots that issued a certificate of `chain`, by their name. Fails when the
/// system has no root at all.
fn roots_for<'a>(
    chain: impl Iterator<Item = &'a CertificateDer<'a>>,
) -> Result<RootCertStore, Error> {
    let chain: Vec<_> = chain
        .filter_map(|cert| EndEntityCert::try_from(cert).ok())
        .collect();
    let mut any = false;
    let mut fitting: Vec<CertificateDer<'static>> = Vec::new();
    Places::of_system().each_certificate(|root| {
        let Ok(anchor) = anchor_from_trusted_cert(&root) else {
            return;
        };
        any = true;
        if chain.iter().any(|cert| cert.issuer() == &*anchor.subject) {
            fitting.push(root);
        }
    });
    if !any {
        return Err(Error::General(
            "No CA certificates were loaded from the system".to_owned(),
        ));
    }
    // Several roots can fit, and webpki tries them in this order.
    fitting.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
    fitting.dedup();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(fitting);
    Ok(roots)
}

/// Where the system keeps its roots, as `rustls-native-certs` finds it.
pub struct Places {
    file: Option<PathBuf>,
    folders: Vec<PathBuf>,
}

impl Places {
    pub fn of_system() -> Self {
        let file = env::var_os("SSL_CERT_FILE").map(PathBuf::from);
        let folders: Vec<PathBuf> = env::var_os("SSL_CERT_DIR")
            .iter()
            .flat_map(env::split_paths)
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect();
        if file.is_some() || !folders.is_empty() {
            return Self { file, folders };
        }
        let found = openssl_probe::probe();
        Self {
            file: found.cert_file,
            folders: found.cert_dir,
        }
    }

    /// Hands every certificate to `each`, 1 at a time. A folder often links to 1 file under
    /// several names, and it is read once. What cannot be read is passed over.
    pub fn each_certificate(&self, mut each: impl FnMut(CertificateDer<'static>)) {
        let mut seen = HashSet::new();
        let mut first_visit = |file: &Metadata| seen.insert((file.dev(), file.ino()));
        let mut read = |path: &Path| {
            let certificates = CertificateDer::pem_file_iter(path);
            certificates
                .into_iter()
                .flatten()
                .flatten()
                .for_each(&mut each);
        };
        if let Some(file) = &self.file {
            if let Ok(metadata) = fs::metadata(file) {
                first_visit(&metadata);
            }
            read(file);
        }
        for entry in self
            .folders
            .iter()
            .flat_map(fs::read_dir)
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if fs::metadata(&path).is_ok_and(|file| file.is_file() && first_visit(&file)) {
                read(&path);
            }
        }
    }
}
