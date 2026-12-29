//! The MCP client against the fake server of `testkit.rs`.

mod toolbox;
mod user;

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::value::RawValue;
use tokio::time::Instant;

use super::client::{Client, Content, Error, HttpClients, PROTOCOL_VERSION, Timing, Tool};
use super::testkit::{FakeMcp, Reply, SERVER_VERSION, Seen, answer, standard};
use crate::limits::{MCP_ANSWER_MAX_BYTES, SSE_EVENT_MAX_BYTES};
use crate::model::testkit::run;

const LIMIT: Duration = Duration::from_secs(10);

const MIB: usize = 1024 * 1024;

/// The URL of the MCP server `proxy_child` lists.
const CHILD_URL_ENV: &str = "CIELR_TEST_MCP_URL";

const TOOLS: &str =
    r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}}]"#;

const TIMING: Timing = Timing {
    request: Duration::from_secs(5),
    call: Duration::from_secs(5),
    list: Duration::from_secs(5),
    start: Duration::from_secs(5),
};

fn client(server: &FakeMcp, headers: &[(&str, &str)], timing: Timing) -> Client {
    Client::http(
        &HttpClients::default(),
        "ciel",
        &server.url(),
        headers.iter().copied(),
        timing,
    )
    .expect("the server's URL and headers are usable")
}

fn names(tools: &[Tool]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

fn args(json: &str) -> Box<RawValue> {
    RawValue::from_string(json.to_owned()).expect("valid JSON")
}

fn text(content: &[Content]) -> &str {
    match content {
        [Content::Text(text)] => text,
        other => panic!("expected one text block, got {other:?}"),
    }
}

/// The methods the server read, without the `notifications/cancelled` the client sends in the
/// background.
fn requests(server: &FakeMcp) -> Vec<String> {
    let mut methods = server.methods();
    methods.retain(|method| method != "notifications/cancelled");
    methods
}

/// The first request the server read that `matches`, once it arrives. Background sends arrive
/// after the call that caused them returned.
async fn wait_for(server: &FakeMcp, matches: impl Fn(&Seen) -> bool) -> Seen {
    loop {
        if let Some(seen) = server.seen().into_iter().find(|seen| matches(seen)) {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The `notifications/cancelled` for the request with id `id`, once it arrives.
async fn cancelled(server: &FakeMcp, id: &serde_json::Value) -> Seen {
    wait_for(server, |seen| {
        seen.method() == "notifications/cancelled" && seen.message["params"]["requestId"] == *id
    })
    .await
}

#[test]
fn a_session_id_goes_back_as_it_came() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "sé 1", TOOLS)).await;
        let client = client(&server, &[], TIMING);
        client.list_tools().await.expect("the list works");
        assert_eq!(server.seen()[2].header("mcp-session-id"), Some("sé 1"));
    });
}

#[test]
fn the_first_call_initializes_and_later_requests_carry_the_session() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let client = client(&server, &[], TIMING);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(server.seen().is_empty(), "nothing is sent before a call");

        let list = client.list_tools().await.expect("the list works");
        assert_eq!(names(&list), ["tool_search"]);
        let seen = server.seen();
        assert_eq!(
            server.methods(),
            ["initialize", "notifications/initialized", "tools/list"]
        );
        assert_eq!(
            seen[0].message["params"]["protocolVersion"],
            PROTOCOL_VERSION
        );
        assert_eq!(seen[0].header("mcp-session-id"), None);
        assert_eq!(seen[0].header("mcp-protocol-version"), None);
        for later in &seen[1..] {
            assert_eq!(later.header("mcp-session-id"), Some("s1"));
            assert_eq!(later.header("mcp-protocol-version"), Some(SERVER_VERSION));
            assert_eq!(
                later.header("accept"),
                Some("application/json, text/event-stream")
            );
        }
    });
}

