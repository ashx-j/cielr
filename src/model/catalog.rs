//! A route's model list: what `cielr status` reports in `models`, and what the engine looks a
//! model's effort levels, context window and image input up in (`status::Cache::model`).
//!
//! `fetch` reads `GET /v1/models` with the route's token (`reference/native-routes.md`). Only
//! `cielr status --refresh` and `cielr login` call it, never an activation.
//!
//! - On the ChatGPT route the rows keep the server's order, only those whose `visibility` is
//!   `list`. A field a row lacks comes from `KNOWN`, and a model missing there has it left out.
//!   Codex's own names for levels (`LOCAL_LEVELS`) are never in it.
//! - On the OpenAI key route a row is only an id, and the list holds every model of OpenAI, so
//!   `parse_openai` picks the general GPT models by name.
//! - On the Anthropic key route a row says what the model takes, and `parse_anthropic` keeps the
//!   models cielR's requests work on.

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use super::anthropic::MODELS_URL as ANTHROPIC_MODELS_URL;
use super::responses::{classify, request_id};
use super::{Api, Credentials, ErrorClass, ModelError};
use crate::http::{self, Request, Url};
use crate::limits;

/// OpenAI's model list. A plan's token and a key get answers of different shapes.
pub const MODELS_URL: &str = "https://api.openai.com/v1/models";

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

/// The window cielR gives a GPT-6 model on a key. The model takes 1,050,000 tokens, but above this
/// many of input the whole request costs twice as much, so a thread compacts before that.
pub const OPENAI_STANDARD_PRICE_WINDOW: u64 = 272_000;

/// The window of every Claude model cielR lists.
pub const ANTHROPIC_WINDOW: u64 = 1_000_000;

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

/// Reads the model list of `api`'s route from `url` with `credentials`' token. A 401 refreshes
/// a token that renews once and asks again. A failure keeps the provider's class: `auth` when the
/// route is signed out or refused (the code says which), anything else for a list that could not
/// be read.
pub async fn fetch(
    http: &http::Client,
    url: &str,
    credentials: &impl Credentials,
    api: Api,
) -> Result<Vec<ModelInfo>, ModelError> {
    let parse = match api {
        Api::ChatGpt => parse,
        Api::OpenAi => parse_openai,
        Api::Anthropic => parse_anthropic,
    };
    let mut token = credentials.token().await?;
    let mut renewable = credentials.renews();
    loop {
        match get(http, url, &token, credentials.remedy(), api).await {
            Err((Some(401), _)) if renewable => {
                renewable = false;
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
    http: &http::Client,
    url: &str,
    token: &str,
    remedy: &str,
    api: Api,
) -> Result<Value, (Option<u16>, ModelError)> {
    let provider = api.provider();
    let request = async {
        let ask = async {
            let get = api.sign(Request::new("GET", Url::parse(url)?), token);
            http.send(get.header("accept", "application/json"), b"")
                .await
        };
        let mut response = ask.await.map_err(|error| {
            let lead = format!("The connection to {provider} failed");
            (None, internal(&lead, Some(error)))
        })?;
        let request_id = request_id(response.headers());
        let (status, success) = (response.status(), response.is_success());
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
            body.extend_from_slice(chunk);
        }
        // A body that is not JSON, such as a proxy's HTML page, gives no words.
        let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if success {
            return Ok(json);
        }
        let failure = classify(Some(status), &json, None, request_id.as_deref(), remedy);
        Err((Some(status), failure.error))
    };
    tokio::time::timeout(limits::MODELS_REQUEST_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| {
            let lead = format!("{provider} did not send the model list in time");
            Err((None, internal(&lead, None)))
        })
}

/// The listed models of the ChatGPT route's answer, in the server's order, the first one the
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

/// The general GPT models of the key route's answer, from GPT-6 on: `gpt-<version>-<tier>`, the
/// newest first and each version's most capable first. An older model does not take a change of
/// thinking level as an input item. Any other name is a snapshot, a special-purpose model or no
/// chat model. The newest `sol`, OpenAI's everyday tier, is the default.
fn parse_openai(json: &Value) -> Result<Vec<ModelInfo>, String> {
    const TIERS: [&str; 4] = ["astra", "sol", "terra", "luna"];
    let rows = (json["data"].as_array()).ok_or("OpenAI's model list has no `data` array")?;
    let mut found: Vec<(u32, u32, usize, &str)> = (rows.iter())
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let (version, tier) = id.strip_prefix("gpt-")?.split_once('-')?;
            let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
            let tier = TIERS.iter().position(|known| *known == tier)?;
            Some((major.parse().ok()?, minor.parse().ok()?, tier, id))
        })
        .filter(|(major, ..)| *major >= 6)
        .collect();
    found.sort_by_key(|&(major, minor, tier, _)| (Reverse((major, minor)), tier));
    found.dedup();
    let default = found
        .iter()
        .position(|(_, _, tier, _)| TIERS[*tier] == "sol");
    let models: Vec<ModelInfo> = (found.iter().enumerate())
        .map(|(index, &(major, _, tier, id))| {
            // What OpenAI's model pages say of every GPT-6 model. A later one is not guessed.
            let known = (major == 6).then_some(());
            let tier = TIERS[tier];
            let version = id.trim_end_matches(tier).trim_end_matches('-');
            ModelInfo {
                id: id.to_owned(),
                label: format!(
                    "{} {}{}",
                    version.to_uppercase(),
                    tier[..1].to_uppercase(),
                    &tier[1..]
                ),
                default: index == default.unwrap_or(0),
                context_window: known.map(|()| OPENAI_STANDARD_PRICE_WINDOW),
                efforts: known.map(|()| EFFORTS.iter().map(|&effort| effort.to_owned()).collect()),
                default_effort: known.map(|()| "medium".to_owned()),
                images: known.map(|()| true),
            }
        })
        .collect();
    if models.is_empty() {
        return Err("OpenAI's model list has no GPT-6 or later model".to_owned());
    }
    Ok(models)
}

