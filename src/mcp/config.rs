//! The user's own MCP servers: `<cielR home>/mcp.json` and `<cwd>/.cielr/mcp.json`, in the format
//! of Claude Code's `.mcp.json`, the servers a client other than Ciel sent, what the user approved of the second one, and the tool lists of
//! stdio servers ("The user's MCP servers" in `reference/contract.md`).
//!
//! A repository brings the second file, so anyone may have written it. Each of its servers has
//! a `question` that the user has to answer before cielR starts or contacts it.
//!
//! A server of the first file starts without a question, so nothing of the repository may decide
//! what it runs. npx, uvx and `python -m` look for code in the folder they start in, so it starts
//! in the empty folder `RUN`, unless its entry names another `cwd`.
//!
//! Everything here blocks on the file system. A file or server that cannot be used is left out
//! with a warning, which never quotes a value of the file: any of them may be a secret.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use super::client::Tool;
use super::stdio::{ServerCommand, is_withheld};
use super::toolbox::{CIEL, SEARCH, namespace};
use super::warn;
use crate::auth::store::rename_retrying;
use crate::engine::new_id;
use crate::http::Url;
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

/// The folder in cielR's that holds the tool list of each stdio server, by `Entry::list`.
const LISTS: &str = "mcp-tools";

/// The empty folder in cielR's that the user's own servers start in.
const RUN: &str = "mcp-run";

/// Stands for the thread's folder in `cwd`, `args` and `env` of the user's own file. A plain
/// `PROJECT` may be a variable of the user's.
const PROJECT: &str = "CIELR_PROJECT";

/// One usable server of the user's.
pub struct Entry {
    pub name: String,
    pub namespace: String,
    pub target: Target,
    /// A hash of where the entry counts and all it says. Any change makes another server of it.
    pub key: String,
    /// The file of its tool list, the same for every `key` the server ever has.
    pub list: String,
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

/// The servers of both files and those a client `sent`, the user's own first. One with the name of an
/// earlier one is left out, also when cielR cannot use that. `variable` gives an environment variable.
pub fn read(
    home: &Path,
    cwd: &Path,
    sent: Vec<(String, Value)>,
    variable: &dyn Fn(&str) -> Option<String>,
) -> Vec<Entry> {
    let own = home.join(FILE);
    let project = cwd.join(HOME_DIR).join(FILE);
    let mut servers = Vec::new();
    // By namespace in small letters: what a warning calls the server that has it.
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    let mut add = |entries: Vec<(String, Value)>, from: &str, scope: Scope<'_>| {
        for (name, value) in entries {
            let key = namespace(&name).map(|namespace| namespace.to_lowercase());
            let made = match key.as_ref().and_then(|key| taken.get(key)) {
                Some(first) => Err(format!("{first} has its name")),
                None => entry(&name, &value, cwd, &scope, variable),
            };
            let whose = match scope {
                Scope::User { .. } => "your own server",
                Scope::Client { .. } => "the client's server",
                Scope::Project { .. } => "the project's server",
            };
            if let Some(key) = key {
                taken.entry(key).or_insert(format!("{whose} {name:?}"));
            }
            match made {
                Ok(entry) => servers.push(entry),
                Err(why) => warn(&format!("leaving out MCP server {name:?} of {from}: {why}")),
            }
        }
    };
    let shown = |file: &Path| file.display().to_string();
    add(servers_of(&own), &shown(&own), Scope::User { home });
    // Before the project's, which could take their names else.
    add(sent, "the client", Scope::Client { home });
    let missing = |file: &Path| {
        fs::metadata(file).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    // In the home folder both are one file, which is the user's own.
    if !missing(&project) && real(&own) != real(&project) {
        let checkout = checkout(cwd).to_string_lossy().into_owned();
        let scope = Scope::Project { checkout };
        add(servers_of(&project), &shown(&project), scope);
    }
    if servers.len() > MCP_SERVERS_MAX {
        warn(&format!(
            "using {MCP_SERVERS_MAX} of {} MCP servers",
            servers.len()
        ));
    }
    // The user's own come first, so a project cannot push them out.
    servers.truncate(MCP_SERVERS_MAX);
    servers
}

/// Where an entry comes from.
enum Scope<'a> {
    User {
        /// cielR's folder.
        home: &'a Path,
    },
    /// The client sent it, and has filled in its variables. The user set it up there, so the rest is
    /// as in the user's own file.
    Client { home: &'a Path },
    Project {
        /// What an approval counts for.
        checkout: String,
    },
}

/// The entries of one file in its order, none when it is missing or unusable.
fn servers_of(path: &Path) -> Vec<(String, Value)> {
    #[derive(Deserialize)]
    struct Servers {
        #[serde(rename = "mcpServers", default, deserialize_with = "in_order")]
        servers: Vec<(String, Value)>,
    }
    let bytes = match read_file(path, MCP_CONFIG_MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warn(&format!("leaving out {}: {error}", path.display()));
            return Vec::new();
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
            Vec::new()
        }
    }
}

