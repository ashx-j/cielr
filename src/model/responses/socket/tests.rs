use super::super::tests::{
    COMPLETED, CREATED, LIMIT, MESSAGE_ADDED, MESSAGE_DONE, client, delta, fast, hello, prefix,
    user,
};
use super::*;
use crate::model::testkit::{
    Came, FakeCredentials, FakeServer, Part, Reply, Shake, a_moment, join2, run, sse_body,
};
use Came::{New, OverHttp, Whole};

type Sent = (Result<Finished, ModelError>, String);

fn on_socket(server: &FakeServer) -> Client<FakeCredentials> {
    server.compares(false);
    client(server.url(), fast()).over_websocket(Pause::default())
}

/// A client whose first request, over HTTP, had it open a socket. `server` still has `replies`.
async fn opened(server: &FakeServer, replies: Vec<Reply>) -> Client<FakeCredentials> {
    let client = on_socket(server);
    server.script(vec![hello()]);
    ask(&client, 0).await;
    settled(&client).await;
    assert!(is_open(&client));
    server.script(replies);
    client
}

/// Waits until the client opens no socket.
async fn settled(client: &Client<FakeCredentials>) {
    let slot = &client.sockets.as_ref().unwrap().slot;
    while matches!(*lock(slot), Slot::Opening { .. }) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn is_open(client: &Client<FakeCredentials>) -> bool {
    matches!(*lock(&client.sockets.as_ref().unwrap().slot), Slot::Idle(_))
}

async fn send(client: &Client<FakeCredentials>, items: &[InputItem], settled: usize) -> Sent {
    let prefix = prefix();
    let request = Request {
        prefix: &prefix,
        items,
    };
    let mut text = String::new();
    let sent = client.send_signed(None, &request, settled, |event| {
        if let StreamEvent::TextDelta(delta) = event {
            text.push_str(delta);
        }
    });
    (sent.await, text)
}

/// The items of request `number`, each of which got `hello` for an answer.
fn items(number: usize) -> Vec<InputItem> {
    let (_, answer) = MESSAGE_DONE.split_once("\"item\":").unwrap();
    let answer = answer.strip_suffix('}').unwrap();
    let answer = RawValue::from_string(answer.to_owned()).unwrap();
    let mut items = vec![user("0")];
    for number in 1..=number {
        items.push(InputItem::Raw(answer.clone()));
        items.push(user(&number.to_string()));
    }
    items
}

/// Sends request `number` and wants its whole answer.
async fn ask(client: &Client<FakeCredentials>, number: usize) {
    let (sent, text) = send(client, &items(number), 0).await;
    sent.unwrap_or_else(|error| panic!("request {number}: {error}"));
    assert_eq!(text, "Hello", "request {number}");
}

/// Its events, then `after` on the open socket.
fn hello_then(after: impl IntoIterator<Item = Part>) -> Reply {
    let events = [
        CREATED,
        MESSAGE_ADDED,
        &delta("Hello"),
        MESSAGE_DONE,
        COMPLETED,
    ];
    let mut parts = vec![Part::Bytes(sse_body(&events))];
    parts.extend(after);
    Reply::Sse(parts)
}

/// Has the socket quiet for longer than `SOCKET_QUIET`.
fn be_quiet(client: &Client<FakeCredentials>) {
    match &mut *lock(&client.sockets.as_ref().unwrap().slot) {
        Slot::Idle(held) => held.socket.be_quiet(),
        _ => panic!("no idle socket"),
    }
}

fn broken_events(last: &str) -> Reply {
    Reply::sse(&[CREATED, last])
}

const LIMIT_REACHED: &str = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"usage_limit_reached","message":"Later.","resets_at":1893456000}}}"#;

#[test]
fn requests_that_go_on_send_only_what_is_new() {
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let http = FakeServer::start((0..6).map(|_| hello()).collect()).await;
        let over_socket = opened(&server, (0..5).map(|_| hello()).collect()).await;
        let over_http = client(http.url(), fast());
        ask(&over_http, 0).await;
        for number in 0..5 {
            ask(&over_socket, number).await;
            ask(&over_http, number).await;
        }
        assert_eq!(server.came(), [OverHttp, Whole, New, New, New, New]);
        assert_eq!(server.handshakes(), 1);
        // The history that the provider put together is the one of a whole request.
        for (one, other) in server.seen().iter().zip(http.seen()) {
            assert_eq!(
                String::from_utf8_lossy(&one.body),
                String::from_utf8_lossy(&other.body)
            );
        }
    });
}

