//! Key slots of the type `luks2`: a key, split into stripes and encrypted with what a passphrase is derived into. From
//! `lib/luks2/luks2_keyslot.c` and `luks2_keyslot_luks2.c`, and the digests of `luks2_digest_pbkdf2.c`.

use std::rc::Rc;

use sd_basic::hexdecoct::{base64mem, unbase64mem};
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_debug, log_error};
use serde_json::{Value, json};

use super::metadata::{AF_STRIPES, Area, KEYSLOTS_MAX, Metadata, af_size};
use crate::af;
use crate::argon::{Argon2Cost, argon2};
use crate::cipher::parse;
use crate::json::{self, Object};
use crate::lock::Lock;
use crate::pbkdf::{
    ARGON2_MAX_MEMORY_KB, Costs, PBKDF2_MIN_ITERATIONS, Pbkdf, PbkdfKind, pbkdf2_iterations,
};
use crate::storage::{Encryption, Storage};
use sd_crypt::device::Device;
use sd_crypt::hash::{Hash, same_secret};

const SALT: usize = 32;
/// What the areas of slots are aligned to
const ALIGNMENT: u64 = 4096;
/// Of a digest in a header that was converted from LUKS1
const DIGEST_MIN: usize = 20;
/// No cipher takes a longer key, and the key of a volume with tags has another one behind it.
pub const KEY_MAX: usize = 1024;
/// How long the digest of a volume key may take. It is checked with every passphrase.
const DIGEST_TIME_MS: u32 = 125;
/// From how much memory on slots are opened one after the other, if that is wanted
const SERIALIZE_FROM_KB: u32 = 32 * 1024;

/// What a slot is encrypted with
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotCipher {
    pub cipher: String,
    pub key_size: usize,
}

fn field<T>(r: json::Checked<T>) -> Result<T> {
    r.map_err(|e| {
        log_debug!("The key slot is not valid: {e}.");
        Errno::EINVAL
    })
}

fn salt(o: &Object) -> Result<Vec<u8>> {
    let salt = unbase64mem(field(json::string(o, "salt"))?)?;
    if salt.len() == SALT {
        Ok(salt)
    } else {
        Err(Errno::EINVAL)
    }
}

fn hash(name: &str) -> Result<Hash> {
    Hash::from_name(name).ok_or_else(|| {
        log_error!("Hash algorithm {name} is not available.");
        Errno::EINVAL
    })
}

// Digests

/// `LUKS2_digest_verify_by_digest()`: `EPERM` if the key is another one.
pub fn verify_digest(m: &Metadata, digest: u32, key: &[u8]) -> Result {
    verify_any_size(m, digest, key)?;
    // A longer key could have the same digest: PBKDF2 hashes keys that are longer than a block.
    match m.key_size_of_digest(digest) {
        Some(size) if size as usize != key.len() => Err(Errno::EPERM),
        _ => Ok(()),
    }
}

/// `PBKDF2_digest_verify()`
pub fn verify_any_size(m: &Metadata, digest: u32, key: &[u8]) -> Result {
    let d = m.get("digests", digest).ok_or(Errno::EINVAL)?;
    if json::string(d, "type") != Ok("pbkdf2") {
        log_debug!("Digest {digest} is of a type that is not known.");
        return Err(Errno::EINVAL);
    }
    let hash = hash(field(json::string(d, "hash"))?)?;
    let iterations = field(json::integer_u32(d, "iterations"))?;
    let salt = salt(d)?;
    let expected = unbase64mem(field(json::string(d, "digest"))?)?;
    if iterations == 0 || expected.len() != DIGEST_MIN && expected.len() != hash.size() {
        return Err(Errno::EINVAL);
    }
    let found = hash.pbkdf2(key, &salt, iterations, expected.len())?;
    if !same_secret(&found, &expected) {
        log_debug!("The key is not that of digest {digest}.");
        return Err(Errno::EPERM);
    }
    Ok(())
}

