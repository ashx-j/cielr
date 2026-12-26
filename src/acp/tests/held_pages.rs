//! When the heap holds pages for a turn: while the turn works, and not while it waits for anything
//! but the model or its files.

use super::*;
use crate::mcp::testkit::{Reply as McpReply, stdio_entry};

/// The file to which the child writes how many holds its heap has.
const HOLDS_ENV: &str = "CIELR_TEST_HOLDS";

/// Until something that tells nobody has surely begun.
const SOON: Duration = Duration::from_millis(300);

/// Writes the heap's holds to the file of `HOLDS_ENV` whenever they changed.
pub(super) fn write_holds() {
    let Some(file) = std::env::var_os(HOLDS_ENV) else {
        return;
    };
    std::thread::spawn(move || {
        let mut written = None;
        loop {
            let holds = crate::HEAP.holds();
            if written.replace(holds) != Some(holds) {
                fs::write(&file, holds.to_string()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
}

/// Waits until the child's heap has `holds` for a while.
async fn until_holds(file: &Path, holds: &str, when: &str) {
    let started = Instant::now();
    let mut seen = 0;
    while seen < 10 {
        let last = fs::read_to_string(file).unwrap_or_default();
        seen = if last == holds { seen + 1 } else { 0 };
        assert!(
            started.elapsed() < LINE_WAIT,
            "{last} holds, not {holds}, {when}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn the_heap_holds_pages_only_while_a_turn_works() {
    let scratch = Scratch::new();
    let servers = json!({"mcpServers": {"files": stdio_entry(&scratch.dir.join("starts"))}});
    scratch.write("home/mcp.json", &servers.to_string());
    let file = scratch.dir.join("holds-of-the-heap");
    let answers = Arc::new(Notify::new());
    run(LIMIT, async {
        let late = answers.clone();
        let mcp = FakeMcp::start(move |seen| {
            let tools = r#"[{"name":"task_status","inputSchema":{"type":"object"}}]"#;
            let answer = standard(seen, "s1", tools);
            match seen.method() {
                "tools/call" => McpReply::Held(late.clone(), Box::new(answer)),
                _ => answer,
            }
        })
        .await;
        let command = format!(
            "touch began; while [ ! -e {} ]; do sleep 0.02; done",
            in_shell(&scratch.work().join("go"))
        );
        let ask = json!({"name": "ask_user", "arguments": {
            "questions": [question("Push", &["yes", "no"], false, false)]}});
        let ciel = json!({"namespace": "ciel", "name": "task_status", "arguments": {}});
        let find =
            json!({"namespace": "mcp", "name": "find_tools", "arguments": {"query": "hang"}});
        let hang = json!({"namespace": "files", "name": "hang", "arguments": {}});
        let server = FakeServer::start(vec![
            calls_reply(0, json!([bash(&command)])),
            calls_reply(1, json!([ask])),
            calls_reply(2, json!([ciel])),
            text_reply("Done."),
            calls_reply(4, json!([find])),
            calls_reply(5, json!([hang])),
            Reply::status(503, &[("retry-after", "30")], "{}"),
            begun_reply(Duration::ZERO, [Part::Cut]),
            Reply::Sse(vec![Part::Cut]),
            Reply::status(400, &[], "{}"),
            text_reply("Done."),
            Reply::Hang,
        ])
        .await;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child.env(TEST_RESPONSES_URL_ENV, server.url());
        child.env(HOLDS_ENV, &file);
        let mut acp = Acp::launch(&scratch, "chatgpt", child).await;
        acp.initialize().await;
        acp.send(&[
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
            "cwd": scratch.work(), "mcpServers": [
                {"type": "http", "name": "ciel", "url": mcp.url(), "headers": []}]}}),
        ])
        .await;
        let session = acp.next_where(|line| line["id"] == 2).await;
        let session = session["result"]["sessionId"].as_str().unwrap().to_owned();
        let none = async |when: &str| until_holds(&file, "0", when).await;
        none("before the first turn").await;

        acp.send(&[prompt_request(3, &session, "Go.")]).await;
        let asked = acp.next_where(asks_permission).await;
        none("while the user decides on a call").await;
        acp.send(&[permission_answer(&asked, "allow_once")]).await;
        while !scratch.work().join("began").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        none("while a command runs").await;
        fs::write(scratch.work().join("go"), "").unwrap();
        let form = (acp.next_where(|line| line["method"] == "elicitation/create")).await;
        none("while the user answers a question").await;
        acp.send(&[json!({"jsonrpc": "2.0", "id": form["id"], "result": {"action": "decline"}})])
            .await;
        while !(mcp.seen().iter()).any(|seen| seen.method() == "tools/call") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        none("while Ciel's server works on a call").await;
        answers.notify_one();
        acp.next_where(|line| line["id"] == 3).await;
        none("after a turn").await;

        acp.set_option(4, &session, "mode", "full").await;
        acp.send(&[prompt_request(5, &session, "Hang.")]).await;
        acp.next_where(|line| line["params"]["update"].to_string().contains("files.hang"))
            .await;
        tokio::time::sleep(SOON).await;
        none("while a server of the user's works on a call").await;
        acp.send(&[cancel(&session)]).await;
        acp.next_where(|line| line["id"] == 5).await;
        none("after a stopped turn").await;

        acp.send(&[prompt_request(6, &session, "Try again.")]).await;
        wait_for_requests(&server, 7).await;
        none("while it waits to ask an overloaded provider again").await;
        acp.send(&[cancel(&session)]).await;
        acp.next_where(|line| line["id"] == 6).await;

        acp.send(&[prompt_request(7, &session, "Go on.")]).await;
        acp.next_where(is_text).await;
        none("while it waits to ask again after a broken answer").await;
        assert_eq!(server.seen().len(), 8, "it still waited");
        wait_for_requests(&server, 9).await;
        tokio::time::sleep(SOON).await;
        none("while it waits to ask again after an answer of nothing").await;
        assert_eq!(server.seen().len(), 9, "it still waited");
        let failed = acp.next_where(|line| line["id"] == 7).await;
        assert!(failed["error"].is_object(), "{failed}");
        none("after a failed turn").await;

        // As another cielR that refreshes the sign-in.
        let store = Store::new(&scratch.home());
        let other = store.lock().unwrap();
        let mut auth = other.read().unwrap();
        let sign_in = |auth: &mut AuthFile, token: &str, expires_at| {
            let tokens = auth.chatgpt.as_mut().unwrap().registrations[0]
                .tokens
                .as_mut();
            let tokens = tokens.unwrap();
            (tokens.access_token, tokens.expires_at) = (Secret::new(token), expires_at);
        };
        let later = auth.chatgpt.as_ref().unwrap().registrations[0]
            .tokens
            .as_ref();
        let later = later.unwrap().expires_at;
        sign_in(&mut auth, "token-1", 0);
        other.write(&auth).unwrap();
        acp.send(&[prompt_request(8, &session, "Sign in.")]).await;
        tokio::time::sleep(SOON).await;
        none("while another process refreshes the sign-in").await;
        sign_in(&mut auth, "token-2", later);
        other.write(&auth).unwrap();
        drop(other);
        acp.next_where(|line| line["id"] == 8).await;

        acp.send(&[prompt_request(9, &session, "Think.")]).await;
        wait_for_requests(&server, 12).await;
        until_holds(&file, "1", "while the model works").await;
        acp.send(&[
            json!({"jsonrpc": "2.0", "id": 10, "method": "session/close",
            "params": {"sessionId": session}}),
        ])
        .await;
        acp.next_where(|line| line["id"] == 10).await;
        none("after a closed session").await;
        acp.end().await;
    });
}
