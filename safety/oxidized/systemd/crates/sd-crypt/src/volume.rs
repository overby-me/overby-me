//! [`CryptDevice`]: a volume, active or not, of whatever type.

use std::cell::RefCell;
use std::ffi::{CStr, c_int};
use std::rc::Rc;

use sd_basic::id128::sd_id128_from_string;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

use crate::device::{Device, SECTOR_SIZE};
use crate::dm::{DM_DIR, Dm, Info, Remove, TableFlags, Target, check_name, node};
use crate::hash::Hash;
use crate::integrity::{Below, Integrity, Superblock};
use crate::keyring::ThreadKey;
use crate::params::*;
use crate::table::{IntegrityTable, VerityTable};
use crate::verity::{Fec, Verity, block_size_is_valid};

/// The path of a device that a table has as `7:0`. It may have no node.
fn path_of_number(number: &str) -> Result<String> {
    let devnum = sd_basic::devnum_util::parse_devnum(number)?;
    sd_basic::devnum_util::device_path_make_canonical(libc::S_IFBLK, devnum)
        .or_else(|_e| sd_basic::devnum_util::device_path_make_major_minor(libc::S_IFBLK, devnum))
}

enum Volume {
    None,
    Verity {
        verity: Verity,
        root_hash: Option<Vec<u8>>,
        /// Whether the kernel has a signature. Only known of active volumes.
        signed: bool,
    },
    Integrity {
        integrity: Integrity,
        superblock: Superblock,
    },
}

struct State {
    /// Where the header is, or the hashes. `None` if it is not known, which happens to active volumes.
    metadata: Option<Rc<Device>>,
    /// Where the data is, if that is somewhere else.
    data: Option<Rc<Device>>,
    volume: Volume,
}

/// `struct crypt_device`. All methods log what went wrong like libcryptsetup does.
pub struct CryptDevice {
    state: RefCell<State>,
}

fn dm() -> Result<Dm> {
    Dm::open().map_err(|e| {
        if e == Errno::EACCES || e == Errno::EPERM {
            log_error!("Only root can use the device mapper.");
        } else {
            log_error!("There is no device mapper. The kernel has it in the module dm_mod.");
        }
        log_debug_errno!(e, "Failed to open {DM_DIR}/control");
        Errno::ENOTSUP
    })
}

