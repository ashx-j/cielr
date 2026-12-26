//! The values cielR gives an MCP server and shows nobody else.

use std::borrow::Cow;
use std::cell::OnceCell;

use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use memchr::memmem;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::limits::MCP_SECRETS_ONE_BY_ONE;

/// Shorter values, such as `1` or `true`, are no secrets, and hiding them would garble a message.
const MIN_BYTES: usize = 8;

/// A value under a harmless name is a credential when it has this many letters and digits in a
/// row. A date, a version or the name of a model or package has fewer.
const RANDOM_MIN_BYTES: usize = 16;

/// What a word of a credential's name is, or ends with (`accessToken`).
const CREDENTIAL_WORDS: [&str; 14] = [
    "auth",
    "cookie",
    "key",
    "keys",
    "pass",
    "passphrase",
    "pwd",
    "secrets",
    "session",
    "sig",
    "signature",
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

/// The last word of a name such as `AUTH_URL` or `KEY_FILE`, which says where a credential is.
const PLACE_WORDS: [&str; 8] = [
    "dir", "endpoint", "file", "host", "name", "path", "uri", "url",
];

/// The texts of a tool's schema. Its other strings are names and values a call has to match.
const SCHEMA_TEXTS: [&str; 6] = [
    "$comment",
    "default",
    "description",
    "example",
    "examples",
    "title",
];

/// The parts of a schema whose properties are names of parameters or schemas, such as a parameter
/// `title`, and not the schema's own.
const SCHEMA_NAMES: [&str; 5] = [
    "$defs",
    "definitions",
    "dependentSchemas",
    "patternProperties",
    "properties",
];

const BETWEEN_PARTS: &str = "=&?/@:,;";

/// What JavaScript's `encodeURIComponent` encodes.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

const HIDDEN: &str = "[hidden]";

/// What cielR takes out of the texts of a server that repeats them by accident, for example in
/// an error. A server that wants to give a credential away can always encode it.
pub struct Secrets {
    /// Every header, argument, variable and URL of the entry, whole and in parts, for errors and
    /// warnings.
    all: Vec<String>,
    /// Those that are credentials, for a tool's result and definition. The others, such as the
    /// folder of a file server or the address of an issue tracker, are what its results are about.
    credentials: Finder,
}

/// An automaton takes 5 KiB or more for as long as its server runs, and most results hold no secret.
enum Finder {
    /// Each is searched by itself, which takes longer the more there are.
    Few(Vec<String>),
    Many(AhoCorasick),
}

/// Takes the credentials out of 1 result or 1 list of tools. The first one it finds builds the
/// automaton, and the texts after that use it.
pub struct Credentials<'s> {
    finder: &'s Finder,
    built: OnceCell<AhoCorasick>,
}

impl Finder {
    fn new(secrets: Vec<String>) -> Finder {
        let secrets = long_enough(secrets);
        if secrets.len() > MCP_SECRETS_ONE_BY_ONE {
            return Finder::Many(automaton(&secrets));
        }
        Finder::Few(secrets)
    }
}

impl Secrets {
    /// Of a server's values, each with the name it has in the entry, or none.
    pub fn of<'a>(values: impl IntoIterator<Item = (&'a str, &'a str)>) -> Secrets {
        let (mut all, mut credentials) = (Vec::new(), Vec::new());
        for (name, value) in values {
            all.extend(whole_and_parts(value).map(str::to_owned));
            credentials.extend(credentials_in(name, value).into_iter().flat_map(forms));
        }
        all.extend_from_slice(&credentials);
        Secrets {
            all: long_enough(all),
            credentials: Finder::new(credentials),
        }
    }

    /// `text` without any value of the entry.
    pub fn hide(&self, text: &str) -> String {
        match has_any(&self.all, text) {
            true => without(&automaton(&self.all), text),
            false => text.to_owned(),
        }
    }

    pub fn credentials(&self) -> Credentials<'_> {
        Credentials {
            finder: &self.credentials,
            built: OnceCell::new(),
        }
    }
}

