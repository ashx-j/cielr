//! A route's model list: what `cielr status` reports in `models`, and what the engine looks a
//! model's effort levels, context window and image input up in (`status::Cache::model`).
//!
//! On the ChatGPT route, `fetch` reads `GET /v1/models` with the route's token ("Requests" in
//! `reference/native-routes.md`). Only `cielr status --refresh` and `cielr login` call it, never
//! an activation. The rows keep the server's order, only those whose `visibility` is `list`.
//! A field a row lacks comes from `KNOWN`, and a model missing there has it left out. Codex's own
//! names for levels (`LOCAL_LEVELS`) are never in a list.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::responses::classify;
use super::{Credentials, ErrorClass, ModelError};
use crate::limits;

/// The documented ChatGPT plan route's model list, read with the plan's token.
pub const CHATGPT_MODELS_URL: &str = "https://api.openai.com/v1/models";

/// One model of a route, in the status document's shape ("Commands" in
/// `reference/contract.md`). A field cielR does not know is `None` and left out of the JSON.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    /// The provider's full id: the `slug` on the ChatGPT route.
    pub id: String,
    /// What people read: the row's `display_name`, else the id.
    pub label: String,
    /// Exactly 1 model of a list has it: the first one.
    pub default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The `reasoning.effort` values the model takes, in the provider's order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<String>>,
    /// Always one of `efforts`. A provider default that is not one of them is left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Whether the model reads images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
}

/// What cielR knows of a ChatGPT model the server's row may not say.
struct Known {
    slug: &'static str,
    context_window: u64,
    efforts: &'static [&'static str],
    images: bool,
}

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Levels Codex offers under names of its own and sends as `max`. The API refuses the names.
const LOCAL_LEVELS: [&str; 2] = ["ultra", "persistent"];

/// The level to send for `level`: `max` for one of the `LOCAL_LEVELS`.
pub fn sent_level(level: &str) -> &str {
    match LOCAL_LEVELS.contains(&level) {
        true => "max",
        false => level,
    }
}

/// Whether a model that offers `efforts` takes `level`. `None` is a model cielR does not know the
/// levels of, which may take any the API has.
pub fn takes_level(efforts: Option<&[String]>, level: &str) -> bool {
    !LOCAL_LEVELS.contains(&level)
        && efforts.is_none_or(|efforts| efforts.iter().any(|effort| effort == level))
}

impl ModelInfo {
    /// The model `id` when no list holds it, with what `KNOWN` says about it.
    pub fn unlisted(id: &str) -> ModelInfo {
        let known = Known::of(id);
        ModelInfo {
            id: id.to_owned(),
            label: id.to_owned(),
            default: false,
            context_window: known.map(|known| known.context_window),
            efforts: known.map(Known::efforts),
            default_effort: None,
            images: known.map(|known| known.images),
        }
    }

    /// Leaves out the `LOCAL_LEVELS`. A default among them becomes `max` if the model has it.
    pub fn drop_local_levels(&mut self) {
        if let Some(efforts) = &mut self.efforts {
            efforts.retain(|effort| !LOCAL_LEVELS.contains(&effort.as_str()));
        }
        let efforts = self.efforts.as_deref().unwrap_or_default();
        self.default_effort = (self.default_effort.as_deref().map(sent_level))
            .filter(|level| efforts.iter().any(|effort| effort == level))
            .map(str::to_owned);
    }
}

/// The listed ChatGPT models, as the Codex catalog reported them to lunR (`packages/ai/src/
/// providers/openai-codex.models.ts` at `4b03013b`). Fills only what a `/v1/models` row lacks.
const KNOWN: [Known; 8] = [
    known("gpt-6.1-sol", EFFORTS),
    known("gpt-6-sol", EFFORTS),
    known("gpt-6-astra", EFFORTS),
    known("gpt-6-luna", EFFORTS),
    known("gpt-5.6-sol", EFFORTS),
    known("gpt-5.6-terra", EFFORTS),
    known("gpt-5.6-luna", EFFORTS),
    known("gpt-5.5", &["low", "medium", "high", "xhigh"]),
];

