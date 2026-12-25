//! The hash of each line of a file: the first 8 bytes of its SHA-256.
//!
//! ring hashes 1 line after the other, which takes 230 ns for a line of code on a processor without
//! SHA instructions. With AVX2 this hashes 8 lines at once, in 90 ns each. Processors with SHA
//! instructions gain a little too.

use std::arch::x86_64::*;

/// Cut from SHA-256, so the agent cannot write a line that passes for one the file had.
pub(super) fn line_hashes(text: &str) -> Box<[u64]> {
    let text = text.as_bytes();
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2.
        return unsafe { by_8(text) };
    }
    (lines(text))
        .map(|(start, end)| {
            let digest = ring::digest::digest(&ring::digest::SHA256, &text[start..end]);
            u64::from_le_bytes(*digest.as_ref().first_chunk().expect("32 bytes"))
        })
        .collect()
}

/// The start and end of each of `str::lines`, whose search is slow for the short lines of code.
fn lines(text: &[u8]) -> impl Iterator<Item = (usize, usize)> {
    let ends = memchr::memchr_iter(b'\n', text).map(|newline| newline + 1);
    let unended = (!text.is_empty() && !text.ends_with(b"\n")).then_some(text.len());
    let mut start = 0;
    ends.chain(unended).map(move |next| {
        let start = std::mem::replace(&mut start, next);
        let line = &text[start..next];
        let line = match line.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => line,
        };
        (start, start + line.len())
    })
}

/// A line on its way through the hash.
#[derive(Clone, Copy)]
struct Line {
    /// Its place among the lines.
    index: usize,
    /// Of the whole line, in bytes.
    length: usize,
    /// Where the next block starts.
    at: usize,
    end: usize,
    /// Whether a block held the 1 bit after the line's end.
    marked: bool,
    /// Whether a block held the length, which is the last one.
    done: bool,
}

/// Each of the 8 lanes hashes a line of its own and takes the next one when it is done.
#[target_feature(enable = "avx2")]
fn by_8(text: &[u8]) -> Box<[u64]> {
    let start = START.map(|word| _mm256_set1_epi32(word as i32));
    let mut state = start;
    let mut hashes = Vec::new();
    let mut lines = lines(text);
    let mut lanes = [None::<Line>; 8];
    loop {
        let mut blocks = [[_mm256_setzero_si256(); 8]; 2];
        let mut fresh = [0; 8];
        for (i, lane) in lanes.iter_mut().enumerate() {
            if lane.is_none_or(|line| line.done) {
                fresh[i] = -1;
                *lane = lines.next().map(|(at, end)| Line {
                    index: hashes.len(),
                    length: end - at,
                    at,
                    end,
                    marked: false,
                    done: false,
                });
                hashes.extend(lane.map(|_| 0));
            }
            if let Some(line) = lane {
                [blocks[0][i], blocks[1][i]] = line.next_block(text);
            }
        }
        if lanes.iter().all(Option::is_none) {
            return hashes.into();
        }
        let [a, b, c, d, e, f, g, h] = fresh;
        let fresh = _mm256_setr_epi32(a, b, c, d, e, f, g, h);
        for (state, start) in state.iter_mut().zip(start) {
            *state = _mm256_blendv_epi8(*state, start, fresh);
        }
        add_blocks(&mut state, blocks);
        let (first, second) = (lanes_of(state[0]), lanes_of(state[1]));
        for (i, line) in lanes.iter().enumerate() {
            if let Some(Line {
                index, done: true, ..
            }) = line
            {
                let words = u64::from(first[i]) << 32 | u64::from(second[i]);
                hashes[*index] = words.swap_bytes();
            }
        }
    }
}

impl Line {
    /// The next 64 bytes of the line, with SHA-256's padding after its end.
    #[target_feature(enable = "avx2")]
    fn next_block(&mut self, text: &[u8]) -> [__m256i; 2] {
        let rest = &text[self.at..];
        let block = rest.first_chunk().copied().unwrap_or_else(|| {
            let mut block = [0; 64];
            block[..rest.len()].copy_from_slice(rest);
            block
        });
        let (words, _) = block.as_chunks();
        let word = |i: usize| i64::from_le_bytes(words[i]);
        let first = _mm256_setr_epi64x(word(0), word(1), word(2), word(3));
        let second = _mm256_setr_epi64x(word(4), word(5), word(6), word(7));
        let left = self.end - self.at;
        if left >= 64 {
            self.at += 64;
            return [first, second];
        }
        let end = _mm256_set1_epi8(left as i8);
        let mark = _mm256_set1_epi8(if self.marked { 0 } else { i8::MIN });
        (self.at, self.marked, self.done) = (self.end, true, left < 56);
        let pad = |block, places| {
            let line = _mm256_and_si256(block, _mm256_cmpgt_epi8(end, places));
            _mm256_or_si256(line, _mm256_and_si256(mark, _mm256_cmpeq_epi8(end, places)))
        };
        let places = _mm256_setr_epi64x(
            0x0706_0504_0302_0100,
            0x0f0e_0d0c_0b0a_0908,
            0x1716_1514_1312_1110,
            0x1f1e_1d1c_1b1a_1918,
        );
        let bits = if self.done { self.length as i64 * 8 } else { 0 };
        let bits = _mm256_setr_epi64x(0, 0, 0, bits.to_be());
        let second = pad(second, _mm256_add_epi8(places, _mm256_set1_epi8(32)));
        [pad(first, places), _mm256_or_si256(second, bits)]
    }
}

