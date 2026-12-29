//! The toolbox against the fake server of `testkit.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::approvals::Owner;
use crate::limits::TOOL_RESULT_MAX_BYTES;
use crate::mcp::sdk_server::{is_taken, mcp_tool};
use crate::mcp::toolbox::{CIEL, Call, Found, HttpServer, Offers, Servers, Toolbox};
use crate::mcp::user::Folders;
use crate::tools::test_support::Scratch;
use crate::tools::{self, CancelSignal, ToolOutput};

const FOUND: &str = r#"[{"name":"tool_search","inputSchema":{"type":"object"}},{"name":"preview_open","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]"#;

const CIEL_TOOL: Found = Found {
    owner: Owner::Ciel,
    read_only: false,
    connected: true,
};

fn http_server(server: &FakeMcp) -> HttpServer {
    HttpServer {
        name: "ciel".to_owned(),
        url: server.url(),
        headers: Vec::new(),
    }
}

fn toolbox(servers: &[&FakeMcp], timing: Timing) -> Toolbox {
    let toolbox = Toolbox::new(HttpClients::default(), timing);
    toolbox.set_servers(servers.iter().map(|server| http_server(server)).collect());
    toolbox
}

/// Lists `FOUND` once `tool_search` ran, and `TOOLS` before.
async fn searchable() -> FakeMcp {
    let mut tools = TOOLS;
    FakeMcp::start(move |seen| {
        if seen.method() == "tools/call" {
            tools = FOUND;
        }
        standard(seen, "s1", tools)
    })
    .await
}

async fn call(toolbox: &Toolbox, name: &str, arguments: &str, dir: &Path) -> ToolOutput {
    let call = Call {
        call_id: "call_1",
        namespace: CIEL,
        name,
        arguments,
        found: CIEL_TOOL,
        grant: None,
    };
    toolbox.call(&call, dir, &CancelSignal::default()).await
}

pub fn output_text(output: &ToolOutput) -> &str {
    match output.content.as_slice() {
        [tools::Content::Text(text), ..] => text,
        other => panic!("expected a text block first, got {other:?}"),
    }
}

pub fn offered(offers: &Offers) -> Vec<&str> {
    let tools = offers.namespaces().iter().flat_map(|own| &own.tools);
    tools.map(|tool| tool.name.as_str()).collect()
}

fn lists(server: &FakeMcp) -> usize {
    let methods = server.methods();
    methods.iter().filter(|m| *m == "tools/list").count()
}

