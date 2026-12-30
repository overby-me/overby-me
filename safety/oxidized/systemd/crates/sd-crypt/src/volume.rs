//! [`CryptDevice`]: a volume, active or not, of whatever type.

use std::cell::RefCell;
use std::ffi::{CStr, c_int};
use std::rc::Rc;

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

use crate::bitlk::Bitlk;
use crate::cipher::CipherSpec;
use crate::crypt::{self, Mapping, check_free, create_device, dm, dm_uuid};
use crate::device::{Device, SECTOR_SIZE};
use crate::dm::{Dm, Info, Remove, TableFlags, Target, node};
use crate::hash::Hash;
use crate::integrity::{Below, Integrity, Superblock};
use crate::keyring::{ThreadKey, ThreadKeyring};
use crate::params::*;
use crate::table::{self, CryptKey, CryptTable, IntegrityTable, VerityTable, bad_table};
use crate::tcrypt::Tcrypt;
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
        /// `None` for an active volume whose device is not there
        superblock: Option<Superblock>,
    },
    Bitlk(Box<Bitlk>),
    Tcrypt(Box<Tcrypt>),
    /// Active, but there is no header that would tell more than the table does.
    Unknown {
        cipher: Option<CipherSpec>,
        key_size: usize,
    },
}

struct State {
    /// Where the header is, or the hashes. `None` if it is not known, which happens to active volumes.
    metadata: Option<Rc<Device>>,
    /// Where the data is, if that is somewhere else.
    data: Option<Rc<Device>>,
    volume: Volume,
    /// Whether tables refer to the key instead of having it in them
    key_in_keyring: bool,
    /// Our keys for the kernel. They are gone when the context is.
    keyring: Option<ThreadKeyring>,
    /// The UUID that an active volume has for the device mapper
    active_uuid: Option<String>,
}

/// `struct crypt_device`. All methods log what went wrong like libcryptsetup does.
pub struct CryptDevice {
    state: RefCell<State>,
}

