//! The checksum of a log item, which shows that nothing changed the item since cielR read or wrote
//! it.

use std::sync::LazyLock;

use ring::rand::{SecureRandom, SystemRandom};

const LANES: usize = 4;
const BLOCK: usize = 16 * LANES;

/// The start of each lane, and a number that goes into each of its steps.
static KEY: LazyLock<[[u64; LANES]; 2]> = LazyLock::new(|| {
    let mut bytes = [[[0; 8]; LANES]; 2];
    SystemRandom::new()
        .fill(bytes.as_flattened_mut().as_flattened_mut())
        .expect("the system gives random bytes");
    bytes.map(|lanes| lanes.map(u64::from_ne_bytes))
});

/// A 64-bit checksum over bytes that come in parts. Its key is random in each process, so a command
/// of the agent that changes the log cannot work out other bytes that keep the sum.
pub struct Sum {
    lanes: [u64; LANES],
    /// The bytes after the last whole block.
    rest: [u8; BLOCK],
    len: u64,
}

impl Default for Sum {
    fn default() -> Sum {
        Sum {
            lanes: KEY[0],
            rest: [0; BLOCK],
            len: 0,
        }
    }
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
            mix(&mut self.lanes, &KEY[1], &self.rest);
            bytes = after;
        }
        let (blocks, rest) = bytes.as_chunks();
        // Copies the compiler can keep in registers.
        let (mut lanes, key) = (self.lanes, KEY[1]);
        for block in blocks {
            mix(&mut lanes, &key, block);
        }
        self.lanes = lanes;
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    pub fn finish(mut self) -> u64 {
        let held = self.held();
        self.rest[held..].fill(0);
        mix(&mut self.lanes, &KEY[1], &self.rest);
        let lanes = self.lanes.into_iter().zip(KEY[1]);
        lanes.fold(self.len, |sum, (lane, key)| step(sum ^ key, lane))
    }

    fn held(&self) -> usize {
        (self.len % BLOCK as u64) as usize
    }
}

fn mix(lanes: &mut [u64; LANES], key: &[u64; LANES], block: &[u8; BLOCK]) {
    let (words, _) = block.as_chunks();
    let (pairs, _) = words.as_chunks();
    for ((lane, key), [one, two]) in lanes.iter_mut().zip(key).zip(pairs) {
        *lane = step(
            u64::from_le_bytes(*one) ^ key,
            u64::from_le_bytes(*two) ^ *lane,
        );
    }
}

/// Both halves of the product, as wyhash mixes. A change of one side then changes the result by a
/// difference that depends on the whole other side, which holds a secret.
fn step(one: u64, two: u64) -> u64 {
    let product = u128::from(one) * u128::from(two);
    product as u64 ^ (product >> 64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sum_is_the_same_in_parts_and_another_after_any_change() {
        let bytes: Vec<u8> = (0..200u8).collect();
        for len in 0..bytes.len() {
            let whole = Sum::of(&bytes[..len]);
            for part in [1, 7, 63, 64, 65, 128] {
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

    /// Without a secret in every step, a flipped top bit of a word moves to a known place, and a
    /// flipped bit in the next word of its lane takes it back.
    #[test]
    fn a_change_cannot_be_taken_back_in_a_later_word() {
        let bytes = [7; 4 * BLOCK];
        let whole = Sum::of(&bytes);
        for word in 0..BLOCK / 8 {
            for bit in 0..64 {
                let mut changed = bytes;
                changed[word * 8 + 7] ^= 0x80;
                changed[BLOCK + word * 8 + bit / 8] ^= 1 << (bit % 8);
                assert_ne!(Sum::of(&changed), whole, "word {word}, bit {bit}");
            }
        }
    }
}
