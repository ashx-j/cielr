//! Images on their way to a provider: base64 in both directions, and the pieces of an image file.

use std::io;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::Simd;
use base64::engine::general_purpose::PAD;

use crate::session::stored::StoredFile;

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
    file: StoredFile,
    size: u64,
    /// Where the next read starts.
    at: u64,
}

impl ImageFile {
    pub fn open(path: &Path) -> io::Result<ImageFile> {
        let file = StoredFile::open(path)?;
        Ok(ImageFile {
            size: file.metadata()?.len(),
            file,
            at: 0,
        })
    }

    pub fn left(&self) -> u64 {
        self.size - self.at
    }

    /// Reads on into `raw(room)`, and returns how many bytes. `None` when that could wait for a disk.
    pub fn read_cached(&mut self, room: &mut [u8]) -> Option<usize> {
        let bytes = self.next(room);
        let whole = self.file.read_cached(bytes, self.at) == bytes.len();
        whole.then(|| self.took(bytes))
    }

    /// `read_cached` for the blocking pool.
    pub fn read(&mut self, room: &mut [u8]) -> io::Result<usize> {
        let bytes = self.next(room);
        self.file.read_exact_at(bytes, self.at)?;
        Ok(self.took(bytes))
    }

    /// The part of `room` that takes the next bytes.
    fn next<'r>(&self, room: &'r mut [u8]) -> &'r mut [u8] {
        let bytes = raw(room);
        let len = usize::try_from(self.left()).map_or(bytes.len(), |left| left.min(bytes.len()));
        &mut bytes[..len]
    }

    fn took(&mut self, bytes: &[u8]) -> usize {
        self.at += bytes.len() as u64;
        bytes.len()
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
        while image.left() > 0 {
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
    fn a_missing_file_and_one_cut_short_fail() {
        let scratch = Scratch::new();
        let path = scratch.path("image.png");
        let missing = read_whole(&path, 4096).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        fs::write(&path, bytes(10_000)).unwrap();
        let mut image = ImageFile::open(&path).unwrap();
        assert_eq!(image.read(&mut [0; 4096]).unwrap(), 3072);
        fs::write(&path, bytes(4000)).unwrap();
        let cut = read_on(&mut image, 4096, &mut Vec::new()).unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof);
    }
}
