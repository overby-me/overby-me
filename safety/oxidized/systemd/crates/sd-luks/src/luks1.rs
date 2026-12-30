//! LUKS1, written after "LUKS1 On-Disk Format Specification", version 1.2.3. Volumes are only opened: nothing of systemd makes or changes
//! them.

use std::ffi::c_int;
use std::rc::Rc;

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

use crate::af;
use crate::storage::{Encryption, Storage};
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::Mapping;
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::hash::{Hash, same_secret};
use sd_crypt::params::*;

const MAGIC: &[u8; 6] = b"LUKS\xba\xbe";
const HEADER: usize = 592;
pub const KEYSLOTS: usize = 8;
const DIGEST: usize = 20;
const STRIPES: u32 = 4000;
const DISABLED: u32 = 0x0000_DEAD;
const ENABLED: u32 = 0x00AC_71F3;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Keyslot {
    enabled: bool,
    iterations: u32,
    salt: [u8; 32],
    /// In sectors
    offset: u32,
}

/// `struct luks_phdr`, checked
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub cipher: CipherSpec,
    hash: Hash,
    /// In sectors
    pub data_offset: u32,
    pub key_size: u32,
    digest: [u8; DIGEST],
    digest_salt: [u8; 32],
    digest_iterations: u32,
    pub uuid: String,
    slots: [Keyslot; KEYSLOTS],
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(std::array::from_fn(|i| b[at + i]))
}

fn text(b: &[u8]) -> Option<&str> {
    let end = b.iter().position(|b| *b == 0)?;
    str::from_utf8(&b[..end]).ok()
}

/// How many sectors the stripes of a key take.
fn stripes_sectors(key_size: u32) -> u64 {
    (u64::from(key_size) * u64::from(STRIPES)).div_ceil(SECTOR_SIZE)
}

impl Header {
    /// `EINVAL` if there is none, or one that is not as described.
    pub fn parse(b: &[u8; HEADER]) -> Result<Self> {
        let bad = |what: &str| {
            log_debug!("The LUKS1 header is not valid: {what}.");
            Errno::EINVAL
        };
        if b[..6] != MAGIC[..] || b[6..8] != [0, 1] {
            return Err(bad("the signature is missing"));
        }
        let field = |range: std::ops::Range<usize>| text(&b[range]).ok_or(Errno::EINVAL);
        let (cipher, mode) = (field(8..40)?, field(40..72)?);
        let cipher = CipherSpec::parse(&format!("{cipher}-{mode}"));
        let cipher = cipher.ok_or_else(|| bad("the cipher is no name"))?;
        let hash_name = field(72..104)?;
        let hash = Hash::from_name(hash_name).ok_or_else(|| {
            log_error!("The volume uses the hash {hash_name}, which is not known here.");
            Errno::EINVAL
        })?;
        let key_size = be32(b, 108);
        if key_size == 0 || key_size > 512 {
            return Err(bad("the size of the key is out of range"));
        }
        let data_offset = be32(b, 104);
        let uuid = field(168..208)?.to_owned();
        let digest_iterations = be32(b, 164);
        if digest_iterations == 0 {
            return Err(bad("the digest has no iterations"));
        }

        let mut slots = Vec::with_capacity(KEYSLOTS);
        for i in 0..KEYSLOTS {
            let s = &b[208 + 48 * i..][..48];
            let enabled = match be32(s, 0) {
                ENABLED => true,
                DISABLED => false,
                state => {
                    return Err(bad(&format!("key slot {i} has the state {state:#x}")));
                }
            };
            let slot = Keyslot {
                enabled,
                iterations: be32(s, 4),
                salt: std::array::from_fn(|i| s[8 + i]),
                offset: be32(s, 40),
            };
            if be32(s, 44) != STRIPES {
                return Err(bad("a key slot has another number of stripes"));
            }
            slots.push(slot);
        }
        let slots: [Keyslot; KEYSLOTS] = slots.try_into().map_err(|_v| Errno::EINVAL)?;
        let header = Self {
            cipher,
            hash,
            data_offset,
            key_size,
            digest: std::array::from_fn(|i| b[112 + i]),
            digest_salt: std::array::from_fn(|i| b[132 + i]),
            digest_iterations,
            uuid,
            slots,
        };
        header.check_areas()?;
        Ok(header)
    }

