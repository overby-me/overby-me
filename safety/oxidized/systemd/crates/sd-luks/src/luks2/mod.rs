//! LUKS2, written after "LUKS2 On-Disk Format Specification", version 1.1.4, and what libcryptsetup does when one watches it.

pub mod header;
pub mod keyslot;
pub mod metadata;

use std::ffi::{c_int, c_void};
use std::ptr::null_mut;
use std::rc::Rc;

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result, log_debug, log_error};
use serde_json::{Value, json};

use self::header::{HEADER_SIZES, Header};
use self::keyslot::NewSlot;
use self::metadata::{
    KEYSLOTS_MAX, Metadata, PRIORITY_NORMAL, PRIORITY_PREFER, Pbkdf2Digest, SegmentKind,
    TOKENS_MAX, digest_json, keyslot_json, set_member,
};
use crate::lock::Lock;
use crate::pbkdf::{PBKDF2_MIN_ITERATIONS, Pbkdf, PbkdfKind, pbkdf2_iterations};
use crate::plugin_api::PluginContext;
use crate::storage::{Encryption, Storage};
use crate::token;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::{Mapping, Tags, format_integrity};
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::hash::Hash;
use sd_crypt::integrity;
use sd_crypt::params::*;

/// Where the data begins unless somebody wants it somewhere else.
const DEFAULT_SIZE: u64 = 16 << 20;
const DEFAULT_METADATA_SIZE: u64 = 16 << 10;
const ALIGNMENT: u64 = 1 << 20;

/// How long the digest of a volume key may take, which is checked with every passphrase. The key is random, nobody can guess it.
const DIGEST_TIME_MS: u32 = 100;

/// The persistent flags, with their names in the header
const FLAGS: [(u32, &str); 7] = [
    (CRYPT_ACTIVATE_ALLOW_DISCARDS, "allow-discards"),
    (CRYPT_ACTIVATE_SAME_CPU_CRYPT, "same-cpu-crypt"),
    (
        CRYPT_ACTIVATE_SUBMIT_FROM_CRYPT_CPUS,
        "submit-from-crypt-cpus",
    ),
    (CRYPT_ACTIVATE_NO_JOURNAL, "no-journal"),
    (CRYPT_ACTIVATE_NO_READ_WORKQUEUE, "no-read-workqueue"),
    (CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE, "no-write-workqueue"),
    (CRYPT_ACTIVATE_HIGH_PRIORITY, "high_priority"),
];

/// A LUKS2 volume that is not active, or not known to be.
pub struct Luks2 {
    pub header: Header,
    device: Rc<Device>,
    pub locking: bool,
}

/// What a volume is made of.
pub struct NewVolume<'a> {
    pub cipher: CipherSpec,
    pub key: &'a [u8],
    pub uuid: &'a str,
    pub label: &'a str,
    pub subsystem: &'a str,
    /// 0 for what suits the device
    pub sector_size: u32,
    pub integrity: Option<&'a str>,
    pub pbkdf: Option<Pbkdf>,
    /// Bytes, 0 for the default
    pub metadata_size: u64,
    pub keyslots_size: u64,
    /// In sectors
    pub data_offset: Option<u64>,
}

/// Where the parts of a new volume go, in bytes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    metadata: u64,
    keyslots: u64,
    data: u64,
}

fn layout(new: &NewVolume<'_>, detached: bool) -> Result<Layout> {
    let metadata = match new.metadata_size {
        0 => DEFAULT_METADATA_SIZE,
        size => size,
    };
    if !HEADER_SIZES.contains(&metadata) || !new.keyslots_size.is_multiple_of(4096) {
        return Err(Errno::EINVAL);
    }
    let headers = 2 * metadata;
    let keyslots = |room: u64| match new.keyslots_size {
        0 => (room.saturating_sub(headers) & !4095).min(DEFAULT_SIZE),
        size => size,
    };
    let data = match new.data_offset {
        Some(sectors) => sectors.checked_mul(SECTOR_SIZE).ok_or(Errno::EINVAL)?,
        None if detached => 0,
        None => (headers + keyslots(DEFAULT_SIZE.max(headers + DEFAULT_SIZE / 2)))
            .max(DEFAULT_SIZE)
            .next_multiple_of(ALIGNMENT),
    };
    let keyslots = keyslots(if data == 0 { DEFAULT_SIZE } else { data });
    if data != 0 && headers + keyslots > data {
        log_error!("The header does not fit in front of the data.");
        return Err(Errno::EINVAL);
    }
    Ok(Layout {
        metadata,
        keyslots,
        data,
    })
}

