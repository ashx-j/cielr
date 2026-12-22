//! A `session/prompt`'s content as the engine's `Prompt`.
//!
//! The order is the contract's ("Ciel's instructions, once" and "Other text that starts with
//! `/` or `$`"): the repeat check runs on each text content block as Ciel sent it, then the
//! command is read from what is left, and a skill or user command is expanded last. So a loaded
//! skill or a command's template is never dropped or held.
//!
//! The Auto reviewer must not take any of that text for the user's words, so `build` also
//! gives what the user typed (`typed`), read from each block as Ciel sent it.
//!
//! `build` reads files and blocks: callers run it on the blocking pool.

use base64::Engine as _;

use super::common::ContentBlock;
use super::typed::{self, Words};
use crate::approvals;
use crate::engine::{Failure, Part, Prompt};
use crate::limits::IMAGE_MAX_BYTES;
use crate::prompt::catalog::{Catalog, Expanded};
use crate::prompt::repeats::{self, Latest};

/// The image types a prompt may hold.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// What a prompt asks for.
#[derive(Debug)]
pub enum Built {
    /// A message for the model.
    Prompt(Prompt),
    /// `/compact`, with the user's instructions for the summary.
    Compact(Option<String>),
}

/// Builds prompt `id` from `content`. `latest` is a copy of the thread's held blocks. A prompt
/// whose own content cannot be sent, such as an image that is too large, fails with class
/// `internal` and is not kept.
pub fn build(
    id: u64,
    content: Vec<ContentBlock<'static>>,
    mut latest: Latest,
    catalog: &Catalog,
) -> Result<Built, Failure> {
    let attachments = content
        .iter()
        .any(|block| !matches!(block, ContentBlock::Text { .. }));
    let mut parts = Vec::with_capacity(content.len());
    let mut held = Vec::new();
    let mut dropped = Vec::new();
    // The text content block a command is read from, as its index in `parts`.
    let mut command_block = None;
    let (mut typed, mut added) = (Vec::new(), Vec::new());
    for block in content {
        match block {
            ContentBlock::Text { text } => {
                match typed::words(&text) {
                    Words::Typed(words) => typed.push(words.to_owned()),
                    Words::Sent(words) => added.push(words.to_owned()),
                    Words::None => {}
                }
                let one_block = is_one_block(&text);
                let checked = repeats::drop_repeats(&text, &mut latest);
                held.extend(checked.held);
                dropped.extend(
                    checked
                        .dropped
                        .into_iter()
                        .map(|block| (parts.len(), block)),
                );
                if command_block.is_none() && !one_block {
                    command_block = Some(parts.len());
                }
                parts.push(Part::Text(checked.text.into_owned()));
            }
            ContentBlock::Image { data, mime_type } => parts.push(image(&data, &mime_type)?),
            ContentBlock::ResourceLink { uri, .. } => parts.push(Part::Text(uri.into_owned())),
        }
    }
    if let Some(index) = command_block
        && let Part::Text(text) = &mut parts[index]
        && let Some((start, command)) = command(text)
    {
        match catalog.expand(command) {
            Expanded::Plain => {}
            Expanded::Compact(instructions) if !attachments => {
                let instructions = (!instructions.is_empty()).then(|| instructions.to_owned());
                return Ok(Built::Compact(instructions));
            }
            Expanded::Compact(_) => {}
            Expanded::Text(expanded) => {
                text.truncate(start);
                text.push_str(&expanded);
                added.push(expanded);
            }
        }
    }
    let asked = approvals::asked(&typed.join("\n"), &added.join("\n"));
    Ok(Built::Prompt(Prompt {
        id,
        parts,
        held,
        dropped,
        asked,
    }))
}

/// Whether `text`, trimmed, is exactly 1 leading tagged block, such as Ciel's runtime
/// instructions or an app context block. No command is read from such a block.
fn is_one_block(text: &str) -> bool {
    let trimmed = text.trim();
    let blocks = repeats::leading_blocks(trimmed);
    matches!(blocks.as_slice(), [block] if block.start == 0 && block.end == trimmed.len())
}

/// The command text of a content block, after the repeat check: the whole text when it has no
/// leading tagged blocks, else the trimmed inner text of the last one when no text follows it.
/// Returns where the replaced text starts, and the command.
fn command(text: &str) -> Option<(usize, &str)> {
    let blocks = repeats::leading_blocks(text);
    let Some(last) = blocks.last() else {
        return Some((0, text));
    };
    if !text[last.end..].trim().is_empty() {
        return None;
    }
    let inner = &text[last.start + last.name.len() + 2..last.end - last.name.len() - 3];
    Some((last.start, inner.trim()))
}

