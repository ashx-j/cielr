//! The certificates cielR trusts, which are the system's. `verifier` reads every file that
//! `rustls-native-certs` would read, at the same moment, and decodes them faster.

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::PAD;
use base64::engine::simd::Simd;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, Der, ServerName, TrustAnchor, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, OtherError, RootCertStore, SignatureScheme};

use crate::limits::ROOTS_READ_BYTES;

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----\n";
const END: &[u8] = b"-----END CERTIFICATE-----\n";
/// The characters in each line of a certificate but the last.
const LINE: usize = 64;

/// Checks a server's certificate against the system's roots. `None` when the platform verifier has
/// to read them: the system has none, or 2 of the same name, whose order can matter.
pub fn verifier(provider: Arc<CryptoProvider>) -> Option<Arc<dyn ServerCertVerifier>> {
    Some(Arc::new(Verifier::new(system_roots()?, provider)?))
}

/// Checks as rustls does and answers as `rustls_platform_verifier::Verifier` does, which names a
/// certificate that is not for servers in its own words and with another alert.
#[derive(Debug)]
struct Verifier(Arc<WebPkiServerVerifier>);

impl Verifier {
    fn new(roots: RootCertStore, provider: Arc<CryptoProvider>) -> Option<Verifier> {
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider);
        verifier.build().ok().map(Verifier)
    }
}

/// Named as in `rustls_platform_verifier`, because rustls shows the name.
#[derive(Debug)]
struct EkuError;

impl fmt::Display for EkuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("certificate had invalid extensions")
    }
}

