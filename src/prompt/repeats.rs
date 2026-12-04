//! The repeat check for Ciel's instruction blocks ("Ciel's instructions, once" in
//! `reference/contract.md`). The engine keeps, per tag name, the hash of the latest block the
//! thread holds, from the `Held` records since the last compaction. For each text content
//! block of a prompt it calls `drop_repeats`, sends the returned text, and once the message is
//! kept writes the returned `held` blocks as a `Held` record.

use std::borrow::Cow;

use crate::limits::REPEAT_BLOCK_MIN_BYTES;
use crate::session::record::HeldBlock;

/// One leading tagged block: `<name>...</name>`, by its byte range in the text, tags included.
#[derive(Debug, PartialEq, Eq)]
pub struct Block<'a> {
    pub name: &'a str,
    pub start: usize,
    pub end: usize,
}

/// What `drop_repeats` made of one text content block.
#[derive(Debug)]
pub struct Checked<'a> {
    /// The text to send, without the dropped blocks.
    pub text: Cow<'a, str>,
    /// The blocks the text still holds that a later prompt may repeat, for the `Held` record.
    pub held: Vec<HeldBlock>,
}

/// The leading tagged blocks of one text content block, in order. Each block ends at the first
/// `</name>` after its start, and only whitespace may come before and between blocks. Parsing
/// stops at the first text that is not such a block.
pub fn leading_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut pos = 0;
    loop {
        let rest = &text[pos..];
        let start = pos + (rest.len() - rest.trim_start().len());
        let Some(after) = text[start..].strip_prefix('<') else {
            break;
        };
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        let name = &after[..name_len];
        let name_starts_well = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
        if !name_starts_well || !after[name_len..].starts_with('>') {
            break;
        }
        let body = start + name_len + 2;
        let close = format!("</{name}>");
        let Some(offset) = text[body..].find(&close) else {
            break;
        };
        let end = body + offset + close.len();
        blocks.push(Block { name, start, end });
        pos = end;
    }
    blocks
}

/// The hash a `HeldBlock` keeps: SHA-256 of the whole block, tags included, in lowercase hex.
pub fn hash(block: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, block.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Drops each leading block that is a candidate and equals the latest held block of its name,
/// together with the whitespace after it. `latest(name)` gives the hash of that held block. A
/// candidate is at least `REPEAT_BLOCK_MIN_BYTES` long and is not the text's last leading
/// block, which is Ciel's request or runtime instructions and always reaches the model.
pub fn drop_repeats<'t, 'h>(
    text: &'t str,
    latest: impl Fn(&str) -> Option<&'h str>,
) -> Checked<'t> {
    let blocks = leading_blocks(text);
    let mut kept = String::new();
    let mut copied_to = 0;
    let mut held = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let whole = &text[block.start..block.end];
        if whole.len() < REPEAT_BLOCK_MIN_BYTES {
            continue;
        }
        let hash = hash(whole);
        let last = index + 1 == blocks.len();
        if !last && latest(block.name) == Some(hash.as_str()) {
            kept.push_str(&text[copied_to..block.start]);
            let after = &text[block.end..];
            copied_to = block.end + (after.len() - after.trim_start().len());
        } else {
            held.push(HeldBlock {
                name: block.name.to_owned(),
                hash,
            });
        }
    }
    let text = if copied_to == 0 {
        Cow::Borrowed(text)
    } else {
        kept.push_str(&text[copied_to..]);
        Cow::Owned(kept)
    };
    Checked { text, held }
}