/// The current models of the Anthropic key route's answer, in the server's order, newest first.
/// Of the models before version 5.1 only Opus 5 takes a change of thinking level inside the
/// messages. The newest `opus`, the model Anthropic recommends to start with, is the default.
fn parse_anthropic(json: &Value) -> Result<Vec<ModelInfo>, String> {
    let rows = (json["data"].as_array()).ok_or("Anthropic's model list has no `data` array")?;
    let mut models: Vec<ModelInfo> = Vec::new();
    for row in rows {
        let Some((id, version)) = row["id"].as_str().and_then(|id| {
            let mut parts = id.split('-').map(str::parse::<u32>);
            let major = parts.find_map(Result::ok)?;
            // A longer number is the date of a snapshot.
            let minor = (parts.next().and_then(Result::ok)).filter(|minor| *minor < 100);
            Some((id, (major, minor.unwrap_or(0))))
        }) else {
            continue;
        };
        let line = row["line"].as_str().unwrap_or_default();
        let can = &row["capabilities"];
        let current = row["lifecycle"]
            .as_str()
            .is_none_or(|stage| stage == "active");
        let adaptive = &can["thinking"]["types"]["adaptive"]["supported"];
        if version < (5, 1) || !current || *adaptive != Value::Bool(true) {
            continue;
        }
        let takes = |effort: &&&str| can["effort"][**effort]["supported"] == true;
        let efforts: Vec<String> = (EFFORTS.iter().filter(takes))
            .map(|&effort| effort.to_owned())
            .collect();
        // The list does not say it. These are the exceptions of Anthropic's effort page.
        let default = match (line, version) {
            ("opus", (5, 5 | 6)) | ("sonnet", (5, 6)) | ("haiku", (5, 5)) => "medium",
            _ => "high",
        };
        models.push(ModelInfo {
            id: id.to_owned(),
            label: (row["display_name"].as_str())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(id)
                .to_owned(),
            default: line == "opus" && !models.iter().any(|model| model.default),
            context_window: row["max_input_tokens"]
                .as_u64()
                .filter(|&window| window > 0),
            default_effort: (efforts.iter().find(|effort| *effort == default)).cloned(),
            efforts: (!efforts.is_empty()).then_some(efforts),
            images: can["image_input"]["supported"].as_bool(),
        });
    }
    let default = models.iter().any(|model| model.default);
    let first = (models.first_mut())
        .ok_or("Anthropic's model list has no current model from Claude 5.1 on")?;
    first.default |= !default;
    Ok(models)
}

