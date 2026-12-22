//! The repeat check for Ciel's instruction blocks ("Ciel's instructions, once" in
//! `reference/contract.md`). The engine keeps a `Latest` map built from the `Held` records
//! since the last compaction. For a prompt it copies the map, calls `drop_repeats` on each text
//! content block in order with that copy, and sends the returned texts. Once the message is
//! kept, the copy becomes the thread's map and the returned `held` blocks are written as a
//! `Held` record. A prompt that is not kept leaves the thread's map as it was.

use std::borrow::Cow;
use std::collections::HashMap;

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
    /// Every leading block the text still holds, for the `Held` record.
    pub held: Vec<HeldBlock>,
    /// The blocks taken out, in order.
    pub dropped: Vec<Dropped>,
}

/// A block `drop_repeats` took out of a text, to put back if the thread no longer holds it when
/// the prompt is sent, such as after a compaction.
#[derive(Debug, Clone)]
pub struct Dropped {
    /// Where in the returned text the block was.
    pub at: usize,
    /// The block and the whitespace after it.
    pub text: String,
    pub block: HeldBlock,
}

/// Per tag name, the hash of the latest block the thread holds.
pub type Latest = HashMap<String, String>;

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
    hex(ring::digest::digest(
        &ring::digest::SHA256,
        block.as_bytes(),
    ))
}

pub fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Drops each leading block that is a candidate and equals the latest held block of its name,
/// together with the whitespace after it. A candidate is at least `REPEAT_BLOCK_MIN_BYTES`
/// long and is not the text's last leading block, which is Ciel's request or runtime
/// instructions and always reaches the model. Every block that stays is held, whatever its
/// size, and becomes the latest of its name in `latest`, so a later block of this prompt is
/// compared with it.
pub fn drop_repeats<'t>(text: &'t str, latest: &mut Latest) -> Checked<'t> {
    let blocks = leading_blocks(text);
    let mut kept = String::new();
    let mut copied_to = 0;
    let mut held = Vec::new();
    let mut dropped = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let whole = &text[block.start..block.end];
        let hash = hash(whole);
        let candidate = whole.len() >= REPEAT_BLOCK_MIN_BYTES && index + 1 < blocks.len();
        if candidate && latest.get(block.name) == Some(&hash) {
            kept.push_str(&text[copied_to..block.start]);
            let after = &text[block.end..];
            copied_to = block.end + (after.len() - after.trim_start().len());
            dropped.push(Dropped {
                at: kept.len(),
                text: text[block.start..copied_to].to_owned(),
                block: HeldBlock {
                    name: block.name.to_owned(),
                    hash,
                },
            });
        } else {
            latest.insert(block.name.to_owned(), hash.clone());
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
    Checked {
        text,
        held,
        dropped,
    }
}
