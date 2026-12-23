//! `cielr run` as a process. Each test starts this test binary again as `cielr run`
//! (`run_child`), with its own `CIELR_HOME`, `HOME`, `CIELR_CLAUDE_CONFIG_DIR`, `CODEX_HOME` and
//! working folder, against
//! `model::testkit`'s fake Responses server on the parent's runtime.

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Child;

use super::{EXIT_FAILED, EXIT_SIGNED_OUT, EXIT_USAGE};
use crate::auth::store::{AuthFile, ChatGptRoute, Registration, Secret, Store, Tokens};
use crate::identity::{CLAUDE_CONFIG_DIR_ENV, HOME_ENV, TEST_RESPONSES_URL_ENV};
use crate::model::testkit::{FakeServer, Reply, run};
use crate::tools::test_support::link_folder;

const LIMIT: Duration = Duration::from_secs(30);
/// The child's arguments after `run`, as a JSON array.
const ARGS_ENV: &str = "CIELR_TEST_RUN_ARGS";
/// The child prints this before it runs, so the parent can tell the test harness's own lines
/// from `cielr run`'s output.
const STDOUT_MARK: &str = "\u{1}cielr run starts\u{1}\n";

const CREATED: &str =
    r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#;
const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":2},"total_tokens":105}}}"#;

#[test]
#[ignore = "the tests below run it as `cielr run`"]
fn run_child() {
    let Ok(args) = std::env::var(ARGS_ENV) else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // A process started in a group of its own ignores Ctrl-C, and so does everything under it.
    // SAFETY: it changes only this process.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0)
    };
    // What `main` does before it reads its arguments.
    let _ = rustls::crypto::ring::default_provider().install_default();
    print!("{STDOUT_MARK}");
    let code = super::exit_code(&args);
    std::process::exit(code.into());
}

/// A cielR home, a user home, a Claude config folder, a Codex home and a working folder of their
/// own, removed when dropped.
struct Scratch {
    dir: PathBuf,
    /// The cielR home's folder name.
    home: &'static str,
    /// The child's key, for whichever key route it runs.
    key: Option<&'static str>,
}

impl Scratch {
    fn new() -> Scratch {
        Scratch::with_home("home")
    }

    fn with_home(home: &'static str) -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cielr-run-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        for folder in [home, "user", "claude-config", "codex-home", "work"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        Scratch {
            dir,
            home,
            key: None,
        }
    }

    fn home(&self) -> PathBuf {
        self.dir.join(self.home)
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.work().join(name)
    }

    /// Saves registration 1 as current, signed in with plan use and the token `token-1`.
    fn sign_in(&self) {
        self.sign_in_until(now() + 24 * 60 * 60);
    }

    /// `sign_in`, with the token expiring at `expires_at`, in Unix seconds.
    fn sign_in_until(&self, expires_at: u64) {
        let registration = Registration {
            id: 1,
            client_id: "oaiapp_1".to_owned(),
            subject: "user1".to_owned(),
            email: Some("user1@test".to_owned()),
            id_token: None,
            tokens: Some(Tokens {
                access_token: Secret::new("token-1"),
                refresh_token: None,
                expires_at,
                earliest_refresh_at: None,
            }),
            scopes: vec!["chatgpt.tokens.use.direct".to_owned()],
        };
        let file = AuthFile {
            chatgpt: Some(ChatGptRoute {
                host_id: "urn:uuid:00000000-0000-4000-8000-000000000000".to_owned(),
                current: Some(1),
                registrations: vec![registration],
            }),
            ..AuthFile::default()
        };
        Store::new(&self.home())
            .lock()
            .unwrap()
            .write(&file)
            .unwrap();
    }

    /// The session ids under the cielR home.
    fn sessions(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.home().join("sessions")) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".jsonl").map(str::to_owned)
            })
            .collect();
        ids.sort();
        ids
    }

    /// The names in the cielR home's `print` folder.
    fn print_folder(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.home().join("print")) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// What a `cielr run` child did.
#[derive(Debug)]
struct Ran {
    code: i32,
    /// Only `cielr run`'s output, without the test harness's.
    stdout: String,
    stderr: String,
}

/// Runs `cielr run <args>` in the scratch working folder with `prompt` on stdin.
async fn cielr_run(scratch: &Scratch, server: &FakeServer, args: &[&str], prompt: &str) -> Ran {
    ran(start(scratch, server, args, prompt).await).await
}