/// An image content block as an engine part.
fn image(data: &str, mime_type: &str) -> Result<Part, Failure> {
    let Some(mime) = IMAGE_TYPES.into_iter().find(|known| *known == mime_type) else {
        return Err(Failure::internal(format!(
            "The prompt holds an image of type {mime_type}, and cielR reads only PNG, JPEG, GIF and WebP images."
        )));
    };
    // Base64 holds 3 bytes in 4 characters: a longer text cannot fit the limit.
    if data.len() / 4 * 3 > IMAGE_MAX_BYTES + 3 {
        return Err(too_large());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| Failure::internal("The prompt holds an image that is not valid base64."))?;
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(too_large());
    }
    Ok(Part::Image { data: bytes, mime })
}

fn too_large() -> Failure {
    Failure::internal(format!(
        "The prompt holds an image larger than {IMAGE_MAX_BYTES} bytes."
    ))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fs;

    use base64::Engine as _;

    use super::{Built, build};
    use crate::acp::common::ContentBlock;
    use crate::engine::Part;
    use crate::limits::{IMAGE_MAX_BYTES, REPEAT_BLOCK_MIN_BYTES};
    use crate::prompt::catalog::Catalog;
    use crate::prompt::instructions::Homes;
    use crate::prompt::repeats::{Latest, drop_repeats};
    use crate::tools::test_support::Scratch;

    fn text(text: &str) -> ContentBlock<'static> {
        ContentBlock::Text {
            text: Cow::Owned(text.to_owned()),
        }
    }

    fn texts(built: Built) -> Vec<String> {
        let Built::Prompt(prompt) = built else {
            panic!("not a prompt");
        };
        prompt
            .parts
            .into_iter()
            .map(|part| match part {
                Part::Text(text) => text,
                Part::Image { .. } => "<image>".to_owned(),
            })
            .collect()
    }

    /// A catalog in `scratch` with the user command `fix` and the skill `review`.
    fn catalog(scratch: &Scratch) -> Catalog {
        let commands = scratch.path("home/commands");
        fs::create_dir_all(&commands).unwrap();
        fs::write(commands.join("fix.md"), "Fix $ARGUMENTS now.\n").unwrap();
        let skill = scratch.path("home/skills/review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: review\n---\nRead the diff.\n",
        )
        .unwrap();
        let homes = Homes {
            cielr: scratch.path("home"),
            user: None,
        };
        Catalog::read(&scratch.path("work"), &homes)
    }

    #[test]
    fn a_repeated_block_is_dropped_before_the_command_in_its_wrapper_runs() {
        let scratch = Scratch::new();
        let catalog = catalog(&scratch);
        let mode = format!("<mode>{}</mode>", "x".repeat(REPEAT_BLOCK_MIN_BYTES));
        let mut latest = Latest::new();
        drop_repeats(&format!("{mode}\n<request>hi</request>"), &mut latest);
        let sent = format!("{mode}\n\n<request>\n$review the parser\n</request>");
        let built = build(
            1,
            vec![text(&sent), text("<runtime>r</runtime>")],
            latest,
            &catalog,
        );
        let texts = texts(built.unwrap());
        assert!(
            texts[0].starts_with("<skill name=\"review\""),
            "the held block was dropped and the skill replaced the request: {}",
            texts[0]
        );
        assert!(texts[0].ends_with("</skill>\n\nthe parser"));
        assert_eq!(texts[1], "<runtime>r</runtime>");
    }

    #[test]
    fn a_command_template_replaces_a_plain_prompt_and_compact_is_asked_for() {
        let scratch = Scratch::new();
        let catalog = catalog(&scratch);
        let built = build(1, vec![text("/fix the bug")], Latest::new(), &catalog).unwrap();
        assert_eq!(texts(built), ["Fix the bug now."]);
        let built = build(
            2,
            vec![text("/compact keep names")],
            Latest::new(),
            &catalog,
        );
        assert!(matches!(built, Ok(Built::Compact(Some(text))) if text == "keep names"));
    }

    #[test]
    fn an_image_past_the_limit_fails_the_prompt() {
        let scratch = Scratch::new();
        let catalog = catalog(&scratch);
        let data = base64::engine::general_purpose::STANDARD.encode(vec![0u8; IMAGE_MAX_BYTES + 1]);
        let image = ContentBlock::Image {
            data: Cow::Owned(data),
            mime_type: Cow::Borrowed("image/png"),
        };
        let failure = build(1, vec![text("see"), image], Latest::new(), &catalog).unwrap_err();
        assert!(
            failure.message.contains("larger than"),
            "{}",
            failure.message
        );
    }
}
