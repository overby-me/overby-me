//! Encryption, with the names that OpenSSL has for ciphers

use aes::cipher::array::Array;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::consts::{U12, U16};
use aes::cipher::{
    BlockCipherDecrypt, BlockCipherEncrypt, BlockModeDecrypt, BlockModeEncrypt, BlockSizeUser,
    KeyInit, KeyIvInit, StreamCipher,
};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::aead::AeadInOut;
use aes_gcm::{AesGcm, Tag};
use aria::{Aria128, Aria192, Aria256};
use camellia::{Camellia128, Camellia192, Camellia256};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use subtle::ConstantTimeEq;

const BLOCK: usize = 16;
pub const GCM_TAG_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    Aes,
    Aria,
    Camellia,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Cbc,
    Cfb,
    Ctr,
    Gcm,
    Xts,
}

/// One like "aes-256-cbc", which pads with PKCS#7
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cipher {
    algorithm: Algorithm,
    /// Of one key. XTS has two.
    bits: usize,
    mode: Mode,
}

/// Evaluates something with `$C` as the block cipher.
macro_rules! with_block_cipher {
    ($cipher:expr, $C:ident => $e:expr) => {{
        macro_rules! with {
            ($T:ty) => {{
                type $C = $T;
                $e
            }};
        }
        match ($cipher.algorithm, $cipher.bits) {
            (Algorithm::Aes, 128) => with!(Aes128),
            (Algorithm::Aes, 192) => with!(Aes192),
            (Algorithm::Aes, _) => with!(Aes256),
            (Algorithm::Aria, 128) => with!(Aria128),
            (Algorithm::Aria, 192) => with!(Aria192),
            (Algorithm::Aria, _) => with!(Aria256),
            (Algorithm::Camellia, 128) => with!(Camellia128),
            (Algorithm::Camellia, 192) => with!(Camellia192),
            (Algorithm::Camellia, _) => with!(Camellia256),
        }
    }};
}

fn failed(what: impl std::fmt::Display) -> Errno {
    log_debug!("{what}");
    Errno::ENOTRECOVERABLE
}

fn xts<C>(key: &[u8]) -> Result<xts_mode::Xts128<C>>
where
    C: KeyInit + BlockSizeUser<BlockSize = U16>,
{
    let (key1, key2) = key.split_at(key.len() / 2);
    let new = |key| C::new_from_slice(key).map_err(failed);
    Ok(xts_mode::Xts128::new(new(key1)?, new(key2)?))
}

