//! The JSON of the lines cielR writes. It is what `serde_json::to_vec` gives, and takes a third of
//! the time for the text of a whole file.

use std::borrow::Cow;
use std::io::{self, Write};

use serde::{Serialize, Serializer};
use serde_json::ser::Formatter;

/// A string that may be long. Only `to_vec` of this module writes it as one: every other serializer
/// writes a list of its bytes.
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct LongText<'a>(pub Cow<'a, str>);

impl Serialize for LongText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Reaches `LongTexts::write_byte_array`, which nothing else cielR writes does.
        serializer.serialize_bytes(self.0.as_bytes())
    }
}

pub fn to_vec(room: usize, message: &impl Serialize) -> Vec<u8> {
    let mut json = Vec::with_capacity(room);
    let mut serializer = serde_json::Serializer::with_formatter(&mut json, LongTexts);
    (message.serialize(&mut serializer)).expect("cielR's messages serialize");
    json
}

struct LongTexts;

impl Formatter for LongTexts {
    fn write_byte_array<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        text: &[u8],
    ) -> io::Result<()> {
        writer.write_all(b"\"")?;
        write_escaped(writer, text)?;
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
        match is_escaped(*byte) {
            true => {
                let (escape, length) = &ESCAPES[usize::from(*byte)];
                writer.write_all(&escape[..*length])?;
            }
            false => writer.write_all(&[*byte])?,
        }
    }
    Ok(())
}

fn is_escaped(byte: u8) -> bool {
    (byte < 0x20) | (byte == b'"') | (byte == b'\\')
}

/// 1 bit for each of the first 32 bytes, set where JSON escapes it. The lowest one is the first.
fn escapes_in(window: &[u8; 2 * CHUNK]) -> u32 {
    let escaped: [u8; CHUNK] = std::array::from_fn(|i| is_escaped(window[i]).into());
    let (words, _) = escaped.as_chunks();
    (words.iter().rev()).fold(0, |bits, word| {
        // Moves the lowest bit of byte n to bit n of the highest byte.
        let byte = u64::from_le_bytes(*word).wrapping_mul(0x0102_0408_1020_4080) >> 56;
        bits << 8 | byte as u32
    })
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
    use super::{LongText, to_vec};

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
                String::from_utf8(to_vec(&LongText(text.as_str().into()))).unwrap(),
                serde_json::to_string(&text).unwrap()
            );
        }
    }
}
