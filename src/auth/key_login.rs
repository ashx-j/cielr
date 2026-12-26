//! `cielr login` and `cielr logout` on a key route.
//!
//! The key comes from stdin or from a prompt that does not show it, never from an argument,
//! which would stay in the shell's history.

use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use super::key::{ApiKey, KeyRoute, problem};
use super::store::{Secret, Store};
use crate::acp::ErrorClass;
use crate::limits::API_KEY_MAX_BYTES;
use crate::model::catalog;
use crate::model::responses::http_client;
use crate::status;

/// Asks for a key and saves it, unless the provider refuses it.
pub(super) fn login(route: KeyRoute, home: &Path, sources: &status::Sources) -> Result<(), String> {
    let key = read_key(route.provider()).map_err(|e| format!("reading the key failed: {e}"))?;
    println!("{}", save(route, key, home, sources)?);
    warn_of_variable(route, home);
    Ok(())
}

/// Checks `key` with a request for the model list, then saves it. Returns what to tell the user.
/// A provider that cannot be asked leaves the key unchecked, not unsaved.
pub(super) fn save(
    route: KeyRoute,
    key: Secret,
    home: &Path,
    sources: &status::Sources,
) -> Result<String, String> {
    let provider = route.provider();
    if let Some(problem) = problem(key.expose()) {
        return Err(format!("The key {problem}, so nothing was saved."));
    }
    let store = Store::new(home);
    let unsaved = ApiKey::unsaved(route, store.clone(), key.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let http = http_client().map_err(|e| e.to_string())?;
    let checked = runtime.block_on(catalog::fetch(
        &http,
        sources.key_models(route),
        &unsaved,
        route.api(),
    ));
    let doubt = match checked {
        Ok(_) => String::new(),
        Err(error) if error.class == ErrorClass::Auth => return Err(error.message),
        Err(error) => format!(" It could not be checked: {}", error.message),
    };
    ApiKey::save(route, &store, key).map_err(|e| e.to_string())?;
    Ok(format!("Saved the {provider} API key.{doubt}"))
}

/// Deletes the saved key.
pub(super) fn logout(route: KeyRoute, home: &Path) -> Result<(), String> {
    let provider = route.provider();
    match ApiKey::delete(route, &Store::new(home)).map_err(|e| e.to_string())? {
        true => println!("Deleted the saved {provider} API key."),
        false => println!("No {provider} API key is saved."),
    }
    warn_of_variable(route, home);
    Ok(())
}

fn warn_of_variable(route: KeyRoute, home: &Path) {
    if ApiKey::of_process(route, Store::new(home)).is_from_environment() {
        eprintln!(
            "{} is set here. A process that has it uses that key, not the saved one.",
            route.variable()
        );
    }
}

/// Reads a key from a prompt on a terminal, else from stdin until it closes.
fn read_key(provider: &str) -> io::Result<Secret> {
    let stdin = io::stdin();
    let mut text = String::new();
    if stdin.is_terminal() {
        eprint!("{provider} API key (not shown as you type): ");
        io::stderr().flush()?;
        let read = {
            let _hidden = HiddenInput::start()?;
            stdin.read_line(&mut text)
        };
        eprintln!();
        read?;
    } else {
        // One byte past the limit, so a longer key is refused and not cut.
        let limit = API_KEY_MAX_BYTES as u64 + 64;
        stdin.lock().take(limit).read_to_string(&mut text)?;
    }
    Ok(Secret::new(text.trim()))
}

/// Keeps the terminal from showing what is typed, until it drops.
struct HiddenInput {
    #[cfg(unix)]
    before: libc::termios,
    #[cfg(windows)]
    before: u32,
}

#[cfg(unix)]
impl HiddenInput {
    fn start() -> io::Result<HiddenInput> {
        // SAFETY: `termios` is plain data, and `tcgetattr` fills it before it is read.
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer is to a live `termios`.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut hidden = before;
        hidden.c_lflag &= !libc::ECHO;
        // SAFETY: as above.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(HiddenInput { before })
    }
}

#[cfg(unix)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: the pointer is to a live `termios` that `tcgetattr` filled.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.before) };
    }
}

