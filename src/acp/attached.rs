//! What a client attached to a prompt, as text for the model: a link as the path of its file, and
//! a text with its address in a block. `prompt` counts none of it as the user's own words.

use std::fmt::Write;

use crate::http;
use crate::limits::ATTACHED_TEXT_MAX_BYTES;

const OPEN: &str = "<attached_resource uri=\"";
const CLOSE: &str = "</attached_resource>";
const TAG: &str = "attached_resource";

/// The path of a `file` address, or the address itself. It never holds what ends a line or the
/// opening tag of `block`.
pub fn name(uri: &str) -> String {
    let path = http::file_path(uri).and_then(|(path, place)| {
        let mut name = path.to_str()?.to_owned();
        if let Some(place) = place {
            name.push('#');
            name.push_str(&place);
        }
        (!name.contains(unsafe_in_name)).then_some(name)
    });
    path.unwrap_or_else(|| {
        let mut name = String::with_capacity(uri.len());
        for char in uri.chars() {
            match unsafe_in_name(char) {
                true => char.encode_utf8(&mut [0; 4]).bytes().for_each(|byte| {
                    let _ = write!(name, "%{byte:02X}");
                }),
                false => name.push(char),
            }
        }
        name
    })
}

fn unsafe_in_name(char: char) -> bool {
    matches!(char, '"' | '<' | '>') || char.is_control()
}

/// `text` as the block of the resource `name`.
pub fn block(name: &str, text: &str) -> String {
    let kept = &text[..text.floor_char_boundary(ATTACHED_TEXT_MAX_BYTES)];
    let cut = match kept.len() == text.len() {
        true => String::new(),
        false => format!("\n[Cut to {} of {} bytes.]", kept.len(), text.len()),
    };
    format!("{OPEN}{name}\">\n{}{cut}\n{CLOSE}", unclosed(kept))
}

/// `text` with a `\` in each closing tag of `block`, however it is spelled.
fn unclosed(text: &str) -> String {
    let closes = |after: &str| {
        let name = after.trim_start().strip_prefix('/').map(str::trim_start);
        let name = name.and_then(|name| name.get(..TAG.len()));
        name.is_some_and(|name| name.eq_ignore_ascii_case(TAG))
    };
    let mut parts = text.split('<');
    let mut unclosed = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        unclosed.push_str(if closes(part) { "<\\" } else { "<" });
        unclosed.push_str(part);
    }
    unclosed
}

/// The name in a block that `block` made, or `None` for any other text.
pub fn name_in(text: &str) -> Option<&str> {
    let (name, _) = text.strip_prefix(OPEN)?.split_once("\">\n")?;
    text.ends_with("</attached_resource>").then_some(name)
}
