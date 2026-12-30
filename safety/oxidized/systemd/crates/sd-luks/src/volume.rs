//! [`CryptDevice`]: the one of `sd-crypt` with LUKS and plain volumes in addition. From `lib/setup.c`.

use std::cell::{RefCell, RefMut};
use std::ffi::{CStr, c_int, c_void};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::{self, Mapping, check_free, create_device, dm, dm_uuid};
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::dm::{Dm, Info, TableFlags};
use sd_crypt::keyring::{self, KeySerial, add_key, parse_keyring};
use sd_crypt::params::*;
use sd_crypt::table::{CryptKey, CryptTable};

use crate::luks1::Luks1;
use crate::luks2::header::{self, Repair};
use crate::luks2::keyslot::SlotCipher;
use crate::luks2::metadata::{
    HEADER_SIZES, KEYSLOTS_MAX, KEYSLOTS_SIZE_MAX, Requirements, TOKENS_MAX,
};
use crate::luks2::reencrypt::{Progress, Status};
use crate::luks2::{Luks2, NewVolume};
use crate::pbkdf::{PBKDF2_MIN_ITERATIONS, Pbkdf, PbkdfKind};
use crate::plain::Plain;
use crate::token;

/// Both are for all contexts, as with libcryptsetup: a program that cannot use them says so once.
static LOCKING: AtomicBool = AtomicBool::new(true);
static KEYRING: AtomicBool = AtomicBool::new(true);

fn locking() -> bool {
    LOCKING.load(Ordering::Relaxed)
}

/// Where the volume key goes when it is used, `crypt_set_keyring_to_link()`
#[derive(Clone)]
struct Link {
    kind: String,
    description: String,
    keyring: KeySerial,
}

/// A key that is taken out of the keyring again if the volume cannot be activated.
struct Linked(Option<(KeySerial, KeySerial)>);

impl Linked {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Linked {
    fn drop(&mut self) {
        if let Some((key, ring)) = self.0
            && let Err(e) = keyring::unlink(key, ring)
        {
            log_debug_errno!(e, "Failed to unlink the volume key");
            log_error!("Failed to unlink volume key from user specified keyring.");
        }
    }
}

enum Volume {
    /// None, or one that `sd-crypt` knows
    Other,
    Luks1(Box<Luks1>),
    Luks2(Box<Luks2>),
    Plain(Plain),
}

struct State {
    volume: Volume,
    /// Of a volume that was just formatted
    volume_key: Option<Erased>,
    pbkdf: Option<Pbkdf>,
    slot_cipher: Option<SlotCipher>,
    link: Option<Link>,
    /// An encryption that was begun and waits for [`CryptDevice::reencrypt_run()`]
    encryption: Option<Progress>,
    /// Whether the data were said to be on another device than the header
    detached: bool,
    /// For the next volume that is formatted: bytes, bytes, and sectors
    metadata_size: u64,
    keyslots_size: u64,
    data_offset: u64,
}

impl State {
    /// As long as there is no slot only the context knows how large the key is. The digest cannot tell a key from the same one with zeros at
    /// its end.
    fn check_size(&self, key: &[u8]) -> Result {
        match &self.volume_key {
            Some(own) if own.len() != key.len() => Err(Errno::EPERM),
            _ => Ok(()),
        }
    }

    fn forget_layout(&mut self) {
        self.metadata_size = 0;
        self.keyslots_size = 0;
        self.data_offset = 0;
    }

    fn luks2(&self) -> Option<&Luks2> {
        match &self.volume {
            Volume::Luks2(l) => Some(l),
            _ => None,
        }
    }
}

/// `struct crypt_device`. What is not about LUKS is the base's.
pub struct CryptDevice {
    base: sd_crypt::CryptDevice,
    state: RefCell<State>,
}

impl std::ops::Deref for CryptDevice {
    type Target = sd_crypt::CryptDevice;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl From<sd_crypt::CryptDevice> for CryptDevice {
    fn from(base: sd_crypt::CryptDevice) -> Self {
        Self {
            base,
            state: RefCell::new(State {
                volume: Volume::Other,
                volume_key: None,
                pbkdf: None,
                slot_cipher: None,
                link: None,
                encryption: None,
                detached: false,
                metadata_size: 0,
                keyslots_size: 0,
                data_offset: 0,
            }),
        }
    }
}

/// `dm_uuid_cmp()`: whether the UUID of an active volume is for this header.
fn is_uuid_of(active: &str, uuid: &str) -> bool {
    let id = active
        .strip_prefix("CRYPT-")
        .and_then(|a| a.split_once('-'));
    // Nothing would be at the beginning of everything.
    check_uuid(uuid).is_ok() && id.is_some_and(|(_, id)| id.starts_with(&uuid.replace('-', "")))
}

/// The names of the keys that the kernel took from the keyring for a volume
fn kernel_keys(name: &str) -> Vec<String> {
    let info = dm().and_then(|dm| dm.table(name)).ok().flatten();
    let targets = info.map(|i| i.targets).unwrap_or_default();
    let tables = targets.iter().filter_map(CryptTable::parse);
    tables
        .filter_map(|t| match t.key {
            CryptKey::Keyring { description, .. } => Some(description),
            _ => None,
        })
        .collect()
}

/// The device mapper has the UUID of a volume, by which others find it: `EINVAL` if the header has none that is one.
fn check_uuid(uuid: &str) -> Result {
    let is_valid = uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    if is_valid {
        return Ok(());
    }
    log_debug!("Requested UUID {uuid} has invalid format.");
    Err(Errno::EINVAL)
}

impl CryptDevice {
    /// `crypt_init()`: a block device or a regular file with a header.
    pub fn init(device: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init(device).map(Self::from)
    }

    /// `crypt_init_data_device()`: the header is somewhere else.
    pub fn init_data_device(header: &str, data_device: &str) -> Result<Self> {
        if header == data_device {
            return Self::init(header);
        }
        let mut cd = Self::from(sd_crypt::CryptDevice::init_data_device(
            header,
            data_device,
        )?);
        cd.state.get_mut().detached = true;
        Ok(cd)
    }

    /// `crypt_init_by_name()`: an active volume.
    pub fn init_by_name(name: &str) -> Result<Self> {
        let cd = Self::from(sd_crypt::CryptDevice::init_by_name(name)?);
        cd.find_header(name);
        Ok(cd)
    }