impl Luks2 {
    /// `EINVAL` if there is no valid header.
    pub fn load(device: &Rc<Device>, locking: bool) -> Result<Self> {
        Ok(Self {
            header: Header::read(device, locking)?,
            device: Rc::clone(device),
            locking,
        })
    }

    fn metadata(&self) -> &Metadata {
        &self.header.metadata
    }

    /// Something that is not known has been done to the volume, or is being done. `ETXTBSY` if so.
    pub fn check_requirements(&self) -> Result {
        if self.metadata().requirements.is_empty() {
            return Ok(());
        }
        let reencrypted = |r: &String| r.contains("line-reencrypt");
        if self.metadata().requirements.iter().all(reencrypted) {
            log_error!("The volume is being reencrypted, nothing else can be done with it now.");
        } else {
            log_error!("Unmet LUKS2 requirements detected.");
        }
        log_debug!(
            "The requirements are {}.",
            self.metadata().requirements.join(", ")
        );
        Err(Errno::ETXTBSY)
    }

    /// The one segment that a volume has, as long as it is not being reencrypted.
    fn segment(&self) -> Result<(&metadata::Segment, &CipherSpec, u64, u32)> {
        let mut segments = self.metadata().active_segments();
        let segment = segments.next().ok_or(Errno::EINVAL)?;
        if segments.next().is_some() {
            return Err(Errno::ENOTSUP);
        }
        match &segment.kind {
            SegmentKind::Crypt {
                encryption,
                iv_tweak,
                sector_size,
                ..
            } => Ok((segment, encryption, *iv_tweak / SECTOR_SIZE, *sector_size)),
            _ => Err(Errno::ENOTSUP),
        }
    }

    pub fn cipher(&self) -> Option<&CipherSpec> {
        self.segment().ok().map(|s| s.1)
    }

    /// In sectors of 512 bytes
    pub fn data_offset(&self) -> u64 {
        self.metadata()
            .active_segments()
            .next()
            .map_or(0, |s| s.offset / SECTOR_SIZE)
    }

    pub fn sector_size(&self) -> Option<u32> {
        self.segment().ok().map(|s| s.3)
    }

    /// Of the volume key, which only the slots know.
    pub fn volume_key_size(&self) -> Option<usize> {
        let (segment, ..) = self.segment().ok()?;
        let digest = self.metadata().digest_of_segment(segment.id)?;
        let slot = digest.keyslots.first()?;
        Some(self.metadata().keyslot(*slot)?.key_size as usize)
    }

