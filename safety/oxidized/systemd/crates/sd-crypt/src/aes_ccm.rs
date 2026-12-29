//! AES-256-CCM, with which BitLocker wraps its keys, from the crate `ccm`.

use aes::Aes256;
use ccm::Ccm;
use ccm::aead::{AeadInOut, KeyInit};
use ccm::consts::{U12, U16};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

pub const NONCE: usize = 12;
pub const TAG: usize = 16;

/// `EPERM` if the tag is not right, and then nothing of what was decrypted is left.
pub fn unwrap_key(key: &[u8], nonce: &[u8; NONCE], data: &[u8], tag: &[u8; TAG]) -> Result<Erased> {
    let cipher = Ccm::<Aes256, U16, U12>::new_from_slice(key).map_err(|_e| Errno::EINVAL)?;
    let mut out = Erased::from(data.to_vec());
    // The crate compares in constant time, and overwrites the buffer if it fails.
    cipher
        .decrypt_inout_detached(nonce.into(), &[], (&mut out[..]).into(), tag.into())
        .map_err(|_e| Errno::EPERM)?;
    Ok(out)
}

#[cfg(test)]
#[path = "tests/aes_ccm.rs"]
mod tests;