#[test]
fn a_request_that_does_not_go_on_is_whole() {
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, (0..9).map(|_| hello()).collect()).await;
        ask(&client, 0).await;

        // An item that the provider has otherwise, an answer that is not in the history, and one
        // item less than it has.
        let mut edited = items(1);
        edited[0] = user("other");
        let mut without = items(1);
        without.remove(1);
        for changed in [edited, without, items(0)] {
            send(&client, &changed, 0).await.0.unwrap();
        }
        ask(&client, 1).await;
        ask(&client, 2).await;
        assert_eq!(server.came()[1..], [Whole, Whole, Whole, Whole, New, New]);

        // A new level or tool among the new items, and a log that something else may have changed.
        let next = items(3);
        send(&client, &next, next.len()).await.0.unwrap();
        send(&client, &items(4), usize::MAX).await.0.unwrap();
        // Another front, such as another model's.
        let front = String::from_utf8(prefix())
            .unwrap()
            .replace("Read a", "Read the");
        let request = Request {
            prefix: front.as_bytes(),
            items: &items(5),
        };
        client.send_signed(None, &request, 0, |_| {}).await.unwrap();
        assert_eq!(server.came()[7..], [Whole, Whole, Whole]);
        assert_eq!(server.handshakes(), 1);
    });
}

#[test]
fn an_item_counts_the_same_before_and_after_it_is_in_the_log() {
    let json = r#"{"type":"message","role":"user","content":[]}"#;
    let raw = InputItem::Raw(RawValue::from_string(json.to_owned()).unwrap());
    assert_eq!(sum_of(&raw), Sum::of(json.as_bytes()));
    let image = |name: &str| InputItem::Message {
        role: Role::User,
        content: vec![Content::Image {
            path: name.into(),
            mime: "image/png",
        }],
    };
    assert_eq!(sum_of(&image("1.png")), sum_of(&image("1.png")));
    assert_ne!(sum_of(&image("1.png")), sum_of(&image("2.png")));
    assert_ne!(sum_of(&user("ab")), sum_of(&user("a")));
}

#[test]
fn a_request_never_waits_for_a_socket_and_one_that_does_not_open_pauses_all() {
    for shake in [
        Shake::Refuse(403),
        Shake::Refuse(401),
        Shake::Refuse(200),
        Shake::Close,
        Shake::Hang,
        Shake::Mute,
    ] {
        run(LIMIT, async {
            let server = FakeServer::start((0..3).map(|_| hello()).collect()).await;
            server.shakes([shake]);
            let client = on_socket(&server);
            let began = Instant::now();
            ask(&client, 0).await;
            // While the socket may still open, a request opens no other.
            ask(&client, 1).await;
            assert!(began.elapsed() < Duration::from_secs(1), "{shake:?}");
            settled(&client).await;
            assert!(!is_open(&client));
            ask(&client, 2).await;
            assert_eq!(server.came(), [OverHttp; 3], "{shake:?}");
            assert_eq!(server.handshakes(), 1, "{shake:?}");
        });
    }
}