/// What the kernel knows a volume by, besides its name. The type is in it, so that one can tell later what it is.
fn dm_uuid(kind: &str, uuid: Option<&str>, name: &str) -> String {
    let id = match uuid {
        Some(uuid) => format!("{}-", uuid.replace('-', "")),
        None => String::new(),
    };
    let mut s = format!("CRYPT-{kind}-{id}{name}");
    if s.len() > 128 {
        log_error!("DM-UUID for device {name} was truncated.");
    }
    let mut end = s.len().min(128);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

/// Makes a device, unless there is one with this name.
fn create_device(
    dm: &Dm,
    name: &str,
    uuid: &str,
    targets: &[Target],
    below: &Device,
    flags: TableFlags,
) -> Result {
    let read_ahead = below.read_ahead();
    dm.create(name, uuid, targets, flags)?;
    if let Some(read_ahead) = read_ahead
        && let Ok(device) = Device::new(&node(name))
    {
        device.at_least_read_ahead(read_ahead);
    }
    Ok(())
}

fn check_free(dm: &Dm, name: &str) -> Result {
    if let Err(e) = check_name(name) {
        if !name.contains('/') {
            log_error!("Cannot use device {name}, name is invalid or still in use.");
        }
        return Err(e);
    }
    if dm.status(name)?.is_some() {
        log_error!("Device {name} already exists.");
        return Err(Errno::EEXIST);
    }
    Ok(())
}

/// How much of the name a table still has: `V` that all is well, `C` that a block did not have its hash.
fn verity_is_intact(info: &Info) -> bool {
    info.targets
        .first()
        .and_then(Target::text)
        .is_none_or(|t| t.starts_with('V'))
}

impl State {
    fn metadata(&self) -> Result<&Rc<Device>> {
        self.metadata.as_ref().ok_or(Errno::EINVAL)
    }

    fn data(&self) -> Result<&Rc<Device>> {
        self.data.as_ref().map_or_else(|| self.metadata(), Ok)
    }
}

impl CryptDevice {
    fn new(metadata: Option<Rc<Device>>, data: Option<Rc<Device>>, volume: Volume) -> Self {
        Self {
            state: RefCell::new(State {
                metadata,
                data,
                volume,
            }),
        }
    }

    /// `crypt_init()`: a block device or a regular file with a header.
    pub fn init(device: &str) -> Result<Self> {
        Ok(Self::new(Some(Device::new(device)?), None, Volume::None))
    }

    /// `crypt_init_data_device()`: the header is somewhere else.
    pub fn init_data_device(header: &str, data_device: &str) -> Result<Self> {
        let cd = Self::init(header)?;
        cd.state.borrow_mut().data = Some(Device::new(data_device)?);
        Ok(cd)
    }

    /// For a header that is somewhere else.
    pub fn set_data_device(&self, device: &str) -> Result {
        log_debug!("Setting ciphertext data device to {device}.");
        let mut state = self.state.borrow_mut();
        if !matches!(state.volume, Volume::Verity { .. }) {
            log_error!("This operation is not supported for this device type.");
            return Err(Errno::EINVAL);
        }
        state.data = Some(Device::new(device)?);
        Ok(())
    }

    /// `crypt_init_by_name()`: an active volume.
    pub fn init_by_name(name: &str) -> Result<Self> {
        log_debug!("Allocating crypt device context by device {name}.");
        let dm = dm()?;
        let Some(info) = dm.table(name)? else {
            log_error!("Device {name} is not active.");
            return Err(Errno::ENODEV);
        };
        let target = info.targets.first().ok_or(Errno::ENODEV)?;
        let device = |number: &str| path_of_number(number).and_then(|p| Device::new(&p));
        if let Some(t) = VerityTable::parse(target) {
            let (data, hashes) = (device(&t.data_device)?, device(&t.hash_device)?);
            let fec = match &t.fec {
                None => None,
                Some(f) => Some(Fec {
                    device: device(&f.device)?,
                    area_offset: f.start * u64::from(t.data_block_size),
                    roots: f.roots,
                }),
            };
            let verity = Verity {
                hash_name: t.algorithm,
                hash_type: t.hash_type,
                data_block_size: t.data_block_size,
                hash_block_size: t.hash_block_size,
                data_blocks: t.data_blocks,
                salt: t.salt,
                uuid: None,
                hash_area_offset: t.hash_start * u64::from(t.hash_block_size),
                has_superblock: false,
                fec,
            };
            let volume = Volume::Verity {
                verity,
                root_hash: Some(t.root_hash),
                signed: t.signature.is_some(),
            };
            return Ok(Self::new(Some(hashes), Some(data), volume));
        }
        if let Some(t) = IntegrityTable::parse(target) {
            let device = device(&t.device)?;
            let volume = Volume::Integrity {
                superblock: Superblock::read(&device, t.offset)?,
                integrity: Integrity {
                    algorithm: t.internal_hash.map(|h| h.name),
                    tag_size: t.tag_size,
                    sector_size: t.sector_size,
                    journal_watermark: t.journal_watermark,
                    journal_commit_time: t.journal_commit_time,
                },
            };
            return Ok(Self::new(Some(device), None, volume));
        }
        Err(Errno::ENOTSUP)
    }

    /// `crypt_load()`: reads the header, which has to have this type. `None` is C's `CRYPT_LUKS`, either version of LUKS.
    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        let _ = requested_type.into();
        Err(Errno::EINVAL)
    }

    /// `crypt_get_type()`, one of the `CRYPT_*` strings.
    pub fn header_type(&self) -> Option<&'static CStr> {
        match self.state.borrow().volume {
            Volume::None => None,
            Volume::Verity { .. } => Some(CRYPT_VERITY),
            Volume::Integrity { .. } => Some(CRYPT_INTEGRITY),
        }
    }

    pub fn uuid(&self) -> Option<String> {
        match &self.state.borrow().volume {
            Volume::Verity { verity, .. } => verity.uuid.clone(),
            _ => None,
        }
    }

    pub fn device_name(&self) -> Option<String> {
        let state = self.state.borrow();
        let device = state.data.as_ref().or(state.metadata.as_ref())?;
        Some(device.path().to_owned())
    }

    /// `EINVAL` if there is none.
    pub fn volume_key_size(&self) -> Result<usize> {
        match &self.state.borrow().volume {
            Volume::Verity { verity, .. } => verity.hash().map(Hash::size).ok_or(Errno::EINVAL),
            _ => Err(Errno::EINVAL),
        }
    }

    /// The volume key, and the slot that the passphrase is for. `EPERM` if it is for none (or not for `keyslot`, unless
    /// that is [`CRYPT_ANY_SLOT`]). The key of a verity volume is its root hash, for which no passphrase is needed.
    pub fn volume_key_get(&self, _keyslot: c_int, _passphrase: &[u8]) -> Result<(c_int, Erased)> {
        match &self.state.borrow().volume {
            Volume::Verity { root_hash, .. } => root_hash
                .clone()
                .map(|h| (0, Erased::from(h)))
                .ok_or_else(|| {
                    log_error!("Cannot retrieve root hash for verity device.");
                    Errno::EINVAL
                }),
            _ => Err(Errno::EINVAL),
        }
    }

    /// `crypt_status()`: whether there is a volume with this name.
    pub fn is_active(&self, name: &str) -> bool {
        dm().and_then(|dm| dm.status(name))
            .is_ok_and(|i| i.is_some())
    }

    /// Without a name the key is only checked. An empty key is none: that of a TCRYPT volume is known already.
    pub fn activate_by_volume_key(
        &self,
        name: Option<&str>,
        volume_key: &[u8],
        flags: u32,
    ) -> Result {
        let state = self.state.borrow();
        match &state.volume {
            Volume::None => Err(Errno::EINVAL),
            Volume::Verity { .. } => state.activate_verity(name, volume_key, None, flags),
            Volume::Integrity { .. } => state.activate_integrity(name, volume_key, flags),
        }
    }

    /// The signature is checked by the kernel.
    pub fn activate_by_signed_key(
        &self,
        name: &str,
        volume_key: &[u8],
        signature: &[u8],
        flags: u32,
    ) -> Result {
        let state = self.state.borrow();
        if !matches!(state.volume, Volume::Verity { .. }) {
            return Err(Errno::EINVAL);
        }
        state.activate_verity(Some(name), volume_key, Some(signature), flags)
    }

    pub fn deactivate(&self, name: &str) -> Result {
        self.deactivate_by_name(name, 0)
    }

    pub fn deactivate_by_name(&self, name: &str, flags: u32) -> Result {
        crypt_deactivate_by_name(name, flags)
    }

    /// `crypt_format()` for `CRYPT_VERITY`: calculates the hashes of the data device with SHA-256.
    pub fn format_verity(
        &self,
        uuid: &str,
        data_device: &str,
        data_block_size: u32,
        hash_block_size: u32,
        salt: &[u8],
    ) -> Result {
        let mut state = self.state.borrow_mut();
        let data = Device::new(data_device)?;
        let verity = Verity {
            hash_name: "sha256".to_owned(),
            hash_type: 1,
            data_block_size,
            hash_block_size,
            data_blocks: data.size()? / u64::from(data_block_size.max(1)),
            salt: salt.to_vec(),
            uuid: Some(uuid.to_owned()),
            hash_area_offset: 0,
            has_superblock: true,
            fec: None,
        };
        check_verity_layout(&verity)?;
        check_verity(&verity, &data)?;
        let hashes = Rc::clone(state.metadata()?);
        if hashes.is_same(&data) {
            log_error!("Data area overlaps with hash area.");
            return Err(Errno::EINVAL);
        }
        let root_hash = verity.create_hashes(&data, &hashes)?;
        verity.write_superblock(&hashes)?;
        state.data = Some(data);
        state.volume = Volume::Verity {
            verity,
            root_hash: Some(root_hash),
            signed: false,
        };
        Ok(())
    }

    /// `crypt_load()` for `CRYPT_VERITY`, if there is a header, or `crypt_format()` without writing one.
    pub fn load_verity(
        &self,
        p: &VerityParams<'_>,
        without_header: Option<&VerityWithoutHeader<'_>>,
    ) -> Result {
        let mut state = self.state.borrow_mut();
        let mut verity = match without_header {
            None => {
                let v = Verity::read_superblock(state.metadata()?, p.hash_area_offset)?;
                state.metadata()?.set_loop_block_size(v.hash_block_size);
                state.data()?.set_loop_block_size(v.data_block_size);
                v
            }
            Some(w) => {
                let data = Device::new(w.data_device)?;
                let blocks = data.size()? / u64::from(w.data_block_size.max(1));
                let uuid = w.uuid.filter(|u| sd_id128_from_string(u).is_ok());
                let verity = Verity {
                    hash_name: w.hash_name.unwrap_or("(null)").to_owned(),
                    hash_type: w.hash_type,
                    data_block_size: w.data_block_size,
                    hash_block_size: w.hash_block_size,
                    data_blocks: if w.data_size == 0 {
                        blocks
                    } else {
                        w.data_size
                    },
                    salt: match w.salt {
                        Some(salt) => salt.to_vec(),
                        None => crypto_random_bytes_allocate_iovec(w.salt_size as usize)?,
                    },
                    uuid: uuid.map(str::to_owned),
                    hash_area_offset: p.hash_area_offset,
                    has_superblock: false,
                    fec: None,
                };
                check_verity_layout(&verity)?;
                state.data = Some(Rc::clone(&data));
                check_verity(&verity, &data)?;
                verity
            }
        };
        if let Some(path) = p.fec_device {
            verity.fec = Some(Fec {
                device: Device::new(path)?,
                area_offset: p.fec_area_offset,
                roots: p.fec_roots,
            });
        }
        state.volume = Volume::Verity {
            verity,
            root_hash: None,
            signed: false,
        };
        Ok(())
    }

    /// Whether the kernel was given a signature for this verity volume.
    pub fn verity_has_signature(&self) -> Result<bool> {
        match &self.state.borrow().volume {
            Volume::Verity { signed, .. } => Ok(*signed),
            _ => Err(Errno::EINVAL),
        }
    }

    /// `crypt_load()` for `CRYPT_INTEGRITY`. The watermark is in percent, and `integrity` is the name that the kernel has for
    /// the algorithm.
    pub fn load_integrity(
        &self,
        journal_watermark: u32,
        journal_commit_time: u32,
        integrity: &str,
    ) -> Result {
        let mut state = self.state.borrow_mut();
        let superblock = Superblock::read(state.metadata()?, 0)?;
        state.volume = Volume::Integrity {
            integrity: Integrity {
                algorithm: Some(integrity.to_owned()),
                tag_size: superblock.tag_size.into(),
                sector_size: superblock.sector_size,
                journal_watermark,
                journal_commit_time,
            },
            superblock,
        };
        Ok(())
    }
}

