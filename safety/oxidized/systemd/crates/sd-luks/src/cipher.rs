//! Which ciphers can be used for what: `lib/utils_crypt.c`, `lib/crypto_backend/cipher_generic.c`.

use std::rc::Rc;

use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_error};
use sd_crypt::cipher::CipherSpec;
use sd_crypt::device::Device;

use crate::sectors::iv_size;
use crate::storage::{Encryption, Storage};

/// `LUKS2_keyslot_cipher_incompatible()`, without the part about tags: whether the area of a slot can be encrypted with it.
pub fn is_usable_for_slots(cipher: &str) -> bool {
    let Some(spec) = CipherSpec::parse(cipher) else {
        return false;
    };
    // `paes` has keys that only the hardware can use, which no passphrase can be derived into.
    !cipher.starts_with("capi:")
        && !spec.is_null()
        && !spec.name.eq_ignore_ascii_case("paes")
        && iv_size(&spec.name, spec.mode.split('-').next().unwrap_or_default()).is_some()
}

/// `crypt_check_cipher()`: whether there is one that takes a key of this size. This uses a cipher on a sector that is not written.
pub fn check(device: &Rc<Device>, cipher: &CipherSpec, key_size: usize) -> Result {
    if cipher.is_null() {
        return Ok(());
    }
    let key = crypto_random_bytes_allocate_iovec(key_size)?;
    let encryption = Encryption {
        cipher,
        key: &key,
        sector_size: 512,
    };
    Storage::open(device, 0, 512, encryption)
        .map(drop)
        .map_err(|_e| {
            log_error!(
                "Failed to setup dm-crypt key mapping for device {}.\n\
             Check that kernel supports {cipher} cipher (check syslog for more info).",
                device.path()
            );
            Errno::EINVAL
        })
}

#[cfg(test)]
#[path = "tests/cipher.rs"]
mod tests;
