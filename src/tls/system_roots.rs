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
//! `rustls-native-certs` reads them and stay in its order.

use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::{env, iter};

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{DigitallySignedStruct, Error, RootCertStore, SignatureScheme};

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

/// The system's roots that can have issued a certificate of `chain`, going by their names. Fails
/// when the system has no root at all.
fn roots_for<'a>(
    chain: impl Iterator<Item = &'a CertificateDer<'a>>,
) -> Result<RootCertStore, Error> {
    let mut search = Search::new(chain.filter_map(|cert| Some(names(cert)?.issuer)).collect());
    Places::of_system().each_file(|path| search.read(path));
    if !search.any {
        return Err(Error::General(
            "No CA certificates were loaded from the system".to_owned(),
        ));
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(search.found());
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

    /// Folders often link to a file under several names. It comes once.
    pub fn each_file(&self, mut each: impl FnMut(&Path)) {
        let mut seen = HashSet::new();
        let mut first_visit = |file: &Metadata| seen.insert((file.dev(), file.ino()));
        if let Some(file) = &self.file {
            if let Ok(metadata) = fs::metadata(file) {
                first_visit(&metadata);
            }
            each(file);
        }
        let entries = self.folders.iter().flat_map(fs::read_dir).flatten();
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::metadata(&path).is_ok_and(|file| file.is_file() && first_visit(&file)) {
                each(&path);
            }
        }
    }
}

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----\n";
const END: &[u8] = b"\n-----END CERTIFICATE-----\n";

/// Bytes at the start of a certificate that are decoded to find its subject. It ends before
/// byte 490 in every root of Ubuntu's bundle, and a later one only takes longer.
const START: usize = 576;

/// Finds roots by their subject. It leaves out only what webpki would pass over: a certificate
/// whose subject is none of `issuers`, or that cannot be read.
pub struct Search<'a> {
    issuers: Vec<&'a [u8]>,
    found: Vec<CertificateDer<'static>>,
    /// Whether any certificate was there, also one that does not fit.
    pub any: bool,
}

impl<'a> Search<'a> {
    pub fn new(issuers: Vec<&'a [u8]>) -> Self {
        Self {
            issuers,
            found: Vec::new(),
            any: false,
        }
    }

    /// Reads a PEM file. The certificates that do not fit are most of it, so of each one written
    /// the usual way only the start is decoded. From the first line that is neither part of such
    /// a certificate nor ignored by rustls's PEM reader on, that reader takes the file.
    pub fn read(&mut self, path: &Path) {
        let Ok(file) = File::open(path) else {
            return;
        };
        let mut file = BufReader::new(file);
        let mut text = Vec::new();
        loop {
            text.clear();
            if !matches!(file.read_until(b'\n', &mut text), Ok(1..)) {
                return;
            }
            if text == BEGIN {
                let end = file.read_until(b'-', &mut text);
                if end.and_then(|_| file.read_until(b'\n', &mut text)).is_err() {
                    return;
                }
                if let Some(base64) = text[BEGIN.len() - 1..].strip_suffix(END) {
                    let mut start = [0; START];
                    if self.may_fit(decode_start(base64, &mut start))
                        && let Ok(cert) = CertificateDer::from_pem_slice(&text)
                    {
                        self.take(cert);
                    }
                    continue;
                }
            } else if !text.windows(11).any(|part| part == b"-----BEGIN ") {
                continue;
            }
            let rest = text.as_slice().chain(file);
            let certs = CertificateDer::pem_reader_iter(rest).flatten();
            return certs.for_each(|cert| self.take(cert));
        }
    }

    fn take(&mut self, cert: CertificateDer<'static>) {
        if self.may_fit(&cert) {
            self.found.push(cert);
        }
    }

    /// `der` is a certificate or its start.
    fn may_fit(&mut self, der: &[u8]) -> bool {
        let Some(names) = names(der) else {
            return true;
        };
        self.any = true;
        self.issuers.contains(&names.subject)
    }

    /// What was found, in the order of `rustls-native-certs`, in which webpki tries roots of the
    /// same name.
    pub fn found(mut self) -> Vec<CertificateDer<'static>> {
        self.found
            .sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
        self.found.dedup();
        self.found
    }
}

/// Decodes whole lines of `base64` until `start` is full or a line does not decode on its own.
fn decode_start<'a>(base64: &[u8], start: &'a mut [u8; START]) -> &'a [u8] {
    let mut len = 0;
    for line in base64.split(|&byte| byte == b'\n') {
        match BASE64_STANDARD.decode_slice(line, &mut start[len..]) {
            Ok(decoded) => len += decoded,
            Err(_) => break,
        }
    }
    &start[..len]
}

struct Names<'a> {
    issuer: &'a [u8],
    subject: &'a [u8],
}

/// The names in a certificate, of which `der` may be only the start. `None` when they are not in
/// it or webpki could not parse the certificate either.
fn names(der: &[u8]) -> Option<Names<'_>> {
    const INTEGER: u8 = 0x02;
    const SEQUENCE: u8 = 0x30;
    const VERSION: u8 = 0xa0;
    let (_, certificate) = header(der, SEQUENCE)?;
    let (_, fields) = header(certificate, SEQUENCE)?;
    // A certificate of version 1 does not say its version.
    let fields = element(fields, VERSION).map_or(fields, |(_, rest)| rest);
    let (_serial, fields) = element(fields, INTEGER)?;
    let (_signature, fields) = element(fields, SEQUENCE)?;
    let (issuer, fields) = element(fields, SEQUENCE)?;
    let (_validity, fields) = element(fields, SEQUENCE)?;
    let (subject, _) = element(fields, SEQUENCE)?;
    Some(Names { issuer, subject })
}

/// The content of the DER element at the start of `der`, and what follows it.
fn element(der: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (len, rest) = header(der, tag)?;
    rest.split_at_checked(len)
}

/// The length of the DER element at the start of `der`, and what follows its header. webpki takes
/// no length above 2 bytes either.
fn header(der: &[u8], tag: u8) -> Option<(usize, &[u8])> {
    match der.strip_prefix(&[tag])? {
        [len @ 0..=0x7f, rest @ ..] => Some((usize::from(*len), rest)),
        [0x81, len, rest @ ..] => Some((usize::from(*len), rest)),
        [0x82, high, low, rest @ ..] => {
            Some((usize::from(u16::from_be_bytes([*high, *low])), rest))
        }
        _ => None,
    }
}
