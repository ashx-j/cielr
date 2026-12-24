//! The checksum of a log item, which shows that nothing changed the item since cielR read or wrote
//! it.

/// 2^64 divided by the golden ratio, an odd number.
const FACTOR: u64 = 0x9E37_79B9_7F4A_7C15;
const BLOCK: usize = 32;

/// A 64-bit checksum over bytes that come in parts. Every step can be undone, so 1 changed word
/// always changes the sum. It guards against another program's write, not against someone who works
/// out bytes with the same sum.
#[derive(Default)]
pub struct Sum {
    lanes: [u64; BLOCK / 8],
    /// The bytes after the last whole block.
    rest: [u8; BLOCK],
    len: u64,
}

impl Sum {
    pub fn of(bytes: &[u8]) -> u64 {
        let mut sum = Sum::default();
        sum.add(bytes);
        sum.finish()
    }

    pub fn add(&mut self, mut bytes: &[u8]) {
        let held = self.held();
        self.len += bytes.len() as u64;
        if held > 0 {
            let (fill, after) = bytes.split_at(bytes.len().min(BLOCK - held));
            self.rest[held..][..fill.len()].copy_from_slice(fill);
            if held + fill.len() < BLOCK {
                return;
            }
            mix(&mut self.lanes, &self.rest);
            bytes = after;
        }
        let (blocks, rest) = bytes.as_chunks();
        // A copy the compiler can keep in registers.
        let mut lanes = self.lanes;
        for block in blocks {
            mix(&mut lanes, block);
        }
        self.lanes = lanes;
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(mut self) -> u64 {
        let held = self.held();
        self.rest[held..].fill(0);
        mix(&mut self.lanes, &self.rest);
        self.lanes.into_iter().fold(self.len, step)
    }

    fn held(&self) -> usize {
        (self.len % BLOCK as u64) as usize
    }
}

fn mix(lanes: &mut [u64; BLOCK / 8], block: &[u8; BLOCK]) {
    let (words, _) = block.as_chunks();
    for (lane, word) in lanes.iter_mut().zip(words) {
        *lane = step(*lane, u64::from_le_bytes(*word));
    }
}

fn step(sum: u64, word: u64) -> u64 {
    (sum.rotate_left(29) ^ word).wrapping_mul(FACTOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sum_is_the_same_in_parts_and_another_after_any_change() {
        let bytes: Vec<u8> = (0..200u8).collect();
        for len in 0..bytes.len() {
            let whole = Sum::of(&bytes[..len]);
            for part in [1, 7, 31, 32, 33, 64] {
                let mut sum = Sum::default();
                bytes[..len].chunks(part).for_each(|part| sum.add(part));
                assert_eq!(sum.finish(), whole, "{len} bytes in parts of {part}");
            }
            for at in 0..len {
                let mut changed = bytes[..len].to_vec();
                changed[at] ^= 1;
                assert_ne!(Sum::of(&changed), whole, "byte {at} of {len}");
            }
            assert_ne!(Sum::of(&[&bytes[..len], &[0]].concat()), whole);
        }
    }
}