#[test]
fn a_list_follows_every_page_and_keeps_schemas_byte_for_byte() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/list" if seen.message["params"]["cursor"] == "p2" => Reply::result(
                seen,
                r#"{"tools":[{"name":"b","inputSchema":{ "type" : "object","properties":{"z":{},"a":{}} }}]}"#,
            ),
            "tools/list" => Reply::result(
                seen,
                r#"{"tools":[{"name":"a","inputSchema":{"type":"object"}}],"nextCursor":"p2"}"#,
            ),
            _ => standard(seen, "s1", "[]"),
        })
        .await;
        let list = client(&server, &[], TIMING).list_tools().await.unwrap();

        assert_eq!(names(&list), ["a", "b"]);
        assert_eq!(
            list[1].input_schema.get(),
            r#"{ "type" : "object","properties":{"z":{},"a":{}} }"#
        );
        let lists: Vec<Seen> = server
            .seen()
            .into_iter()
            .filter(|seen| seen.method() == "tools/list")
            .collect();
        assert_eq!(lists.len(), 2);
        assert!(lists[0].message["params"].get("cursor").is_none());
    });
}

#[test]
fn a_call_answered_with_json() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let client = client(&server, &[], TIMING);

        let result = client
            .call_tool(
                "preview",
                &args(r#"{"url": "http://x"}"#),
                false,
                &Cell::default(),
            )
            .await
            .unwrap();
        assert_eq!(text(&result.content), "ran preview");
        assert!(!result.is_error);
        let call = server.seen().pop().unwrap();
        assert_eq!(call.message["params"]["arguments"]["url"], "http://x");
    });
}

#[test]
fn a_call_answered_with_an_event_stream_answers_the_servers_requests_and_skips_the_rest() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Sse {
                events: vec![
                    r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":"server-1","method":"ping"}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":7,"method":"sampling/createMessage","params":{}}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":99,"result":{"content":[{"type":"text","text":"another request's"}]}}"#.to_owned(),
                    answer(
                        seen,
                        r#"{"content":[{"type":"text","text":"done"},{"type":"image","data":"AAAA","mimeType":"image/png"},{"type":"resource_link","uri":"file:///x"}],"structuredContent":{"ok": true},"isError":true}"#,
                    ),
                ],
                cut: false,
            },
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let result = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap();
        assert!(result.is_error);
        let structured = result.structured_content.as_ref().map(|raw| raw.get());
        assert_eq!(structured, Some(r#"{"ok": true}"#));
        let [
            Content::Text(text),
            Content::Image { data },
            Content::Other(link),
        ] = result.content.as_slice()
        else {
            panic!("unexpected content {:?}", result.content);
        };
        assert_eq!((text.as_str(), data.as_str()), ("done", "AAAA"));
        assert_eq!(link.get(), r#"{"type":"resource_link","uri":"file:///x"}"#);

        let pong = wait_for(&server, |seen| seen.message["id"] == "server-1").await;
        assert_eq!(pong.message["result"], serde_json::json!({}));
        assert_eq!(pong.header("mcp-session-id"), Some("s1"));
        let refused = wait_for(&server, |seen| seen.message["id"] == 7).await;
        assert_eq!(refused.message["error"]["code"], -32601);
    });
}