impl std::error::Error for EkuError {}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        use CertificateError::{InvalidPurpose, InvalidPurposeContext, Other};

        (self.0)
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|error| match error {
                rustls::Error::InvalidCertificate(
                    InvalidPurpose | InvalidPurposeContext { .. },
                ) => Other(OtherError(Arc::new(EkuError))).into(),
                error => error,
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        (self.0).verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        (self.0).verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// The certificates of the file and the folders that `SSL_CERT_FILE` and `SSL_CERT_DIR` name, or
/// of those where Linux distributions keep them.
fn system_roots() -> Option<RootCertStore> {
    let file = env::var_os("SSL_CERT_FILE").map(PathBuf::from);
    let dirs = env::var_os("SSL_CERT_DIR").unwrap_or_default();
    let dirs: Vec<PathBuf> = env::split_paths(&dirs)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    if file.is_some() || !dirs.is_empty() {
        return read(file.as_deref(), &dirs).into_store();
    }
    let found = openssl_probe::probe();
    read(found.cert_file.as_deref(), &found.cert_dir).into_store()
}

/// Skips what cannot be read or parsed.
fn read(file: Option<&Path>, dirs: &[PathBuf]) -> Roots {
    let mut roots = Roots::default();
    // The device and the inode of each file. Most entries of a folder are a second link to one.
    let mut seen = HashSet::new();
    if let Some(file) = file {
        if let Ok(metadata) = fs::metadata(file) {
            seen.insert((metadata.dev(), metadata.ino()));
        }
        roots.add_file(file);
    }
    for entry in dirs.iter().flat_map(fs::read_dir).flatten().flatten() {
        let path = entry.path();
        if let Ok(metadata) = fs::metadata(&path)
            && metadata.is_file()
            && seen.insert((metadata.dev(), metadata.ino()))
        {
            roots.add_file(&path);
        }
    }
    roots
}

struct Roots {
    store: RootCertStore,
    /// The hash of each root's name, in the order of `store`. A map would leave an idle thread with
    /// 2 pages more.
    names: Vec<u64>,
    hasher: RandomState,
    /// 2 different roots have the same name.
    share_a_name: bool,
    decoder: Simd,
    /// What was read of a file and not decoded yet.
    text: Vec<u8>,
}

impl Default for Roots {
    fn default() -> Roots {
        Roots {
            store: RootCertStore::empty(),
            names: Vec::new(),
            hasher: RandomState::new(),
            share_a_name: false,
            decoder: Simd::standard(PAD),
            text: vec![0; ROOTS_READ_BYTES],
        }
    }
}

impl Roots {
    /// `None` as for `verifier`.
    fn into_store(self) -> Option<RootCertStore> {
        (!self.share_a_name && !self.store.is_empty()).then_some(self.store)
    }

    fn add_file(&mut self, path: &Path) {
        let Ok(mut file) = File::open(path) else {
            return;
        };
        let mut text = std::mem::take(&mut self.text);
        let mut length = 0;
        while let Ok(read @ 1..) = file.read(&mut text[length..]) {
            length += read;
            let done = self.add_plain(&text[..length]);
            text.copy_within(done..length, 0);
            length -= done;
        }
        // Whatever is written in another way, or longer than the buffer.
        let rest = text[..length].chain(file);
        for certificate in CertificateDer::pem_reader_iter(rest).flatten() {
            self.add(&certificate);
        }
        self.text = text;
    }

    /// Adds the certificates at the front of `text` that are written as OpenSSL writes them.
    /// Returns where the first one starts that is not, or is not complete.
    fn add_plain(&mut self, text: &[u8]) -> usize {
        let (mut base64, mut der) = (Vec::new(), Vec::new());
        let mut rest = text;
        while let Some(after) = self.next_plain(rest, &mut base64, &mut der) {
            rest = after;
        }
        text.len() - rest.len()
    }

    /// Reads a certificate, or a line that is outside of one, and returns what follows it.
    fn next_plain<'t>(
        &mut self,
        text: &'t [u8],
        base64: &mut Vec<u8>,
        der: &mut Vec<u8>,
    ) -> Option<&'t [u8]> {
        let Some(mut body) = text.strip_prefix(BEGIN) else {
            let end = text.iter().position(|b| matches!(b, b'\n' | b'\r'))?;
            return (!text.starts_with(b"-----BEGIN")).then(|| &text[end + 1..]);
        };
        base64.clear();
        let after = loop {
            if let Some(after) = body.strip_prefix(END) {
                break after;
            }
            let line = match body.split_first_chunk::<LINE>() {
                Some((line, [b'\n', ..])) if !has_line_break(line) => line,
                _ => &body[..body.iter().position(|b| *b == b'\n')?],
            };
            base64.extend_from_slice(line);
            body = &body[line.len() + 1..];
        };
        der.resize(base64.len().div_ceil(4) * 3, 0);
        let length = self.decoder.decode_slice(&*base64, der).ok()?;
        self.add(&der[..length]);
        Some(after)
    }

    fn add(&mut self, der: &[u8]) {
        let (added, _) = (self.store).add_parsable_certificates([CertificateDer::from(der)]);
        if added == 0 {
            return;
        }
        let Some((new, others)) = self.store.roots.split_last() else {
            return;
        };
        let name = self.hasher.hash_one(&new.subject);
        if let Some(first) = self.names.iter().position(|other| *other == name) {
            // A folder holds the certificates of the file again.
            if others[first] == *new {
                self.store.roots.pop();
                return;
            }
            self.share_a_name = true;
        }
        self.names.push(name);
        if let Some(new) = self.store.roots.last_mut()
            && let Some(known) = known(new)
        {
            *new = known;
        }
    }
}

// `KNOWN` has the bytes of the roots Mozilla trusts, and `KNOWN_LENGTHS` how many of them each root's
// name, key and name constraints take.
include!(concat!(env!("OUT_DIR"), "/known_roots.rs"));