impl Known {
    fn of(slug: &str) -> Option<&'static Known> {
        KNOWN.iter().find(|known| known.slug == slug)
    }

    fn efforts(&self) -> Vec<String> {
        self.efforts
            .iter()
            .map(|&effort| effort.to_owned())
            .collect()
    }
}

/// Every model in `KNOWN` has a 272,000 token window and reads images.
const fn known(slug: &'static str, efforts: &'static [&'static str]) -> Known {
    Known {
        slug,
        context_window: 272_000,
        efforts,
        images: true,
    }
}

/// Reads the ChatGPT route's model list from `url` with `credentials`' token. A 401 refreshes
/// the token once and asks again. A failure keeps the provider's class: `auth` when the route
/// is signed out or refused (the code says which), anything else for a list that could not be
/// read.
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    credentials: &impl Credentials,
) -> Result<Vec<ModelInfo>, ModelError> {
    let mut token = credentials.token().await?;
    let mut refreshed = false;
    loop {
        match get(http, url, &token, credentials.login_command()).await {
            Err((Some(401), _)) if !refreshed => {
                refreshed = true;
                token = credentials.refresh(&token).await?;
            }
            Err((_, error)) => return Err(error),
            Ok(json) => return parse(&json).map_err(|lead| internal(&lead, None)),
        }
    }
}

/// One `GET` of the list, within `MODELS_REQUEST_TIMEOUT`: its JSON, or the classified failure
/// with the HTTP status when the server answered.
async fn get(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    login: &str,
) -> Result<Value, (Option<u16>, ModelError)> {
    let request = async {
        let mut response = http
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                (
                    None,
                    internal("The connection to OpenAI failed", Some(error)),
                )
            })?;
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|id| id.to_str().ok())
            .map(str::to_owned);
        let (status, success) = (response.status().as_u16(), response.status().is_success());
        let limit = if success {
            limits::MODELS_ANSWER_MAX_BYTES
        } else {
            limits::ERROR_BODY_MAX_BYTES
        };
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| (None, internal("The model list broke off", Some(error))))?
        {
            if body.len() + chunk.len() > limit {
                if success {
                    let error = internal("The model list is past its size limit", None);
                    return Err((None, error));
                }
                break;
            }
            body.extend_from_slice(&chunk);
        }
        // A body that is not JSON, such as a proxy's HTML page, gives no words.
        let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if success {
            return Ok(json);
        }
        let failure = classify(Some(status), &json, None, request_id.as_deref(), login);
        Err((Some(status), failure.error))
    };
    tokio::time::timeout(limits::MODELS_REQUEST_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| {
            let error = internal("OpenAI did not send the model list in time", None);
            Err((None, error))
        })
}

/// The listed models of a `/v1/models` answer, in the server's order, the first one the
/// default. Fails when the answer has no `models` array or lists no model.
pub fn parse(json: &Value) -> Result<Vec<ModelInfo>, String> {
    let rows = json["models"]
        .as_array()
        .ok_or("OpenAI's model list has no `models` array")?;
    let mut models: Vec<ModelInfo> = Vec::new();
    for row in rows {
        let Some(slug) = row["slug"].as_str().filter(|slug| !slug.is_empty()) else {
            continue;
        };
        if row["visibility"].as_str() != Some("list") || models.iter().any(|m| m.id == slug) {
            continue;
        }
        let known = Known::of(slug);
        let efforts: Option<Vec<String>> = row["supported_reasoning_levels"]
            .as_array()
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| level["effort"].as_str().or(level.as_str()))
                    .map(str::to_owned)
                    .collect()
            })
            .or_else(|| known.map(Known::efforts));
        let mut model = ModelInfo {
            id: slug.to_owned(),
            label: row["display_name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(slug)
                .to_owned(),
            default: models.is_empty(),
            context_window: row["context_window"]
                .as_u64()
                .filter(|&window| window > 0)
                .or(known.map(|known| known.context_window)),
            efforts,
            default_effort: row["default_reasoning_level"].as_str().map(str::to_owned),
            images: row["input_modalities"]
                .as_array()
                .map(|kinds| kinds.iter().any(|kind| kind == "image"))
                .or(known.map(|known| known.images)),
        };
        // It drops a default the model's own levels lack too, which Ciel could not offer.
        model.drop_local_levels();
        models.push(model);
    }
    if models.is_empty() {
        return Err("OpenAI's model list has no listed model".to_owned());
    }
    Ok(models)
}