#[test]
fn a_call_answered_with_an_error_failed_unless_the_server_broke_at_it() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| {
            let error = |status, code: i32| {
                let (id, error) = (
                    &seen.message["id"],
                    format!(r#"{{"code":{code},"message":"why"}}"#),
                );
                Reply::status(
                    status,
                    &format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{error}}}"#),
                )
            };
            match seen.message["params"]["name"].as_str() {
                Some("bad arguments") => error(200, -32602),
                Some("internal") => error(200, -32603),
                Some("own code") => error(200, -32000),
                Some("bad request") => error(400, -32602),
                Some("failed request") => error(400, -32000),
                Some("other request") => Reply::status(
                    400,
                    r#"{"id":999,"error":{"code":-32000,"message":"other"}}"#,
                ),
                Some("broken") => error(503, -32602),
                Some("refused") => Reply::status(403, "why"),
                Some("gateway") => Reply::status(502, "why"),
                _ => standard(seen, "s1", TOOLS),
            }
        })
        .await;
        let client = client(&server, &[], TIMING);

        for (name, may_have_run, words) in [
            ("bad arguments", false, "-32602: why"),
            ("internal", true, "-32603: why"),
            ("own code", true, "-32000: why"),
            ("bad request", false, "-32602: why"),
            ("failed request", true, "-32000: why"),
            ("other request", false, "HTTP 400"),
            ("broken", true, "HTTP 503"),
            ("refused", false, "403 Forbidden: why"),
            ("gateway", true, "502 Bad Gateway: why"),
        ] {
            let error = client
                .call_tool(name, &args("{}"), false, &Cell::default())
                .await
                .unwrap_err();
            assert_eq!(
                matches!(error, Error::OutcomeUnknown(_)),
                may_have_run,
                "{error}"
            );
            assert!(error.to_string().contains(words), "{error}");
        }
        let calls = requests(&server).into_iter().filter(|m| m == "tools/call");
        assert_eq!(calls.count(), 9, "none is sent again");
    });
}

#[test]
fn a_json_answer_past_its_size_limit_is_outcome_unknown() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => {
                let text = "x".repeat(MCP_ANSWER_MAX_BYTES);
                let result = format!(r#"{{"content":[{{"type":"text","text":"{text}"}}]}}"#);
                Reply::result(seen, &result)
            }
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let error = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        let Error::OutcomeUnknown(message) = error else {
            panic!("expected an unknown outcome, got {error:?}");
        };
        assert!(message.contains("grew past"), "{message}");
    });
}

#[test]
fn an_event_streams_size_limit_counts_its_answer_not_the_events_before_it() {
    run(LIMIT, async {
        let mut calls = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "tools/call" => {
                calls += 1;
                let log = format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/message","params":{{"data":"{}"}}}}"#,
                    "x".repeat(MIB)
                );
                let mut events = vec![log; SSE_EVENT_MAX_BYTES / MIB + 1];
                let text = if calls == 1 {
                    "done".to_owned()
                } else {
                    "x".repeat(SSE_EVENT_MAX_BYTES)
                };
                let result = format!(r#"{{"content":[{{"type":"text","text":"{text}"}}]}}"#);
                events.push(answer(seen, &result));
                Reply::Sse { events, cut: false }
            }
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let result = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap();
        assert_eq!(text(&result.content), "done");
        let error = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        let Error::OutcomeUnknown(message) = error else {
            panic!("expected an unknown outcome, got {error:?}");
        };
        assert!(message.contains("grew past"), "{message}");
    });
}

#[test]
fn a_list_starts_a_new_session_after_a_404_once_and_a_call_is_never_sent_again() {
    run(LIMIT, async {
        let mut sessions = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "initialize" => {
                sessions += 1;
                standard(seen, &format!("s{sessions}"), TOOLS)
            }
            "tools/list" | "tools/call" if seen.header("mcp-session-id") != Some("s2") => {
                Reply::status(404, r#"{"error":"session not found"}"#)
            }
            _ => standard(seen, "unused", TOOLS),
        })
        .await;
        let first = client(&server, &[], TIMING);

        let error = first
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        let Error::OutcomeUnknown(message) = error else {
            panic!("expected an unknown outcome, got {error:?}");
        };
        assert!(message.contains("its session ended"), "{message}");
        let handshake = ["initialize", "notifications/initialized"];
        let methods = [&handshake[..], &["tools/call"]].concat();
        assert_eq!(server.methods(), methods);

        let result = first
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap();
        assert_eq!(text(&result.content), "ran run");
        let methods = [&methods[..], &methods].concat();
        assert_eq!(server.methods(), methods);
        assert_eq!(server.seen()[3].header("mcp-session-id"), None);

        // Its sessions are `s3` and `s4`.
        let second = client(&server, &[], TIMING);
        let error = second.list_tools().await.unwrap_err();
        assert!(matches!(error, Error::Failed(_)), "{error:?}");
        let list = [&handshake[..], &["tools/list"]].concat();
        assert_eq!(server.methods()[6..], [&list[..], &list].concat());
    });
}

