//! Keys that are derived from other keys or from passwords

use argon2::{Algorithm, Argon2, Params, Version};
use hkdf::Hkdf;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};

use crate::digest::{Digest, with_digest};

/// HKDF (RFC 5869). An empty salt is as good as none. `ENOTRECOVERABLE` if it cannot yield as much, which is what OpenSSL's
/// errors become.
pub fn hkdf(digest: Digest, key: &[u8], salt: &[u8], info: &[u8], size: usize) -> Result<Erased> {
    let mut derived = Erased::from(vec![0; size]);
    with_digest!(digest, D => Hkdf::<D>::new(Some(salt), key).expand(info, &mut derived)).map_err(
        |e| {
            log_debug!("Cannot derive a key of {size} bytes with HKDF: {e}");
            Errno::ENOTRECOVERABLE
        },
    )?;
    Ok(derived)
}

/// PBKDF2 with HMAC (RFC 8018). `ENOTRECOVERABLE` for no iterations.
pub fn pbkdf2(
    digest: Digest,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    size: usize,
) -> Result<Erased> {
    // The number of the block has 32 bits.
    if iterations == 0 || u32::try_from(size.div_ceil(digest.size())).is_err() {
        return Err(Errno::ENOTRECOVERABLE);
    }
    let mut derived = Erased::from(vec![0; size]);
    with_digest!(digest, D => pbkdf2::pbkdf2_hmac::<D>(password, salt, iterations, &mut derived));
    Ok(derived)
}

/// Argon2id (RFC 9106), with a thread for each lane as far as there are processors
pub fn argon2id(
    password: &[u8],
    salt: &[u8],
    memory_kb: u32,
    iterations: u32,
    lanes: u32,
    size: usize,
) -> Result<Erased> {
    let failed = |e| {
        log_debug!("Failed to derive a key with Argon2id: {e}");
        match e {
            argon2::Error::OutOfMemory => Errno::ENOMEM,
            _ => Errno::ENOTRECOVERABLE,
        }
    };
    let params = Params::new(memory_kb, iterations, lanes, Some(size)).map_err(failed)?;
    let mut derived = Erased::from(vec![0; size]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password, salt, &mut derived)
        .map_err(failed)?;
    Ok(derived)
}
