//! Offline tests of the ChatGPT sign-in against `testkit::FakeOAuth`.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::chatgpt::{CallbackError, ChatGpt, SignIn};
use super::store::{AuthFile, ChatGptRoute, Registration, Secret, Store, Tokens};
use super::testkit::{FakeOAuth, TempHome};
use crate::acp::ErrorClass;
use crate::http::Url;
use crate::limits::BLOCKING_THREADS;
use crate::model::Credentials;
use crate::model::responses::http_client;
use crate::model::testkit::{join2, run};

const LIMIT: Duration = Duration::from_secs(20);
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const SIGN_IN_GONE: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn chatgpt(home: &TempHome, fake: &FakeOAuth) -> ChatGpt {
    ChatGpt::new(
        Store::new(&home.0),
        http_client().unwrap(),
        fake.endpoints(),
    )
}

fn child_sign_in() -> Option<ChatGpt> {
    let home = std::env::var_os("CIELR_TEST_AUTH_HOME")?;
    let endpoints = super::chatgpt::Endpoints {
        token: std::env::var("CIELR_TEST_TOKEN_URL").unwrap(),
        ..Default::default()
    };
    Some(ChatGpt::new(
        Store::new(std::path::Path::new(&home)),
        http_client().unwrap(),
        endpoints,
    ))
}

fn run_child(home: &TempHome, fake: &FakeOAuth) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("CIELR_TEST_AUTH_HOME", &home.0)
        .env("CIELR_TEST_TOKEN_URL", fake.endpoints().token)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn check_child(child: std::process::Child) {
    let output = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}"
    );
}

/// Registration `id` of `user<id>@test`, signed in with access token `access`.
fn registration(id: u32, access: &str, expires_at: u64) -> Registration {
    Registration {
        id,
        client_id: format!("oaiapp_{id}"),
        subject: format!("user{id}"),
        email: Some(format!("user{id}@test")),
        id_token: Some(Secret::new(format!("id-token-{id}"))),
        tokens: Some(Tokens {
            access_token: Secret::new(access),
            refresh_token: Some(Secret::new(format!("refresh-of-{access}"))),
            expires_at,
            earliest_refresh_at: None,
        }),
        scopes: SCOPES.split(' ').map(str::to_owned).collect(),
    }
}

fn seed(home: &TempHome, registrations: Vec<Registration>, current: u32) {
    let file = AuthFile {
        chatgpt: Some(ChatGptRoute {
            host_id: "urn:uuid:00000000-0000-4000-8000-000000000000".into(),
            current: Some(current),
            registrations,
        }),
        ..AuthFile::default()
    };
    Store::new(&home.0).lock().unwrap().write(&file).unwrap();
}

fn saved(home: &TempHome) -> ChatGptRoute {
    Store::new(&home.0).read().unwrap().chatgpt.unwrap()
}

fn query(url: &str) -> HashMap<String, String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// Plays the browser for `subject`: scripts the code exchange's answer with an ID token for
/// this sign-in's nonce, and returns the callback address.
fn browse(fake: &FakeOAuth, sign_in: &SignIn, subject: &str, client_id: &str) -> String {
    browse_granting(fake, sign_in, subject, client_id, SCOPES)
}

/// `browse`, with OpenAI granting `scope`.
fn browse_granting(
    fake: &FakeOAuth,
    sign_in: &SignIn,
    subject: &str,
    client_id: &str,
    scope: &str,
) -> String {
    let asked = query(sign_in.url());
    let id_token = fake.signer.sign(&json!({
        "iss": fake.issuer(), "aud": client_id, "exp": now() + 3600,
        "nonce": asked["nonce"], "sub": subject, "email": format!("{subject}@test"),
    }));
    fake.reply_token(
        "authorization_code",
        200,
        json!({
            "access_token": format!("access-of-{subject}"),
            "refresh_token": format!("refresh-of-{subject}"),
            "id_token": id_token, "expires_in": 3600, "scope": scope,
        }),
    );
    format!(
        "http://127.0.0.1:{}/auth/callback?code=code-{subject}&state={}&client_id={client_id}",
        sign_in.port(),
        asked["state"]
    )
}

