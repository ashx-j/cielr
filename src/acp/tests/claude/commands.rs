//! `cielr status`, `login` and `run` on route `claude`.

use super::*;

/// The child's arguments, as a JSON array.
const COMMAND_ENV: &str = "CIELR_TEST_COMMAND";

#[test]
#[ignore = "the tests below run it as `cielr`"]
fn command_child() {
    let Ok(args) = std::env::var(COMMAND_ENV) else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    println!("{STDOUT_MARK}");
    let code = |code| i32::from(code != std::process::ExitCode::SUCCESS);
    std::process::exit(match args[0] {
        "status" => code(crate::status::main(&args[1..])),
        "login" => code(crate::auth::login::main(&args[1..])),
        "logout" => code(crate::auth::login::logout(&args[1..])),
        "run" => crate::run::exit_code(&args[1..]).into(),
        other => panic!("no command {other}"),
    });
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Starts `cielr <args>` with `stdin`.
async fn start(
    scratch: &Scratch,
    server: &FakeServer,
    binary: &Path,
    args: &[&str],
    stdin: &str,
) -> tokio::process::Child {
    use tokio::io::AsyncWriteExt;
    let test = "acp::tests::claude::commands::command_child";
    let mut child = command(scratch, server, binary)
        .args([test, "--exact", "--ignored", "--quiet", "--nocapture"])
        .env(COMMAND_ENV, json!(args).to_string())
        .env(HOME_ENV, scratch.home())
        .env("HOME", scratch.dir.join("user"))
        .env("USERPROFILE", scratch.dir.join("user"))
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(scratch.work())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let _ = pipe.write_all(stdin.as_bytes()).await;
    child
}

async fn ended(child: tokio::process::Child) -> Ran {
    let out = child.wait_with_output().await.unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let stdout = text(out.stdout);
    let (_, stdout) = stdout.split_once(&format!("{STDOUT_MARK}\n")).unwrap();
    Ran {
        code: out.status.code().unwrap(),
        stdout: stdout.to_owned(),
        stderr: text(out.stderr),
    }
}

/// `cielr status --json --route claude` with `more`, and its document.
async fn status(scratch: &Scratch, server: &FakeServer, binary: &Path, more: &[&str]) -> Value {
    let args = [&["status", "--json", "--route", "claude"], more].concat();
    let ran = ended(start(scratch, server, binary, &args, "").await).await;
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    serde_json::from_str(&ran.stdout).unwrap()
}

const REFRESH: &[&str] = &["--refresh"];

/// A `claude` that says what `says.json` in the scratch folder holds: its `version`, the
/// `initialize` answer's `about` and the plan's `limits`. `auth` changes the account in there,
/// and a prompt gets `turn` as its `result` line.
#[cfg(unix)]
fn stand_in(scratch: &Scratch, says: &Value) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    scratch.write("says.json", &says.to_string());
    let path = scratch.dir.join("claude.py");
    let script = format!(
        r#"#!/usr/bin/env -S python3 -I
import sys, json
path = {path:?}
says = json.load(open(path))
def out(value):
    print(json.dumps(value), flush=True)
if sys.argv[1] == "--version":
    print(says["version"], "(Claude Code)")
    sys.exit()
if sys.argv[1] == "auth":
    account = says["about"]["account"]
    account.pop("subscriptionType", None)
    if sys.argv[2] == "login":
        account["subscriptionType"] = "Claude Max"
    json.dump(says, open(path, "w"))
    print("claude auth", sys.argv[2])
    sys.exit()
if "exit" in says:
    sys.exit(says["exit"])
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        answers = {{"initialize": says["about"], "get_settings": {{"effective": {{}}, "applied": {{"effort": "low"}}}},
            "get_usage": {{"rate_limits_available": True, "rate_limits": says.get("limits")}}}}
        out({{"type": "control_response", "response": {{"subtype": "success",
            "request_id": m["request_id"], "response": answers.get(m["request"]["subtype"])}}}})
    if m["type"] == "user":
        out({{"type": "user", "uuid": m["uuid"], "isReplay": True, "message": m["message"]}})
        out({{"type": "assistant", "uuid": "answer-1", "message": {{"id": "m1", "model": "claude",
            "content": [{{"type": "text", "text": "Yes."}}], "usage": {{"output_tokens": 1}}}}}})
        out({{"type": "rate_limit_event", "rate_limit_info": says.get("event", {{}})}})
        out({{"type": "result", "subtype": "success", "is_error": False, **says["turn"]}})
        out({{"type": "command_lifecycle", "command_uuid": m["uuid"], "state": "completed"}})
"#,
        path = scratch.dir.join("says.json"),
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// What a signed-in Claude Code of this version says.
#[cfg(unix)]
fn says(version: &str) -> Value {
    let row = |value: &str, id: &str, about: &str| {
        json!({"value": value, "resolvedModel": id, "displayName": value, "description": about,
            "supportedEffortLevels": ["low", "high"]})
    };
    json!({
        "version": version,
        "about": {
            "claude_code_version": version,
            "account": {"apiProvider": "firstParty", "subscriptionType": "Claude Max"},
            "models": [
                row("default", "claude-opus-7", "Opus 7 · Best for everything"),
                row("opus", "claude-opus-7", "Opus 7 · Best for everything"),
                row("haiku", "claude-haiku-5-5", "Haiku 5.5 · Fastest"),
                row("mega", "claude-mega-1", "Mega 1 · Uses usage credits"),
            ],
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------------------------

#[test]
fn a_refresh_reads_the_real_claude_codes_sign_in_and_models_without_a_model_request() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        sign_in(&scratch);
        let server = FakeServer::start(vec![]).await;
        let cached = status(&scratch, &server, &binary, &[]).await;
        assert_eq!(cached["state"], "uninitialized");
        let fresh = status(&scratch, &server, &binary, REFRESH).await;
        assert_eq!(
            (&fresh["state"], &fresh["plan"]),
            (&json!("ready"), &json!("Claude Max"))
        );
        assert!(fresh["claudeVersion"].is_string());
        let models = fresh["models"].as_array().unwrap();
        let defaults = models.iter().filter(|model| model["default"] == true);
        assert_eq!(defaults.count(), 1);
        for model in models {
            let id = model["id"].as_str().unwrap();
            assert!(id.starts_with("claude-"), "{id}");
            assert!(model["efforts"].as_array().unwrap().len() > 1);
            assert!(model["defaultEffort"].is_string());
        }
        assert_eq!(status(&scratch, &server, &binary, &[]).await, fresh);
        assert_eq!(server.seen().len(), 0);
        let transcripts = fs::read_dir(scratch.dir.join("claude/projects"));
        assert_eq!(transcripts.map_or(0, |folder| folder.count()), 0);

        fs::remove_file(scratch.dir.join("claude/.credentials.json")).unwrap();
        let out = status(&scratch, &server, &binary, REFRESH).await;
        assert_eq!(out["state"], "signed_out");
        assert_eq!(out["models"], fresh["models"], "the last good list");
        let detail = out["detail"].as_str().unwrap();
        let folder = scratch.dir.join("claude");
        let folder = format!("CIELR_CLAUDE_CONFIG_DIR='{}'", folder.display());
        assert!(detail.contains(&folder), "{detail}");
        assert!(detail.contains("cielr login claude"), "{detail}");

        let path = scratch.dir.join("claude/.claude.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["primaryApiKey"] = json!("sk-ant-api03-paid");
        fs::write(&path, config.to_string()).unwrap();
        let key = status(&scratch, &server, &binary, REFRESH).await;
        assert_eq!(key["state"], "unavailable");
        assert!(key["detail"].as_str().unwrap().contains("API key"));
    });
}

#[cfg(unix)]
#[test]
fn a_refresh_reports_new_models_the_plans_usage_and_an_untested_version() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let mut says = says("99.0.1");
        says["limits"] = json!({
            "five_hour": {"utilization": 41.5, "resets_at": "2026-12-23T15:00:00Z"},
            "seven_day": {"utilization": 12, "resets_at": null},
            "seven_day_opus": null,
            "model_scoped": [{"display_name": "Fable 5", "utilization": 3, "resets_at": null}],
        });
        let claude = stand_in(&scratch, &says);
        let fresh = status(&scratch, &server, &claude, REFRESH).await;
        assert_eq!(fresh["state"], "ready");
        assert!(fresh["detail"].as_str().unwrap().contains("99.0.1"));
        let model = |id: &str, label: &str, default: bool| {
            json!({"id": id, "label": label, "default": default, "efforts": ["low", "high"],
                "defaultEffort": "low", "images": true})
        };
        let mut haiku = model("claude-haiku-5-5", "Haiku 5.5", false);
        haiku["contextWindow"] = json!(1_000_000);
        // Nobody knows the new model's context window yet.
        assert_eq!(
            fresh["models"],
            json!([model("claude-opus-7", "Opus 7", true), haiku])
        );
        assert_eq!(
            fresh["usageLimits"]["windows"],
            json!([
                {"id": "five_hour", "kind": "session", "label": "5 hour limit", "usedPercent": 41.5,
                    "resetsAt": "2026-12-23T15:00:00Z", "windowDurationMins": 300},
                {"id": "seven_day", "kind": "weekly", "label": "Weekly limit", "usedPercent": 12.0,
                    "windowDurationMins": 10080},
                {"id": "seven_day_fable_5", "kind": "weekly", "label": "Weekly Fable 5 limit",
                    "usedPercent": 3.0, "windowDurationMins": 10080},
            ])
        );

        // A refresh that could not read the usage keeps the last one.
        says["limits"] = Value::Null;
        stand_in(&scratch, &says);
        let later = status(&scratch, &server, &claude, REFRESH).await;
        assert_eq!(later["usageLimits"], fresh["usageLimits"]);
    });
}

#[cfg(unix)]
#[test]
fn a_claude_code_that_is_missing_too_old_or_broken_is_told_apart() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let missing = scratch.dir.join("nowhere/claude");
        let doc = status(&scratch, &server, &missing, REFRESH).await;
        assert_eq!(doc["state"], "unavailable");
        assert!(
            doc["detail"]
                .as_str()
                .unwrap()
                .contains("found no Claude Code")
        );

        // An old one may stop at a flag it does not know.
        for exits in [false, true] {
            let mut old = says("2.1.200");
            if exits {
                old["exit"] = json!("error: unknown option");
            }
            let claude = stand_in(&scratch, &old);
            let doc = status(&scratch, &server, &claude, REFRESH).await;
            assert_eq!(doc["state"], "unavailable");
            assert!(
                doc["detail"]
                    .as_str()
                    .unwrap()
                    .contains("2.1.200 is too old")
            );
        }

        let claude = stand_in(&scratch, &says("2.1.322"));
        let ready = status(&scratch, &server, &claude, REFRESH).await;
        let mut broken = says("2.1.322");
        broken["exit"] = json!("out of memory");
        stand_in(&scratch, &broken);
        let args = ["status", "--json", "--route", "claude", "--refresh"];
        let ran = ended(start(&scratch, &server, &claude, &args, "").await).await;
        assert_eq!((ran.code, ran.stdout.as_str()), (1, ""));
        assert!(ran.stderr.contains("out of memory"), "{}", ran.stderr);
        assert_eq!(status(&scratch, &server, &claude, &[]).await, ready);
    });
}