/// `LUKS2_digest_create()`: returns the number of the new digest, which is for nothing yet.
pub fn create_digest(m: &mut Metadata, key: &[u8], pbkdf: &Pbkdf) -> Result<u32> {
    let id = m.free_digest().ok_or(Errno::EINVAL)?;
    let iterations = if pbkdf.benchmark {
        pbkdf2_iterations(pbkdf.hash, key.len(), DIGEST_TIME_MS)?
    } else {
        PBKDF2_MIN_ITERATIONS
    };
    let salt = crypto_random_bytes_allocate_iovec(SALT)?;
    let digest = pbkdf
        .hash
        .pbkdf2(key, &salt, iterations, pbkdf.hash.size())?;
    let digest = json!({
        "type": "pbkdf2",
        "keyslots": [],
        "segments": [],
        "hash": pbkdf.hash_name,
        "iterations": iterations,
        "salt": base64mem(&salt),
        "digest": base64mem(&digest),
    });
    m.insert("digests", id, digest)?;
    Ok(id)
}

// Opening

/// The key for the area of a slot
fn derive(kdf: &Object, passphrase: &[u8], size: usize, serialize: bool) -> Result<Erased> {
    let salt = salt(kdf)?;
    let kind = field(json::string(kdf, "type"))?;
    let kind = PbkdfKind::from_name(kind).ok_or_else(|| {
        log_debug!("The key derivation {kind} is not known.");
        Errno::EINVAL
    })?;
    if kind == PbkdfKind::Pbkdf2 {
        let hash = hash(field(json::string(kdf, "hash"))?)?;
        let iterations = field(json::integer_u32(kdf, "iterations"))?;
        if iterations == 0 {
            return Err(Errno::EINVAL);
        }
        return hash.pbkdf2(passphrase, &salt, iterations, size);
    }
    let cost = Argon2Cost {
        iterations: field(json::integer_u32(kdf, "time"))?,
        memory_kb: field(json::integer_u32(kdf, "memory"))?,
        threads: field(json::integer_u32(kdf, "cpus"))?,
    };
    // A header must not make us take all the memory there is.
    if cost.memory_kb > ARGON2_MAX_MEMORY_KB || cost.threads > 256 {
        log_debug!("The costs of the key slot are higher than anybody would set them.");
        return Err(Errno::ENOMEM);
    }
    let _lock = if serialize && cost.memory_kb > SERIALIZE_FROM_KB {
        log_debug!("Taking global memory-hard access serialization lock.");
        Some(
            Lock::named("LN_memory-hard-access", true, true).map_err(|_e| {
                log_error!("Failed to acquire global memory-hard access serialization lock.");
                Errno::EINVAL
            })?,
        )
    } else {
        None
    };
    argon2(kind == PbkdfKind::Argon2id, passphrase, &salt, cost, size)
}

/// How slots are opened
#[derive(Clone, Copy, Debug, Default)]
pub struct Access {
    /// The usual locks
    pub locking: bool,
    /// Only one slot with a memory hard key derivation at a time, on the whole system
    pub serialize: bool,
}

/// The key in a slot of the type `luks2`, which is not checked yet: `luks2_keyslot_get_key()`.
fn read_key(
    device: &Rc<Device>,
    slot: u32,
    k: &Object,
    passphrase: &[u8],
    access: Access,
) -> Result<Erased> {
    let area = field(json::object(k, "area"))?;
    let cipher = field(json::string(area, "encryption"))?;
    let offset = field(json::string_u64(area, "offset"))?;
    let key_size = field(json::integer_u32(k, "key_size"))?;
    let area_key_size = field(json::integer_u32(area, "key_size"))? as usize;
    let af_hash = field(json::object(k, "af").and_then(|af| json::string(af, "hash")))?;
    let spec = parse(cipher).ok_or(Errno::EINVAL)?;
    if spec.is_null() && !passphrase.is_empty() {
        // Somebody may have put it there to have us take any passphrase for right.
        log_debug!("Key slot {slot} is not encrypted, which is no use with a passphrase.");
        return Err(Errno::EPERM);
    }
    if key_size == 0 || key_size as usize > KEY_MAX || area_key_size > KEY_MAX {
        return Err(Errno::EINVAL);
    }

    log_debug!("Trying to open LUKS2 keyslot {slot}.");
    let kdf = field(json::object(k, "kdf"))?;
    let area_key = derive(kdf, passphrase, area_key_size, access.serialize)?;
    let mut stripes = Erased::from(vec![0; af_size(key_size) as usize]);
    {
        let _lock = access.locking.then(|| Lock::read(device)).transpose()?;
        let encryption = Encryption {
            cipher: &spec,
            key: &area_key,
            sector_size: 512,
        };
        let storage = Storage::open(device, offset, stripes.len() as u64, encryption);
        let storage = storage.inspect_err(|_e| {
            log_error!("Cannot use {cipher} cipher for keyslot encryption.");
        })?;
        storage.read(&mut stripes, 0).map_err(|_e| {
            log_error!("IO error while decrypting keyslot.");
            Errno::EIO
        })?;
    }
    let size = key_size as usize;
    let used = size * AF_STRIPES as usize;
    af::merge(hash(af_hash)?, &stripes[..used], size, AF_STRIPES as usize)
}

