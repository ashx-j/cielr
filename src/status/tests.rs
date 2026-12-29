//! `cielr status` against `model::testkit`'s fake server, each test with its own cielR home.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use super::{ClaudeEnv, Route, Sources, document, refresh};
use crate::auth::chatgpt::Endpoints;
use crate::auth::store::{AuthFile, ChatGptRoute, Registration, Secret, Store, Tokens};
use crate::auth::testkit::FakeOAuth;
use crate::identity::terminal_command;
use crate::limits;
use crate::model::testkit::{FakeServer, Part, Reply, run};
use crate::tools::test_support::Scratch;

const LIMIT: Duration = Duration::from_secs(10);

/// A `/v1/models` row of the plan route that is listed.
pub(crate) fn listed(slug: &str) -> Value {
    json!({"slug": slug, "display_name": format!("Name of {slug}"), "visibility": "list"})
}

pub(crate) fn models_answer(rows: Vec<Value>) -> Reply {
    Reply::status(200, &[], &json!({ "models": rows }).to_string())
}

/// Sources that reach no server: a request to one fails at once.
pub(crate) fn offline_sources() -> Sources {
    let closed = "http://127.0.0.1:0/".to_owned();
    Sources {
        chatgpt_models: closed.clone(),
        openai_models: closed.clone(),
        anthropic_models: closed.clone(),
        oauth: Endpoints {
            authorize: closed.clone(),
            token: closed.clone(),
            discovery: closed,
        },
        oauth_timeout: limits::OAUTH_REQUEST_TIMEOUT,
    }
}

/// Sources that read the model list from `server` and reach no sign-in server.
pub(crate) fn sources(server: &FakeServer) -> Sources {
    Sources {
        chatgpt_models: server.url().replace("/v1/responses", "/v1/models"),
        ..offline_sources()
    }
}

/// Saves registration 1 as current, signed in with `scopes` and the token `token-1`.
pub(crate) fn sign_in(home: &Path, scopes: &[&str]) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let registration = Registration {
        id: 1,
        client_id: "oaiapp_1".to_owned(),
        subject: "user1".to_owned(),
        email: Some("user1@test".to_owned()),
        id_token: None,
        tokens: Some(Tokens {
            access_token: Secret::new("token-1"),
            refresh_token: None,
            expires_at: now + 24 * 60 * 60,
            earliest_refresh_at: None,
        }),
        scopes: scopes.iter().map(|&scope| scope.to_owned()).collect(),
    };
    let file = AuthFile {
        chatgpt: Some(ChatGptRoute {
            host_id: "urn:uuid:00000000-0000-4000-8000-000000000000".to_owned(),
            current: Some(1),
            registrations: vec![registration],
        }),
        ..AuthFile::default()
    };
    Store::new(home).lock().unwrap().write(&file).unwrap();
}

pub(crate) const PLAN_USE: &[&str] = &["openid", "chatgpt.tokens.use.direct"];

/// Refreshes `route` off the test's runtime, which keeps serving the fake server meanwhile.
async fn refresh_route(home: &Path, route: Route, claude: ClaudeEnv, sources: Sources) -> Value {
    let home = home.to_owned();
    let cache = tokio::task::spawn_blocking(move || refresh(&home, route, &claude, &sources))
        .await
        .unwrap()
        .expect("the refresh works");
    serde_json::from_str(&super::render(route, Some(&cache))).unwrap()
}

/// The document `cielr status --json` prints now.
fn status(home: &Path, route: Route, claude: &ClaudeEnv) -> Value {
    serde_json::from_str(&document(home, route, claude)).unwrap()
}

