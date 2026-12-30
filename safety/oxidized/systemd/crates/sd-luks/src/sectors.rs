//! Encryption of sectors like dm-crypt's, for key slots, and for the data of a volume that is encrypted in place.
//!
//! For slots AES-XTS, which nearly all have, comes from the crates `aes` and `xts-mode`, so that it depends neither on the kernel nor on
//! being root. The data of a volume and all other ciphers are left to the kernel. The initialization vectors are those of libcryptsetup's `lib/crypto_backend/crypto_storage.c`,
//! LGPL-2.1-or-later.

use aes::cipher::KeyInit;
use aes::{Aes128, Aes256};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug};
use sd_crypt::cipher::{CipherSpec, Direction, KernelCipher};
use sd_crypt::device::SECTOR_SIZE;
use sd_crypt::hash::{Hash, same_secret};
use xts_mode::Xts128;

enum Vector {
    None,
    Null,
    Plain,
    Plain64,
    Plain64Be,
    Essiv(KernelCipher),
    Benbi { shift: u32 },
    Eboiv(KernelCipher),
}

/// How large the vector is, which is the size of a block for all modes but the two that work on whole sectors.
pub fn iv_size(block_cipher: &str, mode: &str) -> Option<usize> {
    if mode.eq_ignore_ascii_case("ecb") {
        return Some(0);
    }
    if mode.eq_ignore_ascii_case("hctr2") || mode.eq_ignore_ascii_case("adiantum") {
        return Some(32);
    }
    Some(match block_cipher.to_ascii_lowercase().as_str() {
        "cipher_null" | "aes" | "serpent" | "twofish" | "anubis" | "camellia" | "cast6"
        | "seed" | "sm4" | "aria" | "kuznyechik" => 16,
        "blowfish" | "cast5" | "des" | "des3_ede" | "khazad" | "tea" | "xtea" => 8,
        _ => return None,
    })
}

/// AES in XTS mode. `aes` takes the instructions of the processor for it, AES-NI, VAES or those of ARMv8, if it has them when the program
/// runs, and otherwise a software version without tables or branches that depend on the data.
pub enum AesXts {
    Aes128(Box<Xts128<Aes128>>),
    Aes256(Box<Xts128<Aes256>>),
}

impl AesXts {
    /// `EINVAL` for a key whose halves are the same, which would undo part of what XTS is for. OpenSSL refuses these as well.
    pub fn new(key: &[u8]) -> Result<Self> {
        let (data, tweak) = key.split_at(key.len() / 2);
        if same_secret(data, tweak) {
            log_debug!("The two halves of a key for XTS are the same.");
            return Err(Errno::EINVAL);
        }
        fn both<C>(data: &[u8], tweak: &[u8]) -> Result<Box<Xts128<C>>>
        where
            C: KeyInit + aes::cipher::BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
        {
            let new = |key| C::new_from_slice(key).map_err(|_e| Errno::EINVAL);
            Ok(Box::new(Xts128::new(new(data)?, new(tweak)?)))
        }
        match key.len() {
            32 => both(data, tweak).map(Self::Aes128),
            64 => both(data, tweak).map(Self::Aes256),
            _ => Err(Errno::EINVAL),
        }
    }

    /// One sector in place. `EINVAL` unless it consists of whole blocks: nothing here has other sectors, and the crate would panic for
    /// less than one block.
    pub fn crypt(&self, direction: Direction, tweak: [u8; 16], sector: &mut [u8]) -> Result {
        if sector.is_empty() || !sector.len().is_multiple_of(16) {
            return Err(Errno::EINVAL);
        }
        let tweak = tweak.into();
        match (self, direction) {
            (Self::Aes128(c), Direction::Encrypt) => c.encrypt_sector(sector, tweak),
            (Self::Aes128(c), Direction::Decrypt) => c.decrypt_sector(sector, tweak),
            (Self::Aes256(c), Direction::Encrypt) => c.encrypt_sector(sector, tweak),
            (Self::Aes256(c), Direction::Decrypt) => c.decrypt_sector(sector, tweak),
        }
        Ok(())
    }
}

enum Cipher {
    /// `cipher_null`
    None,
    AesXts(AesXts),
    Kernel(KernelCipher),
}

/// Encrypts and decrypts sectors with a key.
pub struct SectorCipher {
    cipher: Cipher,
    vector: Vector,
    iv_size: usize,
    sector_size: usize,
    /// Sectors are counted in units of their size instead of 512 bytes, dm-crypt's `iv_large_sectors`.
    large_iv: bool,
}

impl SectorCipher {
    /// `ENOTSUP` or `ENOENT` for a cipher other than AES-XTS that the kernel does not have for user space, though it may have it in
    /// dm-crypt.
    pub fn new(spec: &CipherSpec, key: &[u8], sector_size: u32, large_iv: bool) -> Result<Self> {
        Self::with(spec, key, sector_size, large_iv, true)
    }

    /// Always with the cipher of the kernel
    pub fn with_kernel(
        spec: &CipherSpec,
        key: &[u8],
        sector_size: u32,
        large_iv: bool,
    ) -> Result<Self> {
        Self::with(spec, key, sector_size, large_iv, false)
    }

