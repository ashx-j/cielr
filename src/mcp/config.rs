//! The user's own MCP servers: `<cielR home>/mcp.json` and `<cwd>/.cielr/mcp.json`, in the format
//! of Claude Code's `.mcp.json`, what the user approved of the second one, and the tool lists of
//! stdio servers ("The user's MCP servers" in `reference/contract.md`).
//!
//! A repository brings the second file, so anyone may have written it. Each of its servers has
//! a `question` that the user has to answer before cielR starts or contacts it.
//!
//! Everything here blocks on the file system. A file or server that cannot be used is left out
//! with a warning, which never quotes a value of the file: any of them may be a secret.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use reqwest::Url;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::client::Tool;
use super::stdio::{ServerCommand, is_withheld};
use super::toolbox::{CIEL, SEARCH, namespace};
use super::warn;
use crate::auth::store::rename_retrying;
use crate::engine::new_id;
use crate::identity::{HOME_DIR, NAME};
use crate::limits::{
    MCP_CONFIG_MAX_BYTES, MCP_LIST_MAX_BYTES, MCP_QUESTION_MAX_CHARS, MCP_SERVERS_MAX,
};
use crate::prompt::environment::checkout;
use crate::prompt::repeats::hash;
use crate::session::{private_dir, private_file};
use crate::tools::real;

const FILE: &str = "mcp.json";

/// The approvals in cielR's folder: `Entry::key` to a line that says what it is, for a person
/// who takes one back.
const APPROVED: &str = "mcp-approved.json";

/// The folder in cielR's that holds the tool list of each stdio server, by `Entry::key`.
const LISTS: &str = "mcp-tools";

/// One usable server of the user's.
pub struct Entry {
    pub name: String,
    pub namespace: String,
    pub target: Target,
    /// A hash of where the entry counts and all it says. Any change makes another server of it.
    pub key: String,
    /// Set for a server of a project's file: what starting it would do.
    pub question: Option<String>,
}

pub enum Target {
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
    Stdio(ServerCommand),
}

/// The servers of both files by namespace. The project's wins one that both name. `variable`
/// gives an environment variable.
pub fn read(home: &Path, cwd: &Path, variable: &dyn Fn(&str) -> Option<String>) -> Vec<Entry> {
    let own = home.join(FILE);
    let project = cwd.join(HOME_DIR).join(FILE);
    let mut servers = BTreeMap::new();
    let mut add = |file: &Path, scope: &str, project: bool| {
        for (name, value) in servers_of(file) {
            match entry(&name, &value, cwd, scope, project, variable) {
                Ok(entry) => drop(servers.insert(entry.namespace.clone(), entry)),
                Err(why) => warn(&format!(
                    "leaving out MCP server {name:?} of {}: {why}",
                    file.display()
                )),
            }
        }
    };
    add(&own, "user", false);
    // In the home folder both are one file, which is the user's own.
    if real(&own) != real(&project) {
        add(&project, &checkout(cwd).to_string_lossy(), true);
    }
    if servers.len() > MCP_SERVERS_MAX {
        warn(&format!(
            "using {MCP_SERVERS_MAX} of {} MCP servers",
            servers.len()
        ));
    }
    let mut servers: Vec<Entry> = servers.into_values().collect();
    if servers.len() > MCP_SERVERS_MAX {
        // A project cannot push out the user's own.
        servers.sort_by_key(|entry| entry.question.is_some());
        servers.truncate(MCP_SERVERS_MAX);
    }
    servers
}

/// The entries of one file, none when it is missing or unusable.
fn servers_of(path: &Path) -> Map<String, Value> {
    #[derive(Deserialize)]
    struct Servers {
        #[serde(rename = "mcpServers", default)]
        servers: Map<String, Value>,
    }
    let bytes = match read_file(path, MCP_CONFIG_MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Map::new(),
        Err(error) => {
            warn(&format!("leaving out {}: {error}", path.display()));
            return Map::new();
        }
    };
    match serde_json::from_slice::<Servers>(&bytes) {
        Ok(file) => file.servers,
        Err(error) => {
            // serde's own message quotes the value it did not expect.
            warn(&format!(
                "leaving out {}: line {}, column {} is not what an mcp.json has there",
                path.display(),
                error.line(),
                error.column()
            ));
            Map::new()
        }
    }
}