impl Cipher {
    /// Whatever the case, `None` for those that are not there: other modes, SM4, DES
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let mut parts = name.split('-');
        let algorithm = match parts.next()? {
            "aes" => Algorithm::Aes,
            "aria" => Algorithm::Aria,
            "camellia" => Algorithm::Camellia,
            _ => return None,
        };
        let bits = match parts.next()? {
            "128" => 128,
            "192" => 192,
            "256" => 256,
            _ => return None,
        };
        let mode = match (parts.next()?, algorithm, bits) {
            ("cbc", ..) => Mode::Cbc,
            ("cfb", ..) => Mode::Cfb,
            ("ctr", ..) => Mode::Ctr,
            ("gcm", Algorithm::Aes, _) => Mode::Gcm,
            ("xts", Algorithm::Aes, 128 | 256) => Mode::Xts,
            _ => return None,
        };
        parts.next().is_none().then_some(Self {
            algorithm,
            bits,
            mode,
        })
    }

    pub fn key_length(self) -> usize {
        self.bits / 8 * if self.mode == Mode::Xts { 2 } else { 1 }
    }

    pub fn iv_length(self) -> usize {
        if self.mode == Mode::Gcm { 12 } else { BLOCK }
    }

    /// Of a key that is too long the beginning is used, as OpenSSL does it.
    fn check<'a>(self, key: &'a [u8], iv: &[u8]) -> Result<&'a [u8]> {
        if iv.len() != self.iv_length() {
            return Err(Errno::EINVAL);
        }
        key.get(..self.key_length()).ok_or(Errno::EINVAL)
    }

    /// `EOPNOTSUPP` for a cipher with authentication, and `ENOTRECOVERABLE` if XTS is given less than a block, or one key twice.
    pub fn encrypt(self, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        let key = self.check(key, iv)?;
        let mut out = data.to_vec();
        with_block_cipher!(self, C => match self.mode {
            Mode::Cbc => {
                let c = cbc::Encryptor::<C>::new_from_slices(key, iv).map_err(failed)?;
                return Ok(c.encrypt_padded_vec::<Pkcs7>(data));
            }
            Mode::Cfb => cfb_mode::Encryptor::<C>::new_from_slices(key, iv).map_err(failed)?.encrypt(&mut out),
            Mode::Ctr => self.apply_keystream::<ctr::Ctr128BE<C>>(key, iv, &mut out)?,
            Mode::Gcm => return Err(Errno::EOPNOTSUPP),
            Mode::Xts => {
                let (key1, key2) = key.split_at(key.len() / 2);
                if data.len() < BLOCK || key1.ct_eq(key2).into() {
                    return Err(failed("Cannot encrypt less than a block with XTS, or with twice the same key"));
                }
                xts::<C>(key)?.encrypt_sector(&mut out, tweak(iv)?);
            }
        });
        Ok(out)
    }

    /// The counterpart. `EBADMSG` if the padding is wrong.
    pub fn decrypt(self, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Erased> {
        let key = self.check(key, iv)?;
        let mut out = Erased::from(data.to_vec());
        with_block_cipher!(self, C => match self.mode {
            Mode::Cbc => {
                let c = cbc::Decryptor::<C>::new_from_slices(key, iv).map_err(failed)?;
                let n = c.decrypt_padded::<Pkcs7>(&mut out).map_err(|e| {
                    log_debug!("Failed to decrypt: {e}");
                    Errno::EBADMSG
                })?.len();
                return Ok(Erased::from(out[..n].to_vec()));
            }
            Mode::Cfb => cfb_mode::Decryptor::<C>::new_from_slices(key, iv).map_err(failed)?.decrypt(&mut out),
            Mode::Ctr => self.apply_keystream::<ctr::Ctr128BE<C>>(key, iv, &mut out)?,
            Mode::Gcm => return Err(Errno::EOPNOTSUPP),
            Mode::Xts => {
                if data.len() < BLOCK {
                    return Err(failed("Cannot decrypt less than a block with XTS"));
                }
                xts::<C>(key)?.decrypt_sector(&mut out, tweak(iv)?);
            }
        });
        Ok(out)
    }

    fn apply_keystream<S: KeyIvInit + StreamCipher>(
        self,
        key: &[u8],
        iv: &[u8],
        data: &mut [u8],
    ) -> Result {
        S::new_from_slices(key, iv)
            .map_err(failed)?
            .try_apply_keystream(data)
            .map_err(failed)
    }

    /// With authentication. `EOPNOTSUPP` for a cipher without.
    pub fn seal(self, key: &[u8], iv: &[u8], data: &[u8]) -> Result<(Vec<u8>, [u8; GCM_TAG_SIZE])> {
        let key = self.check(key, iv)?;
        let mut out = data.to_vec();
        let tag = match (self.mode, self.bits) {
            (Mode::Gcm, 128) => seal::<Aes128>(key, iv, &mut out),
            (Mode::Gcm, 192) => seal::<Aes192>(key, iv, &mut out),
            (Mode::Gcm, _) => seal::<Aes256>(key, iv, &mut out),
            _ => Err(Errno::EOPNOTSUPP),
        }?;
        Ok((out, tag))
    }

    /// The counterpart. `None` if anything about it is wrong.
    pub fn open(self, key: &[u8], iv: &[u8], data: &[u8], tag: &[u8]) -> Result<Option<Erased>> {
        let key = self.check(key, iv)?;
        // A shorter tag would be easier to guess.
        let Ok(tag) = <[u8; GCM_TAG_SIZE]>::try_from(tag) else {
            return Err(Errno::EINVAL);
        };
        let mut out = Erased::from(data.to_vec());
        let right = match (self.mode, self.bits) {
            (Mode::Gcm, 128) => open::<Aes128>(key, iv, &mut out, tag),
            (Mode::Gcm, 192) => open::<Aes192>(key, iv, &mut out, tag),
            (Mode::Gcm, _) => open::<Aes256>(key, iv, &mut out, tag),
            _ => Err(Errno::EOPNOTSUPP),
        }?;
        Ok(right.then_some(out))
    }
}

fn tweak(iv: &[u8]) -> Result<Array<u8, U16>> {
    iv.try_into().map_err(failed)
}

trait Aes: KeyInit + BlockSizeUser<BlockSize = U16> + BlockCipherEncrypt + BlockCipherDecrypt {}
impl<T> Aes for T where
    T: KeyInit + BlockSizeUser<BlockSize = U16> + BlockCipherEncrypt + BlockCipherDecrypt
{
}

fn seal<C: Aes>(key: &[u8], iv: &[u8], data: &mut [u8]) -> Result<[u8; GCM_TAG_SIZE]> {
    let nonce: Array<u8, U12> = iv.try_into().map_err(failed)?;
    let tag = AesGcm::<C, U12>::new_from_slice(key)
        .map_err(failed)?
        .encrypt_inout_detached(&nonce, b"", data.into())
        .map_err(failed)?;
    Ok(tag.into())
}

fn open<C: Aes>(key: &[u8], iv: &[u8], data: &mut [u8], tag: [u8; GCM_TAG_SIZE]) -> Result<bool> {
    let nonce: Array<u8, U12> = iv.try_into().map_err(failed)?;
    let c = AesGcm::<C, U12>::new_from_slice(key).map_err(failed)?;
    Ok(
        c.decrypt_inout_detached(&nonce, b"", data.into(), &Tag::from(tag))
            .is_ok(),
    )
}
