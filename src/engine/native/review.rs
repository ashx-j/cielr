//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision.

use std::borrow::Cow;
use std::time::Instant;

use serde::Deserialize;

use super::bodies::{PartBody, PrefixBody};
use super::{Call, NAMESPACE, Turn, blocking, lock};
use crate::approvals::{self, Owner, ReviewInput, ReviewModel, UserMessage, Verdict, needs_review};
use crate::engine::Sink;
use crate::limits::{REVIEW_EARLIER_ACTIONS, REVIEW_USER_MESSAGES};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session;
use crate::session::history::History;
use crate::session::record::Record;

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The Auto reviewer's verdict on `call` of one of cielR's tools, asked right before it
    /// runs, so `needs_review` sees what the answer's earlier calls changed. A call that needs
    /// no review is allowed. The decision is logged with the time the review took.
    pub(super) async fn review(&self, call: &Call, model: &ReviewModel) -> Verdict {
        let thread = self.thread;
        let workspace = thread.context.cwd.clone();
        let (name, arguments) = (call.name.clone(), call.arguments.clone());
        let reviewed = blocking(move || {
            let call = approvals::Call {
                owner: Owner::Cielr,
                name: &name,
                arguments: &arguments,
            };
            Ok::<_, session::Error>(needs_review(&call, &workspace))
        })
        .await;
        if matches!(reviewed, Ok(false)) {
            return Verdict::Allow;
        }
        let seen = ReviewContext::read(&lock(&thread.log).history, &call.call_id);
        let messages: Vec<UserMessage> = (seen.messages.iter())
            .map(|text| UserMessage {
                text,
                from_feature: false,
            })
            .collect();
        let earlier: Vec<approvals::Call> = (seen.actions.iter())
            .map(|(name, arguments)| approvals::Call {
                owner: Owner::Cielr,
                name,
                arguments,
            })
            .collect();
        let input = ReviewInput {
            workspace: &thread.context.cwd,
            instructions: seen.instructions.as_deref(),
            user_messages: &messages,
            earlier_actions: &earlier,
            action: approvals::Call {
                owner: Owner::Cielr,
                name: &call.name,
                arguments: &call.arguments,
            },
        };
        let started = Instant::now();
        let limit = thread.shared.config.review_limit;
        let verdict = approvals::review(&thread.client, model, &input, limit).await;
        let record = Record::Review(verdict.record(&call.call_id, started.elapsed()));
        match self.append(vec![record], false).await {
            Ok(()) => verdict,
            Err(_) => Verdict::block("cielR could not write the review to the session log."),
        }
    }
}

/// What the Auto reviewer sees of a thread, copied out of its history: the instruction files,
/// the user's last messages and the running turn's other calls, oldest first.
struct ReviewContext {
    instructions: Option<String>,
    messages: Vec<String>,
    /// Each call's name and arguments.
    actions: Vec<(String, String)>,
}

impl ReviewContext {
    /// Reads `history` for a review of call `call_id`. Tool results are never read.
    fn read(history: &History, call_id: &str) -> ReviewContext {
        #[derive(Deserialize)]
        struct Message<'a> {
            #[serde(borrow)]
            role: Cow<'a, str>,
            #[serde(borrow)]
            content: Vec<PartBody<'a>>,
        }
        let instructions = history
            .prefix()
            .and_then(|prefix| serde_json::from_str::<PrefixBody>(prefix.get()).ok())
            .and_then(|body| prompt::instructions(&body.system_prompt).map(str::to_owned));
        let entries = history.entries();
        let mut messages: Vec<String> = (entries.iter().rev())
            .filter_map(|entry| match &entry.record {
                Record::User(body) => serde_json::from_str::<Message>(body.get()).ok(),
                _ => None,
            })
            .filter(|message| message.role == "user")
            .map(|message| {
                let texts = message.content.into_iter().filter_map(|part| match part {
                    PartBody::InputText { text } => Some(text),
                    PartBody::InputImage { .. } => None,
                });
                texts.collect::<Vec<_>>().join("\n")
            })
            .take(REVIEW_USER_MESSAGES)
            .collect();
        messages.reverse();
        let mut actions: Vec<(String, String)> = (entries.iter().rev())
            .take_while(|entry| !matches!(entry.record, Record::TurnEnd(_)))
            .filter_map(|entry| match &entry.record {
                Record::ToolCall(call) if call.call_id != call_id => {
                    match responses::view(&call.item) {
                        Ok(ItemView::FunctionCall {
                            namespace,
                            name,
                            arguments,
                            ..
                        }) => {
                            let name = match namespace.as_deref() {
                                Some(NAMESPACE) | None => name.into_owned(),
                                Some(namespace) => format!("{namespace}.{name}"),
                            };
                            Some((name, arguments.into_owned()))
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .take(REVIEW_EARLIER_ACTIONS)
            .collect();
        actions.reverse();
        ReviewContext {
            instructions,
            messages,
            actions,
        }
    }
}