/// A pipe has the length 0, as a file has on some file systems.
#[cfg(unix)]
#[test]
fn a_sign_in_file_of_an_unknown_length_is_read_to_its_end() {
    let home = TempHome::new();
    seed(&home, vec![registration(1, "access-1", 0)], 1);
    let sign_ins = saved(&home);
    let path = Store::new(&home.0).path();
    let text = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.unwrap().success());
    let writes = std::thread::spawn(move || std::fs::write(path, text));
    assert_eq!(saved(&home), sign_ins);
    writes.join().unwrap().unwrap();
}

#[test]
fn a_first_sign_in_saves_the_issued_client_and_a_renewal_hints_its_account() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, false).unwrap();
        let asked = query(sign_in.url());
        assert_eq!(asked["client_id"], "dynamic_agent_client");
        assert_eq!(asked["agent_name_hint"], "cielR");
        assert_eq!(asked["redirect_uri"], "http://127.0.0.1:1455/auth/callback");
        assert_eq!(asked["scope"], SCOPES);
        assert_eq!(asked["code_challenge_method"], "S256");
        let host_id = saved(&home).host_id;
        assert_eq!(asked["ext_agent_host_id"], host_id);

        let address = browse(&fake, &sign_in, "user1", "oaiapp_1");
        let callback = sign_in.callback(&address).unwrap();
        let granted = chatgpt.finish(&sign_in, callback).await.unwrap();
        assert!(!chatgpt.is_new_account(&sign_in, &granted).unwrap());
        let done = chatgpt.save(&sign_in, granted).unwrap();
        assert_eq!((done.id, done.renewed, done.plan_use), (1, false, true));
        let exchange = &fake.token_forms()[0];
        assert_eq!(exchange["client_id"], "oaiapp_1");
        assert_eq!(exchange["redirect_uri"], asked["redirect_uri"]);
        assert_eq!(exchange["resource"], "https://api.openai.com/v1");

        // Signing in again uses the issued id and hints the saved ID token.
        let route = saved(&home);
        let renewal = chatgpt.begin(1455, false).unwrap();
        let asked = query(renewal.url());
        assert_eq!(asked["client_id"], "oaiapp_1");
        assert_eq!(
            asked["id_token_hint"],
            route.registrations[0].id_token.as_ref().unwrap().expose()
        );
        assert!(!asked.contains_key("agent_name_hint"));
        assert_eq!(route.host_id, host_id);
    });
}

#[test]
fn two_processes_refreshing_at_once_make_one_refresh() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "old", now() + 10)], 1);
    fake.set_token_delay(Duration::from_millis(300));
    // Each thread has its own runtime and store handle, so they meet only at the file lock.
    let tokens: Vec<String> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    run(LIMIT, async {
                        chatgpt(&home, &fake).credentials(1).token().await.unwrap()
                    })
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(tokens, ["access-1", "access-1"]);
    let forms = fake.token_forms();
    assert_eq!(forms.len(), 1);
    assert_eq!(forms[0]["grant_type"], "refresh_token");
    assert_eq!(forms[0]["client_id"], "oaiapp_1");
    assert_eq!(forms[0]["refresh_token"], "refresh-of-old");
    assert_eq!(forms[0]["resource"], "https://api.openai.com/v1");
    assert!(!forms[0].contains_key("scope"));
    let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.refresh_token.unwrap().expose(), "refresh-1");
}

#[test]
fn two_401s_at_once_make_one_refresh() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    fake.set_token_delay(Duration::from_millis(200));
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let (first, second) = (chatgpt.credentials(1), chatgpt.credentials(1));
        let (a, b) = join2(first.refresh("a1"), second.refresh("a1")).await;
        assert_eq!(
            (a.unwrap(), b.unwrap()),
            ("access-1".into(), "access-1".into())
        );
    });
    assert_eq!(fake.token_forms().len(), 1);
}