#[test]
fn no_cache_is_uninitialized_within_50_ms_and_starts_nothing() {
    // A route with no builder yet is `unavailable` without a cache, so Ciel never refreshes it.
    let scratch = Scratch::new();
    let home = scratch.path("home");
    // A `claude` that leaves a mark when anything starts it.
    let marker = scratch.path("claude-started");
    let claude_path = scratch.path("claude");
    std::fs::write(
        &claude_path,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let claude = ClaudeEnv {
        claude_path: Some(claude_path.display().to_string()),
        config_dir: None,
    };
    for route in Route::ALL {
        let started = Instant::now();
        let text = document(&home, route, &claude);
        let took = started.elapsed();
        assert!(took < Duration::from_millis(50), "{route:?} took {took:?}");
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["state"], "uninitialized", "{route:?}");
        assert!(
            doc["detail"].as_str().unwrap().contains("--refresh"),
            "{doc}"
        );
        assert_eq!(doc["models"], json!([]), "{route:?}");
        assert!(doc.get("checkedAt").is_none(), "{route:?}");
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "status started claude");
    assert!(!home.exists(), "status wrote to the cielR home");
}

#[test]
fn a_refresh_builds_a_ready_document() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let server = FakeServer::start(vec![models_answer(vec![listed("gpt-6-astra")])]).await;
        let refreshed = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;

        let seen = server.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/models");
        assert_eq!(seen[0].header("authorization"), Some("Bearer token-1"));

        let doc = status(&home, Route::ChatGpt, &ClaudeEnv::default());
        assert_eq!(doc, refreshed, "status prints the refreshed cache");
        assert_eq!(doc["name"], "cielr");
        assert_eq!(doc["version"], crate::identity::VERSION);
        assert_eq!(doc["wireVersion"], 1);
        assert_eq!(doc["route"], "chatgpt");
        assert_eq!(doc["label"], "ChatGPT subscription");
        assert_eq!(doc["state"], "ready");
        assert_eq!(doc["detail"], "");
        assert!(doc["checkedAt"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            doc["models"],
            json!([{
                "id": "gpt-6-astra",
                "label": "Name of gpt-6-astra",
                "default": true,
                "contextWindow": 272000,
                "efforts": ["low", "medium", "high", "xhigh", "max"],
                "images": true
            }])
        );
        assert_eq!(doc["usageLimits"]["windows"], json!([]));
        assert_eq!(
            doc["usageLimits"]["externalUsage"],
            json!({"label": "Manage usage", "url": "https://chatgpt.com/settings/usage"})
        );
        // The usage reading is taken before the model list, so it can be older.
        let usage_checked = doc["usageLimits"]["checkedAt"].as_str().unwrap();
        assert!(usage_checked <= doc["checkedAt"].as_str().unwrap(), "{doc}");

        // What the engine looks up.
        let cache = super::read(&home, Route::ChatGpt, &ClaudeEnv::default()).unwrap();
        let model = cache.model("gpt-6-astra").unwrap();
        assert_eq!(model.context_window, Some(272_000));
        assert!(cache.model("gpt-5.5").is_none());
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cache = home.join("status").join("chatgpt.json");
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(!home.join("status").join("chatgpt.json.tmp").exists());
}

#[test]
fn only_listed_models_are_kept_in_the_servers_order() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let rows = vec![
            json!({"slug": "gpt-hidden", "visibility": "hide"}),
            listed("gpt-6-luna"),
            json!({"slug": "gpt-no-visibility"}),
            listed("gpt-5.5"),
            listed("gpt-6-luna"),
        ];
        let server = FakeServer::start(vec![models_answer(rows)]).await;
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        let ids: Vec<&str> = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["gpt-6-luna", "gpt-5.5"]);
        let defaults: Vec<bool> = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["default"].as_bool().unwrap())
            .collect();
        assert_eq!(defaults, [true, false]);
    });
}

#[test]
fn the_table_fills_what_a_row_lacks_and_an_unknown_model_leaves_it_out() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let rows = vec![
            listed("gpt-6-luna"),
            json!({
                "slug": "gpt-6-astra",
                "display_name": "Astra",
                "visibility": "list",
                "context_window": 400000,
                "input_modalities": ["text"],
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                "default_reasoning_level": "high"
            }),
            json!({"slug": "gpt-unknown", "visibility": "list"}),
        ];
        let server = FakeServer::start(vec![models_answer(rows)]).await;
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        let models = &doc["models"];
        assert_eq!(models[0]["contextWindow"], 272000);
        assert_eq!(
            models[0]["efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(models[0]["images"], true);
        assert_eq!(
            models[1],
            json!({
                "id": "gpt-6-astra",
                "label": "Astra",
                "default": false,
                "contextWindow": 400000,
                "efforts": ["low", "high"],
                "defaultEffort": "high",
                "images": false
            }),
            "the row's own fields win over the table"
        );
        assert_eq!(
            models[2],
            json!({"id": "gpt-unknown", "label": "gpt-unknown", "default": false})
        );
    });
}

