//! Key slots of the type `luks2`: a key, split into stripes and encrypted with what a passphrase is derived into. Sections 3.2.1 and 4.2
//! to 4.4 of the description of the format.

use std::rc::Rc;

use sd_basic::memory_util::Erased;
use sd_basic::random_util::{crypto_random_bytes, crypto_random_bytes_allocate_iovec};
use sd_basic::{Errno, Result, log_debug, log_error};

use super::metadata::{
    AF_STRIPES, Area, Digest, Kdf, Keyslot, KeyslotKind, Metadata, Pbkdf2Digest, af_size,
};
use crate::af;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::device::Device;
use sd_crypt::hash::{Hash, same_secret};

use crate::argon::{Argon2Cost, argon2};
use crate::lock::Lock;
use crate::pbkdf::{ARGON2_MAX_MEMORY_KB, ARGON2_MAX_THREADS, Pbkdf, PbkdfKind};
use crate::storage::{Encryption, Storage};

const SALT: usize = 32;
/// What the areas of slots are aligned to.
const ALIGNMENT: u64 = 4096;

impl Pbkdf2Digest {
    pub fn new(key: &[u8], iterations: u32, hash: Hash, hash_name: &str) -> Result<Self> {
        let salt = crypto_random_bytes_allocate_iovec(SALT)?;
        Ok(Self {
            hash: hash_name.to_owned(),
            iterations,
            digest: hash.pbkdf2(key, &salt, iterations, hash.size())?.to_vec(),
            salt,
        })
    }

    fn is_of(&self, key: &[u8]) -> Result<bool> {
        let hash = Hash::from_name(&self.hash).ok_or(Errno::ENOTSUP)?;
        if self.digest.is_empty() || self.iterations == 0 {
            return Err(Errno::EINVAL);
        }
        let digest = hash.pbkdf2(key, &self.salt, self.iterations, self.digest.len())?;
        Ok(same_secret(&digest, &self.digest))
    }
}

impl Digest {
    /// `EPERM` if the key is another one.
    pub fn verify(&self, key: &[u8]) -> Result {
        let Some(digest) = &self.pbkdf2 else {
            log_debug!("Digest {} is of a type that is not known.", self.id);
            return Err(Errno::ENOTSUP);
        };
        if digest.is_of(key)? {
            Ok(())
        } else {
            Err(Errno::EPERM)
        }
    }
}

/// The key for the area of a slot
fn derive(kdf: &Kdf, passphrase: &[u8], size: usize) -> Result<Erased> {
    match kdf {
        Kdf::Pbkdf2 {
            hash,
            iterations,
            salt,
        } => {
            let hash = Hash::from_name(hash).ok_or(Errno::ENOTSUP)?;
            if *iterations == 0 {
                return Err(Errno::EINVAL);
            }
            hash.pbkdf2(passphrase, salt, *iterations, size)
        }
        Kdf::Argon2 {
            id,
            time,
            memory_kb,
            threads,
            salt,
        } => {
            // A header must not make us take all the memory there is.
            if *memory_kb > ARGON2_MAX_MEMORY_KB || *threads > ARGON2_MAX_THREADS {
                log_debug!("The costs of the key slot are higher than anybody would set them.");
                return Err(Errno::EINVAL);
            }
            let cost = Argon2Cost {
                iterations: *time,
                memory_kb: *memory_kb,
                threads: *threads,
            };
            argon2(*id, passphrase, salt, cost, size)
        }
        Kdf::Unknown(kind) => {
            log_debug!("The key derivation {kind} is not known.");
            Err(Errno::EINVAL)
        }
    }
}

/// The key in a slot, which is checked. `EPERM` if the passphrase is not the right one.
pub fn open(
    metadata: &Metadata,
    device: &Rc<Device>,
    slot: &Keyslot,
    passphrase: &[u8],
    locking: bool,
) -> Result<Erased> {
    try_open(metadata, device, slot, passphrase, locking).inspect_err(|e| {
        if !matches!(e, Errno::EPERM | Errno::ENOENT) {
            log_error!("Keyslot open failed.");
        }
    })
}

