//! Each test runs in a process of its own (`in_child`), because the system's roots are found
//! through the environment. `testdata/make.sh` made the certificates.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};

use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::ring;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection,
    SupportedProtocolVersion, version,
};

use super::system_roots::{Places, Search, SystemRoots};
use crate::tools::test_support::Scratch;

const PEMS: &str = include_str!("testdata/chains.pem");

/// The roots every folder of a test trusts. `root-new` is trusted only through `cross-new`,
/// and `root-fake` and `root-unknown` not at all.
const TRUSTED: [&str; 6] = [
    "root-a",
    "root-a2",
    "root-names",
    "root-v1",
    "root-old",
    "root-long",
];

/// After the certificates named `-expired` ended, and before any other does.
const NOW: u64 = 4_102_444_800;
const TOO_EARLY: u64 = 1_500_000_000;

fn pem(name: &str) -> &'static str {
    let (_, rest) = PEMS.split_once(&format!("# {name}\n")).expect(name);
    rest.split("# ").next().unwrap()
}

fn der(name: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem(name).as_bytes()).unwrap()
}

/// What `verifier` says about a chain, as text: `ok` or the error.
fn verdict(
    verifier: &dyn ServerCertVerifier,
    chain: &[CertificateDer<'_>],
    name: &str,
    now: u64,
) -> String {
    let now = UnixTime::since_unix_epoch(Duration::from_secs(now));
    let name = ServerName::try_from(name).unwrap();
    match verifier.verify_server_cert(&chain[0], &chain[1..], &name, &[], now) {
        Ok(_) => "ok".to_owned(),
        Err(error) => error.to_string(),
    }
}

/// Runs an ignored test of this file in a process with only `vars` about certificates.
fn in_child(test: &str, vars: &[(&str, &Path)]) {
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", "--ignored", &format!("tls::tests::{test}")])
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "with {vars:?}: {text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A bundle of `TRUSTED` with everything around them that a reader of bundles can trip over.
fn bundle(folder: &Path) -> PathBuf {
    let (a, unknown) = (pem("root-a"), pem("root-unknown"));
    let cut: Vec<_> = pem("root-fake").lines().take(4).collect();
    let text = [
        "# A comment - with a dash\n",
        "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
        a,
        &format!("{}\n-----END CERTIFICATE-----\n", cut.join("\n")),
        pem("root-v1"),
        pem("root-old"),
        // `Search::read` leaves the file to rustls's reader from here on.
        "not at the start of a line: -----BEGIN CERTIFICATE-----\n",
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        &pem("root-a2").replace('\n', "\r\n"),
        &unknown.replace("CERTIFICATE", "TRUSTED CERTIFICATE"),
        &unknown.replacen("BEGIN CERTIFICATE-----", "BEGIN CERTIFICATE----", 1),
        &pem("root-names").replace('\n', " \n"),
        a,
        pem("root-long"),
        "-----BEGIN CERTIFICATE-----\nAAAA",
    ]
    .concat();
    let path = folder.join("bundle.pem");
    fs::write(&path, text).unwrap();
    path
}

/// 2 folders with `TRUSTED` between them, a root under several names, and other entries.
fn folders(scratch: &Path) -> PathBuf {
    let (one, two) = (scratch.join("one"), scratch.join("two"));
    fs::create_dir_all(one.join("folder.pem")).unwrap();
    fs::create_dir_all(&two).unwrap();
    for (n, name) in TRUSTED.into_iter().enumerate() {
        let folder = if n % 2 == 0 { &one } else { &two };
        fs::write(folder.join(format!("{name}.pem")), pem(name)).unwrap();
    }
    fs::write(one.join("folder.pem/unknown.pem"), pem("root-unknown")).unwrap();
    fs::write(one.join("notes.txt"), "not a certificate").unwrap();
    symlink("root-a.pem", one.join("0a1b2c3d.0")).unwrap();
    symlink(one.join("root-a.pem"), two.join("0a1b2c3d.0")).unwrap();
    symlink("gone.pem", two.join("4e5f6a7b.0")).unwrap();
    PathBuf::from(format!("{}::{}", one.display(), two.display()))
}

#[test]
fn the_verdicts_are_those_of_a_verifier_with_all_roots() {
    let scratch = Scratch::new();
    in_child("many_chains", &[("SSL_CERT_FILE", &bundle(&scratch.0))]);
    in_child("many_chains", &[("SSL_CERT_DIR", &folders(&scratch.0))]);
}

#[test]
fn the_roots_are_those_rustls_native_certs_finds() {
    let scratch = Scratch::new();
    let (file, folders) = (bundle(&scratch.0), folders(&scratch.0));
    let gone = scratch.path("gone.pem");
    let nowhere = Path::new(":");
    for vars in [
        &[][..],
        &[("SSL_CERT_DIR", nowhere)],
        &[("SSL_CERT_FILE", &gone)],
        &[("SSL_CERT_FILE", &file)],
        &[("SSL_CERT_FILE", &file), ("SSL_CERT_DIR", nowhere)],
        &[("SSL_CERT_FILE", &file), ("SSL_CERT_DIR", &scratch.0)],
        &[("SSL_CERT_FILE", &gone), ("SSL_CERT_DIR", &folders)],
    ] {
        in_child("same_roots", vars);
    }
}

#[test]
fn chains_are_accepted_and_refused_for_the_right_reason() {
    let scratch = Scratch::new();
    in_child("reasons", &[("SSL_CERT_FILE", &bundle(&scratch.0))]);
    in_child("reasons", &[("SSL_CERT_DIR", &folders(&scratch.0))]);
}

#[test]
fn a_system_without_roots_says_so() {
    let scratch = Scratch::new();
    let (gone, empty) = (scratch.0.join("gone.pem"), scratch.0.join("empty.pem"));
    fs::write(
        &empty,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    in_child("no_roots", &[("SSL_CERT_FILE", &gone)]);
    in_child("no_roots", &[("SSL_CERT_FILE", &empty)]);
    in_child("no_roots", &[("SSL_CERT_DIR", &gone)]);
}

#[test]
fn a_handshake_needs_the_key_of_the_certificate() {
    let scratch = Scratch::new();
    in_child("handshakes", &[("SSL_CERT_FILE", &bundle(&scratch.0))]);
}

#[test]
#[ignore = "in_child runs it"]
fn many_chains() {
    let provider = Arc::new(ring::default_provider());
    let new = SystemRoots::new(&provider);
    let old = rustls_platform_verifier::Verifier::new(provider).unwrap();
    let all: Vec<_> = PEMS
        .lines()
        .filter_map(|line| line.strip_prefix("# "))
        .map(|name| (name, der(name)))
        .chain([("garbage", CertificateDer::from_slice(b"\x30\x03garbage"))])
        .collect();
    let (leaves, others): (Vec<_>, Vec<_>) =
        all.iter().partition(|(name, _)| name.starts_with("leaf"));
    let mut accepted = 0;
    let mut check = |chain: &[&(&str, CertificateDer<'_>)]| {
        let ders: Vec<_> = chain.iter().map(|(_, der)| der.clone()).collect();
        let names: Vec<_> = chain.iter().map(|(name, _)| name).collect();
        let cases = [
            ("good.test", NOW),
            ("127.0.0.1", NOW),
            ("good.test", TOO_EARLY),
        ];
        // A name and a time do not depend on the order of 3 certificates.
        let cases = if chain.len() == 3 {
            &cases[..1]
        } else {
            &cases
        };
        for &(name, now) in cases {
            let said = verdict(&new, &ders, name, now);
            let expected = verdict(&old, &ders, name, now);
            // The platform verifier replaces this one message with its own.
            if expected.contains("EkuError") {
                assert!(said.contains("extended key usage"), "{names:?}: {said}");
            } else {
                assert_eq!(said, expected, "{names:?} for {name} at {now}");
            }
            accepted += usize::from(said == "ok");
        }
    };
    for end in &all {
        check(&[end]);
    }
    for leaf in &leaves {
        for first in &others {
            check(&[leaf, first]);
            for second in &others {
                check(&[leaf, first, second]);
            }
        }
        check(&[&[*leaf][..], &others].concat());
    }
    assert!(accepted > 100, "only {accepted} chains were accepted");
}

#[test]
#[ignore = "in_child runs it"]
fn same_roots() {
    let anchors = |certs| {
        let mut store = RootCertStore::empty();
        store.add_parsable_certificates(certs);
        store.roots
    };
    let roots_of = |subjects: Vec<&[u8]>| {
        let mut search = Search::new(subjects);
        Places::of_system().each_file(|path| search.read(path));
        (search.any, anchors(search.found()))
    };
    let expected = anchors(rustls_native_certs::load_native_certs().certs);
    let subjects = expected.iter().map(|root| &*root.subject).collect();
    assert_eq!(roots_of(subjects), (!expected.is_empty(), expected.clone()));
    for wanted in expected.iter().step_by(8) {
        let same_name = expected
            .iter()
            .filter(|root| root.subject == wanted.subject);
        let (_, found) = roots_of(vec![&*wanted.subject]);
        assert_eq!(found, same_name.cloned().collect::<Vec<_>>());
    }
}

#[test]
#[ignore = "in_child runs it"]
fn reasons() {
    let verifier = SystemRoots::new(&ring::default_provider());
    let says = |chain: &[&str], name| {
        let chain: Vec<_> = chain.iter().map(|name| der(name)).collect();
        verdict(&verifier, &chain, name, NOW)
    };
    let good = |chain: &[&str], name| assert_eq!(says(chain, name), "ok", "{chain:?}");
    let bad = |chain: &[&str], name, why: &str| {
        let said = says(chain, name);
        assert!(said.contains(why), "{chain:?} for {name}: {said}");
    };

    good(&["leaf-a", "middle-a"], "good.test");
    good(&["leaf-a", "middle-a"], "127.0.0.1");
    good(&["leaf-a", "middle-a"], "::1");
    good(&["leaf-a", "middle-a", "root-a"], "good.test");
    good(
        &["leaf-a", "root-unknown", "middle-new", "middle-a"],
        "good.test",
    );
    good(&["leaf-a", "middle-expired", "middle-a"], "good.test");
    good(&["leaf-a2", "middle-a2"], "good.test");
    good(&["leaf-direct"], "good.test");
    good(&["leaf-v1"], "good.test");
    good(&["leaf-long"], "good.test");
    good(&["leaf-names", "middle-names"], "good.test");
    good(&["leaf-new", "middle-new", "cross-new"], "good.test");
    good(
        &["leaf-new", "middle-new", "root-new", "cross-new"],
        "good.test",
    );

    bad(&["leaf-a"], "good.test", "UnknownIssuer");
    bad(&["leaf-a", "middle-a"], "other.test", "not valid for name");
    bad(&["leaf-a", "middle-a"], "127.0.0.2", "not valid for name");
    bad(&["leaf-a", "middle-expired"], "good.test", "expired");
    bad(&["leaf-expired", "middle-a"], "good.test", "expired");
    bad(
        &["leaf-client", "middle-a"],
        "good.test",
        "extended key usage",
    );
    bad(&["leaf-ca", "middle-a"], "good.test", "CaUsedAsEndEntity");
    bad(
        &["leaf-not-ca", "middle-not-ca"],
        "good.test",
        "EndEntityUsedAsCa",
    );
    bad(
        &["leaf-bad-name", "middle-names"],
        "good.test",
        "NameConstraintViolation",
    );
    bad(
        &["leaf-new", "middle-new", "root-new"],
        "good.test",
        "UnknownIssuer",
    );
    bad(
        &["leaf-fake", "middle-fake", "root-fake"],
        "good.test",
        "BadSignature",
    );
    bad(
        &["leaf-unknown", "root-unknown"],
        "good.test",
        "UnknownIssuer",
    );
    bad(&["leaf-self"], "good.test", "UnknownIssuer");
    bad(&["root-a"], "good.test", "CaUsedAsEndEntity");
}

#[test]
#[ignore = "in_child runs it"]
fn no_roots() {
    let provider = Arc::new(ring::default_provider());
    let new = SystemRoots::new(&provider);
    let old = rustls_platform_verifier::Verifier::new(provider).unwrap_err();
    let chain = [der("leaf-a"), der("middle-a")];
    assert_eq!(verdict(&new, &chain, "good.test", NOW), old.to_string());
}

/// Shows the chain of `leaf-a` and signs with a key that need not be the certificate's.
#[derive(Debug)]
struct Server(Arc<CertifiedKey>);

impl ResolvesServerCert for Server {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

#[test]
#[ignore = "in_child runs it"]
fn handshakes() {
    let own_key = include_bytes!("testdata/leaf-key.der").to_vec();
    let algorithm = &::ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING;
    let random = ::ring::rand::SystemRandom::new();
    let other_key = ::ring::signature::EcdsaKeyPair::generate_pkcs8(algorithm, &random).unwrap();
    for version in [&version::TLS12, &version::TLS13] {
        handshake(&own_key, version).unwrap();
        let error = handshake(other_key.as_ref(), version).unwrap_err();
        assert!(error.to_string().contains("BadSignature"), "{error}");
    }
}

fn handshake(key: &[u8], version: &'static SupportedProtocolVersion) -> Result<(), rustls::Error> {
    let provider = Arc::new(ring::default_provider());
    let key = PrivateKeyDer::try_from(key).unwrap();
    let shown = CertifiedKey::new(
        vec![der("leaf-a"), der("middle-a")],
        provider
            .key_provider
            .load_private_key(key.clone_key())
            .unwrap(),
    );
    let server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Server(Arc::new(shown))));
    let client: ClientConfig = super::client_config();
    let name = ServerName::try_from("good.test").unwrap();
    let mut client = ClientConnection::new(Arc::new(client), name).unwrap();
    let mut server = ServerConnection::new(Arc::new(server)).unwrap();
    while client.is_handshaking() {
        let mut sent = Vec::new();
        client.write_tls(&mut sent).unwrap();
        server.read_tls(&mut &sent[..]).unwrap();
        server.process_new_packets().unwrap();
        let mut answered = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut answered).unwrap();
        }
        client.read_tls(&mut &answered[..]).unwrap();
        client.process_new_packets()?;
    }
    assert_eq!(client.protocol_version(), Some(version.version));
    Ok(())
}
