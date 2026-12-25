//! Images on their way to a provider: base64 in both directions, and an image file read as the
//! base64 a request sends.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::Simd;
use base64::engine::general_purpose::PAD;

use crate::cached;

/// Standard base64 with padding, in vector code where the processor has AVX2 (or NEON).
pub static BASE64: LazyLock<Simd> = LazyLock::new(|| Simd::standard(PAD));

/// Decodes `text` in its own memory, so an image is never held as text and as bytes at once.
/// `None` when it is not valid base64.
pub fn decode(text: String) -> Option<Vec<u8>> {
    const TEXT: usize = 16 * 1024;
    const BYTES: usize = TEXT / 4 * 3;
    let mut bytes = text.into_bytes();
    let mut piece = [0; BYTES];
    let (mut read, mut written) = (0, 0);
    while read < bytes.len() {
        let end = bytes.len().min(read + TEXT);
        let decoded = BASE64.decode_slice(&bytes[read..end], &mut piece).ok()?;
        // Padding is valid at the end of the text only.
        if end < bytes.len() && decoded < BYTES {
            return None;
        }
        bytes[written..written + decoded].copy_from_slice(&piece[..decoded]);
        (read, written) = (end, written + decoded);
    }
    bytes.truncate(written);
    bytes.shrink_to_fit();
    Some(bytes)
}

/// An image file as base64, read in pieces, so a large image never sits in memory whole.
pub struct ImageText {
    path: PathBuf,
    /// Open from the first `read` on.
    open: Option<Open>,
}

struct Open {
    file: File,
    /// Whether `cached::read` may read it.
    never_waits: bool,
    /// Its size when it was opened. It can hold more: something else may add to it, and some file
    /// systems give 0 for a file they make up as it is read.
    size: u64,
    /// Where the next read starts.
    at: u64,
}

impl ImageText {
    pub fn new(path: PathBuf) -> ImageText {
        ImageText { path, open: None }
    }

    /// Adds the next piece to `out`, at most `room` bytes, which has to be 4 or more. Returns
    /// `false` after the last piece. What the page cache holds is read here. The blocking pool
    /// opens the file and reads the rest, and is done with a piece before this returns. `out` is
    /// lost when it fails.
    pub async fn read(&mut self, out: &mut Vec<u8>, room: usize) -> io::Result<bool> {
        // Whole groups of 3 bytes, so the pieces join to the base64 of the file. They are read to
        // the end of the room, where their text does not overtake them.
        let groups = room / 4;
        let (start, most) = (out.len(), groups * 3);
        let raw = start + groups;
        out.resize(raw + most, 0);
        let (mut len, mut ended) = (0, false);
        if let Some(open) = &mut self.open {
            len = open.read_cached(&mut out[raw..]);
            // Without a cached read the size may have to come from a server, as with NFS.
            ended = len > 0 && open.at_end()?;
        }
        if len < most && !ended {
            let (path, open) = (self.path.clone(), self.open.take());
            let mut bytes = std::mem::take(out);
            let read = tokio::task::spawn_blocking(move || {
                let mut open = open.map_or_else(|| Open::new(&path), Ok)?;
                let len = len + open.fill(&mut bytes[raw + len..])?;
                let ended = len < most || open.at_end()?;
                Ok::<_, io::Error>((open, bytes, len, ended))
            });
            let open;
            (open, *out, len, ended) = read.await.map_err(io::Error::other)??;
            self.open = Some(open);
        }
        encode(out, start, raw, len);
        Ok(!ended)
    }
}

impl Open {
    fn new(path: &Path) -> io::Result<Open> {
        let file = File::open(path)?;
        Ok(Open {
            never_waits: cached::never_waits(&file),
            size: file.metadata()?.len(),
            file,
            at: 0,
        })
    }

    /// Reads on what the page cache holds, and returns how many bytes.
    fn read_cached(&mut self, buffer: &mut [u8]) -> usize {
        if !self.never_waits {
            return 0;
        }
        let read = cached::read(&self.file, buffer, self.at);
        self.at += read as u64;
        read
    }

    /// Reads on until `buffer` is full or the file ends, and returns how many bytes.
    fn fill(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(self.at))?;
        let mut len = 0;
        while len < buffer.len() {
            match self.file.read(&mut buffer[len..]) {
                Ok(0) if self.at < self.size => {
                    let error = "the file was cut short while it was read";
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, error));
                }
                Ok(0) => break,
                Ok(read) => {
                    len += read;
                    self.at += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(len)
    }