#[test]
fn a_failure_before_the_answer_began_goes_over_http_whose_answer_counts() {
    let limit = r#"{"error":{"type":"usage_limit_reached","resets_at":1893456000}}"#;
    let error = |code| Reply::status(code, &[], r#"{"error":{"code":"no_sockets"}}"#);
    let text = |text: &str| Reply::Texts(vec![text.to_owned()]);
    let failures = [
        ("closed", Reply::Close),
        ("silent", Reply::Hang),
        ("late event", text(&delta("late"))),
        ("late end", text(COMPLETED)),
        ("no JSON", text("no")),
    ];
    for (name, failure) in failures {
        run(LIMIT, async {
            let server = FakeServer::start(Vec::new()).await;
            let client = opened(&server, vec![failure, hello()]).await;
            ask(&client, 0).await;
            assert_eq!(server.came()[1..], [Whole, OverHttp], "{name}");
            // Nothing of the history is lost with the socket.
            let bodies = server.seen().split_off(1);
            assert_eq!(bodies[0].body, bodies[1].body, "{name}");
        });
    }
    for code in [400, 401, 429, 500] {
        run(LIMIT, async {
            let server = FakeServer::start(Vec::new()).await;
            let client = opened(&server, vec![error(code), hello()]).await;
            ask(&client, 0).await;
            assert_eq!(server.came()[1..], [Whole, OverHttp], "{code}");
            assert_eq!(client.credentials.refreshes(), 0);

            settled(&client).await;
            server.script(vec![error(code), Reply::status(429, &[], limit)]);
            let error = send(&client, &items(1), 0).await.0.unwrap_err();
            assert_eq!(error.class, ErrorClass::UsageLimit, "{code}");
            assert_eq!(error.reset_at.as_deref(), Some("2030-01-01T00:00:00Z"));
            assert!(error.before_stream);
            assert_eq!(server.came()[3..], [Whole, OverHttp], "{code}");
        });
    }
}

#[test]
fn a_request_the_provider_may_have_counts_as_one_of_https_resends() {
    run(LIMIT, async {
        let closes = || (0..5).map(|_| Reply::Close).collect::<Vec<_>>();
        let server = FakeServer::start(Vec::new()).await;
        let over_socket = opened(&server, closes()).await;
        assert!(send(&over_socket, &items(0), 0).await.0.is_err());
        let http = FakeServer::start(closes()).await;
        assert!(
            send(&client(http.url(), fast()), &items(0), 0)
                .await
                .0
                .is_err()
        );
        assert_eq!(server.came().len() - 1, http.came().len());
    });
}

#[test]
fn an_answer_that_began_ends_as_over_http() {
    run(LIMIT, async {
        // Before any output it goes out again.
        let failed = r#"{"type":"response.failed","response":{"error":{"code":"server_error"}}}"#;
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![broken_events(failed), hello()]).await;
        ask(&client, 0).await;
        assert_eq!(server.came()[1..], [Whole, OverHttp]);

        let client = opened(&server, vec![broken_events(LIMIT_REACHED)]).await;
        let error = send(&client, &items(0), 0).await.0.unwrap_err();
        assert_eq!(error.class, ErrorClass::UsageLimit);
        assert_eq!(error.reset_at.as_deref(), Some("2030-01-01T00:00:00Z"));
        assert!(!error.before_stream);
        let ids = "request id unknown, response id resp_";
        assert!(error.message.contains(ids), "{}", error.message);
        assert_eq!(server.came()[3..], [OverHttp, Whole]);

        // After output it never does.
        for end in [Part::Cut, Part::Hang] {
            let said = Part::Bytes(sse_body(&[CREATED, MESSAGE_ADDED, &delta("Hel")]));
            let server = FakeServer::start(Vec::new()).await;
            let client = opened(&server, vec![Reply::Sse(vec![said, end])]).await;
            let (sent, text) = send(&client, &items(0), 0).await;
            assert!(sent.is_err());
            assert_eq!(text, "Hel");
            assert_eq!(server.came(), [OverHttp, Whole]);
        }
    });
}

#[test]
fn text_reaches_the_client_before_the_next_event_comes() {
    run(LIMIT, async {
        let said = Part::Bytes(sse_body(&[CREATED, &delta("Hel"), &delta("lo")]));
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![Reply::Sse(vec![said, Part::Hang])]).await;
        let (prefix, items) = (prefix(), items(0));
        let request = Request {
            prefix: &prefix,
            items: &items,
        };
        let (heard, hears) = tokio::sync::oneshot::channel();
        let mut heard = Some(heard);
        let sent = client.send_signed(None, &request, 0, |event| {
            if let (StreamEvent::TextDelta(_), Some(heard)) = (event, heard.take()) {
                heard.send(()).unwrap();
            }
        });
        tokio::select! {
            biased;
            _ = sent => panic!("the answer cannot end"),
            heard = hears => heard.unwrap(),
        }
    });
}

#[test]
fn an_error_names_the_request_id_of_its_event() {
    run(LIMIT, async {
        let created = CREATED.to_owned();
        let error = r#"{"type":"error","status":403,"headers":{"x-request-id":"req_7"},"error":{"message":"No."}}"#;
        let server = FakeServer::start(Vec::new()).await;
        let refuses = Reply::Texts(vec![created, error.to_owned()]);
        let client = opened(&server, vec![refuses]).await;
        let error = send(&client, &items(0), 0).await.0.unwrap_err();
        assert!(error.message.contains("HTTP 403"), "{}", error.message);
        assert!(
            error.message.contains("request id req_7"),
            "{}",
            error.message
        );
    });
}