fn try_open(
    metadata: &Metadata,
    device: &Rc<Device>,
    slot: &Keyslot,
    passphrase: &[u8],
    locking: bool,
) -> Result<Erased> {
    let KeyslotKind::Luks2 {
        encryption,
        encryption_key_size,
        af_hash,
        kdf,
    } = &slot.kind
    else {
        return Err(Errno::ENOENT);
    };
    let area = slot.area.ok_or(Errno::ENOENT)?;
    let digest = metadata.digest_of_keyslot(slot.id).ok_or(Errno::EINVAL)?;
    let hash = Hash::from_name(af_hash).ok_or(Errno::ENOTSUP)?;
    let cipher = CipherSpec::parse(encryption).ok_or(Errno::EINVAL)?;
    if cipher.is_null() && !passphrase.is_empty() {
        // Somebody may have put it there to have us take any passphrase for right.
        log_debug!(
            "Key slot {} is not encrypted, which is no use with a passphrase.",
            slot.id
        );
        return Err(Errno::EPERM);
    }

    log_debug!("Trying to open LUKS2 keyslot {}.", slot.id);
    let area_key = derive(kdf, passphrase, *encryption_key_size as usize)?;
    let mut stripes = Erased::from(vec![0; af_size(slot.key_size) as usize]);
    {
        let _lock = locking.then(|| Lock::read(device)).transpose()?;
        Storage::open(
            device,
            area.offset,
            stripes.len() as u64,
            Encryption {
                cipher: &cipher,
                key: &area_key,
                sector_size: 512,
            },
        )?
        .read(&mut stripes, 0)?;
    }
    let size = slot.key_size as usize;
    let key = af::merge(
        hash,
        &stripes[..size * AF_STRIPES as usize],
        size,
        AF_STRIPES as usize,
    )?;
    digest.verify(&key)?;
    Ok(key)
}

/// A place for the area of a new slot, the first one that is large enough. `None` if there is none.
pub fn find_area(metadata: &Metadata, header_size: u64, key_size: u32) -> Option<Area> {
    let size = af_size(key_size).next_multiple_of(ALIGNMENT);
    let begin = 2 * header_size;
    let mut used: Vec<Area> = metadata.keyslots.iter().filter_map(|k| k.area).collect();
    used.sort_by_key(|a| a.offset);
    let mut offset = begin;
    for a in used {
        if a.offset.checked_sub(offset).is_some_and(|gap| gap >= size) {
            break;
        }
        offset = offset.max(a.end().next_multiple_of(ALIGNMENT));
    }
    let area = Area { offset, size };
    (area.end() <= begin + metadata.keyslots_size).then_some(area)
}

/// What a new slot will be like
pub struct NewSlot<'a> {
    pub area: Area,
    pub encryption: &'a CipherSpec,
    pub encryption_key_size: usize,
    pub pbkdf: &'a Pbkdf,
}

/// Derives a key from the passphrase, writes the area, and returns the parameters that have to go into the header. The caller has the lock.
pub fn store(device: &Rc<Device>, new: &NewSlot<'_>, passphrase: &[u8], key: &[u8]) -> Result<Kdf> {
    let costs = new.pbkdf.costs(new.encryption_key_size)?;
    let salt = crypto_random_bytes_allocate_iovec(SALT)?;
    let area_key = costs.derive(new.pbkdf, passphrase, &salt, new.encryption_key_size)?;
    let stripes = af::split(new.pbkdf.hash, key, AF_STRIPES as usize)?;
    // Sectors are written whole, and what is behind the stripes should not be what was in memory.
    let mut sectors = Erased::from(vec![0; stripes.len().next_multiple_of(512)]);
    sectors[..stripes.len()].copy_from_slice(&stripes);
    Storage::open(
        device,
        new.area.offset,
        sectors.len() as u64,
        Encryption {
            cipher: new.encryption,
            key: &area_key,
            sector_size: 512,
        },
    )?
    .write(&mut sectors, 0)?;
    Ok(match new.pbkdf.kind {
        PbkdfKind::Pbkdf2 => Kdf::Pbkdf2 {
            hash: new.pbkdf.hash_name.to_owned(),
            iterations: costs.iterations,
            salt,
        },
        kind => Kdf::Argon2 {
            id: kind == PbkdfKind::Argon2id,
            time: costs.iterations,
            memory_kb: costs.memory_kb,
            threads: costs.threads,
            salt,
        },
    })
}

/// Overwrites the area of a slot, so that nobody can open it any more, whatever passphrase he has. On a rotating disk several times. The
/// caller has the lock.
pub fn wipe(device: &Device, area: Area) -> Result {
    let passes = if device.is_rotational() { 4 } else { 1 };
    let size = usize::try_from(area.size).map_err(|_e| Errno::EINVAL)?;
    let mut noise = vec![0; size.min(1 << 20)];
    for _ in 0..passes {
        let mut done = 0;
        while done < area.size {
            let n = (area.size - done).min(noise.len() as u64) as usize;
            crypto_random_bytes(&mut noise[..n])?;
            device.write_at(&noise[..n], area.offset + done)?;
            done += n as u64;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/luks2_keyslot.rs"]
mod tests;
