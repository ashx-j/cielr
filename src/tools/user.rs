//! The tools that talk to the user: `ask_user`, `todo_write` and `propose_plan` ("ACP:
//! questions" and "ACP: plans and todos" in `reference/contract.md`). They reach the user
//! through the turn's `Sink`, so the engine runs them with [`run`] rather than `tools::run`.

use serde::Deserialize;

use super::{CancelSignal, Tool, ToolId, ToolOutput, failure, parse, text_output};
use crate::approvals::{self, Mode};
use crate::engine::{Event, Sink};
use crate::limits::{ASK_USER_MAX_OPTIONS, ASK_USER_MAX_QUESTIONS, ASK_USER_MIN_OPTIONS};
use crate::session::record::Asked;

/// What the model reads after a form the user declined, cancelled or never saw.
pub const NOT_ANSWERED: &str = "The user did not answer.";

const TODOS_UPDATED: &str = "Todo list updated.";

const PLAN_SHOWN: &str = "The plan is shown to the user. They answer in their next message.";

/// One question of an `ask_user` call. A question without options takes free text only.
#[derive(Deserialize, Debug)]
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

/// One option of a question: what the user sees, and what the answer holds.
#[derive(Deserialize, Debug)]
pub struct Choice {
    pub label: String,
    pub value: String,
}

/// One item of the todo list, which `todo_write` replaces as a whole.
#[derive(Deserialize, Debug)]
pub struct Todo {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Deserialize)]
struct AskArgs {
    questions: Vec<Question>,
}

#[derive(Deserialize)]
struct TodoArgs {
    todos: Vec<Todo>,
}

#[derive(Deserialize)]
struct PlanArgs {
    plan: String,
}

/// Runs one call of a tool that talks to the user, in the thread's `mode`. `ask_user` waits
/// for the user's answers until `cancel`, which leaves its questions unanswered. A
/// `propose_plan` that does not fail ends the turn: the engine sends no further request, unless
/// a steering message waits as the call ends. Returns the user's answers to `ask_user` too, for
/// the caller to log before another call runs.
pub async fn run(
    tool: &Tool,
    call_id: &str,
    arguments: &str,
    mode: Mode,
    sink: &impl Sink,
    cancel: &CancelSignal,
) -> (ToolOutput, Option<Asked>) {
    let mut asked = None;
    let result = async {
        match tool.id {
            ToolId::AskUser => {
                let AskArgs { questions } = parse(tool, arguments)?;
                check(&questions)?;
                let answers = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    answers = sink.ask(call_id, &questions) => answers,
                };
                // Answers read in the same batch as a cancel resolve before the cancel is seen.
                let answers = answers.filter(|_| !cancel.is_cancelled());
                asked = (answers.as_deref())
                    .and_then(|answers| approvals::answered(&questions, answers));
                Ok(text_output(answer_text(&questions, answers.as_deref())))
            }
            ToolId::TodoWrite => {
                let TodoArgs { todos } = parse(tool, arguments)?;
                sink.event(Event::Todos(&todos));
                Ok(text_output(TODOS_UPDATED.to_owned()))
            }
            ToolId::ProposePlan => {
                let PlanArgs { plan } = parse(tool, arguments)?;
                if mode != Mode::Plan {
                    return Err(
                        "propose_plan works only in Plan mode. Carry on with the task.".into(),
                    );
                }
                if plan.trim().is_empty() {
                    return Err("The plan is empty.".into());
                }
                sink.event(Event::PlanProposed { plan: &plan });
                Ok(text_output(PLAN_SHOWN.to_owned()))
            }
            _ => Err(format!("{} does not talk to the user", tool.name)),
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
    }
    Ok(())
}

/// The model's result: one `<header>: <answer>` line per question, or [`NOT_ANSWERED`] when
/// the form got no answers.
fn answer_text(questions: &[Question], answers: Option<&[Vec<String>]>) -> String {
    let Some(answers) = answers else {
        return NOT_ANSWERED.to_owned();
    };
    let lines: Vec<String> = questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let answer = match answers.get(index) {
                Some(values) if !values.is_empty() => values.join(", "),
                _ => "(no answer)".to_owned(),
            };
            format!("{}: {answer}", question.header)
        })
        .collect();
    lines.join("\n")
}
