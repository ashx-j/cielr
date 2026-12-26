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
use crate::tools::user::{self, Given, Question, Reply};

/// The `elicitation/create` that asks `questions` of tool call `call_id`: one field per
/// question, `q1` to `q4`. For every client but Ciel a question with choices that also takes typed
/// text has a second field for it.
pub fn request<'a>(
    session_id: &'a str,
    call_id: &'a str,
    questions: &[Question],
    ciel: bool,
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
        let typed = has_typed_field(question, ciel);
        if typed {
            let field = FormField::String {
                title: format!("{} (other)", question.header),
                description: "An answer of your own, if no choice fits.".to_owned(),
                one_of: None,
            };
            properties.insert(typed_name(index), field);
        }
        // A required field left blank makes Ciel cancel the whole form.
        if !question.options.is_empty() && !typed {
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
        meta: (ciel && user::takes_typed(questions)).then_some(FormMeta { allow_other: true }),
    }
}

/// The answers to each question, from the client's answer to the form that `request` made with the
/// same `questions` and `ciel`, and none for a question left blank. `None` for a form the user
/// declined or cancelled, and for an answer cielR cannot read. A field that holds what the form did
/// not offer leaves only its question unanswered. A client that does not say who answered means the
/// user, except Ciel.
pub fn answers(answer: &Received, questions: &[Question], ciel: bool) -> Option<Reply> {
    let response = serde_json::from_str(answer.result.get()).ok()?;
    let ElicitationResponse::Accept { content, meta } = response else {
        return None;
    };
    // Ciel reads the mark for the whole form.
    let one_field = ciel && user::takes_typed(questions);
    let answers = (questions.iter().enumerate())
        .map(|(index, question)| {
            let mut given = field_answers(question, content.get(&field_name(index)), one_field);
            if has_typed_field(question, ciel)
                && let Some(Answer::One(text)) = content.get(&typed_name(index))
                && !text.trim().is_empty()
            {
                if !question.multi_select {
                    given.clear();
                }
                given.push(Given::Typed(text.trim().to_owned()));
            }
            given
        })
        .collect();
    let sender = AnswerMeta::sender(meta);
    Some(Reply {
        order: answer.order,
        by_user: sender.map_or(!ciel, |sender| sender == Sender::User),
        by_other: sender == Some(Sender::Other),
        answers,
    })
}

/// What the field of `question` holds. With `one_field` a single choice takes typed text too.
fn field_answers(question: &Question, answer: Option<&Answer>, one_field: bool) -> Vec<Given> {
    let several = question.multi_select && !question.options.is_empty();
    let texts = match answer {
        Some(Answer::One(text)) if !several => std::slice::from_ref(text),
        Some(Answer::Several(values)) if several => values,
        _ => return Vec::new(),
    };
    let given = (texts.iter().map(|text| text.trim()))
        .filter(|text| !text.is_empty())
        .map(|text| {
            let chosen = (question.options.iter()).any(|option| option.value.trim() == text);
            let typed = question.options.is_empty() || (one_field && !several);
            match (chosen, typed) {
                (true, false) => Some(Given::Chosen(text.to_owned())),
                (true, true) => Some(Given::ChosenOrTyped(text.to_owned())),
                (false, true) => Some(Given::Typed(text.to_owned())),
                (false, false) => None,
            }
        });
    given.collect::<Option<_>>().unwrap_or_default()
}

/// Whether the form has a field for typed text next to the choices of `question`.
fn has_typed_field(question: &Question, ciel: bool) -> bool {
    !ciel && question.allow_other && !question.options.is_empty()
}

fn field_name(index: usize) -> String {
    format!("q{}", index + 1)
}

/// The field for typed text next to the choices of `field_name`.
fn typed_name(index: usize) -> String {
    format!("q{}_other", index + 1)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{Received, answers};
    use crate::tools::user::{Given, Question};

    #[test]
    fn only_what_the_form_offered_counts_and_typed_text_is_never_a_choice() {
        let question = |several: bool, allow_other: bool| {
            json!({"question": "Which?", "header": "Pick", "multiSelect": several,
                "allowOther": allow_other, "options": [
                    {"label": "Push it", "value": "a"}, {"label": "Wait", "value": "b"}]})
        };
        let free = json!({"question": "Why?", "header": "Why"});
        let given = |question: Value, content: Value, ciel: bool| {
            let questions: Vec<Question> = serde_json::from_value(json!([question])).unwrap();
            let result = json!({"action": "accept", "content": content}).to_string();
            let received = Received {
                order: 1,
                result: serde_json::value::RawValue::from_string(result).unwrap(),
            };
            let mut reply = answers(&received, &questions, ciel).unwrap();
            reply.answers.remove(0)
        };
        let chosen = |text: &str| Given::Chosen(text.to_owned());
        let typed = |text: &str| Given::Typed(text.to_owned());
        let either = |text: &str| Given::ChosenOrTyped(text.to_owned());
        let (one, one_open) = (question(false, false), question(false, true));
        let (several, several_open) = (question(true, false), question(true, true));
        for (question, content, ciel, expected) in [
            (&one, json!({"q1": "a"}), false, vec![chosen("a")]),
            (
                &one,
                json!({"q1": "a", "q1_other": "b"}),
                false,
                vec![chosen("a")],
            ),
            (&one, json!({"q1": "c"}), false, vec![]),
            (&one, json!({"q1": "c"}), true, vec![]),
            (
                &one,
                json!({"q1": "a", "q1_other": "b"}),
                true,
                vec![chosen("a")],
            ),
            (&one, json!({"q1": ["a"]}), false, vec![]),
            (&one_open, json!({"q1": "c"}), false, vec![]),
            (
                &one_open,
                json!({"q1": "b", "q1_other": "a"}),
                false,
                vec![typed("a")],
            ),
            (&one_open, json!({"q1": "a"}), true, vec![either("a")]),
            (&one_open, json!({"q1": "c"}), true, vec![typed("c")]),
            (
                &several,
                json!({"q1": ["a", "b"]}),
                false,
                vec![chosen("a"), chosen("b")],
            ),
            (&several, json!({"q1": ["a", "c"]}), false, vec![]),
            (
                &several_open,
                json!({"q1": ["b"], "q1_other": "a"}),
                false,
                vec![chosen("b"), typed("a")],
            ),
            (&several_open, json!({"q1": ["a", "c"]}), true, vec![]),
            (&free, json!({"q1": "a"}), false, vec![typed("a")]),
            (&free, json!({"q1": ["a"]}), false, vec![]),
        ] {
            let what = format!("{question} {content} {ciel}");
            assert_eq!(given(question.clone(), content, ciel), expected, "{what}");
        }
    }
}
