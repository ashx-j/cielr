//! Images on their way to a provider: base64 in both directions, and an image file read as the
//! base64 a request sends.

use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::Simd;
use base64::engine::general_purpose::PAD;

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
    file: Option<File>,
    /// Bytes of `file` that no `read` has encoded yet.
    left: u64,
    /// The bytes one `read` encodes. Kept for the next one.
    raw: Vec<u8>,
}

impl ImageText {
    pub fn new(path: PathBuf) -> ImageText {
        ImageText {
            path,
            file: None,
            left: 0,
            raw: Vec::new(),
        }
    }

    /// Adds the next piece to `out`, at most `room` bytes, which has to be 4 or more. Returns
    /// `false` after the last piece. What the page cache holds is read here. The blocking pool
    /// opens the file and reads the rest, and is done with a piece before this returns.
    pub async fn read(&mut self, out: &mut Vec<u8>, room: usize) -> io::Result<bool> {
        // Whole groups of 3 bytes, so the pieces join to the base64 of the file.
        let most = room / 4 * 3;
        self.raw.clear();
        self.raw.reserve_exact(most);
        let want = self.left.min(most as u64) as usize;
        if let Some(file) = &self.file {
            read_cached(file, &mut self.raw, want);
        }
        if self.file.is_none() || self.raw.len() < want {
            let (path, open) = (self.path.clone(), self.file.take().zip(Some(self.left)));
            let raw = std::mem::take(&mut self.raw);
            let read = tokio::task::spawn_blocking(move || read_rest(path, open, raw, most));
            let (file, left, raw) = read.await.map_err(io::Error::other)??;
            (self.file, self.left, self.raw) = (Some(file), left, raw);
        }
        self.left -= self.raw.len() as u64;
        let start = out.len();
        out.resize(start + self.raw.len().div_ceil(3) * 4, 0);
        BASE64
            .encode_slice(&self.raw, &mut out[start..])
            .expect("the text fits");
        Ok(self.left > 0)
    }
}

/// Fills `raw` up to `most` bytes, or to the end of the file. `open` is the file with the bytes
/// that were left before the ones in `raw`. Without it the file at `path` is opened.
fn read_rest(
    path: PathBuf,
    open: Option<(File, u64)>,
    mut raw: Vec<u8>,
    most: usize,
) -> io::Result<(File, u64, Vec<u8>)> {
    let (file, left) = match open {
        Some(open) => open,
        None => {
            let file = File::open(path)?;
            let size = file.metadata()?.len();
            (file, size)
        }
    };
    let want = left.min(most as u64);
    (&file)
        .take(want - raw.len() as u64)
        .read_to_end(&mut raw)?;
    if (raw.len() as u64) < want {
        let error = "the file was cut short while it was read";
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, error));
    }
    Ok((file, left, raw))
}

/// Reads on in `file` into the spare room of `raw`, at most `most` bytes and only what the page
/// cache holds, so it never waits for a disk. Adds nothing where the system or the file system has
/// no such read.
#[cfg(target_os = "linux")]
fn read_cached(file: &File, raw: &mut Vec<u8>, most: usize) {
    use std::os::fd::AsRawFd;
    let room = &mut raw.spare_capacity_mut()[..most];
    let part = libc::iovec {
        iov_base: room.as_mut_ptr().cast(),
        iov_len: room.len(),
    };
    // SAFETY: `part` describes `room`, which outlives the call. Offset -1 is the file's position.
    let read = unsafe { libc::preadv2(file.as_raw_fd(), &part, 1, -1, libc::RWF_NOWAIT) };
    if let Ok(read) = usize::try_from(read) {
        // SAFETY: the kernel wrote `read` bytes into the spare room.
        unsafe { raw.set_len(raw.len() + read) };
    }
}

#[cfg(not(target_os = "linux"))]
fn read_cached(_: &File, _: &mut Vec<u8>, _: usize) {}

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
}
