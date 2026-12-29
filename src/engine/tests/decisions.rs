use super::*;
use crate::engine::ToolCall;
use crate::mcp::testkit::{FakeMcp, standard};
use crate::mcp::toolbox::{HttpServer, Servers};

async fn escalate(review: impl AsyncFnOnce(&ReviewModel) -> Verdict) -> Permission {
    let model = ReviewModel {
        id: "gpt-6.2".into(),
        effort: None,
    };
    let Verdict::Block { reason, .. } = review(&model).await else {
        panic!("expected escalation");
    };
    Permission::Reject(reason)
}

struct TornAnswer<'a>(&'a NativeThread<Account>);

impl Sink for TornAnswer<'_> {
    fn event(&self, _: Event<'_>) {}

    async fn permission(
        &self,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        match call.call_id {
            "reject" => {
                assert!(!call.rejected);
                self.0.tear_next_append();
                Permission::Reject("No.".into())
            }
            "reverse" => {
                assert!(call.rejected);
                self.0.tear_next_append();
                Permission::AllowAlways
            }
            "retry" => {
                assert!(!call.rejected);
                escalate(review).await
            }
            _ => panic!("a later call reached approval"),
        }
    }

    fn shows_questions(&self) -> bool {
        true
    }

    async fn ask(&self, _: &str, _: &[Question]) -> Option<user::Reply> {
        self.0.tear_next_append();
        Some(user::Reply {
            order: 2,
            by_user: true,
            by_other: false,
            answers: vec![vec![user::Given::Typed("Do not write.".into())]],
        })
    }
}

#[test]
fn a_torn_answer_fails_the_turn_and_survives_restart_once() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = |id| call(id, "write", json!({"path": ".hidden", "content": "hi"}));
        let form = call(
            "ask",
            "ask_user",
            json!({"questions": [{"header": "Task", "question": "What?"}]}),
        );
        let server = FakeServer::start(vec![
            answer(&[write("reject"), write("later1")]),
            answer(&[write("reverse"), write("later2")]),
            answer(&[form, write("later3")]),
            answer(&[write("retry")]),
            text_answer(r#"{"decision":"block","reason":"Ask first."}"#, ""),
            text_answer("Done.", ""),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let mut thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        for n in 1..=3 {
            let ended = thread.turn(prompt(n, "go"), &TornAnswer(&thread)).await;
            assert!(ended.result.unwrap_err().message.contains("disk full"));
            assert!(!scratch.file(".hidden").exists());
            assert_eq!(server.seen().len(), n as usize);
            thread.close().await.unwrap();
            thread = engine.resume(&id, settings(None)).await.unwrap();
        }
        let log = fs::read_to_string(log_path(&scratch, &id)).unwrap();
        assert_eq!(log.matches(r#""rejection":"#).count(), 2);
        assert_eq!(log.matches("Do not write.").count(), 1);
        let ended = thread.turn(prompt(4, "again"), &TornAnswer(&thread)).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let request = input(&server, 4);
        let review = request[1]["content"][0]["text"].as_str().unwrap();
        assert_eq!(review.matches("Do not write.").count(), 1, "{review}");
    });
}

struct Decide {
    waiting: tokio::sync::Notify,
    deciding: Cell<bool>,
}

impl Sink for Decide {
    fn event(&self, _: Event<'_>) {}

    async fn permission(
        &self,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        if call.call_id == "old" {
            self.waiting.notify_one();
            return std::future::pending().await;
        }
        assert!(!self.deciding.replace(true), "overlapping decisions");
        let answer = match call.call_id {
            "first" | "second" => {
                assert!(!call.rejected);
                escalate(review).await
            }
            "same" => {
                assert!(call.rejected);
                Permission::AllowAlways
            }
            "again" => {
                assert!(!call.rejected);
                Permission::Allow
            }
            _ => unreachable!(),
        };
        self.deciding.set(false);
        answer
    }
}

#[test]
fn remote_decisions_see_only_this_turn_in_model_order_and_save_a_reversal() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let lookup = |id, key| call_in("local", id, "lookup", json!({"key": key}));
        let block = || text_answer(r#"{"decision":"block","reason":"Ask first."}"#, "");
        let server = FakeServer::start(vec![
            answer(&[call(
                "old",
                "write",
                json!({"path": "unstarted", "content": "hi"}),
            )]),
            answer(&[
                lookup("first", "a"),
                lookup("second", "b"),
                lookup("same", "a"),
            ]),
            block(),
            block(),
            text_answer("Done.", ""),
            answer(&[lookup("again", "a")]),
            text_answer("Done.", ""),
        ])
        .await;
        let tools = r#"[{"name":"lookup","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]"#;
        let mcp = FakeMcp::start(move |seen| standard(seen, "s1", tools)).await;
        let connect = |thread: &NativeThread<Account>| {
            thread.set_mcp_servers(Servers::Ciel(vec![HttpServer {
                name: "local".to_owned(),
                url: mcp.url(),
                headers: Vec::new(),
            }]))
        };
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        let sink = Decide {
            waiting: Default::default(),
            deciding: Cell::new(false),
        };
        tokio::select! {
            _ = thread.turn(prompt(1, "start"), &sink) => panic!("the call should wait"),
            () = sink.waiting.notified() => {}
        }
        drop(thread);
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        connect(&thread);
        let ended = thread.turn(prompt(2, "look up"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(output_of(&input(&server, 1), "old")["output"], INTERRUPTED);
        let request = input(&server, 3);
        let review = request[1]["content"][0]["text"].as_str().unwrap();
        assert!(!review.contains("unstarted"), "{review}");
        assert!(
            review.contains(r#"[rejected, it did not run] local.lookup {"key":"a"}"#),
            "{review}"
        );
        thread.close().await.unwrap();
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        connect(&thread);
        let ended = thread.turn(prompt(3, "again"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
    });
}