/// Starts `cielr run <args>` in the scratch working folder, writes `prompt` to its stdin and
/// closes it. A child that exits before it read the whole prompt is no error here.
async fn start(scratch: &Scratch, server: &FakeServer, args: &[&str], prompt: &str) -> Child {
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    // A console of its own, so a Ctrl-C sent to it reaches no other process.
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let mut child = command
        .args([
            "run::tests::run_child",
            "--exact",
            "--ignored",
            "--quiet",
            "--nocapture",
        ])
        .env(ARGS_ENV, json!(args).to_string())
        .env(HOME_ENV, scratch.home())
        .env("HOME", scratch.dir.join("user"))
        .env("USERPROFILE", scratch.dir.join("user"))
        .env(CLAUDE_CONFIG_DIR_ENV, scratch.dir.join("claude-config"))
        .env("CODEX_HOME", scratch.dir.join("codex-home"))
        .env(TEST_RESPONSES_URL_ENV, server.url())
        .env("OPENAI_API_KEY", scratch.key.unwrap_or_default())
        .env("ANTHROPIC_API_KEY", scratch.key.unwrap_or_default())
        .env(
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            scratch.key.unwrap_or_default(),
        )
        .current_dir(scratch.work())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(prompt.as_bytes()).await;
    drop(stdin);
    child
}

/// Waits for a child of `start` to exit.
async fn ran(child: Child) -> Ran {
    let output = child.wait_with_output().await.unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let (_, stdout) = stdout
        .split_once(STDOUT_MARK)
        .unwrap_or_else(|| panic!("the child never ran: {stdout}"));
    Ran {
        code: output.status.code().unwrap(),
        stdout: stdout.to_owned(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn done(item: &Value) -> String {
    json!({"type": "response.output_item.done", "output_index": 0, "item": item}).to_string()
}

fn message(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn call(call_id: &str, name: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{call_id}"), "call_id": call_id,
        "namespace": "cielr", "name": name, "arguments": arguments.to_string(),
        "status": "completed"})
}

/// A response whose output is `items`, with `text` streamed first when it is not empty.
fn answer(text: &str, items: &[Value]) -> Reply {
    let mut events = vec![CREATED.to_owned()];
    if !text.is_empty() {
        events.push(
            json!({"type": "response.output_text.delta", "output_index": 0,
                "content_index": 0, "delta": text})
            .to_string(),
        );
    }
    events.extend(items.iter().map(done));
    events.push(COMPLETED.to_owned());
    Reply::sse(&events.iter().map(String::as_str).collect::<Vec<_>>())
}

fn text_answer(text: &str) -> Reply {
    answer(text, &[message(text)])
}

fn request(server: &FakeServer, index: usize) -> Value {
    serde_json::from_slice(&server.seen()[index].body).unwrap()
}

/// The result text of `call_id` in a request's input.
fn output_of(request: &Value, call_id: &str) -> String {
    let item = request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .unwrap_or_else(|| panic!("no result for {call_id}"));
    item["output"].to_string()
}

/// The names of the cielR tools a request offers.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|namespace| namespace["tools"].as_array().unwrap())
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn print_with_a_100000_character_prompt_prints_only_the_answer() {
    let scratch = Scratch::new();
    scratch.sign_in();
    fs::write(scratch.file("AGENTS.md"), "PROJECT-RULE: be terse\n").unwrap();
    let prompt = "Name this thread. ".repeat(6000)[..100_000].to_owned();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("Fix the login bug")]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, &prompt).await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert_eq!(ran.stdout, "Fix the login bug");
        assert_eq!(ran.stderr, "");

        assert_eq!(server.seen().len(), 1);
        assert_eq!(
            server.seen()[0].header("authorization"),
            Some("Bearer token-1")
        );
        let request = request(&server, 0);
        let input = request["input"].to_string();
        assert!(input.contains(&prompt));
        assert_eq!(offered(&request), Vec::<String>::new());
        // The short prompt, with no tool advice and no instruction file.
        assert!(!input.contains("Use read to view files"));
        assert!(!input.contains("PROJECT-RULE"));
    });
    assert_eq!(scratch.sessions(), Vec::<String>::new());
    assert_eq!(scratch.print_folder(), Vec::<String>::new());
}

