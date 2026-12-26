//! `src/fundamental/sha256.c` and `src/basic/sha256.c`, after FIPS 180-2.

use std::os::fd::BorrowedFd;

use crate::hexdecoct::{hexmem, unhexmem};
use crate::{Errno, Result};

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
#[derive(Clone)]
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

    pub fn process_bytes(&mut self, input: impl AsRef<[u8]>) {
        let mut input = input.as_ref();
        self.total += input.len() as u64;
        if self.buflen > 0 {
            let n = input.len().min(64 - self.buflen);
            self.buffer[self.buflen..self.buflen + n].copy_from_slice(&input[..n]);
            self.buflen += n;
            input = &input[n..];
            if self.buflen < 64 {
                return;
            }
            self.process_block(&{ self.buffer });
            self.buflen = 0;
        }
        let (blocks, rest) = input.as_chunks::<64>();
        for block in blocks {
            self.process_block(block);
        }
        self.buffer[..rest.len()].copy_from_slice(rest);
        self.buflen = rest.len();
    }

    fn process_block(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (w, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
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
    }

    pub fn finish(mut self) -> [u8; SHA256_DIGEST_SIZE] {
        let bits = self.total.wrapping_mul(8);
        self.process_bytes([0x80]);
        while self.buflen != 56 {
            self.process_bytes([0]);
        }
        self.process_bytes(bits.to_be_bytes());
        let mut result = [0; SHA256_DIGEST_SIZE];
        for (out, h) in result.as_chunks_mut::<4>().0.iter_mut().zip(self.h) {
            *out = h.to_be_bytes();
        }
        result
    }
}

pub fn sha256_direct(input: impl AsRef<[u8]>) -> [u8; SHA256_DIGEST_SIZE] {
    let mut ctx = Sha256::new();
    ctx.process_bytes(input);
    ctx.finish()
}

/// The digest of what is left to read. `EFBIG` beyond `max_size`.
pub fn sha256_fd(fd: BorrowedFd<'_>, max_size: u64) -> Result<[u8; SHA256_DIGEST_SIZE]> {
    let mut ctx = Sha256::new();
    let mut total = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = nix::unistd::read(fd, &mut buffer)?;
        if n == 0 {
            return Ok(ctx.finish());
        }
        total += n as u64;
        if total > max_size {
            return Err(Errno::EFBIG);
        }
        ctx.process_bytes(&buffer[..n]);
    }
}

/// The digest in hexadecimal form.
pub fn sha256_direct_hex(input: impl AsRef<[u8]>) -> String {
    hexmem(sha256_direct(input))
}

pub fn parse_sha256(s: &str) -> Result<[u8; SHA256_DIGEST_SIZE]> {
    if !sha256_is_valid(s) {
        return Err(Errno::EINVAL);
    }
    unhexmem(s)?.try_into().map_err(|_e| Errno::EINVAL)
}

pub fn sha256_is_valid(s: &str) -> bool {
    s.len() == 2 * SHA256_DIGEST_SIZE && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
#[path = "tests/sha256.rs"]
mod tests;
