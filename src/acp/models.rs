//! The route's models, as the `model` and `reasoningEffort` options offer them. They come from
//! the route's status cache, which `cielr status --refresh` and `cielr login` write. An activation
//! reads the file. On a native route `fetch` asks the provider when the file has no models, or old
//! ones.

use std::path::Path;

use crate::acp::ErrorClass;
use crate::auth::route::SignIn;
use crate::engine::{Failure, claude_code};
use crate::identity::NAME;
use crate::model::catalog::ModelInfo;
use crate::status::{self, ClaudeEnv, Route, Sources, State};

/// The route's models, in the route's order. Without a usable cache, route `claude` has a
/// built-in list and the others none.
#[derive(Clone, Debug, Default)]
pub struct Models(pub Vec<ModelInfo>);

impl Models {
    /// Reads the cache of `route` in cielR's folder `home`, and says whether `fetch` is due. Reads
    /// a file and blocks.
    pub fn read(home: &Path, route: Route) -> (Models, bool) {
        let claude = ClaudeEnv::from_process();
        if route == Route::Claude {
            let cache = status::read(home, route, &claude);
            let models = cache.map_or_else(claude_code::models::known, |cache| cache.models);
            return (Models(models), false);
        }
        match status::read_any_version(home, route, &claude) {
            Some(cache) => {
                let due = cache.models.is_empty() || cache.is_old();
                (Models(cache.models), due)
            }
            None => (Models::default(), true),
        }
    }

    /// The models of the native `route` as its provider lists them now, which the cache then holds.
    /// Fails with class `auth` when the route is signed out, and on route `claude`, whose refresh would
    /// start Claude Code.
    pub async fn fetch(
        home: &Path,
        route: Route,
        sources: &Sources,
        sign_in: Option<&SignIn>,
    ) -> Result<Models, Failure> {
        if route == Route::Claude {
            return Err(Failure::internal(format!(
                "cielR knows no models of route claude yet; run `{NAME} status --json --route claude --refresh`."
            )));
        }
        let chatgpt = match sign_in {
            Some(SignIn::ChatGpt(chatgpt)) => Some(chatgpt),
            _ => None,
        };
        let (state, message) = match status::refresh_serving(home, route, sources, chatgpt).await {
            Ok(cache) if !cache.models.is_empty() => return Ok(Models(cache.models)),
            Ok(cache) => (cache.state, cache.detail),
            Err(message) => {
                let cache = status::read_any_version(home, route, &ClaudeEnv::default());
                match cache.filter(|cache| cache.state == State::SignedOut) {
                    Some(cache) => (cache.state, cache.detail),
                    None => (State::Uninitialized, message),
                }
            }
        };
        Err(match state {
            State::SignedOut => Failure {
                class: ErrorClass::Auth,
                ..Failure::internal(message)
            },
            _ => Failure::internal(format!(
                "cielR knows no models of route {}: {message}",
                route.id()
            )),
        })
    }

    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.0.iter().find(|model| model.id == id)
    }

    /// The model a new thread starts on: the one marked default, else the first.
    pub fn default_model(&self) -> Option<&ModelInfo> {
        self.0.iter().find(|model| model.default).or(self.0.first())
    }

    /// A turn on model `id` showed its context window.
    pub fn learn_window(&mut self, id: &str, tokens: u64) {
        if let Some(model) = self.0.iter_mut().find(|model| model.id == id) {
            model.context_window = Some(tokens);
        }
    }

    /// Makes sure `id` is offered, for a thread whose model the list does not hold, such as one
    /// made before the list changed.
    pub fn include(&mut self, id: &str) {
        if !id.is_empty() && self.get(id).is_none() {
            self.0.push(ModelInfo::unlisted(id));
        }
    }
}

/// The thinking levels `model` offers, empty for a model without levels.
pub fn efforts(model: &ModelInfo) -> &[String] {
    model.efforts.as_deref().unwrap_or_default()
}

/// The thinking level a thread that had `effort` goes on with on `model`: the same one while the
/// model offers it. For `max` its highest level, for any other the one a thread starts with.
pub fn kept_effort<'m>(model: &'m ModelInfo, effort: &'m str) -> Option<&'m str> {
    match efforts(model) {
        offered if offered.iter().any(|offered| offered == effort) => Some(effort),
        offered if effort == "max" => offered.last().map(String::as_str),
        _ => first_effort(model),
    }
}

/// The thinking level a thread starts with on `model`: its default, else its first.
pub fn first_effort(model: &ModelInfo) -> Option<&str> {
    (model.default_effort.as_deref()).or(efforts(model).first().map(String::as_str))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::{Value, json};

    use super::*;
    use crate::model::testkit::{FakeServer, run};
    use crate::status::tests::{
        PLAN_USE, listed, models_answer, offline_sources, sign_in, sources,
    };
    use crate::tools::test_support::Scratch;

    #[test]
    fn route_claude_starts_no_claude_code_for_a_list_of_models() {
        let scratch = Scratch::new();
        let home = scratch.path("home");
        run(Duration::from_secs(10), async {
            let sources = offline_sources();
            let failure = Models::fetch(&home, Route::Claude, &sources, None).await;
            let message = failure.unwrap_err().message;
            assert!(message.contains("--route claude --refresh"), "{message}");
        });
        assert!(!home.join("status").exists());
    }

    #[test]
    fn a_route_without_models_gets_them_from_its_provider() {
        let scratch = Scratch::new();
        let home = scratch.path("home");
        let read = || {
            let (models, due) = Models::read(&home, Route::ChatGpt);
            let ids: Vec<_> = models.0.into_iter().map(|model| model.id).collect();
            (ids, due)
        };
        let fetch = async |sources| Models::fetch(&home, Route::ChatGpt, &sources, None).await;
        run(Duration::from_secs(10), async {
            assert_eq!(read(), (Vec::new(), true));
            let signed_out = fetch(offline_sources()).await.unwrap_err();
            assert_eq!(signed_out.class, ErrorClass::Auth);
            assert!(
                signed_out.message.contains("cielr login chatgpt"),
                "{}",
                signed_out.message
            );

            sign_in(&home, PLAN_USE);
            let server = FakeServer::start(vec![models_answer(vec![listed("gpt-6-luna")])]).await;
            fetch(sources(&server)).await.unwrap();
            assert_eq!(read(), (vec!["gpt-6-luna".to_owned()], false));
        });

        let path = home.join("status/chatgpt.json");
        let fresh: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let hours_ago = |hours: u64| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            json!((now - Duration::from_secs(hours * 60 * 60)).as_millis() as u64)
        };
        for (field, value, due) in [
            ("version", json!("0.0.0"), true),
            ("builtAtMs", hours_ago(23), false),
            ("builtAtMs", hours_ago(25), true),
        ] {
            let mut cache = fresh.clone();
            cache[field] = value;
            std::fs::write(&path, cache.to_string()).unwrap();
            assert_eq!(read(), (vec!["gpt-6-luna".to_owned()], due), "{field}");
        }
    }
}
