//! The route's models, as the `model` and `reasoningEffort` options offer them. They come from
//! the route's status cache (`status::read`), which `cielr status --refresh` and `cielr login`
//! write. An activation reads the file and never the network.

use std::path::Path;

use crate::model::catalog::ModelInfo;
use crate::status::{self, ClaudeEnv, Route};

/// The route's models, in the route's order. Empty when the route has no usable cache.
#[derive(Clone, Debug, Default)]
pub struct Models(pub Vec<ModelInfo>);

impl Models {
    /// Reads the cache of `route` in cielR's folder `home`. Reads a file and blocks.
    pub fn read(home: &Path, route: Route) -> Models {
        let cache = status::read(home, route, &ClaudeEnv::from_process());
        Models(cache.map(|cache| cache.models).unwrap_or_default())
    }

    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.0.iter().find(|model| model.id == id)
    }

    /// The model a new thread starts on: the one marked default, else the first.
    pub fn default_model(&self) -> Option<&ModelInfo> {
        self.0.iter().find(|model| model.default).or(self.0.first())
    }

    /// Makes sure `id` is offered, for a thread whose model the list does not hold, such as one
    /// made before the list changed. Only its id is known.
    pub fn include(&mut self, id: &str) {
        if !id.is_empty() && self.get(id).is_none() {
            self.0.push(ModelInfo {
                id: id.to_owned(),
                label: id.to_owned(),
                default: false,
                context_window: None,
                efforts: None,
                default_effort: None,
                images: None,
            });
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
