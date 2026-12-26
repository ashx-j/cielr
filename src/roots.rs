//! The certificates cielR trusts, which are the system's: those in every file that
//! `rustls-native-certs` would read, decoded faster.
//!
//! `trust` reads the system's bundle. Most systems also have a folder with the same roots in a file
//! each, which takes most of the time and rarely adds one. So the handshake with a server that the
//! bundle refuses, for whatever reason, fails, and `http` then has the bundle and the folder read and
//! connects once more. From then on both decide together. Without a usable bundle, or a folder,
//! `trust` reads all there is.

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::PAD;
use base64::engine::simd::Simd;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, Der, ServerName, TrustAnchor, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, OtherError, RootCertStore, SignatureScheme};

use crate::limits::ROOTS_READ_BYTES;
use crate::tls::Trust;
use crate::tls::rest::{All, Rest};

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----\n";
const END: &[u8] = b"-----END CERTIFICATE-----\n";
/// The characters in each line of a certificate but the last.
const LINE: usize = 64;

/// Checks a server's certificate against the system's roots.
pub fn trust(provider: &Arc<CryptoProvider>) -> Result<Trust, rustls::Error> {
    trust_in(Places::of_the_system(), provider)
}

fn trust_in(places: Places, provider: &Arc<CryptoProvider>) -> Result<Trust, rustls::Error> {
    if !places.dirs.is_empty()
        && let Some(bundle) = read(places.file.as_deref(), &[]).into_store()
        && let Some(roots) = trusting(bundle, provider.clone())
    {
        let of_all = provider.clone();
        let rest = Rest::new(move || all_of(&places, &of_all).ok());
        let verifier = Verifier {
            roots,
            rest: Some(rest.clone()),
        };
        return Ok(Trust {
            verifier: Arc::new(verifier),
            rest: Some(rest),
        });
    }
    Ok(Trust {
        verifier: all_of(&places, provider)?.verifier,
        rest: None,
    })
}

/// Reads every root of `places`. The platform verifier has to decide, and reads the system's again,
/// when there is none or 2 have the same name, because their order can matter.
fn all_of(places: &Places, provider: &Arc<CryptoProvider>) -> Result<All, rustls::Error> {
    let roots = places.read();
    let failed = roots.failed;
    let store = roots.into_store();
    let verifier: Arc<dyn ServerCertVerifier> =
        match store.and_then(|store| trusting(store, provider.clone())) {
            Some(roots) => Arc::new(Verifier { roots, rest: None }),
            None => Arc::new(rustls_platform_verifier::Verifier::new(provider.clone())?),
        };
    Ok(All { verifier, failed })
}

/// Checks as rustls does and answers as `rustls_platform_verifier::Verifier` does, which names a
/// certificate that is not for servers in its own words and with another alert.
#[derive(Debug)]
struct Verifier {
    roots: Arc<WebPkiServerVerifier>,
    /// Decides about a server that `roots` refuse, once it was read.
    rest: Option<Arc<Rest>>,
}

fn trusting(
    roots: RootCertStore,
    provider: Arc<CryptoProvider>,
) -> Option<Arc<WebPkiServerVerifier>> {
    let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider);
    verifier.build().ok()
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

        let checked = (self.roots).verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        let refused = match checked {
            Err(rustls::Error::InvalidCertificate(
                InvalidPurpose | InvalidPurposeContext { .. },
            )) => Other(OtherError(Arc::new(EkuError))).into(),
            Err(refused) => refused,
            trusted => return trusted,
        };
        match self.rest.as_ref().and_then(|rest| rest.verifier()) {
            Some(all) => {
                all.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            }
            None => Err(refused),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        (self.roots).verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        (self.roots).verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.roots.supported_verify_schemes()
    }
}