#[test]
fn more_refreshes_at_once_than_blocking_threads_make_one_refresh() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    fake.hold_tokens(true);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS)
        .build()
        .unwrap();
    let tokens = runtime.block_on(async {
        let refreshes = [(); BLOCKING_THREADS + 1].map(|()| {
            let thread = chatgpt(&home, &fake).credentials(1);
            tokio::spawn(async move { thread.refresh("a1").await.unwrap() })
        });
        let all = async {
            while fake.token_forms().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let store = Store::new(&home.0);
            crate::tasks::blocking(move || store.read()).await.unwrap();
            fake.hold_tokens(false);
            let mut tokens = Vec::new();
            for refresh in refreshes {
                tokens.push(refresh.await.unwrap());
            }
            tokens
        };
        tokio::time::timeout(Duration::from_secs(5), all).await
    });
    fake.hold_tokens(false);
    // A drop would wait for a blocking thread that waits for the lock.
    runtime.shutdown_background();
    let tokens = tokens.expect("the refreshes wait for each other");
    assert!(tokens.iter().all(|token| token == "access-1"), "{tokens:?}");
    assert_eq!(fake.token_forms().len(), 1);
}

#[test]
fn a_sign_in_saved_during_a_refresh_waits_for_it_and_loses_nothing() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "old", now() + 10)], 1);
    let (sign_in, granted) = run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, true).unwrap();
        let address = browse(&fake, &sign_in, "user2", "oaiapp_2");
        let callback = sign_in.callback(&address).unwrap();
        let granted = chatgpt.finish(&sign_in, callback).await.unwrap();
        (sign_in, granted)
    });
    fake.set_token_delay(Duration::from_millis(400));
    std::thread::scope(|scope| {
        let refreshing = scope.spawn(|| {
            run(LIMIT, async {
                chatgpt(&home, &fake).credentials(1).token().await.unwrap()
            })
        });
        // The refresh holds the lock from before its request until its write, so the save
        // starts while it is held.
        while fake.token_forms().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        chatgpt(&home, &fake).save(&sign_in, granted).unwrap();
        assert_eq!(refreshing.join().unwrap(), "access-1");
    });
    let route = saved(&home);
    assert_eq!(route.current, Some(2));
    let first = route.registration(1).unwrap().tokens.clone().unwrap();
    assert_eq!(first.access_token.expose(), "access-1");
    assert_eq!(first.refresh_token.unwrap().expose(), "refresh-1");
    let second = route.registration(2).unwrap();
    assert_eq!(second.client_id, "oaiapp_2");
    assert_eq!(
        second.tokens.as_ref().unwrap().access_token.expose(),
        "access-of-user2"
    );
}

/// Asks for a token and is dropped when the refresh has reached OpenAI, as when Ciel cancels the
/// prompt. The answer comes only after that.
async fn drop_caller_during_refresh(chatgpt: &ChatGpt, fake: &FakeOAuth) {
    fake.hold_tokens(true);
    let thread = chatgpt.credentials(1);
    let asked = async {
        while fake.token_forms().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        token = thread.token() => panic!("a token before the answer: {token:?}"),
        () = asked => {}
    }
    fake.hold_tokens(false);
}

#[test]
fn a_refresh_whose_caller_is_dropped_still_saves_the_new_tokens() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "old", now() + 10)], 1);
    run(LIMIT, async {
        drop_caller_during_refresh(&chatgpt(&home, &fake), &fake).await;
        let is_old = || {
            let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
            tokens.access_token.expose() == "old"
        };
        while is_old() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.access_token.expose(), "access-1");
    assert_eq!(tokens.refresh_token.unwrap().expose(), "refresh-1");
}

#[test]
fn finish_refreshes_waits_for_a_refresh_whose_caller_is_dropped() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "old", now() + 10)], 1);
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        drop_caller_during_refresh(&chatgpt, &fake).await;
        chatgpt.finish_refreshes().await;
    });
    let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.access_token.expose(), "access-1");
}

#[test]
fn a_renewal_that_signs_in_another_subject_saves_nothing() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let before = std::fs::read(Store::new(&home.0).path()).unwrap();
    let error = run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, false).unwrap();
        let address = browse(&fake, &sign_in, "user2", "oaiapp_1");
        let callback = sign_in.callback(&address).unwrap();
        let granted = chatgpt.finish(&sign_in, callback).await.unwrap();
        chatgpt.save(&sign_in, granted).unwrap_err()
    });
    assert!(
        error.contains("user2@test") && error.contains("--add"),
        "{error}"
    );
    assert_eq!(std::fs::read(Store::new(&home.0).path()).unwrap(), before);
}

