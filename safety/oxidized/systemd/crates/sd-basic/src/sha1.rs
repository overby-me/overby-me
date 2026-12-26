//! `src/fundamental/sha1.c`, after RFC 3174.

pub const SHA1_DIGEST_SIZE: usize = 20;

/// The state of a digest that is fed piece by piece.
#[derive(Clone)]
pub struct Sha1 {
    h: [u32; 5],
    total: u64,
    buffer: [u8; 64],
    buflen: usize,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    pub fn new() -> Self {
        Self {
            h: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            total: 0,
            buffer: [0; 64],
            buflen: 0,
        }
    }

    pub fn process_bytes(&mut self, input: impl AsRef<[u8]>) {
        for b in input.as_ref() {
            self.buffer[self.buflen] = *b;
            self.buflen += 1;
            self.total += 1;
            if self.buflen == 64 {
                self.transform();
                self.buflen = 0;
            }
        }
    }

    fn transform(&mut self) {
        let mut w = [0u32; 80];
        for (w, b) in w.iter_mut().zip(self.buffer.as_chunks::<4>().0) {
            *w = u32::from_be_bytes(*b);
        }
        for t in 16..80 {
            w[t] = (w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (t, w) in w.into_iter().enumerate() {
            let (f, k) = match t {
                0..20 => ((b & (c ^ d)) ^ d, 0x5a827999),
                20..40 => (b ^ c ^ d, 0x6ed9eba1),
                40..60 => (((b | c) & d) | (b & c), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (x, y) in self.h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }

    pub fn finish(mut self) -> [u8; SHA1_DIGEST_SIZE] {
        let bits = self.total.wrapping_mul(8);
        self.process_bytes([0x80]);
        while self.buflen != 56 {
            self.process_bytes([0]);
        }
        self.process_bytes(bits.to_be_bytes());
        let mut result = [0; SHA1_DIGEST_SIZE];
        for (out, h) in result.as_chunks_mut::<4>().0.iter_mut().zip(self.h) {
            *out = h.to_be_bytes();
        }
        result
    }
}

pub fn sha1_direct(input: impl AsRef<[u8]>) -> [u8; SHA1_DIGEST_SIZE] {
    let mut ctx = Sha1::new();
    ctx.process_bytes(input);
    ctx.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hexdecoct::hexmem;

    #[test]
    fn vectors() {
        // https://datatracker.ietf.org/doc/html/rfc3174#section-7.3
        for (input, expected) in [
            ("abc", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "84983e441c3bd26ebaae4aa1f95129e5e54670f1",
            ),
            ("a", "86f7e437faa5a7fce15d1ddcb9eaeaea377667b8"),
            (
                "0123456701234567012345670123456701234567012345670123456701234567",
                "e0c094e867ef46c350ef54a7f59dd60bed92ae83",
            ),
        ] {
            assert_eq!(hexmem(sha1_direct(input)), expected);
        }
    }
}
