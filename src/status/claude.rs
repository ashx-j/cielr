//! The Claude route's status, from Claude Code itself: its sign-in, its models and the plan's
//! usage. cielR never reads Claude Code's credentials.
//!
//! - `build` is a refresh. It starts a Claude Code that makes no model request, about 0.5 s.
//! - `started`, `refused` and `turn_ended` note what a thread's Claude Code says, so the status
//!   stays fresh without a refresh. They give up when a refresh holds the lock for too long.
//!
//! The state is `signed_out` without a sign-in, and `unavailable` when Claude Code is missing or
//! too old, or would bill an API key or another provider.

use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{Built, Cache, ClaudeEnv, DIR, Route, State, UsageLimits, Window, now_iso, update};
use crate::engine::claude_code::models;
use crate::engine::claude_code::process::{self, NEWEST_TESTED, StartError};
use crate::engine::claude_code::wire::{Answer, PlanUsage, Used};
use crate::model::responses::iso_8601;

pub(super) async fn build(
    home: &Path,
    claude: &ClaudeEnv,
    previous: Option<&Cache>,
) -> Result<Built, String> {
    match process::report(claude, &home.join(DIR)).await {
        Ok(report) => {
            let effort = report.default_effort.as_deref();
            let mut built = ready(&report.about, effort, previous)
                .ok_or("cielR could not read Claude Code's model list")?;
            built.usage_limits = report.rate_limits.as_deref().and_then(usage_limits);
            Ok(built)
        }
        Err(StartError::Refused(state, failure)) => Ok(not_ready(state, failure.message)),
        Err(StartError::Failed(failure)) => Err(failure.message),
        Err(StartError::NoTranscript | StartError::NoLine) => {
            Err("Claude Code did not start".to_owned())
        }
    }
}

/// A thread's Claude Code started and said `about`.
pub fn started(home: &Path, claude: &ClaudeEnv, about: &Answer) {
    update(home, Route::Claude, claude, |previous| {
        ready(about, None, previous)
    });
}

/// A thread's Claude Code may not run for `detail`.
pub fn refused(home: &Path, claude: &ClaudeEnv, state: State, detail: String) {
    update(home, Route::Claude, claude, |_| {
        Some(not_ready(state, detail))
    });
}

/// A turn on `model` showed its context `window` in tokens, or the plan's `usage`.
pub fn turn_ended(
    home: &Path,
    claude: &ClaudeEnv,
    model: &str,
    window: Option<u64>,
    usage: Option<PlanUsage>,
) {
    update(home, Route::Claude, claude, |previous| {
        let previous = previous?;
        let mut models = previous.models.clone();
        if let Some(model) = models.iter_mut().find(|known| known.id == model) {
            model.context_window = window.or(model.context_window);
        }
        let mut windows =
            (previous.usage_limits.as_ref()).map_or_else(Vec::new, |limits| limits.windows.clone());
        let PlanUsage {
            five_hour,
            seven_day,
        } = usage.unwrap_or_default();
        let row = |make: fn(f64, Option<String>) -> Window, used: Used| {
            // In tenths of a percent, without the noise of a binary fraction.
            let percent = (used.utilization? * 1000.0).round() / 10.0;
            Some(make(percent, used.resets_at.map(iso_8601)))
        };
        let session = five_hour.and_then(|used| row(session, used));
        let week = seven_day.and_then(|used| row(week, used));
        for row in session.into_iter().chain(week) {
            match windows.iter_mut().find(|window| window.id == row.id) {
                Some(window) => *window = row,
                None => windows.push(row),
            }
        }
        let usage_limits = usage.map(|_| of_windows(windows));
        Some(Built {
            state: previous.state,
            detail: previous.detail.clone(),
            plan: previous.plan.clone(),
            claude_version: previous.claude_version.clone(),
            models: Some(models),
            usage_limits,
        })
    });
}

/// The route with a Claude Code that answered `about`. `None` when its models are unreadable.
fn ready(about: &Answer, effort: Option<&str>, previous: Option<&Cache>) -> Option<Built> {
    let before = previous.map_or(&[][..], |previous| &previous.models);
    let models = models::listed(about.models.as_deref()?, effort, before)?;
    let version = about.version.clone();
    let untested = version
        .as_deref()
        .filter(|version| process::numbers(version).is_some_and(|version| version > NEWEST_TESTED));
    let [major, minor, patch] = NEWEST_TESTED;
    let detail = untested.map(|version| {
        format!("Claude Code {version} is newer than {major}.{minor}.{patch}, the newest one cielR was tested with.")
    });
    let plan = about.account.as_ref()?.subscription_type.clone();
    Some(Built {
        state: State::Ready,
        detail: detail.unwrap_or_default(),
        plan,
        claude_version: version,
        models: Some(models),
        usage_limits: None,
    })
}

fn not_ready(state: State, detail: String) -> Built {
    // Without a sign-in, the last one's usage says nothing.
    Built::not_ready(state, detail, Some(of_windows(Vec::new())))
}

fn of_windows(windows: Vec<Window>) -> UsageLimits {
    UsageLimits {
        checked_at: now_iso(),
        windows,
        external_usage: None,
    }
}

fn session(percent: f64, resets_at: Option<String>) -> Window {
    Window {
        id: "five_hour".to_owned(),
        kind: "session".to_owned(),
        label: "5 hour limit".to_owned(),
        used_percent: percent.clamp(0.0, 100.0),
        resets_at,
        window_duration_mins: Some(5 * 60),
    }
}

fn week(percent: f64, resets_at: Option<String>) -> Window {
    Window {
        id: "seven_day".to_owned(),
        kind: "weekly".to_owned(),
        label: "Weekly limit".to_owned(),
        used_percent: percent.clamp(0.0, 100.0),
        resets_at,
        window_duration_mins: Some(7 * 24 * 60),
    }
}

/// The plan's usage windows in the answer to `get_usage`, with the ids Ciel's own Claude
/// provider gives them (`apps/server/src/provider/claudeUsageLimits.ts`).
fn usage_limits(limits: &RawValue) -> Option<UsageLimits> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Limits {
        five_hour: Option<Bucket>,
        seven_day: Option<Bucket>,
        model_scoped: Option<Vec<Scoped>>,
    }
    #[derive(Deserialize)]
    struct Bucket {
        /// From 0 to 100.
        utilization: Option<f64>,
        resets_at: Option<String>,
    }
    #[derive(Deserialize)]
    struct Scoped {
        display_name: Option<String>,
        #[serde(flatten)]
        bucket: Bucket,
    }
    let limits: Limits = serde_json::from_str(limits.get()).ok()?;
    let row = |make: fn(f64, Option<String>) -> Window, bucket: Bucket| {
        let resets_at = bucket.resets_at.map(|at| at.replace("+00:00", "Z"));
        Some(make(bucket.utilization?, resets_at))
    };
    let all = limits.five_hour.and_then(|bucket| row(session, bucket));
    let weekly = limits.seven_day.and_then(|bucket| row(week, bucket));
    let scoped = limits
        .model_scoped
        .into_iter()
        .flatten()
        .filter_map(|scoped| {
            let name = scoped.display_name?;
            let words = name.split(|c: char| !c.is_ascii_alphanumeric());
            let words: Vec<String> = (words.filter(|word| !word.is_empty()))
                .map(str::to_ascii_lowercase)
                .collect();
            Some(Window {
                id: format!("seven_day_{}", words.join("_")),
                label: format!("Weekly {name} limit"),
                ..row(week, scoped.bucket)?
            })
        });
    Some(of_windows(
        all.into_iter().chain(weekly).chain(scoped).collect(),
    ))
}