#[test]
fn registrations_match_on_the_issued_client_id_not_the_subject() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        // The same user in another workspace gets another client id: a new registration.
        let sign_in = chatgpt.begin(1455, true).unwrap();
        let address = browse(&fake, &sign_in, "user1", "oaiapp_9");
        let granted = chatgpt
            .finish(&sign_in, sign_in.callback(&address).unwrap())
            .await
            .unwrap();
        assert!(chatgpt.is_new_account(&sign_in, &granted).unwrap());
        let done = chatgpt.save(&sign_in, granted).unwrap();
        assert_eq!((done.id, done.renewed), (2, false));

        // A saved client id renews its registration.
        let sign_in = chatgpt.begin(1455, true).unwrap();
        let address = browse(&fake, &sign_in, "user1", "oaiapp_1");
        let granted = chatgpt
            .finish(&sign_in, sign_in.callback(&address).unwrap())
            .await
            .unwrap();
        assert!(!chatgpt.is_new_account(&sign_in, &granted).unwrap());
        let done = chatgpt.save(&sign_in, granted).unwrap();
        assert_eq!((done.id, done.renewed), (1, true));
    });
    let route = saved(&home);
    assert_eq!(route.current, Some(1));
    let clients: Vec<_> = route.registrations.iter().map(|r| &r.client_id).collect();
    assert_eq!(clients, ["oaiapp_1", "oaiapp_9"]);
    assert!(route.registrations.iter().all(|r| r.subject == "user1"));
}

#[test]
fn a_grant_without_plan_use_is_saved_but_cannot_send_prompts() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    let without = "openid profile email offline_access resource.invoke";
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, false).unwrap();
        let address = browse_granting(&fake, &sign_in, "user1", "oaiapp_1", without);
        let granted = chatgpt
            .finish(&sign_in, sign_in.callback(&address).unwrap())
            .await
            .unwrap();
        assert!(!chatgpt.save(&sign_in, granted).unwrap().plan_use);

        let thread = chatgpt.credentials(1);
        let error = thread.token().await.unwrap_err();
        assert_eq!(error.class, ErrorClass::Auth);
        assert!(error.message.contains("plan use"), "{}", error.message);
        let refreshed = json!({"access_token": "a2", "expires_in": 3600, "scope": without});
        fake.reply_token("refresh_token", 200, refreshed);
        let error = thread.refresh("access-of-user1").await.unwrap_err();
        assert_eq!(error.class, ErrorClass::Auth);

        // The next sign-in asks for plan use again.
        let again = chatgpt.begin(1455, false).unwrap();
        assert_eq!(query(again.url())["prompt"], "consent");
    });
}

#[test]
fn a_refresh_answer_without_a_refresh_token_keeps_the_old_one() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let answer = json!({"access_token": "a2", "expires_in": 3600, "scope": SCOPES});
    fake.reply_token("refresh_token", 200, answer);
    let token = run(LIMIT, async {
        chatgpt(&home, &fake)
            .credentials(1)
            .refresh("a1")
            .await
            .unwrap()
    });
    assert_eq!(token, "a2");
    let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.refresh_token.unwrap().expose(), "refresh-of-a1");
}

