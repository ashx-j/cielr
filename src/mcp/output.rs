//! The answer to a `tools/call` as cielR's `ToolOutput`.

use std::path::Path;
use std::sync::Arc;

use super::client::{CallResult, Content};
use crate::image::decode;
use crate::limits::IMAGE_MAX_BYTES;
use crate::tools::{self, ToolOutput, cut_result};

/// Keeps the text and the images of `result`. Its structured output is used only when it has no
/// text, since a server sends the same output both ways. Text past the limits of a tool result
/// is cut, and `output_dir` holds the whole of it in a file named after `call_id`.
pub async fn tool_output(result: CallResult, call_id: &str, output_dir: &Path) -> ToolOutput {
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let has_text = (result.content.iter()).any(|content| matches!(content, Content::Text(_)));
    for content in result.content {
        match content {
            Content::Text(text) => texts.push(text),
            Content::Image { data } => match image(data) {
                Ok(image) => images.push(image),
                Err(why) => texts.push(format!("[An image was left out: {why}]")),
            },
            Content::Other(raw) => texts.push(raw.get().to_owned()),
        }
    }
    if let (false, Some(structured)) = (has_text, result.structured_content) {
        texts.insert(0, structured.get().to_owned());
    }
    let mut content = Vec::with_capacity(1 + images.len());
    if !texts.is_empty() {
        let text = cut_result(texts.join("\n"), call_id, output_dir).await;
        content.push(tools::Content::Text(text));
    }
    content.extend(images);
    ToolOutput {
        content,
        is_error: result.is_error,
        ..ToolOutput::default()
    }
}

/// An image block, if a request can carry it: a provider refuses the whole request, and every
/// later one of the thread, for one it cannot read. The type is the one the bytes show, not the
/// one the server names.
fn image(data: String) -> Result<tools::Content, String> {
    let Some(bytes) = decode(data) else {
        return Err("it is not valid base64".to_owned());
    };
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(format!("it is larger than {IMAGE_MAX_BYTES} bytes"));
    }
    match tools::image_type(&bytes) {
        Some(mime_type) if tools::has_image_end(mime_type, &bytes) => Ok(tools::Content::Image {
            mime_type,
            data: Arc::new(bytes.into()),
        }),
        Some(_) => Err("it is cut short".to_owned()),
        None => Err("it is not a PNG, JPEG, GIF or WebP file".to_owned()),
    }
}