#[test]
fn signed_out_keeps_the_last_good_models() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    run(LIMIT, async {
        let server = FakeServer::start(vec![models_answer(vec![listed("gpt-6-luna")])]).await;
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        assert_eq!(doc["state"], "signed_out");
        let detail = doc["detail"].as_str().unwrap();
        assert!(
            detail.contains(&terminal_command("login chatgpt")),
            "{detail}"
        );
        assert_eq!(doc["models"], json!([]));

        sign_in(&home, PLAN_USE);
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        assert_eq!(doc["state"], "ready");

        // The account signs out: its tokens are gone.
        let store = Store::new(&home);
        let mut file = store.read().unwrap();
        file.chatgpt.as_mut().unwrap().registrations[0].tokens = None;
        store.lock().unwrap().write(&file).unwrap();
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        assert_eq!(doc["state"], "signed_out");
        assert!(
            doc["detail"].as_str().unwrap().contains("user1@test"),
            "{doc}"
        );
        assert_eq!(doc["models"][0]["id"], "gpt-6-luna");
        assert_eq!(
            server.seen().len(),
            1,
            "a signed-out route asks for nothing"
        );
    });
}

#[test]
fn plan_use_off_is_unavailable() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, &["openid"]);
    run(LIMIT, async {
        let server = FakeServer::start(vec![models_answer(vec![listed("gpt-6-luna")])]).await;
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        assert_eq!(doc["state"], "unavailable");
        let detail = doc["detail"].as_str().unwrap();
        assert!(detail.contains("plan use is off"), "{detail}");
        assert!(
            detail.contains(&terminal_command("login chatgpt")),
            "{detail}"
        );
        assert!(server.seen().is_empty());
    });
}

#[test]
fn an_account_the_route_does_not_serve_is_unavailable() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let refused =
            r#"{"error":{"code":"subscription_sharing_user_not_eligible","message":"no"}}"#;
        let server = FakeServer::start(vec![Reply::status(403, &[], refused)]).await;
        let doc = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;
        assert_eq!(doc["state"], "unavailable");
        let detail = doc["detail"].as_str().unwrap();
        assert!(detail.contains("user1@test"), "{detail}");
        assert!(
            detail.contains("subscription_sharing_user_not_eligible"),
            "{detail}"
        );
    });
}

#[test]
fn two_refreshes_at_once_make_one_request() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        // The second refresh starts once the first has sent its request, so it holds the lock.
        let body = json!({ "models": [listed("gpt-6-luna")] }).to_string();
        let slow = Reply::Sse(vec![
            Part::Delay(Duration::from_millis(500)),
            Part::Bytes(body.into_bytes()),
        ]);
        let server = FakeServer::start(vec![slow, models_answer(vec![listed("gpt-5.5")])]).await;
        let later = async {
            while server.seen().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            refresh_route(
                &home,
                Route::ChatGpt,
                ClaudeEnv::default(),
                sources(&server),
            )
            .await
        };
        let (first, second) = tokio::join!(
            refresh_route(
                &home,
                Route::ChatGpt,
                ClaudeEnv::default(),
                sources(&server)
            ),
            later,
        );
        assert_eq!(server.seen().len(), 1);
        assert_eq!(first, second);
        assert_eq!(first["models"][0]["id"], "gpt-6-luna");
    });
}