    /// Whether the file certainly ends here. Otherwise a read finds out.
    fn at_end(&self) -> io::Result<bool> {
        Ok(self.at > 0 && self.at == self.size && self.file.metadata()?.len() == self.size)
    }
}

/// Turns the `len` bytes from `raw` on into their base64, from `start` on, and drops what is after.
fn encode(out: &mut Vec<u8>, start: usize, raw: usize, len: usize) {
    const PIECE: usize = 12 * 1024;
    let mut piece = [0; PIECE];
    let mut end = start;
    for at in (raw..raw + len).step_by(PIECE) {
        let bytes = &mut piece[..PIECE.min(raw + len - at)];
        bytes.copy_from_slice(&out[at..at + bytes.len()]);
        end += BASE64
            .encode_slice(bytes, &mut out[end..])
            .expect("the text fits");
    }
    out.truncate(end);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::{BASE64, ImageText, decode};
    use crate::tools::test_support::Scratch;

    fn bytes(len: usize) -> Vec<u8> {
        (0..len as u64)
            .map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8)
            .collect()
    }

    #[test]
    fn text_is_the_same_as_from_the_scalar_engine_and_decodes_in_place() {
        for len in (0..200).chain([12_287, 12_288, 12_289, 24_576, 100_000]) {
            let bytes = bytes(len);
            let text = STANDARD.encode(&bytes);
            assert_eq!(BASE64.encode(&bytes), text);
            assert_eq!(decode(text), Some(bytes), "{len}");
        }
    }

    #[test]
    fn text_with_a_fault_does_not_decode() {
        let good = STANDARD.encode(bytes(30_000));
        let with = |at: usize, fault: &str| {
            let mut text = good.clone();
            text.replace_range(at..at + fault.len(), fault);
            text
        };
        // The end of the first piece, the middle of a vector, and the last character.
        for text in [
            with(16_383, "="),
            with(16_382, "=="),
            with(20_005, "\n"),
            with(good.len() - 1, "!"),
            good[..good.len() - 1].to_owned(),
        ] {
            assert!(STANDARD.decode(&text).is_err());
            assert_eq!(decode(text), None);
        }
    }

    #[tokio::test]
    async fn pieces_of_a_file_join_to_its_base64() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        for len in [0, 1, 3, 48_000, 49_152, 98_304, 100_001] {
            let bytes = bytes(len);
            fs::write(&path, &bytes).unwrap();
            for room in [4, 7, 5000, 65_536] {
                if len / room > 1000 {
                    continue;
                }
                let mut image = ImageText::new(path.clone());
                let mut text = b"data:".to_vec();
                loop {
                    let before = text.len();
                    let more = image.read(&mut text, room).await.unwrap();
                    assert!(text.len() - before <= room);
                    if !more {
                        break;
                    }
                }
                let expected = format!("data:{}", STANDARD.encode(&bytes));
                assert!(text == expected.as_bytes(), "{len} bytes in room {room}");
            }
        }
    }

    #[tokio::test]
    async fn a_missing_file_and_one_cut_short_fail() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        let mut text = Vec::new();
        let missing = ImageText::new(path.clone()).read(&mut text, 4096).await;
        assert_eq!(missing.unwrap_err().kind(), std::io::ErrorKind::NotFound);

        fs::write(&path, bytes(10_000)).unwrap();
        let mut image = ImageText::new(path.clone());
        assert!(image.read(&mut text, 4096).await.unwrap());
        fs::write(&path, bytes(4000)).unwrap();
        let cut = image.read(&mut text, 4096).await;
        assert_eq!(cut.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// As the release did, which read until the file ended.
    #[tokio::test]
    async fn a_file_that_grows_and_one_without_a_size_are_read_to_their_end() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        for (first, whole) in [(10_000, 30_000), (3072, 6144), (3073, 9000)] {
            let bytes = bytes(whole);
            fs::write(&path, &bytes[..first]).unwrap();
            let mut image = ImageText::new(path.clone());
            let mut text = Vec::new();
            assert!(image.read(&mut text, 2048).await.unwrap());
            fs::write(&path, &bytes).unwrap();
            while image.read(&mut text, 4096).await.unwrap() {}
            assert!(text == STANDARD.encode(&bytes).as_bytes(), "{first}");
        }

        #[cfg(target_os = "linux")]
        {
            assert_eq!(fs::metadata("/proc/version").unwrap().len(), 0);
            let mut image = ImageText::new("/proc/version".into());
            let mut text = Vec::new();
            while image.read(&mut text, 16).await.unwrap() {}
            let expected = STANDARD.encode(fs::read("/proc/version").unwrap());
            assert_eq!(text, expected.as_bytes());
        }
    }
}