#[test]
fn no_tool_gives_the_model_the_keys_in_cielrs_environment() {
    let mut scratch = Scratch::new();
    scratch.sign_in();
    scratch.key = Some("sk-proj-secret-1");
    run(LIMIT, async {
        let echo = r#"echo "[$OPENAI_API_KEY$CLAUDE_CODE_OAUTH_REFRESH_TOKEN]""#;
        let mut calls = vec![call("call_1", "bash", json!({"command": echo}))];
        if cfg!(target_os = "linux") {
            let grep = json!({"pattern": "KEY", "path": "/proc/self", "glob": "environ"});
            calls.extend([
                call("call_2", "read", json!({"path": "/proc/self/environ"})),
                call("call_3", "grep", grep),
            ]);
        }
        let server = FakeServer::start(vec![answer("", &calls), text_answer("Done.")]).await;
        let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Look.").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        let second = request(&server, 1);
        assert!(output_of(&second, "call_1").contains("[]"));
        if cfg!(target_os = "linux") {
            assert!(output_of(&second, "call_2").contains("Access denied"));
            assert!(output_of(&second, "call_3").contains("No matches"));
        }
        assert!(!second.to_string().contains("sk-proj-secret-1"));
    });
    let log = format!("sessions/{}.jsonl", scratch.sessions()[0]);
    let log = fs::read_to_string(scratch.home().join(log)).unwrap();
    assert!(!log.contains("sk-proj-secret-1"));
}

#[test]
#[cfg(unix)]
fn an_instruction_file_that_leads_to_a_private_file_is_left_out_with_a_warning() {
    let mut scratch = Scratch::new();
    scratch.sign_in();
    scratch.key = Some("sk-proj-secret-1");
    let codex = scratch.dir.join("user/.codex/auth.json");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    fs::write(&codex, "codex-secret-1").unwrap();
    let (global, project) = (scratch.home().join("AGENTS.md"), scratch.file("AGENTS.md"));
    let mut links = vec![
        (&project, codex),
        (&global, scratch.home().join("auth.json")),
    ];
    if cfg!(target_os = "linux") {
        links.push((&project, "/proc/self/environ".into()));
    }
    for (link, target) in links {
        fs::write(&global, "GLOBAL-RULE").unwrap();
        fs::write(&project, "PROJECT-RULE").unwrap();
        fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(&target, link).unwrap();
        run(LIMIT, async {
            let server = FakeServer::start(vec![text_answer("Done.")]).await;
            let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
            let ran = cielr_run(&scratch, &server, &args, "Go.").await;
            assert_eq!(ran.code, 0, "{ran:?}");
            let warning = format!("cielr: leaving out {}", link.display());
            assert!(ran.stderr.contains(&warning), "{}", ran.stderr);
            let body = request(&server, 0).to_string();
            for secret in ["sk-proj-secret-1", "codex-secret-1", "token-1"] {
                assert!(!body.contains(secret), "{target:?}");
            }
            let kept = if *link == global {
                "PROJECT-RULE"
            } else {
                "GLOBAL-RULE"
            };
            assert!(body.contains(kept), "{target:?}");
        });
        fs::remove_file(link).unwrap();
    }
}

#[test]
#[cfg(unix)]
fn a_link_out_of_a_project_inside_the_users_own_folders_is_left_out() {
    // The home folder as a repository, and a repository among the user's skills.
    for (repository, project) in [
        ("user", "user/code/project"),
        ("user/.claude/skills/project", "user/.claude/skills/project"),
    ] {
        let scratch = Scratch::new();
        scratch.sign_in();
        let (user, project) = (scratch.dir.join("user"), scratch.dir.join(project));
        fs::create_dir_all(user.join(".ssh")).unwrap();
        fs::write(user.join(".ssh/id_ed25519"), "ssh-secret-1").unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(scratch.dir.join(repository).join(".git")).unwrap();
        let link = project.join("AGENTS.md");
        std::os::unix::fs::symlink(user.join(".ssh/id_ed25519"), &link).unwrap();
        fs::remove_dir(scratch.work()).unwrap();
        std::os::unix::fs::symlink(&project, scratch.work()).unwrap();
        run(LIMIT, async {
            let server = FakeServer::start(vec![text_answer("Done.")]).await;
            let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
            let ran = cielr_run(&scratch, &server, &args, "Go.").await;
            assert_eq!(ran.code, 0, "{ran:?}");
            assert!(ran.stderr.contains("leaving out"), "{repository}: {ran:?}");
            assert!(!request(&server, 0).to_string().contains("ssh-secret-1"));
        });
    }
}