impl Credentials<'_> {
    /// The automaton, unless `text` is known to hold no credential without it.
    fn finds(&self, text: &str) -> Option<&AhoCorasick> {
        let automaton = match (self.finder, self.built.get()) {
            (Finder::Many(automaton), _) | (_, Some(automaton)) => automaton,
            (Finder::Few(secrets), None) if has_any(secrets, text) => {
                self.built.get_or_init(|| automaton(secrets))
            }
            (Finder::Few(_), None) => return None,
        };
        automaton.is_match(text).then_some(automaton)
    }

    /// `text` itself when it holds no credential.
    fn without<'t>(&self, text: &'t str) -> Cow<'t, str> {
        match self.finds(text) {
            Some(automaton) => Cow::Owned(without(automaton, text)),
            None => Cow::Borrowed(text),
        }
    }

    pub fn hide(&self, text: String) -> String {
        match self.without(&text) {
            Cow::Borrowed(_) => text,
            Cow::Owned(hidden) => hidden,
        }
    }

    /// A result's `json` without the credentials of the entry.
    pub fn hide_in(&self, json: Box<RawValue>) -> Box<RawValue> {
        self.clean(json, |_| true)
    }

    /// A tool's schema without the credentials of the entry in the texts a model reads.
    pub fn hide_in_schema(&self, schema: Box<RawValue>) -> Box<RawValue> {
        self.clean(schema, |name| SCHEMA_TEXTS.contains(&name))
    }

    /// Reads `json` as text, since a `Value` cannot hold all of JSON, such as `1e400`. Only the
    /// strings and numbers under a property that `is_text` change, at any depth, and no property's
    /// name.
    fn clean(&self, json: Box<RawValue>, is_text: impl Fn(&str) -> bool) -> Box<RawValue> {
        let text = json.get();
        let bytes = text.as_bytes();
        let (mut clean, mut copied) = (String::new(), 0);
        let (mut name, mut at) = ("", 0);
        // Of each open object or list, whether it is one of `SCHEMA_NAMES`.
        let mut open = Vec::new();
        // How many were open with the outermost one under a property that `is_text`.
        let mut text_depth = None;
        while at < bytes.len() {
            let start = at;
            at += 1;
            let is_string = bytes[start] == b'"';
            if is_string {
                while bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
                if text[at..].trim_start().starts_with(':') {
                    let of_names = open.last().is_some_and(|names| *names);
                    name = if of_names {
                        ""
                    } else {
                        &text[start + 1..at - 1]
                    };
                    continue;
                }
            } else if matches!(bytes[start], b'-' | b'0'..=b'9') {
                let rest = bytes[at..].iter();
                at += rest
                    .take_while(|b| matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
                    .count();
            } else {
                match bytes[start] {
                    b'{' | b'[' => {
                        open.push(SCHEMA_NAMES.contains(&name));
                        if text_depth.is_none() && is_text(name) {
                            text_depth = Some(open.len());
                        }
                    }
                    b'}' | b']' => {
                        text_depth = text_depth.filter(|text| *text != open.len());
                        open.pop();
                        name = "";
                    }
                    _ => {}
                }
                continue;
            }
            if text_depth.is_none() && !is_text(name) {
                continue;
            }
            let token = &text[start..at];
            let hidden = match serde_json::from_str::<String>(token) {
                Ok(string) => match self.without(&string) {
                    Cow::Borrowed(_) => continue,
                    Cow::Owned(hidden) => hidden,
                },
                // A string with half of a surrogate pair, such as an emoji cut in 2.
                Err(_) if is_string && self.finds(token).is_some() => HIDDEN.to_owned(),
                Err(_) if !is_string && self.without(token) == HIDDEN => HIDDEN.to_owned(),
                Err(_) => continue,
            };
            clean.push_str(&text[copied..start]);
            clean.push_str(&Value::from(hidden).to_string());
            copied = at;
        }
        if copied == 0 {
            return json;
        }
        clean.push_str(&text[copied..]);
        RawValue::from_string(clean).expect("a string in place of a string or number keeps it JSON")
    }
}

fn has_any(secrets: &[String], text: &str) -> bool {
    let mut secrets = secrets.iter();
    secrets.any(|secret| memmem::find(text.as_bytes(), secret.as_bytes()).is_some())
}

fn long_enough(mut secrets: Vec<String>) -> Vec<String> {
    secrets.retain(|secret| secret.len() >= MIN_BYTES);
    secrets.sort_unstable();
    secrets.dedup();
    secrets
}

/// Prefers the longest match, so no part of a secret stays behind. The kind the crate would choose
/// takes 6 times the memory, and is no faster at the usual text, which has no secret.
fn automaton(secrets: &[String]) -> AhoCorasick {
    (AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest))
        .kind(Some(AhoCorasickKind::ContiguousNFA))
        .build(secrets)
        .expect("an entry is far smaller than the 2 GiB a finder can hold")
}

