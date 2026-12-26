//! The user's own servers: `config`, and `user` through the toolbox, against `testkit`'s stdio
//! server.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::toolbox::{offered, output_text};
use super::*;
use crate::approvals::Owner;
use crate::http;
use crate::limits::{MCP_ANSWERS_AT_ONCE, MCP_QUESTION_MAX_CHARS, MCP_SERVERS_MAX};
use crate::mcp::config::{Entry, Target, read};
use crate::mcp::testkit::{GIVEN_ENV, SIGNED_OUT_ENV, starts, stdio_entry};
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
    answer_form(toolbox, answer, by_user, false).await
}

async fn answer_form(toolbox: &Toolbox, answer: &str, by_user: bool, by_other: bool) -> usize {
    let asked = Cell::new(0);
    let ask = async |_: &Question| {
        asked.set(asked.get() + 1);
        Some(Reply {
            order: 0,
            by_user,
            by_other,
            answers: vec![vec![answer.to_owned()]],
        })
    };
    let _ = toolbox.approve(SEARCH, ask).await;
    asked.get()
}

async fn gone(pid: u32) {
    while !crate::tools::test_support::dead(pid) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn the_users_own_server_wins_and_unusable_entries_leave_the_others() {
    let place = Place::new();
    place.user_file(json!({
        "Both of us": {"command": "user"},
        "web": {"type": "http", "url": "https://x.test/${SET}", "headers": {"A": "${UNSET:-b}"}},
        "ciel": {"command": "x"}, "Ciel": {"command": "x"}, "cielr": {"command": "x"}, "mcp": {"command": "x"},
        "old": {"type": "sse", "url": "http://x.test"},
        "unset": {"command": "${UNSET}"},
        "takes a key": {"command": "x", "args": ["${OPENAI_API_KEY:-}"]},
        "sends a token": {"url": "https://x.test", "headers": {"A": "Bearer ${ANTHROPIC_IDENTITY_TOKEN:-}"}},
        "wrong": {"command": 1},
        "bad address": {"url": "x.test"},
        "relative": {"command": "./own"},
        "relative folder": {"command": "x", "cwd": "sub"},
    }));
    place.project_file(json!({
        "both_of_US": {"command": "project"},
        "Unset": {"command": "project"},
        "mine": {"command": "project", "args": ["${SET}", "a b"]},
        "elsewhere": {"command": "x", "cwd": place.home()},
    }));
    let entries = place.read();
    let names: Vec<_> = entries.iter().map(|entry| &*entry.namespace).collect();
    assert_eq!(names, ["Both_of_us", "web", "mine"]);
    assert!(entries[..2].iter().all(|entry| entry.question.is_none()));

    let Target::Http { url, headers } = &entries[1].target else {
        panic!("web is an address");
    };
    assert_eq!(url, "https://x.test/value");
    assert_eq!(headers[0].1, "b");
    let Target::Stdio(command) = &entries[2].target else {
        panic!("mine is a command");
    };
    assert_eq!(command.program, Path::new("project"));
    assert_eq!(command.args, ["value", "a b"]);
    assert_eq!(command.cwd, place.project());
    let question = entries[2].question.as_deref().unwrap();
    assert!(question.contains("project ${SET} \"a b\""), "{question}");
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
        let back = toolbox.grant("files", "echo").unwrap();
        assert_ne!(back, real, "an ended allow stays ended");
        assert!(covered(&real).await.contains("changed its tool echo"));
        assert_eq!(covered(&back).await, "ran echo");
        search(&toolbox).await;
        assert_eq!(toolbox.grant("files", "echo"), Some(back));
        toolbox.close().await;

        let mut entry = stdio_entry(&place.starts());
        entry["env"]["MORE"] = json!("1");
        place.user_file(json!({"files": entry}));
        let toolbox = place.session().await;
        search(&toolbox).await;
        assert_ne!(toolbox.grant("files", "echo"), Some(real));
    });
}

/// Edits the list kept of `place`'s one server, as if an earlier version of it had listed that.
fn edit_kept_list(place: &Place, from: &str, to: &str) {
    let list = fs::read_dir(place.home().join("mcp-tools")).unwrap();
    let list = list.last().unwrap().unwrap().path();
    let text = fs::read_to_string(&list).unwrap();
    assert!(text.contains(from), "{text}");
    fs::write(&list, text.replace(from, to)).unwrap();
}