#[cfg(windows)]
impl HiddenInput {
    fn start() -> io::Result<HiddenInput> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, SetConsoleMode,
        };
        let mut before = 0;
        // SAFETY: the handle is this process's stdin and the pointer is to a live `u32`.
        if unsafe { GetConsoleMode(stdin_handle(), &mut before) } == 0
            // SAFETY: as above.
            || unsafe { SetConsoleMode(stdin_handle(), before & !ENABLE_ECHO_INPUT) } == 0
        {
            // Git Bash's own window is a pipe to a Windows program, not a console.
            return Err(io::Error::other(
                "this terminal cannot hide what you type. Use PowerShell, or send the key to stdin",
            ));
        }
        Ok(HiddenInput { before })
    }
}

#[cfg(windows)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: the handle is this process's stdin.
        unsafe { windows_sys::Win32::System::Console::SetConsoleMode(stdin_handle(), self.before) };
    }
}

#[cfg(windows)]
fn stdin_handle() -> windows_sys::Win32::Foundation::HANDLE {
    use std::os::windows::io::AsRawHandle;
    io::stdin().as_raw_handle()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::auth::testkit::TempHome;
    use crate::identity::terminal_command;
    use crate::model::testkit::{FakeServer, Reply, run};
    use crate::status::{ClaudeEnv, Route, State};

    const KEY: &str = "sk-proj-secret-1";

    fn models() -> Reply {
        let rows = json!({"object": "list", "data": [{"id": "gpt-6.2-sol", "object": "model"}]});
        Reply::status(200, &[], &rows.to_string())
    }

    /// `save` off the test's runtime, which keeps serving the fake server meanwhile.
    async fn save_key(home: &TempHome, sources: &status::Sources) -> Result<String, String> {
        let (home, sources) = (home.0.clone(), sources.clone());
        let save = move || save(KeyRoute::OpenAi, Secret::new(KEY), &home, &sources);
        tokio::task::spawn_blocking(save).await.unwrap()
    }

    async fn state(home: &TempHome, sources: &status::Sources) -> (State, String) {
        let (home, sources) = (home.0.clone(), sources.clone());
        let refresh =
            move || status::refresh(&home, Route::OpenAi, &ClaudeEnv::default(), &sources);
        let cache = tokio::task::spawn_blocking(refresh).await.unwrap().unwrap();
        (cache.state, cache.detail)
    }

    #[test]
    fn a_key_is_saved_only_once_the_provider_took_it_and_a_logout_deletes_it() {
        let home = TempHome::new();
        status::tests::sign_in(&home.0, &["openid"]);
        let before = Store::new(&home.0).read().unwrap();
        run(Duration::from_secs(20), async {
            let refused = json!({"error": {"type": "invalid_request_error",
                "code": "invalid_api_key", "message": format!("Incorrect API key: {KEY}.")}});
            let server = FakeServer::start(vec![
                Reply::status(401, &[], &refused.to_string()),
                models(),
                models(),
            ])
            .await;
            let sources = status::Sources {
                openai_models: server.url(),
                ..status::tests::offline_sources()
            };
            let (signed_out, detail) = state(&home, &sources).await;
            assert_eq!(signed_out, State::SignedOut);
            assert!(
                detail.contains(&terminal_command("login openai")),
                "{detail}"
            );

            let error = save_key(&home, &sources).await.unwrap_err();
            assert!(error.contains("nothing was saved"), "{error}");
            assert!(!error.contains("sk-"), "{error}");
            assert_eq!(server.seen().len(), 1, "a refused key is not tried again");
            assert_eq!(Store::new(&home.0).read().unwrap(), before);

            save_key(&home, &sources).await.unwrap();
            assert_eq!(state(&home, &sources).await.0, State::Ready);
            let seen = server.seen();
            let bearer = format!("Bearer {KEY}");
            assert_eq!(seen[2].header("authorization"), Some(&*bearer));
            let path = home.0.join("auth.json");
            let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(file["openai"], json!({"key": KEY}));
            assert!(
                file["chatgpt"].is_object(),
                "the other route keeps its sign-in"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }

            logout(KeyRoute::OpenAi, &home.0).unwrap();
            assert_eq!(Store::new(&home.0).read().unwrap(), before);
        });
    }

    #[test]
    fn a_logout_deletes_the_key_a_crashed_save_left() {
        let home = TempHome::new();
        std::fs::create_dir_all(&home.0).unwrap();
        let temp = home.0.join("auth.json.tmp");
        std::fs::write(&temp, KEY).unwrap();
        logout(KeyRoute::OpenAi, &home.0).unwrap();
        assert!(!temp.exists());
    }
}
