//! Skills and user commands: where they are found, how a prompt runs one, and the lists Ciel
//! sees ("Commands" and "ACP: a turn" in `reference/contract.md`).
//!
//! The ACP layer reads a `Catalog` at each activation of a thread (with `spawn_blocking`, since
//! it reads files), sends `available_commands` in `available_commands_update`, and passes the
//! command text of each prompt to `expand`. `SystemPrompt::read` lists the skills with
//! `skills`, so the list freezes with the thread's prompt. `cielr skills` prints `to_json`.
//!
//! A skill is a folder with a `SKILL.md`, a user command a `<name>.md` file whose text is a
//! prompt template. When 2 share a name, the one from the earlier folder wins, and within a
//! folder the entries are read in file name order, so the same files give the same lists.
//! A name holds only ASCII letters, digits, `.`, `_`, `:` and `-`, and `compact` is the
//! built-in's, so a skill or command with another name is left out. So is one whose file
//! may not load (`guard`), and `expand` checks the file again before it reads it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};

use super::frontmatter::{self, Frontmatter};
use super::guard::Guard;
use super::instructions::{Homes, read_start, real};
use crate::acp::{AvailableCommand, CommandInput};
use crate::identity::NAME;
use crate::limits::{
    COMMANDS_MAX, DESCRIPTION_MAX_CHARS, FOLDER_ENTRIES_MAX, FRONTMATTER_MAX_BYTES,
    LOADED_FILE_MAX_BYTES, SKILLS_MAX,
};

/// The built-in command that compacts the thread. Skills and user commands of that name are
/// left out.
const COMPACT: &str = "compact";
const COMPACT_DESCRIPTION: &str =
    "Compact the conversation, with optional instructions for the summary";
const COMPACT_HINT: &str = "instructions for the summary";

/// The placeholder in a command's template that takes the text after the command's name.
const ARGUMENTS: &str = "$ARGUMENTS";

/// A skill: a folder with a `SKILL.md` that the model reads when a task matches its description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The skill's `SKILL.md`.
    pub path: PathBuf,
}

/// A user command: a file whose text replaces the prompt that names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub description: String,
    /// The frontmatter's `argument-hint`, sent as the command's input hint.
    pub argument_hint: Option<String>,
    pub path: PathBuf,
}

/// A thread's skills, sorted by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skills {
    pub list: Vec<Skill>,
    /// More than `SKILLS_MAX` skills were found, and the rest were left out.
    pub more: bool,
}

/// The skills and user commands a thread in one folder has.
#[derive(Clone, Debug)]
pub struct Catalog {
    /// None is named `compact`.
    pub skills: Skills,
    /// The user's commands, sorted by name. None is named `compact`.
    pub commands: Vec<Command>,
    cwd: PathBuf,
    homes: Homes,
}

/// What `Catalog::expand` made of a prompt's command text.
#[derive(Debug, PartialEq, Eq)]
pub enum Expanded<'a> {
    /// The text names no skill or command, or its file can no longer be read. It reaches the
    /// model as it is.
    Plain,
    /// `/compact`, with the instructions for the summary, empty when there are none. The caller
    /// treats a prompt with attachments as plain text instead.
    Compact(&'a str),
    /// The text that replaces the prompt's: a command's filled template, or a loaded skill.
    Text(String),
}

impl Catalog {
    /// Reads the skills and commands of a thread in `cwd`. Reads files and blocks.
    pub fn read(cwd: &Path, homes: &Homes) -> Catalog {
        let guard = Guard::new(cwd, homes);
        Catalog {
            skills: skills(cwd, homes, &guard),
            commands: commands(cwd, homes, &guard),
            cwd: cwd.to_owned(),
            homes: homes.clone(),
        }
    }