/// Class `internal`: the list could not be read. `cielr status --refresh` keeps the cache it had.
fn internal(lead: &str, cause: Option<http::Error>) -> ModelError {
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

    use super::{Api, ModelInfo, fetch, parse, parse_anthropic, parse_openai};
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
            let models = fetch(
                &http_client().unwrap(),
                &server.url(),
                &credentials,
                Api::ChatGpt,
            )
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
    fn a_key_offers_only_the_general_gpt_models_from_gpt_6_on() {
        let ids = [
            "gpt-6-luna",
            "gpt-6.3-astra",
            "gpt-6.2-sol-2026-09-01",
            "gpt-6.2-sol",
            "gpt-7-terra",
            "gpt-5.6-sol",
            "gpt-6.2-cyber",
            "gpt-image-2",
            "text-embedding-3-large",
        ];
        let rows: Vec<_> = ids.iter().map(|id| json!({"id": id})).collect();
        let models = parse_openai(&json!({"object": "list", "data": rows})).unwrap();
        let shown: Vec<_> = (models.iter())
            .map(|model| {
                (
                    &*model.id,
                    &*model.label,
                    model.default,
                    model.context_window,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("gpt-7-terra", "GPT-7 Terra", false, None),
                ("gpt-6.3-astra", "GPT-6.3 Astra", false, Some(272_000)),
                ("gpt-6.2-sol", "GPT-6.2 Sol", true, Some(272_000)),
                ("gpt-6-luna", "GPT-6 Luna", false, Some(272_000)),
            ]
        );
    }

    #[test]
    fn an_anthropic_key_offers_the_current_models_its_requests_work_on() {
        let row = |id: &str, line: Option<&str>, lifecycle: &str, adaptive: bool| {
            json!({"type": "model", "id": id, "line": line, "display_name": format!("Label of {id}"),
                "lifecycle": lifecycle, "max_input_tokens": 1_000_000, "max_tokens": 128_000,
                "capabilities": {
                    "effort": {"supported": true, "low": {"supported": true},
                        "medium": {"supported": true}, "high": {"supported": true},
                        "xhigh": {"supported": false}},
                    "thinking": {"types": {"adaptive": {"supported": adaptive}}},
                    "image_input": {"supported": true}}})
        };
        let rows = [
            row("claude-fable-5-2", Some("fable"), "active", true),
            row("claude-opus-5-6", Some("opus"), "active", true),
            row("claude-opus-5-5", Some("opus"), "active", true),
            row(
                "claude-haiku-5-5-20260921",
                Some("haiku"),
                "deprecated",
                true,
            ),
            row("claude-opus-5-20260201", Some("opus"), "active", true),
            row("claude-sonnet-5-5", Some("sonnet"), "active", false),
            row("claude-3-7-sonnet-20250219", Some("sonnet"), "active", true),
            row("claude-opus-like-6", None, "active", true),
        ];
        let models = parse_anthropic(&json!({"data": rows, "has_more": false})).unwrap();
        let shown: Vec<_> = (models.iter())
            .map(|model| (&*model.id, model.default, model.default_effort.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("claude-fable-5-2", false, Some("high")),
                ("claude-opus-5-6", true, Some("medium")),
                ("claude-opus-5-5", false, Some("medium")),
                ("claude-opus-like-6", false, Some("high")),
            ]
        );
        assert_eq!(models[1].label, "Label of claude-opus-5-6");
        assert_eq!(models[1].context_window, Some(1_000_000));
        assert_eq!(models[1].images, Some(true));
        assert_eq!(
            models[1].efforts.as_deref(),
            Some(&["low", "medium", "high"].map(str::to_owned)[..])
        );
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