    /// `_init_by_name_crypt()`: the header of an active volume, if it is on the device below, as the UUID of the volume says.
    fn find_header(&self, name: &str) {
        let Some(active) = self.base.active_uuid() else {
            return;
        };
        let Ok(data) = self.base.data_device() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        if active.starts_with("CRYPT-PLAIN-") {
            if let Ok(plain) = Plain::active(name) {
                state.volume = Volume::Plain(plain);
            }
            return;
        }
        // With tags there can be a device of dm-integrity in between, that belongs to the volume.
        let own = Dm::open().is_ok_and(|dm| crypt::integrity_name(&dm, name).is_some());
        let below = own.then(|| crypt::device_below(&data)).flatten();
        let device = below.unwrap_or(data);
        let volume = if active.starts_with("CRYPT-LUKS2-") {
            let volume = Luks2::load(&device, locking(), Repair::Safe);
            volume.map(|l| (l.header.uuid(), Volume::Luks2(Box::new(l))))
        } else if active.starts_with("CRYPT-LUKS1-") {
            Luks1::load(&device).map(|l| (l.header.uuid.clone(), Volume::Luks1(Box::new(l))))
        } else {
            return;
        };
        match volume {
            Ok((uuid, volume)) if is_uuid_of(&active, &uuid) => {
                self.base
                    .set_devices(Some(Rc::clone(&device)), Some(device));
                state.volume = volume;
            }
            _ => {
                log_debug!("LUKS device header does not match active device.");
                self.base.set_devices(None, Some(device));
            }
        }
    }

    /// `crypt_load()`: reads the header, which has to have this type. `None` is C's `CRYPT_LUKS`, either version of LUKS.
    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        let requested = requested_type.into();
        self.state.borrow_mut().forget_layout();
        if requested.is_none_or(|t| t == CRYPT_LUKS2 || t == CRYPT_LUKS1) {
            let other = !matches!(
                self.state.borrow().volume,
                Volume::Other | Volume::Luks1(_) | Volume::Luks2(_)
            );
            if other || self.base.header_type().is_some() {
                log_debug!("Context is already initialized to another type");
                return Err(Errno::EINVAL);
            }
            return self.load_luks(requested, Repair::Safe);
        }
        if self.header_type().is_some_and(|t| Some(t) != requested) {
            log_debug!("Context is already initialized to another type");
            return Err(Errno::EINVAL);
        }
        self.base.load(requested)
    }

    /// `crypt_repair()`: a damaged copy of a LUKS2 header is written again even if there are signs of something else on the device.
    pub fn repair(&self) -> Result {
        self.load_luks(None, Repair::Forced)
    }

    /// `_crypt_load_luks()`
    fn load_luks(&self, requested: Option<&CStr>, repair: Repair) -> Result {
        let device = self.base.metadata_device()?;
        // 0 if the first copy of a LUKS2 header is damaged
        let version = header::version(&device);
        let (luks1, luks2) = (Some(CRYPT_LUKS1), Some(CRYPT_LUKS2));
        if requested == luks1 && version == 2 || requested == luks2 && version == 1 {
            return Err(Errno::EINVAL);
        }
        let mut state = self.state.borrow_mut();
        let volume = if requested == luks1 || requested.is_none() && version == 1 {
            if let Volume::Luks2(_) = state.volume {
                log_debug!("Context is already initialized to type LUKS2");
                return Err(Errno::EINVAL);
            }
            Volume::Luks1(Box::new(Luks1::load(&device)?))
        } else if requested == luks2 || matches!(version, 0 | 2) {
            if let Volume::Luks1(_) = state.volume {
                log_debug!("Context is already initialized to type LUKS1");
                return Err(Errno::EINVAL);
            }
            let luks = Luks2::load(&device, locking(), repair)?;
            if let Ok(data) = self.base.data_device() {
                data.set_loop_block_size(luks.sector_size());
            }
            Volume::Luks2(Box::new(luks))
        } else {
            log_error!("Unsupported LUKS version {version}.");
            return Err(Errno::EINVAL);
        };
        state.volume = volume;
        state.slot_cipher = None;
        Ok(())
    }

    /// `onlyLUKS2()`, without the requirements: with a message if it is something else.
    fn luks2(&self) -> Result<RefMut<'_, Luks2>> {
        self.luks2_for("LUKS2")
    }

