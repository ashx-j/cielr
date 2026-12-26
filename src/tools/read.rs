//! `read`: a text file from a line on, or an image as image content.
//!
//! Text is read in one pass that keeps only the lines it shows, so a large file costs no more
//! memory than the result. The pass stops on cancel, so an interrupted read frees its pool
//! thread. Only regular files are read.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::sync::Arc;

use memchr::{memchr, memchr_iter};
use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::format_size;
use super::{
    CancelSignal, Content, Private, ToolContext, ToolOutput, count, refuse_special, resolve,
    text_output,
};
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
    Private::of_reader(ctx).check(path, &args.path)?;
    refuse_special(path, &args.path)?;
    let fail = |e: std::io::Error| format!("Could not read {}: {e}", args.path);
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path).map_err(fail)?);
    let mime_type = start_type(&mut reader).map_err(fail)?;
    if let Some(mime_type) = mime_type {
        return read_image(reader.into_inner(), mime_type, &args.path);
    }
    read_text(reader, args, cancel)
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

/// How many bytes `image_type` looks at.
const IMAGE_TYPE_BYTES: usize = 12;

/// The type of an image file by its first bytes, if a provider takes that type.
pub fn image_type(magic: &[u8]) -> Option<&'static str> {
    match magic {
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// Whether an image reaches the mark its format ends with. A provider refuses a request with an
/// image that was cut short, and the image stays in every later request of the thread.
pub fn has_image_end(mime_type: &str, bytes: &[u8]) -> bool {
    let holds = |mark: &[u8]| bytes.windows(mark.len()).rev().any(|part| part == mark);
    match mime_type {
        "image/png" => holds(b"IEND"),
        "image/jpeg" => holds(&[0xFF, 0xD9]),
        // Some writers pad the file after its end.
        "image/gif" => bytes[bytes.len().saturating_sub(16)..].contains(&b';'),
        _ => match bytes.get(4..8) {
            Some(&[a, b, c, d]) => bytes.len() - 8 >= u32::from_le_bytes([a, b, c, d]) as usize,
            _ => false,
        },
    }
}

fn read_image(
    mut file: File,
    mime_type: &'static str,
    shown_path: &str,
) -> Result<ToolOutput, String> {
    let size = file.metadata().map_err(|e| e.to_string())?.len() as usize;
    if size > IMAGE_MAX_BYTES {
        return Err(format!(
            "Image {shown_path} is {size} bytes, over the limit of {IMAGE_MAX_BYTES} bytes for one image."
        ));
    }
    let mut bytes = Vec::with_capacity(size);
    file.rewind().map_err(|e| e.to_string())?;
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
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
                data: Arc::new(bytes),
            },
        ],
        ..ToolOutput::default()
    })
}

/// Why `read_text` stopped collecting lines.
#[derive(PartialEq)]
enum Stop {
    End,
    UserLimit,
    Lines,
    Bytes,
}

fn read_text(
    reader: BufReader<File>,
    args: &Args,
    cancel: &CancelSignal,
) -> Result<ToolOutput, String> {
    let start = count(args.offset.as_ref()).unwrap_or(1).max(1);
    let user_limit = count(args.limit.as_ref()).unwrap_or(usize::MAX);
    let mut lines = Lines::new(reader, cancel);
    while lines.at < start && lines.next(None).map_err(|e| e.to_string())?.is_some() {}

    let mut shown_text = Vec::new();
    let mut line = Vec::new();
    let (mut shown, mut stop, mut long_line) = (0, Stop::End, 0);
    loop {
        if shown == user_limit {
            stop = Stop::UserLimit;
            break;
        }
        if shown == TOOL_RESULT_MAX_LINES {
            stop = Stop::Lines;
            break;
        }
        line.clear();
        let Some(length) = lines.next(Some(&mut line)).map_err(|e| e.to_string())? else {
            break;
        };
        let separator = usize::from(shown > 0);
        if shown_text.len() + separator + length > TOOL_RESULT_MAX_BYTES {
            (stop, long_line) = (Stop::Bytes, length);
            break;
        }
        if separator == 1 {
            shown_text.push(b'\n');
        }
        shown_text.extend_from_slice(&line);
        shown += 1;
    }
    if stop != Stop::End {
        lines.count_rest().map_err(|e| e.to_string())?;
    }
    let total = lines.total();
    if start > total.max(1) {
        return Err(format!(
            "Offset {start} is beyond end of file ({total} lines total)"
        ));
    }

    let end = start + shown - 1;
    // First, because it checks 16 bytes at a time, not 1, and copies nothing.
    let mut text = String::from_utf8(shown_text)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if end < total {
        let next = end + 1;
        let limit = format_size(TOOL_RESULT_MAX_BYTES);
        let notice = match stop {
            Stop::Bytes if shown == 0 => {
                return Ok(text_output(format!(
                    "[Line {start} is {}, exceeds {limit} limit. Use bash: sed -n '{start}p' {} | head -c {TOOL_RESULT_MAX_BYTES}]",
                    format_size(long_line),
                    args.path
                )));
            }
            Stop::Bytes => {
                format!(
                    "[Showing lines {start}-{end} of {total} ({limit} limit). Use offset={next} to continue.]"
                )
            }
            Stop::UserLimit => {
                format!(
                    "[{} more lines in file. Use offset={next} to continue.]",
                    total - end
                )
            }
            Stop::Lines | Stop::End => {
                format!("[Showing lines {start}-{end} of {total}. Use offset={next} to continue.]")
            }
        };
        text.push_str("\n\n");
        text.push_str(&notice);
    }
    Ok(text_output(text))
}

