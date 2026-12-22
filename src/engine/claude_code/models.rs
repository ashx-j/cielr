//! The models of route `claude`.

use crate::model::catalog::ModelInfo;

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
        default_effort: Some("high".to_owned()),
        images: Some(true),
    };
    models.into_iter().enumerate().map(info).collect()
}
