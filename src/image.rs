//! The base64 of images, in both directions.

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

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::{BASE64, decode};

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
}
