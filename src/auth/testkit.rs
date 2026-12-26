//! A fake OpenAI sign-in server and an ID token signer, for the tests of `auth/`.
//!
//! `FakeOAuth` serves discovery, keys, token and revocation on its own threads, so several
//! runtimes or processes can use it at once. Token answers follow a script, and a refresh
//! with no scripted answer gets fresh numbered tokens.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents};
use serde_json::{Value, json};

use super::chatgpt::Endpoints;

/// A fixed 2048-bit RSA key in PKCS#1 DER, made with `openssl genpkey`, that signs the fake
/// ID tokens.
const KEY: &[u8] = include_bytes!("testdata/id-token-key.der");

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Signs ID tokens with RS256 under key id `k1`.
pub struct Signer {
    key: RsaKeyPair,
}

impl Signer {
    pub fn new() -> Self {
        Self {
            key: RsaKeyPair::from_der(KEY).expect("the test key is PKCS#1 DER"),
        }
    }

    pub fn sign(&self, claims: &Value) -> String {
        let header = json!({"alg": "RS256", "kid": "k1", "typ": "JWT"});
        let signed = format!(
            "{}.{}",
            b64(&serde_json::to_vec(&header).unwrap()),
            b64(&serde_json::to_vec(claims).unwrap())
        );
        let mut signature = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signed.as_bytes(),
                &mut signature,
            )
            .expect("signing works");
        format!("{signed}.{}", b64(&signature))
    }

    pub fn jwks(&self) -> Value {
        let public = RsaPublicKeyComponents::<Vec<u8>>::from(self.key.public());
        json!({"keys": [
            {"kty": "RSA", "kid": "other", "use": "sig", "n": b64(&[1]), "e": b64(&[3])},
            {"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "n": b64(&public.n), "e": b64(&public.e)},
        ]})
    }
}

/// A form the server read.
pub type Form = HashMap<String, String>;

struct State {
    /// Answers for the token endpoint, in order: the `grant_type` each is for, status and
    /// JSON body.
    token_replies: VecDeque<(String, u16, Value)>,
    token_forms: Vec<Form>,
    /// Statuses for the revocation endpoint, in order, before the default 200.
    revoke_replies: VecDeque<u16>,
    revoke_forms: Vec<Form>,
    /// How long the token endpoint takes, so requests that would race overlap.
    token_delay: Duration,
    tokens_held: bool,
    refreshes: u32,
}

/// The fake server. It runs until the test process ends.
pub struct FakeOAuth {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    pub signer: Arc<Signer>,
}

impl FakeOAuth {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            token_replies: VecDeque::new(),
            token_forms: Vec::new(),
            revoke_replies: VecDeque::new(),
            revoke_forms: Vec::new(),
            token_delay: Duration::ZERO,
            tokens_held: false,
            refreshes: 0,
        }));
        let signer = Arc::new(Signer::new());
        let (serving, signing) = (state.clone(), signer.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (state, signer) = (serving.clone(), signing.clone());
                std::thread::spawn(move || serve(stream, addr, &state, &signer));
            }
        });
        Self {
            addr,
            state,
            signer,
        }
    }

    pub fn issuer(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn endpoints(&self) -> Endpoints {
        let base = self.issuer();
        Endpoints {
            authorize: format!("{base}/authorize"),
            token: format!("{base}/token"),
            discovery: format!("{base}/.well-known/openid-configuration"),
        }
    }

    /// The answer to the next token request of `grant` (`authorization_code` or
    /// `refresh_token`), before the generated ones.
    pub fn reply_token(&self, grant: &str, status: u16, body: Value) {
        self.lock()
            .token_replies
            .push_back((grant.to_owned(), status, body));
    }

    /// The status of the next revocation, before the default 200.
    pub fn reply_revoke(&self, status: u16) {
        self.lock().revoke_replies.push_back(status);
    }

    pub fn set_token_delay(&self, delay: Duration) {
        self.lock().token_delay = delay;
    }

    /// While held, a token request arrives but gets no answer.
    pub fn hold_tokens(&self, held: bool) {
        self.lock().tokens_held = held;
    }

    /// Every form posted to the token endpoint, in order.
    pub fn token_forms(&self) -> Vec<Form> {
        self.lock().token_forms.clone()
    }

    pub fn revoke_forms(&self) -> Vec<Form> {
        self.lock().revoke_forms.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no test panicked")
    }
}

fn serve(stream: TcpStream, addr: SocketAddr, state: &Mutex<State>, signer: &Signer) {
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let form: Form = form_urlencoded::parse(&body).into_owned().collect();
    let base = format!("http://{addr}");
    let (status, answer) = match (method, path) {
        ("GET", "/.well-known/openid-configuration") => (
            200,
            json!({"issuer": base, "jwks_uri": format!("{base}/jwks"), "revocation_endpoint": format!("{base}/revoke")}),
        ),
        ("GET", "/jwks") => (200, signer.jwks()),
        ("POST", "/token") => {
            let delay = {
                let mut state = state.lock().unwrap();
                state.token_forms.push(form.clone());
                state.token_delay
            };
            std::thread::sleep(delay);
            while state.lock().unwrap().tokens_held {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut state = state.lock().unwrap();
            let grant = form.get("grant_type").cloned().unwrap_or_default();
            let scripted = state.token_replies.iter().position(|(g, ..)| *g == grant);
            match scripted.and_then(|at| state.token_replies.remove(at)) {
                Some((_, status, body)) => (status, body),
                None if grant == "refresh_token" => {
                    state.refreshes += 1;
                    let n = state.refreshes;
                    (
                        200,
                        json!({
                            "access_token": format!("access-{n}"),
                            "refresh_token": format!("refresh-{n}"),
                            "expires_in": 3600,
                            "scope": "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                        }),
                    )
                }
                None => (400, json!({"error": "unscripted"})),
            }
        }
        ("POST", "/revoke") => {
            let mut state = state.lock().unwrap();
            state.revoke_forms.push(form);
            (state.revoke_replies.pop_front().unwrap_or(200), Value::Null)
        }
        _ => (404, Value::Null),
    };
    let body = if answer.is_null() {
        String::new()
    } else {
        answer.to_string()
    };
    let head = format!(
        "HTTP/1.1 {status} Fake\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = &stream;
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

/// A cielR home folder of its own, removed when dropped.
pub struct TempHome(pub std::path::PathBuf);

impl TempHome {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cielr-auth-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