    pub fn mapping(&self, in_keyring: bool) -> Result<Mapping<'_>> {
        self.check_requirements()?;
        let (segment, cipher, iv_offset, sector_size) = self.segment()?;
        let digest = self.metadata().digest_of_segment(segment.id);
        let tags = match &segment.kind {
            SegmentKind::Crypt {
                integrity: Some(i), ..
            } => {
                if i.journal_encryption != "none" || i.journal_integrity != "none" {
                    return Err(Errno::ENOTSUP);
                }
                Some(Tags {
                    kind: i.kind.clone(),
                    key_size: i.key_size,
                })
            }
            _ => None,
        };
        Ok(Mapping {
            kind: "LUKS2",
            uuid: Some(&self.header.uuid),
            cipher,
            iv_offset,
            offset: segment.offset / SECTOR_SIZE,
            size: segment.size.map(|s| s / SECTOR_SIZE),
            sector_size,
            large_iv: false,
            tags,
            key_description: digest
                .filter(|_| in_keyring && !cipher.is_null())
                .map(|d| format!("cryptsetup:{}-d{}", self.header.uuid, d.id)),
        })
    }

    /// The name that the volume key has in the kernel's keyring.
    pub fn key_description(&self) -> Option<String> {
        self.mapping(true).ok()?.key_description
    }

    /// `EPERM` if it is another one.
    pub fn verify_volume_key(&self, key: &[u8]) -> Result {
        let (segment, ..) = self.segment()?;
        let digest = self.metadata().digest_of_segment(segment.id);
        digest.ok_or(Errno::EINVAL)?.verify(key)
    }

    /// The volume key in the slot that the passphrase is for: those with a high priority are tried first, and those that are to be
    /// ignored only if they are asked for. `EPERM` if it is not the right one for any, `ENOENT` if there is nothing to try. With
    /// `any_key` it can be a slot with a key for something else, if that is the one that is asked for.
    pub fn open(&self, keyslot: c_int, passphrase: &[u8], any_key: bool) -> Result<(u32, Erased)> {
        let open = |id: u32| {
            let slot = self.metadata().keyslot(id).ok_or(Errno::ENOENT)?;
            keyslot::open(
                self.metadata(),
                &self.device,
                slot,
                passphrase,
                self.locking,
            )
            .map(|key| (id, key))
        };
        if keyslot != CRYPT_ANY_SLOT {
            let id = u32::try_from(keyslot).map_err(|_e| Errno::ENOENT)?;
            if !any_key && !self.metadata().keyslot_is_bound(id) {
                return Err(Errno::ENOENT);
            }
            return open(id);
        }
        let mut result = Errno::ENOENT;
        for priority in [PRIORITY_PREFER, PRIORITY_NORMAL] {
            for slot in &self.metadata().keyslots {
                if slot.priority != priority || !self.metadata().keyslot_is_bound(slot.id) {
                    continue;
                }
                // One that cannot be used at all does not keep us from trying the others.
                match open(slot.id) {
                    Ok(opened) => return Ok(opened),
                    Err(Errno::EPERM) => result = Errno::EPERM,
                    Err(e) if result == Errno::ENOENT => result = e,
                    Err(_) => {}
                }
            }
        }
        Err(result)
    }

    /// [`Self::open()`] with the passphrases of tokens, all of them or those of one type, and only for the slots that they name. `ENOANO` if
    /// one wants a PIN, or another one, `EAGAIN` if one waits for its device, `EPERM` if a passphrase was wrong, and `ENOENT` if there was
    /// nothing to try.
    ///
    /// # Safety
    /// `usrptr` is what the plugin for this type expects, or NULL.
    pub unsafe fn open_by_token(
        &self,
        kind: Option<&str>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<(u32, Erased)> {
        let json = |id: u32| self.token_json(id.cast_signed()).ok();
        let tokens = &self.metadata().tokens;
        let texts = tokens
            .iter()
            .filter_map(|t| Some((t.id.cast_signed(), json(t.id)?)));
        let context = PluginContext::new(texts);
        // It is meant for one plugin, and any may be called without a type.
        let usrptr = if kind.is_some() { usrptr } else { null_mut() };
        let mut result = Errno::ENOENT;
        for priority in [PRIORITY_PREFER, PRIORITY_NORMAL] {
            for t in tokens {
                let slots = t.keyslots.iter().filter(|k| {
                    let slot = self.metadata().keyslot(**k);
                    slot.is_some_and(|s| s.priority == priority)
                        && self.metadata().keyslot_is_bound(**k)
                });
                let slots: Vec<u32> = slots.copied().collect();
                if slots.is_empty() || kind.is_some_and(|k| k != t.kind) {
                    continue;
                }
                let text = json(t.id).unwrap_or_default();
                // SAFETY: as the caller says.
                let opened = unsafe {
                    token::open(&context, t.id.cast_signed(), &t.kind, &text, pin, usrptr)
                };
                let passphrase = match opened {
                    Ok(p) => p,
                    // Not a token for this plugin, or not one for this system
                    Err(Errno::ENOENT | Errno::EPERM | Errno::EINVAL) => continue,
                    Err(e @ (Errno::EAGAIN | Errno::ENOANO)) => {
                        result = more_telling(result, e);
                        continue;
                    }
                    // Something is broken, which is no reason to go on asking somebody for other tokens.
                    Err(e) => return Err(e),
                };
                for slot in slots {
                    match self.open(slot.cast_signed(), &passphrase, false) {
                        Ok(opened) => return Ok(opened),
                        Err(e) => result = more_telling(result, e),
                    }
                }
            }
        }
        Err(result)
    }

    /// Changes the metadata on the disk: nobody else gets in between, and it only happens if they are still what we have.
    fn update(
        &mut self,
        f: impl FnOnce(&mut serde_json::Map<String, Value>) -> Option<()>,
    ) -> Result {
        let _lock = self
            .locking
            .then(|| Lock::write(&self.device))
            .transpose()?;
        self.header.is_current(&self.device)?;
        let mut next = self.header.clone();
        next.metadata.change(next.size, f)?;
        next.write(&self.device)?;
        self.header = next;
        Ok(())
    }

    /// Returns the slot. `EPERM` if the key is not that of the volume, `EINVAL` if the slot is in use or there is no room.
    pub fn add_keyslot(
        &mut self,
        keyslot: c_int,
        key: &[u8],
        passphrase: &[u8],
        pbkdf: &Pbkdf,
    ) -> Result<u32> {
        self.check_requirements()?;
        let id = if keyslot == CRYPT_ANY_SLOT {
            let free = (0..KEYSLOTS_MAX).find(|i| self.metadata().keyslot(*i).is_none());
            free.ok_or_else(|| {
                log_error!("All key slots full.");
                Errno::EINVAL
            })?
        } else {
            u32::try_from(keyslot)
                .ok()
                .filter(|k| *k < KEYSLOTS_MAX)
                .ok_or_else(|| {
                    log_error!(
                        "Key slot {keyslot} is invalid, please select between 0 and {}.",
                        KEYSLOTS_MAX - 1
                    );
                    Errno::EINVAL
                })?
        };
        if self.metadata().keyslot(id).is_some() {
            log_error!("Key slot {id} is full, please select another one.");
            return Err(Errno::EINVAL);
        }
        let (segment, cipher, ..) = self.segment()?;
        let digest = self
            .metadata()
            .digest_of_segment(segment.id)
            .ok_or(Errno::EINVAL)?;
        digest.verify(key).inspect_err(|e| {
            if *e == Errno::EPERM {
                log_error!("Volume key does not match the volume.");
            }
        })?;
        let digest = digest.id.to_string();
        let (encryption, encryption_key_size) = keyslot_encryption(cipher, key.len());
        let key_size = u32::try_from(key.len()).map_err(|_e| Errno::EINVAL)?;

        let _lock = self
            .locking
            .then(|| Lock::write(&self.device))
            .transpose()?;
        self.header.is_current(&self.device)?;
        let area = keyslot::find_area(self.metadata(), self.header.size, key_size);
        let area = area.ok_or_else(|| {
            log_error!("No space for new keyslot.");
            Errno::EINVAL
        })?;
        let new = NewSlot {
            area,
            encryption: &encryption,
            encryption_key_size,
            pbkdf,
        };
        let kdf = keyslot::store(&self.device, &new, passphrase, key)?;
        let mut next = self.header.clone();
        next.metadata.change(next.size, |m| {
            let slot = keyslot_json(
                key_size,
                area,
                &encryption.to_string(),
                encryption_key_size as u32,
                pbkdf.hash_name,
                &kdf,
            );
            let slots = m.get_mut("keyslots")?.as_object_mut()?;
            slots.insert(id.to_string(), slot);
            let digest = m.get_mut("digests")?.get_mut(&digest)?;
            set_member(digest.get_mut("keyslots")?, id, true)
        })?;
        next.write(&self.device)?;
        self.header = next;
        Ok(id)
    }

    /// Erases a slot, and only then forgets about it.
    pub fn destroy_keyslot(&mut self, keyslot: c_int) -> Result {
        let id = u32::try_from(keyslot)
            .ok()
            .filter(|k| *k < KEYSLOTS_MAX)
            .ok_or_else(|| {
                log_error!("There is no key slot {keyslot}.");
                Errno::EINVAL
            })?;
        self.check_requirements()?;
        let Some(slot) = self.metadata().keyslot(id) else {
            log_error!("Key slot {keyslot} is empty.");
            return Err(Errno::EINVAL);
        };
        let area = slot.area;
        let _lock = self
            .locking
            .then(|| Lock::write(&self.device))
            .transpose()?;
        self.header.is_current(&self.device)?;
        if let Some(area) = area {
            keyslot::wipe(&self.device, area)?;
        }
        let mut next = self.header.clone();
        next.metadata.change(next.size, |m| {
            m.get_mut("keyslots")?
                .as_object_mut()?
                .remove(&id.to_string());
            for kind in ["digests", "tokens"] {
                for o in m.get_mut(kind)?.as_object_mut()?.values_mut() {
                    set_member(o.get_mut("keyslots")?, id, false)?;
                }
            }
            Some(())
        })?;
        next.write(&self.device)?;
        self.header = next;
        Ok(())
    }

    /// One of the `CRYPT_SLOT_*`
    pub fn keyslot_status(&self, keyslot: c_int) -> c_int {
        let Some(id) = u32::try_from(keyslot).ok().filter(|k| *k < KEYSLOTS_MAX) else {
            return CRYPT_SLOT_INVALID;
        };
        if self.metadata().keyslot(id).is_none() {
            return CRYPT_SLOT_INACTIVE;
        }
        if !self.metadata().keyslot_is_bound(id) {
            return CRYPT_SLOT_UNBOUND;
        }
        let slots = self.metadata().keyslots.iter();
        if slots
            .filter(|k| self.metadata().keyslot_is_bound(k.id))
            .count()
            == 1
        {
            CRYPT_SLOT_ACTIVE_LAST
        } else {
            CRYPT_SLOT_ACTIVE
        }
    }

    /// The type of a token, if there is one with this number.
    pub fn token_type(&self, token: c_int) -> Option<&str> {
        let id = u32::try_from(token).ok()?;
        self.metadata().token(id).map(|t| t.kind.as_str())
    }

    /// `EINVAL` for a number that no token can have, `ENOENT` if there is none.
    pub fn token_json(&self, token: c_int) -> Result<String> {
        let id = u32::try_from(token).ok().filter(|t| *t < TOKENS_MAX);
        let id = id.ok_or(Errno::EINVAL)?;
        let json = self.metadata().json();
        let token = json.get("tokens").and_then(|t| t.get(id.to_string()));
        token.map(Value::to_string).ok_or(Errno::EINVAL)
    }

    /// Returns the number, a free one for [`CRYPT_ANY_TOKEN`]. Without a text the token is removed.
    pub fn set_token(&mut self, token: c_int, text: Option<&str>) -> Result<u32> {
        self.check_requirements()?;
        let json = text
            .map(|t| serde_json::from_str::<Value>(t).map_err(|_e| Errno::EINVAL))
            .transpose()?;
        let id = if token == CRYPT_ANY_TOKEN {
            // Without a text there is nothing to remove.
            json.as_ref().ok_or(Errno::EINVAL)?;
            (0..TOKENS_MAX)
                .find(|i| self.metadata().token(*i).is_none())
                .ok_or(Errno::EINVAL)?
        } else {
            u32::try_from(token)
                .ok()
                .filter(|t| *t < TOKENS_MAX)
                .ok_or(Errno::EINVAL)?
        };
        if let Some(kind) = json.as_ref().and_then(|j| j.get("type")?.as_str())
            && kind.starts_with("luks2-")
            && kind != "luks2-keyring"
        {
            log_debug!("Tokens of the type {kind} are reserved.");
            return Err(Errno::EINVAL);
        }
        self.update(|m| {
            let tokens = m.get_mut("tokens")?.as_object_mut()?;
            match json {
                Some(json) => {
                    tokens.insert(id.to_string(), json);
                }
                None => {
                    tokens.remove(&id.to_string());
                }
            }
            Some(())
        })?;
        Ok(id)
    }

    /// The `CRYPT_ACTIVATE_*` flags that are used whenever the volume is activated. Unknown ones are ignored.
    pub fn persistent_flags(&self) -> u32 {
        let names = &self.metadata().flags;
        FLAGS
            .iter()
            .filter(|(_, name)| names.iter().any(|n| n == name))
            .fold(0, |all, (flag, _)| all | flag)
    }

    pub fn set_persistent_flags(&mut self, flags: u32) -> Result {
        self.check_requirements()?;
        let known = FLAGS.iter().fold(0, |all, (flag, _)| all | flag);
        if flags & !known != 0 {
            return Err(Errno::EINVAL);
        }
        let names: Vec<Value> = FLAGS
            .iter()
            .filter(|(flag, _)| flags & flag != 0)
            .map(|(_, name)| Value::from(*name))
            .collect();
        self.update(|m| {
            let config = m.get_mut("config")?.as_object_mut()?;
            if names.is_empty() {
                config.shift_remove("flags");
            } else {
                config.insert("flags".to_owned(), Value::Array(names));
            }
            Some(())
        })
    }

    /// Writes a new header, without slots. The key is not in it, only a digest.
    pub fn format(
        device: &Rc<Device>,
        data: &Rc<Device>,
        new: &NewVolume<'_>,
        locking: bool,
    ) -> Result<Self> {
        let detached = !device.is_same(data);
        let place = layout(new, detached)?;
        let sector_size = sector_size(new, data, place.data)?;
        check_cipher(device, new, sector_size)?;

        let iterations = match new.pbkdf {
            Some(p) if p.kind == PbkdfKind::Pbkdf2 && !p.benchmark => p.iterations,
            _ => pbkdf2_iterations(Hash::Sha256, new.key.len(), DIGEST_TIME_MS)?,
        };
        let digest = Pbkdf2Digest::new(
            new.key,
            iterations.max(PBKDF2_MIN_ITERATIONS),
            Hash::Sha256,
            "sha256",
        )?;
        let mut digest = digest_json(&digest);
        set_member(&mut digest["segments"], 0, true).ok_or(Errno::EINVAL)?;
        let mut segment = json!({
            "type": "crypt",
            "offset": place.data.to_string(),
            "size": "dynamic",
            "iv_tweak": "0",
            "encryption": new.cipher.to_string(),
            "sector_size": sector_size,
        });
        if let Some(kind) = new.integrity {
            segment["integrity"] = json!({
                "type": kind,
                "journal_encryption": "none",
                "journal_integrity": "none",
            });
        }
        let metadata = json!({
            "keyslots": {},
            "tokens": {},
            "segments": { "0": segment },
            "digests": { "0": digest },
            "config": {
                "json_size": (place.metadata - 4096).to_string(),
                "keyslots_size": place.keyslots.to_string(),
            },
        });
        let metadata = Metadata::new(metadata, place.metadata)?;
        let header = Header::new(place.metadata, new.uuid, new.label, new.subsystem, metadata)?;
        let mut volume = Self {
            header,
            device: Rc::clone(device),
            locking,
        };

        wipe_for(device, &place)?;
        format_integrity(&volume.mapping(false)?, data, None)?;
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        volume.header.write(device)?;
        Ok(volume)
    }

    /// Puts the header of a file onto a device, with its slots, as `cryptsetup luksHeaderBackup` makes such a file. The slots come first: once
    /// there is a header, it can be used.
    pub fn restore(device: &Rc<Device>, backup: &Rc<Device>, locking: bool) -> Result<Self> {
        let header = Header::read(backup, locking).inspect_err(|_e| {
            log_error!("There is no LUKS2 header in the backup.");
        })?;
        let begin = 2 * header.size;
        let end = begin + header.metadata.keyslots_size;
        let data_offset = header.metadata.active_segments().map(|s| s.offset).min();
        let room = device.size()?;
        if backup.size()? < end || room < end || data_offset.is_some_and(|o| o != 0 && room < o) {
            log_error!("Device {} is too small.", device.path());
            return Err(Errno::EINVAL);
        }
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        let mut buffer = vec![0; 1 << 20];
        let mut offset = begin;
        while offset < end {
            let n = (end - offset).min(buffer.len() as u64) as usize;
            backup.read_at(&mut buffer[..n], offset)?;
            device.write_at(&buffer[..n], offset)?;
            offset += n as u64;
        }
        header.write_as_it_is(device)?;
        Ok(Self {
            header,
            device: Rc::clone(device),
            locking,
        })
    }

    /// Where the header is
    pub fn device(&self) -> &Rc<Device> {
        &self.device
    }
}

