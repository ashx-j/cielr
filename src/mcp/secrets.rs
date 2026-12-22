//! The values cielR gives an MCP server and shows nobody else.

use std::cmp::Reverse;

/// Shorter values, such as `1` or `true`, are no secrets, and hiding them would garble a message.
const MIN_BYTES: usize = 8;

/// What `Secrets::hide` takes out of a text: headers, arguments, variables and URLs of a server's
/// entry, each whole and in parts, since a server may repeat only the token of
/// `Bearer <token>` or `--key=<token>`.
#[derive(Default)]
pub struct Secrets(Vec<String>);

impl Secrets {
    pub fn of<'a>(values: impl IntoIterator<Item = &'a str>) -> Secrets {
        let mut parts: Vec<String> = (values.into_iter())
            .flat_map(|value| {
                let words = value.split_whitespace();
                let parts = value.split(|c: char| c.is_whitespace() || "=&?/@:,;".contains(c));
                [value].into_iter().chain(words).chain(parts)
            })
            .filter(|part| part.len() >= MIN_BYTES)
            .map(str::to_owned)
            .collect();
        // The longest first, so no part of one stays behind when a shorter one is taken out.
        parts.sort_unstable_by(|a, b| (Reverse(a.len()), a).cmp(&(Reverse(b.len()), b)));
        parts.dedup();
        Secrets(parts)
    }

    pub fn hide(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.0 {
            if text.contains(secret) {
                text = text.replace(secret, "[hidden]");
            }
        }
        text
    }
}