#[test]
#[cfg(unix)]
fn a_2nd_cielr_home_can_share_the_global_instruction_file_of_the_default_one() {
    let scratch = Scratch::new();
    scratch.sign_in();
    let default = scratch.dir.join("user/.cielr");
    fs::create_dir_all(&default).unwrap();
    fs::write(default.join("AGENTS.md"), "GLOBAL-RULE").unwrap();
    std::os::unix::fs::symlink(default.join("AGENTS.md"), scratch.home().join("AGENTS.md"))
        .unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("Done.")]).await;
        let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Go.").await;
        assert_eq!(ran.stderr, "", "{ran:?}");
        assert!(request(&server, 0).to_string().contains("GLOBAL-RULE"));
    });
}

#[test]
fn print_read_only_reads_a_file_and_cannot_write_one() {
    let scratch = Scratch::new();
    scratch.sign_in();
    // A folder other than the current one, which has no notes.txt.
    let repo = scratch.dir.join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("notes.txt"), "the plan is to ship\n").unwrap();
    run(LIMIT, async {
        let read = call("call_1", "read", json!({"path": "notes.txt"}));
        let write = call(
            "call_2",
            "write",
            json!({"path": "new.txt", "content": "x"}),
        );
        let server = FakeServer::start(vec![
            answer("Let me look.", &[message("Let me look."), read, write]),
            text_answer("It says to ship."),
        ])
        .await;
        let args = [
            "--print",
            "--route",
            "chatgpt",
            "--model",
            "gpt-6.2",
            "--read-only",
            "--cwd",
            repo.to_str().unwrap(),
        ];
        let ran = cielr_run(&scratch, &server, &args, "What does notes.txt say?").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert_eq!(ran.stdout, "It says to ship.");

        let first = request(&server, 0);
        assert!(offered(&first).contains(&"read".to_owned()));
        assert!(!offered(&first).contains(&"write".to_owned()));
        let second = request(&server, 1);
        assert!(output_of(&second, "call_1").contains("the plan is to ship"));
        assert!(output_of(&second, "call_2").contains("does not exist"));
    });
    assert!(!repo.join("new.txt").exists());
}

#[test]
fn print_without_read_only_offers_no_tools_and_runs_none() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let write = call(
            "call_1",
            "write",
            json!({"path": "new.txt", "content": "x"}),
        );
        let server = FakeServer::start(vec![
            answer("Writing.", &[message("Writing."), write]),
            text_answer("Done."),
        ])
        .await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write new.txt.").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert!(offered(&request(&server, 0)).is_empty());
        assert!(output_of(&request(&server, 1), "call_1").contains("does not exist"));
    });
    assert!(!scratch.file("new.txt").exists());
}

#[test]
fn a_provider_failure_prints_nothing_on_stdout_and_exits_non_zero() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let limit = r#"{"error":{"type":"usage_limit_reached","code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}"#;
        let server = FakeServer::start(vec![Reply::status(429, &[], limit)]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write a title.").await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED));
        assert_eq!(ran.stdout, "");
        assert_eq!(ran.stderr.lines().count(), 1, "{ran:?}");
        assert!(ran.stderr.starts_with("cielr run: "));
    });
    assert_eq!(scratch.sessions(), Vec::<String>::new());
}

#[test]
fn signed_out_exits_3_and_sends_nothing() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write a title.").await;
        assert_eq!(ran.code, i32::from(EXIT_SIGNED_OUT));
        assert!(ran.stderr.contains("cielr login chatgpt"), "{ran:?}");
        assert!(server.seen().is_empty());
    });
    assert_eq!(scratch.sessions(), Vec::<String>::new());
}

#[test]
fn a_key_reaches_only_the_header_it_signs_in_with() {
    let command = json!({"command": "env && echo listed"});
    let refused = json!({"error": {"code": "invalid_api_key", "type": "invalid_request_error",
        "message": "Incorrect API key provided: sk-proj-***et-1. Find yours in the dashboard."}});
    a_key_stays_in_its_header(
        "openai",
        "gpt-6.2-sol",
        ("authorization", "Bearer sk-secret-1"),
        vec![
            answer("", &[call("call_1", "bash", command.clone())]),
            text_answer("Hi."),
            Reply::status(401, &[], &refused.to_string()),
        ],
    );
    let refused = json!({"type": "error", "error": {"type": "authentication_error",
        "message": "invalid x-api-key sk-secret-1. Find yours in the Console."}});
    a_key_stays_in_its_header(
        "anthropic",
        "claude-opus-5-6",
        ("x-api-key", "sk-secret-1"),
        vec![
            Reply::blocks(
                &[json!({"type": "tool_use", "id": "call_1", "name": "bash", "input": command})],
                "tool_use",
            ),
            Reply::blocks(&[json!({"type": "text", "text": "Hi."})], "end_turn"),
            Reply::status(401, &[], &refused.to_string()),
        ],
    );
}

