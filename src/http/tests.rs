//! Requests to servers that speak raw bytes, each on a thread of its own.

use std::cell::Cell;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{
    HandshakeKind, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    SupportedProtocolVersion,
};

use super::proxy::Scheme;
use super::*;
use crate::model::responses::{self, Timing};
use crate::model::testkit::{FakeCredentials, run};

const LIMIT: Duration = Duration::from_secs(20);

/// Runs `server` with a listener on a port of its own.
fn serve<T: Send + 'static>(
    server: impl FnOnce(TcpListener) -> T + Send + 'static,
) -> (u16, JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (port, std::thread::spawn(move || server(listener)))
}

fn accept(listener: &TcpListener) -> TcpStream {
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    stream.set_nodelay(true).unwrap();
    stream
}

fn read_until(stream: &mut impl Read, end: &[u8]) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(end) {
        let mut byte = [0];
        assert_eq!(
            stream.read(&mut byte).unwrap(),
            1,
            "{:?}",
            String::from_utf8_lossy(&bytes)
        );
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).unwrap()
}

fn read_head(stream: &mut impl Read) -> String {
    read_until(stream, b"\r\n\r\n")
}

/// The sizes of a body's chunks, and what they hold.
fn read_chunks(stream: &mut impl Read) -> (Vec<usize>, Vec<u8>) {
    let (mut sizes, mut body) = (Vec::new(), Vec::new());
    loop {
        let size = usize::from_str_radix(read_until(stream, b"\r\n").trim_end(), 16).unwrap();
        let mut chunk = vec![0; size + 2];
        stream.read_exact(&mut chunk).unwrap();
        assert!(chunk.ends_with(b"\r\n"));
        if size == 0 {
            return (sizes, body);
        }
        sizes.push(size);
        body.extend_from_slice(&chunk[..size]);
    }
}

fn plain() -> Client {
    Client::with(None, Proxies::default())
}

fn url(text: impl AsRef<str>) -> Url {
    Url::parse(text.as_ref()).unwrap()
}

fn get(port: u16) -> Request {
    Request::new("GET", url(format!("http://127.0.0.1:{port}/")))
}