#[test]
fn a_thread_keeps_its_registration_and_fails_once_it_is_signed_out() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    let later = now() + 3000;
    seed(
        &home,
        vec![registration(1, "a1", later), registration(2, "a2", later)],
        1,
    );
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let thread = chatgpt.credentials(chatgpt.current_registration().await.unwrap());
        chatgpt.use_registration(2).unwrap();
        assert_eq!(chatgpt.current_registration().await.unwrap(), 2);
        assert_eq!(thread.token().await.unwrap(), "a1");

        chatgpt.use_registration(1).unwrap();
        let out = chatgpt.sign_out().await.unwrap();
        assert!(out.revoked);
        chatgpt.use_registration(2).unwrap();
        let error = thread.token().await.unwrap_err();
        assert_eq!(error.class, ErrorClass::Auth);
        assert!(error.message.contains("user1@test"), "{}", error.message);
        assert!(error.message.contains("cielr login chatgpt --use 1"));
    });
    let revoked = &fake.revoke_forms()[0];
    assert_eq!(revoked["token"], "refresh-of-a1");
    assert_eq!(revoked["token_type_hint"], "refresh_token");
    assert_eq!(revoked["client_id"], "oaiapp_1");
    let route = saved(&home);
    let first = route.registration(1).unwrap();
    assert!(first.tokens.is_none() && first.id_token.is_none());
    assert_eq!(first.client_id, "oaiapp_1");
    assert!(route.registration(2).unwrap().tokens.is_some());
}

#[test]
fn refresh_codes_that_end_the_sign_in_clear_only_the_tokens() {
    for code in SIGN_IN_GONE {
        let (home, fake) = (TempHome::new(), FakeOAuth::start());
        seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
        let host_id = saved(&home).host_id;
        fake.reply_token("refresh_token", 400, json!({"error": code}));
        let error = run(LIMIT, async {
            chatgpt(&home, &fake)
                .credentials(1)
                .refresh("a1")
                .await
                .unwrap_err()
        });
        assert_eq!(
            (error.class, error.retryable),
            (ErrorClass::Auth, false),
            "{code}"
        );
        assert_eq!(error.code.as_deref(), Some(code));
        assert!(error.message.contains("cielr login chatgpt"));
        let route = saved(&home);
        let kept = &route.registrations[0];
        assert!(kept.tokens.is_none(), "{code}");
        assert_eq!(kept.client_id, "oaiapp_1");
        assert!(kept.id_token.is_some());
        assert_eq!(route.host_id, host_id);
    }
}

#[test]
fn invalid_client_keeps_everything_and_names_the_provider_message() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let before = saved(&home);
    fake.reply_token(
        "refresh_token",
        401,
        json!({"error": "invalid_client", "error_description": "client is disabled"}),
    );
    let error = run(LIMIT, async {
        chatgpt(&home, &fake)
            .credentials(1)
            .refresh("a1")
            .await
            .unwrap_err()
    });
    assert_eq!(error.class, ErrorClass::Auth);
    assert!(error.message.contains("client is disabled"));
    assert_eq!(saved(&home), before);
}

#[test]
fn only_overlapping_refreshes_share_an_invalid_client_answer() {
    if let Some(client) = child_sign_in() {
        let error = run(LIMIT, async {
            client.credentials(1).refresh("a1").await.unwrap_err()
        });
        assert_eq!(error.code.as_deref(), Some("invalid_client"));
        assert!(error.message.contains("client is disabled"));
        return;
    }
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let before = saved(&home);
    fake.hold_tokens(true);
    fake.reply_token(
        "refresh_token",
        401,
        json!({"error": "invalid_client", "error_description": "client is disabled"}),
    );
    let child = run_child(&home, &fake);
    run(LIMIT, async {
        while fake.token_forms().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let client = chatgpt(&home, &fake);
        let first = client.credentials(1);
        let second = client.credentials(1);
        let ((a, b), ()) = join2(join2(first.refresh("a1"), second.refresh("a1")), async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            fake.hold_tokens(false)
        })
        .await;
        check_child(child);
        let error = a.unwrap_err();
        assert_eq!(error.code.as_deref(), Some("invalid_client"));
        assert!(error.message.contains("client is disabled"));
        assert!(!error.retryable);
        assert_eq!(b.unwrap_err(), error);
        assert_eq!(fake.token_forms().len(), 1);
        assert_eq!(saved(&home), before);
        assert_eq!(first.refresh("a1").await.unwrap(), "access-1");
        assert_eq!(fake.token_forms().len(), 2);
    });
}

