//! The system prompt of the native routes (base prompt, then the global instruction file, then
//! the project's, then the list of skills), the environment item, the repeat check for Ciel's
//! instruction blocks, and skills and user commands (`catalog`).
//!
//! Instructions and the skill list are read at a thread's first prompt and at each compaction,
//! never otherwise ("Architecture" in `PLAN.md`). `SystemPrompt::read` is the only function
//! that reads them for the prompt. The
//! engine calls it at those moments, and for a fork into another cwd, and writes the text into
//! the session log's `prefix`. A resume and a fork into the same cwd take the text back from the
//! log with `SystemPrompt::frozen`, so a changed `AGENTS.md` never changes a running thread's
//! bytes.
//!
//! `SystemPrompt::read`, `catalog::Catalog::read`, `catalog::Catalog::expand`,
//! `environment::environment` and `environment::git_head` read files and block. Their callers
//! run them with `spawn_blocking`.

pub mod catalog;
pub mod environment;
mod frontmatter;
mod guard;
pub mod instructions;
pub mod repeats;
#[cfg(test)]
mod tests;

use std::path::Path;

use catalog::Skills;
use guard::Guard;
use instructions::{Cut, Homes, InstructionFile};

use crate::limits::{
    INSTRUCTION_FILE_MAX_BYTES, INSTRUCTION_FILES_MAX_BYTES, SKILLS_LIST_MAX_BYTES,
};
use crate::mcp::warn;

/// Why `guard` keeps a file from loading.
const WHY_NOT_LOADED: &str = "Such a file may not lead to private data, or out of the project to a file whose name does not end in .md.";

/// The title and description of the notice that tells the user of the files in `not_loaded` that are
/// not in `told`, and adds them there. `None` without any.
pub fn not_loaded_notice(
    not_loaded: &[String],
    told: &mut Vec<String>,
) -> Option<(&'static str, String)> {
    let new = not_loaded.iter().filter(|file| !told.contains(file));
    let new: Vec<String> = new.cloned().collect();
    if new.is_empty() {
        return None;
    }
    let description = format!("{}. {WHY_NOT_LOADED}", new.join(", "));
    told.extend(new);
    Some(("Instruction or skill files were left out", description))
}

/// The base prompt every native-route thread starts with.
const BASE: &str = include_str!("base.md");

/// A thread's system prompt, as the exact text the engine sends and the session log keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemPrompt {
    text: String,
    /// The files that may not load (`guard`), of those the text would have been made from.
    not_loaded: Vec<String>,
}

impl SystemPrompt {
    /// Reads the instruction files and skills for a thread in `cwd` and builds the prompt. Call it only at
    /// a thread's first prompt, at a compaction, and for a fork into another cwd. The same
    /// files give the same bytes.
    pub fn read(cwd: &Path, homes: &Homes) -> SystemPrompt {
        let guard = Guard::new(cwd, homes);
        let global = instructions::global(homes, &guard);
        let mut project = instructions::project(cwd, &guard);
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
        let text = render(&files, &catalog::skills(cwd, homes, &guard));
        let not_loaded = guard.into_refused();
        for file in &not_loaded {
            warn(&format!("leaving out {file}. {WHY_NOT_LOADED}"));
        }
        SystemPrompt { text, not_loaded }
    }

    /// The prompt a thread's log holds, for a resume or a fork into the same cwd. Reads no file.
    pub fn frozen(text: String) -> SystemPrompt {
        SystemPrompt {
            text,
            not_loaded: Vec::new(),
        }
    }

    /// The prompt of a thread offered no tools, such as a `cielr run --print` that writes a
    /// title or a commit message. It gives no tool advice and reads no instruction file.
    pub fn plain() -> SystemPrompt {
        SystemPrompt::frozen(include_str!("plain.md").trim_end().to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The files that were left out because of where they lead.
    pub fn not_loaded(&self) -> &[String] {
        &self.not_loaded
    }
}

/// The instruction files' part of a system prompt `SystemPrompt::read` built, as the Auto
/// reviewer gets it. `None` for a prompt without files, or one built from another base prompt.
pub fn instructions(system_prompt: &str) -> Option<&str> {
    let rest = system_prompt.strip_prefix(BASE.trim_end())?;
    let files = rest.split("\n\n<skills>\n").next().unwrap_or(rest).trim();
    (!files.is_empty()).then_some(files)
}

/// The base prompt, then each file in its own tag with its path, with a note when its text was
/// cut, then the skills. The user's file is `user_instructions` and a project file
/// `project_instructions`.
fn render(files: &[(&str, InstructionFile)], skills: &Skills) -> String {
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
    render_skills(&mut prompt, skills);
    prompt
}

/// The `<skills>` block: one line per skill with its description and file, in name order, until
/// the lines pass `SKILLS_LIST_MAX_BYTES`. None without skills.
fn render_skills(prompt: &mut String, skills: &Skills) {
    if skills.list.is_empty() {
        return;
    }
    prompt.push_str(
        "\n\n<skills>\nA skill holds instructions for one kind of task. When a task matches a skill's description, read its file before you start and follow it.\n",
    );
    let mut left = SKILLS_LIST_MAX_BYTES;
    let mut more = skills.more;
    for skill in &skills.list {
        let path = skill.path.display();
        let line = match skill.description.as_str() {
            "" => format!("- {} ({path})\n", skill.name),
            description => format!("- {}: {description} ({path})\n", skill.name),
        };
        if line.len() > left {
            more = true;
            break;
        }
        left -= line.len();
        prompt.push_str(&line);
    }
    if more {
        prompt.push_str("[More skills exist. Only these are listed.]\n");
    }
    prompt.push_str("</skills>");
}