/// SHA-256's rounds for the next block of each lane, as FIPS 180-4 names their parts.
#[target_feature(enable = "avx2")]
fn add_blocks(state: &mut [__m256i; 8], blocks: [[__m256i; 8]; 2]) {
    let big_endian = _mm256_set_epi64x(
        0x0c0d_0e0f_0809_0a0b,
        0x0405_0607_0001_0203,
        0x0c0d_0e0f_0809_0a0b,
        0x0405_0607_0001_0203,
    );
    let mut w = [_mm256_setzero_si256(); 16];
    let words = turned(blocks[0]).into_iter().chain(turned(blocks[1]));
    for (w, word) in w.iter_mut().zip(words) {
        *w = _mm256_shuffle_epi8(word, big_endian);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (t, k) in K.into_iter().enumerate() {
        if t >= 16 {
            let (w2, w15) = (w[(t - 2) % 16], w[(t - 15) % 16]);
            let sigma0 = xor(
                rotated::<7, 25>(w15),
                rotated::<18, 14>(w15),
                _mm256_srli_epi32::<3>(w15),
            );
            let sigma1 = xor(
                rotated::<17, 15>(w2),
                rotated::<19, 13>(w2),
                _mm256_srli_epi32::<10>(w2),
            );
            w[t % 16] = sum(sum(w[t % 16], sigma0), sum(w[(t - 7) % 16], sigma1));
        }
        let sum1 = xor(
            rotated::<6, 26>(e),
            rotated::<11, 21>(e),
            rotated::<25, 7>(e),
        );
        let ch = _mm256_xor_si256(g, _mm256_and_si256(e, _mm256_xor_si256(f, g)));
        let k_and_w = sum(_mm256_set1_epi32(k as i32), w[t % 16]);
        let t1 = sum(sum(sum(h, k_and_w), sum1), ch);
        let sum0 = xor(
            rotated::<2, 30>(a),
            rotated::<13, 19>(a),
            rotated::<22, 10>(a),
        );
        let either = _mm256_and_si256(c, _mm256_or_si256(a, b));
        let maj = _mm256_or_si256(_mm256_and_si256(a, b), either);
        (h, g, f, e) = (g, f, e, sum(d, t1));
        (d, c, b, a) = (c, b, a, sum(sum(t1, sum0), maj));
    }
    for (state, word) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *state = sum(*state, word);
    }
}

/// Turns 8 words of each lane into 1 vector for each word.
#[target_feature(enable = "avx2")]
fn turned([a, b, c, d, e, f, g, h]: [__m256i; 8]) -> [__m256i; 8] {
    let of_4 = |a, b, c, d| {
        let (low, low2) = (_mm256_unpacklo_epi32(a, b), _mm256_unpacklo_epi32(c, d));
        let (high, high2) = (_mm256_unpackhi_epi32(a, b), _mm256_unpackhi_epi32(c, d));
        [
            _mm256_unpacklo_epi64(low, low2),
            _mm256_unpackhi_epi64(low, low2),
            _mm256_unpacklo_epi64(high, high2),
            _mm256_unpackhi_epi64(high, high2),
        ]
    };
    let ([a, b, c, d], [e, f, g, h]) = (of_4(a, b, c, d), of_4(e, f, g, h));
    let low = |x, y| _mm256_permute2x128_si256::<0x20>(x, y);
    let high = |x, y| _mm256_permute2x128_si256::<0x31>(x, y);
    [
        low(a, e),
        low(b, f),
        low(c, g),
        low(d, h),
        high(a, e),
        high(b, f),
        high(c, g),
        high(d, h),
    ]
}

#[target_feature(enable = "avx2")]
fn lanes_of(words: __m256i) -> [u32; 8] {
    let pairs = [
        _mm256_extract_epi64::<0>(words),
        _mm256_extract_epi64::<1>(words),
        _mm256_extract_epi64::<2>(words),
        _mm256_extract_epi64::<3>(words),
    ];
    std::array::from_fn(|i| (pairs[i / 2] >> (32 * (i % 2))) as u32)
}

#[target_feature(enable = "avx2")]
fn sum(a: __m256i, b: __m256i) -> __m256i {
    _mm256_add_epi32(a, b)
}

#[target_feature(enable = "avx2")]
fn xor(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
    _mm256_xor_si256(_mm256_xor_si256(a, b), c)
}

/// Each word rotated `RIGHT` bits to the right. `LEFT` is 32 less that.
#[target_feature(enable = "avx2")]
fn rotated<const RIGHT: i32, const LEFT: i32>(words: __m256i) -> __m256i {
    _mm256_or_si256(
        _mm256_srli_epi32::<RIGHT>(words),
        _mm256_slli_epi32::<LEFT>(words),
    )
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];
const START: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

#[cfg(test)]
mod tests {
    use super::line_hashes;

    #[test]
    fn lines_of_every_length_have_the_hashes_ring_gives() {
        // 7 has no common factor with 8 lanes, so each length comes to each of them.
        let lengths = (0..8).flat_map(|shift| (0..200).map(move |n| (n * 7 + shift) % 200));
        let mut text = String::new();
        for (i, length) in lengths.enumerate() {
            text.extend((0..length).map(|at| char::from(b' ' + ((i + at) % 90) as u8)));
            text.push('\n');
        }
        for end in [0, 1, 700, text.len() - 1, text.len()] {
            let text = &text[..end];
            let hashes = text.lines().map(|line| {
                let digest = ring::digest::digest(&ring::digest::SHA256, line.as_bytes());
                u64::from_le_bytes(digest.as_ref()[..8].try_into().unwrap())
            });
            assert_eq!(*line_hashes(text), *hashes.collect::<Vec<_>>());
        }
    }
}