/// The bytes of a regular file of at most `max` bytes. A FIFO or a device could block forever.
fn read_file(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)?;
    match bytes.len() > max {
        true => Err(io::Error::other(format!("it is larger than {max} bytes"))),
        false => Ok(bytes),
    }
}

fn entry(
    name: &str,
    value: &Value,
    cwd: &Path,
    scope: &str,
    project: bool,
    variable: &dyn Fn(&str) -> Option<String>,
) -> Result<Entry, String> {
    #[derive(Deserialize)]
    struct Fields {
        #[serde(rename = "type")]
        kind: Option<String>,
        command: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        url: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    }

    let namespace = namespace(name)
        // Ciel's tools run without asking, so nothing of the user's may pass for them.
        .filter(|namespace| ![CIEL, NAME, SEARCH].contains(&&*namespace.to_lowercase()))
        .ok_or_else(|| format!("{CIEL}, {NAME}, {SEARCH} and an empty name are taken"))?;
    let fields: Fields = serde_json::from_value(value.clone())
        .map_err(|_| "a field has the wrong type".to_owned())?;
    let mut variables = Variables {
        get: variable,
        used: BTreeSet::new(),
    };
    let mut expand = |pairs: &BTreeMap<String, String>| -> Result<Vec<_>, String> {
        (pairs.iter())
            .map(|(name, value)| Ok((name.clone(), variables.expand(value)?)))
            .collect()
    };
    let (env, headers) = (expand(&fields.env)?, expand(&fields.headers)?);
    let mut question = format!("This project's {HOME_DIR}/{FILE} has an MCP server {name:?}. ");
    // With their values: one such as `npm_config_registry` decides what a harmless command runs.
    let pairs = |pairs: &BTreeMap<String, String>, between: &str| -> String {
        (pairs.iter())
            .map(|(name, value)| format!("\n{}{between}{}", shown(name), shown(value)))
            .collect()
    };
    let kind = fields.kind.as_deref();
    let target = match (kind, &fields.command, &fields.url) {
        (None | Some("stdio"), Some(command), _) => {
            let words = [command].into_iter().chain(&fields.args);
            let words: Vec<String> = words.map(|word| shown(word)).collect();
            let _ = write!(
                question,
                "To use it, cielR runs this command with your rights:\n\n{}",
                words.join(" ")
            );
            if !env.is_empty() {
                let _ = write!(question, "\n\nIt sets:\n{}", pairs(&fields.env, "="));
            }
            if let Some((name, _)) = env.iter().find(|(name, _)| is_withheld(name)) {
                return Err(format!("no MCP server gets the variable {name}"));
            }
            Target::Stdio(ServerCommand {
                program: variables.expand(command)?,
                args: (fields.args.iter())
                    .map(|arg| variables.expand(arg))
                    .collect::<Result<_, _>>()?,
                env,
                cwd: cwd.to_owned(),
            })
        }
        (None | Some("http" | "streamable-http"), _, Some(url)) => {
            let _ = write!(
                question,
                "To use it, cielR sends requests to this address:\n\n{}",
                shown(url)
            );
            if !headers.is_empty() {
                let sent = pairs(&fields.headers, ": ");
                let _ = write!(question, "\n\nIt sends the headers:\n{sent}");
            }
            let url = variables.expand(url)?;
            let signs_in = |url: Url| !url.username().is_empty() || url.password().is_some();
            if project && Url::parse(&url).is_ok_and(signs_in) {
                return Err(
                    "its address has a name before the host, which looks like one".to_owned(),
                );
            }
            Target::Http { url, headers }
        }
        (Some(kind), ..) if !["stdio", "http", "streamable-http"].contains(&kind) => {
            return Err("cielR has no servers of its type, only stdio and http".to_owned());
        }
        _ => return Err("it has no command and no url".to_owned()),
    };
    if !variables.used.is_empty() {
        let used: Vec<&str> = variables.used.iter().map(String::as_str).collect();
        let _ = write!(
            question,
            "\n\nIt gets the value of your {}.",
            used.join(", ")
        );
    }
    if project && question.chars().count() > MCP_QUESTION_MAX_CHARS {
        return Err("it is too long to show you before it starts".to_owned());
    }
    Ok(Entry {
        name: name.to_owned(),
        namespace,
        target,
        key: hash(&json!([scope, name, value]).to_string()),
        question: project.then_some(question),
    })
}