#[test]
fn late_events_of_an_answer_are_never_part_of_the_next() {
    run(LIMIT, async {
        // They come with the next request.
        let late = Reply::Texts(vec![
            delta("late"),
            CREATED.to_owned(),
            COMPLETED.to_owned(),
        ]);
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![hello(), late, hello(), hello()]).await;
        for number in 0..3 {
            ask(&client, number).await;
            settled(&client).await;
        }
        assert_eq!(server.came()[1..], [Whole, New, OverHttp, Whole]);
        assert_eq!(server.handshakes(), 2);

        // They come before it.
        let late = Part::Bytes(sse_body(&[&delta("late")]));
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![hello_then([late]), hello()]).await;
        ask(&client, 0).await;
        a_moment().await;
        ask(&client, 1).await;
        settled(&client).await;
        assert_eq!(server.came()[1..], [Whole, OverHttp]);
        assert_eq!(server.handshakes(), 2);

        // An answer whose end has no id counts, as over HTTP, but nothing goes on from it.
        let nameless = [CREATED, MESSAGE_ADDED, &delta("Hello"), MESSAGE_DONE];
        let mut nameless = nameless.map(str::to_owned).to_vec();
        nameless.push(r#"{"type":"response.completed"}"#.to_owned());
        let client = opened(&server, vec![Reply::Texts(nameless)]).await;
        ask(&client, 0).await;
        assert!(!is_open(&client));

        // They say that another response ended.
        let ended = COMPLETED.replace("resp_1", "resp_0");
        let events = vec![CREATED.to_owned(), MESSAGE_ADDED.to_owned(), ended];
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![Reply::Texts(events)]).await;
        let error = send(&client, &items(0), 0).await.0.unwrap_err();
        assert!(
            (error.message).contains("another answer (event response.completed"),
            "{}",
            error.message
        );
    });
}