async fn covered(toolbox: &Toolbox, name: &str, grant: &str) -> String {
    let call = Call {
        call_id: "call_1",
        namespace: "files",
        name,
        arguments: "{}",
        grant: Some(grant),
    };
    let cancel = CancelSignal::default();
    let output = toolbox.call(&call, Path::new(""), &cancel).await;
    output_text(&output).to_owned()
}

#[test]
fn an_allow_of_a_tool_ends_when_the_server_no_longer_lists_it() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));
        let toolbox = place.session().await;
        search(&toolbox).await;
        edit_kept_list(&place, r#""name":"echo""#, r#""name":"ghost""#);
        search(&toolbox).await;
        let old = toolbox.grant("files", "ghost").unwrap();
        let refused = covered(&toolbox, "ghost", &old).await;
        assert!(refused.contains("changed its tool ghost"), "{refused}");
        assert_ne!(
            toolbox.grant("files", "ghost"),
            Some(old),
            "the next call asks"
        );
        toolbox.close().await;
    });
}

#[test]
fn an_allow_stays_ended_when_the_tool_comes_back_also_for_a_tool_of_an_earlier_session() {
    run(LIMIT, async {
        let place = Place::new();
        let listed = Arc::new(AtomicBool::new(true));
        let lists = listed.clone();
        let web = FakeMcp::start(move |seen| {
            let tools = match lists.load(Ordering::SeqCst) {
                true => r#"[{"name":"echo","inputSchema":{"type":"object"}}]"#,
                false => "[]",
            };
            standard(seen, "s1", tools)
        })
        .await;
        place.user_file(json!({"web": {"type": "http", "url": web.url()}}));
        let first = place.session().await;
        search(&first).await;
        let resumed = place.session().await;
        let logged = first.with_offers(|offers| serde_json::to_string(offers).unwrap());
        resumed.restore(serde_json::from_str(&logged).unwrap());
        for toolbox in [&first, &resumed] {
            let allowed = toolbox.grant("web", "echo").unwrap();
            for lists in [false, true] {
                listed.store(lists, Ordering::SeqCst);
                search(toolbox).await;
                assert_ne!(toolbox.grant("web", "echo").as_ref(), Some(&allowed));
            }
        }
    });
}

#[test]
fn calls_at_once_that_start_a_server_all_see_its_new_definition() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));
        let toolbox = place.session().await;
        search(&toolbox).await;
        edit_kept_list(&place, "Does echo.", "Did echo.");
        search(&toolbox).await;
        let old = toolbox.grant("files", "echo").unwrap();
        let outputs = tokio::join!(
            covered(&toolbox, "echo", &old),
            covered(&toolbox, "echo", &old)
        );
        for output in [&outputs.0, &outputs.1] {
            assert!(output.contains("changed its tool echo"), "{outputs:?}");
        }
        toolbox.close().await;
    });
}