fn without(secrets: &AhoCorasick, text: &str) -> String {
    let mut hidden = String::with_capacity(text.len());
    secrets.replace_all_with(text, &mut hidden, |_, _, hidden| {
        hidden.push_str(HIDDEN);
        true
    });
    hidden
}

fn whole_and_parts(value: &str) -> impl Iterator<Item = &str> {
    let words = value.split_whitespace();
    let parts = value.split(|c: char| c.is_whitespace() || BETWEEN_PARTS.contains(c));
    [value].into_iter().chain(words).chain(parts)
}

/// `secret` as it is, percent-decoded and percent-encoded, each also as inside a JSON text.
fn forms(secret: &str) -> impl Iterator<Item = String> {
    let decoded = percent_decode_str(secret).decode_utf8_lossy().into_owned();
    [secret.to_owned(), decoded].into_iter().flat_map(|plain| {
        let encoded = utf8_percent_encode(&plain, ENCODED).to_string();
        let json = Value::from(plain.as_str()).to_string();
        let json = json[1..json.len() - 1].to_owned();
        [plain, encoded, json.replace('/', "\\/"), json]
    })
}

/// The credentials in the value of a header, variable or argument `name`.
fn credentials_in<'v>(name: &str, value: &'v str) -> Vec<&'v str> {
    if name.to_ascii_lowercase().ends_with("cookie") {
        let of_cookie = |cookie: &'v str| match cookie.split_once('=') {
            Some((_, value)) if !value.trim_matches('=').is_empty() => value.trim_matches('"'),
            _ => cookie,
        };
        return value.split(';').map(str::trim).map(of_cookie).collect();
    }
    let mut found = Vec::new();
    if is_credential(name) {
        found.push(value);
        // Of `Bearer <token>`.
        let after_scheme = value.split_once(' ').map(|(_, rest)| rest);
        found.extend(after_scheme.filter(|rest| !rest.contains(' ')));
    }
    // Of an address's parameters or a connection string.
    let pairs = value
        .split(|c: char| c.is_whitespace() || "?&#;,".contains(c))
        .filter_map(|pair| pair.split_once('='));
    let named = pairs.filter(|(name, _)| is_name(name) && is_credential(name));
    found.extend(named.map(|(_, value)| value.trim_matches(['"', '\''])));
    for word in value.split(|c: char| c.is_whitespace() || "\"'".contains(c)) {
        if let Some((_, address)) = word.split_once("://")
            && let Some((user, _)) = (address.split(['/', '?', '#']).next())
                .and_then(|authority| authority.rsplit_once('@'))
        {
            match user.split_once(':') {
                Some((_, password)) => found.push(password),
                None => found.extend(Some(user).filter(|user| is_random(user))),
            }
        }
        // An address or path is what results are about, with ids that look random.
        if !word.contains(['/', '\\']) {
            let parts = word.split(|c| BETWEEN_PARTS.contains(c));
            found.extend(parts.filter(|part| is_random(part)));
        }
    }
    found
}

/// The arguments of a command, each with the flag before it, and what is inside
/// `--key=<value>`, `NAME=<value>` and `Name: <value>`.
pub fn named_arguments(arguments: &[String]) -> impl Iterator<Item = (&str, &str)> {
    let before = [""].into_iter().chain(arguments.iter().map(String::as_str));
    arguments.iter().zip(before).flat_map(|(argument, before)| {
        let is_flag = before.starts_with('-') && is_name(before);
        let inside = (argument.split_once(['=', ':']))
            .filter(|(name, value)| is_name(name) && !value.starts_with("//"))
            .map(|(name, value)| (name, value.trim_start()));
        [(if is_flag { before } else { "" }, argument.as_str())]
            .into_iter()
            .chain(inside)
    })
}

fn is_name(text: &str) -> bool {
    let is_part = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
    text.len() > 1 && text.bytes().all(is_part)
}

fn is_credential(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let mut words = name.split(|c: char| !c.is_ascii_alphanumeric());
    let is_place = (words.clone().next_back()).is_some_and(|word| PLACE_WORDS.contains(&word));
    !is_place
        && words.any(|word| {
            CREDENTIAL_WORDS.contains(&word)
                || CREDENTIAL_ENDINGS.iter().any(|end| word.ends_with(end))
        })
}

