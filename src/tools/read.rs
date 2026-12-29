//! `read`: a text file from a line on, or an image as image content.
//!
//! A page needs only the lines through its last one and a look at whether more bytes follow.
//! Checking for cancellation on each file read also covers skipping to a distant offset.

mod image;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Number;

use image::IMAGE_TYPE_BYTES;
pub use image::{has_image_end, image_type};

use super::truncate::format_size;
use super::{CancelSignal, Content, Private, ToolContext, ToolOutput, count, resolve, text_output};
use crate::limits::{IMAGE_MAX_BYTES, TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Number>,
}

pub fn run(args: &Args, ctx: &ToolContext, cancel: &CancelSignal) -> Result<ToolOutput, String> {
    let path = &resolve(&ctx.cwd, &args.path);
    let fail = |e: io::Error| {
        if cancel.is_cancelled() {
            "Operation aborted".to_owned()
        } else {
            format!("Could not read {}: {e}", args.path)
        }
    };
    let (_, file) = Private::of_reader(ctx).open(path, &args.path)?;
    let file = Cancellable {
        file: file.map_err(fail)?,
        cancel,
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mime_type = start_type(&mut reader).map_err(fail)?;
    if let Some(mime_type) = mime_type {
        let size = reader.get_ref().file.metadata().map_err(fail)?.len();
        return read_image(reader, size, mime_type, &args.path);
    }
    read_text(reader, args).map_err(|e| e.to_string())
}

struct Cancellable<'a> {
    file: File,
    cancel: &'a CancelSignal,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("Operation aborted"));
        }
        self.file.read(buf)
    }
}

impl Seek for Cancellable<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

/// `image_type` of a file, whose reader stays at the start.
fn start_type(reader: &mut BufReader<impl Read + Seek>) -> std::io::Result<Option<&'static str>> {
    let start = reader.fill_buf()?;
    if start.len() >= IMAGE_TYPE_BYTES {
        return Ok(image_type(start));
    }
    // The file ends here, or its file system gave less than there is.
    let mut start = Vec::with_capacity(IMAGE_TYPE_BYTES);
    let mut first = reader.by_ref().take(IMAGE_TYPE_BYTES as u64);
    first.read_to_end(&mut start)?;
    reader.rewind()?;
    Ok(image_type(&start))
}

