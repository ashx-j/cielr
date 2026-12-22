//! The values cielR gives an MCP server and shows nobody else.

use std::borrow::Cow;
use std::cmp::Reverse;

use reqwest::Url;
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};

/// Shorter values, such as `1` or `true`, are no secrets, and hiding them would garble a message.
const MIN_BYTES: usize = 8;

/// A value under a harmless name is a credential from this length on, if it has digits and letters.
const RANDOM_MIN_BYTES: usize = 16;

/// What a word of a credential's name is, or ends with (`accessToken`).
const CREDENTIAL_WORDS: [&str; 12] = [
    "auth",
    "cookie",
    "key",
    "keys",
    "pass",
    "passphrase",
    "pwd",
    "secrets",
    "session",
    "tokens",
    "dsn",
    "pat",
];
const CREDENTIAL_ENDINGS: [&str; 9] = [
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "credentials",
    "authorization",
    "apikey",
    "accesskey",
];

const BETWEEN_PARTS: &str = "=&?/@:,;";

/// What cielR takes out of the texts of a server. A server may repeat only the token of
/// `Bearer <token>` or `--key=<token>`, so each value counts whole and in parts.
#[derive(Default)]
pub struct Secrets {
    /// Every header, argument, variable and URL of the entry, for errors and warnings.
    all: Vec<String>,
    /// Those that are credentials, for a tool's result and definition. The others, such as the
    /// folder of a file server or the address of an issue tracker, are what its results are about.
    credentials: Vec<String>,
}

impl Secrets {
    /// Of a server's values, each with the name it has in the entry, or none.
    pub fn of<'a>(values: impl IntoIterator<Item = (&'a str, &'a str)>) -> Secrets {
        let (mut all, mut credentials) = (Vec::new(), Vec::new());
        for (name, value) in values {
            all.extend(whole_and_parts(value));
            credentials.extend(credentials_in(name, value));
        }
        // As they are inside a JSON text.
        let escaped: Vec<String> = (credentials.iter())
            .flat_map(|secret| {
                let json = Value::from(secret.as_str()).to_string();
                let json = json[1..json.len() - 1].to_owned();
                [json.replace('/', "\\/"), json]
            })
            .collect();
        credentials.extend(escaped);
        Secrets {
            all: sorted(all),
            credentials: sorted(credentials),
        }
    }

    /// `text` without any value of the entry.
    pub fn hide(&self, text: &str) -> String {
        without(&self.all, text).into_owned()
    }

    /// `text` without the credentials of the entry.
    pub fn hide_credentials(&self, text: String) -> String {
        match without(&self.credentials, &text) {
            Cow::Borrowed(_) => text,
            Cow::Owned(hidden) => hidden,
        }
    }

    /// `json` without the credentials of the entry, byte for byte the same when it has none.
    pub fn hide_credentials_in(&self, json: Box<RawValue>) -> Box<RawValue> {
        let Ok(mut value) = serde_json::from_str(json.get()) else {
            return json;
        };
        match self.clean(&mut value) {
            true => to_raw_value(&value).expect("a JSON value has only string keys"),
            false => json,
        }
    }

    /// Returns whether it changed `value`.
    fn clean(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => match without(&self.credentials, text) {
                Cow::Borrowed(_) => false,
                Cow::Owned(hidden) => {
                    *text = hidden;
                    true
                }
            },
            Value::Array(values) => {
                (values.iter_mut()).fold(false, |changed, value| self.clean(value) | changed)
            }
            Value::Object(fields) => {
                let mut changed = false;
                for (name, mut value) in std::mem::take(fields) {
                    changed |= self.clean(&mut value);
                    let hidden = without(&self.credentials, &name);
                    changed |= matches!(hidden, Cow::Owned(_));
                    fields.insert(hidden.into_owned(), value);
                }
                changed
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
}

/// `text` itself when it holds none of `secrets`.
fn without<'t>(secrets: &[String], text: &'t str) -> Cow<'t, str> {
    let mut text = Cow::Borrowed(text);
    for secret in secrets {
        if text.contains(secret) {
            text = Cow::Owned(text.replace(secret, "[hidden]"));
        }
    }
    text
}

/// The longest first, so no part of one stays behind when a shorter one is taken out.
fn sorted(mut secrets: Vec<String>) -> Vec<String> {
    secrets.retain(|secret| secret.len() >= MIN_BYTES);
    secrets.sort_unstable_by(|a, b| (Reverse(a.len()), a).cmp(&(Reverse(b.len()), b)));
    secrets.dedup();
    secrets
}

fn whole_and_parts(value: &str) -> impl Iterator<Item = String> {
    let words = value.split_whitespace();
    let parts = value.split(|c: char| c.is_whitespace() || BETWEEN_PARTS.contains(c));
    let all = [value].into_iter().chain(words).chain(parts);
    all.map(str::to_owned)
}