#[cfg(unix)]
#[test]
fn a_thread_keeps_the_status_fresh_and_learns_the_context_window() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let mut says = says("2.1.322");
        says["turn"] = json!({"modelUsage": {"claude-opus-7": {"contextWindow": 123_456}}});
        says["limits"] = json!({"five_hour": {"utilization": 1, "resets_at": null},
            "model_scoped": [{"display_name": "Fable", "utilization": 3, "resets_at": null}]});
        says["event"] = json!({"status": "allowed", "unifiedWindows": {
            "five_hour": {"utilization": 0.25, "resetsAt": 1_797_925_800}}});
        let claude = stand_in(&scratch, &says);
        status(&scratch, &server, &claude, REFRESH).await;
        let mut cielr = Cielr::start(&scratch, &server, &claude, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        for id in [1, 2] {
            let lines = cielr.turn(id, &session, "Hello.").await;
            let mut updates = lines.iter().map(|line| &line["params"]["update"]);
            let usage = updates.find(|update| update["sessionUpdate"] == "usage_update");
            assert_eq!(usage.unwrap()["size"], 123_456);
        }
        cielr.acp.end().await;
        let window = async || {
            let doc = status(&scratch, &server, &claude, &[]).await;
            doc["models"][0]["contextWindow"].clone()
        };
        assert_eq!(window().await, 123_456);
        let doc = status(&scratch, &server, &claude, &[]).await;
        let used = |index: usize| &doc["usageLimits"]["windows"][index];
        assert_eq!(used(0)["usedPercent"], 25.0);
        assert_eq!(used(0)["resetsAt"], "2026-12-22T07:50:00Z");
        assert_eq!(used(1)["id"], "seven_day_fable");
        status(&scratch, &server, &claude, REFRESH).await;
        assert_eq!(window().await, 123_456, "a refresh keeps it");
        fs::remove_file(scratch.home().join("status/claude.json")).unwrap();

        // Without a cache, the thread's Claude Code gives the models.
        let mut cielr = Cielr::start(&scratch, &server, &claude, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        cielr.acp.end().await;
        let doc = status(&scratch, &server, &claude, &[]).await;
        assert_eq!(
            (&doc["state"], &doc["models"][0]["id"]),
            (&json!("ready"), &json!("claude-opus-7"))
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn login_and_sign_out_run_claude_codes_own_and_refresh_the_status() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let mut says = says("2.1.322");
        says["about"]["account"] = json!({"apiProvider": "firstParty"});
        let claude = stand_in(&scratch, &says);
        let login = ended(start(&scratch, &server, &claude, &["login", "claude"], "").await).await;
        assert_eq!(login.code, 0, "{}", login.stderr);
        assert_eq!(
            login.stdout,
            "claude auth login\ncielr's Claude route is ready (Claude Max).\n"
        );
        let doc = status(&scratch, &server, &claude, &[]).await;
        assert_eq!(doc["state"], "ready");
        let args = ["logout", "claude"];
        let out = ended(start(&scratch, &server, &claude, &args, "").await).await;
        assert_eq!(
            (out.code, out.stdout.as_str()),
            (0, "claude auth logout\n"),
            "{}",
            out.stderr
        );
        let doc = status(&scratch, &server, &claude, &[]).await;
        assert_eq!(doc["state"], "signed_out");
    });
}