/// Reads a file line by line and counts every line, kept or not. Fails with "Operation
/// aborted" once `cancel` fires.
struct Lines<'a> {
    reader: BufReader<File>,
    cancel: &'a CancelSignal,
    /// The number of the line the next call to `next` reads, from 1.
    at: usize,
    /// Whether the last byte read was a newline, or nothing was read yet.
    ended_line: bool,
}

impl<'a> Lines<'a> {
    fn new(reader: BufReader<File>, cancel: &'a CancelSignal) -> Self {
        Lines {
            reader,
            cancel,
            at: 1,
            ended_line: true,
        }
    }

    /// Reads one line and returns its length without the newline, or `None` at the end of the
    /// file. Keeps up to `TOOL_RESULT_MAX_BYTES + 1` bytes of it in `keep`.
    fn next(&mut self, mut keep: Option<&mut Vec<u8>>) -> std::io::Result<Option<usize>> {
        let mut length = 0;
        loop {
            let buffer = self.buffer()?;
            if buffer.is_empty() {
                return Ok((length > 0).then_some(length));
            }
            let newline = memchr(b'\n', buffer);
            let piece = &buffer[..newline.unwrap_or(buffer.len())];
            if let Some(keep) = keep.as_deref_mut() {
                let room = (TOOL_RESULT_MAX_BYTES + 1).saturating_sub(keep.len());
                keep.extend_from_slice(&piece[..piece.len().min(room)]);
            }
            length += piece.len();
            let used = piece.len() + usize::from(newline.is_some());
            self.ended_line = newline.is_some();
            self.reader.consume(used);
            if newline.is_some() {
                self.at += 1;
                return Ok(Some(length));
            }
        }
    }

    /// Reads the rest of the file.
    fn count_rest(&mut self) -> std::io::Result<()> {
        loop {
            let buffer = self.buffer()?;
            let Some(last) = buffer.last() else {
                return Ok(());
            };
            let (used, ended_line) = (buffer.len(), *last == b'\n');
            self.at += memchr_iter(b'\n', buffer).count();
            self.ended_line = ended_line;
            self.reader.consume(used);
        }
    }

    /// What was read and not used yet, empty at the end of the file.
    fn buffer(&mut self) -> std::io::Result<&[u8]> {
        // Checked once per 64 KiB read from the file, not once per line.
        if self.reader.buffer().is_empty() && self.cancel.is_cancelled() {
            return Err(std::io::Error::other("Operation aborted"));
        }
        self.reader.fill_buf()
    }

    /// Lines in the file, once it was read to the end.
    fn total(&self) -> usize {
        self.at - usize::from(self.ended_line)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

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
                "line 10\nline 11\n\n[2989 more lines in file. Use offset=12 to continue.]"
            );

            let out = call("read", json!({"path": "a.txt"}), &ctx).await;
            assert!(text(&out).starts_with("line 1\n"));
            assert!(text(&out).ends_with(
                "line 2000\n\n[Showing lines 1-2000 of 3000. Use offset=2001 to continue.]"
            ));

            let out = call("read", json!({"path": "a.txt", "offset": 2999}), &ctx).await;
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
                "\n\n[Showing lines 1-512 of 1000 (50.0KB limit). Use offset=513 to continue.]"
            ));
            assert!(text(&out).len() < crate::limits::TOOL_RESULT_MAX_BYTES + 100);
        });
    }

    #[test]
    fn read_stops_counting_lines_on_cancel() {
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

    #[test]
    fn read_returns_an_image_as_image_content() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let png = b"\x89PNG\r\n\x1a\nIEND";
            write_file(&scratch.path("a.png"), png);
            let out = call("read", json!({"path": "a.png"}), &scratch.context()).await;
            assert!(!out.is_error);
            assert_eq!(
                out.content[1],
                Content::Image {
                    mime_type: "image/png",
                    data: Arc::new(b"\x89PNG\r\n\x1a\nIEND".to_vec())
                }
            );
        });
    }

    #[test]
    fn an_image_that_is_cut_short_has_no_end() {
        for (mime_type, image) in [
            ("image/png", b"\x89PNG\r\n\x1a\n\0\0\0\0IEND".as_slice()),
            ("image/jpeg", b"\xff\xd8\xff\xe0\0\x02\xff\xd9"),
            ("image/gif", b"GIF89a\x01\0\x01\0;"),
            ("image/webp", b"RIFF\x06\0\0\0WEBPVP"),
        ] {
            assert!(has_image_end(mime_type, image), "{mime_type}");
            let cut = &image[..image.len() - 1];
            assert!(!has_image_end(mime_type, cut), "{mime_type}");
        }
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