/// Where the system keeps its roots.
#[derive(Debug)]
struct Places {
    file: Option<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Places {
    /// The file and the folders that `SSL_CERT_FILE` and `SSL_CERT_DIR` name, or those where Linux
    /// distributions keep them.
    fn of_the_system() -> Places {
        let file = env::var_os("SSL_CERT_FILE").map(PathBuf::from);
        let dirs = env::var_os("SSL_CERT_DIR").unwrap_or_default();
        let dirs: Vec<PathBuf> = env::split_paths(&dirs)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        if file.is_some() || !dirs.is_empty() {
            return Places { file, dirs };
        }
        let found = openssl_probe::probe();
        Places {
            file: found.cert_file,
            dirs: found.cert_dir,
        }
    }

    fn read(&self) -> Roots {
        read(self.file.as_deref(), &self.dirs)
    }
}

/// Skips what cannot be read or parsed. Only what is there and cannot be read counts as failed.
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
    for dir in dirs {
        let Some(entries) = roots.noted(fs::read_dir(dir)) else {
            continue;
        };
        for entry in entries {
            let Some(path) = roots.noted(entry).map(|entry| entry.path()) else {
                continue;
            };
            if let Some(metadata) = roots.noted(fs::metadata(&path))
                && metadata.is_file()
                && seen.insert((metadata.dev(), metadata.ino()))
            {
                roots.add_file(&path);
            }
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
    /// Something that is there could not be read.
    failed: bool,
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
            failed: false,
            decoder: Simd::standard(PAD),
            text: vec![0; ROOTS_READ_BYTES],
        }
    }
}

impl Roots {
    /// `None` when there is no root, or 2 of the same name.
    fn into_store(self) -> Option<RootCertStore> {
        (!self.share_a_name && !self.store.is_empty()).then_some(self.store)
    }

    /// What was read, if it could be.
    fn noted<T>(&mut self, read: io::Result<T>) -> Option<T> {
        read.inspect_err(|error| self.failed |= error.kind() != ErrorKind::NotFound)
            .ok()
    }