#[test]
fn a_failed_refresh_request_keeps_the_sign_in_and_is_retryable() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let before = saved(&home);
    fake.reply_token("refresh_token", 503, json!({"detail": "busy"}));
    let error = run(LIMIT, async {
        chatgpt(&home, &fake)
            .credentials(1)
            .refresh("a1")
            .await
            .unwrap_err()
    });
    assert_eq!((error.class, error.retryable), (ErrorClass::Internal, true));
    assert_eq!(saved(&home), before);
}

#[test]
fn a_stored_sign_in_says_whether_it_needs_a_refresh_first() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    let fresh = registration(1, "a1", now() + 3000);
    let expiring = registration(2, "b1", now() + 30);
    let mut signed_out = registration(3, "c1", now() + 3000);
    signed_out.tokens = None;
    let mut spent = registration(4, "d1", now() + 30);
    spent.tokens.as_mut().unwrap().refresh_token = None;
    seed(&home, vec![fresh, expiring, signed_out, spent], 1);
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let can_send = |id| {
            let stored = chatgpt.credentials(id).stored()();
            stored.map(|sign_in| sign_in.fresh_token().is_some())
        };
        let known = [1, 2, 3, 4, 5].map(can_send);
        assert_eq!(known, [Some(true), Some(false), None, None, None]);
    });
    assert!(fake.token_forms().is_empty());
}

#[test]
fn a_401_before_earliest_refresh_at_is_auth_without_a_refresh() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    let mut early = registration(1, "a1", now() + 30);
    early.tokens.as_mut().unwrap().earliest_refresh_at = Some(now() + 600);
    seed(&home, vec![early], 1);
    run(LIMIT, async {
        let thread = chatgpt(&home, &fake).credentials(1);
        // Expiring within the margin, but not yet allowed to refresh: the token stays.
        assert_eq!(thread.token().await.unwrap(), "a1");
        let error = thread.refresh("a1").await.unwrap_err();
        assert_eq!(error.class, ErrorClass::Auth);
    });
    assert!(fake.token_forms().is_empty());
}

#[test]
fn invalid_grant_on_the_first_code_exchange_changes_nothing_saved() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, true).unwrap();
        let before = std::fs::read(Store::new(&home.0).path()).unwrap();
        let state = &query(sign_in.url())["state"];
        let address =
            format!("http://127.0.0.1:1455/auth/callback?code=c&state={state}&client_id=oaiapp_9");
        fake.reply_token("authorization_code", 400, json!({"error": "invalid_grant"}));
        let callback = sign_in.callback(&address).unwrap();
        let error = chatgpt.finish(&sign_in, callback).await.unwrap_err();
        assert!(error.contains("invalid_grant"), "{error}");
        assert_eq!(std::fs::read(Store::new(&home.0).path()).unwrap(), before);
    });
}

#[test]
fn a_pasted_redirect_is_checked_for_origin_path_and_state() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    run(LIMIT, async {
        let sign_in = chatgpt(&home, &fake).begin(1455, false).unwrap();
        let state = query(sign_in.url())["state"].clone();
        let tail = format!("code=c&state={state}&client_id=oaiapp_1");
        for wrong in [
            format!("https://127.0.0.1:1455/auth/callback?{tail}"),
            format!("http://localhost:1455/auth/callback?{tail}"),
            format!("http://127.0.0.1:1456/auth/callback?{tail}"),
            format!("http://127.0.0.1:1455/other?{tail}"),
            "http://127.0.0.1:1455/auth/callback?code=c&state=other&client_id=oaiapp_1".into(),
            "not an address".into(),
        ] {
            assert!(
                matches!(sign_in.callback(&wrong), Err(CallbackError::NotOurs(_))),
                "{wrong}"
            );
        }
        let without_scheme = sign_in.callback(&format!("localhost:1455/auth/callback?{tail}"));
        let why = "That is not the address of this sign-in's callback";
        assert_eq!(without_scheme.unwrap_err(), CallbackError::NotOurs(why));
        let declined =
            format!("http://127.0.0.1:1455/auth/callback?error=access_denied&state={state}");
        assert!(matches!(
            sign_in.callback(&declined),
            Err(CallbackError::Failed(_))
        ));
        let dynamic = format!("http://127.0.0.1:1455/auth/callback?code=c&state={state}");
        assert!(matches!(
            sign_in.callback(&dynamic),
            Err(CallbackError::Failed(_))
        ));
        let pasted = format!("  http://127.0.0.1:1455/auth/callback?{tail}\n");
        assert!(sign_in.callback(&pasted).is_ok());
    });
}