    fn luks2_for(&self, what: &str) -> Result<RefMut<'_, Luks2>> {
        if self.header_type() != Some(CRYPT_LUKS2) {
            if self.header_type().is_none() {
                log_error!("Cannot determine device type. Incompatible activation of device?");
            }
            log_error!("This operation is supported only for {what} device.");
            return Err(Errno::EINVAL);
        }
        RefMut::filter_map(self.state.borrow_mut(), |s| match &mut s.volume {
            Volume::Luks2(l) => Some(&mut **l),
            _ => None,
        })
        .map_err(|_state| Errno::EINVAL)
    }

    /// `crypt_get_type()`, one of the `CRYPT_*` strings.
    pub fn header_type(&self) -> Option<&'static CStr> {
        match self.state.borrow().volume {
            Volume::Luks1(_) => Some(CRYPT_LUKS1),
            Volume::Luks2(_) => Some(CRYPT_LUKS2),
            Volume::Plain(_) => Some(CRYPT_PLAIN),
            Volume::Other => self.base.header_type(),
        }
    }

    /// `crypt_set_data_device()`, for a header that is somewhere else.
    pub fn set_data_device(&self, device: &str) -> Result {
        let mut state = self.state.borrow_mut();
        if let Volume::Other = state.volume {
            return self.base.set_data_device(device);
        }
        if let Volume::Plain(_) = state.volume {
            log_error!("This operation is not supported for this device type.");
            return Err(Errno::EINVAL);
        }
        log_debug!("Setting ciphertext data device to {device}.");
        let data = Device::new(device)?;
        let (offset, sector_size) = match &state.volume {
            Volume::Luks1(l) => (l.header.data_offset.into(), 512),
            Volume::Luks2(l) => (l.data_offset(), l.sector_size()),
            _ => (0, 512),
        };
        if data.size()? < (offset * 512).max(512) {
            log_error!("Header detected but device {device} is too small.");
            return Err(Errno::EINVAL);
        }
        data.set_loop_block_size(sector_size);
        self.base.set_devices(None, Some(data));
        state.detached = true;
        Ok(())
    }

    pub fn uuid(&self) -> Option<String> {
        match &self.state.borrow().volume {
            Volume::Luks1(l) => Some(l.header.uuid.clone()),
            Volume::Luks2(l) => Some(l.header.uuid()),
            Volume::Plain(_) => None,
            Volume::Other => self.base.uuid(),
        }
    }

    /// `None` if it is one that has no name outside of the kernel, or if `sd-crypt` has to know.
    fn cipher_spec(&self) -> Option<Option<CipherSpec>> {
        match &self.state.borrow().volume {
            Volume::Luks1(l) => Some(Some(l.header.cipher.clone())),
            Volume::Luks2(l) => Some(l.cipher_spec()),
            Volume::Plain(p) => Some(Some(p.cipher.clone())),
            Volume::Other => None,
        }
    }

    /// Without the mode, `aes`
    pub fn cipher(&self) -> Option<String> {
        self.cipher_spec()
            .map_or_else(|| self.base.cipher(), |c| c.map(|c| c.name))
    }

    /// `xts-plain64`
    pub fn cipher_mode(&self) -> Option<String> {
        self.cipher_spec()
            .map_or_else(|| self.base.cipher_mode(), |c| c.map(|c| c.mode))
    }

    /// Where the data begins, in units of 512 bytes
    pub fn data_offset(&self) -> u64 {
        match &self.state.borrow().volume {
            Volume::Luks1(l) => l.header.data_offset.into(),
            Volume::Luks2(l) => l.data_offset(),
            Volume::Plain(p) => p.offset,
            Volume::Other => self.base.data_offset(),
        }
    }

    pub fn sector_size(&self) -> u32 {
        match &self.state.borrow().volume {
            Volume::Luks2(l) => l.sector_size(),
            Volume::Plain(p) => p.sector_size,
            _ => 512,
        }
    }

    /// `EINVAL` if there is none.
    pub fn volume_key_size(&self) -> Result<usize> {
        let state = self.state.borrow();
        let own = || state.volume_key.as_ref().map(|k| k.len());
        let size = match &state.volume {
            Volume::Luks1(l) => Some(l.header.key_size as usize),
            Volume::Luks2(l) => l.volume_key_size().or_else(own),
            Volume::Plain(p) => Some(p.key_size),
            Volume::Other => return self.base.volume_key_size(),
        };
        size.filter(|s| *s > 0).ok_or(Errno::EINVAL)
    }

    /// The volume key, and the slot that the passphrase is for. `EPERM` if it is for none (or not for `keyslot`, unless
    /// that is [`CRYPT_ANY_SLOT`]). If there is no slot yet, it is the key that the volume was formatted with.
    pub fn volume_key_get(&self, keyslot: c_int, passphrase: &[u8]) -> Result<(c_int, Erased)> {
        let state = self.state.borrow();
        let found = match &state.volume {
            Volume::Other => return self.base.volume_key_get(keyslot, passphrase),
            Volume::Plain(p) if p.hash.is_none() => {
                log_error!("Cannot retrieve volume key for plain device.");
                Err(Errno::EINVAL)
            }
            Volume::Plain(p) => p.derive(passphrase).map(|k| (0, k)),
            Volume::Luks1(l) => l.open(keyslot, passphrase),
            Volume::Luks2(l) => {
                let any = keyslot == CRYPT_ANY_SLOT;
                let slot = u32::try_from(keyslot).ok();
                if !any
                    && slot
                        .and_then(|s| l.metadata().key_size_of_slot(s))
                        .is_none()
                {
                    return Err(Errno::EINVAL);
                }
                if any {
                    self.volume_key_size()?;
                }
                l.open(keyslot, passphrase, !any).map(|o| (o.slot, o.key))
            }
        };
        match (found, &state.volume_key) {
            (Err(Errno::ENOENT), Some(key)) => Ok((0, key.clone())),
            (found, _) => found.map(|(slot, key)| (slot.cast_signed(), key)),
        }
    }

    /// Returns the slot, a free one for [`CRYPT_ANY_SLOT`].
    pub fn keyslot_add_by_volume_key(
        &self,
        keyslot: c_int,
        volume_key: &[u8],
        passphrase: &[u8],
    ) -> Result<c_int> {
        self.keyslot_add_by_key(keyslot, volume_key, false, passphrase)
    }

    /// With `any_key` it can be one for something else than the volume.
    pub fn keyslot_add_by_key(
        &self,
        keyslot: c_int,
        volume_key: &[u8],
        any_key: bool,
        passphrase: &[u8],
    ) -> Result<c_int> {
        // LUKS1 is only opened here.
        drop(self.luks2_for("LUKS")?);
        let own = self.state.borrow().volume_key.as_ref().map(|k| k.len());
        if !any_key {
            let state = self.state.borrow();
            state.check_size(volume_key).inspect_err(|_e| {
                log_error!("Volume key does not match the volume.");
            })?;
        }
        self.init_pbkdf()?;
        let mut state = self.state.borrow_mut();
        let State {
            volume,
            pbkdf,
            slot_cipher,
            ..
        } = &mut *state;
        let (Volume::Luks2(luks), Some(pbkdf)) = (volume, pbkdf) else {
            return Err(Errno::EINVAL);
        };
        let cipher = slot_cipher.clone().unwrap_or_else(|| luks.slot_cipher(own));
        let slot = luks.add_slot(keyslot, volume_key, any_key, passphrase, pbkdf, &cipher)?;
        Ok(slot.cast_signed())
    }

    /// The parameters that new slots get if nobody has said anything
    fn init_pbkdf(&self) -> Result {
        let missing = self.state.borrow().pbkdf.is_none();
        if missing {
            self.set_pbkdf_type(&Pbkdf::defaults(PbkdfKind::Argon2id))?;
        }
        Ok(())
    }

    /// [`Self::keyslot_add_by_volume_key`] with the key that is in the context. Returns the key slot.
    pub fn keyslot_add_by_own_volume_key(
        &self,
        _volume_key_size: usize,
        passphrase: &[u8],
    ) -> Result<c_int> {
        let key = self.state.borrow().volume_key.clone();
        let Some(key) = key else {
            if self.luks2_for("LUKS")?.metadata().active_slots() != 0 {
                return Err(Errno::ENOENT);
            }
            log_error!("Cannot add key slot, all slots disabled and no volume key provided.");
            return Err(Errno::EINVAL);
        };
        self.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &key, passphrase)
    }

    /// `crypt_keyslot_set_encryption()`
    pub fn set_slot_cipher(&self, cipher: &str, key_size: usize) -> Result {
        if !crate::cipher::is_usable_for_slots(cipher) || key_size == 0 {
            return Err(Errno::EINVAL);
        }
        self.state.borrow_mut().slot_cipher = Some(SlotCipher {
            cipher: cipher.to_owned(),
            key_size,
        });
        Ok(())
    }

    pub fn keyslot_destroy(&self, keyslot: c_int) -> Result {
        self.luks2_for("LUKS")?.destroy_slot(keyslot)
    }

    /// `crypt_keyslot_status()`, one of the `CRYPT_SLOT_*`.
    pub fn keyslot_status(&self, keyslot: c_int) -> c_int {
        match &self.state.borrow().volume {
            Volume::Luks1(l) => l.keyslot_status(keyslot),
            Volume::Luks2(l) => l.metadata().slot_status(keyslot),
            _ => CRYPT_SLOT_INVALID,
        }
    }

    /// Whether there is a key in it for the volume.
    pub fn keyslot_is_active(&self, keyslot: c_int) -> bool {
        matches!(
            self.keyslot_status(keyslot),
            CRYPT_SLOT_ACTIVE | CRYPT_SLOT_ACTIVE_LAST
        )
    }

    /// How many slots a type of header has.
    pub fn keyslot_max(&self, header_type: &CStr) -> c_int {
        if header_type == CRYPT_LUKS2 {
            KEYSLOTS_MAX.cast_signed()
        } else if header_type == CRYPT_LUKS1 {
            crate::luks1::KEYSLOTS as c_int
        } else {
            -libc::EINVAL
        }
    }

    pub fn token_max(&self, header_type: &CStr) -> c_int {
        if header_type == CRYPT_LUKS2 {
            TOKENS_MAX.cast_signed()
        } else {
            -libc::EINVAL
        }
    }

    /// The text of a token, `EINVAL` if there is none with this index.
    pub fn token_json_get(&self, token: c_int) -> Result<String> {
        self.luks2()?.token_json(token)
    }

    /// Returns the index, a free one for [`CRYPT_ANY_TOKEN`]. Without a text the token is removed.
    pub fn token_json_set(&self, token: c_int, json: Option<&str>) -> Result<c_int> {
        let id = self.luks2()?.set_token(token, json)?;
        Ok(id.cast_signed())
    }

    /// One of the `CRYPT_TOKEN_*`, and the type of the token if there is one.
    pub fn token_status(&self, token: c_int) -> (c_int, Option<String>) {
        let state = self.state.borrow();
        let Some(l) = state.luks2() else {
            return (CRYPT_TOKEN_INVALID, None);
        };
        if !(0..TOKENS_MAX.cast_signed()).contains(&token) {
            return (CRYPT_TOKEN_INVALID, None);
        }
        let Some(kind) = l.token_type(token) else {
            return (CRYPT_TOKEN_INACTIVE, None);
        };
        let status = match (token::is_builtin(kind), token::is_known(kind)) {
            (true, true) => CRYPT_TOKEN_INTERNAL,
            (true, false) => CRYPT_TOKEN_INTERNAL_UNKNOWN,
            (false, true) => CRYPT_TOKEN_EXTERNAL,
            (false, false) => CRYPT_TOKEN_EXTERNAL_UNKNOWN,
        };
        (status, Some(kind.to_owned()))
    }

    // Activation

    /// What is checked before anybody has to give a passphrase
    fn check_activation(&self, state: &State, name: Option<&str>, flags: u32) -> Result {
        let uses_keyring = matches!(state.volume, Volume::Luks2(_) | Volume::Plain(_));
        if flags & CRYPT_ACTIVATE_KEYRING_KEY != 0
            && !(uses_keyring && KEYRING.load(Ordering::Relaxed) && keyring::is_supported())
        {
            return Err(Errno::EINVAL);
        }
        let Some(name) = name else {
            return Ok(());
        };
        let luks = matches!(state.volume, Volume::Luks1(_) | Volume::Luks2(_));
        if luks
            && self.data_offset() == 0
            && self
                .base
                .data_device()?
                .is_same(&*self.base.metadata_device()?)
        {
            log_error!("Device header overlaps with data area.");
            return Err(Errno::EINVAL);
        }
        check_free(&dm()?, name)
    }

    /// Without a name the key is only checked. Returns the slot.
    pub fn activate_by_passphrase(
        &self,
        name: Option<&str>,
        keyslot: c_int,
        passphrase: &[u8],
        flags: u32,
    ) -> Result<c_int> {
        self.serialize(flags);
        let state = self.state.borrow();
        if let Volume::Other = state.volume {
            let base = &self.base;
            return base.activate_by_passphrase(name, keyslot, passphrase, flags);
        }
        self.check_activation(&state, name, flags)?;
        let (slot, digest, key) = match &state.volume {
            Volume::Luks1(l) => {
                let (slot, key) = l.open(keyslot, passphrase)?;
                (slot, 0, key)
            }
            Volume::Luks2(l) if l.metadata().reencryption() != Status::None => {
                let mut slot = 0;
                let keys = l.reencryption_keys(|l, segment, _| {
                    let o = l.open_for(keyslot, passphrase, segment)?;
                    slot = o.slot;
                    Ok(o.key)
                })?;
                drop(state);
                self.activate_moving(name, &keys, flags)?;
                return Ok(slot.cast_signed());
            }
            Volume::Luks2(l) => {
                let o = l.open(keyslot, passphrase, false)?;
                (o.slot, o.digest, o.key)
            }
            Volume::Plain(p) if name.is_some() => (0, 0, p.derive(passphrase)?),
            _ => return Err(Errno::EINVAL),
        };
        self.activate(&state, name, &key, digest, flags)?;
        Ok(slot.cast_signed())
    }

    fn serialize(&self, flags: u32) {
        if flags & CRYPT_ACTIVATE_SERIALIZE_MEMORY_HARD_PBKDF == 0 {
            return;
        }
        if let Volume::Luks2(l) = &mut self.state.borrow_mut().volume {
            l.serialize = true;
        }
    }

    /// `crypt_activate_by_token_pin()`: with any token, or any of one type. Returns the slot, `ENOANO` if it takes a PIN or another one.
    ///
    /// # Safety
    /// `usrptr` is what the handler for this type expects, or NULL.
    pub unsafe fn activate_by_token_pin(
        &self,
        name: &str,
        token_type: Option<&CStr>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
        flags: u32,
    ) -> Result<c_int> {
        // SAFETY: as the caller says.
        unsafe {
            self.activate_by_token(Some(name), CRYPT_ANY_TOKEN, token_type, pin, usrptr, flags)
        }
    }

    /// Without a name the token is only checked.
    ///
    /// # Safety
    /// `usrptr` is what the handler for this type expects, or NULL.
    pub unsafe fn activate_by_token(
        &self,
        name: Option<&str>,
        token: c_int,
        token_type: Option<&CStr>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
        flags: u32,
    ) -> Result<c_int> {
        let kind = token_type
            .map(|t| t.to_str().map_err(|_e| Errno::EINVAL))
            .transpose()?;
        self.serialize(flags);
        let state = self.state.borrow();
        let l = state.luks2().ok_or(Errno::EINVAL)?;
        self.check_activation(&state, name, flags)?;
        if l.metadata().reencryption() != Status::None {
            let mut slot = 0;
            let keys = l.reencryption_keys(|l, segment, _| {
                // SAFETY: as the caller says.
                let o = unsafe { l.open_by_token_for(segment, token, kind, pin, usrptr) }?;
                slot = o.slot;
                Ok(o.key)
            })?;
            drop(state);
            self.activate_moving(name, &keys, flags)?;
            return Ok(slot.cast_signed());
        }
        // SAFETY: as the caller says.
        let opened = unsafe { l.open_by_token(token, kind, pin, usrptr) }?;
        self.activate(&state, name, &opened.key, opened.digest, flags)?;
        Ok(opened.slot.cast_signed())
    }

    /// Without a name the key is only checked. Without a key it is the one that the volume was formatted with.
    pub fn activate_by_volume_key(
        &self,
        name: Option<&str>,
        volume_key: &[u8],
        flags: u32,
    ) -> Result {
        let state = self.state.borrow();
        if let Volume::Other = state.volume {
            return self.base.activate_by_volume_key(name, volume_key, flags);
        }
        self.check_activation(&state, name, flags)?;
        let key = match &state.volume_key {
            Some(own) if volume_key.is_empty() => &own[..],
            _ if volume_key.is_empty() => return Err(Errno::ENOENT),
            _ => volume_key,
        };
        let digest = match &state.volume {
            Volume::Luks2(l) if l.metadata().reencryption() != Status::None => {
                let keys = l.reencryption_keys(|_, _, _| Ok(Erased::from(key.to_vec())))?;
                drop(state);
                return self.activate_moving(name, &keys, flags);
            }
            Volume::Luks1(l) => l.verify_volume_key(key).map(|()| 0),
            Volume::Luks2(l) => state
                .check_size(key)
                .and_then(|()| l.verify_volume_key(key)),
            Volume::Plain(_) if name.is_none() => Err(Errno::EINVAL),
            Volume::Plain(p) if p.key_size == key.len() => Ok(0),
            _ => {
                log_error!("Incorrect volume key specified for plain device.");
                Err(Errno::EINVAL)
            }
        }?;
        self.activate(&state, name, key, digest, flags)
    }

    /// The key has been checked. Without a name it only goes to where it is wanted besides the volume.
    fn activate(
        &self,
        state: &State,
        name: Option<&str>,
        key: &[u8],
        digest: u32,
        flags: u32,
    ) -> Result {
        let l = match (&state.volume, name) {
            (Volume::Luks1(l), Some(name)) => {
                return self.activate_mapping(name, &l.mapping(), key, flags);
            }
            (Volume::Plain(p), Some(name)) => {
                return self.activate_mapping(name, &p.mapping(), key, flags);
            }
            (Volume::Luks2(l), _) => l,
            _ => return Ok(()),
        };
        let named = match (name, l.cipher_spec()) {
            (None, _) => None,
            (Some(name), Some(cipher)) => Some((name, cipher)),
            (Some(_), None) => {
                log_error!("No known cipher specification pattern detected in LUKS2 header.");
                return Err(Errno::EINVAL);
            }
        };
        let in_keyring = KEYRING.load(Ordering::Relaxed)
            && (named.as_ref().is_some_and(|(_, c)| !c.is_null())
                || flags & CRYPT_ACTIVATE_KEYRING_KEY != 0);
        let linked = if in_keyring {
            let uuid = l.header.uuid();
            let description = l.key_description(digest)?;
            self.base.load_key(Some(&uuid), Some(&description), key)?;
            self.link(state, key)?
        } else {
            Linked(None)
        };
        if let Some((name, cipher)) = named {
            self.activate_luks2(l, &cipher, name, key, in_keyring, flags)?;
        }
        linked.keep();
        Ok(())
    }

    /// Puts the key where somebody else will look for it.
    fn link(&self, state: &State, key: &[u8]) -> Result<Linked> {
        let Some(link) = &state.link else {
            return Ok(Linked(None));
        };
        match add_key(&link.kind, &link.description, key, link.keyring) {
            Ok(id) => Ok(Linked(Some((id, link.keyring)))),
            Err(e) => {
                log_debug_errno!(e, "Failed to add the key {}", link.description);
                log_error!("Failed to link volume key in user defined keyring.");
                Err(Errno::EINVAL)
            }
        }
    }

    fn activate_luks2(
        &self,
        l: &Luks2,
        cipher: &CipherSpec,
        name: &str,
        key: &[u8],
        in_keyring: bool,
        flags: u32,
    ) -> Result {
        let uuid = l.header.uuid();
        let mapping: Mapping<'_> = l.mapping(cipher, &uuid, in_keyring)?;
        let flags = l.flags_with(flags);
        if mapping.tags.as_ref().is_none_or(|t| !t.inline) {
            l.check_journal()?;
            if mapping.tags.is_some() && flags & CRYPT_ACTIVATE_ALLOW_DISCARDS != 0 {
                log_error!("Discard/TRIM is not supported.");
                return Err(Errno::EINVAL);
            }
        }
        self.activate_mapping(name, &mapping, key, flags)
    }

    fn activate_mapping(&self, name: &str, m: &Mapping<'_>, key: &[u8], flags: u32) -> Result {
        if let Some(uuid) = m.uuid {
            check_uuid(uuid)?;
        }
        // A cipher that does nothing takes no key.
        let key = if m.cipher.is_null() { &[] } else { key };
        self.base.activate_mapping(name, m, key, flags)
    }

    /// `_activate_reencrypt_device_by_vk()`: a volume of which a part is encrypted in another way than the rest, or not at all. One that was
    /// interrupted in the middle of a piece is refused: what has to be done then depends on how that was protected, and `cryptsetup repair`
    /// knows all the ways.
    fn activate_moving(&self, name: Option<&str>, keys: &[(u32, Erased)], flags: u32) -> Result {
        let mut state = self.state.borrow_mut();
        let Volume::Luks2(l) = &mut state.volume else {
            return Err(Errno::EINVAL);
        };
        l.verify_reencryption(keys)?;
        let Some(name) = name else {
            return Ok(());
        };
        let _lock = l.lock_reencryption().inspect_err(|e| {
            if *e == Errno::EBUSY {
                log_error!("Reencryption in-progress. Cannot activate device.");
            } else {
                log_error!("Failed to get reencryption lock.");
            }
        })?;
        match l.metadata().reencryption() {
            Status::Clean => {}
            Status::Crash => {
                log_error!(
                    "The volume was interrupted while it was being reencrypted. Please run \"cryptsetup repair\" for recovery."
                );
                return Err(Errno::EINVAL);
            }
            // Somebody has finished it in the meantime.
            Status::None => {
                let (digest, key) = keys.last().ok_or(Errno::EINVAL)?;
                if l.verify_volume_key(key)? != *digest {
                    return Err(Errno::EPERM);
                }
                drop(state);
                return self.activate(&self.state.borrow(), Some(name), key, *digest, flags);
            }
        }
        l.verify_reencryption(keys)?;
        l.check_requirements(Requirements::ONLINE_REENCRYPT)?;

        let in_keyring = KEYRING.load(Ordering::Relaxed) && keyring::is_supported();
        let uuid = l.header.uuid();
        check_uuid(&uuid)?;
        let mut table_keys = Vec::new();
        for (digest, key) in keys {
            let description = l.key_description(*digest)?;
            table_keys.push((
                *digest,
                if in_keyring {
                    self.base.load_key(Some(&uuid), Some(&description), key)?;
                    CryptKey::Keyring {
                        size: key.len(),
                        kind: "logon".to_owned(),
                        description,
                    }
                } else {
                    CryptKey::Inline(key.clone())
                },
            ));
        }
        let data = self.base.data_device()?;
        data.make_block()?;
        let flags = l.flags_with(flags);
        let (targets, usable) = l.moving_targets(&data, &table_keys, flags)?;
        let linked = match keys {
            [(_, key)] if in_keyring => self.link(&state, key)?,
            _ => Linked(None),
        };
        let table_flags = TableFlags {
            readonly: usable.readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
            private: flags & CRYPT_ACTIVATE_PRIVATE != 0,
        };
        let id = dm_uuid("LUKS2", Some(&uuid), name);
        create_device(&dm()?, name, &id, &targets, &data, table_flags)?;
        linked.keep();
        Ok(())
    }

    /// `crypt_reencrypt_init_by_passphrase()` to encrypt a plain device in place, from its end. What is in it moves by `data_shift` sectors,
    /// to make room for the header. With `initialize_only` this just prepares the header, which is somewhere else.
    pub fn reencrypt_init_encrypt(
        &self,
        passphrase: &[u8],
        f: &Luks2NewKey<'_>,
        data_shift: u64,
        initialize_only: bool,
    ) -> Result {
        self.luks2()?
            .check_requirements(Requirements::ONLINE_REENCRYPT)?;
        self.init_pbkdf()?;
        let data = self.base.data_device()?;
        let shift = data_shift.checked_mul(512).ok_or(Errno::EINVAL)?;
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let (Volume::Luks2(l), Some(pbkdf)) = (&mut state.volume, &state.pbkdf) else {
            return Err(Errno::EINVAL);
        };
        // libcryptsetup is told to take the first slot, too.
        if initialize_only {
            return l.begin_encryption(&data, 0, passphrase, f.sector_size, shift, pbkdf);
        }
        state.encryption = Some(l.resume_encryption(&data, 0, passphrase, shift)?);
        Ok(())
    }

    /// `crypt_reencrypt_run()`: does what [`Self::reencrypt_init_encrypt()`] has prepared.
    pub fn reencrypt_run(&self) -> Result {
        drop(self.luks2()?);
        let data = self.base.data_device()?;
        let mut state = self.state.borrow_mut();
        let progress = state.encryption.take().ok_or_else(|| {
            log_error!("Missing or invalid reencrypt context.");
            Errno::EINVAL
        })?;
        let Volume::Luks2(l) = &mut state.volume else {
            return Err(Errno::EINVAL);
        };
        l.encrypt(&data, &progress)
    }

    // Formatting

    /// Before formatting. 0 leaves the size as it is by default.
    pub fn set_metadata_size(&self, metadata_size: u64, keyslots_size: u64) -> Result {
        let mut state = self.state.borrow_mut();
        let other = matches!(state.volume, Volume::Luks1(_) | Volume::Plain(_));
        if other
            || self.base.header_type().is_some()
            || metadata_size != 0 && !HEADER_SIZES.contains(&metadata_size)
            || !keyslots_size.is_multiple_of(4096)
            || keyslots_size > KEYSLOTS_SIZE_MAX
        {
            return Err(Errno::EINVAL);
        }
        state.metadata_size = metadata_size;
        state.keyslots_size = keyslots_size;
        Ok(())
    }

    /// Before formatting, in sectors of 512 bytes
    pub fn set_data_offset(&self, data_offset: u64) -> Result {
        if !data_offset.is_multiple_of(8) {
            log_error!("Data offset is not multiple of 4096 bytes.");
            return Err(Errno::EINVAL);
        }
        self.state.borrow_mut().data_offset = data_offset;
        Ok(())
    }

    /// Whether others are kept from the header while it is read or written, for all contexts. Once it is off it stays so.
    pub fn metadata_locking(&self, enable: bool) -> Result {
        if enable && !locking() {
            return Err(Errno::EPERM);
        }
        LOCKING.store(enable, Ordering::Relaxed);
        if let Volume::Luks2(l) = &mut self.state.borrow_mut().volume {
            l.locking = enable;
        }
        Ok(())
    }

    /// Whether the volume key goes through the kernel's keyring, which containers have no access to. For all contexts
    pub fn volume_key_keyring(&self, enable: bool) -> Result {
        KEYRING.store(enable, Ordering::Relaxed);
        self.base.volume_key_keyring(enable)
    }

    /// For the key slots that are added from now on
    pub fn set_pbkdf_type(&self, pbkdf: &PbkdfType) -> Result {
        let mut state = self.state.borrow_mut();
        let luks1 = matches!(state.volume, Volume::Luks1(_));
        state.pbkdf = Some(Pbkdf::new(pbkdf, luks1)?);
        Ok(())
    }

    pub fn pbkdf_type(&self) -> Option<PbkdfType> {
        self.state.borrow().pbkdf.as_ref().map(Pbkdf::get)
    }

    /// `cryptsetup_set_minimal_pbkdf()`, for keys that have high entropy already.
    pub fn set_minimal_pbkdf(&self) -> Result {
        self.set_pbkdf_type(&PbkdfType {
            kind: c"pbkdf2".to_owned(),
            hash: c"sha512".to_owned(),
            time_ms: 0,
            iterations: PBKDF2_MIN_ITERATIONS,
            max_memory_kb: 0,
            parallel_threads: 0,
            flags: CRYPT_PBKDF_NO_BENCHMARK,
        })
    }

    /// The library's own parameters, including a benchmark, for "argon2id" or "pbkdf2". `EOPNOTSUPP` if it has none.
    pub fn set_default_pbkdf_type(&self, kind: &CStr) -> Result {
        let kind = kind.to_str().ok().and_then(PbkdfKind::from_name);
        self.set_pbkdf_type(&Pbkdf::defaults(kind.ok_or(Errno::EOPNOTSUPP)?))
    }

    /// `crypt_format()` for `CRYPT_PLAIN`: nothing is written, this only says what the volume is like.
    pub fn format_plain(&self, p: &PlainParams<'_>) -> Result {
        if self.header_type().is_some() {
            log_debug!("Context already formatted.");
            return Err(Errno::EINVAL);
        }
        let mut state = self.state.borrow_mut();
        if state.detached {
            log_error!("Detached metadata device is not supported for this crypt type.");
            return Err(Errno::EINVAL);
        }
        state.volume = Volume::Plain(Plain::new(p, &*self.base.data_device()?)?);
        Ok(())
    }

    /// `crypt_format()` for `CRYPT_LUKS2`: writes a header without key slots.
    pub fn format_luks2(&self, f: &Luks2Format<'_>) -> Result {
        self.format(
            f.pbkdf,
            &NewVolume {
                uuid: f.uuid,
                label: f.label.unwrap_or_default(),
                subsystem: f.subsystem.unwrap_or_default(),
                sector_size: f.sector_size,
                ..NewVolume::new(f.cipher, f.cipher_mode, f.volume_key)
            },
        )
    }

    /// `crypt_format()` with AES-XTS and a new volume key
    pub fn format_luks2_new_key(&self, f: &Luks2NewKey<'_>) -> Result {
        if self.header_type().is_none()
            && let Some(path) = f.data_device
        {
            self.set_devices_for_format(Device::new(path)?);
        }
        let key = Erased::from(crypto_random_bytes_allocate_iovec(f.volume_key_size)?);
        self.format(
            None,
            &NewVolume {
                uuid: Some(f.uuid),
                label: f.label,
                sector_size: f.sector_size,
                integrity: f.integrity,
                ..NewVolume::new("aes", "xts-plain64", &key)
            },
        )
    }

    /// The data of the next volume will be there.
    pub fn set_devices_for_format(&self, data: Rc<Device>) {
        self.base.set_devices(None, Some(data));
        self.state.borrow_mut().detached = true;
    }

    /// `_crypt_format_luks2()`. The sizes and the offset that were set before are used up, whether it works or not.
    pub fn format(&self, pbkdf: Option<&PbkdfType>, new: &NewVolume<'_>) -> Result {
        if self.header_type().is_some() {
            log_debug!("Context already formatted.");
            return Err(Errno::EINVAL);
        }
        match pbkdf {
            Some(pbkdf) => self.set_pbkdf_type(pbkdf)?,
            None => self.init_pbkdf()?,
        }
        let mut state = self.state.borrow_mut();
        let new = NewVolume {
            detached: state.detached,
            metadata_size: state.metadata_size,
            keyslots_size: state.keyslots_size,
            data_offset: state.data_offset,
            ..new.clone()
        };
        let pbkdf = state.pbkdf.as_ref().ok_or(Errno::EINVAL)?;
        let (metadata, data) = (self.base.metadata_device()?, self.base.data_device()?);
        let luks = Luks2::format(&metadata, &data, &new, pbkdf, locking());
        let luks = luks.inspect_err(|_e| state.forget_layout())?;
        state.volume = Volume::Luks2(Box::new(luks));
        state.volume_key = Some(Erased::from(new.key.to_vec()));
        Ok(())
    }

    /// The `CRYPT_ACTIVATE_*` flags stored in the header
    pub fn persistent_activation_flags(&self) -> Result<u32> {
        Ok(self.luks2()?.flags())
    }

    pub fn set_persistent_activation_flags(&self, flags: u32) -> Result {
        self.luks2()?.set_flags(flags)
    }

    /// [`Self::activate_by_volume_key`] with the key that is in the context
    pub fn activate_by_own_volume_key(
        &self,
        name: &str,
        _volume_key_size: usize,
        flags: u32,
    ) -> Result {
        self.activate_by_volume_key(Some(name), &[], flags)
    }

    /// `crypt_header_restore()` of a LUKS2 header
    pub fn header_restore(&self, backup_file: &str) -> Result {
        let other = matches!(
            self.state.borrow().volume,
            Volume::Luks1(_) | Volume::Plain(_)
        );
        if other || self.base.header_type().is_some() {
            return Err(Errno::EINVAL);
        }
        let not_one = || {
            log_error!("Header backup file does not contain compatible LUKS header.");
            Errno::EINVAL
        };
        let backup = Device::new(backup_file).map_err(|_e| not_one())?;
        if header::version(&backup) != 2 {
            return Err(not_one());
        }
        Luks2::restore(&self.base.metadata_device()?, &backup, locking())?;
        self.load_luks(Some(CRYPT_LUKS2), Repair::Forced)
    }

    /// Where the volume key is linked to when the volume is activated.
    pub fn set_keyring_to_link(
        &self,
        key_description: &str,
        key_type: Option<&str>,
        keyring: Option<&str>,
    ) -> Result {
        let keyring = keyring.ok_or(Errno::EINVAL)?;
        let known = Requirements::OPAL | Requirements::ONLINE_REENCRYPT;
        {
            let l = self.luks2()?;
            l.check_requirements(known)?;
            // Each key would need a name of its own.
            if let (Status::Clean | Status::Crash, [Some(old), Some(new)]) = (
                l.metadata().reencryption(),
                l.metadata().reencryption_digests(),
            ) && old != new
            {
                return Err(Errno::ESRCH);
            }
        }
        let kind = key_type.unwrap_or("user");
        if !matches!(kind, "user" | "logon") {
            return Err(Errno::EINVAL);
        }
        let keyring = parse_keyring(keyring).map_err(|_e| {
            log_error!("Could not find keyring described by \"{keyring}\".");
            Errno::EINVAL
        })?;
        self.state.borrow_mut().link = Some(Link {
            kind: kind.to_owned(),
            description: key_description.to_owned(),
            keyring,
        });
        Ok(())
    }

    // Active volumes

    /// `crypt_resize()` of an active device to so many sectors, or to what the device below has if that is 0.
    pub fn resize(&self, name: &str, new_size: u64) -> Result {
        if self.header_type().is_none() {
            return Err(Errno::EINVAL);
        }
        if let Some(l) = self.state.borrow().luks2() {
            if l.has_fixed_size() {
                log_error!("Can not resize LUKS2 device with static size.");
                return Err(Errno::EINVAL);
            }
            if l.tag_size() != 0 {
                log_error!("Resize of LUKS2 device with integrity protection is not supported.");
                return Err(Errno::ENOTSUP);
            }
            l.check_requirements(Requirements::NONE)?;
        }
        let active = Dm::open()?.table(&crypt::name_of(name));
        if active.is_ok_and(|i| i.is_some_and(|i| i.suspended)) {
            log_debug!("Cannot read volume key while suspended.");
            log_error!("Device {name} is not active.");
            return Err(Errno::EINVAL);
        }
        let sectors = u64::from(self.base.data_device()?.block_size()) / SECTOR_SIZE;
        if !new_size.is_multiple_of(sectors) {
            log_error!("Device size is not aligned to device logical block size.");
            return Err(Errno::EINVAL);
        }
        self.base.resize(name, new_size)
    }

    /// `dm_uuid_type_cmp()` and `dm_uuid_cmp()`: whether an active volume is the one of this context.
    fn check_active(&self, info: &Info) -> Result {
        let luks = ["CRYPT-LUKS1-", "CRYPT-LUKS2-"];
        if !luks.iter().any(|k| info.uuid.starts_with(k)) {
            log_error!("This operation is supported only for LUKS device.");
            return Err(Errno::EINVAL);
        }
        match self.uuid() {
            Some(uuid) if !is_uuid_of(&info.uuid, &uuid) => {
                log_debug!(
                    "LUKS device header uuid: {uuid} mismatches DM returned uuid {}",
                    info.uuid
                );
                Err(Errno::EINVAL)
            }
            _ => Ok(()),
        }
    }

    /// The data blocks until the volume is resumed, and the key is wiped from memory.
    pub fn suspend(&self, name: &str) -> Result {
        match &self.state.borrow().volume {
            Volume::Luks2(l) => l.check_requirements(Requirements::INLINE_HW_TAGS)?,
            Volume::Plain(_) => {
                log_error!("This operation is supported only for LUKS device.");
                return Err(Errno::EINVAL);
            }
            _ => {}
        }
        let info = dm()?.status(name)?.ok_or_else(|| {
            log_error!("Volume {name} is not active.");
            Errno::EINVAL
        })?;
        if info.suspended {
            log_debug!("Cannot read volume key while suspended.");
            return Err(Errno::EINVAL);
        }
        self.check_active(&info)?;
        let keys = kernel_keys(name);
        crypt::suspend(name)?;
        self.forget_keys(&keys);
        Ok(())
    }

    fn forget_keys(&self, descriptions: &[String]) {
        for d in descriptions {
            self.base.forget_key(d);
        }
    }

    pub fn deactivate_by_name(&self, name: &str, flags: u32) -> Result {
        let keys = kernel_keys(name);
        self.base.deactivate_by_name(name, flags)?;
        self.forget_keys(&keys);
        Ok(())
    }

    pub fn deactivate(&self, name: &str) -> Result {
        self.deactivate_by_name(name, 0)
    }

    /// The first steps of `crypt_resume_by_keyslot_context()`
    fn check_suspended(&self, name: &str) -> Result {
        let info = dm()?.status(name)?.ok_or(Errno::ENODEV)?;
        if !info.suspended {
            log_error!("Volume {name} is not suspended.");
            return Err(Errno::EINVAL);
        }
        self.check_active(&info)
    }

    pub fn resume_by_volume_key(&self, name: &str, volume_key: &[u8]) -> Result {
        let state = self.state.borrow();
        let wrong = |e: &Errno| {
            if *e == Errno::EPERM {
                log_error!("Volume key does not match the volume.");
            }
        };
        let (uuid, description) = match &state.volume {
            Volume::Luks1(l) => {
                self.check_suspended(name)?;
                l.verify_volume_key(volume_key).inspect_err(wrong)?;
                (l.header.uuid.clone(), None)
            }
            Volume::Luks2(l) => {
                l.check_requirements(Requirements::INLINE_HW_TAGS)?;
                self.check_suspended(name)?;
                let digest = state
                    .check_size(volume_key)
                    .and_then(|()| l.verify_volume_key(volume_key))
                    .inspect_err(wrong)?;
                let encrypted = l.cipher_spec().is_some_and(|c| !c.is_null());
                let in_keyring = KEYRING.load(Ordering::Relaxed) && encrypted;
                let description = in_keyring.then(|| l.key_description(digest));
                (l.header.uuid(), description.transpose()?)
            }
            _ => {
                log_error!("This operation is supported only for LUKS device.");
                return Err(Errno::EINVAL);
            }
        };
        let linked = match description {
            Some(_) => self.link(&state, volume_key)?,
            None => Linked(None),
        };
        // A cipher that does nothing takes no key.
        let null = self.cipher_spec().flatten().is_some_and(|c| c.is_null());
        let key = if null { &[] } else { volume_key };
        self.base
            .resume(name, Some(&uuid), description.as_deref(), key)?;
        linked.keep();
        Ok(())
    }

    // For the C interface that tests have, `examples/libcryptsetup`

    /// `crypt_get_iv_offset()`
    pub fn iv_offset(&self) -> u64 {
        match &self.state.borrow().volume {
            Volume::Plain(p) => p.skip,
            _ => 0,
        }
    }

    pub fn own_volume_key(&self) -> Option<Erased> {
        self.state.borrow().volume_key.clone()
    }

    pub fn verify_volume_key(&self, key: &[u8]) -> Result {
        let state = self.state.borrow();
        state.check_size(key)?;
        match &state.volume {
            Volume::Luks1(l) => l.verify_volume_key(key),
            Volume::Luks2(l) => l.verify_volume_key(key).map(drop),
            _ => Err(Errno::EINVAL),
        }
    }

    pub fn with_luks2<T>(&self, f: impl FnOnce(&mut Luks2) -> Result<T>) -> Result<T> {
        f(&mut *self.luks2()?)
    }
}

#[cfg(test)]
#[path = "tests/volume.rs"]
mod tests;