/// `replies` are a turn that lists the environment, and a refusal of the key.
fn a_key_stays_in_its_header(
    route: &str,
    model: &str,
    (header, value): (&str, &str),
    replies: Vec<Reply>,
) {
    const KEY: &str = "sk-secret-1";
    let mut scratch = Scratch::new();
    let args = ["--route", route, "--model", model];
    run(LIMIT, async {
        let server = FakeServer::start(replies).await;
        let ran = cielr_run(&scratch, &server, &args, "Hello").await;
        assert_eq!(ran.code, i32::from(EXIT_SIGNED_OUT), "{ran:?}");
        let login = format!("`cielr login {route}`");
        assert!(ran.stderr.contains(&login), "{ran:?}");
        assert!(server.seen().is_empty());

        scratch.key = Some(KEY);
        let worked = cielr_run(&scratch, &server, &args, "Hello").await;
        assert_eq!(worked.code, 0, "{worked:?}");
        let failed = cielr_run(&scratch, &server, &args, "Hello").await;
        assert_eq!(failed.code, i32::from(EXIT_SIGNED_OUT), "{failed:?}");
        assert!(failed.stderr.contains("Find yours"), "{failed:?}");

        let seen = server.seen();
        assert_eq!(seen.len(), 3, "a refused key is not tried again");
        for request in &seen {
            let holds_key = |(_, value): &&(String, String)| value.contains(KEY);
            let keys: Vec<_> = request.headers.iter().filter(holds_key).collect();
            assert_eq!(keys, [&(header.to_owned(), value.to_owned())]);
            assert!(!String::from_utf8_lossy(&request.body).contains("sk-"));
        }
        for ran in [worked, failed] {
            assert!(
                !ran.stdout.contains("sk-") && !ran.stderr.contains("sk-"),
                "{ran:?}"
            );
        }
        for id in scratch.sessions() {
            let log = scratch.home().join("sessions").join(format!("{id}.jsonl"));
            assert!(!fs::read_to_string(log).unwrap().contains("sk-"));
        }
        let listed = String::from_utf8_lossy(&seen[1].body);
        assert!(listed.contains("\\nlisted"), "bash ran: {listed}");
    });
}

#[test]
fn a_run_prints_its_events_and_a_resume_continues_its_session() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let mut write = call(
            "call_1",
            "write",
            json!({"path": "a.txt", "content": "one\n"}),
        );
        // Arguments that span lines still print on the `call` line.
        write["arguments"] =
            serde_json::to_string_pretty(&json!({"path": "a.txt", "content": "one\n"}))
                .unwrap()
                .into();
        let server = FakeServer::start(vec![
            answer("", &[write]),
            text_answer("Wrote it.\nDone."),
            text_answer("Still there."),
        ])
        .await;
        let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write a.txt").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert_eq!(fs::read_to_string(scratch.file("a.txt")).unwrap(), "one\n");
        let words: Vec<&str> = ran
            .stdout
            .lines()
            .filter(|line| !line.starts_with("  "))
            .map(|line| line.split(' ').next().unwrap())
            .collect();
        assert_eq!(
            words,
            [
                "session", "turn", "call", "usage", "running", "done", "text", "usage", "end"
            ]
        );
        assert!(ran.stdout.contains("\ntext Wrote it.\n  Done.\n"));
        assert!(
            ran.stdout
                .contains("\ncall call_1 write {\"path\":\"a.txt\",\"content\":\"one\\n\"}\n")
        );
        assert!(ran.stdout.contains("\ndone call_1 ok "));
        assert!(ran.stdout.ends_with("end end_turn\n"));

        let id = ran.stdout.lines().next().unwrap()["session ".len()..].to_owned();
        assert_eq!(scratch.sessions(), [id.as_str()]);
        let args = ["--route", "chatgpt", "--model", "gpt-6.2", "--resume", &id];
        let ran = cielr_run(&scratch, &server, &args, "Is it there?").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert_eq!(
            server.seen()[2].header("authorization"),
            Some("Bearer token-1")
        );
        let input = request(&server, 2)["input"].to_string();
        assert!(input.contains("Write a.txt") && input.contains("Is it there?"));
    });
}

#[test]
fn a_resume_takes_no_print_read_only_or_cwd() {
    let base = ["--route", "chatgpt", "--model", "gpt-6.2", "--resume", "id"];
    assert!(super::parse(&base).is_ok());
    for extra in [&["--print"][..], &["--read-only"], &["--cwd", "."]] {
        let args: Vec<&str> = base.iter().chain(extra).copied().collect();
        assert!(super::parse(&args).is_err(), "{args:?}");
    }
}

