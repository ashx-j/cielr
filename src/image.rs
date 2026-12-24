//! Images on their way to a provider: base64 in both directions, and an image file read as the
//! base64 a request sends.

use std::io;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use base64::engine::Simd;
use base64::engine::general_purpose::PAD;

use crate::session::history::SessionFile;
use crate::tasks::spawn_blocking;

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
    /// Open from the first `read` on, with its size.
    file: Option<(Arc<SessionFile>, u64)>,
    /// Where the next piece starts in the file.
    at: u64,
    /// The bytes one `read` encodes. Kept for the next one.
    raw: Vec<u8>,
}

impl ImageText {
    pub fn new(path: PathBuf) -> ImageText {
        ImageText {
            path,
            file: None,
            at: 0,
            raw: Vec::new(),
        }
    }

    /// Writes the next piece into `out`, which has to have room for 4 bytes or more. Returns how many
    /// bytes it wrote, and `false` after the last piece. What the page cache holds is read here. The
    /// blocking pool opens the file and reads the rest, and is done with a piece before this returns.
    pub async fn read(&mut self, out: &mut [u8]) -> io::Result<(usize, bool)> {
        let (file, size) = match &self.file {
            Some(open) => open.clone(),
            None => {
                let path = self.path.clone();
                let open = move || {
                    let file = SessionFile::open(path)?;
                    let size = file.size()?;
                    Ok::<_, io::Error>((Arc::new(file), size))
                };
                let opened = spawn_blocking(open).await.map_err(io::Error::other)??;
                self.file.insert(opened).clone()
            }
        };
        // Whole groups of 3 bytes, so the pieces join to the base64 of the file.
        let len = (size - self.at).min((out.len() / 4 * 3) as u64) as usize;
        self.raw.resize(len, 0);
        let cached = file.read_cached(&mut self.raw, self.at);
        if cached < len {
            let (mut raw, at) = (mem::take(&mut self.raw), self.at + cached as u64);
            let rest = move || file.read_exact_at(&mut raw[cached..], at).map(|()| raw);
            self.raw = spawn_blocking(rest).await.map_err(io::Error::other)??;
        }
        self.at += len as u64;
        let written = BASE64.encode_slice(&self.raw, out).expect("the text fits");
        Ok((written, self.at < size))
    }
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
        for len in [0, 1, 3, 48_000, 100_001] {
            let bytes = bytes(len);
            fs::write(&path, &bytes).unwrap();
            for room in [4, 7, 5000, 65_536] {
                if len / room > 1000 {
                    continue;
                }
                let mut image = ImageText::new(path.clone());
                let (mut text, mut out) = (b"data:".to_vec(), vec![0; room]);
                loop {
                    let (written, more) = image.read(&mut out).await.unwrap();
                    text.extend_from_slice(&out[..written]);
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
        let mut out = [0; 4096];
        let missing = ImageText::new(path.clone()).read(&mut out).await;
        assert_eq!(missing.unwrap_err().kind(), std::io::ErrorKind::NotFound);

        fs::write(&path, bytes(10_000)).unwrap();
        let mut image = ImageText::new(path.clone());
        assert_eq!(image.read(&mut out).await.unwrap(), (4096, true));
        fs::write(&path, bytes(4000)).unwrap();
        let cut = image.read(&mut out).await;
        assert_eq!(cut.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }
}