// ---------------------------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------------------------

const MODEL: &[&str] = &["--route", "claude", "--model", "claude-haiku-5-5"];

fn tools(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().into_iter().flatten();
    tools.map(|tool| tool["name"].as_str().unwrap()).collect()
}

#[test]
fn print_gives_only_the_answer_and_leaves_nothing_behind() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        sign_in(&scratch);
        scratch.write("work/AGENTS.md", "Answer in Dutch.");
        scratch.write("work/notes.txt", "teal");
        let read = call(&[("toolu_1", "read", json!({"path": "notes.txt"}))]);
        let server = FakeServer::start(vec![say("A title"), read, say("Teal.")]).await;
        let print = [&["run", "--print"], MODEL].concat();
        let ran = ended(start(&scratch, &server, &binary, &print, "Name it.").await).await;
        assert_eq!(
            (ran.code, ran.stdout.as_str()),
            (0, "A title"),
            "{}",
            ran.stderr
        );
        let first = &requests(&server)[0];
        assert_eq!(first["model"], "claude-haiku-5-5");
        assert_eq!(tools(first), Vec::<&str>::new());
        assert!(!first["system"].to_string().contains("Dutch"));

        let args = [&print[..], &["--read-only", "--effort", "low"]].concat();
        let ran = ended(start(&scratch, &server, &binary, &args, "Which color?").await).await;
        assert_eq!(
            (ran.code, ran.stdout.as_str()),
            (0, "Teal."),
            "{}",
            ran.stderr
        );
        let requests = requests(&server);
        let mut offered = tools(&requests[1]);
        offered.sort();
        let expected = ["find", "grep", "ls", "read"].map(|tool| format!("mcp__cielr__{tool}"));
        assert_eq!(offered, expected);
        assert_eq!(requests[1]["output_config"]["effort"], "low");
        assert!(requests[1]["system"].to_string().contains("Dutch"));

        assert!(!scratch.home().join("sessions").exists());
        assert!(!scratch.home().join("status/claude.json").exists());
        assert_eq!(
            fs::read_dir(scratch.home().join("print")).unwrap().count(),
            0
        );
        let written = std::process::Command::new("grep")
            .args(["-rl", "Name it."])
            .arg(scratch.dir.join("claude"))
            .output();
        assert_eq!(String::from_utf8_lossy(&written.unwrap().stdout), "");
    });
}