fn read_image(
    reader: BufReader<impl Read>,
    size: u64,
    mime_type: &'static str,
    shown_path: &str,
) -> Result<ToolOutput, String> {
    if size > IMAGE_MAX_BYTES as u64 {
        return Err(format!(
            "Image {shown_path} is {size} bytes, over the limit of {IMAGE_MAX_BYTES} bytes for one image."
        ));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    bytes.extend_from_slice(reader.buffer());
    reader
        .into_inner()
        .take((IMAGE_MAX_BYTES + 1).saturating_sub(bytes.len()) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(format!(
            "Image {shown_path} exceeds the limit of {IMAGE_MAX_BYTES} bytes for one image."
        ));
    }
    if !has_image_end(mime_type, &bytes) {
        return Err(format!(
            "Image {shown_path} is cut short, so it cannot be shown."
        ));
    }
    Ok(ToolOutput {
        content: vec![
            Content::Text(format!("Read image file [{mime_type}]")),
            Content::Image {
                mime_type,
                data: Arc::new(bytes.into()),
            },
        ],
        ..ToolOutput::default()
    })
}

fn read_text(mut reader: impl BufRead, args: &Args) -> io::Result<ToolOutput> {
    let start = count(args.offset.as_ref()).unwrap_or(1).max(1);
    let limit = count(args.limit.as_ref())
        .unwrap_or(usize::MAX)
        .min(TOOL_RESULT_MAX_LINES);
    let mut next = 1;
    while next < start && reader.skip_until(b'\n')? != 0 {
        next += 1;
    }
    if start > 1 && (next < start || reader.fill_buf()?.is_empty()) {
        return Err(io::Error::other(format!(
            "Offset {start} is beyond end of file ({} lines total)",
            next - 1
        )));
    }

    let mut text = String::new();
    let mut line = Vec::new();
    while !reader.fill_buf()?.is_empty() {
        let shown = next - start;
        if shown == limit {
            if shown == 0 {
                text.push_str(&format!(
                    "[More lines in file. Use offset={next} to continue.]"
                ));
            } else {
                text.push_str(&format!(
                    "\n\n[Showing lines {start}-{}. Use offset={next} to continue.]",
                    next - 1
                ));
            }
            break;
        }

        line.clear();
        let used = text.len() + usize::from(shown > 0);
        let room = TOOL_RESULT_MAX_BYTES.saturating_sub(used);
        reader
            .by_ref()
            .take(room as u64 + 1)
            .read_until(b'\n', &mut line)?;
        let decoded = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(&line));
        if used + decoded.len() > TOOL_RESULT_MAX_BYTES {
            let size = format_size(TOOL_RESULT_MAX_BYTES);
            if shown == 0 {
                return Ok(text_output(format!(
                    "[Line {start} exceeds {size} limit. Use bash: sed -n '{start}p' {} | head -c {TOOL_RESULT_MAX_BYTES}]",
                    args.path
                )));
            }
            text.push_str(&format!(
                "\n\n[Showing lines {start}-{} ({size} limit). Use offset={next} to continue.]",
                next - 1
            ));
            break;
        }
        if shown > 0 {
            text.push('\n');
        }
        text.push_str(&decoded);
        next += 1;
    }
    Ok(text_output(text))
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use crate::limits::{IMAGE_MAX_BYTES, TOOL_RESULT_MAX_BYTES};
    use crate::tools::test_support::{Scratch, call, run_test, text, write_file};
    use crate::tools::{CancelSignal, Content, has_image_end};

    #[test]
    fn read_honors_offset_and_limit_and_says_where_it_stopped() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let lines: String = (1..=3000).map(|n| format!("line {n}\n")).collect();
            write_file(&scratch.path("a.txt"), lines);

            let out = call(
                "read",
                json!({"path": "a.txt", "offset": 10, "limit": 2}),
                &ctx,
            )
            .await;
            assert_eq!(
                text(&out),
                "line 10\nline 11\n\n[Showing lines 10-11. Use offset=12 to continue.]"
            );

            let out = call("read", json!({"path": "a.txt"}), &ctx).await;
            assert!(text(&out).starts_with("line 1\n"));
            assert!(
                text(&out)
                    .ends_with("line 2000\n\n[Showing lines 1-2000. Use offset=2001 to continue.]")
            );

            let out = call(
                "read",
                json!({"path": "a.txt", "offset": 2999, "limit": 2}),
                &ctx,
            )
            .await;
            assert_eq!(text(&out), "line 2999\nline 3000");

            let out = call("read", json!({"path": "a.txt", "offset": 3001}), &ctx).await;
            assert!(out.is_error);
            assert_eq!(
                text(&out),
                "Offset 3001 is beyond end of file (3000 lines total)"
            );
        });
    }

    #[test]
    fn read_shows_a_replacement_character_for_bytes_that_are_no_text() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            write_file(&scratch.path("a.txt"), b"a\xffb\n\xe6\x97 \xc3\xa9\n");
            let out = call("read", json!({"path": "a.txt"}), &scratch.context()).await;
            assert!(!out.is_error);
            assert_eq!(text(&out), "a\u{fffd}b\n\u{fffd} \u{e9}");
        });
    }

    #[test]
    fn read_stops_at_50_kb() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let line = "x".repeat(99);
            write_file(&scratch.path("wide.txt"), format!("{line}\n").repeat(1000));
            let out = call("read", json!({"path": "wide.txt"}), &scratch.context()).await;
            // 512 lines of 100 bytes fit in 51,200 bytes; the 513th does not.
            assert!(text(&out).ends_with(
                "\n\n[Showing lines 1-512 (50.0KB limit). Use offset=513 to continue.]"
            ));
            assert!(text(&out).len() < crate::limits::TOOL_RESULT_MAX_BYTES + 100);
        });
    }

    #[test]
    fn read_budgets_replacement_characters_before_adding_a_line() {
        let args = super::Args {
            path: "a.txt".into(),
            offset: None,
            limit: None,
        };
        let invalid = vec![0xff; TOOL_RESULT_MAX_BYTES];
        let out = super::read_text(invalid.as_slice(), &args).unwrap();
        assert!(text(&out).starts_with("[Line 1 exceeds 50.0KB limit."));

        let mut bytes = vec![b'x'; TOOL_RESULT_MAX_BYTES - 3];
        bytes.extend_from_slice(b"\n\xff\nlast");
        let out = super::read_text(bytes.as_slice(), &args).unwrap();
        assert!(
            text(&out).ends_with("[Showing lines 1-1 (50.0KB limit). Use offset=2 to continue.]")
        );
        let args = super::Args {
            offset: Some(2.into()),
            ..args
        };
        let out = super::read_text(bytes.as_slice(), &args).unwrap();
        assert_eq!(text(&out), "\u{fffd}\nlast");
    }

    #[test]
    fn a_page_does_not_read_the_rest_of_the_file() {
        let mut bytes = Cursor::new(b"first\nsecond\n".repeat(100_000));
        for (offset, line) in [(1, "first"), (2, "second")] {
            bytes.set_position(0);
            let args = super::Args {
                path: "a.txt".into(),
                offset: Some(offset.into()),
                limit: Some(1.into()),
            };
            let out = super::read_text(BufReader::with_capacity(16, &mut bytes), &args).unwrap();
            assert_eq!(bytes.position(), 16);
            assert_eq!(
                text(&out),
                format!(
                    "{line}\n\n[Showing lines {offset}-{offset}. Use offset={} to continue.]",
                    offset + 1
                )
            );
        }
    }

    #[test]
    fn read_stops_on_cancel() {
        let scratch = Scratch::new();
        write_file(&scratch.path("a.txt"), "one\ntwo\n");
        let args = super::Args {
            path: "a.txt".into(),
            offset: None,
            limit: None,
        };
        let cancel = CancelSignal::default();
        cancel.cancel();
        let result = super::run(&args, &scratch.context(), &cancel);
        assert_eq!(result.err().as_deref(), Some("Operation aborted"));
    }

    #[test]
    fn read_write_and_edit_refuse_what_is_not_a_regular_file() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            #[cfg(unix)]
            let fifo = scratch.path("fifo");
            #[cfg(unix)]
            let paths = {
                let status = std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap();
                assert!(status.success());
                ["/dev/zero", fifo.to_str().unwrap()]
            };
            #[cfg(windows)]
            let paths = ["nul", r"new\NUL", r"\\.\pipe\cielr-test"];
            for path in paths {
                let expected = format!("Not a regular file: {path}");
                let out = call("read", json!({"path": path}), &ctx).await;
                assert_eq!((out.is_error, text(&out)), (true, expected.as_str()));
                let args = json!({"path": path, "content": "x"});
                let out = call("write", args, &ctx).await;
                assert_eq!((out.is_error, text(&out)), (true, expected.as_str()));
                let edits = json!([{"oldText": "a", "newText": "b"}]);
                let out = call("edit", json!({"path": path, "edits": edits}), &ctx).await;
                assert_eq!((out.is_error, text(&out)), (true, expected.as_str()));
            }
        });
    }

    #[test]
    fn an_image_is_known_when_its_start_comes_in_pieces() {
        struct Pieces(Cursor<&'static [u8]>);
        impl Read for Pieces {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let size = buffer.len().min(5);
                self.0.read(&mut buffer[..size])
            }
        }
        impl Seek for Pieces {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        let files: [(&[u8], _); 3] = [
            (b"RIFF\x04\0\0\0WEBPmore", Some("image/webp")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF, a text", None),
        ];
        for (file, expected) in files {
            let mut reader = BufReader::new(Pieces(Cursor::new(file)));
            assert_eq!(super::start_type(&mut reader).unwrap(), expected);
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, file);
        }
    }

    // A 1-pixel PNG whose title contains IEND and a JPEG with an end marker in its comment.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADHRFWHRUaXRsZQBGUklFTkStQUiDAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD//gAE/9n/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AP7//2Q==";

    #[test]
    fn read_returns_only_complete_images_as_image_content() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let png = crate::image::decode(PNG.into()).unwrap();
            let path = scratch.path("a.png");
            for cut in [
                b"\x89PNG\r\n\x1a\nIEND".as_slice(),
                &png[..png.len() - 12],
                &png[..png.len() - 1],
            ] {
                write_file(&path, cut);
                let out = call("read", json!({"path": "a.png"}), &scratch.context()).await;
                assert!(out.is_error);
                assert!(matches!(out.content.as_slice(), [Content::Text(_)]));
            }
            write_file(&path, &png);
            let out = call("read", json!({"path": "a.png"}), &scratch.context()).await;
            assert!(!out.is_error);
            assert_eq!(
                out.content[1],
                Content::Image {
                    mime_type: "image/png",
                    data: Arc::new(png.into())
                }
            );
        });
    }

    #[test]
    fn an_image_that_is_cut_short_has_no_end() {
        for (mime_type, data) in [
            ("image/png", PNG),
            ("image/jpeg", JPEG),
            (
                "image/gif",
                "R0lGODdhAQABAIEAAAAAAAAAAAAAAAAAACwAAAAAAQABAAAIBAABBAQAOw==",
            ),
            (
                "image/webp",
                "UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAUAmJaQAA3AA/v02aAA=",
            ),
        ] {
            let image = crate::image::decode(data.into()).unwrap();
            assert!(has_image_end(mime_type, &image), "{mime_type}");
            for end in 0..image.len() {
                assert!(
                    !has_image_end(mime_type, &image[..end]),
                    "{mime_type} at {end}"
                );
            }
        }
    }

    #[test]
    fn read_bounds_an_image_that_grew_after_the_size_check() {
        let scratch = Scratch::new();
        let path = scratch.path("growing.png");
        write_file(&path, crate::image::decode(PNG.into()).unwrap());
        let mut file = std::fs::File::open(&path).unwrap();
        let mut reader = BufReader::new(&mut file);
        assert_eq!(super::start_type(&mut reader).unwrap(), Some("image/png"));
        let size = reader.get_ref().metadata().unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(2 * IMAGE_MAX_BYTES as u64)
            .unwrap();
        let error = super::read_image(reader, size, "image/png", "growing.png").unwrap_err();
        assert!(error.contains("exceeds the limit"));
        assert_eq!(file.stream_position().unwrap(), IMAGE_MAX_BYTES as u64 + 1);
    }

    #[test]
    fn read_refuses_an_image_over_5_mib() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let mut jpeg = vec![0xFF, 0xD8, 0xFF];
            jpeg.resize(crate::limits::IMAGE_MAX_BYTES + 1, 0);
            write_file(&scratch.path("big.jpg"), jpeg);
            let out = call("read", json!({"path": "big.jpg"}), &scratch.context()).await;
            assert!(out.is_error);
            assert_eq!(
                text(&out),
                "Image big.jpg is 5242881 bytes, over the limit of 5242880 bytes for one image."
            );
        });
    }
}