async fn body_of(answer: &mut Answer) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// Gets `answers`, each of which has the body "hello", and gives the ports they came from.
async fn hello(client: &Client, port: u16, answers: usize) {
    for _ in 0..answers {
        let mut answer = client.send(get(port), b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    }
}

/// A body of parts.
struct Parts(Vec<Vec<u8>>);

impl Body for Parts {
    type Error = Halted;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Halted> {
        let Some((last, parts)) = self.0.split_last() else {
            return Ok(());
        };
        for part in parts {
            upload.write(part).await?;
        }
        upload.write_last(last).await
    }
}

/// When a refused upload stops.
fn soon() -> Instant {
    Instant::now() + LIMIT / 2
}

fn numbers(length: usize) -> Vec<u8> {
    (0..length).map(|at| (at % 251) as u8).collect()
}

const OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";
const CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello";

#[test]
fn a_request_says_what_it_did_before() {
    let head = |request: &Request, proxy: Option<&Proxy>, length| {
        String::from_utf8(request.head(proxy, length)).unwrap()
    };
    let post = Request::new("POST", url("https://api.test/v1/responses?a=b"))
        .header("Authorization", "Bearer tok")
        .header("accept", "text/event-stream");
    let agent = format!("user-agent: cielr/{}\r\n", identity::VERSION);
    assert_eq!(
        head(&post, None, Length::Chunked),
        format!(
            "POST /v1/responses?a=b HTTP/1.1\r\nauthorization: Bearer tok\r\n\
             accept: text/event-stream\r\n{agent}host: api.test\r\n\
             transfer-encoding: chunked\r\n\r\n"
        )
    );

    let proxy = Proxy {
        scheme: Scheme::Http,
        host: "proxy".into(),
        port: 80,
        credentials: Some("Basic eA==".into()),
    };
    let ask = Request::new("HEAD", url("http://us:er@a.test:81/x"));
    assert_eq!(
        head(&ask, Some(&proxy), Length::NoBody),
        format!(
            "HEAD http://a.test:81/x HTTP/1.1\r\nauthorization: Basic dXM6ZXI=\r\naccept: */*\r\n\
             {agent}proxy-authorization: Basic eA==\r\nhost: a.test:81\r\n\r\n"
        )
    );
    // The proxy of an https address gets its credentials with `CONNECT`, and the server none.
    assert!(!head(&post, Some(&proxy), Length::NoBody).contains("proxy"));

    // The user's own headers replace the client's, but the length is always the body's.
    let own = Request::new("POST", url("http://us:er@a.test/"))
        .header("x-one", "1")
        .header("authorization", "Bearer mine")
        .header("host", "b.test")
        .header("authorization", "Bearer too")
        .header("user-agent", "mine")
        .header("content-length", "0")
        .header("transfer-encoding", "gzip");
    assert_eq!(
        head(&own, None, Length::Known(17)),
        "POST / HTTP/1.1\r\nauthorization: Bearer mine\r\nauthorization: Bearer too\r\n\
         x-one: 1\r\nhost: b.test\r\n\
         user-agent: mine\r\naccept: */*\r\ncontent-length: 17\r\n\r\n"
    );
}

#[test]
fn an_unusable_header_fails_before_any_connection() {
    let request = get(1).header("authorization", "a\r\nb: c");
    let sent = run(LIMIT, async { plain().send(request, b"").await.map(drop) });
    assert!(matches!(sent, Err(Error::Unusable(..))), "{sent:?}");
}

#[test]
fn a_host_that_nobody_filled_in_fails_before_any_connection() {
    let request = Request::new("GET", url("http://{host}/a"));
    let error = run(LIMIT, async { plain().send(request, b"").await.map(drop) }).unwrap_err();
    assert!(matches!(error, Error::Unusable(..)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "cannot send the request for url (http://{host}/a): Parsed Url is not a valid Uri"
    );
    assert_eq!(error.cause(), "Parsed Url is not a valid Uri");
}

#[test]
fn answers_arrive_whole_however_they_are_cut() {
    let interim = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nlink: x\r\n\r\n";
    let answers = [
        String::from_utf8(OK.to_vec()).unwrap(),
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n\
         2;x=y\r\nhe\r\n3\r\nllo\r\n0\r\na: b\r\n\r\n"
            .to_owned(),
        format!("{interim}HTTP/1.1 200\r\ncontent-length: 5\r\n\r\nhello"),
    ];
    let count = 2 * answers.len();
    let (port, server) = serve(move |listener| {
        let mut stream = accept(&listener);
        for cut in [1, 1000] {
            for answer in &answers {
                read_head(&mut stream);
                for piece in answer.as_bytes().chunks(cut) {
                    stream.write_all(piece).unwrap();
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        }
    });
    run(LIMIT, hello(&plain(), port, count));
    server.join().unwrap();
}

#[test]
fn a_body_without_a_length_ends_with_the_connection() {
    let (port, _server) = serve(|listener| {
        for answer in [
            "HTTP/1.1 200 OK\r\n\r\nhello",
            "HTTP/1.0 200 OK\r\n\r\nhello",
        ] {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    run(LIMIT, hello(&plain(), port, 2));
}

#[test]
fn an_answer_without_a_body_leaves_the_connection_to_the_next_request() {
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        assert!(read_head(&mut stream).starts_with("HEAD / "));
        stream
            .write_all(b"HTTP/1.1 405 No\r\ncontent-length: 500\r\n\r\n")
            .unwrap();
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .unwrap();
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
    });
    run(LIMIT, async {
        let client = plain();
        let head = Request::new("HEAD", url(format!("http://127.0.0.1:{port}")));
        let mut answer = client.send(head, b"").await.unwrap();
        assert_eq!(
            (answer.status(), answer.chunk().await.unwrap()),
            (405, None)
        );
        // Dropped without a look at its body.
        assert_eq!(client.send(get(port), b"").await.unwrap().status(), 204);
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

#[test]
fn a_connection_that_ended_or_said_too_much_is_not_used_again() {
    let (port, server) = serve(|listener| {
        let close = b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello";
        let more = [OK, b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nevil"].concat();
        let mut held = Vec::new();
        for answer in [close.as_slice(), &more] {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            stream.write_all(answer).unwrap();
            held.push(stream);
        }
        // Closed right after its answer, before the next request.
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        drop(stream);
        // What nobody asked for arrives later.
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nevil")
            .unwrap();
        held.push(stream);
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
    });
    run(LIMIT, async {
        let client = plain();
        for _ in 0..5 {
            hello(&client, port, 1).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    server.join().unwrap();
}

#[test]
fn an_idle_connection_closes_when_its_server_does() {
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    run(LIMIT, async {
        let client = plain();
        hello(&client, port, 1).await;
        // No other request comes that could notice it.
        while !server.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(client.0.idle().is_empty());
    });
    server.join().unwrap();
}

#[test]
fn a_connection_opened_ahead_serves_the_next_request_or_closes() {
    let (port, server) = serve(|listener| {
        let mut unused = accept(&listener);
        assert_eq!(unused.read(&mut [0]).unwrap(), 0);
        let mut stream = accept(&listener);
        for _ in 0..2 {
            read_head(&mut stream);
            stream.write_all(OK).unwrap();
        }
    });
    run(LIMIT, async {
        let client = plain();
        let ahead = client.open_ahead(get(port).url, || true);
        while !client.0.opening()[0].is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(ahead);
        assert!(client.0.opening().is_empty());

        let ahead = client.open_ahead(get(port).url, || true);
        hello(&client, port, 1).await;
        drop(ahead);
        assert!(client.is_connected(&get(port).url));
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

#[test]
fn a_request_connects_again_after_a_connection_opened_ahead_failed() {
    // Nobody listens on the port any more.
    let (port, server) = serve(drop);
    server.join().unwrap();
    run(LIMIT, async {
        let client = plain();
        let _ahead = client.open_ahead(get(port).url, || true);
        while !client.0.opening()[0].is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            stream.write_all(OK).unwrap();
        });
        hello(&client, port, 1).await;
        server.join().unwrap();
    });
}

#[test]
fn a_tls_connection_opened_ahead_serves_the_first_request() {
    // It accepts 1 connection only.
    let (port, server) = serve(|listener| {
        let mut stream = secured(accept(&listener));
        let head = read_head(&mut stream);
        assert!(head.starts_with("GET /first HTTP/1.1\r\n"), "{head}");
        stream.write_all(OK).unwrap();
        stream.flush().unwrap();
    });
    run(LIMIT, async {
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let url = url(format!("https://localhost:{port}/first"));
        let _ahead = client.open_ahead(url.clone(), || true);
        while !client.0.opening()[0].is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut answer = client.send(Request::new("GET", url), b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    });
    server.join().unwrap();
}

/// A client that trusts everyone for whom `check` does not fail.
#[cfg(windows)]
fn checking(check: impl Fn() -> Result<(), rustls::Error> + Send + Sync + 'static) -> Client {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    struct Checking<C>(C);

    impl<C> std::fmt::Debug for Checking<C> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Checking")
        }
    }

    impl<C: Fn() -> Result<(), rustls::Error> + Send + Sync> ServerCertVerifier for Checking<C> {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            (self.0)().map(|()| ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::ECDSA_NISTP256_SHA256,
            ]
        }
    }

    let mut config = trusting();
    (config.dangerous()).set_certificate_verifier(Arc::new(Checking(check)));
    Client::with(Some(config.into()), Proxies::default())
}

/// Windows may ask the network about a certificate for seconds, and other threads of cielR go on.
#[test]
#[cfg(windows)]
fn the_runtime_goes_on_while_a_certificate_is_checked() {
    let (port, server) = serve(|listener| {
        let mut stream = secured(accept(&listener));
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        stream.flush().unwrap();
    });
    let (heard, hears) = std::sync::mpsc::channel();
    let hears = std::sync::Mutex::new(hears);
    let began = Arc::new(tokio::sync::Notify::new());
    let begins = began.clone();
    let client = checking(move || {
        begins.notify_one();
        let heard = hears.lock().unwrap().recv_timeout(LIMIT / 2);
        heard.map_err(|_| rustls::Error::General("the runtime stood still".into()))
    });
    run(LIMIT, async {
        let get = Request::new("GET", url(format!("https://localhost:{port}/")));
        let other = async {
            began.notified().await;
            heard.send(()).unwrap();
        };
        let (answer, ()) = tokio::join!(client.send(get, b""), other);
        assert_eq!(body_of(&mut answer.unwrap()).await.unwrap(), b"hello");
    });
    server.join().unwrap();
}

/// A check goes on when its request is cancelled, and the next ones wait for it.
#[test]
#[cfg(windows)]
fn cancelled_requests_leave_1_certificate_check_behind() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (port, server) = serve(|listener| {
        let streams = (0..4).map(|_| {
            let mut stream = secured(accept(&listener));
            std::thread::spawn(move || {
                if stream.read(&mut [0; 1000]).is_ok_and(|read| read > 0) {
                    stream.write_all(OK).unwrap();
                    stream.flush().unwrap();
                }
            })
        });
        for answering in streams.collect::<Vec<_>>() {
            answering.join().unwrap();
        }
    });
    let checks = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let counted = checks.clone();
    let client = checking(move || {
        let [now, most] = &*counted;
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1500));
        now.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    });
    run(LIMIT, async {
        // Not `localhost`, which Windows looks for at another address first, and that takes longer than
        // these requests live.
        let get = || Request::new("GET", url(format!("https://127.0.0.1:{port}/")));
        for _ in 0..3 {
            let cancelled = Duration::from_millis(300);
            let cancelled = tokio::time::timeout(cancelled, client.send(get(), b"")).await;
            assert!(cancelled.is_err());
        }
        let mut answer = client.send(get(), b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    });
    server.join().unwrap();
    assert_eq!(checks[1].load(Ordering::SeqCst), 1);
}

#[test]
fn a_request_waits_for_no_connection_opened_ahead_that_gets_no_answer() {
    let (port, server) = serve(|listener| {
        let mut silent = accept(&listener);
        let mut stream = secured(accept(&listener));
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        stream.flush().unwrap();
        // The client closes it without an answer to its hello.
        assert!(silent.read_to_end(&mut Vec::new()).unwrap() > 0);
    });
    run(LIMIT, async {
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let url = url(format!("https://localhost:{port}/"));
        let _ahead = client.open_ahead(url.clone(), || true);
        let mut answer = client.send(Request::new("GET", url), b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    });
    server.join().unwrap();
}

#[test]
fn one_connection_is_opened_ahead_at_a_time() {
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        for _ in 0..2 {
            read_head(&mut stream);
            stream.write_all(OK).unwrap();
        }
    });
    run(LIMIT, async {
        let client = plain();
        let (release, held) = std::sync::mpsc::channel();
        let ahead = client.open_ahead(get(port).url, move || held.recv().unwrap());
        drop(ahead.unwrap());
        assert!(client.open_ahead(get(port).url, || true).is_none());
        hello(&client, port, 1).await;
        release.send(false).unwrap();
        while client.open_ahead(get(port).url, || false).is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

/// tokio shows a task nothing new once it did much work without a pause.
#[test]
fn a_closed_connection_is_no_idle_one_to_a_busy_task() {
    let (port, server) = serve(|listener| {
        read_head(&mut accept(&listener));
    });
    run(LIMIT, async {
        let mut open = plain().link(&get(port).url).await.unwrap();
        open.queue(&[IoSlice::new(b"GET / HTTP/1.1\r\n\r\n")])
            .unwrap();
        poll_fn(|cx| open.poll_flush(cx)).await.unwrap();
        let mut connection = Connection::new(open);
        while !server.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        poll_fn(|cx| {
            while Box::pin(task::consume_budget())
                .as_mut()
                .poll(cx)
                .is_ready()
            {}
            Poll::Ready(())
        })
        .await;
        assert!(!connection.is_idle());
    });
}

#[test]
fn a_request_goes_out_once() {
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        // The next request arrives whole, and the connection breaks without an answer.
        read_head(&mut stream);
        drop(stream);
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(listener.accept().is_err(), "the request came again");
    });
    run(LIMIT, async {
        let client = plain();
        hello(&client, port, 1).await;
        let sent = client.send(get(port), b"").await.map(drop).unwrap_err();
        assert!(matches!(sent, Error::Send(..)), "{sent:?}");
        assert_eq!(sent.cause(), "connection closed before message completed");
        assert_eq!(
            sent.to_string(),
            format!(
                "error sending request for url (http://127.0.0.1:{port}/): {}",
                sent.cause()
            )
        );
    });
    server.join().unwrap();
}

#[test]
fn a_dropped_answer_closes_the_connection_unless_its_end_is_here() {
    let (port, server) = serve(|listener| {
        let mut first = accept(&listener);
        read_head(&mut first);
        first
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 500\r\n\r\nstart")
            .unwrap();
        // The client went away.
        assert_eq!(first.read(&mut [0]).unwrap_or(0), 0);
        let mut second = accept(&listener);
        for _ in 0..2 {
            read_head(&mut second);
            second.write_all(OK).unwrap();
        }
    });
    run(LIMIT, async {
        let client = plain();
        drop(client.send(get(port), b"").await.unwrap());
        drop(client.send(get(port), b"").await.unwrap());
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

#[test]
fn a_finished_answer_gives_its_connection_back_when_the_rest_came() {
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nhe\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        stream.write_all(b"0\r\n\r\n").unwrap();
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
    });
    run(LIMIT, async {
        let client = plain();
        client.send(get(port), b"").await.unwrap().finish(LIMIT);
        tokio::time::sleep(Duration::from_millis(200)).await;
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

#[test]
fn a_chunked_body_arrives_as_written() {
    const PIECE: usize = upload::PIECE;
    let bytes = numbers(8 * PIECE);
    let parts = [3 * PIECE, 6 * PIECE, 100].map(|size| bytes[..size].to_vec());
    let parts = Parts(parts.into());
    let expected = parts.0.concat();
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        let mut bodies = Vec::new();
        for _ in 0..3 {
            let head = read_head(&mut stream);
            assert!(
                head.ends_with("transfer-encoding: chunked\r\n\r\n"),
                "{head}"
            );
            bodies.push(read_chunks(&mut stream));
            stream.write_all(OK).unwrap();
        }
        bodies
    });
    run(LIMIT, async {
        let client = plain();
        let whole_piece = Parts(vec![bytes[..PIECE].to_vec()]);
        for body in [&parts, &whole_piece, &Parts(Vec::new())] {
            let connected = client.connect(get(port)).await.unwrap();
            let answer = connected.stream(body, soon()).await;
            assert_eq!(answer.ok().map(|answer| answer.status()), Some(200));
        }
    });
    let bodies = server.join().unwrap();
    let (sizes, body) = &bodies[0];
    assert!(
        *body == expected,
        "{} bytes of {}",
        body.len(),
        expected.len()
    );
    // The socket takes 4 pieces before the next one is queued.
    assert_eq!(*sizes, [3 * PIECE, PIECE, 4 * PIECE, PIECE, 100]);
    assert_eq!(bodies[1].0, [PIECE]);
    assert_eq!(bodies[2], (Vec::new(), Vec::new()));
}

/// A body far larger than what sockets hold, written 1 MB at a time. It checks that no more than 1
/// write of it waits in memory, and counts what it handed over.
struct Large {
    megabytes: usize,
    written: Cell<usize>,
}

impl Large {
    fn new(megabytes: usize) -> Large {
        Large {
            megabytes,
            written: Cell::new(0),
        }
    }
}

impl Body for Large {
    type Error = Halted;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Halted> {
        let part = numbers(1_000_000);
        for _ in 0..self.megabytes {
            upload.write(&part).await?;
            let waiting = upload.waiting_bytes();
            assert!(waiting < 5 * upload::PIECE, "{waiting} bytes wait");
            self.written.set(self.written.get() + 1);
            if self.written.get() == 1 {
                // The answer's head is here before the rest goes out.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        Ok(())
    }
}

/// `answer` comes before the request is whole, and nobody reads the rest of that.
fn answered_early(answer: String, body: &Large) -> Vec<u8> {
    let (port, server) = serve(move |listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(answer.as_bytes()).unwrap();
        let mut next = accept(&listener);
        read_head(&mut next);
        next.write_all(OK).unwrap();
        drop(stream);
    });
    let got = run(LIMIT, async {
        let client = plain();
        let connected = client.connect(get(port)).await.unwrap();
        let Ok(mut answer) = connected.stream(body, soon()).await else {
            panic!("no answer");
        };
        let got = body_of(&mut answer).await.unwrap();
        // Its connection still waits for the rest of that body.
        hello(&client, port, 1).await;
        got
    });
    server.join().unwrap();
    got
}

#[test]
fn a_refusal_ends_the_upload() {
    let body = Large::new(200);
    let refusal = "HTTP/1.1 413 Too Large\r\ncontent-length: 5\r\n\r\nhello";
    assert_eq!(answered_early(refusal.into(), &body), b"hello");
    assert!(body.written.get() < 5, "{} MB", body.written.get());
}

#[test]
fn a_good_answer_ends_the_upload_when_nobody_reads_the_rest() {
    for size in [5, 1_000_000] {
        let text = "x".repeat(size);
        for answer in [
            format!("HTTP/1.1 200 OK\r\ncontent-length: {size}\r\n\r\n{text}"),
            format!(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{size:x}\r\n{text}\r\n0\r\n\r\n"
            ),
        ] {
            let body = Large::new(200);
            assert!(answered_early(answer, &body) == text.as_bytes(), "{size}");
            assert!(body.written.get() < 200, "{size}");
        }
    }
}

/// The rest of the body then hits a closed connection, and sending fails before anyone looked for
/// the answer. Windows drops the answer at that moment, so there the server closes a little later.
#[test]
fn an_answer_counts_though_the_server_closes_while_the_body_goes_out() {
    const TRIES: usize = 40;
    let (port, server) = serve(|listener| {
        for _ in 0..TRIES {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            stream
                .write_all(b"HTTP/1.1 429 No\r\ncontent-length: 5\r\n\r\nhello")
                .unwrap();
            if cfg!(windows) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
    let body = Parts(vec![numbers(4_000_000)]);
    run(LIMIT, async {
        for _ in 0..TRIES {
            let connected = plain().connect(get(port)).await.unwrap();
            let mut answer = match connected.stream(&body, soon()).await {
                Ok(answer) => answer,
                Err(Unanswered::Http(error)) => panic!("{error:?}"),
                Err(Unanswered::Body(Halted)) => panic!("the source is fine"),
            };
            assert_eq!(answer.status(), 429);
            assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
        }
    });
    server.join().unwrap();
}

#[test]
fn a_server_may_answer_before_it_reads_the_whole_body() {
    let body = numbers(10_000_000);
    let expected = body.clone();
    let (port, server) = serve(move |listener| {
        let mut stream = accept(&listener);
        assert!(read_head(&mut stream).ends_with("content-length: 10000000\r\n\r\n"));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n")
            .unwrap();
        let mut body = vec![0; expected.len()];
        stream.read_exact(&mut body).unwrap();
        assert!(body == expected);
        stream.write_all(b"hello").unwrap();
    });
    run(LIMIT, async {
        let mut answer = plain().send(get(port), &body).await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    });
    server.join().unwrap();
}

/// Such as a proxy that starts its answer at once and passes the request on when it is whole.
#[test]
fn a_streamed_body_goes_on_after_the_head_of_its_answer() {
    const MEGABYTES: usize = 40;
    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhe")
            .unwrap();
        // Until the sockets are full.
        std::thread::sleep(Duration::from_millis(200));
        assert!(read_chunks(&mut stream).1 == numbers(1_000_000).repeat(MEGABYTES));
        stream.write_all(b"llo").unwrap();
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
    });
    run(LIMIT, async {
        let client = plain();
        let connected = client.connect(get(port)).await.unwrap();
        let Ok(mut answer) = connected.stream(&Large::new(MEGABYTES), soon()).await else {
            panic!("no answer");
        };
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
        hello(&client, port, 1).await;
    });
    server.join().unwrap();
}

#[test]
fn an_early_good_answer_that_breaks_off_says_why() {
    const START: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nabc";
    // More than the sockets hold, so the client has read the start when this returns. As much is
    // still to come.
    fn read_on(stream: &mut TcpStream) {
        stream.read_exact(&mut vec![0; 20_000_000]).unwrap();
    }
    let body = Parts(vec![numbers(40_000_000)]);
    let failed = |client: Client, url: Url| {
        run(LIMIT, async {
            let connected = client.connect(Request::new("POST", url)).await.unwrap();
            let Ok(mut answer) = connected.stream(&body, soon()).await else {
                panic!("no answer");
            };
            body_of(&mut answer).await.unwrap_err().cause()
        })
    };

    let (port, server) = serve(|listener| {
        let mut stream = accept(&listener);
        read_head(&mut stream);
        stream.write_all(START).unwrap();
        // Closing with something unread resets the connection.
        read_on(&mut stream);
    });
    let why = failed(plain(), get(port).url);
    assert_ne!(why, "end of file before message length reached");
    server.join().unwrap();

    let (port, server) = serve(|listener| {
        let mut stream = secured(accept(&listener));
        read_head(&mut stream);
        stream.write_all(START).unwrap();
        stream.flush().unwrap();
        read_on(&mut stream.sock);
        stream.sock.write_all(&[b'x'; 100]).unwrap();
        let _ = std::io::copy(&mut stream.sock, &mut std::io::sink());
    });
    let client = Client::with(Some(trusting().into()), Proxies::default());
    let why = failed(client, url(format!("https://localhost:{port}/")));
    assert!(why.contains("corrupt message"), "{why}");
    server.join().unwrap();
}

/// A read of them all would hold up everything else. rustls itself refuses more than 64 KiB of
/// tickets in 1 flight, and 600 are 48 KiB.
#[test]
fn a_server_that_says_much_between_2_requests_loses_the_connection() {
    for (tickets, is_idle) in [(2, true), (600, false)] {
        let (port, server) = serve(move |listener| {
            let mut config = server_config();
            config.send_tls13_tickets = tickets;
            let mut stream = secured_with(config, accept(&listener));
            stream.flush().unwrap();
            stream.sock
        });
        run(LIMIT, async {
            let url = url(format!("https://localhost:{port}/"));
            let client = Client::with(Some(trusting().into()), Proxies::default());
            let mut link = client.link(&url).await.unwrap();
            poll_fn(|cx| link.poll_flush(cx)).await.unwrap();
            let mut connection = Connection::new(link);
            let _open = server.join().unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(connection.is_idle(), is_idle, "{tickets}");
        });
    }
}

/// Also after a good answer started, which no longer counts for a request that never gets whole.
#[test]
fn a_source_that_fails_ends_the_request() {
    struct Broken;
    #[derive(Debug)]
    struct NoFile;
    impl From<Halted> for NoFile {
        fn from(_: Halted) -> NoFile {
            panic!("the connection is fine")
        }
    }
    impl Body for Broken {
        type Error = NoFile;
        async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), NoFile> {
            for _ in 0..3 {
                upload.write(&numbers(20 * upload::PIECE)).await?;
                // An early answer is here before the rest goes out.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(NoFile)
        }
    }
    for early in [
        "",
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n",
        "HTTP/1.1 200 OK\r\n\r\nhello",
    ] {
        let (port, server) = serve(move |listener| {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            stream.write_all(early.as_bytes()).unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
            rest
        });
        run(LIMIT, async {
            let connected = plain().connect(get(port)).await.unwrap();
            let failed = connected.stream(&Broken, soon()).await;
            assert!(matches!(failed, Err(Unanswered::Body(NoFile))), "{early}");
        });
        // The server cannot take it for a whole one.
        assert!(!server.join().unwrap().ends_with(b"0\r\n\r\n"));
    }
}

/// The `yield_now` in `Upload` has the runtime read whatever arrived before each write goes out.
/// Without it an answer that is here already gets lost on Windows when the write fails.
#[cfg(unix)]
#[test]
fn the_runtime_looks_at_its_sockets_between_making_a_piece_and_writing_it() {
    use std::sync::{Arc, Mutex};

    use tokio::io::AsyncReadExt;

    const WRITES: usize = 20;
    struct Signalling {
        signal: TcpStream,
        /// What the server had got at each look.
        looks: Arc<Mutex<Vec<usize>>>,
    }
    impl Body for Signalling {
        type Error = Halted;
        async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Halted> {
            let part = numbers(upload::PIECES_AT_ONCE * upload::PIECE);
            for write in 1..=WRITES {
                (&self.signal).write_all(b"1").unwrap();
                upload.write(&part).await?;
                assert_eq!(self.looks.lock().unwrap().len(), write);
            }
            Err(Halted)
        }
    }
    run(LIMIT, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let signal = TcpStream::connect(address).unwrap();
        let (mut signalled, _) = listener.accept().await.unwrap();
        let connected = plain().connect(get(address.port())).await.unwrap();
        let mut server = listener.accept().await.unwrap().0.into_std().unwrap();
        let looks = Arc::new(Mutex::new(Vec::new()));
        let looked = looks.clone();
        tokio::spawn(async move {
            let (mut got, mut buffer) = (0, vec![0; 1 << 20]);
            while let Ok(1..) = signalled.read(&mut [0]).await {
                while let Ok(read @ 1..) = server.read(&mut buffer) {
                    got += read;
                }
                looked.lock().unwrap().push(got);
            }
        });
        let body = Signalling {
            signal,
            looks: looks.clone(),
        };
        // The runtime runs the future it blocks on before its tasks, so the upload is one too.
        let upload = tokio::spawn(async move { connected.stream(&body, soon()).await.is_err() });
        assert!(upload.await.unwrap());
        for (writes, got) in looks.lock().unwrap().iter().enumerate() {
            let sent = writes * upload::PIECES_AT_ONCE * upload::PIECE;
            assert!(
                *got < sent + upload::PIECE,
                "{got} bytes after {writes} writes"
            );
        }
    });
}

#[test]
fn what_is_no_answer_fails_with_its_reason() {
    let endless = format!("HTTP/1.1 200 OK\r\na: {}", "x".repeat(500_000));
    let cases = [
        ("", "connection closed before message completed"),
        (
            "HTTP/1.1 200 OK\r\ncont",
            "connection closed before message completed",
        ),
        ("garbage", "invalid HTTP version parsed"),
        (
            "HTTP/1.1 200 OK\r\ncontent-length: x\r\n\r\n",
            "invalid content-length parsed",
        ),
        (&*endless, "message head is too large"),
        (
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nabc",
            "end of file before message length reached",
        ),
        (
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nab",
            "end of file before message length reached",
        ),
        (
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5",
            "unexpected EOF during chunk size line",
        ),
        (
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
            "Invalid chunk size line: missing size digit",
        ),
    ];
    for (answer, why) in cases {
        let bytes = answer.to_owned();
        let (port, _server) = serve(move |listener| {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            let _ = stream.write_all(bytes.as_bytes());
            let _ = stream.shutdown(Shutdown::Write);
            let _ = stream.read(&mut [0]);
        });
        let failed = run(LIMIT, async {
            let mut answer = plain().send(get(port), b"").await?;
            body_of(&mut answer).await
        });
        assert_eq!(
            failed.unwrap_err().cause(),
            why,
            "{:?}",
            &answer[..answer.len().min(60)]
        );
    }

    let (port, _) = serve(drop);
    std::thread::sleep(Duration::from_millis(50));
    let refused = run(LIMIT, async {
        plain().send(get(port), b"").await.map(drop)
    });
    let refused = refused.unwrap_err();
    assert!(matches!(refused, Error::Connect(..)));
    assert!(refused.cause().contains("refused"), "{}", refused.cause());
}

fn certificate() -> CertificateDer<'static> {
    CertificateDer::from(include_bytes!("testdata/cert.der").as_slice())
}

/// Trusts the test certificate only. It is one for `localhost` and `model.test`.
fn trusting() -> ClientConfig {
    trusting_with(rustls::ALL_VERSIONS)
}

fn trusting_with(versions: &[&'static SupportedProtocolVersion]) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.add(certificate()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn server_config() -> ServerConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = PrivatePkcs8KeyDer::from(include_bytes!("testdata/key.der").as_slice());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn secured<S: Read + Write>(stream: S) -> StreamOwned<ServerConnection, S> {
    secured_with(server_config(), stream)
}

fn secured_with<S: Read + Write>(
    config: ServerConfig,
    stream: S,
) -> StreamOwned<ServerConnection, S> {
    StreamOwned::new(ServerConnection::new(Arc::new(config)).unwrap(), stream)
}

/// Answers a chunked request with "hello", then 1 without a body.
fn answer_twice(mut stream: StreamOwned<ServerConnection, impl Read + Write>, expected: &[u8]) {
    read_head(&mut stream);
    let (_, body) = read_chunks(&mut stream);
    assert!(body == expected);
    stream.conn.refresh_traffic_keys().unwrap();
    stream.write_all(OK).unwrap();
    assert_eq!(stream.conn.alpn_protocol(), Some(b"http/1.1".as_slice()));
    read_head(&mut stream);
    stream.write_all(OK).unwrap();
    stream.flush().unwrap();
}

async fn ask_twice(client: &Client, url: Url, body: &[u8]) {
    let request = Request::new("POST", url.clone());
    let connected = client.connect(request).await.unwrap();
    let answer = connected.stream(&Parts(vec![body.to_vec()]), soon()).await;
    let mut answer = answer.unwrap_or_else(|_| panic!("no answer"));
    assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    let mut answer = client.send(Request::new("GET", url), b"").await.unwrap();
    assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
}

#[test]
fn requests_go_through_tls() {
    let body = numbers(3_000_000);
    let expected = body.clone();
    let (port, server) = serve(move |listener| answer_twice(secured(accept(&listener)), &expected));
    let client = Client::with(Some(trusting().into()), Proxies::default());
    let url = url(format!("https://localhost:{port}/"));
    run(LIMIT, ask_twice(&client, url, &body));
    server.join().unwrap();
}

/// `MOST_KEPT` and `CHECK_EVERY` of the heap fit the memory that each piece takes and drops. With
/// pieces they do not fit, the heap gives that memory back and Linux has to fill it with zeros again.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cfg_attr(miri, ignore = "it starts a process")]
#[test]
fn each_piece_of_a_body_gets_the_memory_of_the_one_before() {
    use serde_json::value::RawValue;

    use crate::model::responses::{Client as Provider, InputItem, Request, Timing};
    use crate::model::testkit::{FakeCredentials, sse_body};
    use crate::session::record::Record;
    use crate::session::tests::history_of;

    const NAME: &str = "http::tests::each_piece_of_a_body_gets_the_memory_of_the_one_before";
    const PORT: &str = "CIELR_PIECES_TEST_PORT";
    const ITEMS: usize = 100;
    const BYTES: usize = 100_000;
    let Ok(port) = std::env::var(PORT) else {
        let (port, server) = serve(|listener| {
            let mut stream = secured(accept(&listener));
            let completed = r#"{"type":"response.completed","response":{"id":"r","status":"completed","usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#;
            let events = sse_body(&[completed]);
            for _ in 0..2 {
                read_head(&mut stream);
                assert!(read_chunks(&mut stream).1.len() > ITEMS * BYTES);
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length:";
                write!(stream, "{head} {}\r\n\r\n", events.len()).unwrap();
                stream.write_all(&events).unwrap();
                stream.flush().unwrap();
            }
        });
        // The threads of the other tests and of the server would take kept memory too.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "--test-threads=1", "--nocapture", NAME]);
        let output = child.env(PORT, port.to_string()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        server.join().unwrap();
        return;
    };
    let faults = || unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_THREAD, &mut usage), 0);
        usage.ru_minflt as usize
    };
    let item = format!("\"{}\"", "a".repeat(BYTES));
    let item = Record::Assistant(RawValue::from_string(item).unwrap());
    let (_home, history) = history_of(vec![item; ITEMS]);
    let logged = history.entries().iter().filter_map(|entry| {
        let slice = history.slice(entry.record.item()?);
        Some(InputItem::Logged { slice, kind: None })
    });
    let items: Vec<InputItem> = logged.collect();
    let request = Request {
        prefix: b"{\"input\":[1",
        items: &items,
    };
    let client = Client::with(Some(trusting().into()), Proxies::default());
    let url = format!("https://localhost:{port}/");
    let provider = Provider::new(client, url, FakeCredentials::new("t"), Timing::default());
    run(LIMIT, async {
        provider.send(&request, |_| {}).await.unwrap();
        let before = faults();
        provider.send(&request, |_| {}).await.unwrap();
        let (faults, pieces) = (faults() - before, ITEMS * BYTES / upload::PIECE);
        assert!(
            faults < pieces / 4,
            "{faults} page faults for {pieces} pieces"
        );
        eprintln!("{faults} page faults for {pieces} pieces");
    });
}

/// A stream that keeps what was read from it.
struct Kept {
    stream: TcpStream,
    read: Vec<u8>,
}

impl Read for Kept {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let read = self.stream.read(into)?;
        self.read.extend_from_slice(&into[..read]);
        Ok(read)
    }
}

impl Write for Kept {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

#[test]
fn the_head_and_the_end_of_a_body_share_its_tls_records() {
    const RECORD: usize = 16 * 1024;
    let (port, server) = serve(|listener| {
        let kept = Kept {
            stream: accept(&listener),
            read: Vec::new(),
        };
        let mut stream = secured(kept);
        let head = read_head(&mut stream).len();
        read_chunks(&mut stream);
        stream.write_all(OK).unwrap();
        stream.flush().unwrap();
        let (mut records, mut rest) = (Vec::new(), &stream.sock.read[..]);
        while let [kind, _, _, high, low, after @ ..] = rest {
            let size = usize::from(u16::from_be_bytes([*high, *low]));
            records.push((*kind, size));
            rest = &after[size..];
        }
        (head, records)
    });
    run(LIMIT, async {
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let request = Request::new("POST", url(format!("https://localhost:{port}/")));
        let connected = client.connect(request).await.unwrap();
        let body = Parts(vec![numbers(2 * upload::PIECE + 100)]);
        assert!(connected.stream(&body, soon()).await.is_ok());
    });
    let (head, records) = server.join().unwrap();
    // The end of the handshake is the first record that has the kind of data.
    let data = records.iter().filter(|(kind, _)| *kind == 23).skip(1);
    let sizes: Vec<usize> = data.map(|(_, size)| size - 17).collect();
    let chunk = "8054\r\n".len() + 2 * upload::PIECE + 100 + "\r\n0\r\n\r\n".len();
    assert_eq!(sizes, [RECORD, RECORD, head + chunk - 2 * RECORD]);
}

#[test]
fn a_new_connection_resumes_the_tls_session_of_the_one_before() {
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let (port, server) = serve(|listener| {
            let config = Arc::new(server_config());
            [(); 3].map(|()| {
                let session = ServerConnection::new(config.clone()).unwrap();
                let mut stream = StreamOwned::new(session, accept(&listener));
                read_head(&mut stream);
                stream.write_all(CLOSE).unwrap();
                stream.flush().unwrap();
                stream.conn.handshake_kind() == Some(HandshakeKind::Resumed)
            })
        });
        let mut config = trusting_with(&[version]);
        config.resumption = tls::no_sessions_yet();
        let client = Client::with(Some(config.into()), Proxies::default());
        let url = url(format!("https://localhost:{port}/"));
        run(LIMIT, async {
            for client in [&client, &client, &client.apart()] {
                let request = Request::new("GET", url.clone());
                let mut answer = client.send(request, b"").await.unwrap();
                assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
            }
        });
        assert_eq!(server.join().unwrap(), [false, true, false], "{version:?}");
    }
}

/// Such as the answer to an MCP server's own request, right before cielR exits.
#[test]
fn a_connection_that_gets_free_goes_to_the_request_that_waits_and_its_own_is_kept() {
    let (port, server) = serve(|listener| {
        let mut first = secured(accept(&listener));
        read_head(&mut first);
        // The 2nd connection gets past its handshake only after both answers.
        let slow = accept(&listener);
        first.write_all(OK).unwrap();
        read_head(&mut first);
        first.write_all(OK).unwrap();
        first.flush().unwrap();
        assert_eq!(secured(slow).read(&mut [0]).unwrap_or(0), 0);
    });
    run(LIMIT, async {
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let url = url(format!("https://localhost:{port}/"));
        let first = client
            .connect(Request::new("GET", url.clone()))
            .await
            .unwrap();
        let ask = async {
            let mut answer = first.send(b"").await.unwrap();
            assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
        };
        let wait = async {
            let request = Request::new("GET", url);
            let mut answer = client.send(request, b"").await.unwrap();
            assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
        };
        tokio::join!(ask, wait);
        assert!(client.0.waiting().iter().all(|one| one.offer.is_closed()));
        while client.0.idle().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    server.join().unwrap();
}

#[test]
fn a_certificate_for_another_name_or_from_nobody_fails() {
    let refuse_client = |listener: TcpListener| {
        let mut stream = secured(accept(&listener));
        assert!(stream.read(&mut [0]).is_err(), "the client sent a request");
    };
    let ask = |config: ClientConfig, host: &str| {
        let (port, _server) = serve(refuse_client);
        let client = Client::with(Some(config.into()), Proxies::default());
        let request = Request::new("GET", url(format!("https://{host}:{port}/")));
        run(LIMIT, async { client.send(request, b"").await.map(drop) }).unwrap_err()
    };
    let other_name = ask(trusting(), "127.0.0.1");
    assert!(matches!(other_name, Error::Untrusted(..)), "{other_name:?}");
    assert!(
        other_name.cause().contains("certificate not valid"),
        "{}",
        other_name.cause()
    );
    let nobody = ask(tls::client_config().unwrap().0, "localhost");
    assert!(
        nobody.cause().contains("invalid peer certificate"),
        "{}",
        nobody.cause()
    );

    // A model request is not sent again, but the user can try later. A second try would find
    // nobody at the port.
    let (port, _server) = serve(refuse_client);
    let client = responses::Client::new(
        Client::with(Some(trusting().into()), Proxies::default()),
        format!("https://127.0.0.1:{port}/"),
        FakeCredentials::new("token"),
        Timing::default(),
    );
    let request = responses::Request {
        prefix: b"{",
        items: &[],
    };
    let failed = run(LIMIT, async {
        client.send(&request, |_| ()).await.map(drop)
    })
    .unwrap_err();
    assert!(failed.message.contains("not valid"), "{failed}");
    assert!(failed.retryable);
}

/// `der` as a file of roots holds it.
#[cfg(target_os = "linux")]
fn pem(der: &[u8]) -> String {
    use base64::Engine;

    let body = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n")
}

/// Does not trust the test certificate.
#[cfg(target_os = "linux")]
const OTHER_ROOT: &str = include_str!("../roots/isrg-root-x2.pem");

/// A client that has read `bundle` in `home`. `ask` gets an answer from a server with the test
/// certificate, and `connections` tells how many that server took.
#[cfg(target_os = "linux")]
struct Refused {
    client: Client,
    port: u16,
    connections: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(target_os = "linux")]
impl Refused {
    fn start(home: &std::path::Path, bundle: &str) -> Refused {
        std::fs::write(home.join("bundle.pem"), bundle).unwrap();
        let connections = Arc::<std::sync::atomic::AtomicUsize>::default();
        let taken = connections.clone();
        let (port, _server) = serve(move |listener| {
            loop {
                let stream = accept(&listener);
                taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut stream = secured(stream);
                if let Ok(1..) = stream.read(&mut [0; 1024]) {
                    stream.write_all(CLOSE).unwrap();
                }
            }
        });
        let client = Client::direct(true).unwrap();
        Refused {
            client,
            port,
            connections,
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn ask(&self, host: &str) -> Result<(), String> {
        let request = Request::new("GET", url(format!("https://{host}:{}/", self.port)));
        let answer = self.client.send(request, b"").await;
        answer.map(drop).map_err(|error| error.cause().to_string())
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_server_the_bundle_refuses_gets_1_more_connection_once() {
    let name = "http::tests::a_server_the_bundle_refuses_gets_1_more_connection_once";
    let Some(home) = crate::model::testkit::with_own_roots(name) else {
        return;
    };
    let server = Refused::start(&home, OTHER_ROOT);
    std::fs::write(home.join("certs/server"), pem(&certificate())).unwrap();
    run(LIMIT, async {
        assert_eq!(server.ask("localhost").await, Ok(()));
        assert_eq!(server.connections(), 2);
        assert_eq!(server.ask("localhost").await, Ok(()));
        assert_eq!(server.connections(), 3);
        let refused = server.ask("127.0.0.1").await.unwrap_err();
        assert!(refused.contains("certificate not valid"), "{refused}");
        assert_eq!(server.connections(), 4);
    });
}

/// The bundle has a root with the name of the server's and another key, so the refusal is not that
/// nobody knows the issuer.
#[cfg(target_os = "linux")]
#[test]
fn a_refusal_of_another_kind_gets_1_more_connection_too() {
    let name = "http::tests::a_refusal_of_another_kind_gets_1_more_connection_too";
    let Some(home) = crate::model::testkit::with_own_roots(name) else {
        return;
    };
    let mut roots = RootCertStore::empty();
    roots.add(certificate()).unwrap();
    let key = &roots.roots[0].subject_public_key_info;
    let mut twin = certificate().to_vec();
    let place = twin
        .windows(key.len())
        .position(|bytes| bytes == &**key)
        .unwrap();
    twin[place + key.len() - 1] ^= 1;
    let server = Refused::start(&home, &pem(&twin));
    std::fs::write(home.join("certs/server"), pem(&certificate())).unwrap();
    let mut only_the_bundle = server.client.0.tls.clone().unwrap();
    only_the_bundle.rest = None;
    let only_the_bundle = Refused {
        client: Client::with(Some(only_the_bundle), Proxies::default()),
        connections: server.connections.clone(),
        port: server.port,
    };
    run(LIMIT, async {
        let refused = only_the_bundle.ask("localhost").await.unwrap_err();
        assert!(refused.contains("BadSignature"), "{refused}");
        assert_eq!(server.connections(), 1);
        assert_eq!(server.ask("localhost").await, Ok(()));
        assert_eq!(server.connections(), 3);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_server_the_bundle_refuses_behind_a_proxy_gets_a_second_tunnel() {
    let name = "http::tests::a_server_the_bundle_refuses_behind_a_proxy_gets_a_second_tunnel";
    let Some(home) = crate::model::testkit::with_own_roots(name) else {
        return;
    };
    std::fs::write(home.join("bundle.pem"), OTHER_ROOT).unwrap();
    std::fs::write(home.join("certs/server"), pem(&certificate())).unwrap();
    let (port, server) = serve(|listener| {
        for trusted in [false, true] {
            let mut stream = accept(&listener);
            assert_asks_for_a_tunnel(&mut stream);
            stream.write_all(b"HTTP/1.1 200 Connected\r\n\r\n").unwrap();
            let mut stream = secured(stream);
            let request = stream.read(&mut [0; 1024]);
            assert_eq!(matches!(request, Ok(1..)), trusted, "{request:?}");
            if trusted {
                stream.write_all(CLOSE).unwrap();
            }
        }
        listener.set_nonblocking(true).unwrap();
        listener
    });
    let proxies = Proxies::all_through(proxy(Scheme::Http, port));
    let client = Client::with(Some(Tls::of_the_system().unwrap()), proxies);
    run(LIMIT, async {
        let request = Request::new("GET", url("https://model.test/"));
        let mut answer = client.send(request, b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
    });
    let more = server.join().unwrap().accept();
    assert!(more.is_err(), "a third connection: {more:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_read_of_the_roots_is_not_kept() {
    let name = "http::tests::a_failed_read_of_the_roots_is_not_kept";
    let Some(home) = crate::model::testkit::with_own_roots(name) else {
        return;
    };
    let server = Refused::start(&home, OTHER_ROOT);
    let bundle = home.join("bundle.pem");
    std::fs::remove_file(&bundle).unwrap();
    std::fs::create_dir(&bundle).unwrap();
    run(LIMIT, async {
        let refused = server.ask("localhost").await.unwrap_err();
        assert!(refused.contains("UnknownIssuer"), "{refused}");
        assert_eq!(server.connections(), 2);
        std::fs::write(home.join("certs/server"), pem(&certificate())).unwrap();
        assert_eq!(server.ask("localhost").await, Ok(()));
        assert_eq!(server.connections(), 4);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_read_of_the_roots_that_hangs_stops_nothing_else() {
    use tokio::time::timeout;

    let name = "http::tests::a_read_of_the_roots_that_hangs_stops_nothing_else";
    let Some(home) = crate::model::testkit::with_own_roots(name) else {
        return;
    };
    let server = Refused::start(&home, OTHER_ROOT);
    std::fs::write(home.join("certs/server"), pem(&certificate())).unwrap();
    let bundle = home.join("bundle.pem");
    std::fs::remove_file(&bundle).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&bundle).status();
    assert!(made.unwrap().success());
    // 1 thread for the read that hangs and 1 for the name lookups.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
        .unwrap();
    // Checked after the runtime is gone, which would wait for the thread that hangs.
    let (given_up, before, was_read, asked, after) = runtime.block_on(async {
        let mut given_up = 0;
        for _ in 0..3 {
            let asked = timeout(Duration::from_millis(300), server.ask("localhost"));
            given_up += usize::from(asked.await.is_err());
        }
        let before = server.connections();
        std::fs::write(&bundle, OTHER_ROOT).unwrap();
        let rest = server.client.0.tls.as_ref().unwrap().rest.clone().unwrap();
        let read = async {
            while rest.is_due() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let was_read = timeout(LIMIT, read).await.is_ok();
        let asked = timeout(LIMIT, server.ask("localhost")).await;
        (given_up, before, was_read, asked, server.connections())
    });
    runtime.shutdown_background();
    assert_eq!((given_up, before), (3, 3));
    // Nobody waited for the end of the read, and it counts.
    assert!(was_read);
    assert_eq!((asked, after), (Ok(Ok(())), 4));
}

/// Without the message that ends TLS in order, anyone on the way may have cut the body.
#[test]
fn a_body_cut_off_below_tls_fails() {
    let (port, _server) = serve(|listener| {
        let mut stream = secured(accept(&listener));
        read_head(&mut stream);
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nhel").unwrap();
        stream.flush().unwrap();
        stream.sock.shutdown(Shutdown::Write).unwrap();
        let _ = stream.sock.read_to_end(&mut Vec::new());
    });
    let client = Client::with(Some(trusting().into()), Proxies::default());
    let request = Request::new("GET", url(format!("https://localhost:{port}/")));
    let cut = run(LIMIT, async {
        let mut answer = client.send(request, b"").await.unwrap();
        body_of(&mut answer).await
    });
    assert!(matches!(cut, Err(Error::Body(_))), "{cut:?}");
    let why = "peer closed connection without sending TLS close_notify";
    assert_eq!(cut.unwrap_err().cause(), why);
}

#[test]
fn tls_ends_in_order_on_both_sides() {
    let (port, server) = serve(|listener| {
        let mut stream = secured(accept(&listener));
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        stream.conn.send_close_notify();
        stream.flush().unwrap();
        // A connection that only breaks off is an error here.
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    run(LIMIT, async {
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let request = Request::new("GET", url(format!("https://localhost:{port}/")));
        let mut answer = client.send(request, b"").await.unwrap();
        assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
        while !server.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    server.join().unwrap();
}

/// The server may close a kept connection between the look at it and the request.
#[test]
fn a_kept_connection_that_ends_before_the_request_is_stale() {
    fn answer_once(mut stream: impl Read + Write) {
        read_head(&mut stream);
        stream.write_all(OK).unwrap();
        stream.flush().unwrap();
    }
    // TLS can end with a word of its own, or with the connection.
    for (over_tls, says_so) in [(false, false), (true, true), (true, false)] {
        let (close, closes) = std::sync::mpsc::channel();
        let (port, server) = serve(move |listener| {
            let mut stream = accept(&listener);
            let socket = stream.try_clone().unwrap();
            if over_tls {
                let mut stream = secured(stream);
                answer_once(&mut stream);
                closes.recv().unwrap();
                if says_so {
                    stream.conn.send_close_notify();
                    stream.flush().unwrap();
                }
            } else {
                answer_once(&mut stream);
                closes.recv().unwrap();
            }
            socket.shutdown(Shutdown::Write).unwrap();
            let sent = (&socket).read(&mut [0; 9000]).unwrap_or(0);
            assert!(sent < 100, "the request went out");
        });
        let client = Client::with(Some(trusting().into()), Proxies::default());
        let scheme = if over_tls { "https" } else { "http" };
        let url = url(format!("{scheme}://localhost:{port}/"));
        run(LIMIT, async {
            let request = || Request::new("GET", url.clone());
            let mut answer = client.send(request(), b"").await.unwrap();
            assert_eq!(body_of(&mut answer).await.unwrap(), b"hello");
            let connected = client.connect(request()).await.unwrap();
            close.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let failed = connected.send(b"").await.map(drop).unwrap_err();
            assert!(matches!(failed, Error::Stale(..)), "{failed:?}");
        });
        server.join().unwrap();
    }
}

fn proxy(scheme: Scheme, port: u16) -> Proxy {
    Proxy {
        scheme,
        host: "localhost".into(),
        port,
        credentials: Some("Basic eA==".into()),
    }
}

fn through(scheme: Scheme, port: u16) -> Client {
    let proxies = Proxies::all_through(proxy(scheme, port));
    Client::with(Some(trusting().into()), proxies)
}

const TUNNEL: &str = "CONNECT model.test:443 HTTP/1.1\r\nHost: model.test:443\r\n";

/// Reads the request for a tunnel, with the sign-in of `proxy`.
fn assert_asks_for_a_tunnel(stream: &mut impl Read) {
    let asked = read_head(stream);
    assert!(asked.starts_with(TUNNEL), "{asked}");
    assert!(
        asked.ends_with("\r\nproxy-authorization: Basic eA==\r\n\r\n"),
        "{asked}"
    );
}

#[test]
fn https_requests_go_through_a_tunnel_of_either_kind_of_proxy() {
    fn tunnel(mut stream: impl Read + Write, expected: &[u8]) {
        assert_asks_for_a_tunnel(&mut stream);
        stream.write_all(b"HTTP/1.1 200 Connected\r\n\r\n").unwrap();
        stream.flush().unwrap();
        answer_twice(secured(stream), expected);
    }
    let body = numbers(1_000_000);
    for scheme in [Scheme::Http, Scheme::Https] {
        let (over_tls, expected) = (scheme == Scheme::Https, body.clone());
        let (port, server) = serve(move |listener| {
            let stream = accept(&listener);
            match over_tls {
                false => tunnel(stream, &expected),
                true => tunnel(secured(stream), &expected),
            }
        });
        let client = through(scheme, port);
        run(LIMIT, ask_twice(&client, url("https://model.test/"), &body));
        server.join().unwrap();
    }
}

#[test]
fn a_proxy_that_opens_no_tunnel_fails_the_request() {
    let long = format!("HTTP/1.1 200 OK\r\na: {}", "x".repeat(9000));
    for (answer, why) in [
        (
            "HTTP/1.1 407 No\r\n\r\n",
            "tunnel error: proxy authorization required",
        ),
        ("HTTP/1.1 502 No\r\n\r\n", "tunnel error: unsuccessful"),
        ("", "tunnel error: unexpected end of file"),
        (&*long, "tunnel error: proxy response headers too long"),
    ] {
        let answer = answer.to_owned();
        let (port, server) = serve(move |listener| {
            let mut stream = accept(&listener);
            read_head(&mut stream);
            let limit = stream.read_timeout().unwrap();
            (stream.set_read_timeout(Some(Duration::from_millis(50)))).unwrap();
            assert!(stream.read(&mut [0]).is_err(), "TLS started too early");
            stream.set_read_timeout(limit).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
            let _ = stream.shutdown(Shutdown::Write);
            let more = stream.read(&mut [0]);
            assert!(!matches!(more, Ok(1)), "TLS started without a tunnel");
        });
        let request = Request::new("GET", url("https://model.test/"));
        let client = through(Scheme::Http, port);
        let failed = run(LIMIT, async { client.send(request, b"").await.map(drop) }).unwrap_err();
        let is_final = matches!(failed, Error::Unusable(..));
        assert_eq!(is_final, why.ends_with("required"), "{failed:?}");
        assert_eq!(failed.cause(), why);
        server.join().unwrap();
    }
}

#[test]
fn a_proxy_without_a_host_is_not_passed_by() {
    let proxies = Proxies::of_variables(&[("HTTPS_PROXY", "http://:3128")]);
    let client = Client::with(Some(trusting().into()), proxies);
    let (port, server) = serve(|listener| {
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            listener.accept().is_err(),
            "the request went past the proxy"
        );
    });
    let request = Request::new("GET", url(format!("https://localhost:{port}/")));
    let failed = run(LIMIT, async { client.send(request, b"").await.map(drop) }).unwrap_err();
    assert!(matches!(failed, Error::Connect(..)), "{failed:?}");
    server.join().unwrap();
}

#[test]
fn a_socks_proxy_fails_every_request() {
    let client = through(Scheme::Socks("socks5".into()), 1);
    for address in ["http://a.test/", "https://a.test/"] {
        let request = Request::new("GET", url(address));
        let failed = run(LIMIT, async { client.send(request, b"").await.map(drop) }).unwrap_err();
        assert!(matches!(failed, Error::Unusable(..)), "{failed:?}");
        assert_eq!(failed.cause(), "unsupported scheme socks5");
    }
}
