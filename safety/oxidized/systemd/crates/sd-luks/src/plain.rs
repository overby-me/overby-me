//! Volumes of dm-crypt without a header: all about them has to be known, and any passphrase gives a key. From `_crypt_format_plain()` and
//! `process_key()` of `lib/setup.c`, and `lib/crypt_plain.c`.

use md5::{Digest, Md5};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};

use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::{Mapping, dm};
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::hash::Hash;
use sd_crypt::params::PlainParams;
use sd_crypt::table::CryptTable;

use crate::cipher;

/// Longer names of hashes are none.
const HASH_NAME_MAX: usize = 256;

pub struct Plain {
    pub cipher: CipherSpec,
    /// `None` if the passphrase is the key
    pub hash: Option<String>,
    pub key_size: usize,
    /// In sectors
    pub offset: u64,
    pub skip: u64,
    pub sector_size: u32,
}

/// MD5 is only for old volumes of this type, so it is not in [`Hash`], where headers could ask for it.
enum PlainHash {
    Md5,
    Other(Hash),
}

impl PlainHash {
    fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("md5") {
            Some(Self::Md5)
        } else {
            Hash::from_name(name).map(Self::Other)
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Other(h) => h.size(),
        }
    }

    fn digest(&self, prefix: &[u8], passphrase: &[u8]) -> Erased {
        Erased::from(match self {
            Self::Md5 => Md5::new()
                .chain_update(prefix)
                .chain_update(passphrase)
                .finalize()
                .to_vec(),
            Self::Other(h) => h.digest(&[prefix, passphrase]),
        })
    }

    /// A key of any size: a hash of the passphrase, followed by one of `A` and the passphrase, of `AA` and the passphrase and so on.
    fn fill(&self, key: &mut [u8], passphrase: &[u8]) {
        let mut prefix = Vec::new();
        for piece in key.chunks_mut(self.size()) {
            let digest = self.digest(&prefix, passphrase);
            let n = piece.len();
            piece.copy_from_slice(&digest[..n]);
            prefix.push(b'A');
        }
    }
}

impl Plain {
    pub fn new(p: &PlainParams<'_>, data: &Device) -> Result<Self> {
        if p.volume_key_size > 1024 {
            log_error!("Invalid key size.");
            return Err(Errno::EINVAL);
        }
        let sector_size = if p.sector_size == 0 {
            512
        } else {
            p.sector_size
        };
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            log_error!("Unsupported encryption sector size.");
            return Err(Errno::EINVAL);
        }
        if sector_size > 512
            && let Ok(size) = data.size()
        {
            let rest = size.wrapping_sub(p.offset.wrapping_mul(SECTOR_SIZE));
            if !rest.is_multiple_of(sector_size.into()) {
                log_error!("Device size is not aligned to requested sector size.");
                return Err(Errno::EINVAL);
            }
            data.set_loop_block_size(sector_size);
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

    /// As the table of an active volume has it. There is no way to tell the hash.
    pub fn active(name: &str) -> Result<Self> {
        let info = dm()?.table(name)?.ok_or(Errno::ENODEV)?;
        let table = info.targets.first().and_then(CryptTable::parse);
        let table = table.ok_or(Errno::ENOTSUP)?;
        Ok(Self {
            cipher: cipher::of_table(&table.cipher).ok_or(Errno::EINVAL)?,
            hash: None,
            key_size: table.key.size(),
            offset: table.offset,
            skip: table.iv_offset,
            sector_size: table.sector_size,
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

    /// The key for a passphrase. The name of the hash can have a size behind it, `sha512:32`: the rest of the key is zero then. The hash
    /// `plain` stands for the passphrase itself.
    pub fn derive(&self, passphrase: &[u8]) -> Result<Erased> {
        if self.key_size == 0 {
            return Err(Errno::EINVAL);
        }
        let mut key = Erased::from(vec![0; self.key_size]);
        let Some(name) = self.hash.as_deref() else {
            let n = passphrase.len().min(key.len());
            key[..n].copy_from_slice(&passphrase[..n]);
            return Ok(key);
        };
        let failed = || {
            log_error!("Key processing error (using hash {name}).");
            Errno::EINVAL
        };
        let (algorithm, size) = match name.split_once(':') {
            Some((algorithm, size)) => {
                let digits = size.bytes().take_while(u8::is_ascii_digit).count();
                let size = size[..digits].parse().ok().filter(|s| *s <= self.key_size);
                (algorithm, size.ok_or_else(failed)?)
            }
            None => (name, self.key_size),
        };
        if name.len() >= HASH_NAME_MAX {
            return Err(failed());
        }
        log_debug!("Plain: hashing passphrase using {name}.");
        let part = &mut key[..size];
        if algorithm == "plain" {
            part.copy_from_slice(passphrase.get(..size).ok_or_else(failed)?);
            return Ok(key);
        }
        let algorithm = PlainHash::from_name(algorithm).ok_or_else(|| {
            log_error!("Hash algorithm {name} not supported.");
            Errno::EINVAL
        })?;
        algorithm.fill(part, passphrase);
        Ok(key)
    }
}

#[cfg(test)]
#[path = "tests/plain.rs"]
mod tests;
