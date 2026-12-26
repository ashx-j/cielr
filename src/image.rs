//! Images on their way to a provider: base64 in both directions, and the pieces of an image file.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::Path;
use std::sync::{LazyLock, OnceLock};

use base64::Engine as _;
use base64::engine::Simd;
use base64::engine::general_purpose::PAD;

use crate::cached;

/// Standard base64 with padding, in vector code where the processor has AVX2 (or NEON).
pub static BASE64: LazyLock<Simd> = LazyLock::new(|| Simd::standard(PAD));

/// Decodes `text` in its own memory, so an image is never held as text and as bytes at once.
/// `None` when it is not valid base64.
///
/// Inlined, `piece` would lie on the stack of every prompt, and a thread keeps the pages of its stack.
#[inline(never)]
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

/// The bytes of an image, which read as their base64 where a text is asked for. That is made at its
/// first use, so it costs nothing where only the bytes are used.
#[derive(Clone, Default)]
pub struct Image {
    bytes: Vec<u8>,
    text: OnceLock<String>,
}

impl Image {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<Vec<u8>> for Image {
    fn from(bytes: Vec<u8>) -> Image {
        Image {
            bytes,
            text: OnceLock::new(),
        }
    }
}

impl Deref for Image {
    type Target = str;

    fn deref(&self) -> &str {
        self.text.get_or_init(|| BASE64.encode(&self.bytes))
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Image) -> bool {
        self.bytes == other.bytes
    }
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Image({} bytes)", self.bytes.len())
    }
}

/// The length of the base64 of `len` bytes.
pub const fn base64_len(len: usize) -> usize {
    len.div_ceil(3) * 4
}

/// Writes `bytes` as base64, in pieces, so the whole text is never held twice.
///
/// Not inlined for the reason `decode` is not.
#[inline(never)]
pub fn write_base64(writer: &mut (impl Write + ?Sized), bytes: &[u8]) -> io::Result<()> {
    const BYTES: usize = 6 * 1024;
    let mut text = [0; base64_len(BYTES)];
    for piece in bytes.chunks(BYTES) {
        let len = BASE64
            .encode_slice(piece, &mut text)
            .expect("the text fits");
        writer.write_all(&text[..len])?;
    }
    Ok(())
}

/// The part of `room` that takes the bytes of an image: at its end, where their base64, which
/// `encode` writes from the start of `room` on, does not overtake them.
fn raw(room: &mut [u8]) -> &mut [u8] {
    let groups = room.len() / 4;
    &mut room[groups..][..groups * 3]
}

/// Turns the first `len` bytes of `raw(room)` into their base64, and returns its length.
pub fn encode(room: &mut [u8], len: usize) -> usize {
    const PIECE: usize = 12 * 1024;
    let mut piece = [0; PIECE];
    let mut end = 0;
    for at in (0..len).step_by(PIECE) {
        let bytes = &mut piece[..PIECE.min(len - at)];
        bytes.copy_from_slice(&raw(room)[at..][..bytes.len()]);
        end += BASE64
            .encode_slice(bytes, &mut room[end..])
            .expect("the text fits");
    }
    end
}

/// An image file, open to be read from its start to its end.
pub struct ImageFile {
    file: File,
    /// Whether `cached::read` may read it.
    never_waits: bool,
    /// Where the next read starts.
    at: u64,
    ended: bool,
}

