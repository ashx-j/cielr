//! The user's own servers: `config`, and `user` through the toolbox, against `testkit`'s stdio
//! server.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::toolbox::{offered, output_text};
use super::*;
use crate::approvals::Owner;
use crate::mcp::config::{Entry, Target, read};
use crate::mcp::testkit::{starts, stdio_entry};
use crate::mcp::toolbox::{Call, SEARCH, Toolbox};
use crate::mcp::user::{FIND_TOOLS, Folders};
use crate::tools::test_support::Scratch;
use crate::tools::user::{Question, Reply};
use crate::tools::{CancelSignal, ToolOutput};

/// A cielR home and a project next to each other.
struct Place(Scratch);

impl Place {
    fn new() -> Place {
        let place = Place(Scratch::new());
        fs::create_dir_all(place.home()).unwrap();
        fs::create_dir_all(place.project().join(".cielr")).unwrap();
        place
    }

    fn home(&self) -> PathBuf {
        self.0.path("home")
    }

    fn project(&self) -> PathBuf {
        self.0.path("project")
    }

    fn starts(&self) -> PathBuf {
        self.0.path("starts")
    }

    fn user_file(&self, servers: Value) {
        write(&self.home(), servers);
    }

    fn project_file(&self, servers: Value) {
        write(&self.project().join(".cielr"), servers);
    }

    fn read(&self) -> Vec<Entry> {
        let variable = |name: &str| (name == "SET").then(|| "value".to_owned());
        read(&self.home(), &self.project(), &variable)
    }

    /// A new session's toolbox, after its first `connect`.
    async fn session(&self) -> Toolbox {
        let toolbox = Toolbox::new(HttpClients::default(), TIMING);
        toolbox.use_folders(Folders {
            home: self.home(),
            cwd: self.project(),
        });
        toolbox.offer(toolbox.connect().await);
        toolbox
    }
}

fn write(dir: &Path, servers: Value) {
    let text = json!({"mcpServers": servers}).to_string();
    fs::write(dir.join("mcp.json"), text).unwrap();
}

async fn call(toolbox: &Toolbox, namespace: &str, name: &str) -> ToolOutput {
    let call = Call {
        call_id: "call_1",
        namespace,
        name,
        arguments: r#"{"query": "echo"}"#,
        grant: None,
    };
    let cancel = CancelSignal::default();
    toolbox.call(&call, Path::new(""), &cancel).await
}

async fn search(toolbox: &Toolbox) -> String {
    let output = call(toolbox, SEARCH, FIND_TOOLS).await;
    toolbox.offer(toolbox.find_new().await);
    output_text(&output).to_owned()
}

/// Lets the user answer what a search asks with `answer`, and returns how often it asked.
async fn approve(toolbox: &Toolbox, answer: &str, by_user: bool) -> usize {
    let call = Call {
        call_id: "call_1",
        namespace: SEARCH,
        name: FIND_TOOLS,
        arguments: "{}",
        grant: None,
    };
    let asked = Cell::new(0);
    let ask = async |_: &Question| {
        asked.set(asked.get() + 1);
        Some(Reply {
            order: 0,
            by_user,
            answers: vec![vec![answer.to_owned()]],
        })
    };
    toolbox.approve(&call, ask).await;
    asked.get()
}