    /// What a prompt's command text asks for. `/compact` compacts. `/<name>` and `$<name>` run
    /// the user command of that name, or else load the skill of that name. Reads the named
    /// file and blocks.
    ///
    /// A command's template replaces the text, with every `$ARGUMENTS` replaced by the text
    /// after the name. A template without `$ARGUMENTS` gets that text appended after
    /// `ARGUMENTS: `, as Claude Code does. An empty template, or one that fills to empty text,
    /// leaves the text `Plain`, so the model never gets an empty message. A skill becomes its `SKILL.md`
    /// without the frontmatter, in a `<skill name=".." path="..">` tag, followed by the text
    /// after the name.
    ///
    /// Call it after the repeat check, which reads the prompt as Ciel sent it. So the text it
    /// returns is never dropped or held as one of Ciel's blocks.
    pub fn expand<'t>(&self, text: &'t str) -> Expanded<'t> {
        let text = text.trim();
        let Some(rest) = text.strip_prefix(['/', '$']) else {
            return Expanded::Plain;
        };
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(name, args)| (name, args.trim_start()));
        if name == COMPACT && text.starts_with('/') {
            return Expanded::Compact(args);
        }
        let guard = || Guard::new(&self.cwd, &self.homes);
        let expanded = if let Some(command) = self.commands.iter().find(|c| c.name == name) {
            loaded_body(&command.path, &guard())
                .filter(|template| !template.is_empty())
                .map(|template| fill(&template, args))
                .filter(|text| !text.trim().is_empty())
        } else if let Some(skill) = self.skills.list.iter().find(|s| s.name == name) {
            loaded_body(&skill.path, &guard()).map(|body| {
                let path = skill.path.display();
                let mut text = format!("<skill name=\"{name}\" path=\"{path}\">\n{body}\n</skill>");
                if !args.is_empty() {
                    text.push_str("\n\n");
                    text.push_str(args);
                }
                text
            })
        } else {
            None
        };
        expanded.map_or(Expanded::Plain, Expanded::Text)
    }

    /// The `availableCommands` of `available_commands_update`: `compact`, the user's commands,
    /// then the skills, each name once.
    pub fn available_commands(&self) -> Vec<AvailableCommand> {
        let mut list = vec![AvailableCommand {
            name: COMPACT.to_owned(),
            description: COMPACT_DESCRIPTION.to_owned(),
            input: Some(CommandInput {
                hint: COMPACT_HINT.to_owned(),
            }),
        }];
        let commands = self.commands.iter().map(|command| AvailableCommand {
            name: command.name.clone(),
            description: command.description.clone(),
            input: command
                .argument_hint
                .clone()
                .map(|hint| CommandInput { hint }),
        });
        let skills = self.skills.list.iter().map(|skill| AvailableCommand {
            name: skill.name.clone(),
            description: skill.description.clone(),
            input: None,
        });
        for entry in commands.chain(skills) {
            if !list.iter().any(|listed| listed.name == entry.name) {
                list.push(entry);
            }
        }
        list
    }

    /// The document `cielr skills --json` prints: every skill, then `compact` and the user's
    /// commands.
    pub fn to_json(&self) -> Value {
        let skills: Vec<Value> = self
            .skills
            .list
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.name,
                    "description": skill.description,
                    "path": skill.path.display().to_string(),
                })
            })
            .collect();
        let compact = json!({"name": COMPACT, "description": COMPACT_DESCRIPTION});
        let commands: Vec<Value> =
            [compact]
                .into_iter()
                .chain(self.commands.iter().map(
                    |command| json!({"name": command.name, "description": command.description}),
                ))
                .collect();
        json!({"skills": skills, "commands": commands})
    }
}

/// The skills of a thread in `cwd`, from `<cielR home>/skills`, `~/.claude/skills`,
/// `~/.agents/skills`, `<cwd>/.claude/skills` and `<cwd>/.agents/skills`, in that order.
/// Reads files and blocks.
pub fn skills(cwd: &Path, homes: &Homes, guard: &Guard) -> Skills {
    let cwd = real(cwd);
    let mut roots = vec![real(&homes.cielr).join("skills")];
    if let Some(user) = &homes.user {
        let user = real(user);
        roots.extend([
            user.join(".claude").join("skills"),
            user.join(".agents").join("skills"),
        ]);
    }
    roots.extend([
        cwd.join(".claude").join("skills"),
        cwd.join(".agents").join("skills"),
    ]);
    let read = |folder: &Path| read_skill(folder, guard);
    let (mut list, more) = collect(&roots, SKILLS_MAX, read, |skill| &skill.name);
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Skills { list, more }
}

/// The user commands of a thread in `cwd`, from `<cielR home>/commands`, `~/.claude/commands`,
/// `<cwd>/.cielr/commands` and `<cwd>/.claude/commands`, in that order. Reads files and blocks.
fn commands(cwd: &Path, homes: &Homes, guard: &Guard) -> Vec<Command> {
    let cwd = real(cwd);
    let mut roots = vec![real(&homes.cielr).join("commands")];
    if let Some(user) = &homes.user {
        roots.push(real(user).join(".claude").join("commands"));
    }
    roots.extend([
        cwd.join(".cielr").join("commands"),
        cwd.join(".claude").join("commands"),
    ]);
    let read = |file: &Path| read_command(file, guard);
    let (mut list, _) = collect(&roots, COMMANDS_MAX, read, |command| &command.name);
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// The items of the entries in `roots`, at most `max` of them, each root's entries in file
/// name order. An item whose name an earlier one has is skipped. The flag says whether an
/// item was left out for `max`. A missing root is skipped. Only the first `FOLDER_ENTRIES_MAX`
/// entries the system lists in a root are read, and a path that is not UTF-8 is skipped,
/// since the prompt could not name it.
pub(super) fn collect<T>(
    roots: &[PathBuf],
    max: usize,
    read: impl Fn(&Path) -> Option<T>,
    name: impl Fn(&T) -> &str,
) -> (Vec<T>, bool) {
    let mut found: Vec<T> = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .take(FOLDER_ENTRIES_MAX)
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_str().is_some())
            .collect();
        paths.sort();
        for path in paths {
            let Some(item) = read(&path) else {
                continue;
            };
            if found.iter().any(|seen| name(seen) == name(&item)) {
                continue;
            }
            if found.len() == max {
                return (found, true);
            }
            found.push(item);
        }
    }
    (found, false)
}