#[test]
fn a_run_can_be_resumed_and_keeps_its_tools() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        sign_in(&scratch);
        let server = FakeServer::start(vec![say("Noted."), say("Teal.")]).await;
        let args = [&["run"], MODEL, &["--read-only"]].concat();
        let first = ended(start(&scratch, &server, &binary, &args, "Remember teal.").await).await;
        assert_eq!(first.code, 0, "{}", first.stderr);
        let lines: Vec<&str> = first.stdout.lines().collect();
        assert_eq!(lines.last(), Some(&"end end_turn"));
        assert!(lines.contains(&"text Noted."), "{lines:?}");
        let id = lines[0].strip_prefix("session ").unwrap();
        let args = [&["run"], MODEL, &["--resume", id]].concat();
        let second = ended(start(&scratch, &server, &binary, &args, "Which?").await).await;
        assert!(second.stdout.contains("text Teal."), "{}", second.stderr);
        let requests = requests(&server);
        assert_eq!(count(&requests[1], "Remember teal."), 1);
        assert_eq!(tools(&requests[1]), tools(&requests[0]));
    });
}

#[test]
fn a_run_that_fails_or_is_stopped_exits_as_on_the_other_routes() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let print = [&["run", "--print"], MODEL].concat();
        let replies = vec![
            refuse(529, "overloaded_error", "Overloaded", &[]),
            Reply::Hang,
        ];
        let server = FakeServer::start(replies).await;
        let out = ended(start(&scratch, &server, &binary, &print, "Hi.").await).await;
        assert_eq!((out.code, out.stdout.as_str()), (3, ""));
        assert!(out.stderr.contains("login claude"), "{}", out.stderr);
        assert_eq!(out.stderr.lines().count(), 1);

        sign_in(&scratch);
        let failed = ended(start(&scratch, &server, &binary, &print, "Hi.").await).await;
        assert_eq!((failed.code, failed.stdout.as_str()), (1, ""));

        #[cfg(unix)]
        {
            let before = requests(&server).len();
            let child = start(&scratch, &server, &binary, &print, "Hi.").await;
            wait_for_requests(&server, before + 1).await;
            processes::terminate(child.id().unwrap());
            let stopped = ended(child).await;
            assert_eq!((stopped.code, stopped.stdout.as_str()), (1, ""));
            assert!(
                stopped.stderr.contains("stopped by a signal"),
                "{}",
                stopped.stderr
            );
        }
        assert_eq!(
            fs::read_dir(scratch.home().join("print")).unwrap().count(),
            0
        );
    });
}