    /// The slots lie behind the header, before the data if that is on the same device, and not on each other.
    fn check_areas(&self) -> Result {
        let size = stripes_sectors(self.key_size);
        let mut areas: Vec<(u64, usize)> = self
            .slots
            .iter()
            .zip(0..)
            .map(|(s, i)| (u64::from(s.offset), i))
            .collect();
        areas.sort_unstable();
        let mut free = (HEADER as u64).div_ceil(SECTOR_SIZE);
        for (offset, i) in areas {
            if offset < free {
                log_debug!("Key slot {i} lies on the header or on another one.");
                return Err(Errno::EINVAL);
            }
            free = offset + size;
        }
        if self.data_offset != 0 && free > u64::from(self.data_offset) {
            log_debug!("The last key slot reaches into the data.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn verify(&self, key: &[u8]) -> Result {
        let digest = self
            .hash
            .pbkdf2(key, &self.digest_salt, self.digest_iterations, DIGEST)?;
        if same_secret(&digest, &self.digest) {
            Ok(())
        } else {
            Err(Errno::EPERM)
        }
    }
}

/// A LUKS1 volume that is not active, or not known to be.
pub struct Luks1 {
    pub header: Header,
    device: Rc<Device>,
}

impl Luks1 {
    pub fn load(device: &Rc<Device>) -> Result<Self> {
        let mut b = [0; HEADER];
        device.read_at(&mut b, 0).map_err(|e| {
            log_debug_errno!(e, "Failed to read the header of {}", device.path());
            Errno::EINVAL
        })?;
        Ok(Self {
            header: Header::parse(&b)?,
            device: Rc::clone(device),
        })
    }

    pub fn device(&self) -> &Rc<Device> {
        &self.device
    }

    fn open_slot(&self, slot: &Keyslot, passphrase: &[u8]) -> Result<Erased> {
        let h = &self.header;
        if h.cipher.is_null() && !passphrase.is_empty() {
            return Err(Errno::EPERM);
        }
        if slot.iterations == 0 {
            return Err(Errno::EINVAL);
        }
        let size = h.key_size as usize;
        let area_key = h
            .hash
            .pbkdf2(passphrase, &slot.salt, slot.iterations, size)?;
        let area = stripes_sectors(h.key_size) * SECTOR_SIZE;
        let mut stripes = Erased::from(vec![0; area as usize]);
        let encryption = Encryption {
            cipher: &h.cipher,
            key: &area_key,
            sector_size: 512,
        };
        Storage::open(
            &self.device,
            u64::from(slot.offset) * SECTOR_SIZE,
            area,
            encryption,
        )?
        .read(&mut stripes, 0)?;
        let used = &stripes[..size * STRIPES as usize];
        let key = af::merge(h.hash, used, size, STRIPES as usize)?;
        h.verify(&key)?;
        Ok(key)
    }

    /// The volume key in the slot that the passphrase is for. `EPERM` if it is for none, `ENOENT` if there is nothing to try.
    pub fn open(&self, keyslot: c_int, passphrase: &[u8]) -> Result<(u32, Erased)> {
        let mut result = Errno::ENOENT;
        for (slot, i) in self.header.slots.iter().zip(0u32..) {
            if !slot.enabled || keyslot != CRYPT_ANY_SLOT && keyslot != i.cast_signed() {
                continue;
            }
            log_debug!("Trying to open key slot {i} of LUKS1.");
            match self.open_slot(slot, passphrase) {
                Ok(key) => return Ok((i, key)),
                Err(Errno::EPERM) => result = Errno::EPERM,
                Err(e) => return Err(e),
            }
        }
        Err(result)
    }

    pub fn verify_volume_key(&self, key: &[u8]) -> Result {
        if key.len() != self.header.key_size as usize {
            return Err(Errno::EPERM);
        }
        self.header.verify(key)
    }

    /// One of the `CRYPT_SLOT_*`
    pub fn keyslot_status(&self, keyslot: c_int) -> c_int {
        let slots = &self.header.slots;
        let slot = usize::try_from(keyslot).ok().and_then(|k| slots.get(k));
        match slot {
            None => CRYPT_SLOT_INVALID,
            Some(s) if !s.enabled => CRYPT_SLOT_INACTIVE,
            Some(_) if slots.iter().filter(|s| s.enabled).count() == 1 => CRYPT_SLOT_ACTIVE_LAST,
            Some(_) => CRYPT_SLOT_ACTIVE,
        }
    }

    pub fn mapping(&self) -> Mapping<'_> {
        Mapping {
            kind: "LUKS1",
            uuid: Some(&self.header.uuid),
            cipher: &self.header.cipher,
            iv_offset: 0,
            offset: self.header.data_offset.into(),
            size: None,
            sector_size: 512,
            large_iv: false,
            tags: None,
            key_description: None,
        }
    }
}

#[cfg(test)]
#[path = "tests/luks1.rs"]
mod tests;
