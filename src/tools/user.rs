//! The tools that talk to the user: `ask_user`, `todo_write` and `propose_plan` ("ACP:
//! questions" and "ACP: plans and todos" in `reference/contract.md`). They reach the user
//! through the turn's `Sink`, so the engine runs them with [`run`] rather than `tools::run`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{CancelSignal, Input, ToolOutput, failure, text_output};
use crate::approvals::{self, Mode};
use crate::engine::{Event, Sink};
use crate::limits::{ASK_USER_MAX_OPTIONS, ASK_USER_MAX_QUESTIONS, ASK_USER_MIN_OPTIONS};
use crate::session::record::Asked;

/// What the model reads after a form the user declined or cancelled.
const NOT_ANSWERED: &str = "The user did not answer.";

const NOT_ASKED: &str = "The user did not see the questions, because they cannot be shown here. Ask in your answer instead, and end it there.";

const TODOS_UPDATED: &str = "Todo list updated.";

const PLAN_SHOWN: &str = "The plan is shown to the user. They answer in their next message.";

/// One question of an `ask_user` call. A question without options takes free text only.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub question: String,
    pub header: String,
    #[serde(default)]
    pub options: Vec<Choice>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub allow_other: bool,
}

impl Question {
    /// The user may type an answer of their own.
    pub fn free_text(&self) -> bool {
        self.allow_other || self.options.is_empty()
    }
}

/// Whether the user may type an answer to every single-choice question of the form. The client's
/// flag for it is form-wide, so one question that takes free text opens all of them.
pub fn takes_typed(questions: &[Question]) -> bool {
    questions.iter().any(Question::free_text)
}

/// The client's answer to an `ask_user` form.
#[derive(Debug)]
pub struct Reply {
    /// When it came, as `Asked::order`.
    pub order: u64,
    /// The client said that the user gave the answers.
    pub by_user: bool,
    /// The client said that someone else did, such as another agent.
    pub by_other: bool,
    /// One per question, or several where it takes several, and none for one left blank.
    pub answers: Vec<Vec<Given>>,
}

/// One answer, by what the form says about where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Given {
    /// The value of an option of the question.
    Chosen(String),
    /// Text of the user's own, also when it reads like the value of an option.
    Typed(String),
    /// The value of an option from a field that takes typed text too, so it may be either.
    ChosenOrTyped(String),
}

impl Given {
    pub fn text(&self) -> &str {
        match self {
            Given::Chosen(text) | Given::Typed(text) | Given::ChosenOrTyped(text) => text,
        }
    }
}

/// One option of a question: what the user sees, and what the answer holds.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Choice {
    pub label: String,
    pub value: String,
}

/// One item of the todo list, which `todo_write` replaces as a whole.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Todo {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct AskArgs {
    pub questions: Vec<Question>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct TodoArgs {
    pub todos: Vec<Todo>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct PlanArgs {
    pub plan: String,
}

/// Runs one call of a tool that talks to the user, in the thread's `mode`. `ask_user` waits
/// for the user's answers until `cancel`, which leaves its questions unanswered. A
/// `propose_plan` that does not fail ends the turn: the engine sends no further request, unless
/// a steering message waits as the call ends. Returns the user's answers to `ask_user` too, for
/// the caller to log before another call runs.
pub async fn run(
    call_id: &str,
    input: &Input,
    mode: Mode,
    sink: &impl Sink,
    cancel: &CancelSignal,
) -> (ToolOutput, Option<Asked>) {
    let mut asked = None;
    let result = async {
        match input {
            Input::AskUser(AskArgs { questions }) => {
                check(questions)?;
                if !sink.shows_questions() {
                    return Err(NOT_ASKED.into());
                }
                let reply = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    reply = sink.ask(call_id, questions) => reply,
                };
                // Answers read in the same batch as a cancel resolve before the cancel is seen.
                let reply = reply.filter(|_| !cancel.is_cancelled());
                asked = (reply.as_ref()).and_then(|reply| approvals::answered(questions, reply));
                let answers = reply.as_ref().map(|reply| &reply.answers[..]);
                Ok(text_output(answer_text(questions, answers)))
            }
            Input::TodoWrite(TodoArgs { todos }) => {
                sink.event(Event::Todos(todos));
                Ok(text_output(TODOS_UPDATED.to_owned()))
            }
            Input::ProposePlan(PlanArgs { plan }) => {
                if mode != Mode::Plan {
                    return Err(
                        "propose_plan works only in Plan mode. Carry on with the task.".into(),
                    );
                }
                if plan.trim().is_empty() {
                    return Err("The plan is empty.".into());
                }
                sink.event(Event::PlanProposed { plan });
                Ok(text_output(PLAN_SHOWN.to_owned()))
            }
            _ => Err("This tool does not talk to the user".into()),
        }
    };
    let output = result.await.unwrap_or_else(failure);
    (output, asked)
}

/// Fails questions the contract's form cannot hold, by the `ask_user` limits.
fn check(questions: &[Question]) -> Result<(), String> {
    if !(1..=ASK_USER_MAX_QUESTIONS).contains(&questions.len()) {
        return Err(format!(
            "ask_user takes 1 to {ASK_USER_MAX_QUESTIONS} questions, not {}.",
            questions.len()
        ));
    }
    for (index, question) in questions.iter().enumerate() {
        let options = question.options.len();
        if options != 0 && !(ASK_USER_MIN_OPTIONS..=ASK_USER_MAX_OPTIONS).contains(&options) {
            return Err(format!(
                "Question {} has {options} options. Give it {ASK_USER_MIN_OPTIONS} to {ASK_USER_MAX_OPTIONS}, or none for a free-text question.",
                index + 1
            ));
        }
        // Ciel trims a label, and shows the value of an option whose label is blank or taken.
        let blank = |c: char| c.is_whitespace() || c == '\u{feff}';
        let mut labels = HashSet::new();
        for option in &question.options {
            let label = option.label.trim_matches(blank);
            if label.is_empty() || !labels.insert(label) {
                return Err(format!(
                    "Question {} has a blank label or 2 options with the same label. Give each option its own label.",
                    index + 1
                ));
            }
        }
    }
    Ok(())
}

/// The model's result: one `<header>: <answer>` line per question, or [`NOT_ANSWERED`] when
/// the form got no answers.
fn answer_text(questions: &[Question], answers: Option<&[Vec<Given>]>) -> String {
    let Some(answers) = answers else {
        return NOT_ANSWERED.to_owned();
    };
    let lines: Vec<String> = questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let answer = match answers.get(index) {
                Some(given) if !given.is_empty() => {
                    let texts: Vec<&str> = given.iter().map(Given::text).collect();
                    texts.join(", ")
                }
                _ => "(no answer)".to_owned(),
            };
            format!("{}: {answer}", question.header)
        })
        .collect();
    lines.join("\n")
}