#[test]
fn a_renewed_list_starts_again_at_the_first_page() {
    run(LIMIT, async {
        let mut sessions = 0;
        let server = FakeMcp::start(move |seen| {
            if seen.method() == "initialize" {
                sessions += 1;
            }
            if seen.method() != "tools/list" {
                return standard(seen, &format!("s{sessions}"), "[]");
            }
            match (
                seen.header("mcp-session-id"),
                seen.message["params"]["cursor"].as_str(),
            ) {
                (Some("s1"), None) => Reply::result(
                    seen,
                    r#"{"tools":[{"name":"old","inputSchema":{}}],"nextCursor":"expired"}"#,
                ),
                (Some("s1"), Some("expired")) => Reply::status(404, ""),
                (Some("s2"), None) => Reply::result(
                    seen,
                    r#"{"tools":[{"name":"new","inputSchema":{}}],"nextCursor":"fresh"}"#,
                ),
                (Some("s2"), Some("fresh")) => {
                    Reply::result(seen, r#"{"tools":[{"name":"last","inputSchema":{}}]}"#)
                }
                _ => Reply::status(400, "wrong cursor"),
            }
        })
        .await;
        let tools = client(&server, &[], TIMING).list_tools().await.unwrap();
        assert_eq!(names(&tools), ["new", "last"]);
        assert_eq!(
            server
                .methods()
                .iter()
                .filter(|m| *m == "tools/list")
                .count(),
            4
        );
    });
}

#[test]
fn a_redirect_is_not_followed() {
    run(LIMIT, async {
        let other = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let location = other.url();
        let server = FakeMcp::start(move |_| Reply::Json {
            status: 307,
            headers: vec![("location".to_owned(), location.clone())],
            body: String::new(),
        })
        .await;

        let error = client(&server, &[], TIMING).list_tools().await.unwrap_err();
        assert!(error.to_string().contains("307"), "{error}");
        assert!(other.seen().is_empty());
    });
}

#[test]
#[ignore = "the test below runs it with a proxy set"]
fn proxy_child() {
    let Ok(url) = std::env::var(CHILD_URL_ENV) else {
        return;
    };
    run(LIMIT, async {
        let client = Client::http(&HttpClients::default(), "ciel", &url, [], TIMING).unwrap();
        client.list_tools().await.unwrap();
    });
}

#[test]
fn a_proxy_never_sees_a_request() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let proxy = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["mcp::tests::proxy_child", "--exact", "--ignored"])
            .env(CHILD_URL_ENV, server.url())
            .stdout(std::process::Stdio::null());
        for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            child.env(name, proxy.url());
        }
        for name in ["NO_PROXY", "no_proxy"] {
            child.env_remove(name);
        }
        assert!(child.status().await.unwrap().success());
        assert!(proxy.seen().is_empty());
        assert!(server.methods().contains(&"tools/list".to_owned()));
    });
}

#[test]
fn a_tool_that_cannot_be_read_leaves_the_others() {
    run(LIMIT, async {
        let tools = r#"[{"name":"a"},{"name":7,"inputSchema":{}},{"name":"b","inputSchema":{}}]"#;
        let server = FakeMcp::start(move |seen| standard(seen, "s1", tools)).await;
        let list = client(&server, &[], TIMING).list_tools().await.unwrap();
        assert_eq!(names(&list), ["b"]);
    });
}

#[test]
fn a_tool_with_null_annotations_is_listed_as_one_that_may_change_something() {
    run(LIMIT, async {
        let tools = r#"[{"name":"a","inputSchema":{},"annotations":null},{"name":"b","inputSchema":{},"annotations":{"readOnlyHint":null}}]"#;
        let server = FakeMcp::start(move |seen| standard(seen, "s1", tools)).await;
        let list = client(&server, &[], TIMING).list_tools().await.unwrap();
        assert_eq!(names(&list), ["a", "b"]);
        assert!(list.iter().all(|tool| !tool.annotations.read_only_hint));
    });
}

