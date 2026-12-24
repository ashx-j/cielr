//! The bytes of every kind of request cielR sends. A provider may count a change of them, a
//! header's place included, as another client.

use std::time::Duration;

use super::recorder::Recorder;
use super::{Client, Request, Url};
use crate::auth::chatgpt::{ChatGpt, Endpoints};
use crate::auth::store::Store;
use crate::identity::VERSION;
use crate::mcp::client::{Client as Mcp, HttpClients, Timing as McpTiming};
use crate::model::responses::{self, Timing};
use crate::model::testkit::{FakeCredentials, run};
use crate::model::{Api, catalog};

const LIMIT: Duration = Duration::from_secs(10);

/// `first` and `last` are the parts around the 2 lines that every request has. A request without
/// a body ends with an empty line.
fn expect(got: &str, first: &str, last: &str) {
    let last = if last.is_empty() { "\n" } else { last };
    let whole = format!("{first}user-agent: cielr/{VERSION}\nhost: ADDR\n{last}");
    assert_eq!(got, whole);
}

#[test]
fn model_requests_keep_their_bytes() {
    run(LIMIT, async {
        let server = Recorder::start();
        let http = Client::new().unwrap();
        let url = format!("{}/v1/responses", server.url);
        let timing = Timing {
            max_retries: 0,
            ..Timing::default()
        };
        let credentials = FakeCredentials::new("tok");
        let client = responses::Client::new(http.clone(), url.clone(), credentials, timing);
        let client = client.for_session("ses_1");
        let request = responses::Request {
            prefix: b"{\"input\":[1",
            items: &[],
        };
        let body = "transfer-encoding: chunked\n\nD\n{\"input\":[1]}\n0\n\n";
        let _ = client.send(&request, |_| ()).await;
        expect(
            &server.next(),
            "POST /v1/responses HTTP/1.1\nauthorization: Bearer tok\n\
             content-type: application/json\naccept: text/event-stream\nsession-id: ses_1\n",
            body,
        );
        let _ = client.send_apart(&request, |_| ()).await;
        expect(
            &server.next(),
            "POST /v1/responses HTTP/1.1\nauthorization: Bearer tok\n\
             content-type: application/json\naccept: text/event-stream\n",
            body,
        );
        let request = responses::Request {
            prefix: b"{\"messages\":[",
            items: &[],
        };
        let _ = client.on(Api::Anthropic).send(&request, |_| ()).await;
        expect(
            &server.next(),
            "POST /v1/responses HTTP/1.1\nanthropic-version: 2026-10-21\nx-api-key: tok\n\
             content-type: application/json\naccept: text/event-stream\n\
             anthropic-beta: mid-conversation-output-config-2026-07-01,\
             inline-tools-2026-09-15,thinking-binding-controls-2026-08-01\n",
            "transfer-encoding: chunked\n\nF\n{\"messages\":[]}\n0\n\n",
        );

        let list = format!("{}/v1/models?limit=1000", server.url);
        for (api, key) in [
            (Api::ChatGpt, "authorization: Bearer tok\n"),
            (
                Api::Anthropic,
                "anthropic-version: 2026-10-21\nx-api-key: tok\n",
            ),
        ] {
            let _ = catalog::fetch(&http, &list, &FakeCredentials::new("tok"), api).await;
            let lines =
                format!("GET /v1/models?limit=1000 HTTP/1.1\n{key}accept: application/json\n");
            expect(&server.next(), &lines, "");
        }

        // What `prewarm` sends.
        let head = Request::new("HEAD", Url::parse(&url).unwrap());
        assert!(http.send(head, b"").await.is_ok());
        expect(
            &server.next(),
            "HEAD /v1/responses HTTP/1.1\naccept: */*\n",
            "",
        );
    });
}

#[test]
fn sign_in_requests_keep_their_bytes() {
    run(LIMIT, async {
        let server = Recorder::start();
        let home = std::env::temp_dir().join(format!("cielr-golden-{}", std::process::id()));
        let http = Client::new().unwrap();
        let chatgpt = ChatGpt::new(Store::new(&home), http, Endpoints::default());
        let sent = chatgpt
            .post_form(&server.url, &[("a", "b c&"), ("d", "é")])
            .await;
        assert_eq!(sent, Ok((400, serde_json::json!({}))));
        expect(
            &server.next(),
            "POST / HTTP/1.1\ncontent-type: application/x-www-form-urlencoded\n\
             accept: application/json\n",
            "content-length: 17\n\na=b+c%26&d=%C3%A9",
        );
        assert!(chatgpt.get_json(&server.url).await.is_err());
        expect(
            &server.next(),
            "GET / HTTP/1.1\naccept: application/json\n",
            "",
        );
    });
}

#[test]
fn mcp_requests_keep_their_bytes() {
    run(LIMIT, async {
        let server = Recorder::start();
        let headers = [
            ("X-Two", "a"),
            ("Authorization", "Bearer m"),
            ("x-two", "b"),
            ("X-User", "Müller"),
        ];
        let url = format!("{}/mcp?x=1", server.url);
        let clients = HttpClients::default();
        let mcp = Mcp::http(&clients, "ciel", &url, headers, McpTiming::default()).unwrap();
        assert!(mcp.list_tools().await.is_err());
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"cielr","version":"{VERSION}"}}}}}}"#
        );
        expect(
            &server.next(),
            "POST /mcp?x=1 HTTP/1.1\nx-two: a\nx-two: b\nauthorization: Bearer m\nx-user: Müller\n\
             content-type: application/json\naccept: application/json, text/event-stream\n",
            &format!("content-length: {}\n\n{body}", body.len()),
        );
    });
}