/// Which of two errors of tokens the caller has to know about: he can do something about a missing PIN, or plug in a device.
fn more_telling(a: Errno, b: Errno) -> Errno {
    let rank = |e| match e {
        Errno::ENOANO => 3,
        Errno::EAGAIN => 2,
        Errno::ENOENT => 0,
        _ => 1,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// Slots are encrypted like the volume, unless its cipher makes tags or is none at all.
fn keyslot_encryption(cipher: &CipherSpec, key_size: usize) -> (CipherSpec, usize) {
    let default = || (CipherSpec::new("aes", "xts-plain64"), 64);
    let random = cipher.mode.ends_with("random");
    if random || cipher.is_null() || cipher.name.starts_with("capi:") {
        return default();
    }
    // A key with one for the tags at its end is longer than any that a cipher takes.
    if key_size > 64 {
        default()
    } else {
        (cipher.clone(), key_size)
    }
}

fn sector_size(new: &NewVolume<'_>, data: &Device, offset: u64) -> Result<u32> {
    let size = if new.sector_size != 0 {
        new.sector_size
    } else if !data.is_block() {
        4096
    } else {
        let best = data.physical_block_size().clamp(512, 4096);
        let rest = data.size()?.saturating_sub(offset);
        if rest.is_multiple_of(best.into()) {
            best
        } else {
            512
        }
    };
    if !(512..=4096).contains(&size) || !size.is_power_of_two() {
        log_error!("Unsupported encryption sector size.");
        return Err(Errno::EINVAL);
    }
    Ok(size)
}

/// Whether the kernel has the cipher, by using it on nothing.
fn check_cipher(device: &Rc<Device>, new: &NewVolume<'_>, sector_size: u32) -> Result {
    if new.cipher.is_null() {
        return Ok(());
    }
    if let Some(integrity) = new.integrity {
        // Only the kernel can tell, and it does when the volume is activated.
        return integrity::key_size(integrity, None)
            .map(drop)
            .inspect_err(|_e| {
                log_error!("Tags of the kind {integrity} are not known here.");
            });
    }
    let encryption = Encryption {
        cipher: &new.cipher,
        key: new.key,
        sector_size,
    };
    Storage::open(device, 0, sector_size.into(), encryption)
        .map(drop)
        .map_err(|_e| {
            log_error!(
                "There is no cipher {} with a key of {} bits.",
                new.cipher,
                new.key.len() * 8
            );
            Errno::EINVAL
        })
}

/// What was there before goes away: an old header must not be found, nor old keys. The area for slots gets random data, so that one
/// cannot see which of them are in use.
fn wipe_for(device: &Device, place: &Layout) -> Result {
    let end = 2 * place.metadata + place.keyslots;
    if device.is_block() && device.size()? < end {
        log_error!("Device {} is too small.", device.path());
        return Err(Errno::EINVAL);
    }
    let r = device.zero(0, 2 * place.metadata).and_then(|()| {
        let mut noise = vec![0; 1 << 20];
        let mut offset = 2 * place.metadata;
        while offset < end {
            let n = (end - offset).min(noise.len() as u64) as usize;
            crypto_random_bytes(&mut noise[..n])?;
            device.write_at(&noise[..n], offset)?;
            offset += n as u64;
        }
        // What is between the slots and the data
        device.zero(end, place.data.saturating_sub(end))
    });
    r.inspect_err(|_e| {
        log_error!(
            "Could not overwrite what was at the beginning of {}.",
            device.path()
        )
    })
}
