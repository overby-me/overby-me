//! `src/fundamental/sha256.c`, after FIPS 180-2. Not that of sd-basic, because this one erases what it has seen: it is for secrets.

use crate::memory_util::explicit_bzero_safe;

pub const SHA256_DIGEST_SIZE: usize = 32;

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

/// The state of a digest that is fed piece by piece.
pub struct Sha256 {
    h: [u32; 8],
    total: u64,
    buffer: [u8; 64],
    buflen: usize,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

/// `CLEANUP_ERASE()`
impl Drop for Sha256 {
    fn drop(&mut self) {
        explicit_bzero_safe(&mut self.buffer);
        erase_words(&mut self.h);
    }
}

fn erase_words(words: &mut [u32]) {
    for w in words {
        // SAFETY: a reference.
        unsafe { core::ptr::write_volatile(w, 0) };
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            total: 0,
            buffer: [0; 64],
            buflen: 0,
        }
    }

    pub fn process_bytes(&mut self, mut input: &[u8]) {
        self.total = self.total.wrapping_add(input.len() as u64);
        while !input.is_empty() {
            let (now, rest) = input.split_at(input.len().min(64 - self.buflen));
            self.buffer[self.buflen..][..now.len()].copy_from_slice(now);
            self.buflen += now.len();
            input = rest;
            if self.buflen == 64 {
                self.process_block();
                self.buflen = 0;
            }
        }
    }

    /// `hash = sizeof(input) || input`, with a size of 64 bits. That is how upstream puts several inputs into one digest.
    pub fn process_sized(&mut self, input: &[u8]) {
        self.process_bytes(&(input.len() as u64).to_le_bytes());
        self.process_bytes(input);
    }

    fn process_block(&mut self) {
        let mut w = [0u32; 64];
        for (w, b) in w.iter_mut().zip(self.buffer.as_chunks::<4>().0) {
            *w = u32::from_be_bytes(*b);
        }
        for t in 16..64 {
            let (x, y) = (w[t - 2], w[t - 15]);
            let r1 = x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
            let r0 = y.rotate_right(7) ^ y.rotate_right(18) ^ (y >> 3);
            w[t] = r1
                .wrapping_add(w[t - 7])
                .wrapping_add(r0)
                .wrapping_add(w[t - 16]);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for (k, w) in K.iter().zip(w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(*k)
                .wrapping_add(w);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            (h, g, f, e) = (g, f, e, d.wrapping_add(t1));
            (d, c, b, a) = (c, b, a, t1.wrapping_add(s0.wrapping_add(maj)));
        }
        for (x, y) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *x = x.wrapping_add(y);
        }
        erase_words(&mut w);
    }

    pub fn finish(mut self) -> [u8; SHA256_DIGEST_SIZE] {
        let bits = self.total.wrapping_mul(8);
        self.process_bytes(&[0x80]);
        while self.buflen != 56 {
            self.process_bytes(&[0]);
        }
        self.process_bytes(&bits.to_be_bytes());
        let mut result = [0; SHA256_DIGEST_SIZE];
        for (out, h) in result.as_chunks_mut::<4>().0.iter_mut().zip(self.h) {
            *out = h.to_be_bytes();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    fn digest(pieces: &[&[u8]]) -> [u8; 32] {
        let mut ctx = Sha256::new();
        for piece in pieces {
            ctx.process_bytes(piece);
        }
        ctx.finish()
    }

    /// Those that upstream checks at each start of a debug build.
    #[test]
    fn vectors() {
        for (input, expected) in [
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
        ] {
            let hex: alloc::string::String = digest(&[input.as_bytes()])
                .iter()
                .map(|b| alloc::format!("{b:02x}"))
                .collect();
            assert_eq!(hex, expected);
        }
    }

    #[test]
    fn pieces() {
        let data: Vec<u8> = (0..300u16).map(|i| i as u8).collect();
        for n in 0..data.len() {
            let (a, b) = data.split_at(n);
            assert_eq!(digest(&[a, b]), digest(&[&data]));
        }
    }
}