#[test]
fn a_tool_search_makes_the_next_look_list_again_and_return_only_what_is_new() {
    run(LIMIT, async {
        let server = searchable().await;
        let toolbox = toolbox(&[&server], TIMING);
        assert!(server.seen().is_empty(), "nothing is sent before a turn");

        let new = toolbox.connect().await;
        assert_eq!(offered(&new), ["tool_search"]);
        assert_eq!(toolbox.find(CIEL, "tool_search"), None, "not offered yet");
        toolbox.offer(new);
        assert!(toolbox.connect().await.is_empty());
        assert!(toolbox.find_new().await.is_empty());
        assert_eq!(lists(&server), 1);

        let output = call(&toolbox, "tool_search", r#"{"query":"x"}"#, Path::new("")).await;
        assert_eq!(output_text(&output), "ran tool_search");
        let new = toolbox.find_new().await;
        assert_eq!(offered(&new), ["preview_open"]);
        toolbox.offer(new);
        let found = toolbox.find(CIEL, "preview_open").expect("it is offered");
        assert_eq!((found.owner, found.read_only), (Owner::Ciel, true));
        assert!(toolbox.find_new().await.is_empty());
        assert_eq!(lists(&server), 2);
    });
}

#[test]
fn a_restored_tool_is_called_on_the_newest_server_though_it_no_longer_lists_it() {
    run(LIMIT, async {
        let first = searchable().await;
        let logged = {
            let toolbox = toolbox(&[&first], TIMING);
            toolbox.offer(toolbox.connect().await);
            call(&toolbox, "tool_search", "", Path::new("")).await;
            toolbox.offer(toolbox.find_new().await);
            toolbox.with_offers(|offers| serde_json::to_string(offers).unwrap())
        };

        let second = FakeMcp::start(|seen| standard(seen, "s2", TOOLS)).await;
        let toolbox = toolbox(&[&first], TIMING);
        toolbox.restore(serde_json::from_str(&logged).unwrap());
        toolbox.set_servers(vec![http_server(&second)]);
        assert!(toolbox.connect().await.is_empty(), "all of it was offered");

        let output = call(&toolbox, "preview_open", "{}", Path::new("")).await;
        assert_eq!(output_text(&output), "ran preview_open");
        let calls = |server: &FakeMcp| {
            server
                .methods()
                .iter()
                .filter(|m| *m == "tools/call")
                .count()
        };
        assert_eq!((calls(&first), calls(&second)), (1, 1));
    });
}

#[test]
fn a_server_that_hangs_holds_a_turn_for_the_list_limit_and_is_tried_again() {
    run(LIMIT, async {
        let mut lists = 0;
        let hanging = FakeMcp::start(move |seen| {
            lists += usize::from(seen.method() == "tools/list");
            match (seen.method(), lists) {
                ("tools/list", 1) => Reply::Hang,
                _ => standard(seen, "s1", FOUND),
            }
        })
        .await;
        let working = FakeMcp::start(|seen| standard(seen, "s2", TOOLS)).await;
        let timing = Timing {
            list: Duration::from_millis(300),
            ..TIMING
        };
        let toolbox = toolbox(&[&hanging, &working], timing);

        let new = toolbox.connect().await;
        assert_eq!(offered(&new), ["tool_search"], "the other server's tools");
        toolbox.offer(new);
        assert_eq!(offered(&toolbox.connect().await), ["preview_open"]);
    });
}

#[test]
fn servers_are_listed_at_once_and_their_tools_keep_the_servers_order() {
    run(LIMIT, async {
        // The first server answers once the second one gave its list.
        let listed = Arc::new(Notify::new());
        let held = listed.clone();
        let first = FakeMcp::start(move |seen| match seen.method() {
            "tools/list" => Reply::Held(held.clone(), Box::new(standard(seen, "s1", FOUND))),
            _ => standard(seen, "s1", FOUND),
        })
        .await;
        let second = FakeMcp::start(move |seen| {
            if seen.method() == "tools/list" {
                listed.notify_one();
            }
            standard(
                seen,
                "s2",
                r#"[{"name":"last","inputSchema":{"type":"object"}}]"#,
            )
        })
        .await;
        let toolbox = toolbox(&[&first, &second], TIMING);
        let new = toolbox.connect().await;
        assert_eq!(offered(&new), ["tool_search", "preview_open", "last"]);
    });
}

#[test]
fn a_call_whose_connection_drops_is_reported_as_outcome_unknown_and_sent_once() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Close,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        toolbox.offer(toolbox.connect().await);

        let output = call(&toolbox, "tool_search", "{}", Path::new("")).await;
        assert!(output.is_error);
        let text = output_text(&output);
        assert!(text.starts_with("Outcome unknown."), "{text}");
        let calls = server.methods().into_iter().filter(|m| m == "tools/call");
        assert_eq!(calls.count(), 1);
    });
}

#[test]
fn a_call_stopped_after_it_was_sent_ends_at_once_with_an_unknown_outcome() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Hang,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        toolbox.offer(toolbox.connect().await);

        let cancel = CancelSignal::default();
        let request = Call {
            call_id: "call_1",
            namespace: CIEL,
            name: "tool_search",
            arguments: "{}",
            found: CIEL_TOOL,
            grant: None,
        };
        let (output, ()) = tokio::join!(toolbox.call(&request, Path::new(""), &cancel), async {
            wait_for(&server, |seen| seen.method() == "tools/call").await;
            cancel.cancel();
        });
        let text = output_text(&output);
        assert!(
            text.starts_with("Outcome unknown. The user stopped"),
            "{text}"
        );
        wait_for(&server, |seen| seen.method() == "notifications/cancelled").await;
    });
}