fn is_random(part: &str) -> bool {
    part.split(|c: char| !c.is_ascii_alphanumeric()).any(|run| {
        run.len() >= RANDOM_MIN_BYTES
            && run.contains(|c: char| c.is_ascii_alphabetic())
            && run.bytes().filter(u8::is_ascii_digit).count() >= 2
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn hidden(secrets: &Secrets, text: &str) -> String {
        secrets.credentials().hide(text.to_owned())
    }

    fn raw(json: &str) -> Box<RawValue> {
        RawValue::from_string(json.to_owned()).unwrap()
    }

    #[test]
    fn a_result_loses_the_credentials_of_an_entry_and_keeps_what_it_is_about() {
        let arguments = [
            "-y",
            "server-files@2025.12.18",
            "/home/sam/projects/3f2a9c7e41d84b06",
            "--api-key=opensesame",
            "/home/sam/photos",
            "--root=/home/sam/projects/77aa88bb99cc00dd",
            "--password",
            "swordfish",
            "-e",
            "PAGER_TOKEN=paged-by-sam",
            "--env=MAIL_PASSWORD=mailed-by-sam",
            "--header",
            "Authorization: Bearer from-argument",
        ];
        let entry = [
            ("Authorization", "Bearer short-word"),
            ("DB_PASSWORD", "say \"friend\"/mellon"),
            ("NODE_ENV", "production"),
            ("MODEL", "acme-large-20251222"),
            ("TRACKER_URL", "https://acme-tracker.example.com/browse"),
            ("AUTH_URL", "https://login.example.com"),
            (
                "STORE",
                "mongodb://sam:letmein-now@a.example.com:1,b.example.com:2/orders",
            ),
            (
                "LEGACY",
                "Server=db.example.com;Database=warehouse;Password=open-the-door",
            ),
            (
                "REMOTE",
                "https://ghp_16C7e42F292c6912E7@git.example.com/acme",
            ),
            (
                "",
                "https://hooks.example.com/release-2026-12-22/hash0123456789ab?api_key=k-e-y-value&team=platform-team",
            ),
            ("API_TOKEN", "https://door.example.com/let-me-in"),
            ("SETTING", "ab12cd34ef56ab12"),
            (
                "HEADERS",
                r#"{"Authorization": "Bearer ntn_a1b2c3d4e5f6a7b8", "Version": "2022-06-28"}"#,
            ),
            (
                "Cookie",
                "sessionid=crumbs-of-sam; preference=\"dark-chocolate\"",
            ),
        ];
        let arguments = arguments.map(str::to_owned);
        let secrets = Secrets::of(named_arguments(&arguments).chain(entry));
        for secret in [
            "opensesame",
            "swordfish",
            "paged-by-sam",
            "mailed-by-sam",
            "from-argument",
            "short-word",
            r#"say "friend"/mellon"#,
            r#"say \"friend\"/mellon"#,
            r#"say \"friend\"\/mellon"#,
            "letmein-now",
            "open-the-door",
            "ghp_16C7e42F292c6912E7",
            "k-e-y-value",
            "https://door.example.com/let-me-in",
            "ab12cd34ef56ab12",
            "ntn_a1b2c3d4e5f6a7b8",
            "crumbs-of-sam",
            "dark-chocolate",
        ] {
            assert_eq!(hidden(&secrets, &format!("<{secret}>")), "<[hidden]>");
            assert!(!secrets.hide(secret).contains(secret));
        }
        for kept in [
            "/home/sam/projects/3f2a9c7e41d84b06/notes.md",
            "/home/sam/projects/77aa88bb99cc00dd/notes.md",
            "/home/sam/photos/1.png",
            "server-files@2025.12.18 runs acme-large-20251222 in production",
            "https://acme-tracker.example.com/browse/ACME-1",
            "https://login.example.com/help",
            "a.example.com:1 has orders, db.example.com has warehouse",
            "https://hooks.example.com/release-2026-12-22/hash0123456789ab for platform-team",
            "release-2026-12-22 is at hash0123456789ab since 2022-06-28",
            "sessionid and preference",
        ] {
            assert_eq!(hidden(&secrets, kept), kept);
        }
    }

    #[test]
    fn a_credential_is_found_percent_encoded_and_decoded() {
        let secrets = Secrets::of([
            ("", "https://a.example.com/mcp?token=red%2Fgreen"),
            ("STORE", "postgres://sam:blue%40night@b.example.com/orders"),
            ("API_TOKEN", "black&white"),
        ]);
        for secret in [
            "red%2Fgreen",
            "red/green",
            r"red\/green",
            "blue%40night",
            "blue@night",
            "black&white",
            "black%26white",
        ] {
            assert_eq!(hidden(&secrets, &format!("<{secret}>")), "<[hidden]>");
            assert_eq!(secrets.hide(&format!("<{secret}>")), "<[hidden]>");
        }
    }

    #[test]
    fn json_that_no_value_holds_loses_its_credentials_and_nothing_else() {
        let secrets = Secrets::of([("API_TOKEN", "walk/the-dog"), ("PIN_TOKEN", "4711471147")]);
        for (json, clean) in [
            (
                r#"{"n": 1e400, "a": ["x walk\/the-dog", "\u0077alk/the-dog"], "walk/the-dog" : 1}"#,
                r#"{"n": 1e400, "a": ["x [hidden]", "[hidden]"], "walk/the-dog" : 1}"#,
            ),
            (
                r#"["cut \ud83d walk\/the-dog", "cut \ud83d", "\\", 4711471147, 47114711470]"#,
                r#"["[hidden]", "cut \ud83d", "\\", "[hidden]", 47114711470]"#,
            ),
        ] {
            assert_eq!(secrets.credentials().hide_in(raw(json)).get(), clean);
        }
    }

    /// Secrets of few letters contain each other, overlap in the text and are cut off by its ends.
    #[test]
    fn any_number_of_secrets_is_hidden_as_one_automaton_of_them_all_would() {
        const PARTS: [&str; 6] = ["a", "ab", "ba", "é", "\"", "abababab"];
        let mut state = 7_u64;
        let mut below = |limit: usize| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as usize % limit
        };
        let (mut few, mut many, mut hits) = (0, 0, 0);
        for _ in 0..3000 {
            let mut text = |least: usize, more: usize| {
                let parts = least + below(more);
                (0..parts).map(|_| PARTS[below(6)]).collect::<String>()
            };
            let count = text(0, 40).len() / 3;
            let mut secrets: Vec<_> = (0..count).map(|_| text(4, 12)).collect();
            secrets.push(String::new());
            let whole = automaton(&long_enough(secrets.clone()));
            let finder = Finder::new(secrets.clone());
            match finder {
                Finder::Few(_) => few += 1,
                Finder::Many(_) => many += 1,
            }
            // The second text with a secret finds the automaton that the first one built.
            let credentials = Credentials {
                finder: &finder,
                built: OnceCell::new(),
            };
            for _ in 0..5 {
                let mut said = text(0, 30);
                let some = &secrets[said.len() % secrets.len()];
                let cut = some.floor_char_boundary(some.len() / 2);
                said = [&some[cut..], &said, some, &said, some, &some[..cut]].concat();
                let hidden = without(&whole, &said);
                assert_eq!(credentials.without(&said), hidden, "{secrets:?}");
                let is_hit = whole.is_match(&said);
                assert_eq!(credentials.finds(&said).is_some(), is_hit);
                assert_eq!(
                    credentials.without(&some[cut..]),
                    without(&whole, &some[cut..])
                );
                hits += usize::from(is_hit);
            }
        }
        assert!(
            few > 500 && many > 500 && hits > 5000,
            "{few} {many} {hits}"
        );
    }

    #[test]
    fn a_schema_keeps_its_structure() {
        let secrets = Secrets::of([("DB_PASSWORD", "password")]);
        let schema = |text: &str| {
            json!({"type": "object", "description": format!("Use {text}."), "required": ["password"],
                "properties": {"password": {"type": "string", "default": text, "enum": ["password"]}}})
        };
        let clean = secrets
            .credentials()
            .hide_in_schema(raw(&schema("password").to_string()));
        assert_eq!(clean.get(), schema("[hidden]").to_string());
    }

    #[test]
    fn a_schema_loses_credentials_at_any_depth_of_an_example_or_default() {
        let secrets = Secrets::of([("DB_PASSWORD", "password")]);
        let schema = |text: &str| {
            json!({
                "examples": [{"password": text, "of": [{"title": "a"}, text]}, text],
                "anyOf": [
                    {"default": {"login": {"password": text}}},
                    {"const": "password", "title": text},
                    {"enum": [["password"], "password"]},
                ],
                "properties": {
                    "default": {"required": ["password"], "default": text},
                    "properties": {"title": text, "enum": ["password"]},
                },
            })
        };
        let clean = secrets
            .credentials()
            .hide_in_schema(raw(&schema("password").to_string()));
        assert_eq!(clean.get(), schema("[hidden]").to_string());
    }
}