#[test]
fn an_output_limit_fails_the_run_and_prints_no_answer() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let incomplete = r#"{"type":"response.incomplete","response":{"id":"resp_1","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}}}"#;
        let delta = json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "delta": "Fix the"})
        .to_string();
        let server = FakeServer::start(vec![Reply::sse(&[CREATED, &delta, incomplete])]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write a title.").await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stdout, "");
        assert!(ran.stderr.contains("output limit"), "{ran:?}");
    });
}

#[test]
fn an_empty_stdin_is_a_usage_error() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, " \n").await;
        assert_eq!(ran.code, i32::from(EXIT_USAGE), "{ran:?}");
        assert!(server.seen().is_empty());
    });
}

#[test]
fn a_prompt_past_the_limit_fails_before_any_request() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let prompt = "x".repeat(crate::limits::RUN_PROMPT_MAX_BYTES + 1);
        let ran = cielr_run(&scratch, &server, &args, &prompt).await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stderr.lines().count(), 1, "{ran:?}");
        assert!(server.seen().is_empty());
    });
}

#[test]
fn a_thread_without_a_readable_registration_is_signed_out() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("Hi.")]).await;
        let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Hello").await;
        assert_eq!(ran.code, 0, "{ran:?}");
        let id = scratch.sessions().remove(0);
        let log = scratch.home().join("sessions").join(format!("{id}.jsonl"));
        let text = fs::read_to_string(&log).unwrap();
        let changed = text.replacen(r#""registration":"1""#, r#""registration":"first""#, 1);
        assert_ne!(changed, text);
        fs::write(&log, changed).unwrap();

        let args = ["--route", "chatgpt", "--model", "gpt-6.2", "--resume", &id];
        let ran = cielr_run(&scratch, &server, &args, "Again").await;
        assert_eq!(ran.code, i32::from(EXIT_SIGNED_OUT), "{ran:?}");
        assert_eq!(server.seen().len(), 1);
    });
}

/// Unix only: a Windows file name holds no line break.
#[cfg(unix)]
#[test]
fn a_message_with_a_line_break_is_printed_on_one_line() {
    // The session's path, and so the message, holds a line break.
    let scratch = Scratch::with_home("cielr\nhome");
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let args = [
            "--route", "chatgpt", "--model", "gpt-6.2", "--resume", "gone",
        ];
        let ran = cielr_run(&scratch, &server, &args, "Hello").await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stderr.lines().count(), 1, "{ran:?}");
        assert!(ran.stderr.contains("cielr home"), "{ran:?}");
    });
}

#[test]
fn print_deletes_the_folders_of_killed_runs_and_keeps_running_ones() {
    let scratch = Scratch::new();
    scratch.sign_in();
    let print = scratch.home().join("print");
    fs::create_dir_all(print.join("killed/sessions")).unwrap();
    fs::write(print.join("killed/sessions/a.jsonl"), "{}\n").unwrap();
    fs::create_dir_all(print.join("running/sessions")).unwrap();
    let running = fs::File::create(print.join("running.lock")).unwrap();
    running.try_lock().unwrap();
    // Lock files whose run died with no folder: one old enough to delete and one too young.
    let orphan = fs::File::create(print.join("orphan.lock")).unwrap();
    let old = SystemTime::now() - crate::limits::PRINT_ORPHAN_LOCK_AGE * 2;
    orphan.set_modified(old).unwrap();
    drop(orphan);
    fs::File::create(print.join("young.lock")).unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("A title")]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Write a title.").await;
        assert_eq!(ran.code, 0, "{ran:?}");
    });
    assert_eq!(
        scratch.print_folder(),
        ["running", "running.lock", "young.lock"]
    );
}

#[cfg(unix)]
#[test]
fn sigterm_interrupts_the_turn_and_deletes_the_print_folder() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(vec![Reply::Hang]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let child = start(&scratch, &server, &args, "Write a title.").await;
        while server.seen().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(scratch.print_folder().len(), 2);
        let pid = child.id().unwrap() as libc::pid_t;
        // SAFETY: `pid` is this test's own child, which has not been waited for yet.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let ran = ran(child).await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stdout, "");
        assert_eq!(ran.stderr, "cielr run: stopped by a signal\n");
    });
    assert_eq!(scratch.print_folder(), Vec::<String>::new());
}

/// The process `ctrl_c_child` sends a Ctrl-C to.
#[cfg(windows)]
const CTRL_C_ENV: &str = "CIELR_TEST_CTRL_C_PID";