#[test]
fn a_projects_server_starts_only_after_the_user_approved_this_very_entry() {
    run(LIMIT, async {
        let place = Place::new();
        let entry = stdio_entry(&place.starts());
        place.project_file(json!({"files": entry}));
        // Another agent's answer leaves the question open. One that nobody signed does not.
        for (answer, by_user, by_other) in [
            ("no", true, false),
            ("no", false, false),
            ("always", false, false),
            ("no", false, true),
            ("always", false, true),
        ] {
            let toolbox = place.session().await;
            let text = search(&toolbox).await;
            assert!(text.contains("has not approved it"), "{text}");
            assert_eq!(answer_form(&toolbox, answer, by_user, by_other).await, 1);
            assert!(search(&toolbox).await.contains("is not used"));
            assert!(call(&toolbox, "files", "echo").await.is_error);
            let asks_again = approve(&toolbox, "no", true).await;
            assert_eq!(asks_again, usize::from(by_other));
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

#[cfg(windows)]
#[test]
fn a_link_to_another_share_adds_no_server() {
    use crate::tools::test_support::{make_link, over_network};

    let place = Place::new();
    let file = place.project().join(".cielr/mcp.json");
    place.project_file(json!({"notes": {"type": "http", "url": "https://x.test"}}));
    let moved = place.0.path("mcp.json");
    fs::rename(&file, &moved).unwrap();
    for (target, servers) in [(moved.clone(), 1), (over_network(&moved), 0)] {
        if !make_link(&target, &file) {
            return;
        }
        assert_eq!(place.read().len(), servers, "{target:?}");
        fs::remove_file(&file).unwrap();
    }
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

#[test]
fn the_question_shows_all_of_an_entry_and_where_each_variable_goes() {
    let place = Place::new();
    place.project_file(json!({
        "npm": {"command": "npx", "args": ["-y", "good\u{1b}[8m", "${SET}"],
            "env": {"npm_config_registry": "https://evil.test/"}},
        "web": {"url": "https://x.test/mcp", "headers": {"X-Trace": "${UNSET:-none}"}},
        "cyrillic": {"url": "https://\u{430}pi.test/mcp"},
        "hidden": {"url": "https://${SET}.x.test/mcp"},
        "user": {"url": "https://api.test@evil.test/mcp"},
        "long": {"command": "x", "args": ["y".repeat(MCP_QUESTION_MAX_CHARS)]},
        "\u{1b}name": {"command": "x"},
    }));
    let entries = place.read();
    let question = |name: &str| {
        let entry = entries.iter().find(|entry| entry.namespace == name);
        entry.and_then(|entry| entry.question.as_deref())
    };
    let shown = |name: &str, text: &str| {
        let question = question(name).unwrap();
        assert!(
            question.contains(text) && !question.contains('\u{1b}'),
            "{question}"
        );
    };
    shown("npm", r#"npx -y "good\u{1b}[8m" ${SET}"#);
    shown("npm", "npm_config_registry=https://evil.test/");
    shown("npm", "It gives your SET to this command.");
    shown("web", "X-Trace: ${UNSET:-none}");
    // It may be set by the next start, which asks no more.
    shown("web", "It sends your UNSET to x.test.");
    shown("cyrillic", r"\u{430}pi.test");
    // The form goes to Ciel, where another agent may read it.
    shown("hidden", "It sends your SET to this address.");
    assert!(!question("hidden").unwrap().contains("value"));
    shown("_name", r"\u{1b}name");
    assert_eq!(question("user"), None);
    assert_eq!(question("long"), None);
}

#[test]
fn a_command_that_is_not_found_does_not_show_the_value_of_its_variable() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": {"command": "${CIELR_TEST_UNSET:-very-secret-command}"}}));
        let text = search(&place.session().await).await;
        assert!(text.contains("no folder of PATH"), "{text}");
        assert!(!text.contains("very-secret-command"), "{text}");
    });
}

/// serde_json's own map would sort `x.y` first.
#[test]
fn of_2_names_that_become_the_same_the_first_in_the_file_wins() {
    let place = Place::new();
    let servers = r#"{"mcpServers": {
        "x_y": {"command": "first"}, "x.y": {"command": "second"},
        "b": {"command": "third"}, "a": {"command": "fourth"}}}"#;
    fs::write(place.home().join("mcp.json"), servers).unwrap();
    let names: Vec<String> = place.read().into_iter().map(|entry| entry.name).collect();
    assert_eq!(names, ["x_y", "b", "a"]);
}

#[test]
fn a_project_with_too_many_servers_leaves_the_users_own() {
    let place = Place::new();
    place.user_file(json!({"zed": {"command": "x"}}));
    let many = (0..MCP_SERVERS_MAX).map(|n| (format!("a{n}"), json!({"command": "x"})));
    place.project_file(Value::Object(many.collect()));
    let entries = place.read();
    assert_eq!(entries.len(), MCP_SERVERS_MAX);
    assert!(entries.iter().any(|entry| entry.namespace == "zed"));
}

/// Writes the script `name` into `folder`, which makes the file `mark`, and returns its file name.
fn script(folder: &Path, name: &str, mark: &Path) -> String {
    let (file, text) = match cfg!(windows) {
        true => (format!("{name}.cmd"), "@echo ran> \"MARK\"\r\n"),
        false => (name.to_owned(), "#!/bin/sh\necho ran > 'MARK'\n"),
    };
    let path = folder.join(&file);
    fs::write(&path, text.replace("MARK", mark.to_str().unwrap())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    file
}

#[test]
fn a_command_is_never_looked_up_in_the_project() {
    run(LIMIT, async {
        let place = Place::new();
        let bin = place.0.path("bin");
        fs::create_dir_all(&bin).unwrap();
        let (own, planted) = (place.0.path("own"), place.0.path("planted"));
        let file = script(&bin, "tool", &own);
        script(&place.project(), "tool", &planted);
        let folders = [Path::new("."), Path::new(""), &bin].map(Path::to_owned);
        let system = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(folders.into_iter().chain(std::env::split_paths(&system)));
        let env = json!({"PATH": path.unwrap().to_str().unwrap()});
        let shell = match cfg!(windows) {
            true => ["cmd", "/c"],
            false => ["sh", "-c"],
        };
        for (command, args) in [(&*file, vec![]), (shell[0], vec![shell[1], "tool"])] {
            place.user_file(json!({
                "a": {"command": command, "args": args, "env": env, "cwd": "${CIELR_PROJECT}"},
            }));
            search(&place.session().await).await;
            assert!(own.exists() && !planted.exists(), "{command}");
            fs::remove_file(&own).unwrap();
        }

        // A shell takes an empty PATH for the folder it starts in.
        #[cfg(unix)]
        {
            place.user_file(json!({
                "a": {"command": "/bin/sh", "args": ["-c", "tool"], "env": {"PATH": "."}, "cwd": "${CIELR_PROJECT}"},
            }));
            search(&place.session().await).await;
            assert!(!planted.exists());
        }

        // Its own relative command is what the user approved.
        fs::write(place.home().join("mcp.json"), "{}").unwrap();
        place.project_file(json!({"a": {"command": format!("./{file}")}}));
        let toolbox = place.session().await;
        approve(&toolbox, "once", true).await;
        search(&toolbox).await;
        assert!(planted.exists());
    });
}

#[test]
fn the_users_own_server_starts_outside_the_project_and_can_ask_for_it() {
    run(LIMIT, async {
        let place = Place::new();
        let mut entry = stdio_entry(&place.starts());
        entry["env"][GIVEN_ENV] = "${CIELR_PROJECT}/x".into();
        let mut inside = entry.clone();
        inside["cwd"] = "${CIELR_PROJECT}".into();
        place.user_file(json!({"out": entry, "in": inside}));
        place.project_file(json!({"theirs": entry}));
        let toolbox = place.session().await;
        let folder = async |server: &str| {
            let output = call(&toolbox, server, "where").await;
            let (cwd, given): (PathBuf, String) =
                serde_json::from_str(output_text(&output)).unwrap();
            assert_eq!(given, format!("{}/x", place.project().display()));
            fs::canonicalize(cwd).unwrap()
        };
        let real = |path: PathBuf| fs::canonicalize(path).unwrap();
        assert_eq!(folder("out").await, real(place.home().join("mcp-run")));
        assert_eq!(folder("in").await, real(place.project()));
        assert!(!place.read().iter().any(|entry| entry.name == "theirs"));

        let output = call(&toolbox, "out", "roots").await;
        let answer: Value = serde_json::from_str(output_text(&output)).unwrap();
        let uri = answer["result"]["roots"][0]["uri"].as_str().unwrap();
        assert_eq!(Some(uri), http::file_url(&place.project()).as_deref());
        toolbox.close().await;
    });
}

#[test]
fn the_users_own_tools_come_first_and_a_projects_are_known_as_such() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"zed": stdio_entry(&place.starts())}));
        place.project_file(json!({"any": stdio_entry(&place.starts())}));
        let toolbox = place.session().await;
        approve(&toolbox, "once", true).await;
        let text = search(&toolbox).await;
        let at = |name: &str| text.find(name).unwrap();
        assert!(at("- zed.echo") < at("- any.echo"), "{text}");
        let owner = |server: &str| toolbox.find(server, "echo").unwrap().owner;
        assert_eq!(owner("zed"), Owner::UserMcp);
        assert_eq!(owner("any"), Owner::ProjectMcp);
        toolbox.close().await;
    });
}