async fn gone(pid: u32) {
    while !crate::tools::test_support::dead(pid) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn a_projects_server_wins_and_unusable_entries_leave_the_others() {
    let place = Place::new();
    place.user_file(json!({
        "both": {"command": "user"},
        "web": {"type": "http", "url": "https://x.test/${SET}", "headers": {"A": "${UNSET:-b}"}},
        "ciel": {"command": "x"}, "Ciel": {"command": "x"}, "cielr": {"command": "x"}, "mcp": {"command": "x"},
        "old": {"type": "sse", "url": "http://x.test"},
        "unset": {"command": "${UNSET}"},
        "takes a key": {"command": "x", "args": ["${OPENAI_API_KEY:-}"]},
        "wrong": {"command": 1},
    }));
    place.project_file(json!({"both": {"command": "project", "args": ["${SET}", "a b"]}}));
    let entries = place.read();
    let names: Vec<_> = entries.iter().map(|entry| &*entry.namespace).collect();
    assert_eq!(names, ["both", "web"]);

    let Target::Stdio(command) = &entries[0].target else {
        panic!("both is a command");
    };
    assert_eq!(command.program, "project");
    assert_eq!(command.args, ["value", "a b"]);
    let question = entries[0].question.as_deref().unwrap();
    assert!(question.contains("project ${SET} \"a b\""), "{question}");
    assert!(question.contains("value of your SET"), "{question}");
    let Target::Http { url, headers } = &entries[1].target else {
        panic!("web is an address");
    };
    assert_eq!(url, "https://x.test/value");
    assert_eq!(headers[0].1, "b");
    assert!(entries[1].question.is_none(), "the user's own file");
}

#[test]
fn a_child_starts_at_the_first_call_and_ends_with_the_session_and_all_it_started() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));

        // No list is kept yet, so the search starts it once to list.
        let first = place.session().await;
        assert!(starts(&place.starts()).is_empty());
        assert!(search(&first).await.contains("files.echo"));
        let listing = starts(&place.starts());
        assert_eq!(listing.len(), 1);
        gone(listing[0]).await;
        first.close().await;

        let second = place.session().await;
        second.with_offers(|offers| assert_eq!(offered(offers), [FIND_TOOLS]));
        search(&second).await;
        assert_eq!(starts(&place.starts()).len(), 1, "the kept list is enough");
        let found = second.find("files", "echo").expect("the search found it");
        assert_eq!(found.owner, Owner::UserMcp);
        let output = call(&second, "files", "echo").await;
        assert_eq!(output_text(&output), "ran echo");
        let left = call(&second, "files", "leave_child").await;
        let left: u32 = output_text(&left).parse().unwrap();
        let running = starts(&place.starts());
        assert_eq!(running.len(), 2);
        second.close().await;
        gone(running[1]).await;
        gone(left).await;
    });
}

#[test]
fn an_allow_of_a_tool_ends_with_its_definition_or_entry_also_when_the_call_starts_the_server() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));
        let toolbox = place.session().await;
        search(&toolbox).await;
        let real = toolbox.grant("files", "echo").unwrap();
        assert_ne!(Some(&real), toolbox.grant("files", "hang").as_ref());
        assert_eq!(toolbox.grant(SEARCH, FIND_TOOLS), None);

        // What the server listed at an earlier version.
        let list = fs::read_dir(place.home().join("mcp-tools")).unwrap();
        let list = list.last().unwrap().unwrap().path();
        let text = fs::read_to_string(&list).unwrap();
        fs::write(&list, text.replace("Does echo.", "Did echo.")).unwrap();
        search(&toolbox).await;
        let old = toolbox.grant("files", "echo").unwrap();
        assert_ne!(old, real);

        let covered = async |grant: &str| {
            let call = Call {
                call_id: "call_1",
                namespace: "files",
                name: "echo",
                arguments: "{}",
                grant: Some(grant),
            };
            let cancel = CancelSignal::default();
            let output = toolbox.call(&call, Path::new(""), &cancel).await;
            output_text(&output).to_owned()
        };
        let refused = covered(&old).await;
        assert!(refused.contains("changed its tool echo"), "{refused}");
        assert_eq!(toolbox.grant("files", "echo").as_ref(), Some(&real));
        assert_eq!(covered(&real).await, "ran echo");
        toolbox.close().await;

        let mut entry = stdio_entry(&place.starts());
        entry["env"]["MORE"] = json!("1");
        place.user_file(json!({"files": entry}));
        let toolbox = place.session().await;
        search(&toolbox).await;
        assert_ne!(toolbox.grant("files", "echo"), Some(real));
    });
}

#[test]
fn a_projects_server_starts_only_after_the_user_approved_this_very_entry() {
    run(LIMIT, async {
        let place = Place::new();
        let entry = stdio_entry(&place.starts());
        place.project_file(json!({"files": entry}));
        for (answer, by_user) in [("no", true), ("always", false)] {
            let toolbox = place.session().await;
            let text = search(&toolbox).await;
            assert!(text.contains("has not approved it"), "{text}");
            assert_eq!(approve(&toolbox, answer, by_user).await, 1);
            assert_eq!(approve(&toolbox, "always", true).await, 0, "asked once");
            assert!(search(&toolbox).await.contains("is not used"));
            assert!(call(&toolbox, "files", "echo").await.is_error);
        }
        assert!(starts(&place.starts()).is_empty(), "it never ran");

        assert_eq!(approve(&place.session().await, "once", true).await, 1);
        assert_eq!(approve(&place.session().await, "always", true).await, 1);
        let toolbox = place.session().await;
        assert_eq!(approve(&toolbox, "no", true).await, 0, "approved for good");
        assert!(search(&toolbox).await.contains("files.echo"));

        let mut changed = entry;
        changed["env"]["MORE"] = "1".into();
        place.project_file(json!({"files": changed}));
        assert_eq!(approve(&place.session().await, "no", true).await, 1);
    });
}