#[test]
fn a_refresh_after_a_sign_in_changed_never_reuses_one_that_began_before() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let body = json!({ "models": [listed("gpt-6-luna")] }).to_string();
        let slow = Reply::Sse(vec![
            Part::Delay(Duration::from_millis(500)),
            Part::Bytes(body.into_bytes()),
        ]);
        let server = FakeServer::start(vec![slow, models_answer(vec![listed("gpt-5.5")])]).await;
        let changed = async {
            while server.seen().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (home, sources) = (home.clone(), sources(&server));
            let refresh = move || {
                super::refresh_changed(&home, Route::ChatGpt, &ClaudeEnv::default(), &sources)
            };
            tokio::task::spawn_blocking(refresh).await.unwrap().unwrap()
        };
        let before = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        );
        let (_, changed) = tokio::join!(before, changed);
        assert_eq!(server.seen().len(), 2);
        assert_eq!(changed.models[0].id, "gpt-5.5");
    });
}

#[test]
fn a_cache_built_with_other_claude_settings_counts_as_none() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    let built_with = ClaudeEnv {
        claude_path: Some("/opt/claude".to_owned()),
        config_dir: Some("/tmp/claude-config".to_owned()),
    };
    for route in [Route::Claude, Route::OpenAi] {
        std::fs::create_dir_all(home.join("status")).unwrap();
        let cache = cache_of(route, &built_with);
        super::write(&home, route, &cache).unwrap();
    }

    let found = |route, claude: &ClaudeEnv| super::read(&home, route, claude).is_some();
    assert!(found(Route::Claude, &built_with));
    let other_path = ClaudeEnv {
        claude_path: Some("/usr/bin/claude".to_owned()),
        ..built_with.clone()
    };
    let other_dir = ClaudeEnv {
        config_dir: None,
        ..built_with.clone()
    };
    assert!(!found(Route::Claude, &other_path));
    assert!(!found(Route::Claude, &other_dir));
    // Only the Claude route reads the 2 settings.
    assert!(found(Route::OpenAi, &ClaudeEnv::default()));

    // An empty value counts as unset.
    let empty = ClaudeEnv::from_lookup(|_| Some(Default::default()));
    assert_eq!(empty, ClaudeEnv::default());
    let set = ClaudeEnv::from_lookup(|name| Some(format!("value of {name}").into()));
    assert_eq!(
        set.claude_path.as_deref(),
        Some("value of CIELR_CLAUDE_PATH")
    );
    assert_eq!(
        set.config_dir.as_deref(),
        Some("value of CIELR_CLAUDE_CONFIG_DIR")
    );
}

/// A `ready` cache of `route` with one model, as this cielR version builds it.
fn cache_of(route: Route, claude: &ClaudeEnv) -> super::Cache {
    super::Cache {
        format: super::FORMAT,
        version: crate::identity::VERSION.to_owned(),
        route: route.id().to_owned(),
        claude: claude.clone(),
        built_at_ms: 0,
        state: super::State::Ready,
        detail: String::new(),
        plan: None,
        claude_version: None,
        checked_at: "2026-12-01T12:00:00Z".to_owned(),
        models: Vec::new(),
        usage_limits: None,
    }
}

#[test]
fn a_cache_another_version_format_or_route_built_is_uninitialized() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    let path = home.join("status").join("chatgpt.json");
    std::fs::create_dir_all(home.join("status")).unwrap();
    let good = cache_of(Route::ChatGpt, &ClaudeEnv::default());
    super::write(&home, Route::ChatGpt, &good).unwrap();
    let state = || status(&home, Route::ChatGpt, &ClaudeEnv::default())["state"].clone();
    assert_eq!(state(), "ready");

    for (field, other) in [
        ("version", json!("0.0.0")),
        ("format", json!(2)),
        ("route", json!("openai")),
    ] {
        let mut cache = serde_json::to_value(&good).unwrap();
        cache[field] = other;
        std::fs::write(&path, cache.to_string()).unwrap();
        assert_eq!(state(), "uninitialized", "{field}");
    }
}