impl ImageFile {
    pub fn open(path: &Path) -> io::Result<ImageFile> {
        let file = File::open(path)?;
        Ok(ImageFile {
            never_waits: cached::never_waits(&file),
            file,
            at: 0,
            ended: false,
        })
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Fills `raw(room)`, or less of it at the end of the file, and returns how many bytes. `None`
    /// when that could wait for a disk.
    pub fn read_cached(&mut self, room: &mut [u8]) -> Option<usize> {
        let bytes = raw(room);
        let len = match self.never_waits {
            true => cached::read(&self.file, bytes, self.at),
            false => 0,
        };
        let ended = len > 0 && self.ends_at(self.at + len as u64);
        if len < bytes.len() && !ended {
            return None;
        }
        self.at += len as u64;
        self.ended = ended;
        Some(len)
    }

    /// `read_cached` for the blocking pool.
    pub fn read(&mut self, room: &mut [u8]) -> io::Result<usize> {
        let bytes = raw(room);
        let mut file = &self.file;
        file.seek(SeekFrom::Start(self.at))?;
        let mut len = 0;
        while len < bytes.len() && !self.ended {
            match file.read(&mut bytes[len..]) {
                Ok(0) => self.ended = true,
                Ok(read) => len += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.at += len as u64;
        self.ended |= self.ends_at(self.at);
        Ok(len)
    }

    /// Whether the size says so, which saves the read that finds nothing more.
    fn ends_at(&self, at: u64) -> bool {
        self.file.metadata().is_ok_and(|file| file.len() == at)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::{fs, io};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::{BASE64, ImageFile, decode, encode};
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

    /// Reads on in pieces for `room` bytes of text until the file ends.
    fn read_on(image: &mut ImageFile, room: usize, text: &mut Vec<u8>) -> io::Result<()> {
        let mut room = vec![0; room];
        while !image.ended() {
            let len = image.read(&mut room)?;
            let encoded = encode(&mut room, len);
            text.extend_from_slice(&room[..encoded]);
        }
        Ok(())
    }

    fn read_whole(path: &Path, room: usize) -> io::Result<Vec<u8>> {
        let mut text = Vec::new();
        read_on(&mut ImageFile::open(path)?, room, &mut text)?;
        Ok(text)
    }

    #[test]
    fn pieces_of_a_file_join_to_its_base64() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        for len in [0, 1, 3, 48_000, 49_152, 98_304, 100_001] {
            let bytes = bytes(len);
            fs::write(&path, &bytes).unwrap();
            for room in [4, 8, 5000, 65_536] {
                let text = read_whole(&path, room).unwrap();
                let expected = STANDARD.encode(&bytes);
                assert!(text == expected.as_bytes(), "{len} bytes in room {room}");
            }
        }
    }

    #[test]
    fn a_missing_file_fails() {
        let missing = read_whole(&Scratch::new().path("image.png"), 4096).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_file_cut_short_meanwhile_gives_what_was_left_of_it() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        let bytes = bytes(10_000);
        // The second read finds a part of what it wants, or nothing.
        for left in [4000, 100] {
            fs::write(&path, &bytes).unwrap();
            let mut image = ImageFile::open(&path).unwrap();
            let mut room = [0; 4096];
            assert_eq!(image.read(&mut room).unwrap(), 3072);
            let encoded = encode(&mut room, 3072);
            let mut text = room[..encoded].to_vec();
            fs::write(&path, &bytes[..left]).unwrap();
            read_on(&mut image, 4096, &mut text).unwrap();
            let expected = STANDARD.encode(&bytes[..left.max(3072)]);
            assert!(text == expected.as_bytes(), "{left}");
        }
    }

    #[test]
    fn a_file_that_grows_and_one_without_a_size_are_read_to_their_end() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        for (first, whole) in [(10_000, 30_000), (3072, 6144), (3073, 9000)] {
            let bytes = bytes(whole);
            fs::write(&path, &bytes[..first]).unwrap();
            let mut image = ImageFile::open(&path).unwrap();
            fs::write(&path, &bytes).unwrap();
            let mut text = Vec::new();
            read_on(&mut image, 4096, &mut text).unwrap();
            assert!(text == STANDARD.encode(&bytes).as_bytes(), "{first}");
        }

        #[cfg(target_os = "linux")]
        {
            let path = Path::new("/proc/version");
            assert_eq!(fs::metadata(path).unwrap().len(), 0);
            let expected = STANDARD.encode(fs::read(path).unwrap());
            assert_eq!(read_whole(path, 16).unwrap(), expected.as_bytes());
        }
    }
}