    fn add_file(&mut self, path: &Path) {
        let Some(mut file) = self.noted(File::open(path)) else {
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
        for certificate in CertificateDer::pem_reader_iter(rest) {
            match certificate {
                Ok(certificate) => self.add(&certificate),
                Err(pem::Error::Io(_)) => self.failed = true,
                Err(_) => {}
            }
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
    use std::time::Duration;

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
        KNOWN, KNOWN_LENGTHS, LINE, Places, ROOTS_READ_BYTES, Roots, Verifier, known, read, trust,
        trust_in, trusting,
    };
    use crate::model::testkit::{run, with_own_roots};
    use crate::tls::Trust;
    use crate::tools::test_support::Scratch;

    /// Root certificates that OpenSSL made, each after a line with its name. One has name
    /// constraints, one is of version 1 and one has a long name.
    const CERTIFICATES: &str = include_str!("roots/certificates.pem");

    /// Roots, a certificate `middle` between 2 others, and servers' certificates for `model.test`,
    /// each after a line with its name. The roots `bundle` and `twin` have the same name. Those of
    /// the servers are valid for 30 days from shortly before `ISSUED` on.
    const CHAINS: &str = include_str!("roots/chains.pem");
    const ISSUED: Duration = Duration::from_secs(1_798_250_000);

    fn pem(name: &str) -> &'static str {
        let line = format!("# {name}\n");
        let found = [CERTIFICATES, CHAINS]
            .iter()
            .find_map(|text| text.split_once(&line));
        found.expect(name).1.split("# ").next().unwrap()
    }

    /// `der` as OpenSSL writes it.
    fn in_lines(der: &[u8]) -> String {
        let body = STANDARD.encode(der);
        let lines: Vec<_> = body.as_bytes().chunks(LINE).collect();
        let lines = String::from_utf8(lines.join(&b'\n')).unwrap();
        format!("-----BEGIN CERTIFICATE-----\n{lines}\n-----END CERTIFICATE-----\n")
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
        if let Some(ours) = Places::of_the_system().read().into_store() {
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
        let ours = Verifier {
            roots: trusting(roots, provider.clone()).unwrap(),
            rest: None,
        };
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

    /// What a server gets that shows `chain` at `now`.
    fn answer(
        verifier: &dyn ServerCertVerifier,
        chain: &[&str],
        host: &str,
        now: Duration,
    ) -> Result<(), String> {
        let chain: Vec<_> = (chain.iter())
            .map(|name| CertificateDer::from_pem_slice(pem(name).as_bytes()).unwrap())
            .collect();
        let host = ServerName::try_from(host.to_owned()).unwrap();
        let now = UnixTime::since_unix_epoch(now);
        let checked = verifier.verify_server_cert(&chain[0], &chain[1..], &host, &[], now);
        checked.map(drop).map_err(|refused| refused.to_string())
    }

    /// Like `answer`, after a second connection if the first one is refused before all was read.
    fn answer_in_the_end(
        trust: &Trust,
        chain: &[&str],
        host: &str,
        now: Duration,
    ) -> Result<(), String> {
        let first = answer(&*trust.verifier, chain, host, now);
        let Some(rest) = trust.rest.as_ref().filter(|rest| rest.is_due()) else {
            return first;
        };
        first.or_else(|_| {
            run(LIMIT, rest.read());
            assert!(!rest.is_due());
            answer(&*trust.verifier, chain, host, now)
        })
    }

    const LIMIT: Duration = Duration::from_secs(20);

    #[test]
    fn a_folder_that_is_read_late_changes_no_answer() {
        let name = "roots::tests::a_folder_that_is_read_late_changes_no_answer";
        let Some(home) = with_own_roots(name) else {
            return;
        };
        let (file, folder) = (home.join("bundle.pem"), home.join("certs"));
        for name in ["folder", "twin"] {
            fs::write(folder.join(name), pem(name)).unwrap();
        }
        let provider = Arc::new(ring::default_provider());
        let expired = ISSUED + Duration::from_secs(60 * 24 * 3600);
        let bundle = pem("bundle");
        let broken = bundle.replacen("MII", "M!I", 1);
        let by_middle = &["by-middle", "middle"][..];
        for (text, in_file) in [
            (Some(bundle.to_owned()), true),
            (Some(format!("{bundle}{}", pem("root-a"))), true),
            // The second root is cut off.
            (Some(format!("{bundle}{}", &pem("folder")[..200])), true),
            (Some(broken), false),
            (Some(String::new()), false),
            (None, false),
        ] {
            let _ = fs::remove_file(&file);
            if let Some(text) = &text {
                fs::write(&file, text).unwrap();
            }
            for (chain, host, now, trusted, from_file) in [
                (&["by-bundle"][..], "model.test", ISSUED, in_file, true),
                (&["by-bundle"], "other.test", ISSUED, false, false),
                (&["by-bundle"], "model.test", expired, false, false),
                (by_middle, "model.test", ISSUED, true, false),
                (by_middle, "other.test", ISSUED, false, false),
                (by_middle, "model.test", expired, false, false),
                (&["by-middle"], "model.test", ISSUED, false, false),
                (
                    &["for-clients", "middle"],
                    "model.test",
                    ISSUED,
                    false,
                    false,
                ),
                // The bundle has a root with the name of this one's.
                (&["by-twin"], "model.test", ISSUED, true, false),
                (&["by-stranger"], "model.test", ISSUED, false, false),
            ] {
                let usual = rustls_platform_verifier::Verifier::new(provider.clone()).unwrap();
                let ours = trust(&provider).unwrap();
                let case = format!("{chain:?} as {host} with {text:?}");
                assert_eq!(ours.rest.is_some(), in_file, "{case}");
                let answered = answer_in_the_end(&ours, chain, host, now);
                assert_eq!(answered, answer(&usual, chain, host, now), "{case}");
                assert_eq!(answered.is_ok(), trusted, "{case}: {answered:?}");
                let is_due = ours.rest.as_ref().is_some_and(|rest| rest.is_due());
                assert_eq!(is_due, in_file && from_file, "{case}");
                // The answer stays, and so does what the bundle trusts.
                let again = answer(&*ours.verifier, chain, host, now);
                assert_eq!(answered, again, "{case}");
                let by_bundle = answer(&*ours.verifier, &["by-bundle"], "model.test", ISSUED);
                assert_eq!(by_bundle.is_ok(), in_file, "{case}");
            }
        }
    }

    /// rustls tries 100 roots of a name and gives up, so their order decides.
    #[test]
    fn many_roots_of_1_name_are_tried_in_the_order_of_the_platform_verifier() {
        let name =
            "roots::tests::many_roots_of_1_name_are_tried_in_the_order_of_the_platform_verifier";
        let Some(home) = with_own_roots(name) else {
            return;
        };
        fs::write(home.join("bundle.pem"), pem("bundle")).unwrap();
        fs::write(home.join("certs/twin"), pem("twin")).unwrap();
        let provider = Arc::new(ring::default_provider());
        let twin = CertificateDer::from_pem_slice(pem("twin").as_bytes()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(twin.clone()).unwrap();
        let key = &roots.roots[0].subject_public_key_info;
        let key = twin.windows(key.len()).rposition(|bytes| bytes == &**key);
        let last_of_key = key.unwrap() + roots.roots[0].subject_public_key_info.len() - 1;
        // The version and the head of the serial number come before it.
        let serial = twin.windows(5).position(|bytes| bytes == [2, 1, 2, 2, 20]);
        let serial = serial.unwrap() + 5;
        for (first_of_serial, trusted) in [(0x01, false), (0x7f, true)] {
            let others: String = (1..=120)
                .map(|other| {
                    let mut der = twin.to_vec();
                    (der[serial], der[serial + 1]) = (first_of_serial, other);
                    der[last_of_key] = der[last_of_key].wrapping_add(other);
                    in_lines(&der)
                })
                .collect();
            fs::write(home.join("certs/others"), others).unwrap();
            let usual = rustls_platform_verifier::Verifier::new(provider.clone()).unwrap();
            let ours = trust(&provider).unwrap();
            let answered = answer_in_the_end(&ours, &["by-twin"], "model.test", ISSUED);
            assert_eq!(answered, answer(&usual, &["by-twin"], "model.test", ISSUED));
            assert_eq!(answered.is_ok(), trusted, "{answered:?}");
        }
    }

    #[test]
    fn a_running_process_keeps_what_the_bundle_said_at_its_start() {
        let scratch = Scratch::new();
        let (file, folder) = (scratch.0.join("bundle.pem"), scratch.0.join("certs"));
        fs::create_dir(&folder).unwrap();
        fs::write(&file, pem("bundle")).unwrap();
        fs::write(folder.join("folder"), pem("folder")).unwrap();
        let provider = Arc::new(ring::default_provider());
        let places = Places {
            file: Some(file.clone()),
            dirs: vec![folder],
        };
        let ours = trust_in(places, &provider).unwrap();
        fs::remove_file(&file).unwrap();
        for chain in [&["by-middle", "middle"][..], &["by-bundle"]] {
            let answered = answer_in_the_end(&ours, chain, "model.test", ISSUED);
            assert_eq!(answered, Ok(()));
        }
    }

    #[test]
    fn only_what_is_there_and_cannot_be_read_counts_as_failed() {
        let scratch = Scratch::new();
        let (gone, folder) = (scratch.0.join("gone"), scratch.0.join("certs"));
        fs::create_dir(&folder).unwrap();
        symlink("gone", folder.join("4e5f6a7b.0")).unwrap();
        fs::write(folder.join("notes.txt"), "no certificate").unwrap();
        assert!(!read(Some(&gone), &[gone.clone(), folder.clone()]).failed);
        // A folder opens as a file and gives no bytes, and a file is no folder.
        assert!(read(Some(&folder), &[]).failed);
        assert!(read(None, &[folder.join("notes.txt")]).failed);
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
            in_lines(&der)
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