#[test]
fn sign_out_retries_a_failed_revocation_and_stops_at_a_refusal() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    fake.reply_revoke(503);
    fake.reply_revoke(500);
    run(LIMIT, async {
        assert!(chatgpt(&home, &fake).sign_out().await.unwrap().revoked);
    });
    assert_eq!(fake.revoke_forms().len(), 3);

    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    fake.reply_revoke(400);
    run(LIMIT, async {
        assert!(!chatgpt(&home, &fake).sign_out().await.unwrap().revoked);
    });
    assert_eq!(fake.revoke_forms().len(), 4);
    assert!(saved(&home).registrations[0].tokens.is_none());
}

#[test]
fn a_sign_in_during_sign_out_stays_signed_in() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    // The first revocation fails, so sign-out waits 1 s before it tries again.
    fake.reply_revoke(503);
    let mut fresh = registration(1, "b1", now() + 3000);
    fresh.id_token = Some(Secret::new("id-token-fresh"));
    run(LIMIT, async {
        let sign_in = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            seed(&home, vec![fresh], 1);
        };
        let chatgpt = chatgpt(&home, &fake);
        let (out, ()) = tokio::join!(chatgpt.sign_out(), sign_in);
        assert!(out.unwrap_err().contains("stays signed in"));
    });
    let tokens = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(tokens.access_token.expose(), "b1");
    assert!(
        fake.revoke_forms()
            .iter()
            .all(|form| form["token"] == "refresh-of-a1")
    );
}

#[test]
fn a_callback_must_carry_an_issued_client_id_and_a_renewal_keeps_its_own() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let address = |sign_in: &SignIn, client: &str| {
            let state = &query(sign_in.url())["state"];
            format!("http://127.0.0.1:1455/auth/callback?code=c&state={state}{client}")
        };
        let new = chatgpt.begin(1455, true).unwrap();
        let dynamic = address(&new, "&client_id=dynamic_agent_client");
        assert!(matches!(
            new.callback(&dynamic),
            Err(CallbackError::Failed(_))
        ));

        let renewal = chatgpt.begin(1455, false).unwrap();
        let changed = address(&renewal, "&client_id=oaiapp_2");
        assert!(matches!(
            renewal.callback(&changed),
            Err(CallbackError::Failed(_))
        ));
        let left_out = renewal.callback(&address(&renewal, "")).unwrap();
        assert!(format!("{left_out:?}").contains("oaiapp_1"));
    });
}