    fn with(
        spec: &CipherSpec,
        key: &[u8],
        sector_size: u32,
        large_iv: bool,
        own_xts: bool,
    ) -> Result<Self> {
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            return Err(Errno::EINVAL);
        }
        if spec.is_null() {
            return Ok(Self {
                cipher: Cipher::None,
                vector: Vector::None,
                iv_size: 0,
                sector_size: sector_size as usize,
                large_iv,
            });
        }
        let (algorithm, mode, iv) = spec.kernel().ok_or(Errno::EINVAL)?;
        let block_cipher = spec.block_cipher().ok_or(Errno::EINVAL)?;
        let iv_size = iv_size(block_cipher, &mode).ok_or(Errno::ENOENT)?;
        // XTS has no use for 192 bits in its standard, but the kernel does take them.
        let cipher = if own_xts && algorithm == "xts(aes)" && key.len() != 48 {
            Cipher::AesXts(AesXts::new(key)?)
        } else {
            Cipher::Kernel(KernelCipher::new(&algorithm, key)?)
        };
        let vector = Self::vector(block_cipher, iv, key, iv_size)?;
        Ok(Self {
            cipher,
            vector,
            iv_size,
            sector_size: sector_size as usize,
            large_iv,
        })
    }

    fn vector(block_cipher: &str, iv: Option<&str>, key: &[u8], iv_size: usize) -> Result<Vector> {
        let ecb = |key: &[u8]| KernelCipher::new(&format!("ecb({block_cipher})"), key);
        match (iv_size, iv) {
            (0, None) => return Ok(Vector::None),
            (0, Some(_)) | (_, None) => return Err(Errno::EINVAL),
            (_, Some(_)) => {}
        }
        let iv = iv.unwrap_or_default().to_ascii_lowercase();
        Ok(match iv.as_str() {
            "null" => Vector::Null,
            "plain" => Vector::Plain,
            "plain64" => Vector::Plain64,
            "plain64be" => Vector::Plain64Be,
            "benbi" => Vector::Benbi {
                shift: 9u32.checked_sub(iv_size.ilog2()).ok_or(Errno::EINVAL)?,
            },
            "eboiv" => Vector::Eboiv(ecb(key)?),
            _ => {
                let name = iv.strip_prefix("essiv:").ok_or(Errno::ENOENT)?;
                let hash = Hash::from_name(name).ok_or(Errno::ENOENT)?;
                Vector::Essiv(ecb(&Erased::from(hash.digest(&[key])))?)
            }
        })
    }

    /// `sector` in units of 512 bytes
    fn iv(&self, sector: u64) -> Result<Vec<u8>> {
        let number = if self.large_iv {
            sector / (self.sector_size as u64 / SECTOR_SIZE)
        } else {
            sector
        };
        let mut iv = vec![0; self.iv_size];
        let encrypted = |cipher: &KernelCipher, plain: Vec<u8>| {
            let mut iv = vec![0; plain.len()];
            cipher.crypt(Direction::Encrypt, &[], &plain, &mut iv)?;
            Ok(iv)
        };
        match &self.vector {
            Vector::None | Vector::Null => {}
            Vector::Plain => iv[..4].copy_from_slice(&(number as u32).to_le_bytes()),
            Vector::Plain64 => iv[..8].copy_from_slice(&number.to_le_bytes()),
            Vector::Plain64Be => iv[self.iv_size - 8..].copy_from_slice(&number.to_be_bytes()),
            Vector::Benbi { shift } => {
                let n = (number << shift).wrapping_add(1);
                iv[self.iv_size - 8..].copy_from_slice(&n.to_be_bytes());
            }
            Vector::Essiv(cipher) => {
                iv[..8].copy_from_slice(&number.to_le_bytes());
                return encrypted(cipher, iv);
            }
            Vector::Eboiv(cipher) => {
                let n = number << self.sector_size.ilog2();
                iv[..8].copy_from_slice(&n.to_le_bytes());
                return encrypted(cipher, iv);
            }
        }
        Ok(iv)
    }

    /// In place. The buffer has whole sectors, of which the first has this number in units of 512 bytes.
    pub fn crypt(&self, direction: Direction, first_sector: u64, buffer: &mut [u8]) -> Result {
        if !buffer.len().is_multiple_of(self.sector_size) {
            return Err(Errno::EINVAL);
        }
        let mut out = Erased::from(vec![0; self.sector_size]);
        for (i, sector) in buffer.chunks_exact_mut(self.sector_size).enumerate() {
            let number = first_sector + (i * self.sector_size) as u64 / SECTOR_SIZE;
            match &self.cipher {
                Cipher::None => return Ok(()),
                Cipher::AesXts(cipher) => {
                    let tweak = self.iv(number)?.try_into().map_err(|_e| Errno::EINVAL)?;
                    cipher.crypt(direction, tweak, sector)?;
                }
                Cipher::Kernel(cipher) => {
                    cipher.crypt(direction, &self.iv(number)?, sector, &mut out)?;
                    sector.copy_from_slice(&out);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/sectors.rs"]
mod tests;