/// `LUKS2_open_and_verify()`: the key and its digest. `EPERM` if the passphrase is not the right one, `ENOENT` if the slot has no key for the
/// segment.
fn open_slot(
    m: &Metadata,
    device: &Rc<Device>,
    slot: u32,
    segment: Option<u32>,
    passphrase: &[u8],
    access: Access,
) -> Result<(u32, Erased)> {
    let k = m.get("keyslots", slot).ok_or(Errno::ENOENT)?;
    if json::string(k, "type") != Ok("luks2") {
        return Err(Errno::ENOENT);
    }
    if segment.is_some_and(|s| !m.slot_is_for(slot, Some(s))) {
        log_debug!(
            "Keyslot {slot} unusable for segment {}.",
            segment.unwrap_or_default()
        );
        return Err(Errno::ENOENT);
    }
    let key = read_key(device, slot, k, passphrase, access)?;
    let digest = m.digest_of("keyslots", slot).ok_or(Errno::ENOENT)?;
    verify_digest(m, digest, &key)?;
    Ok((digest, key))
}

/// A key that was found, where, and which digest it has
pub struct Opened {
    pub slot: u32,
    pub digest: u32,
    pub key: Erased,
}

/// `LUKS2_keyslot_open()`: the key for a segment, or any with `None`. Without a slot all are tried, those with a high priority first, and
/// those that are to be ignored not at all.
pub fn open(
    m: &Metadata,
    device: &Rc<Device>,
    slot: Option<u32>,
    segment: Option<u32>,
    passphrase: &[u8],
    access: Access,
) -> Result<Opened> {
    let try_one = |slot| {
        let (digest, key) = open_slot(m, device, slot, segment, passphrase, access)?;
        Ok(Opened { slot, digest, key })
    };
    let try_all = || {
        let mut result = Errno::ENOENT;
        for priority in [
            super::metadata::PRIORITY_PREFER,
            super::metadata::PRIORITY_NORMAL,
        ] {
            for (slot, _) in m.all("keyslots") {
                if m.priority(slot) != Some(priority) {
                    continue;
                }
                match try_one(slot) {
                    Err(Errno::EPERM) => result = Errno::EPERM,
                    Err(Errno::ENOENT) => {}
                    r => return r,
                }
            }
        }
        Err(result)
    };
    slot.map_or_else(try_all, try_one).inspect_err(|e| match e {
        Errno::EPERM | Errno::ENOENT => {}
        Errno::ENOMEM => log_error!("Not enough available memory to open a keyslot."),
        _ => log_error!("Keyslot open failed."),
    })
}

// Storing

/// `LUKS2_find_area_gap()`: a place for the area of a new slot, the first one that is large enough.
pub fn find_area(m: &Metadata, key_size: u32) -> Option<Area> {
    let size = af_size(key_size).next_multiple_of(ALIGNMENT);
    let mut used: Vec<Area> = (0..KEYSLOTS_MAX).filter_map(|k| m.area(k)).collect();
    used.sort_by_key(|a| a.offset);
    let mut offset = 2 * m.metadata_size();
    for a in used {
        if a.offset.checked_sub(offset).is_some_and(|gap| gap >= size) {
            break;
        }
        // libcryptsetup only makes aligned areas, and takes for granted that they all are.
        offset = offset.max(a.end().next_multiple_of(ALIGNMENT));
    }
    let area = Area { offset, size };
    (area.end() <= m.size()).then_some(area)
}

