//! The interface of [`super::libcryptsetup`] with `sd-crypt`, for `$SYSTEMD_OPTION_CRYPTSETUP=rust`. There is no LUKS and there are no plain
//! volumes: whatever is only for these fails with a message.

use std::ffi::{CStr, c_int, c_void};

pub use sd_crypt::crypt_deactivate_by_name;

use sd_basic::cryptsetup_params::*;
use sd_basic::{Errno, Result, log_error};

/// There is nothing to load.
pub fn dlopen_cryptsetup(_log_level: i32) -> Result {
    Ok(())
}

pub fn crypt_token_has_external_path() -> bool {
    false
}

fn missing<T>(what: &str) -> Result<T> {
    log_error!("{what} are not supported, this systemd was built without libcryptsetup.");
    Err(Errno::EOPNOTSUPP)
}

fn no_luks<T>() -> Result<T> {
    missing("LUKS volumes")
}

/// What `sd-crypt` has, and errors for all the rest.
pub struct CryptDevice(sd_crypt::CryptDevice);

impl std::ops::Deref for CryptDevice {
    type Target = sd_crypt::CryptDevice;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl CryptDevice {
    pub fn init(device: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init(device).map(Self)
    }

    pub fn init_data_device(header: &str, data_device: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init_data_device(header, data_device).map(Self)
    }

    pub fn init_by_name(name: &str) -> Result<Self> {
        sd_crypt::CryptDevice::init_by_name(name).map(Self)
    }

    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        match requested_type.into() {
            None => no_luks(),
            Some(t) if t == CRYPT_LUKS1 || t == CRYPT_LUKS2 => no_luks(),
            other => self.0.load(other),
        }
    }

    // Somebody names these two by the path of this type.

    pub fn cipher(&self) -> Option<String> {
        self.0.cipher()
    }

    pub fn cipher_mode(&self) -> Option<String> {
        self.0.cipher_mode()
    }

    pub fn format_plain(&self, _p: &PlainParams<'_>) -> Result {
        missing("Plain volumes")
    }

    pub fn format_luks2(&self, _f: &Luks2Format<'_>) -> Result {
        no_luks()
    }

    pub fn format_luks2_new_key(&self, _f: &Luks2NewKey<'_>) -> Result {
        no_luks()
    }

    pub fn header_restore(&self, _backup_file: &str) -> Result {
        no_luks()
    }

    pub fn reencrypt_init_encrypt(
        &self,
        _passphrase: &[u8],
        _f: &Luks2NewKey<'_>,
        _data_shift: u64,
        _initialize_only: bool,
    ) -> Result {
        no_luks()
    }

    pub fn reencrypt_run(&self) -> Result {
        no_luks()
    }

    // How a volume would be formatted that cannot be formatted

    pub fn set_metadata_size(&self, _metadata_size: u64, _keyslots_size: u64) -> Result {
        no_luks()
    }

    pub fn set_data_offset(&self, _data_offset: u64) -> Result {
        no_luks()
    }

    pub fn metadata_locking(&self, _enable: bool) -> Result {
        no_luks()
    }

    pub fn set_pbkdf_type(&self, _pbkdf: &PbkdfType) -> Result {
        no_luks()
    }

    pub fn set_minimal_pbkdf(&self) -> Result {
        no_luks()
    }

    pub fn set_default_pbkdf_type(&self, _kind: &CStr) -> Result {
        no_luks()
    }

    // Key slots and tokens, of which no other volume has any

    pub fn keyslot_add_by_volume_key(
        &self,
        _keyslot: c_int,
        _volume_key: &[u8],
        _passphrase: &[u8],
    ) -> Result<c_int> {
        no_luks()
    }

    pub fn keyslot_add_by_own_volume_key(
        &self,
        _volume_key_size: usize,
        _passphrase: &[u8],
    ) -> Result<c_int> {
        no_luks()
    }

    pub fn keyslot_destroy(&self, _keyslot: c_int) -> Result {
        no_luks()
    }

    pub fn keyslot_status(&self, _keyslot: c_int) -> c_int {
        CRYPT_SLOT_INVALID
    }

    pub fn keyslot_is_active(&self, _keyslot: c_int) -> bool {
        false
    }

    pub fn keyslot_max(&self, _header_type: &CStr) -> c_int {
        -libc::EINVAL
    }

    pub fn token_max(&self, _header_type: &CStr) -> c_int {
        -libc::EINVAL
    }

    pub fn token_status(&self, _token: c_int) -> (c_int, Option<String>) {
        (CRYPT_TOKEN_INVALID, None)
    }

    pub fn token_json_get(&self, _token: c_int) -> Result<String> {
        no_luks()
    }

    pub fn token_json_set(&self, _token: c_int, _json: Option<&str>) -> Result<c_int> {
        no_luks()
    }

    /// # Safety
    /// None is needed here, but with libcryptsetup.
    pub unsafe fn activate_by_token_pin(
        &self,
        _name: &str,
        _token_type: Option<&CStr>,
        _pin: Option<&[u8]>,
        _usrptr: *mut c_void,
        _flags: u32,
    ) -> Result<c_int> {
        no_luks()
    }

    pub fn activate_by_own_volume_key(
        &self,
        _name: &str,
        _volume_key_size: usize,
        _flags: u32,
    ) -> Result {
        no_luks()
    }

    pub fn persistent_activation_flags(&self) -> Result<u32> {
        no_luks()
    }

    pub fn set_persistent_activation_flags(&self, _flags: u32) -> Result {
        no_luks()
    }

    pub fn set_keyring_to_link(
        &self,
        _key_description: &str,
        _key_type: Option<&str>,
        _keyring: Option<&str>,
    ) -> Result {
        no_luks()
    }

    pub fn suspend(&self, _name: &str) -> Result {
        no_luks()
    }

    pub fn resume_by_volume_key(&self, _name: &str, _volume_key: &[u8]) -> Result {
        no_luks()
    }
}
