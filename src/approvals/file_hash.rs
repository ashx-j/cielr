//! A hash that tells whether a file still holds what it held, for as long as this process runs.

use std::io::{self, Read};
use std::sync::LazyLock;

use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

/// Fits in a processor's first cache.
const PIECE_BYTES: usize = 16 * 1024;

/// Known to nobody else, so nobody can look for 2 contents with the same tags.
static KEY: LazyLock<LessSafeKey> = LazyLock::new(|| {
    let mut key = [0; 16];
    (SystemRandom::new().fill(&mut key)).expect("the system has a random source");
    LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).expect("the key has the right length"))
});

/// The AES-GCM tag of each 16 KiB piece, which takes 4% to 25% of the time of a SHA-256. 2 contents
/// share all tags with a chance below 1 in 2^110. It never leaves the process: outside of it a tag
/// means nothing, and would help to find the key's secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHash(Vec<[u8; 16]>);

impl FileHash {
    pub fn of(text: &str) -> FileHash {
        FileHash::read(text.as_bytes()).expect("memory always reads")
    }

    pub fn read(mut content: impl Read) -> io::Result<FileHash> {
        let mut piece = Vec::with_capacity(PIECE_BYTES);
        let mut tags = Vec::new();
        loop {
            piece.clear();
            let mut next = content.by_ref().take(PIECE_BYTES as u64);
            next.read_to_end(&mut piece)?;
            let last = piece.len() < PIECE_BYTES;
            // Equal pieces need equal tags, so the nonce stays the same. That is safe as long as
            // nobody sees a tag or the encrypted piece.
            let nonce = Nonce::assume_unique_for_key([0; 12]);
            let tag = KEY.seal_in_place_separate_tag(nonce, Aad::empty(), &mut piece);
            let tag = tag.expect("a piece is short enough");
            tags.push(*tag.as_ref().first_chunk().expect("a tag has 16 bytes"));
            if last {
                return Ok(FileHash(tags));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::{FileHash, PIECE_BYTES};

    #[test]
    fn only_the_same_bytes_have_the_same_hash() {
        let long = "x".repeat(3 * PIECE_BYTES);
        let mut texts = vec![String::new(), "a\n".into(), "a\r\n".into(), long.clone()];
        for at in [0, PIECE_BYTES - 1, PIECE_BYTES, long.len() - 1] {
            let mut other = long.clone();
            other.replace_range(at..=at, "y");
            texts.extend([other, long[..at].to_owned()]);
        }
        texts.dedup();
        for (i, a) in texts.iter().enumerate() {
            for (j, b) in texts.iter().enumerate() {
                assert_eq!(FileHash::of(a) == FileHash::of(b), a == b, "{i} and {j}");
            }
            let (start, end) = a.as_bytes().split_at(a.len() / 3);
            assert_eq!(FileHash::read(start.chain(end)).unwrap(), FileHash::of(a));
        }
    }
}
