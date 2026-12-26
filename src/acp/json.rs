//! The JSON of the lines cielR writes, and of tool results in the log. It is what
//! `serde_json::to_vec` gives, and takes a third of the time for the text of a whole file.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    _mm_cmpeq_epi8, _mm_min_epu8, _mm_movemask_epi8, _mm_or_si128, _mm_set_epi64x, _mm_set1_epi8,
};
use std::borrow::Cow;
use std::io::{self, Write};
use std::ptr;

use serde::{Serialize, Serializer};
use serde_json::ser::Formatter;
use serde_json::value::RawValue;

use crate::image::{base64_len, write_base64};

/// A string that may be long. Only `to_vec` and `to_raw_value` of this module write it as one: every
/// other serializer writes a list of its bytes.
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct LongText<'a>(pub Cow<'a, str>);

impl Serialize for LongText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Reaches `LongBytes::write_byte_array`, which nothing else cielR writes does.
        serializer.serialize_bytes(self.0.as_bytes())
    }
}

impl<'a> From<&'a str> for LongText<'a> {
    fn from(text: &'a str) -> LongText<'a> {
        LongText(text.into())
    }
}

/// The bytes of an image, which `to_vec` writes as a string of their base64. `Long::images` has to
/// have the same slice.
pub struct ImageBytes<'a>(pub Cow<'a, [u8]>);

impl Serialize for ImageBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

#[cfg(test)]
impl<'de> serde::Deserialize<'de> for ImageBytes<'_> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = crate::image::decode(String::deserialize(deserializer)?);
        let bytes = bytes.ok_or_else(|| serde::de::Error::custom("no base64"))?;
        Ok(ImageBytes(bytes.into()))
    }
}

/// What of a message may be long.
#[derive(Default)]
pub struct Long<'a> {
    /// The length of all its `LongText`s, so that the JSON rarely has to move while it grows.
    pub texts: usize,
    /// All its `ImageBytes`.
    pub images: Vec<&'a [u8]>,
}

impl Long<'_> {
    pub fn texts(len: usize) -> Long<'static> {
        Long {
            texts: len,
            images: Vec::new(),
        }
    }
}

pub fn to_vec(message: &impl Serialize, long: &Long<'_>) -> Vec<u8> {
    let images = long.images.iter().map(|image| base64_len(image.len()));
    let images: usize = images.sum();
    let mut json = Vec::with_capacity(128 + long.texts + long.texts / 8 + images);
    let mut serializer = serde_json::Serializer::with_formatter(&mut json, LongBytes(&long.images));
    (message.serialize(&mut serializer)).expect("cielR's messages serialize");
    json
}

/// `to_vec` for a part of the log.
pub fn to_raw_value(value: &impl Serialize, long: &Long<'_>) -> Box<RawValue> {
    let json = String::from_utf8(to_vec(value, long)).expect("JSON is UTF-8");
    RawValue::from_string(json).expect("what a serializer writes is JSON")
}

/// Writes a `LongText`, and with the images of a message an `ImageBytes`. It tells them apart by
/// where their bytes are.
struct LongBytes<'a>(&'a [&'a [u8]]);

impl Formatter for LongBytes<'_> {
    fn write_byte_array<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        bytes: &[u8],
    ) -> io::Result<()> {
        writer.write_all(b"\"")?;
        match self.0.iter().any(|image| ptr::eq(*image, bytes)) {
            true => write_base64(writer, bytes)?,
            false => write_escaped(writer, bytes)?,
        }
        writer.write_all(b"\"")
    }
}

/// The most 1 byte becomes, as `\u001f`.
const ESCAPED_MAX: usize = 6;
const CHUNK: usize = 32;