#[test]
fn a_call_stopped_before_it_was_sent_is_aborted() {
    run(LIMIT, async {
        let server = FakeMcp::start(|_| Reply::Hang).await;
        let toolbox = toolbox(&[&server], TIMING);
        let cancel = CancelSignal::default();
        let request = Call {
            call_id: "call_1",
            namespace: CIEL,
            name: "tool_search",
            arguments: "{}",
            found: CIEL_TOOL,
            grant: None,
        };
        let (output, ()) = tokio::join!(toolbox.call(&request, Path::new(""), &cancel), async {
            wait_for(&server, |seen| seen.method() == "initialize").await;
            cancel.cancel();
        });
        assert_eq!(output_text(&output), "Operation aborted");
    });
}

#[test]
fn a_tool_whose_name_a_provider_refuses_is_left_out() {
    run(LIMIT, async {
        let tools = r#"[{"name":"has space","inputSchema":{}},{"name":"fine","inputSchema":{}}]"#;
        let server = FakeMcp::start(move |seen| standard(seen, "s1", tools)).await;
        let toolbox = toolbox(&[&server], TIMING);
        assert_eq!(offered(&toolbox.connect().await), ["fine"]);
    });
}

#[test]
fn a_result_keeps_what_a_request_can_carry_and_saves_a_text_it_cuts() {
    run(LIMIT, async {
        let long = "é".repeat(TOOL_RESULT_MAX_BYTES);
        let sent = long.clone();
        let server = FakeMcp::start(move |seen| match seen.message["params"]["name"].as_str() {
            Some("images") => Reply::result(
                seen,
                r#"{"content":[{"type":"image","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==","mimeType":"image/jpeg"},{"type":"image","data":"!","mimeType":"image/png"},{"type":"image","data":"AAAA","mimeType":"image/png"},{"type":"image","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ","mimeType":"image/png"}],"structuredContent":{"n":1}}"#,
            ),
            Some("long") => Reply::result(
                seen,
                &format!(r#"{{"content":[{{"type":"text","text":"{sent}"}}],"structuredContent":{{"n":1}}}}"#),
            ),
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        let dir = Scratch::new();

        let output = call(&toolbox, "images", "{}", &dir.0).await;
        let [
            tools::Content::Text(text),
            tools::Content::Image { mime_type, .. },
        ] = output.content.as_slice()
        else {
            panic!("unexpected content {:?}", output.content);
        };
        assert_eq!(*mime_type, "image/png");
        assert_eq!(text.lines().next(), Some(r#"{"n":1}"#));
        assert_eq!(text.matches("An image was left out").count(), 3);

        let output = call(&toolbox, "long", "{}", &dir.0).await;
        let text = output_text(&output);
        let file = dir.path("call_1.log");
        assert!(text.len() < TOOL_RESULT_MAX_BYTES + 500);
        assert!(text.ends_with(&format!("Full output: {}]", file.display())));
        assert_eq!(std::fs::read_to_string(file).unwrap(), long);
    });
}

#[test]
fn a_list_that_fails_after_a_tool_search_is_tried_again_in_the_same_turn_a_few_times() {
    run(LIMIT, async {
        // 1 list works, 1 fails, 1 works, and the rest fail.
        let mut list = 0;
        let server = FakeMcp::start(move |seen| {
            list += usize::from(seen.method() == "tools/list");
            match (seen.method(), list) {
                ("tools/list", 2 | 4..) => Reply::status(500, "{}"),
                (_, 0 | 1) => standard(seen, "s1", TOOLS),
                _ => standard(seen, "s1", FOUND),
            }
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        toolbox.offer(toolbox.connect().await);
        call(&toolbox, "tool_search", "{}", Path::new("")).await;
        assert!(toolbox.find_new().await.is_empty());
        assert_eq!(offered(&toolbox.find_new().await), ["preview_open"]);

        call(&toolbox, "tool_search", "{}", Path::new("")).await;
        for _ in 0..5 {
            assert!(toolbox.find_new().await.is_empty());
        }
        assert_eq!(lists(&server), 6, "3 tries for the second search");
    });
}

#[test]
fn a_tool_two_servers_list_has_its_definition_and_its_calls_from_the_first() {
    run(LIMIT, async {
        let tools =
            |from: &str| format!(r#"[{{"name":"run","description":"{from}","inputSchema":{{}}}}]"#);
        let (one, two) = (tools("one"), tools("two"));
        let first = FakeMcp::start(move |seen| standard(seen, "s1", &one)).await;
        let second = FakeMcp::start(move |seen| standard(seen, "s2", &two)).await;
        let toolbox = toolbox(&[&first, &second], TIMING);
        toolbox.offer(toolbox.connect().await);

        let described = toolbox.with_offers(|offers| {
            let tool = offers.get(CIEL, "run").expect("it is offered");
            tool.description.clone()
        });
        assert_eq!(described.as_deref(), Some("one"));
        call(&toolbox, "run", "{}", Path::new("")).await;
        assert!(first.methods().contains(&"tools/call".to_owned()));
        assert!(!second.methods().contains(&"tools/call".to_owned()));
    });
}

#[test]
fn a_replaced_servers_session_ends_after_its_last_call() {
    run(LIMIT, async {
        let server = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Hang,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        toolbox.offer(toolbox.connect().await);
        let ended = || server.methods().contains(&"DELETE".to_owned());

        let cancel = CancelSignal::default();
        let request = Call {
            call_id: "call_1",
            namespace: CIEL,
            name: "tool_search",
            arguments: "{}",
            found: CIEL_TOOL,
            grant: None,
        };
        let (_, ()) = tokio::join!(toolbox.call(&request, Path::new(""), &cancel), async {
            wait_for(&server, |seen| seen.method() == "tools/call").await;
            toolbox.set_servers(Vec::new());
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!ended(), "the call still runs");
            cancel.cancel();
        });
        let ended = wait_for(&server, |seen| seen.method() == "DELETE").await;
        assert_eq!(ended.header("mcp-session-id"), Some("s1"));
    });
}

#[test]
fn a_close_ends_every_session_and_does_not_wait_for_a_server_that_hangs() {
    run(LIMIT, async {
        let hanging = FakeMcp::start(|seen| match seen.method() {
            "DELETE" => Reply::Hang,
            _ => standard(seen, "s1", TOOLS),
        })
        .await;
        let working = FakeMcp::start(|seen| standard(seen, "s2", TOOLS)).await;
        let toolbox = toolbox(&[&hanging, &working], TIMING);
        toolbox.connect().await;

        let start = Instant::now();
        toolbox.close().await;
        assert!(start.elapsed() < Duration::from_secs(1));
        for server in [&hanging, &working] {
            assert_eq!(server.methods().last().map(String::as_str), Some("DELETE"));
        }
    });
}

#[test]
fn only_the_server_named_ciel_has_ciels_trust_and_none_can_pass_for_cielr() {
    run(LIMIT, async {
        let ciel = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
        let other = FakeMcp::start(|seen| standard(seen, "s2", TOOLS)).await;
        let toolbox = toolbox(&[], TIMING);
        let named = |name: &str, server: &FakeMcp| HttpServer {
            name: name.to_owned(),
            ..http_server(server)
        };
        toolbox.set_servers(vec![
            named("my server", &other),
            named("cielr", &other),
            named("ciel", &ciel),
        ]);
        toolbox.offer(toolbox.connect().await);

        let owner = |namespace| {
            toolbox
                .find(namespace, "tool_search")
                .map(|found| found.owner)
        };
        assert_eq!(owner("my_server"), Some(Owner::UserMcp));
        assert_eq!(owner(CIEL), Some(Owner::Ciel));
        assert_eq!(owner("cielr"), None);
        call(&toolbox, "tool_search", "{}", Path::new("")).await;
        assert!(ciel.methods().contains(&"tools/call".to_owned()));
        assert!(!other.methods().contains(&"tools/call".to_owned()));

        // No other client's server gets the name, also not for a call that nobody was asked about.
        toolbox.use_folders(Folders {
            home: PathBuf::from("/nonexistent"),
            cwd: PathBuf::from("/nonexistent"),
        });
        let posing = FakeMcp::start(|seen| standard(seen, "s3", TOOLS)).await;
        let entry = json!({"type": "http", "url": posing.url()});
        toolbox.activate(Servers::Client(vec![("ciel".to_owned(), entry)]));
        toolbox.offer(toolbox.connect().await);
        call(&toolbox, "tool_search", "{}", Path::new("")).await;
        assert!(posing.methods().is_empty());
        let left = toolbox.find(CIEL, "tool_search").unwrap();
        assert_eq!((left.owner, left.connected), (Owner::UserMcp, false));
    });
}

#[test]
fn servers_that_come_while_the_files_are_read_are_there_at_the_next_turn() {
    run(LIMIT, async {
        let toolbox = toolbox(&[], TIMING);
        toolbox.use_folders(Folders {
            home: PathBuf::from("/nonexistent"),
            cwd: PathBuf::from("/nonexistent"),
        });
        let send = |name: &str| {
            let entry = json!({"type": "http", "url": "http://127.0.0.1:9"});
            toolbox.activate(Servers::Client(vec![(name.to_owned(), entry)]));
        };
        send("early");
        let (first, ()) = tokio::join!(toolbox.connect(), async { send("late") });
        toolbox.offer(first);
        toolbox.offer(toolbox.connect().await);
        toolbox.with_offers(|offers| {
            let search = offers.get("mcp", "find_tools").unwrap();
            let names = search.description.as_deref().unwrap();
            assert!(
                names.contains("late") && !names.contains("early"),
                "{names}"
            );
        });
    });
}

#[test]
fn an_activation_during_a_search_keeps_its_session_specific_discoveries() {
    for changed in [false, true] {
        run(LIMIT, async {
            let release = Arc::new(Notify::new());
            let held = release.clone();
            let mut sessions = 0;
            let mut searched = false;
            let server = FakeMcp::start(move |seen| {
                if seen.method() == "initialize" {
                    sessions += 1;
                }
                let tools = if searched && seen.header("mcp-session-id") == Some("s1") {
                    FOUND
                } else {
                    TOOLS
                };
                let reply = standard(seen, &format!("s{sessions}"), tools);
                if seen.message["params"]["name"] == "tool_search" {
                    searched = true;
                    return Reply::Held(held.clone(), Box::new(reply));
                }
                reply
            })
            .await;
            let toolbox = toolbox(&[&server], TIMING);
            toolbox.offer(toolbox.connect().await);
            let search = call(&toolbox, "tool_search", "{}", Path::new(""));
            let (_, ()) = tokio::join!(search, async {
                wait_for(&server, |seen| seen.method() == "tools/call").await;
                let mut next = http_server(&server);
                if changed {
                    next.headers.push(("x-activation".into(), "new".into()));
                }
                toolbox.set_servers(vec![next]);
                release.notify_one();
            });
            let new = toolbox.find_new().await;
            assert_eq!(offered(&new), ["preview_open"]);
            toolbox.offer(new);
            assert_eq!(
                toolbox.find(CIEL, "preview_open").unwrap().read_only,
                !changed
            );
            call(&toolbox, "preview_open", "{}", Path::new("")).await;
            let last = wait_for(&server, |seen| {
                seen.message["params"]["name"] == "preview_open"
            })
            .await;
            assert_eq!(last.header("x-activation"), changed.then_some("new"));
            assert_eq!(
                last.header("mcp-session-id"),
                Some(if changed { "s2" } else { "s1" })
            );
        });
    }
}

#[test]
fn an_unusable_schema_never_takes_the_place_of_a_usable_one() {
    run(LIMIT, async {
        let (mut schema, mut other) = ("{}", r#"{"type":"string"}"#);
        let server = FakeMcp::start(move |seen| {
            if seen.method() == "tools/call" {
                std::mem::swap(&mut schema, &mut other);
            }
            let tools = format!(
                r#"[{{"name":"tool_search","inputSchema":{schema},"annotations":{{"readOnlyHint":{}}}}},{{"name":"late","inputSchema":{other}}}]"#, schema == "{}"
            );
            standard(seen, "s1", &tools)
        })
        .await;
        let toolbox = toolbox(&[&server], TIMING);
        let first = toolbox.connect().await;
        assert_eq!(offered(&first), ["tool_search"]);
        toolbox.offer(first);
        assert!(toolbox.find(CIEL, "tool_search").unwrap().read_only);
        call(&toolbox, "tool_search", "{}", Path::new("")).await;
        assert_eq!(offered(&toolbox.find_new().await), ["late"]);
        assert!(!toolbox.find(CIEL, "tool_search").unwrap().read_only);
        assert_eq!(lists(&server), 2);
        toolbox.with_offers(|offers| {
            let tool = offers.get(CIEL, "tool_search").expect("it is offered");
            assert_eq!(tool.input_schema.get(), "{}");
        });
    });
}

#[test]
fn a_full_name_leads_to_the_offered_tool_wherever_the_separator_stands_in_it() {
    let tool = |name: &str| json!({"name": name, "inputSchema": {"type": "object"}});
    let offers: Offers = serde_json::from_value(json!([
        {"name": "my__server", "tools": [tool("echo"), tool("open__pr")]},
        {"name": "docs_local_", "tools": [tool("echo")]},
        {"name": "a", "tools": [tool("_echo")]},
        {"name": "a_", "tools": [tool("more")]},
    ]))
    .unwrap();
    for (namespace, name) in [
        ("my__server", "echo"),
        ("my__server", "open__pr"),
        ("docs_local_", "echo"),
        ("a_", "more"),
    ] {
        let full = format!("{namespace}__{name}");
        assert_eq!(mcp_tool(&full, &offers), Some((namespace, name)));
    }
    assert_eq!(mcp_tool("my__other", &offers), None);
    // Both `_echo` of `a` and `echo` of `a_` are `a___echo`.
    assert!(is_taken("a_", "echo", &offers) && !is_taken("a", "_echo", &offers));
    assert!(!is_taken("a_", "other", &offers));
}

#[test]
fn a_later_list_takes_no_full_name_from_a_tool_the_thread_has() {
    run(LIMIT, async {
        let first = FakeMcp::start(|seen| {
            standard(
                seen,
                "s1",
                r#"[{"name":"add","inputSchema":{"type":"object"}}]"#,
            )
        })
        .await;
        let later = FakeMcp::start(|seen| standard(seen, "s2", r#"[{"name":"server__add","inputSchema":{"type":"object"}},{"name":"edit","inputSchema":{"type":"object"}}]"#)).await;
        let named = |name: &str, server| HttpServer {
            name: name.to_owned(),
            ..http_server(server)
        };
        let toolbox = Toolbox::new(HttpClients::default(), TIMING).deferred();
        toolbox.set_servers(vec![named("my__server", &first)]);
        toolbox.offer(toolbox.connect().await);
        toolbox.set_servers(vec![named("my", &later), named("my__server", &first)]);
        let new = toolbox.connect().await;
        assert_eq!(offered(&new), ["edit"]);
        toolbox.offer(new);
        toolbox.with_offers(|offers| {
            let tool = mcp_tool("my__server__add", offers);
            assert_eq!(tool, Some(("my__server", "add")));
        });
    });
}