/// The note leaves the state as it was, so it stands for no refresh.
#[cfg(unix)]
#[test]
fn a_refresh_that_waited_for_a_threads_note_still_asks_claude_code() {
    use crate::status::{self as cache, ClaudeEnv, Route, Sources};
    let scratch = Scratch::new();
    let claude = stand_in(&scratch, &says("2.1.322"));
    let (home, env) = (
        scratch.home(),
        ClaudeEnv {
            claude_path: Some(claude.to_string_lossy().into_owned()),
            config_dir: None,
        },
    );
    let refresh = {
        let (home, env) = (home.clone(), env.clone());
        move || cache::refresh(&home, Route::Claude, &env, &Sources::default()).unwrap()
    };
    assert_eq!(refresh().state, cache::State::Ready);
    // The user signs out.
    let mut out = says("2.1.322");
    out["about"]["account"] = json!({"apiProvider": "firstParty"});
    stand_in(&scratch, &out);
    // A refresh that starts in the millisecond the last one ended would reuse it.
    std::thread::sleep(Duration::from_millis(2));
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(home.join("status/claude.lock"))
        .unwrap();
    lock.lock().unwrap();
    let waiting = std::thread::spawn(refresh);
    std::thread::sleep(Duration::from_millis(150));
    drop(lock);
    cache::claude::turn_ended(&home, &env, "claude-opus-7", Some(1), None);
    assert_eq!(waiting.join().unwrap().state, cache::State::SignedOut);
}