/// A word of an entry as the user reads it. One with a space or a character that is not plain
/// ASCII is quoted, with those escaped, so it cannot pass for something else.
fn shown(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-+./:=@%,?&${}~#".contains(c);
    match !word.is_empty() && word.chars().all(plain) {
        true => word.to_owned(),
        false => format!("\"{}\"", word.escape_default()),
    }
}

/// Fills in `${NAME}` and `${NAME:-default}`, as Claude Code does.
struct Variables<'v> {
    get: &'v dyn Fn(&str) -> Option<String>,
    /// The names of those that were set.
    used: BTreeSet<String>,
}

impl Variables<'_> {
    fn expand(&mut self, text: &str) -> Result<String, String> {
        let (mut filled, mut rest) = (String::new(), text);
        while let Some((before, after)) = rest.split_once("${") {
            filled.push_str(before);
            let Some((inner, behind)) = after.split_once('}') else {
                filled.push_str("${");
                rest = after;
                continue;
            };
            let (name, default) = match inner.split_once(":-") {
                Some((name, default)) => (name, Some(default)),
                None => (inner, None),
            };
            if is_withheld(name) {
                return Err(format!("no MCP server gets the variable {name}"));
            }
            let value = (self.get)(name).filter(|value| !value.is_empty());
            match (value, default) {
                (Some(value), _) => {
                    self.used.insert(name.to_owned());
                    filled.push_str(&value);
                }
                (None, Some(default)) => filled.push_str(default),
                (None, None) => return Err(format!("the variable {name:?} is not set")),
            }
            rest = behind;
        }
        filled.push_str(rest);
        Ok(filled)
    }
}

/// Whether the user approved the server with this key for good.
pub fn is_approved(home: &Path, key: &str) -> bool {
    approvals(home).contains_key(key)
}

fn approvals(home: &Path) -> Map<String, Value> {
    (read_file(&home.join(APPROVED), MCP_CONFIG_MAX_BYTES).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Remembers the user's approval of the server `name` for the project in `cwd`.
pub fn approve(home: &Path, cwd: &Path, name: &str, key: &str) -> io::Result<()> {
    let mut approved = approvals(home);
    let what = format!("{name} in {}", checkout(cwd).display());
    approved.insert(key.to_owned(), Value::String(what));
    write(home, APPROVED, &serde_json::to_vec_pretty(&approved)?)
}

/// The tools the stdio server with this key listed when it last started.
pub fn listed(home: &Path, key: &str) -> Option<Vec<Tool>> {
    let bytes = read_file(&home.join(LISTS).join(key), 2 * MCP_LIST_MAX_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Keeps a tool list for the next session. Without it that session starts the server to list.
pub fn keep_list(home: &Path, key: &str, tools: &[Tool]) {
    let written = (serde_json::to_vec(tools).map_err(io::Error::from))
        .and_then(|bytes| write(&home.join(LISTS), key, &bytes));
    if let Err(error) = written {
        warn(&format!("could not keep an MCP server's tools: {error}"));
    }
}

/// Replaces a file in `dir` at once, so a reader never sees half of it.
fn write(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    private_dir(dir)?;
    let temp: PathBuf = dir.join(format!("{name}.{}", new_id()));
    let mut options = private_file();
    let written = (options.write(true).create_new(true).open(&temp))
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| rename_retrying(&temp, &dir.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}
