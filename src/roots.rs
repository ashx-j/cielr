//! The certificates cielR trusts, which are the system's. `client_config` reads every file that
//! `rustls-native-certs` would read for reqwest, at the same moment, and decodes them faster.

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::PAD;
use base64::engine::simd::Simd;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};

const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----\n";
const END: &[u8] = b"-----END CERTIFICATE-----\n";
/// The characters in each line of a certificate but the last.
const LINE: usize = 64;

/// How much of a file is read at once, a few certificates.
const TEXT: usize = 32 * 1024;

/// The TLS settings reqwest makes when it is given none. `None` when the system has no
/// certificates, which reqwest finds out again and reports.
pub fn client_config() -> Option<ClientConfig> {
    let roots = system_roots();
    if roots.is_empty() {
        return None;
    }
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(config)
}

/// The certificates of the file and the folders that `SSL_CERT_FILE` and `SSL_CERT_DIR` name, or
/// of those where Linux distributions keep them.
fn system_roots() -> RootCertStore {
    let file = env::var_os("SSL_CERT_FILE").map(PathBuf::from);
    let dirs = env::var_os("SSL_CERT_DIR").unwrap_or_default();
    let dirs: Vec<PathBuf> = env::split_paths(&dirs)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    if file.is_some() || !dirs.is_empty() {
        return read(file.as_deref(), &dirs);
    }
    let found = openssl_probe::probe();
    read(found.cert_file.as_deref(), &found.cert_dir)
}

/// Skips what cannot be read or parsed.
fn read(file: Option<&Path>, dirs: &[PathBuf]) -> RootCertStore {
    let mut roots = Roots {
        store: RootCertStore::empty(),
        decoder: Simd::standard(PAD),
        text: vec![0; TEXT],
    };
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
    roots.store
}

struct Roots {
    store: RootCertStore,
    decoder: Simd,
    /// What was read of a file and not decoded yet.
    text: Vec<u8>,
}

impl Roots {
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
        // A folder holds the certificates of the file again.
        if added > 0
            && let Some((new, others)) = self.store.roots.split_last()
            && others.contains(new)
        {
            self.store.roots.pop();
        }
    }
}

/// Looks at every byte, which the compiler turns into 4 steps.
fn has_line_break(line: &[u8; LINE]) -> bool {
    line.iter().fold(false, |found, b| found | (*b == b'\n'))
}