/// Reads an object's fields in the order of the file. serde_json's `Map` sorts them.
fn in_order<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<(String, Value)>, D::Error> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<(String, Value)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut fields = Vec::new();
            while let Some(field) = map.next_entry()? {
                fields.push(field);
            }
            Ok(fields)
        }
    }
    from.deserialize_map(Fields)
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
    scope: &Scope<'_>,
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
        cwd: Option<String>,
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
    let project = matches!(scope, Scope::Project { .. });
    let mut variables = Variables {
        get: match scope {
            Scope::Client { .. } => None,
            _ => Some(variable),
        },
        project: None,
        used: BTreeSet::new(),
    };
    let expand = |variables: &mut Variables, pairs: &BTreeMap<String, String>| {
        (pairs.iter())
            .map(|(name, value)| Ok((name.clone(), variables.expand(value)?)))
            .collect::<Result<Vec<_>, String>>()
    };
    let mut question = format!(
        "This project's {HOME_DIR}/{FILE} has an MCP server {}. ",
        shown(name)
    );
    // With their values: one such as `npm_config_registry` decides what a harmless command runs.
    let pairs = |pairs: &BTreeMap<String, String>, between: &str| -> String {
        (pairs.iter())
            .map(|(name, value)| format!("\n{}{between}{}", shown(name), shown(value)))
            .collect()
    };
    let kind = fields.kind.as_deref();
    // What the entry does with the variables it reads.
    let (gives, to);
    let target = match (kind, &fields.command, &fields.url) {
        (None | Some("stdio"), Some(command), _) => {
            let words = [command].into_iter().chain(&fields.args);
            let words: Vec<String> = words.map(|word| shown(word)).collect();
            let _ = write!(
                question,
                "To use it, cielR runs this command with your rights:\n\n{}",
                words.join(" ")
            );
            if !fields.env.is_empty() {
                let _ = write!(question, "\n\nIt sets:\n{}", pairs(&fields.env, "="));
            }
            if let Some(name) = fields.env.keys().find(|name| is_withheld(name)) {
                return Err(format!("no MCP server gets the variable {name}"));
            }
            let program = variables.expand(command)?;
            variables.project = (!project).then_some(cwd);
            (gives, to) = ("gives", "this command".to_owned());
            Target::Stdio(ServerCommand {
                program: program_of(&program, project.then_some(cwd))?,
                args: (fields.args.iter())
                    .map(|arg| variables.expand(arg))
                    .collect::<Result<_, _>>()?,
                env: expand(&mut variables, &fields.env)?,
                cwd: match (scope, &fields.cwd) {
                    (Scope::Project { .. }, None) => cwd.to_owned(),
                    (Scope::Project { .. }, Some(_)) => {
                        return Err(
                            "a project's server starts in the project and takes no cwd".to_owned()
                        );
                    }
                    (Scope::User { home } | Scope::Client { home }, None) => {
                        let run = home.join(RUN);
                        private_dir(&run).map_err(|error| {
                            format!("cielR cannot make {}: {error}", run.display())
                        })?;
                        run
                    }
                    (Scope::User { .. } | Scope::Client { .. }, Some(folder)) => {
                        Some(PathBuf::from(variables.expand(folder)?))
                            .filter(|folder| folder.is_absolute())
                            .ok_or("its cwd is not an absolute path")?
                    }
                },
                project: cwd.to_owned(),
            })
        }
        (None | Some("http" | "streamable-http"), _, Some(url)) => {
            let _ = write!(
                question,
                "To use it, cielR sends requests to this address:\n\n{}",
                shown(url)
            );
            if !fields.headers.is_empty() {
                let sent = pairs(&fields.headers, ": ");
                let _ = write!(question, "\n\nIt sends the headers:\n{sent}");
            }
            // The host only when the file has it as it is: a variable's value stays out of the form.
            let written = Url::parse(url).ok();
            let url = variables.expand(url)?;
            let address = Url::parse(&url).map_err(|_| "its url is no address".to_owned())?;
            if project && address.credentials().is_some() {
                return Err(
                    "its address has a name before the host, which looks like one".to_owned(),
                );
            }
            let host = (written.as_ref().map(Url::host)).filter(|host| address.host() == *host);
            (gives, to) = ("sends", host.unwrap_or("this address").to_owned());
            Target::Http {
                url,
                headers: expand(&mut variables, &fields.headers)?,
            }
        }
        (Some(kind), ..) if !["stdio", "http", "streamable-http"].contains(&kind) => {
            return Err("cielR has no servers of its type, only stdio and http".to_owned());
        }
        _ => return Err("it has no command and no url".to_owned()),
    };
    if !variables.used.is_empty() {
        let used: Vec<String> = variables.used.iter().map(|name| shown(name)).collect();
        let _ = write!(question, "\n\nIt {gives} your {} to {to}.", used.join(", "));
    }
    let scope = match scope {
        Scope::User { .. } => "user",
        Scope::Client { .. } => "client",
        Scope::Project { checkout } => checkout,
    };
    if project && question.chars().count() > MCP_QUESTION_MAX_CHARS {
        return Err("it is too long to show you before it starts".to_owned());
    }
    Ok(Entry {
        name: name.to_owned(),
        namespace,
        target,
        key: hash(&json!([scope, name, value]).to_string()),
        list: hash(&json!([scope, name]).to_string()),
        question: project.then_some(question),
    })
}

