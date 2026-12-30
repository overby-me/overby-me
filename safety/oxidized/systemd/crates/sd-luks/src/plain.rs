//! Volumes of dm-crypt without a header: all about them has to be known, and any passphrase gives a key.

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_error};

use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::Mapping;
use sd_crypt::hash::Hash;
use sd_crypt::params::PlainParams;

pub struct Plain {
    pub cipher: CipherSpec,
    /// `None` if the passphrase is the key
    hash: Option<String>,
    pub key_size: usize,
    pub offset: u64,
    skip: u64,
    pub sector_size: u32,
}

impl Plain {
    pub fn new(p: &PlainParams<'_>) -> Result<Self> {
        if p.volume_key_size > 1024 {
            log_error!(
                "A key of {} bytes is longer than dm-crypt takes.",
                p.volume_key_size
            );
            return Err(Errno::EINVAL);
        }
        let sector_size = if p.sector_size == 0 {
            512
        } else {
            p.sector_size
        };
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            log_error!("Sectors of {sector_size} bytes cannot be encrypted.");
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            cipher: CipherSpec::new(p.cipher, p.cipher_mode),
            hash: p.hash.map(str::to_owned),
            key_size: p.volume_key_size,
            offset: p.offset,
            skip: p.skip,
            sector_size,
        })
    }

    pub fn mapping(&self) -> Mapping<'_> {
        Mapping {
            kind: "PLAIN",
            uuid: None,
            cipher: &self.cipher,
            iv_offset: self.skip,
            offset: self.offset,
            size: None,
            sector_size: self.sector_size,
            large_iv: false,
            tags: None,
            key_description: None,
        }
    }

    /// The key for a passphrase: its hash, or as much of it as is needed. `EOPNOTSUPP` for a key that is longer than the hash. How
    /// libcryptsetup makes one is in nothing that this crate was written from.
    pub fn derive(&self, passphrase: &[u8]) -> Result<Erased> {
        let mut key = Erased::from(vec![0; self.key_size]);
        let Some(name) = self.hash.as_deref() else {
            let n = passphrase.len().min(key.len());
            key[..n].copy_from_slice(&passphrase[..n]);
            return Ok(key);
        };
        let hash = Hash::from_name(name).ok_or_else(|| {
            log_error!("The hash {name} is not known here.");
            Errno::EINVAL
        })?;
        if key.len() > hash.size() {
            log_error!("The hash {name} is shorter than the key, which is not supported.");
            return Err(Errno::EOPNOTSUPP);
        }
        let digest = Erased::from(hash.digest(&[passphrase]));
        let n = key.len();
        key.copy_from_slice(&digest[..n]);
        Ok(key)
    }
}

#[cfg(test)]
#[path = "tests/plain.rs"]
mod tests;