/// A slot that is not there yet
pub struct NewSlot<'a> {
    pub slot: u32,
    pub digest: u32,
    pub cipher: &'a SlotCipher,
}

/// What was decided about a new slot, and is in the metadata already
pub struct Prepared {
    area: Area,
    costs: Costs,
    salt: Vec<u8>,
}

/// `luks2_keyslot_alloc()`: describes a new slot in the metadata. This may measure how fast we are, so it should happen without a lock.
pub fn prepare(
    m: &mut Metadata,
    new: &NewSlot<'_>,
    key: &[u8],
    pbkdf: &mut Pbkdf,
) -> Result<Prepared> {
    if m.get("keyslots", new.slot).is_some() || key.is_empty() || key.len() > KEY_MAX {
        log_debug!("Cannot modify already active keyslot {}.", new.slot);
        return Err(Errno::EINVAL);
    }
    let area = find_area(m, key.len() as u32).ok_or_else(|| {
        log_error!("No space for new keyslot.");
        Errno::EINVAL
    })?;
    let costs = pbkdf.costs(new.cipher.key_size)?;
    let salt = crypto_random_bytes_allocate_iovec(SALT)?;
    let mut kdf = if pbkdf.kind == PbkdfKind::Pbkdf2 {
        json!({
            "type": "pbkdf2",
            "hash": pbkdf.hash_name,
            "iterations": costs.iterations,
        })
    } else {
        json!({
            "type": pbkdf.kind.name(),
            "time": costs.iterations,
            "memory": costs.memory_kb,
            "cpus": costs.threads,
        })
    };
    kdf["salt"] = Value::from(base64mem(&salt));
    let slot = json!({
        "type": "luks2",
        "key_size": key.len(),
        "af": {
            "type": "luks1",
            "stripes": AF_STRIPES,
            "hash": pbkdf.hash_name,
        },
        "area": {
            "type": "raw",
            "offset": area.offset.to_string(),
            "size": area.size.to_string(),
            "encryption": new.cipher.cipher,
            "key_size": new.cipher.key_size,
        },
        "kdf": kdf,
    });
    m.insert("keyslots", new.slot, slot)?;
    m.assign(new.digest, "keyslots", new.slot, true)?;
    // Before anything is written
    if !m.fits() {
        log_debug!("Not enough space in header json area for new keyslot.");
        return Err(Errno::ENOSPC);
    }
    super::validate::validate(m, m.metadata_size()).map_err(|e| {
        log_debug!("The LUKS2 metadata would not be valid: {e}.");
        Errno::EINVAL
    })?;
    Ok(Prepared { area, costs, salt })
}

impl Prepared {
    /// `luks2_keyslot_set_key()`: writes the area. The caller has the lock, and writes the header afterwards. Until then nobody knows about the
    /// slot, and nothing was touched that anybody knows about.
    pub fn store(
        &self,
        device: &Rc<Device>,
        cipher: &SlotCipher,
        pbkdf: &Pbkdf,
        passphrase: &[u8],
        key: &[u8],
    ) -> Result {
        let spec = parse(&cipher.cipher).ok_or(Errno::EINVAL)?;
        let area_key = self
            .costs
            .derive(pbkdf, passphrase, &self.salt, cipher.key_size)?;
        let stripes = af::split(pbkdf.hash, key, AF_STRIPES as usize)?;
        // Sectors are written whole.
        let mut sectors = Erased::from(vec![0; stripes.len().next_multiple_of(512)]);
        sectors[..stripes.len()].copy_from_slice(&stripes);
        log_debug!("Updating keyslot area [{:#06x}].", self.area.offset);
        let encryption = Encryption {
            cipher: &spec,
            key: &area_key,
            sector_size: 512,
        };
        let storage = Storage::open(device, self.area.offset, sectors.len() as u64, encryption);
        let storage = storage.inspect_err(|_e| {
            log_error!(
                "Cannot use {} cipher for keyslot encryption.",
                cipher.cipher
            );
        })?;
        storage.write(&mut sectors, 0).map_err(|_e| {
            log_error!("IO error while encrypting keyslot.");
            Errno::EIO
        })
    }
}

#[cfg(test)]
#[path = "../tests/luks2_keyslot.rs"]
mod tests;