#[test]
fn an_event_about_no_answer_changes_nothing() {
    let notices = [
        (r#"{"type":"codex.rate_limits","rate_limits":{}}"#, true),
        (r#"{"type":"response.metadata","headers":{}}"#, true),
        (
            r#"{ "sequence_number": 1, "type": "response.metadata" }"#,
            true,
        ),
        (r#"{"type":"keepalive"}"#, true),
        (
            r#"{"type":"something.new","response":{"id":"resp_0"}}"#,
            true,
        ),
        (CREATED, false),
        (r#"{ "type": "response.output_text.delta" }"#, false),
        (r#"{"type":"error","status":429}"#, false),
        (r#"{"response":{}}"#, false),
        ("no", false),
    ];
    for (event, expected) in notices {
        assert_eq!(is_notice(event.as_bytes()), expected, "{event}");
    }
    let notices = (notices.iter()).filter_map(|(event, skipped)| skipped.then_some(*event));
    let notices: Vec<&str> = notices.collect();
    run(LIMIT, async {
        // Before an answer, between its events, and after it.
        let events = [
            CREATED,
            MESSAGE_ADDED,
            &delta("Hello"),
            MESSAGE_DONE,
            COMPLETED,
        ];
        let events = events.map(|event| [&notices[..], &[event]].concat());
        let said = Part::Bytes(sse_body(&[&events.concat()[..], &notices].concat()));
        let late = Part::Bytes(sse_body(&notices));
        let answer = Reply::Sse(vec![said, Part::Delay(Duration::from_millis(20)), late]);
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![answer, hello(), hello()]).await;
        ask(&client, 0).await;
        a_moment().await;
        for number in 1..3 {
            ask(&client, number).await;
        }
        assert_eq!(server.came()[1..], [Whole, New, New]);
        assert_eq!(server.handshakes(), 1);
    });
}

#[test]
fn a_response_the_provider_lost_costs_1_whole_request_on_the_same_socket() {
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, (0..3).map(|_| hello()).collect()).await;
        ask(&client, 0).await;
        server.forget();
        ask(&client, 1).await;
        ask(&client, 2).await;
        assert_eq!(server.came()[1..], [Whole, Whole, New]);
        assert_eq!(server.handshakes(), 1);
    });
}

#[test]
fn a_socket_that_ended_between_2_requests_makes_way_for_a_new_one() {
    run(LIMIT, async {
        // The server closes it, or it is no longer there, as after a laptop slept.
        for end in [Part::Cut, Part::Hang] {
            let is_silent = matches!(end, Part::Hang);
            let server = FakeServer::start(Vec::new()).await;
            let replies = vec![hello_then([end]), hello(), hello(), hello()];
            let client = opened(&server, replies).await;
            ask(&client, 0).await;
            a_moment().await;
            assert_eq!(is_open(&client), is_silent);
            if is_silent {
                be_quiet(&client);
            }
            let began = Instant::now();
            ask(&client, 1).await;
            assert!(began.elapsed() < SOCKET_ANSWERS + Duration::from_secs(1));
            settled(&client).await;
            ask(&client, 2).await;
            ask(&client, 3).await;
            assert_eq!(server.came()[1..], [Whole, OverHttp, Whole, New]);
            assert_eq!(server.handshakes(), 2);
        }
    });
}

#[test]
fn a_socket_closes_at_a_ping_after_5_minutes_without_a_request() {
    run(LIMIT, async {
        for (idle, closes) in [(SOCKET_IDLE / 2, false), (SOCKET_IDLE * 2, true)] {
            let server = FakeServer::start(Vec::new()).await;
            let pings = [Part::Delay(Duration::from_millis(100)), Part::Ping];
            let client = opened(&server, vec![hello_then(pings)]).await;
            ask(&client, 0).await;
            match &mut *lock(&client.sockets.as_ref().unwrap().slot) {
                Slot::Idle(held) => held.used = SystemTime::now() - idle,
                _ => panic!("no idle socket"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(is_open(&client), !closes, "{idle:?}");
        }
    });
}

#[test]
fn a_quiet_socket_that_is_still_there_goes_on() {
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![hello_then([Part::Ping]), hello()]).await;
        ask(&client, 0).await;
        a_moment().await;
        be_quiet(&client);
        ask(&client, 1).await;
        assert_eq!(server.came()[1..], [Whole, New]);
    });
}

#[test]
fn only_a_whole_answer_leaves_its_socket_open() {
    run(LIMIT, async {
        let cut = r#"{"type":"response.incomplete","response":{"status":"incomplete"}}"#;
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![broken_events(cut)]).await;
        let (sent, _) = send(&client, &items(0), 0).await;
        assert!(matches!(sent.unwrap().status, Status::Incomplete { .. }));
        assert!(!is_open(&client));

        // A cancel in the middle of the answer.
        let said = Part::Bytes(sse_body(&[CREATED, &delta("Hel")]));
        let slow = Reply::Sse(vec![said, Part::Hang]);
        let client = opened(&server, vec![hello(), slow, hello()]).await;
        ask(&client, 0).await;
        let next = items(1);
        let cancelled = timeout(Duration::from_millis(200), send(&client, &next, 0));
        assert!(cancelled.await.is_err());
        assert!(!is_open(&client));
        ask(&client, 1).await;
        assert_eq!(server.came()[2..], [OverHttp, Whole, New, OverHttp]);
    });
}

#[test]
fn another_token_gets_another_socket() {
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, (0..3).map(|_| hello()).collect()).await;
        ask(&client, 0).await;
        client.credentials.refresh("old").await.unwrap();
        ask(&client, 1).await;
        settled(&client).await;
        ask(&client, 2).await;
        assert_eq!(server.came()[1..], [Whole, OverHttp, Whole]);
        let tokens = server.seen().split_off(1);
        let tokens = tokens.iter().map(|seen| seen.header("authorization"));
        let new = Some("Bearer token-1");
        assert!(tokens.eq([Some("Bearer old"), new, new]));
    });
}

#[test]
fn a_thread_never_has_2_sockets() {
    run(LIMIT, async {
        let slow = || hello_after(Duration::from_millis(200));
        let server = FakeServer::start(Vec::new()).await;
        let client = opened(&server, vec![slow(), slow()]).await;
        join2(ask(&client, 0), ask(&client, 0)).await;
        let mut came = server.came().split_off(1);
        came.sort_by_key(|came| *came == OverHttp);
        assert_eq!(came, [Whole, OverHttp]);
        assert_eq!(server.handshakes(), 1);
    });
}

fn hello_after(wait: Duration) -> Reply {
    let Reply::Sse(mut parts) = hello() else {
        unreachable!("it is a stream");
    };
    parts.insert(0, Part::Delay(wait));
    Reply::Sse(parts)
}

