//! A hash that tells whether a file still holds what it held, for as long as this process runs.

use std::sync::LazyLock;

use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

/// Fits in a processor's first cache.
pub(super) const PIECE_BYTES: usize = 16 * 1024;

/// A hash of each 16 KiB piece. On a processor with AES instructions it is an AES-GCM tag, which
/// takes 4% to 25% of the time of a SHA-256, and 2 contents share all tags with a chance below 1 in
/// 2^110. Without them that would be slower, so it is the SHA-256. It never leaves the process:
/// outside of it a tag means nothing, and would help to find the key's secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileHash(Vec<[u8; 32]>);

impl FileHash {
    pub fn of(text: &str) -> FileHash {
        let mut hash = FileHash::default();
        hash.add(text.as_bytes());
        hash
    }

    /// Adds the next part of the content. Every part but the last has whole pieces.
    pub fn add(&mut self, part: &[u8]) {
        static HAS_AES: LazyLock<bool> = LazyLock::new(|| {
            is_x86_feature_detected!("aes") && is_x86_feature_detected!("pclmulqdq")
        });
        let hash = if *HAS_AES { tag } else { sha256 };
        self.0.extend(part.chunks(PIECE_BYTES).map(hash));
    }
}

fn sha256(piece: &[u8]) -> [u8; 32] {
    let digest = digest(&SHA256, piece);
    *digest.as_ref().first_chunk().expect("32 bytes")
}

fn tag(piece: &[u8]) -> [u8; 32] {
    /// Known to nobody else, so nobody can look for 2 contents with the same tags.
    static KEY: LazyLock<LessSafeKey> = LazyLock::new(|| {
        let mut key = [0; 16];
        (SystemRandom::new().fill(&mut key)).expect("the system has a random source");
        LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).expect("the key has the right length"))
    });
    let mut encrypted = [0; PIECE_BYTES];
    let encrypted = &mut encrypted[..piece.len()];
    encrypted.copy_from_slice(piece);
    // Equal pieces need equal tags, so the nonce stays the same. That is safe as long as nobody
    // sees a tag or the encrypted piece.
    let nonce = Nonce::assume_unique_for_key([0; 12]);
    let tag = KEY.seal_in_place_separate_tag(nonce, Aad::empty(), encrypted);
    let mut hash = [0; 32];
    hash[..16].copy_from_slice(tag.expect("a piece is short enough").as_ref());
    hash
}

#[cfg(test)]
mod tests {
    use super::{FileHash, PIECE_BYTES, sha256, tag};

    #[test]
    fn only_the_same_bytes_have_the_same_hash() {
        let long = "x".repeat(3 * PIECE_BYTES);
        let mut texts = vec![String::new(), "a\n".into(), "a\r\n".into(), long.clone()];
        for at in [0, PIECE_BYTES - 1, PIECE_BYTES, long.len() - 1] {
            let mut other = long.clone();
            other.replace_range(at..=at, "y");
            texts.extend([other, long[..at].to_owned()]);
        }
        texts.sort();
        texts.dedup();
        let pieces = |text: &String, hash: fn(&[u8]) -> [u8; 32]| -> Vec<[u8; 32]> {
            text.as_bytes().chunks(PIECE_BYTES).map(hash).collect()
        };
        for a in &texts {
            for b in &texts {
                assert_eq!(FileHash::of(a) == FileHash::of(b), a == b);
                assert_eq!(pieces(a, tag) == pieces(b, tag), a == b);
                assert_eq!(pieces(a, sha256) == pieces(b, sha256), a == b);
            }
            let mut in_parts = FileHash::default();
            for part in a.as_bytes().chunks(2 * PIECE_BYTES) {
                in_parts.add(part);
            }
            assert_eq!(in_parts, FileHash::of(a));
        }
    }
}
