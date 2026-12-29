//! What the methods need of a digest, HMAC after RFC 2104, and PBKDF2 after RFC 8018.

use sha2::{Digest, Sha256, Sha512};

pub trait Hash: Default {
    type Output: Copy + AsRef<[u8]>;

    fn update(&mut self, data: &[u8]);
    fn finish(self) -> Self::Output;
}

impl Hash for Sha256 {
    type Output = [u8; 32];

    fn update(&mut self, data: &[u8]) {
        Digest::update(self, data);
    }

    fn finish(self) -> [u8; 32] {
        self.finalize().into()
    }
}

impl Hash for Sha512 {
    type Output = [u8; 64];

    fn update(&mut self, data: &[u8]) {
        Digest::update(self, data);
    }

    fn finish(self) -> [u8; 64] {
        self.finalize().into()
    }
}

/// Of the parts after each other.
pub fn digest<H: Hash>(parts: &[&[u8]]) -> H::Output {
    let mut hash = H::default();
    for part in parts {
        hash.update(part);
    }
    hash.finish()
}

/// The size of the blocks of all digests that are used with HMAC here.
const BLOCK: usize = 64;

/// An HMAC whose key has gone in already.
#[derive(Clone)]
pub struct Hmac<H> {
    inner: H,
    outer: H,
}

impl<H: Hash> Hmac<H> {
    pub fn new(key: &[u8]) -> Self {
        let mut block = [0; BLOCK];
        if key.len() > BLOCK {
            let short = digest::<H>(&[key]);
            block[..short.as_ref().len()].copy_from_slice(short.as_ref());
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let (mut inner, mut outer) = (H::default(), H::default());
        inner.update(&block.map(|b| b ^ 0x36));
        outer.update(&block.map(|b| b ^ 0x5c));
        Self { inner, outer }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finish(mut self) -> H::Output {
        self.outer.update(self.inner.finish().as_ref());
        self.outer.finish()
    }
}

pub fn hmac<H: Hash>(key: &[u8], data: &[u8]) -> H::Output {
    let mut hmac = Hmac::<H>::new(key);
    hmac.update(data);
    hmac.finish()
}

/// PBKDF2 with HMAC-SHA-256 and a single iteration.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], out: &mut [u8]) {
    let mut salted = Hmac::<Sha256>::new(password);
    salted.update(salt);
    for (i, block) in (1u32..).zip(out.chunks_mut(32)) {
        let mut hmac = salted.clone();
        hmac.update(&i.to_be_bytes());
        block.copy_from_slice(&hmac.finish()[..block.len()]);
    }
}

/// How MD5 and SM3 take their input: in blocks of 64 bytes, the last of which ends with the number of bits.
pub trait Compress {
    const START: [u32; 8];

    fn compress(state: &mut [u32; 8], block: &[u8; BLOCK]);
    fn length(bits: u64) -> [u8; 8];
}

pub struct Blocks<C> {
    state: [u32; 8],
    total: u64,
    buffer: [u8; BLOCK],
    used: usize,
    compress: std::marker::PhantomData<C>,
}

impl<C: Compress> Default for Blocks<C> {
    fn default() -> Self {
        Self {
            state: C::START,
            total: 0,
            buffer: [0; BLOCK],
            used: 0,
            compress: std::marker::PhantomData,
        }
    }
}

impl<C: Compress> Blocks<C> {
    pub fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.used > 0 {
            let n = data.len().min(BLOCK - self.used);
            self.buffer[self.used..self.used + n].copy_from_slice(&data[..n]);
            self.used += n;
            data = &data[n..];
            if self.used < BLOCK {
                return;
            }
            C::compress(&mut self.state, &self.buffer);
        }
        let (blocks, rest) = data.as_chunks();
        for block in blocks {
            C::compress(&mut self.state, block);
        }
        self.buffer[..rest.len()].copy_from_slice(rest);
        self.used = rest.len();
    }

    /// Adds the padding.
    pub fn finish(mut self) -> [u32; 8] {
        self.buffer[self.used] = 0x80;
        self.buffer[self.used + 1..].fill(0);
        if self.used >= BLOCK - 8 {
            C::compress(&mut self.state, &self.buffer);
            self.buffer.fill(0);
        }
        self.buffer[BLOCK - 8..].copy_from_slice(&C::length(self.total * 8));
        C::compress(&mut self.state, &self.buffer);
        self.state
    }
}

#[cfg(test)]
#[path = "tests/hash.rs"]
mod tests;
