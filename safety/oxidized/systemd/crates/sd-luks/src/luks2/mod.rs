//! LUKS2. From `lib/luks2/` and what `lib/setup.c` has for it.

mod format;
pub mod header;
pub mod keyslot;
pub mod metadata;
pub mod reencrypt;
mod tokens;
pub(crate) mod validate;

use std::os::fd::AsFd;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};

use self::header::{Header, Repair};
use self::keyslot::{Access, NewSlot, Opened, SlotCipher, verify_digest};
use self::metadata::{KEYSLOTS_MAX, Metadata, Requirements};
use crate::cipher;
use crate::device;
use crate::lock::Lock;
use crate::pbkdf::Pbkdf;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::{Mapping, Tags};
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::integrity;
use sd_crypt::params::*;

pub use format::NewVolume;

/// What slots are encrypted with if the cipher of the volume will not do
const SLOT_CIPHER: (&str, usize) = ("aes-xts-plain64", 64);

/// The header of a LUKS2 volume, and where it is.
pub struct Luks2 {
    pub header: Header,
    pub(super) device: Rc<Device>,
    pub locking: bool,
    /// Whether slots with a memory hard key derivation are opened one after the other
    pub serialize: bool,
}

impl Luks2 {
    /// `EINVAL` if there is no valid header.
    pub fn load(device: &Rc<Device>, locking: bool, repair: Repair) -> Result<Self> {
        Ok(Self {
            header: Header::read(device, locking, repair)?,
            device: Rc::clone(device),
            locking,
            serialize: false,
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.header.metadata
    }

    /// Where the header is
    pub fn device(&self) -> &Rc<Device> {
        &self.device
    }

    fn access(&self) -> Access {
        Access {
            locking: self.locking,
            serialize: self.serialize,
        }
    }

    /// `LUKS2_unmet_requirements()`: whether the volume can be used as if there were nothing special about it, except for what is known to
    /// the caller. `ETXTBSY` if nobody here knows what it is.
    pub fn check_requirements(&self, known: Requirements) -> Result {
        let all = self.metadata().requirements();
        if all.contains(Requirements::UNKNOWN) {
            log_error!("Unmet LUKS2 requirements detected.");
            return Err(Errno::ETXTBSY);
        }
        let unmet = all.without(known);
        for (which, what) in [
            (
                Requirements::OFFLINE_REENCRYPT,
                "marked for legacy reencryption",
            ),
            (
                Requirements::ONLINE_REENCRYPT,
                "marked for LUKS2 reencryption",
            ),
            (Requirements::OPAL, "using OPAL"),
            (Requirements::INLINE_HW_TAGS, "using inline HW tags"),
        ] {
            if unmet.contains(which) {
                log_error!("Operation incompatible with device {what}. Aborting.");
            }
        }
        if unmet.is_empty() {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    }

    /// Changes the metadata on the disk: nobody else gets in between, and it only happens if they are still what we have. If it does not
    /// work, everything here stays as it was.
    pub fn change(&mut self, f: impl FnOnce(&mut Metadata) -> Result) -> Result {
        self.change_header(|h| f(&mut h.metadata))
    }

    /// The same with the names that are not in the metadata
    pub fn change_header(&mut self, f: impl FnOnce(&mut Header) -> Result) -> Result {
        let mut next = self.header.clone();
        f(&mut next)?;
        let _lock = self.write_lock()?;
        self.write(next)
    }

    /// `LUKS2_device_write_lock()`
    pub(super) fn write_lock(&self) -> Result<Option<Lock>> {
        if !self.locking {
            return Ok(None);
        }
        let lock = Lock::write(&self.device)?;
        // During a reencryption the one who does it has a lock of its own.
        if !self
            .metadata()
            .requirements()
            .contains(Requirements::ONLINE_REENCRYPT)
        {
            self.header.check_sequence(&self.device)?;
        }
        Ok(Some(lock))
    }

    /// The caller has the lock.
    pub(super) fn write(&mut self, mut next: Header) -> Result {
        let r = next.write(&self.device, false);
        if r.is_ok() {
            self.header = next;
        } else {
            self.header.sequence = next.sequence;
            self.header.forget_disk();
        }
        r
    }

    // What the volume is

    /// `LUKS2_get_cipher()`: a part that is not encrypted has one that does nothing.
    pub fn cipher(&self) -> Option<&str> {
        let (_, segment) = self.metadata().default_segment()?;
        Some(segment.cipher().unwrap_or("null"))
    }

    pub fn cipher_spec(&self) -> Option<CipherSpec> {
        cipher::parse(self.cipher()?)
    }

    /// In sectors of 512 bytes
    pub fn data_offset(&self) -> u64 {
        self.metadata().data_offset() / SECTOR_SIZE
    }

    pub fn sector_size(&self) -> u32 {
        let segment = self.metadata().default_segment();
        segment.map_or(512, |(_, s)| s.sector_size())
    }

    /// Of the volume key, which only the slots know
    pub fn volume_key_size(&self) -> Option<usize> {
        let digest = self.metadata().default_digest()?;
        Some(self.metadata().key_size_of_digest(digest)? as usize)
    }

    /// The size of the tags that each sector has, 0 for most volumes
    pub fn tag_size(&self) -> u32 {
        let segment = self.metadata().default_segment();
        let integrity = segment
            .and_then(|(_, s)| s.integrity())
            .map(|(kind, _)| kind);
        let spec = self.cipher_spec();
        let (name, mode) = spec.as_ref().map_or(("", ""), |c| (&c.name, &c.mode));
        integrity::tag_size(integrity, name, mode)
    }

    /// How large it is if it does not have the size of the device, `LUKS2_segments_dynamic_size()`.
    pub fn has_fixed_size(&self) -> bool {
        self.metadata().segments().all(|(_, s)| s.size().is_some())
    }

    /// The name that a volume key has in the kernel's keyring
    pub fn key_description(&self, digest: u32) -> Result<String> {
        // libcryptsetup has room for one digit, and makes no digests with others.
        if digest > 9 {
            log_debug!("Invalid key description");
            return Err(Errno::EINVAL);
        }
        Ok(format!("cryptsetup:{}-d{digest}", self.header.uuid()))
    }

    /// Volumes whose sectors have tags need a journal that is not encrypted, `EINVAL` for others.
    pub fn check_journal(&self) -> Result {
        let segment = self.metadata().default_segment().ok_or(Errno::EINVAL)?.1;
        if self.tag_size() != 0 && !segment.journal_is_plain() {
            log_error!("Unsupported device integrity configuration.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// What `LUKS2_activate()` makes of the default segment. The names are those of [`Self::cipher_spec()`] and of the header.
    pub fn mapping<'a>(
        &self,
        cipher: &'a CipherSpec,
        uuid: &'a str,
        in_keyring: bool,
    ) -> Result<Mapping<'a>> {
        self.check_requirements(Requirements::OPAL | Requirements::INLINE_HW_TAGS)?;
        let (id, segment) = self.metadata().default_segment().ok_or(Errno::EINVAL)?;
        // libcryptsetup takes any other type for a volume that is not encrypted, but it only writes that during a reencryption. A disk
        // that does not come from whom one thinks must not be a volume all the same.
        if segment.kind() != "crypt" {
            log_error!(
                "Segments of the type {} are not supported here.",
                segment.kind()
            );
            return Err(Errno::ENOTSUP);
        }
        let inline = self
            .metadata()
            .requirements()
            .contains(Requirements::INLINE_HW_TAGS);
        if inline && self.tag_size() != 0 {
            log_error!("Volumes with tags in the metadata of the disk are not supported here.");
            return Err(Errno::ENOTSUP);
        }
        let tags = segment.integrity().map(|(kind, key_size)| Tags {
            kind: kind.to_owned(),
            key_size,
        });
        let (size, dynamic) = self.metadata().data_size();
        let digest = self.metadata().digest_of("segments", id);
        Ok(Mapping {
            kind: "LUKS2",
            uuid: Some(uuid),
            cipher,
            // Not `iv_tweak`, which libcryptsetup only uses during a reencryption. It is 0 for a volume with one segment.
            iv_offset: 0,
            offset: self.data_offset(),
            size: (!dynamic).then_some(size / SECTOR_SIZE),
            sector_size: segment.sector_size(),
            large_iv: false,
            tags,
            key_description: digest
                .filter(|_| in_keyring && !cipher.is_null())
                .map(|d| self.key_description(d))
                .transpose()?,
        })
    }

    /// `crypt_keyslot_get_encryption()`: slots are encrypted like the volume, unless that is not possible. The size is that of the volume key
    /// if somebody has it, which no slot may know yet.
    pub fn slot_cipher(&self, key_size: Option<usize>) -> SlotCipher {
        let own = self
            .cipher()
            .filter(|c| self.tag_size() == 0 && cipher::is_usable_for_slots(c));
        let (cipher, key_size) = own
            .and_then(|c| Some((c, self.volume_key_size().or(key_size)?)))
            .unwrap_or(SLOT_CIPHER);
        SlotCipher {
            cipher: cipher.to_owned(),
            key_size,
        }
    }

    // Keys

    /// `LUKS2_digest_verify_by_segment()`: whether it is the key for the volume. `EPERM` if it is another one. Returns the digest.
    pub fn verify_volume_key(&self, key: &[u8]) -> Result<u32> {
        let digest = self.metadata().default_digest().ok_or(Errno::ENOENT)?;
        verify_digest(self.metadata(), digest, key)?;
        Ok(digest)
    }

    /// The key in the slot that the passphrase is for, or in the one that is asked for. With `any_key` it can be one for something else than
    /// the volume.
    pub fn open(&self, slot: i32, passphrase: &[u8], any_key: bool) -> Result<Opened> {
        let slot = match slot {
            CRYPT_ANY_SLOT => None,
            slot => Some(u32::try_from(slot).map_err(|_e| Errno::ENOENT)?),
        };
        let segment = match self.metadata().default_segment() {
            _ if any_key => None,
            Some((id, _)) => Some(id),
            None => return Err(Errno::EINVAL),
        };
        let access = self.access();
        keyslot::open(
            self.metadata(),
            &self.device,
            slot,
            segment,
            passphrase,
            access,
        )
    }

    /// [`Self::open()`] for a segment that may be one of a reencryption
    pub fn open_for(&self, slot: i32, passphrase: &[u8], segment: u32) -> Result<Opened> {
        let slot = match slot {
            CRYPT_ANY_SLOT => None,
            slot => Some(u32::try_from(slot).map_err(|_e| Errno::ENOENT)?),
        };
        let (m, access) = (self.metadata(), self.access());
        keyslot::open(m, &self.device, slot, Some(segment), passphrase, access)
    }

    /// `keyslot_verify_or_find_empty()`
    fn free_slot(&self, slot: i32) -> Result<u32> {
        if slot == CRYPT_ANY_SLOT {
            return self.metadata().free_slot().ok_or_else(|| {
                log_error!("All key slots full.");
                Errno::EINVAL
            });
        }
        match self.metadata().slot_status(slot) {
            CRYPT_SLOT_INACTIVE => Ok(slot.cast_unsigned()),
            CRYPT_SLOT_INVALID => {
                log_error!(
                    "Key slot {slot} is invalid, please select between 0 and {}.",
                    KEYSLOTS_MAX - 1
                );
                Err(Errno::EINVAL)
            }
            _ => {
                log_error!("Key slot {slot} is full, please select another one.");
                Err(Errno::EINVAL)
            }
        }
    }

    /// The digest of a key that is not that of the volume, a new one if there is none.
    fn digest_of_other(&self, next: &mut Metadata, key: &[u8], pbkdf: &Pbkdf) -> Result<u32> {
        let ids: Vec<u32> = next.all("digests").map(|(id, _)| id).collect();
        let known = ids
            .into_iter()
            .find(|id| verify_digest(next, *id, key).is_ok());
        known.map_or_else(|| keyslot::create_digest(next, key, pbkdf), Ok)
    }

    /// `crypt_keyslot_add_by_volume_key()`. Returns the slot. `EPERM` if the key is not that of the volume, unless `any_key` says that it need
    /// not be.
    pub fn add_slot(
        &mut self,
        slot: i32,
        key: &[u8],
        any_key: bool,
        passphrase: &[u8],
        pbkdf: &mut Pbkdf,
        cipher: &SlotCipher,
    ) -> Result<u32> {
        self.check_requirements(Requirements::OPAL | Requirements::INLINE_HW_TAGS)?;
        let slot = self.free_slot(slot)?;
        let mut next = self.header.clone();
        let digest = if any_key {
            self.digest_of_other(&mut next.metadata, key, pbkdf)?
        } else {
            self.verify_volume_key(key).inspect_err(|_e| {
                log_error!("Volume key does not match the volume.");
            })?
        };
        let new = NewSlot {
            slot,
            digest,
            cipher,
        };
        let prepared = keyslot::prepare(&mut next.metadata, &new, key, pbkdf)?;
        let _lock = self.write_lock()?;
        prepared.store(&self.device, cipher, pbkdf, passphrase, key)?;
        self.write(next)?;
        Ok(slot)
    }

    /// `LUKS2_keyslot_wipe()`: erases a slot, and only then forgets about it.
    pub fn destroy_slot(&mut self, slot: i32) -> Result {
        if self.metadata().slot_status(slot) == CRYPT_SLOT_INVALID {
            log_error!("Key slot {slot} is invalid.");
            return Err(Errno::EINVAL);
        }
        let slot = slot.cast_unsigned();
        if self.metadata().get("keyslots", slot).is_none() {
            return Err(Errno::ENOENT);
        }
        let mut next = self.header.clone();
        next.metadata.remove_slot(slot)?;
        // libcryptsetup finds out only when the key is gone.
        next.check(&self.device)?;
        let _lock = self.write_lock()?;
        if let Some(area) = self.metadata().area(slot) {
            device::wipe_secret(&self.device, area.offset, area.size).inspect_err(|e| {
                if *e == Errno::EACCES {
                    log_error!(
                        "Cannot write to device {}, permission denied.",
                        self.device.path()
                    );
                } else {
                    log_error!("Cannot wipe device {}.", self.device.path());
                }
            })?;
        }
        self.write(next)
    }

    /// The `CRYPT_ACTIVATE_*` flags that are used whenever the volume is activated. Unknown ones are ignored.
    pub fn flags(&self) -> u32 {
        self.metadata().flags()
    }

    /// These and what somebody asks for, unless that is to do without these.
    pub fn flags_with(&self, flags: u32) -> u32 {
        const IGNORE_PERSISTENT: u32 = 1 << 14;
        if flags & IGNORE_PERSISTENT == 0 {
            flags | self.flags()
        } else {
            flags
        }
    }

    pub fn set_flags(&mut self, flags: u32) -> Result {
        self.check_requirements(Requirements::OPAL | Requirements::INLINE_HW_TAGS)?;
        self.change(|m| m.set_flags(flags))
    }

    /// `LUKS2_hdr_restore()`: puts the header of a file onto a device, with its slots, as `cryptsetup luksHeaderBackup` makes such a file. It
    /// must fit to what is there: other data would be overwritten, or read with the wrong offset.
    pub fn restore(device: &Rc<Device>, backup: &Rc<Device>, locking: bool) -> Result {
        let new = Header::read_only(backup, locking).inspect_err(|_e| {
            log_error!("Backup file does not contain valid LUKS header.");
        })?;
        let known = Requirements::ONLINE_REENCRYPT | Requirements::INLINE_HW_TAGS;
        let unmet = new.metadata.requirements().without(known);
        if !unmet.is_empty() {
            log_error!(
                "Forbidden LUKS2 requirements detected in backup {}.",
                backup.path()
            );
            return Err(Errno::ETXTBSY);
        }
        let size = new.metadata.size();
        let mut buffer = Erased::from(vec![0; usize::try_from(size).map_err(|_e| Errno::EFBIG)?]);
        backup.read_at(&mut buffer, 0).inspect_err(|_e| {
            log_error!("Cannot read header backup file {}.", backup.path());
        })?;

        if let Ok(old) = Header::read(device, locking, Repair::Safe) {
            log_debug!(
                "Device {} already contains LUKS2 header, checking requirements.",
                device.path()
            );
            let old = &old.metadata;
            if !old.requirements().contains(Requirements::OFFLINE_REENCRYPT) {
                if old.data_offset() != new.metadata.data_offset() {
                    log_error!("Data offset differ on device and backup, restore failed.");
                    return Err(Errno::EINVAL);
                }
                if old.size() != size {
                    log_error!(
                        "Binary header with keyslot areas size differ on device and backup, restore failed."
                    );
                    return Err(Errno::EINVAL);
                }
            }
        }
        log_debug!(
            "Storing backup of header ({size} bytes) to device {}.",
            device.path()
        );
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        let fd = device.open(OFlag::O_RDWR);
        let r = fd.and_then(|fd| {
            device::write_at(fd.as_fd(), &buffer, 0)?;
            nix::unistd::fsync(&fd)
        });
        r.map_err(|e| {
            log_error!("Cannot write to device {}.", device.path());
            if matches!(e, Errno::EACCES | Errno::EROFS) {
                Errno::EINVAL
            } else {
                Errno::EIO
            }
        })
    }
}