#[test]
fn a_damaged_file_is_reported_by_place_not_content() {
    let home = TempHome::new();
    std::fs::create_dir_all(&home.0).unwrap();
    let store = Store::new(&home.0);
    std::fs::write(store.path(), r#"{"chatgpt": "eyJSECRETTOKEN"}"#).unwrap();
    let error = store.read().unwrap_err().to_string();
    assert!(!error.contains("eyJSECRET"), "{error}");
    assert!(error.contains("line 1"), "{error}");
}

#[cfg(windows)]
#[test]
fn a_new_client_recovers_a_rotation_after_windows_refused_the_rename() {
    use std::os::windows::fs::OpenOptionsExt;
    if let Some(client) = child_sign_in() {
        let token = run(LIMIT, async {
            client.credentials(1).token().await.unwrap()
        });
        assert_eq!(token, "access-1");
        return;
    }
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    seed(&home, vec![registration(1, "old", 0)], 1);
    let store = Store::new(&home.0);
    let open = std::fs::File::options()
        .read(true)
        .share_mode(1)
        .open(store.path())
        .unwrap();
    let result = run(LIMIT, async {
        chatgpt(&home, &fake).credentials(1).token().await
    });
    assert_eq!(result.unwrap_err().class, ErrorClass::Internal);
    drop(open);
    let temp = home.0.join("auth.json.tmp");
    let lock = home.0.join("auth.lock");
    let staged = std::fs::read(&temp).unwrap();
    let note = std::fs::read(&lock).unwrap();
    let original = std::fs::read(store.path()).unwrap();
    fake.reply_token("refresh_token", 400, json!({"error": "invalid_grant"}));
    check_child(run_child(&home, &fake));
    assert_eq!(fake.token_forms().len(), 1);
    let pair = saved(&home).registrations[0].tokens.clone().unwrap();
    assert_eq!(pair.refresh_token.unwrap().expose(), "refresh-1");

    // Neither a complete but stale rotation nor a partial copy belongs to the current file.
    seed(&home, vec![registration(2, "other", 0)], 2);
    std::fs::write(&temp, &staged).unwrap();
    std::fs::write(&lock, &note).unwrap();
    drop(store.lock().unwrap());
    assert_eq!(saved(&home).current, Some(2));
    std::fs::write(store.path(), original).unwrap();
    std::fs::write(&temp, &staged[..staged.len() / 2]).unwrap();
    std::fs::write(&lock, note).unwrap();
    drop(store.lock().unwrap());
    assert_eq!(saved(&home).registrations[0], registration(1, "old", 0));
    assert!(!temp.exists());
}

/// Windows refuses a rename while a program has either file open without sharing its deletion.
#[cfg(windows)]
#[test]
fn a_rename_waits_until_another_program_closed_the_file() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let home = TempHome::new();
    std::fs::create_dir_all(&home.0).unwrap();
    let (from, to) = (home.0.join("from"), home.0.join("to"));
    for held in [&from, &to] {
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        let open = std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(held)
            .unwrap();
        let closes = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(open);
        });
        super::store::rename_retrying(&from, &to).unwrap();
        closes.join().unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
    }
}

#[cfg(unix)]
#[test]
fn an_existing_folder_and_a_leftover_temp_file_become_private() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new();
    let set = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    std::fs::create_dir_all(&home.0).unwrap();
    set(&home.0, 0o755);
    let temp = home.0.join("auth.json.tmp");
    std::fs::write(&temp, "left by a crash").unwrap();
    set(&temp, 0o644);
    seed(&home, vec![registration(1, "a1", now() + 3000)], 1);
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&home.0), 0o700);
    assert_eq!(mode(&home.0.join("auth.json")), 0o600);
}

#[test]
fn files_are_private_and_no_token_reaches_a_message() {
    let (home, fake) = (TempHome::new(), FakeOAuth::start());
    let mut messages = Vec::new();
    run(LIMIT, async {
        let chatgpt = chatgpt(&home, &fake);
        let sign_in = chatgpt.begin(1455, false).unwrap();
        let address = browse(&fake, &sign_in, "user1", "oaiapp_1");
        let callback = sign_in.callback(&address).unwrap();
        messages.push(format!("{callback:?}"));
        let granted = chatgpt.finish(&sign_in, callback).await.unwrap();
        messages.push(format!("{granted:?}"));
        chatgpt.save(&sign_in, granted).unwrap();
        messages.push(format!("{:?}", Store::new(&home.0).read().unwrap()));

        let thread = chatgpt.credentials(1);
        fake.reply_token(
            "refresh_token",
            400,
            json!({"error": "invalid_client", "error_description": "bad"}),
        );
        messages.push(thread.refresh("access-of-user1").await.unwrap_err().message);
        fake.reply_token("refresh_token", 400, json!({"error": "invalid_grant"}));
        messages.push(thread.refresh("access-of-user1").await.unwrap_err().message);
        messages.push(thread.token().await.unwrap_err().message);
    });
    let route = saved(&home);
    let id_token = route.registrations[0].id_token.as_ref().unwrap().expose();
    for message in &messages {
        for secret in [
            "access-of-user1",
            "refresh-of-user1",
            "code-user1",
            id_token,
        ] {
            assert!(!message.contains(secret), "{message}");
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.0), 0o700);
        assert_eq!(mode(&home.0.join("auth.json")), 0o600);
        assert_eq!(mode(&home.0.join("auth.lock")), 0o600);
    }
}