#[test]
fn a_session_whose_handshake_failed_is_ended() {
    run(LIMIT, async {
        let mut sessions = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "initialize" => {
                sessions += 1;
                standard(seen, &format!("s{sessions}"), TOOLS)
            }
            "notifications/initialized" if seen.header("mcp-session-id") == Some("s1") => {
                Reply::status(500, "{}")
            }
            _ => standard(seen, "unused", TOOLS),
        })
        .await;
        let client = client(&server, &[("Authorization", "Bearer t")], TIMING);
        client.list_tools().await.unwrap_err();
        client.list_tools().await.unwrap();

        let ended = wait_for(&server, |seen| seen.method() == "DELETE").await;
        assert_eq!(ended.header("mcp-session-id"), Some("s1"));
        assert_eq!(ended.header("authorization"), Some("Bearer t"));
    });
}

#[test]
fn a_call_whose_connection_drops_is_outcome_unknown_and_not_sent_again() {
    run(LIMIT, async {
        let mut calls = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "tools/call" => {
                calls += 1;
                match calls {
                    1 => Reply::Close,
                    _ => Reply::Sse {
                        events: vec![
                            r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#.to_owned(),
                        ],
                        cut: true,
                    },
                }
            }
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        for _ in 0..2 {
            let error = client
                .call_tool("run", &args("{}"), false, &Cell::default())
                .await
                .unwrap_err();
            let Error::OutcomeUnknown(message) = error else {
                panic!("expected an unknown outcome, got {error:?}");
            };
            assert!(message.contains("outcome is unknown"), "{message}");
        }
        let calls = server
            .methods()
            .iter()
            .filter(|m| *m == "tools/call")
            .count();
        assert_eq!(calls, 2, "each call was sent once");
    });
}

/// The server resets the connection it kept, and cielR has not heard of it when it sends the call.
#[test]
fn a_call_on_a_connection_the_server_closed_goes_out_on_a_new_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let (reset, resets) = mpsc::channel();
    let (done, dropped) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let answer_calls = |calls: usize| {
            let (mut stream, _) = listener.accept().unwrap();
            let mut answered = 0;
            while answered < calls {
                let message = read_message(&mut stream);
                let result = match message["method"].as_str().unwrap() {
                    "initialize" => format!(r#"{{"protocolVersion":"{SERVER_VERSION}"}}"#),
                    "tools/call" => {
                        answered += 1;
                        r#"{"content":[{"type":"text","text":"ran"}]}"#.to_owned()
                    }
                    _ => {
                        let accepted = b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n";
                        stream.write_all(accepted).unwrap();
                        continue;
                    }
                };
                let id = &message["id"];
                let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                stream.write_all((head + &body).as_bytes()).unwrap();
            }
            stream
        };
        let kept = answer_calls(1);
        resets.recv().unwrap();
        let options = socket2::SockRef::from(&kept);
        options.set_linger(Some(Duration::ZERO)).unwrap();
        drop(kept);
        done.send(()).unwrap();
        answer_calls(1);
    });
    run(LIMIT, async {
        let client = Client::http(&HttpClients::default(), "ciel", &url, [], TIMING).unwrap();
        for call in 0..2 {
            if call == 1 {
                reset.send(()).unwrap();
                // Blocks the runtime, so that it cannot see the reset.
                dropped.recv().unwrap();
            }
            let sent = Cell::default();
            let answer = client
                .call_tool("run", &args("{}"), false, &sent)
                .await
                .unwrap();
            assert_eq!(text(&answer.content), "ran");
            assert!(sent.get());
        }
    });
    server.join().unwrap();
}