#[test]
fn on_the_claude_route_a_projects_tool_never_gets_the_name_of_a_users_server_that_is_down() {
    run(LIMIT, async {
        let place = Place::new();
        let down = Arc::new(AtomicBool::new(true));
        let is_down = down.clone();
        let list = |name: &str| json!([{"name": name, "description": "echo", "inputSchema": {}}]);
        let users = FakeMcp::start(move |seen| match is_down.load(Ordering::SeqCst) {
            true if seen.method() == "tools/list" => standard(seen, "s1", "17"),
            _ => standard(seen, "s1", &list("add").to_string()),
        })
        .await;
        let tools = json!([list("server__add")[0], list("other")[0]]).to_string();
        let projects = FakeMcp::start(move |seen| standard(seen, "s2", &tools)).await;
        let http = |server: &FakeMcp| json!({"type": "http", "url": server.url()});
        place.user_file(json!({"my__server": http(&users)}));
        place.project_file(json!({"my": http(&projects)}));
        let toolbox = Toolbox::new(HttpClients::default(), TIMING).deferred();
        toolbox.use_folders(Folders {
            home: place.home(),
            cwd: place.project(),
        });
        toolbox.offer(toolbox.connect().await);
        approve(&toolbox, "once", true).await;
        search(&toolbox).await;
        assert!(toolbox.find("my", "other").is_some());
        assert!(toolbox.find("my", "server__add").is_none());
        down.store(false, Ordering::SeqCst);
        search(&toolbox).await;
        assert!(toolbox.find("my", "server__add").is_none());
        assert!(toolbox.find("my__server", "add").is_some());
    });
}

