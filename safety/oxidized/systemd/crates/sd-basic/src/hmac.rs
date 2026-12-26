//! `src/basic/hmac.c`, after FIPS 198.

use crate::memory_util::explicit_bzero_safe;
use crate::sha256::{SHA256_DIGEST_SIZE, Sha256, sha256_direct};

const HMAC_BLOCK_SIZE: usize = 64;

pub fn hmac_sha256(key: impl AsRef<[u8]>, input: impl AsRef<[u8]>) -> [u8; SHA256_DIGEST_SIZE] {
    let key = key.as_ref();
    let mut block = [0; HMAC_BLOCK_SIZE];
    if key.len() > HMAC_BLOCK_SIZE {
        block[..SHA256_DIGEST_SIZE].copy_from_slice(&sha256_direct(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    // XORed with the padding of the inner and the outer pass. Whoever knows the result knows the key.
    let pass = |padding: u8, input: &[u8]| {
        let mut padded = block.map(|b| b ^ padding);
        let mut hash = Sha256::new();
        hash.process_bytes(padded);
        explicit_bzero_safe(&mut padded);
        hash.process_bytes(input);
        hash.finish()
    };
    let inner = pass(0x36, input.as_ref());
    let result = pass(0x5c, &inner);
    explicit_bzero_safe(&mut block);
    result
}

#[cfg(test)]
#[path = "tests/hmac.rs"]
mod tests;