/// Class `internal`: the list could not be read. `cielr status --refresh` keeps the cache it had.
fn internal(lead: &str, cause: Option<reqwest::Error>) -> ModelError {
    let message = match cause {
        Some(cause) => format!("{lead} ({cause})."),
        None => format!("{lead}."),
    };
    ModelError::new(ErrorClass::Internal, true, message)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::{ModelInfo, fetch, parse};
    use crate::model::responses::http_client;
    use crate::model::testkit::{FakeCredentials, FakeServer, Reply, run};

    #[test]
    fn a_401_refreshes_the_token_once_and_asks_again() {
        run(Duration::from_secs(10), async {
            let unauthorized = r#"{"error":{"message":"expired"}}"#;
            let rows = json!({"models": [{"slug": "gpt-6-luna", "visibility": "list"}]});
            let server = FakeServer::start(vec![
                Reply::status(401, &[], unauthorized),
                Reply::status(200, &[], &rows.to_string()),
            ])
            .await;
            let credentials = FakeCredentials::new("old");
            let models = fetch(&http_client().unwrap(), &server.url(), &credentials)
                .await
                .unwrap();
            assert_eq!(models[0].id, "gpt-6-luna");
            assert_eq!(credentials.refreshes(), 1);
            let seen = server.seen();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].header("authorization"), Some("Bearer old"));
            assert_eq!(seen[1].header("authorization"), Some("Bearer token-1"));
        });
    }

    #[test]
    fn a_list_with_no_listed_model_is_an_error() {
        assert!(parse(&json!({"models": []})).is_err());
        let hidden = json!({"models": [{"slug": "gpt-6-luna", "visibility": "hide"}]});
        assert!(parse(&hidden).is_err());
    }

    #[test]
    fn a_default_effort_must_be_one_of_the_models_efforts() {
        let rows = json!({"models": [
            {
                "slug": "gpt-unknown",
                "visibility": "list",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                "default_reasoning_level": "medium"
            },
            // The table's levels count too.
            {"slug": "gpt-6-luna", "visibility": "list", "default_reasoning_level": "medium"},
            {"slug": "gpt-other", "visibility": "list", "default_reasoning_level": "medium"},
        ]});
        let models = parse(&rows).unwrap();
        let defaults: Vec<Option<&str>> = models
            .iter()
            .map(|model| model.default_effort.as_deref())
            .collect();
        assert_eq!(defaults, [None, Some("medium"), None]);
    }

    #[test]
    fn levels_that_only_codex_knows_are_left_out() {
        let rows = json!({"models": [{
            "slug": "gpt-6.2-sol",
            "visibility": "list",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "max"}, {"effort": "ultra"}, {"effort": "persistent"}
            ],
            "default_reasoning_level": "ultra"
        }]});
        let models = parse(&rows).unwrap();
        assert_eq!(models[0].efforts.as_deref().unwrap(), ["low", "max"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("max"));
    }

    #[test]
    fn a_model_no_list_holds_has_the_levels_the_table_knows() {
        let model = ModelInfo::unlisted("gpt-5.5");
        assert_eq!(model.efforts.unwrap(), ["low", "medium", "high", "xhigh"]);
        assert_eq!(ModelInfo::unlisted("gpt-unknown").efforts, None);
    }
}