/// The status is `V` if all is well, and `C` once a block did not have its hash.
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

    /// `None` if it is one that has no name outside of the kernel.
    fn cipher(&self) -> Option<&CipherSpec> {
        self.any_cipher().filter(|c| c.has_name())
    }

    fn any_cipher(&self) -> Option<&CipherSpec> {
        match &self.volume {
            Volume::Bitlk(b) => Some(&b.cipher),
            Volume::Unknown { cipher, .. } => cipher.as_ref(),
            _ => None,
        }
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
                key_in_keyring: true,
                keyring: None,
                active_uuid: None,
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
        if !matches!(
            state.volume,
            Volume::Verity { .. } | Volume::Integrity { .. }
        ) {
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
        // In the namespace of a service there may be no nodes for what is below. The table says enough without them.
        crypt::report_missing(name, target);
        let device = |number: &str| {
            let path = path_of_number(number).ok()?;
            crypt::has_node(number).then(|| Device::new(&path).ok())?
        };
        if let Some(t) = VerityTable::parse(target) {
            let (data, hashes) = (device(&t.data_device), device(&t.hash_device));
            let fec = t.fec.as_ref().and_then(|f| {
                Some(Fec {
                    device: device(&f.device)?,
                    area_offset: f.start * u64::from(t.data_block_size),
                    roots: f.roots,
                })
            });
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
            return Ok(Self::new(hashes, data, volume));
        }
        if let Some(t) = IntegrityTable::parse(target) {
            let data = device(&t.device);
            let metadata = match &t.meta_device {
                Some(m) => device(m),
                None => data.clone(),
            };
            let superblock = metadata.as_ref();
            let superblock = superblock.map(|m| Superblock::read(m, t.offset));
            let volume = Volume::Integrity {
                superblock: superblock.transpose()?,
                integrity: Integrity {
                    algorithm: t.internal_hash.map(|h| h.name),
                    tag_size: t.tag_size,
                    sector_size: t.sector_size,
                    journal_watermark: t.journal_watermark,
                    journal_commit_time: t.journal_commit_time,
                },
            };
            return Ok(Self::new(metadata, data, volume));
        }
        let is_single = info.targets.len() == 1;
        let table = match table::linear_device(target) {
            // Encryption that is not finished, or that has been undone
            Some(d) => return Ok(Self::unknown(device(d), None, 0, info.uuid)),
            None => bad_table(CryptTable::parse(target))?,
        };
        let below = device(&table.device);
        if info.uuid.starts_with("CRYPT-BITLK-")
            && let Some(below) = &below
            && let Ok(volume) = Bitlk::load(below)
        {
            let volume = Volume::Bitlk(Box::new(volume));
            let device = Some(Rc::clone(below));
            return Ok(Self::new(device.clone(), device, volume));
        }
        if info.uuid.starts_with("CRYPT-TCRYPT-") {
            return Self::active_tcrypt(&dm, name, &table);
        }
        // Parts of a volume can have different ones.
        let cipher = CipherSpec::parse(&table.cipher).filter(|_| is_single);
        let key_size = if is_single { table.key.size() } else { 0 };
        Ok(Self::unknown(below, cipher, key_size, info.uuid))
    }

    fn unknown(
        below: Option<Rc<Device>>,
        cipher: Option<CipherSpec>,
        key_size: usize,
        uuid: String,
    ) -> Self {
        let mut cd = Self::new(None, below, Volume::Unknown { cipher, key_size });
        cd.state.get_mut().active_uuid = Some(uuid);
        cd
    }

    /// Its ciphers are those of all its tables, one on top of the other.
    fn active_tcrypt(dm: &Dm, name: &str, table: &CryptTable) -> Result<Self> {
        let mut tables = vec![table.clone()];
        for below in crypt::chain_names(dm, name)? {
            let info = dm.table(&below)?.ok_or(Errno::ENODEV)?;
            let target = info.targets.first().ok_or(Errno::ENODEV)?;
            tables.push(bad_table(CryptTable::parse(target))?);
        }
        let last = tables.last().ok_or(Errno::ENODEV)?;
        let device = if crypt::has_node(&last.device) {
            Some(Device::new(&path_of_number(&last.device)?)?)
        } else {
            None
        };
        let split = tables
            .iter()
            .map(|t| t.cipher.split_once('-').ok_or(Errno::EINVAL));
        let split = split.collect::<Result<Vec<_>>>()?;
        let ciphers: Vec<&str> = split.iter().map(|s| s.0).collect();
        let size = tables.iter().map(|t| t.key.size()).sum();
        let volume = Tcrypt::active(&ciphers, split[0].1, size, last.offset, device.as_ref());
        let volume = volume.ok_or(Errno::EINVAL)?;
        Ok(Self::new(None, device, Volume::Tcrypt(Box::new(volume))))
    }

    /// `crypt_load()` without parameters: reads the header, which has to have this type.
    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        let requested = requested_type.into();
        if requested == Some(CRYPT_VERITY) {
            let params = VerityParams {
                fec_device: None,
                hash_area_offset: 0,
                fec_area_offset: 0,
                fec_roots: 0,
            };
            return self.load_verity(&params, None);
        }
        if requested != Some(CRYPT_BITLK) {
            return Err(Errno::EINVAL);
        }
        let mut state = self.state.borrow_mut();
        let volume = Bitlk::load(state.metadata()?)?;
        state.volume = Volume::Bitlk(Box::new(volume));
        Ok(())
    }

    /// `crypt_load()` for `CRYPT_TCRYPT`: finds the volume key if the passphrase is right, `EPERM` if it is not.
    pub fn load_tcrypt(&self, p: &TcryptParams<'_>) -> Result {
        let mut state = self.state.borrow_mut();
        let volume = Tcrypt::load(state.metadata()?, p)?;
        state.volume = Volume::Tcrypt(Box::new(volume));
        Ok(())
    }

    /// `crypt_get_type()`, one of the `CRYPT_*` strings.
    pub fn header_type(&self) -> Option<&'static CStr> {
        match &self.state.borrow().volume {
            Volume::None | Volume::Unknown { .. } => None,
            Volume::Bitlk(_) => Some(CRYPT_BITLK),
            Volume::Tcrypt(t) => Some(t.kind()),
            Volume::Verity { .. } => Some(CRYPT_VERITY),
            Volume::Integrity { .. } => Some(CRYPT_INTEGRITY),
        }
    }

    pub fn uuid(&self) -> Option<String> {
        match &self.state.borrow().volume {
            Volume::Verity { verity, .. } => verity.uuid.clone(),
            Volume::Bitlk(b) => Some(b.guid.clone()),
            _ => None,
        }
    }

    /// Without the mode, `aes`, or several with `-` between them
    pub fn cipher(&self) -> Option<String> {
        let state = self.state.borrow();
        match &state.volume {
            Volume::Tcrypt(t) => Some(t.chain.name()),
            _ => state.cipher().map(|c| c.name.clone()),
        }
    }

    /// `xts-plain64`
    pub fn cipher_mode(&self) -> Option<String> {
        let state = self.state.borrow();
        match &state.volume {
            Volume::Tcrypt(t) => Some(t.chain.mode().to_owned()),
            _ => state.cipher().map(|c| c.mode.clone()),
        }
    }

    /// Where the data begins, in units of 512 bytes.
    pub fn data_offset(&self) -> u64 {
        match &self.state.borrow().volume {
            Volume::Tcrypt(t) => t.data_offset(),
            Volume::Bitlk(b) => b.data_offset(),
            _ => 0,
        }
    }

    pub fn device_name(&self) -> Option<String> {
        let state = self.state.borrow();
        let device = state.data.as_ref().or(state.metadata.as_ref())?;
        Some(device.path().to_owned())
    }

    /// `EINVAL` if there is none.
    pub fn volume_key_size(&self) -> Result<usize> {
        let state = self.state.borrow();
        let size = match &state.volume {
            Volume::Verity { verity, .. } => verity.hash().map(Hash::size),
            Volume::Bitlk(b) => Some(b.key_size),
            Volume::Tcrypt(t) => Some(t.chain.key_size),
            Volume::Unknown { key_size, .. } => Some(*key_size).filter(|s| *s > 0),
            _ => None,
        };
        size.ok_or(Errno::EINVAL)
    }

    /// The volume key, and the slot that the passphrase is for. None of these volumes has slots: it is 0, whatever
    /// is asked for. The key of a verity volume is its root hash, for which no passphrase is needed.
    pub fn volume_key_get(&self, _keyslot: c_int, passphrase: &[u8]) -> Result<(c_int, Erased)> {
        let state = self.state.borrow();
        match &state.volume {
            Volume::Verity { root_hash, .. } => root_hash
                .clone()
                .map(|h| (0, Erased::from(h)))
                .ok_or_else(|| {
                    log_error!("Cannot retrieve root hash for verity device.");
                    Errno::EINVAL
                }),
            Volume::Bitlk(b) => {
                let key = b.volume_key(passphrase).inspect_err(|_e| {
                    log_error!("Cannot retrieve volume key for BITLK device.");
                })?;
                Ok((0, key))
            }
            Volume::Tcrypt(t) => Ok((0, t.volume_key()?)),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Without a name the key is only checked. Returns the slot, see [`Self::volume_key_get()`].
    pub fn activate_by_passphrase(
        &self,
        name: Option<&str>,
        _keyslot: c_int,
        passphrase: &[u8],
        flags: u32,
    ) -> Result<c_int> {
        if let Some(name) = name {
            check_free(&dm()?, name)?;
        }
        let state = self.state.borrow();
        let Volume::Bitlk(b) = &state.volume else {
            return Err(Errno::EINVAL);
        };
        let key = b.volume_key(passphrase)?;
        state.activate_bitlk(name, &key, flags)?;
        Ok(0)
    }

    /// Whether the volume key goes through the kernel's keyring, which containers have no access to.
    pub fn volume_key_keyring(&self, enable: bool) -> Result {
        self.state.borrow_mut().key_in_keyring = enable;
        Ok(())
    }

    /// `crypt_wipe()` of a whole device with zeros, which initializes its integrity tags.
    pub fn wipe_zero(&self, dev_path: &str, _wipe_block_size: usize) -> Result {
        if !std::path::Path::new(dev_path).exists() {
            log_debug!("There is no {dev_path} to wipe.");
            return Err(Errno::EINVAL);
        }
        let device = Device::new(dev_path)?;
        device.zero(0, device.size()?)
    }

    /// `crypt_resize()` of an active device to so many sectors, or to what the device below has if that is 0.
    pub fn resize(&self, name: &str, new_size: u64) -> Result {
        let state = self.state.borrow();
        if let Volume::Tcrypt(_) | Volume::Bitlk(_) = state.volume {
            log_error!("This operation is not supported for this device type.");
            return Err(Errno::ENOTSUP);
        }
        let data = Rc::clone(state.data()?);
        let size = (new_size != 0).then_some(new_size);
        crypt::resize(name, size, &data, state.keyring.is_some())
    }

    /// Where the header is. This and what follows is for crates that know more types of volumes.
    pub fn metadata_device(&self) -> Result<Rc<Device>> {
        self.state.borrow().metadata().cloned()
    }

    pub fn data_device(&self) -> Result<Rc<Device>> {
        self.state.borrow().data().cloned()
    }

    pub fn set_devices(&self, metadata: Option<Rc<Device>>, data: Option<Rc<Device>>) {
        let mut state = self.state.borrow_mut();
        state.metadata = metadata.or_else(|| state.metadata.take());
        state.data = data.or_else(|| state.data.take());
    }

    pub fn key_in_keyring(&self) -> bool {
        self.state.borrow().key_in_keyring
    }

    /// The UUID that the volume of [`Self::init_by_name()`] has for the device mapper.
    pub fn active_uuid(&self) -> Option<String> {
        self.state.borrow().active_uuid.clone()
    }

    /// Sets up a volume of dm-crypt. The key has been checked.
    pub fn activate_mapping(
        &self,
        name: &str,
        mapping: &Mapping<'_>,
        key: &[u8],
        flags: u32,
    ) -> Result {
        let mut state = self.state.borrow_mut();
        let data = Rc::clone(state.data()?);
        crypt::activate(name, mapping, &data, key, flags, &mut state.keyring)
    }

    /// Gives the kernel the key of a volume without setting it up.
    pub fn load_key(&self, uuid: Option<&str>, description: Option<&str>, key: &[u8]) -> Result {
        let mut state = self.state.borrow_mut();
        crypt::table_key(&mut state.keyring, uuid, description, key).map(drop)
    }

    /// The key of a volume is not in the keyring any more when nobody needs it: one that is not active, or that is suspended.
    pub fn forget_key(&self, description: &str) {
        let Some(ring) = &self.state.borrow().keyring else {
            return;
        };
        if let Err(e) = ring.forget("logon", description) {
            log_debug_errno!(e, "There is no key {description} to forget");
        }
    }

    /// Goes on after [`crypt::suspend()`].
    pub fn resume(
        &self,
        name: &str,
        uuid: Option<&str>,
        description: Option<&str>,
        key: &[u8],
    ) -> Result {
        let mut state = self.state.borrow_mut();
        crypt::resume(name, uuid, description, key, &mut state.keyring)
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
            Volume::None | Volume::Unknown { .. } => Err(Errno::EINVAL),
            // There is nothing that a key could be compared with.
            Volume::Bitlk(_) if name.is_none() => Err(Errno::EINVAL),
            Volume::Bitlk(_) => state.activate_bitlk(name, volume_key, flags),
            Volume::Tcrypt(_) => state.activate_tcrypt(name, flags),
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
        // One that has no UUID was not made by us or by libcryptsetup.
        if let Volume::Tcrypt(_) = self.state.borrow().volume
            && dm()?.status(name)?.is_some_and(|i| i.uuid.is_empty())
        {
            return Err(Errno::EINVAL);
        }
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
                    // libcryptsetup has no use for the one in the parameters either.
                    uuid: None,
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
            superblock: Some(superblock),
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

    /// Several pieces of dm-crypt, and zeros where BitLocker has its metadata
    fn activate_bitlk(&self, name: Option<&str>, key: &[u8], flags: u32) -> Result {
        let Volume::Bitlk(volume) = &self.volume else {
            return Err(Errno::EINVAL);
        };
        let Some(name) = name else {
            return Ok(());
        };
        if key.is_empty() {
            return Err(Errno::ENOENT);
        }
        let dm = dm()?;
        check_free(&dm, name)?;
        volume.check_activation()?;
        let data = self.data()?;
        data.make_block()?;
        let usable = data.usable(true, 0, None)?;
        let number = data.number()?;
        let targets = volume
            .segments(usable.size)?
            .into_iter()
            .map(|s| match s.from {
                None => Target::new(s.start, s.size, "zero", Erased::from(Vec::new())),
                Some(from) => CryptTable {
                    cipher: volume.cipher.to_string(),
                    key: CryptKey::Inline(Erased::from(key.to_vec())),
                    iv_offset: from,
                    device: number.clone(),
                    offset: from,
                    flags,
                    sector_size: volume.sector_size,
                    large_iv: volume.sector_size != 512,
                    integrity: None,
                }
                .target(s.start, s.size),
            });
        let targets: Vec<Target> = targets.collect();
        let table_flags = TableFlags {
            readonly: usable.readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
            private: flags & CRYPT_ACTIVATE_PRIVATE != 0,
        };
        let uuid = dm_uuid("BITLK", None, name);
        create_device(&dm, name, &uuid, &targets, data, table_flags).map_err(|e| {
            if dm.target_version("zero").is_some() {
                return e;
            }
            log_error!("Cannot activate device, kernel dm-zero module is missing.");
            Errno::ENOTSUP
        })
    }

    /// One device of dm-crypt for each cipher, on top of each other
    fn activate_tcrypt(&self, name: Option<&str>, flags: u32) -> Result {
        let Volume::Tcrypt(volume) = &self.volume else {
            return Err(Errno::EINVAL);
        };
        let Some(name) = name else {
            return Ok(());
        };
        let dm = dm()?;
        check_free(&dm, name)?;
        let setup = volume.setup(self.data()?)?;
        let exclusive = !setup.shared && flags & CRYPT_ACTIVATE_SHARED == 0;
        setup.device.make_block()?;
        let usable = setup.device.usable(exclusive, setup.offset, setup.size)?;
        let mut below = Rc::clone(&setup.device);
        let mut made: Vec<String> = Vec::new();
        for (i, (cipher, key)) in setup.ciphers.iter().enumerate().rev() {
            let table = CryptTable {
                cipher: cipher.clone(),
                key: CryptKey::Inline(key.clone()),
                iv_offset: setup.iv_offset,
                device: below.number()?,
                offset: if made.is_empty() { setup.offset } else { 0 },
                flags,
                sector_size: 512,
                large_iv: false,
                integrity: None,
            };
            let (this, uuid) = if i == 0 {
                (name.to_owned(), dm_uuid("TCRYPT", None, name))
            } else {
                let this = format!("{name}_{i}");
                let uuid = dm_uuid("SUBDEV", None, &this);
                (this, uuid)
            };
            let table_flags = TableFlags {
                readonly: usable.readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
                private: i != 0 || flags & CRYPT_ACTIVATE_PRIVATE != 0,
            };
            let target = table.target(0, usable.size);
            let r = create_device(&dm, &this, &uuid, &[target], &below, table_flags);
            let r = r.and_then(|()| Device::new(&node(&this)));
            match r {
                Ok(device) => below = device,
                Err(e) => {
                    // Nobody would know what they are for.
                    for name in made.iter().rev() {
                        let _ = dm.remove(name, Remove::default());
                    }
                    return Err(e);
                }
            }
            made.push(this);
        }
        Ok(())
    }

    fn activate_integrity(&self, name: Option<&str>, key: &[u8], flags: u32) -> Result {
        let Volume::Integrity {
            integrity,
            superblock: Some(superblock),
        } = &self.volume
        else {
            return Err(Errno::EINVAL);
        };
        let Some(name) = name else {
            return Ok(());
        };
        let (metadata, data) = (self.metadata()?, self.data()?);
        let dm = dm()?;
        check_free(&dm, name)?;
        for device in [data, metadata] {
            device.set_loop_block_size(integrity.sector_size);
            device.make_block()?;
        }
        let usable = data.usable(true, 0, None)?;
        let below = Below {
            device: data,
            offset: 0,
        };
        let mut table = integrity.table(&below, key, Some(superblock), flags)?;
        if !metadata.is_same(data) {
            metadata.usable(true, 0, None)?;
            table.meta_device = Some(metadata.number()?);
        }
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
    crypt::deactivate(name, flags)
}

#[cfg(test)]
#[path = "tests/volume.rs"]
mod tests;