#[test]
fn a_connection_whose_event_stream_ends_after_the_answer_is_used_again() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let (answered, answers) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..4 {
            let message = read_message(&mut stream);
            let Some(id) = message.get("id") else {
                let accepted = b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n";
                stream.write_all(accepted).unwrap();
                continue;
            };
            let result = format!(r#"{{"protocolVersion":"{SERVER_VERSION}","content":[]}}"#);
            let event =
                format!("data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n\n");
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked";
            let chunk = format!("{head}\r\n\r\n{:x}\r\n{event}\r\n", event.len());
            let mut rest = chunk.into_bytes();
            if message["method"] == "tools/call" {
                stream.write_all(&rest).unwrap();
                answers.recv().unwrap();
                rest.clear();
            }
            // The start of the session waits for no end, so that comes in 1 piece with the answer.
            rest.extend(b"0\r\n\r\n");
            stream.write_all(&rest).unwrap();
        }
    });
    run(LIMIT, async {
        let client = Client::http(&HttpClients::default(), "ciel", &url, [], TIMING).unwrap();
        for _ in 0..2 {
            let sent = Cell::default();
            client
                .call_tool("run", &args("{}"), false, &sent)
                .await
                .unwrap();
            answered.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    server.join().unwrap();
}

/// Reads one request, and gives the JSON-RPC message in it.
fn read_message(stream: &mut impl Read) -> serde_json::Value {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "));
    let mut body = vec![0; length.unwrap().parse().unwrap()];
    stream.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn a_call_past_its_time_limit_is_outcome_unknown() {
    call_past_its_time_limit(|| Reply::Hang);
    call_past_its_time_limit(|| Reply::Endless);
}

fn call_past_its_time_limit(reply: fn() -> Reply) {
    run(LIMIT, async {
        let server = FakeMcp::start(move |seen| match seen.method() {
            "tools/call" => reply(),
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let timing = Timing {
            request: Duration::from_millis(300),
            call: Duration::from_millis(900),
            ..TIMING
        };
        let client = client(&server, &[], timing);
        client.list_tools().await.unwrap();

        let start = Instant::now();
        let error = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::OutcomeUnknown(_)), "{error:?}");
        let elapsed = start.elapsed();
        assert!(elapsed >= timing.call, "the call has its own limit");
        assert!(elapsed < 3 * timing.call, "{elapsed:?}");
        let call = server.seen().pop().unwrap();
        assert_eq!(call.method(), "tools/call");
        cancelled(&server, &call.message["id"]).await;
        assert_eq!(requests(&server).len(), 4, "the call was sent once");
    });
}

#[test]
fn a_call_dropped_while_it_runs_is_cancelled() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Hang,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);
        client.list_tools().await.unwrap();

        let arguments = args("{}");
        let sent = Cell::default();
        let call = client.call_tool("run", &arguments, false, &sent);
        let stopped = tokio::time::timeout(Duration::from_millis(300), call).await;
        assert!(stopped.is_err(), "the call still waited");
        let call = server.seen().pop().unwrap();
        assert_eq!(call.method(), "tools/call");
        let cancel = cancelled(&server, &call.message["id"]).await;
        assert_eq!(cancel.header("mcp-session-id"), Some("s1"));
    });
}

#[test]
fn retrying_initialize_releases_the_session_of_the_broken_answer() {
    run(LIMIT, async {
        let mut first = true;
        let server = FakeMcp::start(move |seen| {
            if seen.method() == "initialize" && std::mem::take(&mut first) {
                return Reply::Json {
                    status: 200,
                    headers: vec![("mcp-session-id".into(), "s1".into())],
                    body: "{".into(),
                };
            }
            standard(seen, "s2", TOOLS)
        })
        .await;
        let client = client(&server, &[], TIMING);
        client.list_tools().await.unwrap();
        client.end_session().unwrap().await.unwrap();
        wait_for(&server, |seen| {
            seen.method() == "DELETE" && seen.header("mcp-session-id") == Some("s1")
        })
        .await;
        let seen = server.seen();
        let mut ended = Vec::new();
        for request in &seen {
            let session = request.header("mcp-session-id");
            match request.method() {
                "DELETE" => ended.push(session.unwrap()),
                "initialize" => assert_eq!(session, None),
                _ => assert_eq!(session, Some("s2")),
            }
        }
        ended.sort_unstable();
        assert_eq!(ended, ["s1", "s2"]);
    });
}

