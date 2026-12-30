//! Which ciphers can be used for what: `lib/utils_crypt.c`, `lib/crypto_backend/cipher_generic.c`.

use std::rc::Rc;

use sd_basic::Result;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::device::Device;

use crate::sectors::iv_size;
use crate::storage::{Encryption, Storage};

/// `crypt_parse_name_and_mode()`. `None` for a name that only the kernel knows, and for drivers with a hyphen in their names.
pub fn parse(s: &str) -> Option<CipherSpec> {
    match s.split_once('-') {
        Some((name, mode)) if name.starts_with("capi:") => {
            (!mode.contains(')')).then(|| CipherSpec::new(name, mode))
        }
        Some((name, "plain")) if !name.is_empty() => Some(CipherSpec::new(name, "cbc-plain")),
        None if s == "null" => Some(CipherSpec::new("cipher_null", "ecb")),
        _ => CipherSpec::parse(s),
    }
}

/// `crypt_capi_to_cipher()`, without the parts for integrity: what a table of dm-crypt calls `capi:xts(aes)-plain64` is
/// `aes-xts-plain64`.
pub fn of_table(s: &str) -> Option<CipherSpec> {
    let own = s.strip_prefix("capi:").and_then(|s| s.split_once('-'));
    let Some((algorithm, vector)) = own.filter(|(_, v)| !v.contains(')')) else {
        return parse(s);
    };
    let algorithm = algorithm.strip_suffix(')').unwrap_or(algorithm);
    match algorithm.split_once('(') {
        Some((mode, cipher)) if !mode.is_empty() && !cipher.is_empty() => {
            let cipher = cipher.split(')').next().unwrap_or_default();
            Some(CipherSpec::new(cipher, &format!("{mode}-{vector}")))
        }
        _ => parse(&format!("{algorithm}-{vector}")),
    }
}

/// `LUKS2_keyslot_cipher_incompatible()`, without the part about tags: whether the area of a slot can be encrypted with it.
pub fn is_usable_for_slots(cipher: &str) -> bool {
    let Some(spec) = parse(cipher) else {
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
    Storage::open(device, 0, 512, encryption).map(drop)
}

#[cfg(test)]
#[path = "tests/cipher.rs"]
mod tests;
