//! `src/basic/siphash24.c`: SipHash-2-4, after the reference implementation by Jean-Philippe
//! Aumasson and Daniel J. Bernstein (CC0).

/// The state of a hash that is fed piece by piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Siphash {
    v: [u64; 4],
    padding: u64,
    inlen: usize,
}

impl Siphash {
    pub fn new(key: &[u8; 16]) -> Self {
        let half = |i: usize| u64::from_le_bytes(std::array::from_fn(|k| key[i + k]));
        let (k0, k1) = (half(0), half(8));
        Self {
            v: [
                0x736f_6d65_7073_6575 ^ k0,
                0x646f_7261_6e64_6f6d ^ k1,
                0x6c79_6765_6e65_7261 ^ k0,
                0x7465_6462_7974_6573 ^ k1,
            ],
            padding: 0,
            inlen: 0,
        }
    }

    fn round(&mut self) {
        let [v0, v1, v2, v3] = &mut self.v;
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13) ^ *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16) ^ *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21) ^ *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17) ^ *v2;
        *v2 = v2.rotate_left(32);
    }

    fn word(&mut self, m: u64) {
        self.v[3] ^= m;
        self.round();
        self.round();
        self.v[0] ^= m;
    }

    pub fn compress(&mut self, input: impl AsRef<[u8]>) {
        let input = input.as_ref();
        let (head, rest) = input.split_at(input.len().min(self.inlen.wrapping_neg() & 7));
        let (words, tail) = rest.as_chunks::<8>();
        self.compress_bytes(head);
        for w in words {
            self.word(u64::from_le_bytes(*w));
        }
        self.inlen = self.inlen.wrapping_add(words.len() * 8);
        self.compress_bytes(tail);
    }

    fn compress_bytes(&mut self, input: &[u8]) {
        for b in input {
            let left = self.inlen & 7;
            self.padding |= u64::from(*b) << (left * 8);
            self.inlen = self.inlen.wrapping_add(1);
            if left == 7 {
                self.word(self.padding);
                self.padding = 0;
            }
        }
    }

    pub fn compress_byte(&mut self, byte: u8) {
        self.compress([byte]);
    }

    pub fn compress_boolean(&mut self, b: bool) {
        self.compress([u8::from(b)]);
    }

    pub fn compress_u64(&mut self, v: u64) {
        self.compress(v.to_le_bytes());
    }

    /// Without a terminating NUL byte, unlike [`siphash24_string`].
    pub fn compress_string(&mut self, s: &str) {
        self.compress(s);
    }

    pub fn finalize(&mut self) -> u64 {
        self.word(self.padding | (self.inlen as u64) << 56);
        self.v[2] ^= 0xff;
        for _ in 0..4 {
            self.round();
        }
        self.v.iter().fold(0, |a, b| a ^ b)
    }
}

pub fn siphash24(input: impl AsRef<[u8]>, key: &[u8; 16]) -> u64 {
    let mut state = Siphash::new(key);
    state.compress(input);
    state.finalize()
}

/// Includes the terminating NUL byte the string has in C.
pub fn siphash24_string(s: &str, key: &[u8; 16]) -> u64 {
    let mut state = Siphash::new(key);
    state.compress(s);
    state.compress_byte(0);
    state.finalize()
}

#[cfg(test)]
#[path = "tests/siphash24.rs"]
mod tests;