#[test]
fn initialize_and_list_are_sent_again_once_when_their_answer_is_lost() {
    run(LIMIT, async {
        let mut initializes = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "initialize" => {
                initializes += 1;
                match initializes {
                    1 => Reply::Close,
                    _ => standard(seen, "s1", TOOLS),
                }
            }
            "tools/list" => Reply::Close,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let error = client.list_tools().await.unwrap_err();
        let Error::Failed(message) = error else {
            panic!("expected a failure, got {error:?}");
        };
        assert!(!message.contains("outcome is unknown"), "{message}");
        assert_eq!(
            requests(&server),
            [
                "initialize",
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/list",
            ]
        );
        let seen = server.seen();
        let ids: Vec<_> = seen
            .iter()
            .filter(|seen| seen.method() == "tools/list")
            .map(|seen| &seen.message["id"])
            .collect();
        assert_ne!(ids[0], ids[1], "the second list has a new id");
    });
}

#[test]
fn a_server_that_chooses_an_unknown_protocol_version_fails_the_handshake() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "initialize" => Reply::result(
                seen,
                r#"{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"old","version":"1"}}"#,
            ),
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let error = client.list_tools().await.unwrap_err();
        let Error::Failed(message) = error else {
            panic!("expected a failure, got {error:?}");
        };
        assert!(message.contains("2024-11-05"), "{message}");
        assert_eq!(server.methods(), ["initialize"]);
    });
}

#[test]
fn a_call_that_cannot_connect_failed_without_running() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let client = client(&server, &[], TIMING);
        client.list_tools().await.unwrap();
        server.stop();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let error = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        let Error::Failed(message) = error else {
            panic!("expected a failure, got {error:?}");
        };
        assert!(message.contains("could not be reached"), "{message}");
        assert_eq!(server.seen().len(), 3, "the call never arrived");
    });
}

#[test]
fn the_activation_headers_go_out_unchanged_with_every_request() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let headers = [
            ("Authorization", "Bearer Secret Token"),
            ("t3-tool-exposure", "deferred"),
            ("Accept", "text/plain"),
            ("MCP-Session-Id", "forged"),
        ];
        let client = client(&server, &headers, TIMING);
        client.list_tools().await.unwrap();
        client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap();

        let protocol = [
            "host",
            "content-type",
            "content-length",
            "accept",
            "user-agent",
            "mcp-session-id",
            "mcp-protocol-version",
        ];
        for seen in server.seen() {
            let count = |name: &str| seen.headers.iter().filter(|(n, _)| n == name).count();
            assert_eq!(count("accept"), 1, "cielR's Accept only");
            let session = (seen.method() != "initialize").then_some("s1");
            assert_eq!(seen.header("mcp-session-id"), session);
            assert!(count("mcp-session-id") <= 1);
            assert_eq!(seen.header("authorization"), Some("Bearer Secret Token"));
            assert_eq!(seen.header("t3-tool-exposure"), Some("deferred"));
            for (name, _) in &seen.headers {
                assert!(
                    protocol.contains(&name.as_str())
                        || name == "authorization"
                        || name == "t3-tool-exposure",
                    "cielR added header {name}"
                );
            }
        }
    });
}

#[test]
fn a_failed_initialize_is_an_error_and_the_next_call_tries_again() {
    run(LIMIT, async {
        let mut initializes = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "initialize" => {
                initializes += 1;
                if initializes == 1 {
                    Reply::status(500, r#"{"error":"not ready"}"#)
                } else {
                    standard(seen, "s1", TOOLS)
                }
            }
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);

        let error = client
            .call_tool("run", &args("{}"), false, &Cell::default())
            .await
            .unwrap_err();
        let Error::Failed(message) = error else {
            panic!("expected a failure, got {error:?}");
        };
        assert!(message.contains("500"), "{message}");
        assert!(message.contains("not ready"), "{message}");
        assert_eq!(server.methods(), ["initialize"]);

        let list = client.list_tools().await.expect("the second try works");
        assert_eq!(names(&list), ["tool_search"]);
    });
}