#[cfg(unix)]
#[test]
fn one_odd_field_of_the_usage_does_not_lose_the_rest() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let mut says = says("2.1.322");
        says["about"]["account"]["email"] = json!("someone@example.com");
        let mut wrong = Vec::new();
        for scoped in [
            json!(null),
            json!([{"display_name": null, "utilization": 3}]),
        ] {
            says["limits"] = json!({"five_hour": {"utilization": 41, "resets_at": null}, "model_scoped": scoped});
            let claude = stand_in(&scratch, &says);
            let doc = status(&scratch, &server, &claude, REFRESH).await;
            assert!(!doc.to_string().contains("someone@"));
            assert!(
                !fs::read_to_string(scratch.home().join("status/claude.json"))
                    .unwrap()
                    .contains("someone@")
            );
            let windows = doc["usageLimits"]["windows"].as_array().map_or(0, Vec::len);
            if windows != 1 {
                wrong.push((says["limits"].clone(), windows));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// An old one may not know `claude auth`.
#[cfg(unix)]
#[test]
fn login_refuses_a_claude_code_that_is_too_old_before_it_runs_it() {
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let claude = stand_in(&scratch, &says("2.1.30"));
        let ran = ended(start(&scratch, &server, &claude, &["login", "claude"], "").await).await;
        assert!(
            !ran.stdout.contains("claude auth login"),
            "it ran `claude auth login`"
        );
    });
}

/// The stream breaks in the middle of the text, and Claude Code asks again.
#[test]
fn print_gives_an_answer_once_when_its_stream_broke() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        sign_in(&scratch);
        let Reply::Sse(mut parts) = say("Fix the") else {
            unreachable!()
        };
        let Part::Bytes(first) = parts.remove(0) else {
            unreachable!()
        };
        // Up to the delta, without the block's stop.
        let text = String::from_utf8(first).unwrap();
        let at = text.find("event: content_block_stop").unwrap();
        let broken = Reply::Sse(vec![
            Part::Bytes(text.as_bytes()[..at].to_vec()),
            Part::Delay(Duration::from_millis(200)),
            Part::Cut,
        ]);
        let whole = json!({"id": message_id(), "type": "message", "role": "assistant",
            "model": "claude-haiku-5-5", "content": [{"type": "text", "text": "Fix the build"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 20, "output_tokens": 3}});
        let again = (0..4).map(|_| Reply::status(200, &[], &whole.to_string()));
        let server = FakeServer::start([broken].into_iter().chain(again).collect()).await;
        let ran = ended(
            start(
                &scratch,
                &server,
                &binary,
                &[&["run", "--print"], MODEL].concat(),
                "Title?",
            )
            .await,
        )
        .await;
        assert_eq!((ran.code, ran.stdout.as_str()), (0, "Fix the build"));
    });
}

#[test]
fn print_gives_the_whole_of_an_answer_that_hit_its_output_limit() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        sign_in(&scratch);
        let cut = |text: &str| {
            answer(
                &[json!({"type": "text", "text": text})],
                "max_tokens",
                Duration::ZERO,
            )
        };
        let server = FakeServer::start(vec![
            cut("FIRST "),
            cut("SECOND "),
            say("THIRD"),
            say("FOURTH"),
        ])
        .await;
        let ran = ended(
            start(
                &scratch,
                &server,
                &binary,
                &[&["run", "--print"], MODEL].concat(),
                "Describe.",
            )
            .await,
        )
        .await;
        assert_eq!((ran.code, ran.stdout.as_str()), (0, "FIRST SECOND THIRD"));
    });
}
