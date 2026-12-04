//! The MCP client against the fake server of `testkit.rs`.

use std::time::Duration;

use serde_json::value::RawValue;
use tokio::time::Instant;

use super::client::{Client, Content, Error, PROTOCOL_VERSION, Timing, Tool};
use super::testkit::{FakeMcp, Reply, SERVER_VERSION, Seen, answer, standard};
use crate::model::responses::http_client;
use crate::model::testkit::run;

const LIMIT: Duration = Duration::from_secs(10);

const TOOLS: &str =
    r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}}]"#;

const TIMING: Timing = Timing {
    request: Duration::from_secs(5),
    call: Duration::from_secs(5),
};

fn client(server: &FakeMcp, headers: &[(&str, &str)], timing: Timing) -> Client {
    let http = http_client().expect("the HTTP client builds");
    Client::http(
        http,
        "t3-code",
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

#[test]
fn the_first_call_initializes_and_later_requests_carry_the_session() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let client = client(&server, &[], TIMING);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(server.seen().is_empty(), "nothing is sent before a call");

        let list = client.list_tools().await.expect("the list works");
        assert_eq!(names(&list.tools), ["tool_search"]);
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

        assert_eq!(names(&list.tools), ["a", "b"]);
        assert_eq!(
            list.tools[1].input_schema.get(),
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
fn a_list_says_whether_it_changed_since_the_last_one() {
    run(LIMIT, async {
        let mut lists = 0;
        let server = FakeMcp::start(move |seen| {
            if seen.method() != "tools/list" {
                return standard(seen, "s1", "[]");
            }
            lists += 1;
            let tools = if lists < 3 {
                TOOLS
            } else {
                r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}},{"name":"preview","inputSchema":{"type":"object"}}]"#
            };
            Reply::result(seen, &format!(r#"{{"tools":{tools}}}"#))
        })
        .await;
        let client = client(&server, &[], TIMING);

        assert!(client.list_tools().await.unwrap().changed);
        assert!(!client.list_tools().await.unwrap().changed);
        let third = client.list_tools().await.unwrap();
        assert!(third.changed);
        assert_eq!(names(&third.tools), ["tool_search", "preview"]);
    });
}

#[test]
fn a_call_answered_with_json() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let client = client(&server, &[], TIMING);

        let result = client
            .call_tool("preview", &args(r#"{"url": "http://x"}"#))
            .await
            .unwrap();
        assert_eq!(text(&result.content), "ran preview");
        assert!(!result.is_error);
        let call = server.seen().pop().unwrap();
        assert_eq!(call.message["params"]["arguments"]["url"], "http://x");
    });
}

#[test]
fn a_call_answered_with_an_event_stream_skips_the_messages_before_its_answer() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Sse {
                events: vec![
                    r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":"server-1","method":"ping"}"#.to_owned(),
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

        let result = client.call_tool("run", &args("{}")).await.unwrap();
        assert!(result.is_error);
        let structured = result.structured_content.as_ref().map(|raw| raw.get());
        assert_eq!(structured, Some(r#"{"ok": true}"#));
        let [
            Content::Text(text),
            Content::Image { data, mime_type },
            Content::Other(link),
        ] = result.content.as_slice()
        else {
            panic!("unexpected content {:?}", result.content);
        };
        assert_eq!(
            (text.as_str(), data.as_str(), mime_type.as_str()),
            ("done", "AAAA", "image/png")
        );
        assert_eq!(link.get(), r#"{"type":"resource_link","uri":"file:///x"}"#);
    });
}

#[test]
fn an_expired_session_starts_a_new_one_and_sends_the_request_again() {
    run(LIMIT, async {
        let mut sessions = 0;
        let server = FakeMcp::start(move |seen| match seen.method() {
            "initialize" => {
                sessions += 1;
                standard(seen, &format!("s{sessions}"), TOOLS)
            }
            "tools/call" if seen.header("mcp-session-id") == Some("s1") => {
                Reply::status(404, r#"{"error":"session not found"}"#)
            }
            _ => standard(seen, "unused", TOOLS),
        })
        .await;
        let client = client(&server, &[], TIMING);
        client.list_tools().await.unwrap();

        let result = client.call_tool("run", &args("{}")).await.unwrap();
        assert_eq!(text(&result.content), "ran run");
        assert_eq!(
            server.methods(),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call",
                "initialize",
                "notifications/initialized",
                "tools/call",
            ]
        );
        let seen = server.seen();
        assert_eq!(seen[4].header("mcp-session-id"), None);
        assert_eq!(seen[5].header("mcp-session-id"), Some("s2"));
        assert_eq!(seen[6].header("mcp-session-id"), Some("s2"));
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
            let error = client.call_tool("run", &args("{}")).await.unwrap_err();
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

#[test]
fn a_call_past_its_time_limit_is_outcome_unknown() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Hang,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let timing = Timing {
            call: Duration::from_millis(300),
            ..TIMING
        };
        let client = client(&server, &[], timing);
        client.list_tools().await.unwrap();

        let start = Instant::now();
        let error = client.call_tool("run", &args("{}")).await.unwrap_err();
        assert!(matches!(error, Error::OutcomeUnknown(_)), "{error:?}");
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert_eq!(
            server.methods().last().map(String::as_str),
            Some("tools/call")
        );
        assert_eq!(server.seen().len(), 4);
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

        let error = client.call_tool("run", &args("{}")).await.unwrap_err();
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
        ];
        let client = client(&server, &headers, TIMING);
        client.list_tools().await.unwrap();
        client.call_tool("run", &args("{}")).await.unwrap();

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

        let error = client.call_tool("run", &args("{}")).await.unwrap_err();
        let Error::Failed(message) = error else {
            panic!("expected a failure, got {error:?}");
        };
        assert!(message.contains("500"), "{message}");
        assert!(message.contains("not ready"), "{message}");
        assert_eq!(server.methods(), ["initialize"]);

        let list = client.list_tools().await.expect("the second try works");
        assert_eq!(names(&list.tools), ["tool_search"]);
    });
}
