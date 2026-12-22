//! The answer to a `tools/call` as cielR's `ToolOutput`.

use std::path::Path;

use base64::Engine as _;

use super::client::{CallResult, Content};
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
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data) else {
        return Err("it is not valid base64".to_owned());
    };
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(format!("it is larger than {IMAGE_MAX_BYTES} bytes"));
    }
    match tools::image_type(&bytes) {
        Some(mime_type) if has_size(mime_type, &bytes) => {
            Ok(tools::Content::Image { mime_type, data })
        }
        Some(_) => Err("it is cut short or damaged: it has no size".to_owned()),
        None => Err("it is not a PNG, JPEG, GIF or WebP file".to_owned()),
    }
}

/// Whether the image reaches the part that holds its width and height, and neither is 0. The
/// pixels after it are not checked.
fn has_size(mime_type: &str, bytes: &[u8]) -> bool {
    let set = |at: usize, len: usize| {
        let number = bytes.get(at..at + len);
        number.is_some_and(|number| number.iter().any(|byte| *byte != 0))
    };
    match mime_type {
        "image/png" => bytes.get(12..16) == Some(b"IHDR") && set(16, 4) && set(20, 4),
        "image/gif" => set(6, 2) && set(8, 2),
        "image/webp" => match bytes.get(12..16) {
            Some(b"VP8 ") => {
                bytes.get(23..26) == Some(&[0x9D, 0x01, 0x2A]) && set(26, 2) && set(28, 2)
            }
            // Both hold the size minus 1, so any value is one.
            Some(b"VP8L") => bytes.get(20) == Some(&0x2F) && bytes.len() >= 25,
            Some(b"VP8X") => bytes.len() >= 30,
            _ => false,
        },
        _ => jpeg_frame(bytes).is_some_and(|frame| set(frame + 5, 2) && set(frame + 7, 2)),
    }
}

/// Where the segment of a JPEG that holds its size starts, after its marker.
fn jpeg_frame(bytes: &[u8]) -> Option<usize> {
    let mut at = 2;
    loop {
        let [0xFF, marker] = *bytes.get(at..at + 2)? else {
            return None;
        };
        match marker {
            // A fill byte before the marker.
            0xFF => at += 1,
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return Some(at),
            // The pixels start, or the image ends, before any size.
            0xD9 | 0xDA => return None,
            0x01 | 0xD0..=0xD8 => at += 2,
            _ => {
                let length = bytes.get(at + 2..at + 4)?;
                at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::has_size;

    #[test]
    fn an_image_has_a_size_once_its_header_is_whole() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x02".as_slice();
        let gif = b"GIF89a\x01\0\x02\0";
        let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\xc2\0\x0b\x08\0\x01\0\x02";
        let lossy = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a\x01\0\x02\0";
        let lossless = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f\0\0\0\0";
        let extended = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
        for (mime_type, image) in [
            ("image/png", png),
            ("image/gif", gif),
            ("image/jpeg", jpeg),
            ("image/webp", lossy),
            ("image/webp", lossless),
            ("image/webp", extended),
        ] {
            assert!(has_size(mime_type, image), "{mime_type}");
            assert!(
                !has_size(mime_type, &image[..image.len() - 2]),
                "{mime_type}"
            );
        }
        assert!(!has_size("image/gif", b"GIF89a\0\0\x02\0"), "no width");
    }
}