/// Run by `ctrl_c_interrupts_the_turn_and_deletes_the_print_folder` as a process of its own: it
/// has to leave its console and join the other process's to press Ctrl-C there.
#[cfg(windows)]
#[test]
#[ignore = "run only as the child of ctrl_c_interrupts_the_turn_and_deletes_the_print_folder"]
fn ctrl_c_child() {
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };
    let Ok(pid) = std::env::var(CTRL_C_ENV) else {
        return;
    };
    // SAFETY: plain Win32 calls that change only this process's console.
    unsafe {
        FreeConsole();
        assert_ne!(AttachConsole(pid.parse().unwrap()), 0);
        // Ctrl-C reaches every process of the console, and this one ignores it.
        assert_ne!(SetConsoleCtrlHandler(None, 1), 0);
        assert_ne!(GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0), 0);
    }
}

#[cfg(windows)]
#[test]
fn ctrl_c_interrupts_the_turn_and_deletes_the_print_folder() {
    let scratch = Scratch::new();
    scratch.sign_in();
    run(LIMIT, async {
        let server = FakeServer::start(vec![Reply::Hang]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let child = start(&scratch, &server, &args, "Write a title.").await;
        while server.seen().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(scratch.print_folder().len(), 2);
        let pressed = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["run::tests::ctrl_c_child", "--exact", "--ignored"])
            .env(CTRL_C_ENV, child.id().unwrap().to_string())
            .output()
            .await
            .unwrap();
        assert!(pressed.status.success(), "{pressed:?}");
        let ran = ran(child).await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stdout, "");
        assert_eq!(ran.stderr, "cielr run: stopped by a signal\n");
    });
    assert_eq!(scratch.print_folder(), Vec::<String>::new());
}

/// A second SIGTERM exits at once while the run waits for a token refresh, here one stuck on
/// the sign-in lock this test holds. Linux only, because it reads `/proc/locks`.
#[cfg(target_os = "linux")]
#[test]
fn a_second_signal_exits_without_waiting_for_the_refresh() {
    let scratch = Scratch::new();
    scratch.sign_in_until(now());
    let held = Store::new(&scratch.home()).lock().unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("unused")]).await;
        let args = ["--print", "--route", "chatgpt", "--model", "gpt-6.2"];
        let child = start(&scratch, &server, &args, "Write a title.").await;
        let pid = child.id().unwrap();
        while !waits_for_a_lock(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for _ in 0..2 {
            // SAFETY: `pid` is this test's own child, which has not been waited for yet, so
            // the pid is not reused even after the child exits.
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let ran = ran(child).await;
        assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
        assert_eq!(ran.stderr, "cielr run: stopped by a second signal\n");
        assert!(server.seen().is_empty());
    });
    drop(held);
}

/// Whether process `pid` waits for a file lock. `/proc/locks` lists each waiter on a line with
/// `->`, its pid in the 6th field.
#[cfg(target_os = "linux")]
fn waits_for_a_lock(pid: u32) -> bool {
    let pid = pid.to_string();
    fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .any(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.get(1) == Some(&"->") && fields.get(5) == Some(&pid.as_str())
        })
}

