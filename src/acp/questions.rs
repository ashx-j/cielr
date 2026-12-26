//! The form of an `ask_user` call and its answers ("ACP: questions" in `reference/contract.md`).

use std::borrow::Cow;
use std::collections::BTreeMap;

use super::agent::{
    Choice, Choices, ElicitationMode, ElicitationRequest, FormField, FormMeta, FormSchema,
    SchemaKind,
};
use super::client::{Answer, AnswerMeta, ElicitationResponse, Sender};
use super::common::{SessionId, ToolCallId};
use super::peer::Received;
use crate::tools::user::{self, Question, Reply};

/// The `elicitation/create` that asks `questions` of tool call `call_id`: one field per
/// question, `q1` to `q4`.
pub fn request<'a>(
    session_id: &'a str,
    call_id: &'a str,
    questions: &[Question],
) -> ElicitationRequest<'a> {
    let mut properties = BTreeMap::new();
    let mut required = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        let name = field_name(index);
        let (title, description) = (question.header.clone(), question.question.clone());
        let choices = || {
            (question.options.iter())
                .map(|option| Choice {
                    value: option.value.clone(),
                    title: option.label.clone(),
                })
                .collect()
        };
        let field = match (question.options.is_empty(), question.multi_select) {
            (true, _) => FormField::String {
                title,
                description,
                one_of: None,
            },
            (false, false) => FormField::String {
                title,
                description,
                one_of: Some(choices()),
            },
            (false, true) => FormField::Array {
                title,
                description,
                items: Choices { any_of: choices() },
            },
        };
        // A required field left blank makes Ciel cancel the whole form.
        if !question.options.is_empty() {
            required.push(name.clone());
        }
        properties.insert(name, field);
    }
    let message = match questions.len() {
        1 => "The agent has a question.".to_owned(),
        count => format!("The agent has {count} questions."),
    };
    ElicitationRequest {
        session_id: SessionId(Cow::Borrowed(session_id)),
        tool_call_id: ToolCallId(Cow::Borrowed(call_id)),
        mode: ElicitationMode::Form,
        message,
        requested_schema: FormSchema {
            kind: SchemaKind::Object,
            properties,
            required,
        },
        meta: (user::takes_typed(questions)).then_some(FormMeta { allow_other: true }),
    }
}

/// The answers to each question, from the client's answer to the form: a choice's value or typed
/// text, and none for a question left blank. `None` for a form the user declined
/// or cancelled, and for an answer cielR cannot read. A field cielR cannot read leaves only its
/// question unanswered.
pub fn answers(answer: &Received, questions: &[Question]) -> Option<Reply> {
    let response = serde_json::from_str(answer.result.get()).ok()?;
    let ElicitationResponse::Accept { content, meta } = response else {
        return None;
    };
    let answers = (0..questions.len())
        .map(|index| {
            let mut values = match content.get(&field_name(index)) {
                Some(Answer::One(text)) => vec![text.trim().to_owned()],
                Some(Answer::Several(values)) => values.clone(),
                Some(Answer::Unreadable(_)) | None => Vec::new(),
            };
            values.retain(|value| !value.trim().is_empty());
            values
        })
        .collect();
    let sender = AnswerMeta::sender(meta);
    Some(Reply {
        order: answer.order,
        by_user: sender == Some(Sender::User),
        by_other: sender == Some(Sender::Other),
        answers,
    })
}

fn field_name(index: usize) -> String {
    format!("q{}", index + 1)
}