fn check_verity_layout(v: &Verity) -> Result {
    if v.hash_type > 1 {
        log_error!("Unsupported VERITY hash type {}.", v.hash_type);
        return Err(Errno::EINVAL);
    }
    if !block_size_is_valid(v.data_block_size) || !block_size_is_valid(v.hash_block_size) {
        log_error!("Unsupported VERITY block size.");
        return Err(Errno::EINVAL);
    }
    if !v.hash_area_offset.is_multiple_of(SECTOR_SIZE) {
        log_error!("Unsupported VERITY hash offset.");
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn check_verity(v: &Verity, data: &Device) -> Result {
    if v.hash().is_none() {
        log_error!("Hash algorithm {} not supported.", v.hash_name);
        return Err(Errno::EINVAL);
    }
    if v.data_blocks == 0 {
        log_error!("Device {} is too small.", data.path());
        return Err(Errno::EINVAL);
    }
    Ok(())
}

impl State {
    fn activate_verity(
        &self,
        name: Option<&str>,
        key: &[u8],
        signature: Option<&[u8]>,
        flags: u32,
    ) -> Result {
        let (metadata, data) = (Rc::clone(self.metadata()?), self.data.clone());
        let Volume::Verity { verity, .. } = &self.volume else {
            return Err(Errno::EINVAL);
        };
        if key.is_empty() {
            return Err(Errno::ENOENT);
        }
        let Some(name) = name else {
            return Ok(());
        };
        let data = data.unwrap_or_else(|| Rc::clone(&metadata));
        let dm = dm()?;
        check_free(&dm, name)?;

        let signature = signature
            .map(|s| {
                let id = verity.uuid.as_ref().map(|u| format!("{u}-"));
                let description = format!("cryptsetup:{}{name}", id.unwrap_or_default());
                ThreadKey::new(&description, s)
                    .map(|key| (description, key))
                    .map_err(|e| {
                        log_error!("Failed to load key in kernel keyring.");
                        log_debug_errno!(e, "Failed to add the signature");
                        Errno::EINVAL
                    })
            })
            .transpose()?;

        let size = u64::from(verity.data_block_size) / SECTOR_SIZE;
        let size = size
            .checked_mul(verity.data_blocks)
            .ok_or(Errno::EOVERFLOW)?;
        metadata.make_block()?;
        metadata.usable(false, 0, None)?;
        data.make_block()?;
        data.usable(true, 0, Some(size))?;
        if let Some(fec) = &verity.fec {
            fec.device.make_block()?;
            fec.device.usable(false, 0, None)?;
        }

        let description = signature.as_ref().map(|(d, _)| d.clone());
        let target = verity
            .table(&data, &metadata, key, description, flags)?
            .target(size);
        let table_flags = TableFlags {
            readonly: true,
            private: flags & CRYPT_ACTIVATE_PRIVATE != 0,
        };
        let uuid = dm_uuid("VERITY", verity.uuid.as_deref(), name);
        create_device(&dm, name, &uuid, &[target], &data, table_flags).map_err(|e| {
            if dm.target_version("verity").is_some() {
                return e;
            }
            log_error!("Kernel does not support dm-verity mapping.");
            Errno::ENOTSUP
        })?;
        if let Ok(Some(info)) = dm.status(name)
            && !verity_is_intact(&info)
        {
            log_error!("Verity device detected corruption after activation.");
        }
        Ok(())
    }

    fn activate_integrity(&self, name: Option<&str>, key: &[u8], flags: u32) -> Result {
        let Volume::Integrity {
            integrity,
            superblock,
        } = &self.volume
        else {
            return Err(Errno::EINVAL);
        };
        let Some(name) = name else {
            return Ok(());
        };
        let data = self.data()?;
        let dm = dm()?;
        check_free(&dm, name)?;
        data.set_loop_block_size(integrity.sector_size);
        data.make_block()?;
        let usable = data.usable(true, 0, None)?;
        let below = Below {
            device: data,
            offset: 0,
        };
        let table = integrity.table(&below, key, Some(superblock), flags)?;
        let table_flags = TableFlags {
            readonly: usable.readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
            private: flags & CRYPT_ACTIVATE_PRIVATE != 0,
        };
        let target = table.target(superblock.data_sectors);
        let uuid = dm_uuid("INTEGRITY", None, name);
        create_device(&dm, name, &uuid, &[target], data, table_flags).map_err(|e| {
            if dm.target_version("integrity").is_none() {
                log_error!("Kernel does not support dm-integrity mapping.");
                return Errno::ENOTSUP;
            }
            e
        })
    }
}

/// `crypt_deactivate_by_name()` without a context.
pub fn crypt_deactivate_by_name(name: &str, flags: u32) -> Result {
    log_debug!("Deactivating volume {name}.");
    let dm = dm()?;
    let Some(info) = dm.table(name)? else {
        log_error!("Device {name} is not active.");
        return Err(Errno::ENODEV);
    };
    let how = Remove {
        deferred: flags & CRYPT_DEACTIVATE_DEFERRED != 0,
        force: flags & CRYPT_DEACTIVATE_FORCE != 0,
    };
    drop(info);
    dm.remove(name, how).inspect_err(|e| {
        if *e == Errno::EBUSY {
            log_error!("Device {name} is still in use.");
        }
    })
}

#[cfg(test)]
#[path = "tests/volume.rs"]
mod tests;