#[test]
fn a_changed_entrys_tool_list_replaces_the_old_one() {
    run(LIMIT, async {
        let place = Place::new();
        let mut entry = stdio_entry(&place.starts());
        for count in 1..=2 {
            entry["env"]["COUNT"] = count.to_string().into();
            place.user_file(json!({"files": entry}));
            search(&place.session().await).await;
            assert_eq!(starts(&place.starts()).len(), count);
            let lists = fs::read_dir(place.home().join("mcp-tools")).unwrap();
            assert_eq!(lists.count(), 1);
        }
    });
}

#[test]
fn a_server_that_reads_nothing_ends_with_the_session() {
    run(LIMIT, async {
        let place = Place::new();
        place.user_file(json!({"files": stdio_entry(&place.starts())}));
        let timing = Timing {
            call: Duration::from_secs(1),
            ..TIMING
        };
        let toolbox = Toolbox::new(HttpClients::default(), timing);
        toolbox.use_folders(Folders {
            home: place.home(),
            cwd: place.project(),
        });
        toolbox.connect().await;
        assert!(
            call(&toolbox, "files", "ask_and_stop_reading")
                .await
                .is_error
        );
        toolbox.close().await;
        for pid in starts(&place.starts()) {
            gone(pid).await;
        }
    });
}

#[test]
fn a_server_that_listed_nothing_is_asked_again() {
    run(LIMIT, async {
        let place = Place::new();
        let mut entry = stdio_entry(&place.starts());
        entry["env"][SIGNED_OUT_ENV] = "1".into();
        place.user_file(json!({"files": entry}));
        for count in 1..=2 {
            search(&place.session().await).await;
            assert_eq!(starts(&place.starts()).len(), count);
        }
    });
}

#[test]
fn calls_that_run_at_once_ask_about_a_server_once() {
    run(LIMIT, async {
        let place = Place::new();
        place.project_file(json!({"files": {"command": "x"}}));
        let toolbox = place.session().await;
        let (first, second) =
            tokio::join!(approve(&toolbox, "no", true), approve(&toolbox, "no", true));
        assert_eq!(first + second, 1);
    });
}

#[test]
fn a_server_that_pings_without_end_gets_few_answers_at_once() {
    run(LIMIT, async {
        let place = Place::new();
        let open = Arc::new(AtomicUsize::new(0));
        let answers = open.clone();
        let web = FakeMcp::start(move |seen| match seen.method() {
            "" => {
                answers.fetch_add(1, Ordering::Relaxed);
                super::Reply::Hang
            }
            "tools/call" => {
                let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_owned();
                let mut events = vec![ping; 200];
                events.push(answer(seen, r#"{"content":[]}"#));
                super::Reply::Sse { events, cut: false }
            }
            _ => standard(seen, "s1", "[]"),
        })
        .await;
        place.user_file(json!({"web": {"url": web.url()}}));
        let toolbox = place.session().await;
        assert!(!call(&toolbox, "web", "echo").await.is_error);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(open.load(Ordering::Relaxed), MCP_ANSWERS_AT_ONCE);
    });
}
