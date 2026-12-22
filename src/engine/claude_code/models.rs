//! The models of route `claude`: what Claude Code lists, completed with what it leaves out.

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::model::catalog::ModelInfo;

/// The mark on the id of a model's variant with a 1,000,000 token window.
pub const LONG: &str = "[1m]";

/// The thinking level of a thread when Claude Code has not said which one it uses.
const DEFAULT_EFFORT: &str = "medium";

/// The models Claude Code 2.1.322 offers a subscription, the default one first. A thread uses
/// them while the route has no status cache, which holds what Claude Code itself lists.
pub fn known() -> Vec<ModelInfo> {
    let models = [
        ("claude-opus-5-5", "Opus 5.5"),
        ("claude-fable-5-2", "Fable 5.2"),
        ("claude-sonnet-5-5", "Sonnet 5.5"),
        ("claude-haiku-5-5", "Haiku 5.5"),
    ];
    let efforts = ["low", "medium", "high", "xhigh", "max"];
    let info = |(index, (id, label)): (usize, (&str, &str))| ModelInfo {
        id: id.to_owned(),
        label: label.to_owned(),
        default: index == 0,
        context_window: Some(1_000_000),
        efforts: Some(efforts.map(str::to_owned).to_vec()),
        default_effort: Some(DEFAULT_EFFORT.to_owned()),
        images: Some(true),
    };
    models.into_iter().enumerate().map(info).collect()
}

/// The models in the answer to `initialize`, in Claude Code's order. Several rows can name one
/// model, such as `default` and `opus`. `None` for a list cielR cannot read.
///
/// Claude Code says nothing about a model's context window here. It comes from `before`, the
/// list a turn may have completed, else from `known`. So does the default thinking level when
/// `default_effort` is `None`.
pub fn listed(
    rows: &RawValue,
    default_effort: Option<&str>,
    before: &[ModelInfo],
) -> Option<Vec<ModelInfo>> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase", default)]
    struct Row {
        value: String,
        resolved_model: String,
        display_name: String,
        description: String,
        supported_effort_levels: Vec<String>,
        disabled: bool,
    }
    let rows: Vec<Row> = serde_json::from_str(rows.get()).ok()?;
    let known = known();
    let mut models: Vec<ModelInfo> = Vec::new();
    // Models with usage credits are billed on top of the plan.
    let offered = |row: &Row| {
        let described = row.description.to_ascii_lowercase();
        !row.disabled && !row.resolved_model.is_empty() && !described.contains("usage credits")
    };
    for row in rows.into_iter().filter(offered) {
        let long = row.value.ends_with(LONG) && !row.resolved_model.ends_with(LONG);
        let id = row.resolved_model + if long { LONG } else { "" };
        let default = row.value == "default";
        if let Some(model) = models.iter_mut().find(|model| model.id == id) {
            model.default |= default;
            continue;
        }
        let earlier = [before, &known];
        let mut earlier = earlier.iter().flat_map(|list| list.iter());
        let earlier: Vec<&ModelInfo> = earlier.by_ref().filter(|model| model.id == id).collect();
        let window = earlier.iter().find_map(|model| model.context_window);
        let effort = (earlier
            .iter()
            .find_map(|model| model.default_effort.as_deref()))
        .unwrap_or(DEFAULT_EFFORT);
        let effort = default_effort.unwrap_or(effort).to_owned();
        let efforts = row.supported_effort_levels;
        // Such as `Opus 5.5 · Best for everyday, complex tasks`.
        let label = match row.description.split_once(" · ") {
            Some((name, _)) => name.to_owned(),
            None => row.display_name,
        };
        models.push(ModelInfo {
            context_window: window.or(id.ends_with(LONG).then_some(1_000_000)),
            label,
            id,
            default,
            default_effort: efforts.contains(&effort).then_some(effort),
            efforts: (!efforts.is_empty()).then_some(efforts),
            // Every Claude model reads images.
            images: Some(true),
        });
    }
    if !models.iter().any(|model| model.default) {
        models.first_mut()?.default = true;
    }
    Some(models)
}
