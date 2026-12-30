//! [`CryptDevice`]: the one of `sd-crypt` with LUKS2 in addition.

use std::cell::{RefCell, RefMut};
use std::ffi::{CStr, c_int, c_void};

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes_allocate_iovec;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::{self, check_free, dm};
use sd_crypt::device::Device;
use sd_crypt::keyring::{parse_keyring, update_or_add_key};
use sd_crypt::params::*;

use crate::luks2::{Luks2, NewVolume};
use crate::pbkdf::Pbkdf;
use crate::token;

/// Where the volume key goes when it is used, `crypt_set_keyring_to_link()`
struct Link {
    kind: String,
    description: String,
    keyring: String,
}

struct State {
    luks: Option<Luks2>,
    /// Of a volume that was just formatted
    volume_key: Option<Erased>,
    pbkdf: Option<Pbkdf>,
    link: Option<Link>,
    locking: bool,
    /// For the next volume that is formatted: bytes, bytes, and sectors
    metadata_size: u64,
    keyslots_size: u64,
    data_offset: Option<u64>,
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
                luks: None,
                volume_key: None,
                pbkdf: None,
                link: None,
                locking: true,
                metadata_size: 0,
                keyslots_size: 0,
                data_offset: None,
            }),
        }
    }
}

impl CryptDevice {
    /// `crypt_init()`: a block device or a regular file with a header.
    pub fn init(device: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init(device).map(Self::from)
    }

    /// `crypt_init_data_device()`: the header is somewhere else.
    pub fn init_data_device(header: &str, data_device: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init_data_device(header, data_device).map(Self::from)
    }

    /// `crypt_init_by_name()`: an active volume.
    pub fn init_by_name(name: &str) -> Result<Self> {
        let cd = Self::from(sd_crypt::CryptDevice::init_by_name(name)?);
        cd.find_header();
        Ok(cd)
    }

    /// The header of an active volume, if it is on the device below as the UUID of the volume says.
    fn find_header(&self) {
        let uuid = self.base.active_uuid();
        let Some(uuid) = uuid.as_deref().and_then(|u| u.strip_prefix("CRYPT-LUKS2-")) else {
            return;
        };
        let Ok(data) = self.base.data_device() else {
            return;
        };
        // Under dm-integrity there is one more device in between.
        let device = crypt::device_below(&data).unwrap_or(data);
        let mut state = self.state.borrow_mut();
        if let Ok(luks) = Luks2::load(&device, state.locking)
            && uuid.starts_with(&luks.header.uuid.replace('-', ""))
        {
            self.base.set_devices(Some(device.clone()), Some(device));
            state.luks = Some(luks);
        }
    }