#[test]
fn an_http_server_is_listed_by_a_search_and_a_projects_one_hears_nothing_before_the_approval() {
    run(LIMIT, async {
        let place = Place::new();
        let web = FakeMcp::start(|seen| {
            let tools = r#"[{"name":"echo","inputSchema":{"type":"object"}}]"#;
            standard(seen, "s1", tools)
        })
        .await;
        place.project_file(
            json!({"web": {"type": "http", "url": web.url(), "headers": {"X-Key": "k"}}}),
        );
        let toolbox = place.session().await;
        search(&toolbox).await;
        assert!(web.seen().is_empty());

        assert_eq!(approve(&toolbox, "once", true).await, 1);
        assert!(search(&toolbox).await.contains("web.echo"));
        let output = call(&toolbox, "web", "echo").await;
        assert_eq!(output_text(&output), "ran echo");
        assert_eq!(web.seen()[0].header("x-key"), Some("k"));
    });
}

#[test]
fn an_approval_counts_in_a_worktree_its_repository_lists_and_in_no_other_folder() {
    let scratch = Scratch::new();
    let folder = |name: &str| {
        let path = scratch.path(name);
        fs::create_dir_all(&path).unwrap();
        path
    };
    let repository = folder("repo");
    let listing = folder("repo/.git/worktrees/one");
    let worktree = folder("one");
    let fake = folder("fake");
    let point = format!("gitdir: {}\n", listing.display());
    fs::write(worktree.join(".git"), &point).unwrap();
    fs::write(
        listing.join("gitdir"),
        worktree.join(".git").display().to_string(),
    )
    .unwrap();
    fs::write(fake.join(".git"), &point).unwrap();

    let checkout = crate::prompt::environment::checkout;
    assert_eq!(checkout(&worktree), checkout(&repository));
    assert_ne!(checkout(&fake), checkout(&repository));
}

#[test]
fn a_server_that_dies_floods_or_hangs_costs_only_its_own_call() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({
            "bad": stdio_entry(&place.starts()),
            "good": stdio_entry(&place.0.path("others")),
        }));
        let toolbox = Toolbox::new(
            HttpClients::default(),
            Timing {
                call: Duration::from_secs(3),
                ..TIMING
            },
        );
        toolbox.use_folders(Folders {
            home: place.home(),
            cwd: place.project(),
        });
        toolbox.offer(toolbox.connect().await);
        for tool in ["die", "flood", "hang"] {
            let bad = async {
                let output = call(&toolbox, "bad", tool).await;
                let text = output_text(&output).to_owned();
                assert!(text.starts_with("Outcome unknown."), "{tool}: {text}");
            };
            let good = async {
                for _ in 0..20 {
                    let output = call(&toolbox, "good", "echo").await;
                    assert_eq!(output_text(&output), "ran echo");
                }
            };
            tokio::join!(bad, good);
            let output = call(&toolbox, "bad", "echo").await;
            assert_eq!(output_text(&output), "ran echo", "after {tool}");
        }
        let cancel = CancelSignal::default();
        let hang = Call {
            call_id: "call_1",
            namespace: "bad",
            name: "hang",
            arguments: "{}",
            grant: None,
        };
        let (output, ()) = tokio::join!(toolbox.call(&hang, Path::new(""), &cancel), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let text = output_text(&output);
        assert!(
            text.starts_with("Outcome unknown. The user stopped"),
            "{text}"
        );
        assert_eq!(
            starts(&place.starts()).len(),
            3,
            "a hang needs no new start"
        );
        assert_eq!(starts(&place.0.path("others")).len(), 1);
        toolbox.close().await;
    });
}

#[test]
fn a_secret_of_the_file_is_in_no_error_and_ciels_variables_reach_no_server() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));
        let toolbox = place.session().await;
        let output = call(&toolbox, "files", "leak").await;
        let text = output_text(&output);
        assert!(output.is_error && text.contains("bad [hidden]"), "{text}");
        toolbox.close().await;
    });
    use crate::mcp::stdio::is_withheld;
    assert!(
        ["T3_ACP_MCP_TOKEN", "openai_api_key"]
            .iter()
            .all(|name| is_withheld(name))
    );
    assert!(!is_withheld("PATH"));
}
