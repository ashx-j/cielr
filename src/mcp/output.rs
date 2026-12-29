//! The answer to a `tools/call` as cielR's `ToolOutput`.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use super::client::{CallResult, Content};
use crate::image::decode;
use crate::limits::IMAGE_MAX_BYTES;
use crate::tools::{self, ToolOutput, cut_result};

/// Keeps distinct text and structured output under the same limit.
pub async fn tool_output(result: CallResult, call_id: &str, output_dir: &Path) -> ToolOutput {
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let mut is_error = result.is_error;
    let structured = result
        .structured_content
        .filter(|json| !repeated(&result.content, json.get()));
    let mut has_text = false;
    for content in result.content {
        match content {
            Content::Text(text) => {
                has_text = true;
                texts.push(text);
            }
            Content::Image { data } => match image(data, &mut is_error) {
                Ok(image) => images.push(image),
                Err(why) => texts.push(format!("[An image was left out: {why}]")),
            },
            Content::Other(raw) => texts.push(raw.get().to_owned()),
        }
    }
    if let Some(structured) = structured {
        let at = if has_text { texts.len() } else { 0 };
        texts.insert(at, structured.get().to_owned());
    }
    // The model reads only content, even when the log also records the failure.
    if is_error {
        texts.insert(0, "[MCP tool failed]".to_owned());
    }
    let mut content = Vec::with_capacity(1 + images.len());
    if !texts.is_empty() {
        let text = cut_result(texts.join("\n"), call_id, output_dir).await;
        content.push(tools::Content::Text(text));
    }
    content.extend(images);
    ToolOutput {
        content,
        is_error,
        ..ToolOutput::default()
    }
}

fn repeated(content: &[Content], json: &str) -> bool {
    let mut structured = None;
    content.iter().any(|block| {
        let Content::Text(text) = block else {
            return false;
        };
        if text.trim() == json {
            return true;
        }
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let parsed = structured.get_or_insert_with(|| serde_json::from_str::<Value>(json).ok());
        parsed.as_ref() == Some(&value)
    })
}

/// An image block, if a request can carry it: a provider refuses the whole request, and every
/// later one of the thread, for one it cannot read. The type is the one the bytes show, not the
/// one the server names.
fn image(data: String, is_error: &mut bool) -> Result<tools::Content, String> {
    let Some(bytes) = decode(data) else {
        return Err("it is not valid base64".to_owned());
    };
    if bytes.len() > IMAGE_MAX_BYTES {
        *is_error = true;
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
