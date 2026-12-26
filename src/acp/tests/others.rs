//! What cielR does only for clients other than Ciel.

use super::*;

/// The content of each update of a running call without a status.
fn printed(lines: &[Value]) -> Vec<String> {
    let updates = lines.iter().map(|line| &line["params"]["update"]);
    updates
        .filter(|update| update["sessionUpdate"] == "tool_call_update")
        .filter(|update| update.get("status").is_none())
        .map(|update| {
            update["content"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn a_running_command_shows_the_end_of_its_output_but_not_to_ciel() {
    let line = "x".repeat(99);
    let command = format!(
        "i=0; while [ $i -lt 40 ]; do echo {line}; i=$((i+1)); done; echo half; sleep 1.5; echo last; sleep 1.5"
    );
    for (client, shows) in [("zed", true), ("t3-code", false)] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![call_reply(&command), text_reply("Done.")]).await;
            let mut acp = Acp::start(&scratch, &server).await;
            acp.client = client;
            let session = acp.new_session(&scratch).await;
            acp.set_option(1, &session, "mode", "full").await;
            acp.send(&[prompt_request(2, &session, "Run it.")]).await;
            let lines = acp.lines_until(|line| line["id"] == 2).await;
            let printed = printed(&lines);
            if !shows {
                assert_eq!(printed, [""; 0]);
                return acp.end().await;
            }
            // The 2 silent waits bring none.
            assert_eq!(printed.len(), 2, "{printed:?}");
            assert!(printed[0].starts_with(&format!("```\n{line}\n")));
            assert!(printed[0].ends_with("\nhalf\n```") && printed[0].len() <= 2048 + 8);
            assert!(printed[1].ends_with("\nhalf\nlast\n```"));
            let done = lines
                .iter()
                .rposition(|line| line["params"]["update"]["status"] == "completed");
            let last = lines.iter().rposition(|line| {
                kind(line) == "tool_call_update" && line["params"]["update"].get("status").is_none()
            });
            assert!(last < done);
            acp.end().await;
        });
    }
}
