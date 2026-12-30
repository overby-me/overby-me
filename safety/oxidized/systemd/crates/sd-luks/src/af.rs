//! The anti-forensic splitter, sections 2.4 and 2.4.1 of the description of LUKS1: a key becomes so many stripes that all of them are
//! needed to get it back, and it is enough if one of them is really erased.

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result};

use sd_crypt::hash::Hash;

/// `H1`: each piece of the size of the hash is replaced by the hash of its number and itself.
fn diffuse(hash: Hash, block: &mut [u8]) {
    for (i, piece) in block.chunks_mut(hash.size()).enumerate() {
        let number = (i as u32).to_be_bytes();
        let digest = Erased::from(hash.digest(&[&number, piece]));
        let n = piece.len();
        piece.copy_from_slice(&digest[..n]);
    }
}

fn xor(a: &mut [u8], b: &[u8]) {
    for (a, b) in a.iter_mut().zip(b) {
        *a ^= b;
    }
}

/// `d` after all stripes but the last
fn chain(hash: Hash, stripes: &[u8], size: usize) -> Erased {
    let mut d = Erased::from(vec![0; size]);
    for s in stripes.chunks_exact(size) {
        xor(&mut d, s);
        diffuse(hash, &mut d);
    }
    d
}

pub fn split(hash: Hash, key: &[u8], stripes: usize) -> Result<Erased> {
    let size = key.len().checked_mul(stripes).ok_or(Errno::EINVAL)?;
    if size == 0 {
        return Err(Errno::EINVAL);
    }
    let mut out = Erased::from(vec![0; size]);
    let (random, last) = out.split_at_mut(size - key.len());
    crypto_random_bytes(random)?;
    last.copy_from_slice(key);
    xor(last, &chain(hash, random, key.len()));
    Ok(out)
}

pub fn merge(hash: Hash, split: &[u8], size: usize, stripes: usize) -> Result<Erased> {
    if size == 0 || size.checked_mul(stripes) != Some(split.len()) {
        return Err(Errno::EINVAL);
    }
    let (random, last) = split.split_at(split.len() - size);
    let mut key = chain(hash, random, size);
    xor(&mut key, last);
    Ok(key)
}

#[cfg(test)]
#[path = "tests/af.rs"]
mod tests;