#[test]
fn a_cache_file_past_the_size_cap_or_not_a_file_counts_as_none() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    let path = home.join("status").join("chatgpt.json");
    std::fs::create_dir_all(home.join("status")).unwrap();
    let good = cache_of(Route::ChatGpt, &ClaudeEnv::default());
    let mut text = serde_json::to_string(&good).unwrap();
    // Trailing spaces keep it valid JSON, so only the size makes it unusable.
    text.extend(std::iter::repeat_n(
        ' ',
        limits::STATUS_CACHE_MAX_BYTES as usize,
    ));
    std::fs::write(&path, &text).unwrap();
    let state = || status(&home, Route::ChatGpt, &ClaudeEnv::default())["state"].clone();
    assert_eq!(state(), "uninitialized");

    // A FIFO at the path would block a read until a writer comes.
    #[cfg(unix)]
    {
        std::fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let (send, answer) = std::sync::mpsc::channel();
        let home = home.clone();
        std::thread::spawn(move || {
            let _ = send.send(status(&home, Route::ChatGpt, &ClaudeEnv::default()));
        });
        let doc = answer
            .recv_timeout(Duration::from_secs(2))
            .expect("status returned with a FIFO at the cache path");
        assert_eq!(doc["state"], "uninitialized");
    }
}

#[test]
fn a_refresh_that_cannot_read_the_models_keeps_the_old_cache() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            models_answer(vec![listed("gpt-6-luna")]),
            Reply::status(500, &[], r#"{"error":{"message":"down"}}"#),
        ])
        .await;
        let ready = refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await;

        let failing = sources(&server);
        let home_for_refresh = home.clone();
        let failed = tokio::task::spawn_blocking(move || {
            refresh(
                &home_for_refresh,
                Route::ChatGpt,
                &ClaudeEnv::default(),
                &failing,
            )
        })
        .await
        .unwrap();
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(server.seen().len(), 2);
        let doc = status(&home, Route::ChatGpt, &ClaudeEnv::default());
        assert_eq!(doc, ready, "the old cache stays, with its models");
        assert_eq!(doc["models"][0]["id"], "gpt-6-luna");
    });
}

#[test]
fn a_refresh_ends_at_its_deadline() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    let refresh_within = |sources: Sources| {
        let home = home.clone();
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let result = super::refresh_within(
                &home,
                Route::ChatGpt,
                &ClaudeEnv::default(),
                &sources,
                Duration::from_millis(300),
                super::Cause::Asked,
            );
            (result, started.elapsed())
        })
    };
    run(LIMIT, async {
        // A server that never answers.
        let server = FakeServer::start(vec![Reply::Hang]).await;
        let (result, took) = refresh_within(sources(&server)).await.unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("did not finish within"), "{error}");
        assert!(took < Duration::from_secs(2), "{took:?}");

        // Another refresh that holds the lock past the deadline.
        let lock = std::fs::File::create(home.join("status").join("chatgpt.lock")).unwrap();
        lock.lock().unwrap();
        let (result, took) = refresh_within(offline_sources()).await.unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("did not finish within"), "{error}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    });
    assert!(!home.join("status").join("chatgpt.json").exists());
}

fn renewable_sign_in(home: &Path, expires_at: u64) {
    sign_in(home, PLAN_USE);
    let store = Store::new(home).lock().unwrap();
    let mut file = store.read().unwrap();
    let registration = &mut file.chatgpt.as_mut().unwrap().registrations[0];
    let tokens = registration.tokens.as_mut().unwrap();
    tokens.refresh_token = Some(Secret::new("refresh-0"));
    tokens.expires_at = expires_at;
    store.write(&file).unwrap();
}

#[test]
fn a_status_timeout_stops_waiting_for_the_sign_in_lock() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    renewable_sign_in(&home, 0);
    let held = Store::new(&home).lock().unwrap();
    let fake = FakeOAuth::start();
    let sources = Sources {
        oauth: fake.endpoints(),
        oauth_timeout: Duration::from_secs(2),
        ..offline_sources()
    };
    let within = Duration::from_millis(250);
    let (done, wait) = std::sync::mpsc::channel();
    let path = home.clone();
    let worker = std::thread::spawn(move || {
        let result = super::refresh_within(
            &path,
            Route::ChatGpt,
            &ClaudeEnv::default(),
            &sources,
            within,
            super::Cause::Asked,
        );
        let _ = done.send(result);
    });
    let result = wait.recv_timeout(Duration::from_secs(2));
    drop(held);
    worker.join().unwrap();
    assert!(
        result
            .unwrap()
            .unwrap_err()
            .contains("did not finish within")
    );
    assert!(fake.token_forms().is_empty());
}