/// The same root in the bytes of the program, which all threads share. It says nothing about trust.
fn known(root: &TrustAnchor<'_>) -> Option<TrustAnchor<'static>> {
    let mut rest = &KNOWN[..];
    let mut next = |length: u16| {
        let (part, after) = rest.split_at(length.into());
        rest = after;
        Der::from_slice(part)
    };
    let mut roots = (KNOWN_LENGTHS.iter()).map(|&[name, key, constraints]| TrustAnchor {
        subject: next(name),
        subject_public_key_info: next(key),
        name_constraints: (constraints > 0).then(|| next(constraints)),
    });
    roots.find(|known| known == root)
}

/// Looks at every byte, which the compiler turns into 4 steps.
fn has_line_break(line: &[u8; LINE]) -> bool {
    line.iter().fold(false, |found, b| found | (*b == b'\n'))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::crypto::ring;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, Der, ServerName, TrustAnchor, UnixTime};
    use rustls::{AlertDescription, Error, RootCertStore};
    use rustls_native_certs::{load_certs_from_paths, load_native_certs};
    use webpki_roots::TLS_SERVER_ROOTS;

    use super::{
        KNOWN, KNOWN_LENGTHS, LINE, ROOTS_READ_BYTES, Roots, Verifier, known, read, system_roots,
    };
    use crate::tools::test_support::Scratch;

    /// Root certificates that OpenSSL made, each after a line with its name. One has name
    /// constraints, one is of version 1 and one has a long name.
    const CERTIFICATES: &str = include_str!("roots/certificates.pem");

    fn pem(name: &str) -> &'static str {
        let (_, rest) = CERTIFICATES.split_once(&format!("# {name}\n")).expect(name);
        rest.split("# ").next().unwrap()
    }

    /// Checks that `ours` holds each root of `certificates` once and no other.
    fn assert_same(ours: &RootCertStore, certificates: Vec<CertificateDer<'_>>) {
        let mut theirs = RootCertStore::empty();
        theirs.add_parsable_certificates(certificates);
        let set = |store: &RootCertStore| store.roots.iter().cloned().collect::<HashSet<_>>();
        assert_eq!(set(ours), set(&theirs));
        assert_eq!(ours.len(), set(ours).len());
    }

    fn assert_reads_as_the_library(file: Option<&Path>, dir: Option<&Path>) -> usize {
        let dirs: Vec<PathBuf> = dir.map(Path::to_owned).into_iter().collect();
        let ours = read(file, &dirs).store;
        assert_same(&ours, load_certs_from_paths(file, dir).certs);
        ours.len()
    }

    #[test]
    fn the_roots_of_this_machine_are_those_of_rustls_native_certs() {
        // `None` for a machine without roots, or with 2 of the same name.
        if let Some(ours) = system_roots() {
            assert_same(&ours, load_native_certs().certs);
        }
    }

    /// The certificate is its own root, so only its purpose is wrong.
    #[test]
    fn a_certificate_that_is_not_for_servers_is_refused_as_by_the_platform_verifier() {
        let pem = include_bytes!("roots/client_only.pem");
        let certificate = CertificateDer::from_pem_slice(pem).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let provider = Arc::new(ring::default_provider());
        let ours = Verifier::new(roots, provider.clone()).unwrap();
        let theirs = rustls_platform_verifier::Verifier::new_with_extra_roots(
            [certificate.clone()],
            provider,
        );
        let refusal = |verifier: &dyn ServerCertVerifier| {
            let host = ServerName::try_from("localhost").unwrap();
            let refused =
                verifier.verify_server_cert(&certificate, &[], &host, &[], UnixTime::now());
            let refused = refused.unwrap_err();
            let words = refused.to_string();
            let Error::InvalidCertificate(why) = refused else {
                panic!("{words}");
            };
            (words, AlertDescription::from(why))
        };
        let refused = refusal(&ours);
        assert_eq!(refused, refusal(&theirs.unwrap()));
        assert!(refused.0.contains("EkuError"), "{}", refused.0);
    }

    #[test]
    fn a_file_in_any_form_gives_what_rustls_reads_in_it() {
        let scratch = Scratch::new();
        let path = scratch.0.join("bundle.pem");
        let (a, v1, long) = (pem("root-a"), pem("root-v1"), pem("root-long"));
        let key = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        let cut = &long[..long.len() / 2];
        for (text, roots) in [
            (CERTIFICATES.to_owned(), 5),
            (a.repeat(3), 1),
            (a.trim_end().to_owned(), 1),
            (CERTIFICATES.replace('\n', "\r\n"), 5),
            (CERTIFICATES.replace('\n', " \n"), 5),
            (a.replace("CERTIFICATE", "TRUSTED CERTIFICATE") + v1, 1),
            (format!("{key}{a}{key}{v1}"), 2),
            (format!("{a}{cut}"), 1),
            // The second one goes on until the end of the third one.
            (format!("{a}{cut}{v1}"), 1),
            (format!("{a}{cut}\n{v1}"), 1),
            (format!("{a}{cut}\n-----END CERTIFICATE-----\n{v1}"), 2),
            (a.replacen("MII", "M!I", 1) + v1, 1),
            (format!("not at the start of a line {a}{v1}"), 1),
            // The end of a last line of 36 characters is 64 bytes before the end of this comment.
            (
                a.replace("CERTIFICATE-----\n", "CERTIFICATE-----\n#\n") + v1,
                1,
            ),
            // More than the buffer, in lines, in 1 line and in a certificate.
            (
                format!("{}{a}", "a comment\n".repeat(ROOTS_READ_BYTES / 5)),
                1,
            ),
            (format!("{}\n{a}", "x".repeat(2 * ROOTS_READ_BYTES)), 1),
            (
                format!(
                    "-----BEGIN CERTIFICATE-----\n{}{a}{v1}",
                    "AAAA\n".repeat(ROOTS_READ_BYTES)
                ),
                1,
            ),
            (String::new(), 0),
        ] {
            fs::write(&path, &text).unwrap();
            let read = assert_reads_as_the_library(Some(&path), None);
            assert_eq!(read, roots, "{}", &text[..text.len().min(3000)]);
        }
        assert_eq!(
            assert_reads_as_the_library(Some(&scratch.0.join("gone")), None),
            0
        );
    }

    #[test]
    fn roots_that_share_a_name_are_left_to_the_platform_verifier() {
        let scratch = Scratch::new();
        let path = scratch.0.join("bundle.pem");
        for (names, ours) in [
            (&["root-a", "root-v1", "root-a"][..], true),
            (&["root-a", "root-v1", "root-a2"], false),
            (&[], false),
        ] {
            fs::write(
                &path,
                names.iter().map(|name| pem(name)).collect::<String>(),
            )
            .unwrap();
            let store = read(Some(&path), &[]).into_store();
            assert_eq!(store.is_some(), ours, "{names:?}");
        }
    }

    #[test]
    fn the_program_has_the_bytes_of_each_root_mozilla_trusts() {
        assert_eq!(KNOWN_LENGTHS.len(), TLS_SERVER_ROOTS.len());
        for root in TLS_SERVER_ROOTS {
            let known = known(root).expect("it is one of them");
            assert!(&known == root && is_in_the_program(&known));
        }
    }

    #[test]
    fn a_root_that_differs_in_any_part_is_not_known() {
        let change = |part: &[u8]| {
            let mut part = part.to_vec();
            *part.last_mut().unwrap() ^= 1;
            Der::from(part)
        };
        for root in TLS_SERVER_ROOTS {
            let (mut name, mut key, mut constraints) = (root.clone(), root.clone(), root.clone());
            name.subject = change(&root.subject);
            key.subject_public_key_info = change(&root.subject_public_key_info);
            constraints.name_constraints = match &root.name_constraints {
                Some(_) => None,
                None => Some(Der::from_slice(&[])),
            };
            for root in [name, key, constraints] {
                assert_eq!(known(&root), None);
            }
        }
    }

    /// `KNOWN` has the bytes of this root. What is trusted still is what the file says.
    #[test]
    fn a_root_the_program_has_is_trusted_only_as_the_file_has_it() {
        let scratch = Scratch::new();
        let path = scratch.0.join("bundle.pem");
        let x2 = include_str!("roots/isrg-root-x2.pem");
        let der = CertificateDer::from_pem_slice(x2.as_bytes()).unwrap();
        let mut trusted = RootCertStore::empty();
        trusted.add(der.clone()).unwrap();
        let changed = |part: &[u8]| {
            let start = der.windows(part.len()).rposition(|bytes| bytes == part);
            let mut der = der.to_vec();
            der[start.unwrap() + part.len() - 1] ^= 1;
            let body = STANDARD.encode(der);
            let lines: Vec<_> = body.as_bytes().chunks(LINE).collect();
            let lines = String::from_utf8(lines.join(&b'\n')).unwrap();
            format!("-----BEGIN CERTIFICATE-----\n{lines}\n-----END CERTIFICATE-----\n")
        };
        let other_key = changed(&trusted.roots[0].subject_public_key_info);
        let other_name = changed(&trusted.roots[0].subject);
        let broken = x2.replacen("MII", "M!I", 1);
        for (text, roots, shared) in [
            (x2.to_owned(), 1, 1),
            (x2.replace('\n', "\r\n"), 1, 1),
            (format!("{x2}{}{x2}", pem("root-a")), 2, 1),
            (other_key.clone(), 1, 0),
            (other_name.clone(), 1, 0),
            (format!("{x2}{other_key}{other_name}"), 3, 1),
            (format!("{broken}{}", pem("root-a")), 1, 0),
            (x2[..x2.len() / 2].to_owned(), 0, 0),
        ] {
            fs::write(&path, &text).unwrap();
            assert_eq!(assert_reads_as_the_library(Some(&path), None), roots);
            let ours = read(Some(&path), &[]).store.roots;
            let in_the_program = ours.iter().filter(|root| is_in_the_program(root)).count();
            assert_eq!(in_the_program, shared, "{text}");
        }
    }

    fn is_in_the_program(root: &TrustAnchor<'_>) -> bool {
        KNOWN.as_ptr_range().contains(&root.subject.as_ptr())
            && KNOWN
                .as_ptr_range()
                .contains(&root.subject_public_key_info.as_ptr())
    }

    #[test]
    fn a_certificate_can_be_cut_by_the_buffer_anywhere() {
        let text = CERTIFICATES.as_bytes();
        for end in 0..=text.len() {
            let mut roots = Roots::default();
            let done = roots.add_plain(&text[..end]);
            roots.add_plain(&text[done..]);
            assert_eq!(roots.store.len(), 5, "cut at {end}");
        }
    }

    #[test]
    fn a_folder_gives_each_root_of_its_files_once() {
        let scratch = Scratch::new();
        let (bundle, folder) = (scratch.0.join("bundle.pem"), scratch.0.join("certs"));
        fs::create_dir_all(folder.join("folder.pem")).unwrap();
        fs::write(&bundle, pem("root-a")).unwrap();
        for name in ["root-a", "root-v1", "root-names"] {
            fs::write(folder.join(name), pem(name)).unwrap();
        }
        fs::write(folder.join("folder.pem/inner.pem"), pem("root-long")).unwrap();
        fs::write(folder.join("notes.txt"), "no certificate").unwrap();
        symlink("root-v1", folder.join("0a1b2c3d.0")).unwrap();
        symlink("gone", folder.join("4e5f6a7b.0")).unwrap();
        symlink(&bundle, folder.join("bundle.pem")).unwrap();
        assert_eq!(assert_reads_as_the_library(Some(&bundle), Some(&folder)), 3);
        assert_eq!(assert_reads_as_the_library(None, Some(&folder)), 3);
    }
}
