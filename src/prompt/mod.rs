//! The system prompt of the native routes (base prompt, then the global instruction file, then
//! the project's), the environment item, and the repeat check for Ciel's instruction blocks.
//! Skills and user commands join in phase 2.
//!
//! Instructions are read at a thread's first prompt and at each compaction, never otherwise
//! ("Architecture" in `PLAN.md`). `SystemPrompt::read` is the only function that reads them. The
//! engine calls it at those moments, and for a fork into another cwd, and writes the text into
//! the session log's `prefix`. A resume and a fork into the same cwd take the text back from the
//! log with `SystemPrompt::frozen`, so a changed `AGENTS.md` never changes a running thread's
//! bytes.
//!
//! `SystemPrompt::read`, `environment::environment` and `environment::git_head` read files and
//! block. The engine runs them with `spawn_blocking`.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "forks (`SystemPrompt::frozen`) and the repeat check join in phase 2"
    )
)]

pub mod environment;
pub mod instructions;
pub mod repeats;
#[cfg(test)]
mod tests;

use std::path::Path;

use instructions::{Cut, Homes, InstructionFile};

use crate::limits::{INSTRUCTION_FILE_MAX_BYTES, INSTRUCTION_FILES_MAX_BYTES};

/// The base prompt every native-route thread starts with.
const BASE: &str = include_str!("base.md");

/// A thread's system prompt, as the exact text the engine sends and the session log keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemPrompt(String);

impl SystemPrompt {
    /// Reads the instruction files for a thread in `cwd` and builds the prompt. Call it only at
    /// a thread's first prompt, at a compaction, and for a fork into another cwd. The same
    /// files give the same bytes.
    pub fn read(cwd: &Path, homes: &Homes) -> SystemPrompt {
        let global = instructions::global(homes);
        let mut project = instructions::project(cwd);
        // A repository in the home folder can hold the global file too. It goes in once.
        if let Some(global) = &global {
            project.retain(|file| file.path != global.path);
        }
        let mut files: Vec<_> = global
            .map(|file| ("user_instructions", file))
            .into_iter()
            .chain(
                project
                    .into_iter()
                    .map(|file| ("project_instructions", file)),
            )
            .collect();
        instructions::cap_total(files.iter_mut().map(|(_, file)| file));
        SystemPrompt(render(&files))
    }

    /// The prompt a thread's log holds, for a resume or a fork into the same cwd. Reads no file.
    pub fn frozen(text: String) -> SystemPrompt {
        SystemPrompt(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The base prompt, then each file in its own tag with its path, with a note when its text was
/// cut. The user's file is `user_instructions` and a project file `project_instructions`.
fn render(files: &[(&str, InstructionFile)]) -> String {
    let mut prompt = BASE.trim_end().to_owned();
    for (tag, file) in files {
        let path = file.path.display();
        prompt.push_str(&format!("\n\n<{tag} path=\"{path}\">\n"));
        if !file.text.is_empty() {
            prompt.push_str(&file.text);
            prompt.push('\n');
        }
        match file.cut {
            Some(Cut::File) => prompt.push_str(&format!(
                "[The file is longer than {INSTRUCTION_FILE_MAX_BYTES} bytes and was cut here. Read it for the rest.]\n"
            )),
            Some(Cut::Total) => prompt.push_str(&format!(
                "[The instruction files together are longer than {INSTRUCTION_FILES_MAX_BYTES} bytes, so this one was cut here. Read it for the rest.]\n"
            )),
            None => {}
        }
        prompt.push_str(&format!("</{tag}>"));
    }
    prompt
}
