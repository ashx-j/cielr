//! Check the boundaries of image data without decoding pixels or allocating a frame.

use memchr::memchr;

/// How many bytes `image_type` looks at.
pub(super) const IMAGE_TYPE_BYTES: usize = 12;

/// The type of an image file by its first bytes, if a provider takes that type.
pub fn image_type(magic: &[u8]) -> Option<&'static str> {
    match magic {
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// An end marker inside metadata or a thumbnail belongs to that block, not the outer image.
pub fn has_image_end(mime_type: &str, bytes: &[u8]) -> bool {
    match mime_type {
        "image/png" => png(bytes),
        "image/jpeg" => jpeg(bytes),
        "image/gif" => gif(bytes),
        "image/webp" => webp(bytes),
        _ => None,
    }
    .is_some()
}

fn png(bytes: &[u8]) -> Option<()> {
    let mut chunks = bytes
        .get(8..)?
        .strip_prefix(b"\0\0\0\rIHDR")?
        .get(13 + 4..)?;
    let mut pixels = false;
    loop {
        let len = u32::from_be_bytes(chunks.split_off(..4)?.try_into().ok()?) as usize;
        let kind = chunks.split_off(..4)?;
        chunks.split_off(..len)?;
        let crc = chunks.split_off(..4)?;
        match kind {
            b"IDAT" => pixels |= len > 0,
            b"IEND" => return (pixels && len == 0 && crc == b"\xaeB\x60\x82").then_some(()),
            _ => {}
        }
    }
}

fn jpeg(bytes: &[u8]) -> Option<()> {
    let mut rest = bytes.get(2..)?;
    let mut frame = false;
    let mut scan = false;
    let mut pixels = false;
    loop {
        if scan {
            let at = memchr(0xff, rest)?;
            pixels |= at > 0;
            rest = &rest[at..];
        }
        rest = rest.strip_prefix(&[0xff])?;
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let marker = *rest.split_off_first()?;
        match marker {
            0x00 if scan => {
                pixels = true;
                continue;
            }
            0xd0..=0xd7 if scan => continue,
            0xd9 => return (frame && pixels).then_some(()),
            0x00 | 0xd0..=0xd8 => return None,
            _ => {}
        }
        let len = u16::from_be_bytes(*rest.first_chunk()?) as usize;
        if len < 2 {
            return None;
        }
        rest.split_off(..len)?;
        match marker {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => frame = len >= 11,
            0xda if !frame || len < 8 => return None,
            _ => {}
        }
        scan = marker == 0xda;
    }
}

fn gif(bytes: &[u8]) -> Option<()> {
    fn color_table(flags: u8) -> usize {
        if flags & 0x80 == 0 {
            0
        } else {
            6 << (flags & 7)
        }
    }
    let mut rest = bytes.get(13 + color_table(*bytes.get(10)?)..)?;
    let mut pixels = false;
    loop {
        match rest.split_off_first()? {
            0x3b => return pixels.then_some(()),
            0x21 => {
                rest.split_off_first()?;
            }
            0x2c => {
                let descriptor = rest.split_off(..9)?;
                rest.split_off(..color_table(descriptor[8]))?;
                rest.split_off_first()?;
                pixels |= *rest.first()? > 0;
            }
            _ => return None,
        }
        loop {
            let len = *rest.split_off_first()? as usize;
            if len == 0 {
                break;
            }
            rest.split_off(..len)?;
        }
    }
}

fn webp(bytes: &[u8]) -> Option<()> {
    let len = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    let mut chunks = bytes.get(8..)?.get(..len)?.strip_prefix(b"WEBP")?;
    let mut pixels = false;
    while !chunks.is_empty() {
        let kind = chunks.split_off(..4)?;
        let len = u32::from_le_bytes(chunks.split_off(..4)?.try_into().ok()?) as usize;
        chunks.split_off(..len)?;
        if len % 2 == 1 {
            chunks.split_off_first()?;
        }
        pixels |= match kind {
            b"VP8 " => len >= 10,
            b"VP8L" => len >= 5,
            b"ANMF" => len > 16,
            _ => false,
        };
    }
    pixels.then_some(())
}