/// Copies 32 bytes at a time and looks at the bytes to escape alone. Every copy has a fixed
/// length, which the next one overwrites where it was too long.
fn write_escaped<W: ?Sized + Write>(writer: &mut W, text: &[u8]) -> io::Result<()> {
    let mut out = [0; 4096];
    let mut end = 0;
    let mut rest = text;
    while let Some(window) = rest.first_chunk::<{ 2 * CHUNK }>() {
        if end + CHUNK * (ESCAPED_MAX + 1) > out.len() {
            writer.write_all(&out[..end])?;
            end = 0;
        }
        let mut escapes = escapes_in(window);
        let mut from = 0;
        while escapes != 0 {
            let at = escapes.trailing_zeros() as usize;
            out[end..end + CHUNK].copy_from_slice(&window[from..from + CHUNK]);
            end += at - from;
            let (escape, length) = &ESCAPES[usize::from(window[at])];
            out[end..end + escape.len()].copy_from_slice(escape);
            end += length;
            from = at + 1;
            escapes &= escapes - 1;
        }
        out[end..end + CHUNK].copy_from_slice(&window[from..from + CHUNK]);
        end += CHUNK - from;
        rest = &rest[CHUNK..];
    }
    writer.write_all(&out[..end])?;
    for byte in rest {
        match byte {
            0..0x20 | b'"' | b'\\' => {
                let (escape, length) = &ESCAPES[usize::from(*byte)];
                writer.write_all(&escape[..*length])?;
            }
            _ => writer.write_all(&[*byte])?,
        }
    }
    Ok(())
}

/// 1 bit for each of the first 32 bytes, set where JSON escapes it. The lowest one is the first.
#[cfg(target_arch = "x86_64")]
fn escapes_in(window: &[u8; 2 * CHUNK]) -> u32 {
    let (halves, _) = window.as_chunks::<16>();
    // SAFETY: every x86-64 processor has SSE2.
    unsafe { escapes_in_16(&halves[0]) | escapes_in_16(&halves[1]) << 16 }
}

#[cfg(not(target_arch = "x86_64"))]
fn escapes_in(window: &[u8; 2 * CHUNK]) -> u32 {
    let escaped = |byte: &u8| matches!(byte, 0..0x20 | b'"' | b'\\');
    let bits = window[..CHUNK].iter().enumerate();
    bits.fold(0, |bits, (at, byte)| bits | u32::from(escaped(byte)) << at)
}

/// The compiler turns no plain loop into this, which is 3 times faster.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn escapes_in_16(bytes: &[u8; 16]) -> u32 {
    let (words, _) = bytes.as_chunks();
    let [low, high] = [words[0], words[1]].map(i64::from_le_bytes);
    let bytes = _mm_set_epi64x(high, low);
    let is = |byte: u8| _mm_cmpeq_epi8(bytes, _mm_set1_epi8(byte as i8));
    let is_control = _mm_cmpeq_epi8(_mm_min_epu8(bytes, _mm_set1_epi8(0x1f)), bytes);
    let escaped = _mm_or_si128(is_control, _mm_or_si128(is(b'"'), is(b'\\')));
    _mm_movemask_epi8(escaped) as u32
}

/// The escape of each byte up to `\`, the last one that has one, and its length.
static ESCAPES: [([u8; 8], usize); 0x5d] = {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut escapes = [([0; 8], 2); 0x5d];
    let mut byte = 0;
    while byte < escapes.len() {
        let short = match byte as u8 {
            0x08 => b'b',
            b'\t' => b't',
            b'\n' => b'n',
            0x0c => b'f',
            b'\r' => b'r',
            byte @ (b'"' | b'\\') => byte,
            _ => 0,
        };
        escapes[byte] = match short {
            0 => {
                let (high, low) = (HEX[byte >> 4], HEX[byte & 0xf]);
                ([b'\\', b'u', b'0', b'0', high, low, 0, 0], ESCAPED_MAX)
            }
            _ => ([b'\\', short, 0, 0, 0, 0, 0, 0], 2),
        };
        byte += 1;
    }
    escapes
};

#[cfg(test)]
mod tests {
    use super::{Long, LongText, to_vec};

    #[test]
    fn a_long_text_is_written_as_serde_json_does() {
        let mut texts = vec![String::new(), "a".repeat(5000), "\u{1}".repeat(5000)];
        // Every byte JSON may escape and characters of 2 to 4 bytes, at every place in a chunk.
        let characters = (0..0x80u8).map(char::from).chain(['é', '€', '😀']);
        texts.extend(characters.flat_map(|c| {
            (0..70).map(move |before| format!("{}{c}{c}b{c}{}", "a".repeat(before), "z".repeat(90)))
        }));
        for text in texts {
            assert_eq!(
                String::from_utf8(to_vec(&LongText(text.as_str().into()), &Long::default()))
                    .unwrap(),
                serde_json::to_string(&text).unwrap()
            );
        }
    }
}