/// The credentials in the value of a header or variable `name`.
fn credentials_in(name: &str, value: &str) -> Vec<String> {
    if let Ok(url) = Url::parse(value)
        && let Some(host) = url.host_str()
    {
        // Never the address itself, which is in every link to the server's site.
        let parts = value.split(|c| BETWEEN_PARTS.contains(c));
        let mut found: Vec<String> = parts
            .filter(|part| is_random(part) && !part.eq_ignore_ascii_case(host))
            .map(str::to_owned)
            .collect();
        found.extend(url.password().map(str::to_owned));
        let named = url.query_pairs().filter(|(name, _)| is_credential(name));
        found.extend(named.map(|(_, value)| value.into_owned()));
        return found;
    }
    let drive = value.get(1..3).is_some_and(|c| [":\\", ":/"].contains(&c));
    let is_path = drive || value.starts_with(['/', '~', '.']);
    match (is_credential(name), is_path) {
        (true, true) => vec![value.to_owned()],
        (true, false) => whole_and_parts(value).collect(),
        // The folders of a path are what a file server's results are about.
        (false, true) => Vec::new(),
        (false, false) => whole_and_parts(value).filter(|p| is_random(p)).collect(),
    }
}

/// The arguments of a command as names and values: `--key=<value>`, `--key <value>`,
/// `NAME=<value>` and `Name: <value>`.
pub fn named_arguments(arguments: &[String]) -> impl Iterator<Item = (&str, &str)> {
    let before = [""].into_iter().chain(arguments.iter().map(String::as_str));
    arguments.iter().zip(before).flat_map(|(argument, before)| {
        let is_name = |name: &str| {
            name.len() > 1
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        };
        let inside = (argument.split_once(['=', ':']))
            .filter(|(name, value)| is_name(name) && !value.starts_with("//"))
            .map(|(name, value)| (name, value.trim_start()));
        let flag = if before.starts_with('-') { before } else { "" };
        [inside.unwrap_or((flag, argument))]
            .into_iter()
            .chain((inside.is_some() && is_credential(flag)).then_some((flag, argument.as_str())))
    })
}

fn is_credential(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            CREDENTIAL_WORDS.contains(&word)
                || CREDENTIAL_ENDINGS.iter().any(|end| word.ends_with(end))
        })
}

fn is_random(part: &str) -> bool {
    part.len() >= RANDOM_MIN_BYTES
        && !part.contains(char::is_whitespace)
        && part.contains(|c: char| c.is_ascii_alphabetic())
        && part.bytes().filter(u8::is_ascii_digit).count() >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden(secrets: &Secrets, text: &str) -> String {
        secrets.hide_credentials(text.to_owned())
    }

    #[test]
    fn a_result_loses_the_credentials_of_an_entry_and_keeps_what_it_is_about() {
        let arguments = [
            "-y",
            "server-files",
            "/home/sam/projects/3f2a9c7e41d84b06",
            "--api-key",
            "opensesame",
            "--root=/home/sam/projects/77aa88bb99cc00dd",
            "-e",
            "PAGER_TOKEN=paged-by-sam",
            "--header",
            "Authorization: Bearer from-argument",
        ];
        let entry = [
            ("Authorization", "Bearer short-word"),
            ("DB_PASSWORD", "say \"friend\"/mellon"),
            ("NODE_ENV", "production"),
            ("COMPASS", "northwest"),
            ("TRACKER_URL", "https://acme-tracker.example.com/browse"),
            ("STORE", "postgres://sam:letmein-now@db.example.com/orders"),
            (
                "",
                "https://hooks.example.com/s/9f8e7d6c5b4a39281706/mcp?api_key=k-e-y-value&team=platform-team",
            ),
            ("SETTING", "ab12cd34ef56ab12"),
        ];
        let arguments = arguments.map(str::to_owned);
        let secrets = Secrets::of(named_arguments(&arguments).chain(entry));
        for secret in [
            "opensesame",
            "paged-by-sam",
            "from-argument",
            "short-word",
            r#"say "friend"/mellon"#,
            r#"say \"friend\"/mellon"#,
            r#"say \"friend\"\/mellon"#,
            "letmein-now",
            "9f8e7d6c5b4a39281706",
            "k-e-y-value",
            "ab12cd34ef56ab12",
        ] {
            assert_eq!(hidden(&secrets, &format!("<{secret}>")), "<[hidden]>");
        }
        for kept in [
            "/home/sam/projects/3f2a9c7e41d84b06/notes.md",
            "/home/sam/projects/77aa88bb99cc00dd/notes.md",
            "server-files runs in production, northwest of here",
            "https://acme-tracker.example.com/browse/ACME-1",
            "db.example.com/orders for platform-team",
        ] {
            assert_eq!(hidden(&secrets, kept), kept);
        }
    }
}