/// The program `command` names: an absolute path, or a bare name to look up on `PATH`. Another
/// relative one is in `project`, and refused without one: the user's own file never means a
/// program of whatever project a thread is in.
fn program_of(command: &str, project: Option<&Path>) -> Result<PathBuf, String> {
    let program = Path::new(command);
    let mut parts = program.components();
    if let (Some(Component::Normal(_)), None) = (parts.next(), parts.next()) {
        return Ok(program.to_owned());
    }
    let program = project.map_or(program.to_owned(), |project| project.join(program));
    (program.is_absolute().then_some(program))
        .ok_or_else(|| "its command is neither a name nor an absolute path".to_owned())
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

type ReadVariable<'v> = dyn Fn(&str) -> Option<String> + 'v;

/// Fills in `${NAME}` and `${NAME:-default}`, as Claude Code does.
struct Variables<'v> {
    /// `None` leaves every text as it is.
    get: Option<&'v ReadVariable<'v>>,
    /// What `PROJECT` stands for, where an entry may use it.
    project: Option<&'v Path>,
    /// The names of all it read, also of those that were not set: they may be by the next start.
    used: BTreeSet<String>,
}

impl Variables<'_> {
    fn expand(&mut self, text: &str) -> Result<String, String> {
        let Some(get) = self.get else {
            return Ok(text.to_owned());
        };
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
            let value = match self.project.filter(|_| name == PROJECT) {
                Some(project) => Some(project.to_string_lossy().into_owned()),
                None => {
                    self.used.insert(name.to_owned());
                    get(name).filter(|value| !value.is_empty())
                }
            };
            match (value, default) {
                (Some(value), _) => filled.push_str(&value),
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

/// What a server listed, as the entry with this key.
#[derive(Deserialize, Serialize)]
struct List<'a> {
    key: Cow<'a, str>,
    tools: Cow<'a, [Tool]>,
}

/// The tools the stdio server with this list and key listed when it last started.
pub fn listed(home: &Path, list: &str, key: &str) -> Option<Vec<Tool>> {
    let bytes = read_file(&home.join(LISTS).join(list), 2 * MCP_LIST_MAX_BYTES).ok()?;
    let kept: List = serde_json::from_slice(&bytes).ok()?;
    (kept.key == key).then(|| kept.tools.into_owned())
}

/// Keeps a tool list for the next session, in place of the one of an earlier entry. Without it
/// that session starts the server to list.
pub fn keep_list(home: &Path, list: &str, key: &str, tools: &[Tool]) {
    let kept = List {
        key: key.into(),
        tools: tools.into(),
    };
    let written = (serde_json::to_vec(&kept).map_err(io::Error::from))
        .and_then(|bytes| write(&home.join(LISTS), list, &bytes));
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