#[test]
fn status_leaves_a_late_401_and_the_old_cache_alone() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    renewable_sign_in(&home, u64::MAX);
    let fake = FakeOAuth::start();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            models_answer(vec![listed("first")]),
            Reply::status(401, &[], "{}"),
        ])
        .await;
        let sources = Sources {
            oauth: fake.endpoints(),
            ..sources(&server)
        };
        let claude = ClaudeEnv::default();
        let old = refresh_route(&home, Route::ChatGpt, claude.clone(), sources.clone()).await;
        let path = home.clone();
        let error = tokio::task::spawn_blocking(move || {
            super::refresh_within(
                &path,
                Route::ChatGpt,
                &ClaudeEnv::default(),
                &sources,
                Duration::from_secs(1),
                super::Cause::Asked,
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.contains("too little time"), "{error}");
        assert_eq!(server.seen().len(), 2);
        assert!(fake.token_forms().is_empty());
        assert_eq!(status(&home, Route::ChatGpt, &claude), old);
    });
}

/// OpenAI replaced the token when it answered. The old one is spent.
#[test]
fn a_refresh_that_ends_at_its_deadline_saves_a_token_on_its_way() {
    let scratch = Scratch::new();
    let home = scratch.path("home");
    let fake = FakeOAuth::start();
    fake.set_token_delay(Duration::from_millis(800));
    renewable_sign_in(&home, 0);
    let sources = Sources {
        oauth: fake.endpoints(),
        oauth_timeout: Duration::from_secs(2),
        ..offline_sources()
    };
    let within = Duration::from_millis(400);
    let claude = ClaudeEnv::default();
    let cause = super::Cause::Asked;
    let result = super::refresh_within(&home, Route::ChatGpt, &claude, &sources, within, cause);
    assert!(result.unwrap_err().contains("did not finish within"));
    let file = Store::new(&home).read().unwrap().chatgpt.unwrap();
    let tokens = file.registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.access_token.expose(), "access-1");
}

#[test]
fn the_document_has_the_contracts_fields() {
    let contract = include_str!("../../reference/contract.md");
    let example = contract
        .split_once("Status document:\n\n```json\n")
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .map(|(example, _)| example)
        .expect("the contract has the status document's example");
    let mut expected: Value = serde_json::from_str(example).unwrap();
    // The contract's example is the Claude route, and this document is the ChatGPT route's.
    for only_claude in ["plan", "claudeVersion"] {
        let given = expected.as_object_mut().unwrap().remove(only_claude);
        assert!(given.is_some(), "{only_claude}");
    }
    expected["usageLimits"]["externalUsage"] = json!({"label": "", "url": ""});

    let scratch = Scratch::new();
    let home = scratch.path("home");
    sign_in(&home, PLAN_USE);
    let doc = run(LIMIT, async {
        let row = json!({
            "slug": "gpt-6-astra",
            "visibility": "list",
            "default_reasoning_level": "medium"
        });
        let server = FakeServer::start(vec![models_answer(vec![row])]).await;
        refresh_route(
            &home,
            Route::ChatGpt,
            ClaudeEnv::default(),
            sources(&server),
        )
        .await
    });
    assert_same_shape(&expected, &doc, "document");
}

/// Fails unless `actual` has the keys and JSON types of `expected`, objects recursively and
/// each array's first element. An empty array in either matches any array.
fn assert_same_shape(expected: &Value, actual: &Value, at: &str) {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            let keys = |map: &Map<String, Value>| map.keys().cloned().collect::<Vec<_>>();
            assert_eq!(keys(expected), keys(actual), "keys of {at}");
            for (key, value) in expected {
                assert_same_shape(value, &actual[key], &format!("{at}.{key}"));
            }
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if let (Some(expected), Some(actual)) = (expected.first(), actual.first()) {
                assert_same_shape(expected, actual, &format!("{at}[0]"));
            }
        }
        (Value::String(_), Value::String(_))
        | (Value::Number(_), Value::Number(_))
        | (Value::Bool(_), Value::Bool(_)) => {}
        _ => panic!("{at} is {actual}, where the contract has {expected}"),
    }
}
