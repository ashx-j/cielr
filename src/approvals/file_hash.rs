//! A hash that tells whether a file still holds what it held, for as long as this process runs.

use std::sync::LazyLock;

use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};

use crate::limits::FILE_HASH_PIECE_BYTES;

/// On a processor with AES instructions it is the SHA-256 of an AES-GCM tag of each piece, which
/// takes 4% to 25% of the time of a SHA-256 of the content, and 2 contents share all tags with a
/// chance below 1 in 2^110. Without them that would be slower, so it is the SHA-256 of the content.
/// It never leaves the process: outside of it a hash of tags means nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHash([u8; 32]);

impl FileHash {
    pub fn of(text: &str) -> FileHash {
        let mut hasher = FileHasher::new();
        hasher.add(text.as_bytes());
        hasher.finish()
    }
}

/// Makes the hash of a content that comes in parts.
pub struct FileHasher {
    hash: Context,
    of_tags: bool,
}

impl FileHasher {
    pub fn new() -> FileHasher {
        static HAS_AES: LazyLock<bool> = LazyLock::new(has_aes);
        FileHasher::with(*HAS_AES)
    }

    fn with(of_tags: bool) -> FileHasher {
        FileHasher {
            hash: Context::new(&SHA256),
            of_tags,
        }
    }

    /// Adds the next part of the content. Every part but the last has whole pieces of
    /// `FILE_HASH_PIECE_BYTES`.
    pub fn add(&mut self, part: &[u8]) {
        if !self.of_tags {
            return self.hash.update(part);
        }
        for piece in part.chunks(FILE_HASH_PIECE_BYTES) {
            self.hash.update(&tag(piece));
        }
    }

    pub fn finish(self) -> FileHash {
        let digest = self.hash.finish();
        FileHash(*digest.as_ref().first_chunk().expect("32 bytes"))
    }
}

#[cfg(target_arch = "x86_64")]
fn has_aes() -> bool {
    is_x86_feature_detected!("aes") && is_x86_feature_detected!("pclmulqdq")
}

#[cfg(not(target_arch = "x86_64"))]
fn has_aes() -> bool {
    false
}

fn tag(piece: &[u8]) -> [u8; 16] {
    /// Known to nobody else, so nobody can look for 2 contents with the same tags.
    static KEY: LazyLock<LessSafeKey> = LazyLock::new(|| {
        let mut key = [0; 16];
        (SystemRandom::new().fill(&mut key)).expect("the system has a random source");
        LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).expect("the key has the right length"))
    });
    let mut encrypted = [0; FILE_HASH_PIECE_BYTES];
    let encrypted = &mut encrypted[..piece.len()];
    encrypted.copy_from_slice(piece);
    // Equal pieces need equal tags, so the nonce stays the same. That is safe as long as nobody
    // sees a tag or the encrypted piece.
    let nonce = Nonce::assume_unique_for_key([0; 12]);
    let tag = KEY.seal_in_place_separate_tag(nonce, Aad::empty(), encrypted);
    let tag = tag.expect("a piece is short enough");
    *tag.as_ref().first_chunk().expect("16 bytes")
}

#[cfg(test)]
mod tests {
    use super::{FileHash, FileHasher};
    use crate::limits::FILE_HASH_PIECE_BYTES as PIECE_BYTES;

    fn hash(text: &str, of_tags: bool, part: usize) -> FileHash {
        let mut hasher = FileHasher::with(of_tags);
        for part in text.as_bytes().chunks(part) {
            hasher.add(part);
        }
        hasher.finish()
    }

    #[test]
    fn only_the_same_bytes_have_the_same_hash() {
        let long = "x".repeat(3 * PIECE_BYTES);
        let mut texts = vec![String::new(), "a\n".into(), "a\r\n".into(), long.clone()];
        for at in [0, PIECE_BYTES - 1, PIECE_BYTES, long.len() - 1] {
            let mut other = long.clone();
            other.replace_range(at..=at, "y");
            texts.extend([other, long[..at].to_owned()]);
        }
        // The same pieces in another order.
        let [x, y] = ["x", "y"].map(|c| c.repeat(PIECE_BYTES));
        texts.extend([format!("{x}{y}"), format!("{y}{x}")]);
        texts.sort();
        texts.dedup();
        for of_tags in [true, false] {
            for a in &texts {
                let whole = hash(a, of_tags, usize::MAX);
                assert_eq!(whole, hash(a, of_tags, 2 * PIECE_BYTES));
                for b in &texts {
                    assert_eq!(whole == hash(b, of_tags, usize::MAX), a == b);
                }
            }
        }
    }
}