/// The skill in `folder`, if it has a `SKILL.md`. Its name is the frontmatter's, or the
/// folder's when the frontmatter has none.
fn read_skill(folder: &Path, guard: &Guard) -> Option<Skill> {
    let path = folder.join("SKILL.md");
    let (start, _) = read_allowed(&path, FRONTMATTER_MAX_BYTES, guard)?;
    let (mut fields, body) = frontmatter::split(&start);
    let name = match fields.name.take() {
        Some(name) => name,
        None => folder.file_name()?.to_str()?.to_owned(),
    };
    valid_name(&name).then(|| Skill {
        name,
        description: description(&fields, body),
        path,
    })
}

/// The command in `file`, if it is a `.md` file. Its name is the file's name without `.md`.
fn read_command(file: &Path, guard: &Guard) -> Option<Command> {
    if file.extension()? != "md" {
        return None;
    }
    let name = file.file_stem()?.to_str()?.to_owned();
    if !valid_name(&name) {
        return None;
    }
    let (start, _) = read_allowed(file, FRONTMATTER_MAX_BYTES, guard)?;
    let (fields, body) = frontmatter::split(&start);
    Some(Command {
        name,
        description: description(&fields, body),
        argument_hint: fields.argument_hint,
        path: file.to_owned(),
    })
}

/// A name a prompt can run after `/` or `$`: ASCII letters, digits, `.`, `_`, `:` and `-`, and
/// not `compact`, the built-in's. It is safe in the `<skill name="..">` tag as it is.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != COMPACT
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:_-".contains(&b))
}

/// The frontmatter's description, or else the body's first line that has text, without the
/// `#`s of a heading or the `-` of a list item. When the frontmatter is `unclosed`, its
/// `key: value` lines are skipped. Control characters, which a binary file brings, are
/// removed, and the text is cut to `DESCRIPTION_MAX_CHARS`.
fn description(fields: &Frontmatter, body: &str) -> String {
    let mut text = fields.description.clone().unwrap_or_else(|| {
        body.lines()
            .filter(|line| !(fields.unclosed && is_field(line)))
            .map(|line| line.trim_start_matches(['#', '-']).trim())
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned()
    });
    text.retain(|c| !c.is_control());
    if let Some((end, _)) = text.char_indices().nth(DESCRIPTION_MAX_CHARS) {
        text.truncate(end);
    }
    text
}

/// Whether `line` reads as a frontmatter field: `key:` at column 0, the key made of ASCII
/// letters, digits, `_` and `-`.
fn is_field(line: &str) -> bool {
    line.split_once(':').is_some_and(|(key, _)| {
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// A skill's or command's file without its frontmatter, trimmed, with a note at the end when
/// the file is longer than `LOADED_FILE_MAX_BYTES`. `None` when it cannot be read.
fn loaded_body(path: &Path, guard: &Guard) -> Option<String> {
    let (text, cut) = read_allowed(path, LOADED_FILE_MAX_BYTES, guard)?;
    let mut body = frontmatter::split(&text).1.trim().to_owned();
    if cut {
        body.push_str(&format!(
            "\n[{} is longer than {LOADED_FILE_MAX_BYTES} bytes and was cut here. Read it for the rest.]",
            path.display()
        ));
    }
    Some(body)
}

/// The start of `path`, as `read_start` gives it, unless `guard` refuses it.
fn read_allowed(path: &Path, limit: usize, guard: &Guard) -> Option<(String, bool)> {
    if guard.refuses(path) {
        return None;
    }
    read_start(path, limit).ok()
}

/// A command's template with `$ARGUMENTS` filled in.
fn fill(template: &str, args: &str) -> String {
    if template.contains(ARGUMENTS) {
        template.replace(ARGUMENTS, args)
    } else if args.is_empty() {
        template.to_owned()
    } else {
        format!("{template}\n\nARGUMENTS: {args}")
    }
}

/// `cielr skills --json --route <id> --cwd <dir>`, with the arguments after `skills`, in any
/// order. Prints the skills and commands a thread in `<dir>` would have.
pub fn main(args: &[&str]) -> ExitCode {
    let usage = || {
        eprintln!("usage: {NAME} skills --json --route <id> --cwd <dir>");
        ExitCode::from(2)
    };
    let (mut json, mut route, mut cwd) = (false, None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--json" => json = true,
            "--route" => route = args.next(),
            "--cwd" => cwd = args.next(),
            _ => return usage(),
        }
    }
    let (true, Some(route), Some(cwd)) = (json, route, cwd) else {
        return usage();
    };
    // The route ids of `reference/contract.md`. They move next to the other route names once
    // a route type exists.
    if !["claude", "chatgpt", "anthropic", "openai"].contains(route) {
        eprintln!("{NAME} skills: unknown route {route}");
        return ExitCode::from(2);
    }
    let cwd = Path::new(cwd);
    if !cwd.is_dir() {
        eprintln!("{NAME} skills: {} is not a folder", cwd.display());
        return ExitCode::FAILURE;
    }
    let homes = match Homes::detect() {
        Ok(homes) => homes,
        Err(error) => {
            eprintln!("{NAME} skills: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", Catalog::read(cwd, &homes).to_json());
    ExitCode::SUCCESS
}