#[test]
fn pauses_grow_until_a_socket_works() {
    let pause = Pause::default();
    let left = || lock(&pause.0).until.map(|until| until - Instant::now());
    let mut before = Duration::ZERO;
    for times in 0..10 {
        assert!(pause.allows());
        lock(&pause.0).start("test");
        // Another thread finds out the same.
        lock(&pause.0).start("test");
        assert!(!pause.allows());
        let now = left().unwrap();
        let expected = SOCKET_PAUSE_MAX.min(SOCKET_PAUSE * 2u32.pow(times));
        assert!(now > before && now <= expected, "{now:?}");
        before = now.min(SOCKET_PAUSE_MAX - Duration::from_secs(1));
        lock(&pause.0).until = Some(Instant::now());
    }
    pause.worked();
    lock(&pause.0).start("test");
    assert!(left().unwrap() <= SOCKET_PAUSE);
}

#[test]
fn sockets_pause_after_2_that_broke_at_once_but_not_after_one_that_worked() {
    run(LIMIT, async {
        let broken = || {
            let said = Part::Bytes(sse_body(&[CREATED, &delta("Hel")]));
            Reply::Sse(vec![said, Part::Cut])
        };
        let server = FakeServer::start(Vec::new()).await;
        let client = on_socket(&server);
        for _ in 0..2 {
            server.script(vec![hello(), broken()]);
            ask(&client, 0).await;
            settled(&client).await;
            assert!(send(&client, &items(0), 0).await.0.is_err());
        }
        server.script(vec![hello(), hello()]);
        ask(&client, 0).await;
        settled(&client).await;
        ask(&client, 1).await;
        assert_eq!(server.came()[..4], [OverHttp, Whole].repeat(2));
        assert_eq!(server.came()[4..], [OverHttp, OverHttp]);
        assert_eq!(server.handshakes(), 2);

        let server = FakeServer::start(Vec::new()).await;
        let client = on_socket(&server);
        for _ in 0..3 {
            server.script(vec![hello(), hello(), broken()]);
            ask(&client, 0).await;
            settled(&client).await;
            ask(&client, 0).await;
            assert!(send(&client, &items(1), 0).await.0.is_err());
        }
        assert_eq!(server.handshakes(), 3);
        assert_eq!(server.came(), [OverHttp, Whole, New].repeat(3));
    });
}

#[test]
fn a_refusal_ends_a_long_upload() {
    run(LIMIT, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let client = client(url, fast()).over_websocket(Pause::default());
        let sends = async {
            assert!(send(&client, &items(0), 0).await.0.is_ok());
            settled(&client).await;
            let whole = [user(&"a".repeat(8_000_000))];
            let began = Instant::now();
            assert!(send(&client, &whole, 0).await.0.is_ok());
            // Nothing ends an upload that hangs before `Timing::first_event`.
            assert!(
                began.elapsed() < fast().first_event,
                "{:?}",
                began.elapsed()
            );
        };
        join2(sends, refuse_early(&listener)).await;
    });
}

/// Answers a request with `COMPLETED`.
async fn answer_http(stream: &mut tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut request = Vec::new();
    while !request.ends_with(b"]}\r\n0\r\n\r\n") && !request.ends_with(b"]}") {
        assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
    }
    let body = sse_body(&[CREATED, COMPLETED]);
    let head = format!(
        "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    let answer = [head.as_bytes(), &body].concat();
    stream.write_all(&answer).await.unwrap();
}

/// Refuses a request on a WebSocket after its first bytes, reads no more of it, and answers over HTTP.
async fn refuse_early(listener: &tokio::net::TcpListener) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let (mut over_http, _) = listener.accept().await.unwrap();
    answer_http(&mut over_http).await;
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut key = String::new();
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        if let Some(given) = line.strip_prefix("sec-websocket-key: ") {
            given.trim().clone_into(&mut key);
        }
        if line == "\r\n" {
            break;
        }
    }
    let accept = http::accept_key(&key);
    let head = format!("HTTP/1.1 101 Yes\r\nsec-websocket-accept: {accept}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    // Its ping, then some of the request.
    stream.read_exact(&mut [0; 6]).await.unwrap();
    stream.write_all(&[0x8a, 0]).await.unwrap();
    stream.read_exact(&mut [0; 50_000]).await.unwrap();
    let error = r#"{"type":"error","status":429}"#;
    let frame = [&[0x81, error.len() as u8], error.as_bytes()].concat();
    stream.write_all(&frame).await.unwrap();

    let (mut over_http, _) = listener.accept().await.unwrap();
    answer_http(&mut over_http).await;
}