    /// `crypt_load()`: reads the header, which has to have this type. `None` is C's `CRYPT_LUKS`, either version of LUKS.
    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        let requested = requested_type.into();
        if requested.is_some_and(|t| t != CRYPT_LUKS2 && t != CRYPT_LUKS1) {
            return self.base.load(requested);
        }
        let device = self.base.metadata_device()?;
        let mut state = self.state.borrow_mut();
        if requested != Some(CRYPT_LUKS1)
            && let Ok(luks) = Luks2::load(&device, state.locking)
        {
            state.luks = Some(luks);
            return Ok(());
        }
        if state.luks.is_none() {
            log_debug!("There is no LUKS header on {}.", device.path());
        }
        Err(Errno::EINVAL)
    }

    /// With a message if it is something else.
    fn luks2(&self) -> Result<RefMut<'_, Luks2>> {
        RefMut::filter_map(self.state.borrow_mut(), |s| s.luks.as_mut()).map_err(|_state| {
            if self.base.header_type().is_none() {
                log_error!("Cannot determine device type. Incompatible activation of device?");
            }
            log_error!("This operation is supported only for LUKS2 device.");
            Errno::EINVAL
        })
    }

    /// `crypt_get_type()`, one of the `CRYPT_*` strings.
    pub fn header_type(&self) -> Option<&'static CStr> {
        if self.state.borrow().luks.is_some() {
            Some(CRYPT_LUKS2)
        } else {
            self.base.header_type()
        }
    }

    /// For a header that is somewhere else.
    pub fn set_data_device(&self, device: &str) -> Result {
        if self.state.borrow().luks.is_none() {
            return self.base.set_data_device(device);
        }
        log_debug!("Setting ciphertext data device to {device}.");
        self.base.set_devices(None, Some(Device::new(device)?));
        Ok(())
    }

    pub fn uuid(&self) -> Option<String> {
        match &self.state.borrow().luks {
            Some(l) => Some(l.header.uuid.clone()),
            None => self.base.uuid(),
        }
    }

    /// `None` if it is one that has no name outside of the kernel.
    fn luks_cipher(&self) -> Option<CipherSpec> {
        self.state
            .borrow()
            .luks
            .as_ref()?
            .cipher()
            .filter(|c| c.has_name())
            .cloned()
    }

    /// Without the mode, `aes`
    pub fn cipher(&self) -> Option<String> {
        if self.state.borrow().luks.is_none() {
            return self.base.cipher();
        }
        self.luks_cipher().map(|c| c.name)
    }

    /// `xts-plain64`
    pub fn cipher_mode(&self) -> Option<String> {
        if self.state.borrow().luks.is_none() {
            return self.base.cipher_mode();
        }
        self.luks_cipher().map(|c| c.mode)
    }

    /// Where the data begins, in units of 512 bytes.
    pub fn data_offset(&self) -> u64 {
        match &self.state.borrow().luks {
            Some(l) => l.data_offset(),
            None => self.base.data_offset(),
        }
    }

    /// `EINVAL` if there is none.
    pub fn volume_key_size(&self) -> Result<usize> {
        let state = self.state.borrow();
        let Some(l) = &state.luks else {
            return self.base.volume_key_size();
        };
        let own = || state.volume_key.as_ref().map(|k| k.len());
        l.volume_key_size().or_else(own).ok_or(Errno::EINVAL)
    }

    /// The volume key, and the slot that the passphrase is for. `EPERM` if it is for none (or not for `keyslot`, unless
    /// that is [`CRYPT_ANY_SLOT`]). For a volume that this context has formatted no passphrase is needed.
    pub fn volume_key_get(&self, keyslot: c_int, passphrase: &[u8]) -> Result<(c_int, Erased)> {
        let state = self.state.borrow();
        let Some(l) = &state.luks else {
            return self.base.volume_key_get(keyslot, passphrase);
        };
        if passphrase.is_empty()
            && let Some(key) = &state.volume_key
        {
            return Ok((0, key.clone()));
        }
        let (slot, key) = l.open(keyslot, passphrase, true).map_err(|e| match e {
            Errno::ENOENT if keyslot != CRYPT_ANY_SLOT => Errno::EINVAL,
            e => e,
        })?;
        Ok((slot.cast_signed(), key))
    }

    /// Returns the slot, a free one for [`CRYPT_ANY_SLOT`].
    pub fn keyslot_add_by_volume_key(
        &self,
        keyslot: c_int,
        volume_key: &[u8],
        passphrase: &[u8],
    ) -> Result<c_int> {
        let pbkdf = self.state.borrow().pbkdf()?;
        self.luks2()?
            .add_keyslot(keyslot, volume_key, passphrase, &pbkdf)
            .map(u32::cast_signed)
    }

    /// [`Self::keyslot_add_by_volume_key`] with the key that is in the context. Returns the key slot.
    pub fn keyslot_add_by_own_volume_key(
        &self,
        volume_key_size: usize,
        passphrase: &[u8],
    ) -> Result<c_int> {
        let key = self.own_key(volume_key_size)?;
        self.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &key, passphrase)
    }

    fn own_key(&self, size: usize) -> Result<Erased> {
        let key = self.state.borrow().volume_key.clone();
        key.filter(|k| k.len() == size).ok_or(Errno::EINVAL)
    }

    pub fn keyslot_destroy(&self, keyslot: c_int) -> Result {
        self.luks2()?.destroy_keyslot(keyslot)
    }

    /// `crypt_keyslot_status()`, one of the `CRYPT_SLOT_*`.
    pub fn keyslot_status(&self, keyslot: c_int) -> c_int {
        let state = self.state.borrow();
        let status = state.luks.as_ref().map(|l| l.keyslot_status(keyslot));
        status.unwrap_or(CRYPT_SLOT_INVALID)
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
            crate::luks2::metadata::KEYSLOTS_MAX.cast_signed()
        } else if header_type == CRYPT_LUKS1 {
            8
        } else {
            -libc::EINVAL
        }
    }

    pub fn token_max(&self, header_type: &CStr) -> c_int {
        if header_type == CRYPT_LUKS2 {
            crate::luks2::metadata::TOKENS_MAX.cast_signed()
        } else {
            -libc::EINVAL
        }
    }

    /// The text of a token, `EINVAL` or `ENOENT` if there is none with this index.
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
        let Some(l) = &state.luks else {
            return (CRYPT_TOKEN_INVALID, None);
        };
        if !(0..self.token_max(CRYPT_LUKS2)).contains(&token) {
            return (CRYPT_TOKEN_INVALID, None);
        }
        let Some(kind) = l.token_type(token) else {
            return (CRYPT_TOKEN_INACTIVE, None);
        };
        let status = match (kind.starts_with("luks2-"), token::is_known(kind)) {
            (true, true) => CRYPT_TOKEN_INTERNAL,
            (true, false) => CRYPT_TOKEN_INTERNAL_UNKNOWN,
            (false, true) => CRYPT_TOKEN_EXTERNAL,
            (false, false) => CRYPT_TOKEN_EXTERNAL_UNKNOWN,
        };
        (status, Some(kind.to_owned()))
    }

    /// Has the plugins try all tokens, or those of one type. Returns the slot, `ENOANO` if it takes a PIN or another one.
    ///
    /// # Safety
    /// `usrptr` is what the plugin for this type expects, or NULL.
    pub unsafe fn activate_by_token_pin(
        &self,
        name: &str,
        token_type: Option<&CStr>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
        flags: u32,
    ) -> Result<c_int> {
        let kind = token_type
            .map(|t| t.to_str().map_err(|_e| Errno::EINVAL))
            .transpose()?;
        let state = self.state.borrow();
        let Some(l) = &state.luks else {
            return Err(Errno::EINVAL);
        };
        check_free(&dm()?, name)?;
        // SAFETY: as the caller says.
        let (slot, key) = unsafe { l.open_by_token(kind, pin, usrptr) }?;
        self.activate_luks2(&state, Some(name), &key, flags)?;
        Ok(slot.cast_signed())
    }

    /// Without a name the key is only checked. Returns the slot.
    pub fn activate_by_passphrase(
        &self,
        name: Option<&str>,
        keyslot: c_int,
        passphrase: &[u8],
        flags: u32,
    ) -> Result<c_int> {
        if self.base.header_type().is_some() {
            return self
                .base
                .activate_by_passphrase(name, keyslot, passphrase, flags);
        }
        if let Some(name) = name {
            check_free(&dm()?, name)?;
            self.check_overlap(&self.state.borrow())?;
        }
        let (slot, key) = self.luks2()?.open(keyslot, passphrase, false)?;
        self.activate_luks2(&self.state.borrow(), name, &key, flags)?;
        Ok(slot.cast_signed())
    }

    /// Without a name the key is only checked.
    pub fn activate_by_volume_key(
        &self,
        name: Option<&str>,
        volume_key: &[u8],
        flags: u32,
    ) -> Result {
        let state = self.state.borrow();
        let Some(l) = &state.luks else {
            return self.base.activate_by_volume_key(name, volume_key, flags);
        };
        if let Some(name) = name {
            check_free(&dm()?, name)?;
        }
        if volume_key.is_empty() {
            return Err(Errno::ENOENT);
        }
        l.verify_volume_key(volume_key)?;
        self.activate_luks2(&state, name, volume_key, flags)
    }

    /// A header for data that begins at once cannot be on the same device.
    fn check_overlap(&self, state: &State) -> Result {
        if let Some(l) = &state.luks
            && l.data_offset() == 0
            && self.base.data_device()?.is_same(l.device())
        {
            log_error!("Device header overlaps with data area.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// The key has been checked. Without a name it only goes to where it is wanted besides the volume.
    fn activate_luks2(&self, state: &State, name: Option<&str>, key: &[u8], flags: u32) -> Result {
        let l = state.luks.as_ref().ok_or(Errno::EINVAL)?;
        if let Some(name) = name {
            self.check_overlap(state)?;
            let mapping = l.mapping(self.base.key_in_keyring())?;
            let flags = flags | l.persistent_flags();
            self.base.activate_mapping(name, &mapping, key, flags)?;
        } else if flags & CRYPT_ACTIVATE_KEYRING_KEY != 0 {
            let uuid = Some(l.header.uuid.as_str());
            self.base
                .load_key(uuid, l.key_description().as_deref(), key)?;
        }
        if let Some(link) = &state.link {
            let ring = parse_keyring(&link.keyring)?;
            update_or_add_key(&link.kind, &link.description, key, ring).map_err(|e| {
                log_error!("Could not put the volume key into the keyring that was asked for.");
                log_debug_errno!(e, "Failed to add the key {}", link.description);
                Errno::EINVAL
            })?;
        }
        Ok(())
    }

    /// Before formatting. 0 leaves the size as it is by default.
    pub fn set_metadata_size(&self, metadata_size: u64, keyslots_size: u64) -> Result {
        if metadata_size != 0 && !crate::luks2::header::HEADER_SIZES.contains(&metadata_size)
            || !keyslots_size.is_multiple_of(4096)
        {
            return Err(Errno::EINVAL);
        }
        let mut state = self.state.borrow_mut();
        state.metadata_size = metadata_size;
        state.keyslots_size = keyslots_size;
        Ok(())
    }

    /// Before formatting, in sectors of 512 bytes.
    pub fn set_data_offset(&self, data_offset: u64) -> Result {
        if !data_offset.is_multiple_of(8) {
            log_error!("Data offset is not multiple of 4096 bytes.");
            return Err(Errno::EINVAL);
        }
        self.state.borrow_mut().data_offset = Some(data_offset);
        Ok(())
    }

    pub fn metadata_locking(&self, enable: bool) -> Result {
        let mut state = self.state.borrow_mut();
        state.locking = enable;
        if let Some(l) = &mut state.luks {
            l.locking = enable;
        }
        Ok(())
    }

    /// For the key slots that are added from now on.
    pub fn set_pbkdf_type(&self, pbkdf: &PbkdfType) -> Result {
        self.state.borrow_mut().pbkdf = Some(Pbkdf::new(pbkdf)?);
        Ok(())
    }

    /// `cryptsetup_set_minimal_pbkdf()`, for keys that have high entropy already.
    pub fn set_minimal_pbkdf(&self) -> Result {
        self.set_pbkdf_type(&PbkdfType {
            kind: c"pbkdf2".to_owned(),
            hash: c"sha512".to_owned(),
            time_ms: 0,
            iterations: crate::pbkdf::PBKDF2_MIN_ITERATIONS,
            max_memory_kb: 0,
            parallel_threads: 0,
            flags: CRYPT_PBKDF_NO_BENCHMARK,
        })
    }

    /// The library's own parameters, including a benchmark, for "argon2id" or "pbkdf2". `EOPNOTSUPP` if it has none.
    pub fn set_default_pbkdf_type(&self, kind: &CStr) -> Result {
        let kind = kind.to_str().unwrap_or_default();
        let pbkdf = Pbkdf::default_for(kind).ok_or(Errno::EOPNOTSUPP)?;
        self.state.borrow_mut().pbkdf = Some(pbkdf);
        Ok(())
    }

    /// `crypt_format()` for `CRYPT_LUKS2`: writes a header without key slots.
    pub fn format_luks2(&self, f: &Luks2Format<'_>) -> Result {
        if let Some(pbkdf) = f.pbkdf {
            self.set_pbkdf_type(pbkdf)?;
        }
        let new_uuid = sd_basic::id128::sd_id128_randomize().to_uuid_string();
        self.format(&NewVolume {
            cipher: CipherSpec::new(f.cipher, f.cipher_mode),
            key: f.volume_key,
            uuid: f.uuid.unwrap_or(&new_uuid),
            label: f.label.unwrap_or_default(),
            subsystem: f.subsystem.unwrap_or_default(),
            sector_size: f.sector_size,
            integrity: None,
            pbkdf: None,
            metadata_size: 0,
            keyslots_size: 0,
            data_offset: None,
        })
    }

    /// `crypt_format()` with AES-XTS and a new volume key.
    pub fn format_luks2_new_key(&self, f: &Luks2NewKey<'_>) -> Result {
        if let Some(path) = f.data_device {
            self.base.set_devices(None, Some(Device::new(path)?));
        }
        let key = Erased::from(crypto_random_bytes_allocate_iovec(f.volume_key_size)?);
        self.format(&NewVolume {
            cipher: CipherSpec::new("aes", "xts-plain64"),
            key: &key,
            uuid: f.uuid,
            label: f.label,
            subsystem: "",
            sector_size: f.sector_size,
            integrity: f.integrity,
            pbkdf: None,
            metadata_size: 0,
            keyslots_size: 0,
            data_offset: None,
        })
    }

    fn format(&self, new: &NewVolume<'_>) -> Result {
        let mut state = self.state.borrow_mut();
        if state.luks.is_some() || self.base.header_type().is_some() {
            log_debug!("There is a volume in this context already.");
            return Err(Errno::EINVAL);
        }
        let new = NewVolume {
            cipher: new.cipher.clone(),
            pbkdf: state.pbkdf,
            metadata_size: state.metadata_size,
            keyslots_size: state.keyslots_size,
            data_offset: state.data_offset,
            ..*new
        };
        let luks = Luks2::format(
            &self.base.metadata_device()?,
            &self.base.data_device()?,
            &new,
            state.locking,
        )?;
        state.luks = Some(luks);
        state.volume_key = Some(Erased::from(new.key.to_vec()));
        Ok(())
    }

    /// The `CRYPT_ACTIVATE_*` flags stored in the header.
    pub fn persistent_activation_flags(&self) -> Result<u32> {
        Ok(self.luks2()?.persistent_flags())
    }

    pub fn set_persistent_activation_flags(&self, flags: u32) -> Result {
        self.luks2()?.set_persistent_flags(flags)
    }

    /// [`Self::activate_by_volume_key`] with the key that is in the context.
    pub fn activate_by_own_volume_key(
        &self,
        name: &str,
        volume_key_size: usize,
        flags: u32,
    ) -> Result {
        let key = self.own_key(volume_key_size).map_err(|_e| Errno::ENOENT)?;
        self.activate_by_volume_key(Some(name), &key, flags)
    }

    /// `crypt_header_restore()` of a LUKS2 header.
    pub fn header_restore(&self, backup_file: &str) -> Result {
        let mut state = self.state.borrow_mut();
        let backup = Device::new(backup_file)?;
        let luks = Luks2::restore(&self.base.metadata_device()?, &backup, state.locking)?;
        state.luks = Some(luks);
        Ok(())
    }

    /// Where the volume key is linked to when the volume is activated.
    pub fn set_keyring_to_link(
        &self,
        key_description: &str,
        key_type: Option<&str>,
        keyring: Option<&str>,
    ) -> Result {
        let kind = key_type.unwrap_or("user");
        let keyring = keyring.ok_or(Errno::EINVAL)?;
        if !matches!(kind, "user" | "logon") {
            return Err(Errno::EINVAL);
        }
        parse_keyring(keyring).inspect_err(|_e| {
            log_error!("Could not find keyring described by \"{keyring}\".");
        })?;
        self.state.borrow_mut().link = Some(Link {
            kind: kind.to_owned(),
            description: key_description.to_owned(),
            keyring: keyring.to_owned(),
        });
        Ok(())
    }

    /// `crypt_resize()` of an active device to so many sectors, or to what the device below has if that is 0.
    pub fn resize(&self, name: &str, new_size: u64) -> Result {
        if let Some(l) = &self.state.borrow().luks {
            l.check_requirements()?;
        }
        self.base.resize(name, new_size)
    }

    /// The data blocks until the volume is resumed, and the key is wiped from memory.
    pub fn suspend(&self, name: &str) -> Result {
        self.luks2()?.check_requirements()?;
        crypt::suspend(name)
    }

    pub fn resume_by_volume_key(&self, name: &str, volume_key: &[u8]) -> Result {
        let state = self.state.borrow();
        let Some(l) = &state.luks else {
            return Err(Errno::EINVAL);
        };
        l.check_requirements()?;
        l.verify_volume_key(volume_key).inspect_err(|e| {
            if *e == Errno::EPERM {
                log_error!("Volume key does not match the volume.");
            }
        })?;
        let description = l.key_description().filter(|_| self.base.key_in_keyring());
        let uuid = Some(l.header.uuid.as_str());
        self.base
            .resume(name, uuid, description.as_deref(), volume_key)
    }
}

impl State {
    fn pbkdf(&self) -> Result<Pbkdf> {
        match self.pbkdf {
            Some(p) => Ok(p),
            None => Pbkdf::default_for("argon2id").ok_or(Errno::EOPNOTSUPP),
        }
    }
}