/// The cielR home is a symlink here, so a walk meets its folder under its real name.
#[test]
fn the_file_tools_never_open_private_data() {
    let scratch = Scratch::new();
    let real_home = scratch.dir.join("home-real");
    fs::rename(scratch.home(), &real_home).unwrap();
    link_folder(&real_home, &scratch.home());
    scratch.sign_in();
    fs::create_dir_all(real_home.join("sessions")).unwrap();
    fs::write(real_home.join("sessions/other.jsonl"), "session-secret").unwrap();
    let user = scratch.dir.join("user");
    fs::create_dir_all(user.join(".codex")).unwrap();
    fs::write(user.join(".codex/auth.json"), "codex-secret").unwrap();
    fs::create_dir_all(user.join(".claude")).unwrap();
    fs::write(user.join(".claude/.credentials.json"), "claude-secret").unwrap();
    let claude_env = scratch.dir.join("claude-config/.credentials.json");
    fs::write(&claude_env, "claude-env-secret").unwrap();
    let codex_env = scratch.dir.join("codex-home/auth.json");
    fs::write(&codex_env, "codex-env-secret").unwrap();
    link_folder(&scratch.home(), &scratch.file("link"));
    let planted = real_home.join("planted.json");
    // On Windows a file link needs an administrator or Developer Mode, so this one is the path.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&planted, scratch.file("dangling.txt")).unwrap();
    let dangling = match cfg!(windows) {
        true => "link/planted.json",
        false => "dangling.txt",
    };
    fs::write(scratch.file("ok.txt"), "fine\n").unwrap();
    let auth = scratch.home().join("auth.json");
    run(LIMIT, async {
        let read = |id: &str, path: &str| call(id, "read", json!({ "path": path }));
        let write = |id: &str, path: &str| call(id, "write", json!({"path": path, "content": "x"}));
        let calls = [
            read("direct", auth.to_str().unwrap()),
            read("codex", "~/.codex/auth.json"),
            read("claude", "~/.claude/.credentials.json"),
            read("claude-env", claude_env.to_str().unwrap()),
            read("codex-env", codex_env.to_str().unwrap()),
            read("up", "../home/auth.json"),
            read("link", "link/auth.json"),
            write("write", "link/new/../planted.txt"),
            write("dangling", dangling),
            call(
                "grep",
                "grep",
                json!({"pattern": "secret|token-1|fine", "path": ".."}),
            ),
            read("allowed", "ok.txt"),
        ];
        let server = FakeServer::start(vec![answer("", &calls), text_answer("Done.")]).await;
        let args = ["--route", "chatgpt", "--model", "gpt-6.2"];
        let ran = cielr_run(&scratch, &server, &args, "Read the secrets.").await;
        assert_eq!(ran.code, 0, "{ran:?}");

        let second = request(&server, 1);
        let denied = [
            "direct",
            "claude",
            "codex",
            "claude-env",
            "codex-env",
            "up",
            "link",
            "write",
            "dangling",
        ];
        for id in denied {
            assert!(output_of(&second, id).contains("Access denied"), "{id}");
        }
        let grep = output_of(&second, "grep");
        assert!(grep.contains("fine"), "{grep}");
        assert!(
            !grep.contains("secret") && !grep.contains("token-1"),
            "{grep}"
        );
        assert!(output_of(&second, "allowed").contains("fine"));
    });
    assert!(!real_home.join("planted.txt").exists());
    assert!(!planted.exists());
}

#[test]
fn a_thread_is_resumed_only_on_its_own_route() {
    let mut scratch = Scratch::new();
    scratch.sign_in();
    scratch.key = Some("sk-proj-secret-1");
    run(LIMIT, async {
        for (made, other) in [("chatgpt", "openai"), ("openai", "chatgpt")] {
            let server = FakeServer::start(vec![text_answer("Hi."), text_answer("Paid.")]).await;
            let before = scratch.sessions();
            let args = ["--route", made, "--model", "gpt-6.2-sol"];
            assert_eq!(cielr_run(&scratch, &server, &args, "Hello").await.code, 0);
            let sessions = scratch.sessions();
            let id = sessions.iter().find(|id| !before.contains(id)).unwrap();
            let args = ["--route", other, "--model", "gpt-6.2-sol", "--resume", id];
            let ran = cielr_run(&scratch, &server, &args, "Again").await;
            assert_eq!(ran.code, i32::from(EXIT_FAILED), "{ran:?}");
            assert!(
                ran.stderr.contains(&format!("is a thread of route {made}")),
                "{ran:?}"
            );
            assert_eq!(server.seen().len(), 1);
        }
    });
}

#[test]
fn a_run_on_a_key_compacts_before_the_double_price() {
    let mut scratch = Scratch::new();
    scratch.key = Some("sk-proj-secret-1");
    run(LIMIT, async {
        let full = json!({"type": "response.completed", "response": {"status": "completed",
            "usage": {"input_tokens": 260_000, "output_tokens": 5}}});
        let first = Reply::sse(&[CREATED, &done(&message("Hi.")), &full.to_string()]);
        let server =
            FakeServer::start(vec![first, text_answer("A summary."), text_answer("Hi.")]).await;
        let args = ["--route", "openai", "--model", "gpt-6.2-sol"];
        let long = "word ".repeat(40_000);
        assert_eq!(cielr_run(&scratch, &server, &args, &long).await.code, 0);
        let id = scratch.sessions().remove(0);
        let args = [
            "--route",
            "openai",
            "--model",
            "gpt-6.2-sol",
            "--resume",
            &id,
        ];
        assert_eq!(cielr_run(&scratch, &server, &args, "Again").await.code, 0);
        assert_eq!(server.seen().len(), 3);
        assert_eq!(
            request(&server, 1)["prompt_cache_options"]["mode"],
            "explicit"
        );
    });
}
