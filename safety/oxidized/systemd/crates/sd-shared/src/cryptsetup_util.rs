//! `src/shared/cryptsetup-util.c`: libcryptsetup, loaded at run time.
//!
//! [`CryptDevice`] has the calls that programs need so far. For another one add a method here: the function is
//! probably in [`LibCryptsetup`] already.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::Once;

use sd_basic::env_util::secure_getenv;
use sd_basic::escape::xescape;
use sd_basic::hexdecoct::hexmem;
use sd_basic::hmac::hmac_sha256;
use sd_basic::log::{
    LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LogTarget, log_get_max_level, log_get_target,
    log_set_max_level, log_set_target_and_open,
};
use sd_basic::memory_util::Erased;
use sd_basic::{
    Errno, Result, dlsym_table, log_debug, log_debug_errno, log_error, log_full,
    log_full_errno_field,
};
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};

/// `struct crypt_device`
#[allow(non_camel_case_types)]
pub enum crypt_device {}

pub const CRYPT_LOG_NORMAL: c_int = 0;
pub const CRYPT_LOG_ERROR: c_int = 1;
pub const CRYPT_LOG_VERBOSE: c_int = 2;
pub const CRYPT_LOG_DEBUG: c_int = -1;
const CRYPT_DEBUG_ALL: c_int = -1;
const CRYPT_DEBUG_NONE: c_int = 0;

pub const CRYPT_PLAIN: &CStr = c"PLAIN";
pub const CRYPT_LUKS1: &CStr = c"LUKS1";
pub const CRYPT_LUKS2: &CStr = c"LUKS2";
pub const CRYPT_VERITY: &CStr = c"VERITY";
pub const CRYPT_TCRYPT: &CStr = c"TCRYPT";
pub const CRYPT_INTEGRITY: &CStr = c"INTEGRITY";
pub const CRYPT_BITLK: &CStr = c"BITLK";
pub const CRYPT_FVAULT2: &CStr = c"FVAULT2";

pub const CRYPT_ANY_SLOT: c_int = -1;
pub const CRYPT_ANY_TOKEN: c_int = -1;

pub const CRYPT_ACTIVATE_READONLY: u32 = 1 << 0;
pub const CRYPT_ACTIVATE_ALLOW_DISCARDS: u32 = 1 << 3;
/// Load the volume key into the keyring of the thread. Without a name, that is all.
pub const CRYPT_ACTIVATE_KEYRING_KEY: u32 = 1 << 11;
pub const CRYPT_DEACTIVATE_DEFERRED: u32 = 1 << 0;

/// The results of `crypt_keyslot_status()`
pub const CRYPT_SLOT_INVALID: c_int = 0;
pub const CRYPT_SLOT_INACTIVE: c_int = 1;
pub const CRYPT_SLOT_ACTIVE: c_int = 2;
pub const CRYPT_SLOT_ACTIVE_LAST: c_int = 3;
pub const CRYPT_SLOT_UNBOUND: c_int = 4;

/// The results of `crypt_token_status()`
pub const CRYPT_TOKEN_INVALID: c_int = 0;
pub const CRYPT_TOKEN_INACTIVE: c_int = 1;
pub const CRYPT_TOKEN_INTERNAL: c_int = 2;
pub const CRYPT_TOKEN_INTERNAL_UNKNOWN: c_int = 3;
pub const CRYPT_TOKEN_EXTERNAL: c_int = 4;
pub const CRYPT_TOKEN_EXTERNAL_UNKNOWN: c_int = 5;

pub const CRYPT_PBKDF_NO_BENCHMARK: u32 = 1 << 1;

/// `struct crypt_pbkdf_type`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CryptPbkdfType {
    pub kind: *const c_char,
    pub hash: *const c_char,
    pub time_ms: u32,
    pub iterations: u32,
    pub max_memory_kb: u32,
    pub parallel_threads: u32,
    pub flags: u32,
}

/// A [`CryptPbkdfType`] that owns its strings.
#[derive(Clone, Debug)]
pub struct PbkdfType {
    pub kind: CString,
    pub hash: CString,
    pub time_ms: u32,
    pub iterations: u32,
    pub max_memory_kb: u32,
    pub parallel_threads: u32,
    pub flags: u32,
}

impl PbkdfType {
    fn as_c(&self) -> CryptPbkdfType {
        CryptPbkdfType {
            kind: self.kind.as_ptr(),
            hash: self.hash.as_ptr(),
            time_ms: self.time_ms,
            iterations: self.iterations,
            max_memory_kb: self.max_memory_kb,
            parallel_threads: self.parallel_threads,
            flags: self.flags,
        }
    }
}

/// `struct crypt_params_luks2`
#[repr(C)]
struct CryptParamsLuks2 {
    pbkdf: *const CryptPbkdfType,
    integrity: *const c_char,
    integrity_params: *const c_void,
    data_alignment: usize,
    data_device: *const c_char,
    sector_size: u32,
    label: *const c_char,
    subsystem: *const c_char,
}

/// What [`CryptDevice::format_luks2()`] makes.
#[derive(Clone, Copy, Debug)]
pub struct Luks2Format<'a> {
    pub cipher: &'a str,
    pub cipher_mode: &'a str,
    pub uuid: Option<&'a str>,
    pub volume_key: &'a [u8],
    pub pbkdf: Option<&'a PbkdfType>,
    /// 0 leaves it to the library.
    pub sector_size: u32,
    pub label: Option<&'a str>,
    pub subsystem: Option<&'a str>,
}

type LogCallback = unsafe extern "C" fn(c_int, *const c_char, *mut c_void);
type Progress = unsafe extern "C" fn(u64, u64, *mut c_void) -> c_int;
type Cd = *mut crypt_device;
type Str = *const c_char;

dlsym_table! {
    /// The functions of `libcryptsetup.h` that upstream uses. A `*const c_void` is a structure that has no declaration
    /// here yet.
    pub struct LibCryptsetup("libcryptsetup.so.12") {
        crypt_activate_by_passphrase: fn(Cd, Str, c_int, Str, usize, u32) -> c_int,
        crypt_activate_by_signed_key: fn(Cd, Str, Str, usize, Str, usize, u32) -> c_int,
        crypt_activate_by_token_pin: fn(Cd, Str, Str, c_int, Str, usize, *mut c_void, u32) -> c_int,
        crypt_activate_by_volume_key: fn(Cd, Str, Str, usize, u32) -> c_int,
        crypt_deactivate: fn(Cd, Str) -> c_int,
        crypt_deactivate_by_name: fn(Cd, Str, u32) -> c_int,
        crypt_format: fn(Cd, Str, Str, Str, Str, Str, usize, *mut c_void) -> c_int,
        crypt_free: fn(Cd),
        crypt_get_cipher: fn(Cd) -> Str,
        crypt_get_cipher_mode: fn(Cd) -> Str,
        crypt_get_data_offset: fn(Cd) -> u64,
        crypt_get_device_name: fn(Cd) -> Str,
        crypt_get_dir: fn() -> Str,
        crypt_get_integrity_info: fn(Cd, *mut c_void) -> c_int,
        crypt_get_pbkdf_type_params: fn(Str) -> *const CryptPbkdfType,
        crypt_get_type: fn(Cd) -> Str,
        crypt_get_uuid: fn(Cd) -> Str,
        crypt_get_verity_info: fn(Cd, *mut c_void) -> c_int,
        crypt_get_volume_key_size: fn(Cd) -> c_int,
        crypt_header_restore: fn(Cd, Str, Str) -> c_int,
        crypt_init: fn(*mut Cd, Str) -> c_int,
        crypt_init_by_name: fn(*mut Cd, Str) -> c_int,
        crypt_init_data_device: fn(*mut Cd, Str, Str) -> c_int,
        crypt_keyslot_add_by_volume_key: fn(Cd, c_int, Str, usize, Str, usize) -> c_int,
        crypt_keyslot_destroy: fn(Cd, c_int) -> c_int,
        crypt_keyslot_max: fn(Str) -> c_int,
        crypt_keyslot_status: fn(Cd, c_int) -> c_int,
        crypt_load: fn(Cd, Str, *mut c_void) -> c_int,
        crypt_logf: fn(Cd, c_int, Str; ...),
        crypt_metadata_locking: fn(Cd, c_int) -> c_int,
        crypt_persistent_flags_get: fn(Cd, c_int, *mut u32) -> c_int,
        crypt_persistent_flags_set: fn(Cd, c_int, u32) -> c_int,
        crypt_reencrypt_init_by_passphrase:
            fn(Cd, Str, Str, usize, c_int, c_int, Str, Str, *const c_void) -> c_int,
        crypt_reencrypt_run: fn(Cd, Option<Progress>, *mut c_void) -> c_int,
        crypt_resize: fn(Cd, Str, u64) -> c_int,
        crypt_resume_by_volume_key: fn(Cd, Str, Str, usize) -> c_int,
        crypt_set_data_device: fn(Cd, Str) -> c_int,
        crypt_set_data_offset: fn(Cd, u64) -> c_int,
        crypt_set_debug_level: fn(c_int),
        crypt_set_log_callback: fn(Cd, Option<LogCallback>, *mut c_void),
        crypt_set_metadata_size: fn(Cd, u64, u64) -> c_int,
        crypt_set_pbkdf_type: fn(Cd, *const CryptPbkdfType) -> c_int,
        crypt_status: fn(Cd, Str) -> c_int,
        crypt_suspend: fn(Cd, Str) -> c_int,
        crypt_token_external_path: fn() -> Str,
        crypt_token_json_get: fn(Cd, c_int, *mut Str) -> c_int,
        crypt_token_json_set: fn(Cd, c_int, Str) -> c_int,
        crypt_token_max: fn(Str) -> c_int,
        crypt_token_status: fn(Cd, c_int, *mut Str) -> c_int,
        crypt_volume_key_get: fn(Cd, c_int, *mut c_char, *mut usize, Str, usize) -> c_int,
        crypt_volume_key_keyring: fn(Cd, c_int) -> c_int,
        crypt_wipe: fn(Cd, Str, c_int, u64, u64, usize, u32, Option<Progress>, *mut c_void) -> c_int,
    }
}

dlsym_table! {
    /// Since version 2.7
    pub struct LibCryptsetup27("libcryptsetup.so.12") {
        crypt_set_keyring_to_link: fn(Cd, Str, Str, Str, Str) -> c_int,
        crypt_token_set_external_path: fn(Str) -> c_int,
    }
}

unsafe extern "C" fn cryptsetup_log_glue(level: c_int, msg: *const c_char, _: *mut c_void) {
    let level = match level {
        CRYPT_LOG_NORMAL => LOG_NOTICE,
        CRYPT_LOG_ERROR => LOG_ERR,
        CRYPT_LOG_VERBOSE => LOG_INFO,
        CRYPT_LOG_DEBUG => LOG_DEBUG,
        _ => {
            log_error!("Unknown libcryptsetup log level: {level}");
            LOG_ERR
        }
    };
    if !msg.is_null() {
        // SAFETY: the library passes a string.
        let msg = unsafe { CStr::from_ptr(msg) };
        log_full!(level, "{}", msg.to_string_lossy().trim_end_matches('\n'));
    }
}

/// Upstream shares the log settings of a program with its token plugins, since both use libsystemd-shared. Ours have a copy each. So
/// the programs export this function, which takes an option for the linker (crates/cryptsetup/build.rs), and the plugins call it.
#[unsafe(no_mangle)]
extern "C" fn systemd_share_log_settings(take: extern "C" fn(c_int, *const u8, usize)) {
    let target = log_get_target().as_str();
    take(log_get_max_level(), target.as_ptr(), target.len());
}

extern "C" fn take_log_settings(max_level: c_int, target: *const u8, size: usize) {
    log_set_max_level(max_level);
    // SAFETY: the function above passes a string.
    let target = unsafe { std::slice::from_raw_parts(target, size) };
    if let Some(target) = str::from_utf8(target).ok().and_then(LogTarget::from_string) {
        log_set_target_and_open(target);
    }
}

/// Without effect in the program itself, and if it is not ours.
fn take_log_settings_of_program() {
    type Share = extern "C" fn(extern "C" fn(c_int, *const u8, usize));
    // SAFETY: the name is a string.
    let share = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"systemd_share_log_settings".as_ptr()) };
    if !share.is_null() && share != systemd_share_log_settings as *mut c_void {
        // SAFETY: only our programs have a function of that name, and it is the one above.
        let share = unsafe { std::mem::transmute::<*mut c_void, Share>(share) };
        share(take_log_settings);
    }
}

fn enable_logging(lib: &LibCryptsetup, cd: Cd) {
    let level = if log_get_max_level() >= LOG_DEBUG {
        CRYPT_DEBUG_ALL
    } else {
        CRYPT_DEBUG_NONE
    };
    // SAFETY: the context is valid or null, which stands for the default of all contexts, and the callback has no
    // use for its last argument.
    unsafe { (lib.crypt_set_log_callback)(cd, Some(cryptsetup_log_glue), null_mut()) };
    // SAFETY: this only sets a variable of the library.
    unsafe { (lib.crypt_set_debug_level)(level) };
}

/// Loads the library. It logs like we do from then on.
pub fn dlopen_cryptsetup(log_level: i32) -> Result<&'static LibCryptsetup> {
    static ONCE: Once = Once::new();
    let lib = LibCryptsetup::get(log_level)?;
    ONCE.call_once(|| {
        take_log_settings_of_program();
        enable_logging(lib, null_mut());
        if let Some(e) = secure_getenv("SYSTEMD_CRYPTSETUP_TOKEN_PATH") {
            let (Ok(l), Ok(path)) = (LibCryptsetup27::get(LOG_DEBUG), CString::new(e.as_str())) else {
                log_debug!(
                    "Loaded libcryptsetup does not support setting the external token path, not setting it to '{e}'."
                );
                return;
            };
            // SAFETY: the path is a string, which the library copies.
            if let Err(e2) = check(unsafe { (l.crypt_token_set_external_path)(path.as_ptr()) }) {
                log_debug_errno!(e2, "Failed to set the libcryptsetup external token path to '{e}', ignoring");
            }
        }
    });
    Ok(lib)
}

fn check(r: c_int) -> Result<c_int> {
    if r < 0 {
        Err(Errno::from_raw(-r))
    } else {
        Ok(r)
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

fn or_null(s: Option<&CString>) -> *const c_char {
    s.map_or(null(), |s| s.as_ptr())
}

/// A `struct crypt_device`, freed when dropped. It logs with our functions.
pub struct CryptDevice {
    cd: NonNull<crypt_device>,
    lib: &'static LibCryptsetup,
}

impl Drop for CryptDevice {
    fn drop(&mut self) {
        // SAFETY: the context is ours, and not used again.
        unsafe { (self.lib.crypt_free)(self.cd.as_ptr()) }
    }
}

impl CryptDevice {
    fn new(init: impl FnOnce(&LibCryptsetup, *mut Cd) -> c_int) -> Result<Self> {
        let lib = dlopen_cryptsetup(LOG_DEBUG)?;
        let mut cd = null_mut();
        check(init(lib, &raw mut cd))?;
        let cd = NonNull::new(cd).ok_or(Errno::ENOMEM)?;
        enable_logging(lib, cd.as_ptr());
        Ok(Self { cd, lib })
    }

    /// `crypt_init()`: a block device or a regular file with a header.
    pub fn init(device: &str) -> Result<Self> {
        let device = cstring(device)?;
        // SAFETY: the pointers are valid during the call.
        Self::new(|lib, cd| unsafe { (lib.crypt_init)(cd, device.as_ptr()) })
    }

    /// `crypt_init_data_device()`: the header is somewhere else.
    pub fn init_data_device(header: &str, data_device: &str) -> Result<Self> {
        let (header, data) = (cstring(header)?, cstring(data_device)?);
        // SAFETY: the pointers are valid during the call.
        Self::new(|lib, cd| unsafe {
            (lib.crypt_init_data_device)(cd, header.as_ptr(), data.as_ptr())
        })
    }

    /// `crypt_init_by_name()`: an active volume.
    pub fn init_by_name(name: &str) -> Result<Self> {
        let name = cstring(name)?;
        // SAFETY: the pointers are valid during the call.
        Self::new(|lib, cd| unsafe { (lib.crypt_init_by_name)(cd, name.as_ptr()) })
    }

    /// For functions of the library that have no method here.
    pub fn as_ptr(&self) -> *mut crypt_device {
        self.cd.as_ptr()
    }

    pub fn library(&self) -> &'static LibCryptsetup {
        self.lib
    }

    /// `crypt_load()`: reads the header, which has to have this type. `None` is C's `CRYPT_LUKS`, either version of LUKS.
    pub fn load<'a>(&self, requested_type: impl Into<Option<&'a CStr>>) -> Result {
        let requested_type = requested_type.into().map_or(null(), CStr::as_ptr);
        // SAFETY: the context and the string are valid, and no parameters are allowed.
        check(unsafe { (self.lib.crypt_load)(self.cd.as_ptr(), requested_type, null_mut()) })
            .map(drop)
    }

    fn c_string(&self, f: unsafe extern "C" fn(Cd) -> Str) -> Option<&CStr> {
        // SAFETY: a valid context is all that the functions of this type want.
        let s = unsafe { f(self.cd.as_ptr()) };
        // SAFETY: the string belongs to the context, which lives as long as the result.
        (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) })
    }

    fn string(&self, f: unsafe extern "C" fn(Cd) -> Str) -> Option<&str> {
        self.c_string(f)?.to_str().ok()
    }

    pub fn uuid(&self) -> Option<&str> {
        self.string(self.lib.crypt_get_uuid)
    }

    pub fn cipher(&self) -> Option<&str> {
        self.string(self.lib.crypt_get_cipher)
    }

    pub fn cipher_mode(&self) -> Option<&str> {
        self.string(self.lib.crypt_get_cipher_mode)
    }

    /// `crypt_get_type()`, one of the `CRYPT_*` strings.
    pub fn header_type(&self) -> Option<&CStr> {
        self.c_string(self.lib.crypt_get_type)
    }

    /// Where the data begins, in units of 512 bytes.
    pub fn data_offset(&self) -> u64 {
        // SAFETY: the context is valid.
        unsafe { (self.lib.crypt_get_data_offset)(self.cd.as_ptr()) }
    }

    pub fn device_name(&self) -> Option<&str> {
        self.string(self.lib.crypt_get_device_name)
    }

    /// `EINVAL` if there is none.
    pub fn volume_key_size(&self) -> Result<usize> {
        // SAFETY: the context is valid.
        let size = unsafe { (self.lib.crypt_get_volume_key_size)(self.cd.as_ptr()) };
        usize::try_from(size)
            .ok()
            .filter(|s| *s > 0)
            .ok_or(Errno::EINVAL)
    }

    /// The volume key, and the slot that the passphrase is for. `EPERM` if it is for none (or not for `keyslot`, unless
    /// that is [`CRYPT_ANY_SLOT`]).
    pub fn volume_key_get(&self, keyslot: c_int, passphrase: &[u8]) -> Result<(c_int, Erased)> {
        let mut size = self.volume_key_size()?;
        let mut key = Erased::from(vec![0; size]);
        // SAFETY: the context is valid, and the sizes are those of the buffers.
        let r = unsafe {
            (self.lib.crypt_volume_key_get)(
                self.cd.as_ptr(),
                keyslot,
                key.as_mut_ptr().cast(),
                &raw mut size,
                passphrase.as_ptr().cast(),
                passphrase.len(),
            )
        };
        let slot = check(r)?;
        if size < key.len() {
            key = Erased::from(key[..size].to_vec());
        }
        Ok((slot, key))
    }

    /// Returns the slot, a free one for [`CRYPT_ANY_SLOT`].
    pub fn keyslot_add_by_volume_key(
        &self,
        keyslot: c_int,
        volume_key: &[u8],
        passphrase: &[u8],
    ) -> Result<c_int> {
        // SAFETY: the context is valid, and the sizes are those of the slices.
        check(unsafe {
            (self.lib.crypt_keyslot_add_by_volume_key)(
                self.cd.as_ptr(),
                keyslot,
                volume_key.as_ptr().cast(),
                volume_key.len(),
                passphrase.as_ptr().cast(),
                passphrase.len(),
            )
        })
    }

    pub fn keyslot_destroy(&self, keyslot: c_int) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.crypt_keyslot_destroy)(self.cd.as_ptr(), keyslot) }).map(drop)
    }

    /// `crypt_keyslot_status()`, one of the `CRYPT_SLOT_*`.
    pub fn keyslot_status(&self, keyslot: c_int) -> c_int {
        // SAFETY: the context is valid.
        unsafe { (self.lib.crypt_keyslot_status)(self.cd.as_ptr(), keyslot) }
    }

    /// Whether there is a key in it for the volume.
    pub fn keyslot_is_active(&self, keyslot: c_int) -> bool {
        // SAFETY: the context is valid.
        let status = unsafe { (self.lib.crypt_keyslot_status)(self.cd.as_ptr(), keyslot) };
        matches!(status, CRYPT_SLOT_ACTIVE | CRYPT_SLOT_ACTIVE_LAST)
    }

    /// How many slots a type of header has.
    pub fn keyslot_max(&self, header_type: &CStr) -> c_int {
        // SAFETY: a string is passed.
        unsafe { (self.lib.crypt_keyslot_max)(header_type.as_ptr()) }
    }

    pub fn token_max(&self, header_type: &CStr) -> c_int {
        // SAFETY: a string is passed.
        unsafe { (self.lib.crypt_token_max)(header_type.as_ptr()) }
    }

    /// One of the `CRYPT_TOKEN_*`, and the type of the token if there is one.
    pub fn token_status(&self, token: c_int) -> (c_int, Option<String>) {
        let mut kind = null();
        // SAFETY: the context is valid, and the library checks the index.
        let state =
            unsafe { (self.lib.crypt_token_status)(self.cd.as_ptr(), token, &raw mut kind) };
        let kind = (!kind.is_null()).then(|| {
            // SAFETY: the string is valid until the next call, and copied before that.
            unsafe { CStr::from_ptr(kind) }
                .to_string_lossy()
                .into_owned()
        });
        (state, kind)
    }

    /// The text of a token, `EINVAL` or `ENOENT` if there is none with this index.
    pub fn token_json_get(&self, token: c_int) -> Result<String> {
        let mut json = null();
        // SAFETY: the context is valid, and the library checks the index.
        check(unsafe { (self.lib.crypt_token_json_get)(self.cd.as_ptr(), token, &raw mut json) })?;
        // SAFETY: the library returns a string if it succeeds, valid until the next call, and copied before that.
        unsafe { CStr::from_ptr(json) }
            .to_str()
            .map(str::to_owned)
            .map_err(|_e| Errno::EUCLEAN)
    }

    /// Returns the index, a free one for [`CRYPT_ANY_TOKEN`]. Without a text the token is removed.
    pub fn token_json_set(&self, token: c_int, json: Option<&str>) -> Result<c_int> {
        let json = json.map(cstring).transpose()?;
        // SAFETY: the context and the string are valid.
        check(unsafe {
            (self.lib.crypt_token_json_set)(self.cd.as_ptr(), token, or_null(json.as_ref()))
        })
    }

    /// Without a name the key is only checked. Returns the slot.
    pub fn activate_by_passphrase(
        &self,
        name: Option<&str>,
        keyslot: c_int,
        passphrase: &[u8],
        flags: u32,
    ) -> Result<c_int> {
        let name = name.map(cstring).transpose()?;
        // SAFETY: the context and the string are valid, and the size is that of the slice.
        check(unsafe {
            (self.lib.crypt_activate_by_passphrase)(
                self.cd.as_ptr(),
                or_null(name.as_ref()),
                keyslot,
                passphrase.as_ptr().cast(),
                passphrase.len(),
                flags,
            )
        })
    }

    /// Without a name the key is only checked. An empty key is none: that of a TCRYPT volume is known already.
    pub fn activate_by_volume_key(
        &self,
        name: Option<&str>,
        volume_key: &[u8],
        flags: u32,
    ) -> Result {
        let name = name.map(cstring).transpose()?;
        // SAFETY: the context and the string are valid, and the size is that of the slice.
        check(unsafe {
            (self.lib.crypt_activate_by_volume_key)(
                self.cd.as_ptr(),
                or_null(name.as_ref()),
                if volume_key.is_empty() {
                    null()
                } else {
                    volume_key.as_ptr().cast()
                },
                volume_key.len(),
                flags,
            )
        })
        .map(drop)
    }

    /// `crypt_resize()` of an active device to so many sectors, or to what the device below has if that is 0.
    pub fn resize(&self, name: &str, new_size: u64) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid.
        check(unsafe { (self.lib.crypt_resize)(self.cd.as_ptr(), name.as_ptr(), new_size) })
            .map(drop)
    }

    pub fn deactivate_by_name(&self, name: &str, flags: u32) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid.
        check(unsafe {
            (self.lib.crypt_deactivate_by_name)(self.cd.as_ptr(), name.as_ptr(), flags)
        })
        .map(drop)
    }

    /// The data blocks until the volume is resumed, and the key is wiped from memory.
    pub fn suspend(&self, name: &str) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid.
        check(unsafe { (self.lib.crypt_suspend)(self.cd.as_ptr(), name.as_ptr()) }).map(drop)
    }

    pub fn resume_by_volume_key(&self, name: &str, volume_key: &[u8]) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid, and the size is that of the slice.
        check(unsafe {
            (self.lib.crypt_resume_by_volume_key)(
                self.cd.as_ptr(),
                name.as_ptr(),
                volume_key.as_ptr().cast(),
                volume_key.len(),
            )
        })
        .map(drop)
    }

    /// Before formatting. 0 leaves the size as it is by default.
    pub fn set_metadata_size(&self, metadata_size: u64, keyslots_size: u64) -> Result {
        // SAFETY: the context is valid.
        check(unsafe {
            (self.lib.crypt_set_metadata_size)(self.cd.as_ptr(), metadata_size, keyslots_size)
        })
        .map(drop)
    }

    /// For the key slots that are added from now on.
    pub fn set_pbkdf_type(&self, pbkdf: &PbkdfType) -> Result {
        let pbkdf = pbkdf.as_c();
        // SAFETY: the context is valid, and the library copies the parameters.
        check(unsafe { (self.lib.crypt_set_pbkdf_type)(self.cd.as_ptr(), &raw const pbkdf) })
            .map(drop)
    }

    /// `crypt_format()` for `CRYPT_LUKS2`: writes a header without key slots.
    pub fn format_luks2(&self, f: &Luks2Format<'_>) -> Result {
        let (cipher, mode) = (cstring(f.cipher)?, cstring(f.cipher_mode)?);
        let uuid = f.uuid.map(cstring).transpose()?;
        let label = f.label.map(cstring).transpose()?;
        let subsystem = f.subsystem.map(cstring).transpose()?;
        let pbkdf = f.pbkdf.map(PbkdfType::as_c);
        let mut params = CryptParamsLuks2 {
            pbkdf: pbkdf.as_ref().map_or(null(), |p| &raw const *p),
            integrity: null(),
            integrity_params: null(),
            data_alignment: 0,
            data_device: null(),
            sector_size: f.sector_size,
            label: or_null(label.as_ref()),
            subsystem: or_null(subsystem.as_ref()),
        };
        // SAFETY: the context is valid, and all strings and structures outlive the call, which copies them.
        check(unsafe {
            (self.lib.crypt_format)(
                self.cd.as_ptr(),
                CRYPT_LUKS2.as_ptr(),
                cipher.as_ptr(),
                mode.as_ptr(),
                or_null(uuid.as_ref()),
                f.volume_key.as_ptr().cast(),
                f.volume_key.len(),
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }

    /// `cryptsetup_set_minimal_pbkdf()`, for keys that have high entropy already.
    pub fn set_minimal_pbkdf(&self) -> Result {
        let minimal = CryptPbkdfType {
            kind: c"pbkdf2".as_ptr(),
            hash: c"sha512".as_ptr(),
            time_ms: 0,
            // The minimum of NIST SP 800-132, section 5.2
            iterations: 1000,
            max_memory_kb: 0,
            parallel_threads: 0,
            flags: CRYPT_PBKDF_NO_BENCHMARK,
        };
        // SAFETY: the context is valid, and the library copies the parameters.
        check(unsafe { (self.lib.crypt_set_pbkdf_type)(self.cd.as_ptr(), &raw const minimal) })
            .map(drop)
    }
}

/// `crypt_deactivate_by_name()` without a context.
pub fn crypt_deactivate_by_name(name: &str, flags: u32) -> Result {
    let lib = dlopen_cryptsetup(LOG_DEBUG)?;
    let name = cstring(name)?;
    // SAFETY: the string is valid, and the function takes NULL for the context.
    check(unsafe { (lib.crypt_deactivate_by_name)(null_mut(), name.as_ptr(), flags) }).map(drop)
}

/// Such a token is missing, of another type or not valid, and one goes on with the next.
pub fn errno_is_cryptsetup_token_skip(e: Errno) -> bool {
    matches!(
        e,
        Errno::ENOENT | Errno::EINVAL | Errno::EMEDIUMTYPE | Errno::EUCLEAN
    )
}

/// - `EINVAL`, `ENOENT`: there is no such token, or it has no type
/// - `EMEDIUMTYPE`: it has another type
/// - `EUCLEAN`: it is not valid JSON
pub fn cryptsetup_get_token_as_json(
    cd: &CryptDevice,
    idx: c_int,
    verify_type: Option<&str>,
) -> Result<Value> {
    let v =
        json::parse(cd.token_json_get(idx)?, ParseFlags::empty()).map_err(|_e| Errno::EUCLEAN)?;
    if let Some(verify_type) = verify_type {
        let t = v.get("type").ok_or(Errno::EINVAL)?;
        if t.as_str() != Some(verify_type) {
            return Err(Errno::EMEDIUMTYPE);
        }
    }
    Ok(v)
}

pub fn cryptsetup_add_token_json(cd: &CryptDevice, v: &Value) -> Result {
    let text = json::format(v, FormatFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to format token data for LUKS"))?;
    log_debug!("Adding token text <{text}>");
    cd.token_json_set(CRYPT_ANY_TOKEN, Some(&text))
        .map(drop)
        .map_err(|e| log_debug_errno!(e, "Failed to write token data to LUKS"))
}

pub fn cryptsetup_get_volume_key_prefix(
    cd: &CryptDevice,
    volume_name: Option<&str>,
) -> Result<String> {
    let Some(uuid) = cd.uuid() else {
        log_debug!("Failed to get LUKS UUID.");
        return Err(Errno::EINVAL);
    };
    // The colon separates the parts.
    let volume = volume_name.map_or_else(|| format!("luks-{uuid}"), |n| xescape(n, ":"));
    Ok(format!("cryptsetup:{volume}:{uuid}"))
}

/// What is measured into the SHA256 bank when the volume is unlocked, in hexadecimal.
pub fn cryptsetup_get_volume_key_id(
    cd: &CryptDevice,
    volume_name: Option<&str>,
    volume_key: &[u8],
) -> Result<String> {
    let prefix = cryptsetup_get_volume_key_prefix(cd, volume_name).map_err(|e| {
        log_full_errno_field!(LOG_DEBUG, e, "Failed to get LUKS volume key prefix.")
    })?;
    Ok(hexmem(hmac_sha256(volume_key, prefix)))
}

/// The slot that a token of ours is for: these have exactly one.
pub fn cryptsetup_get_keyslot_from_token(v: &Value) -> Result<c_int> {
    let w = v.get("keyslots").ok_or(Errno::ENOENT)?;
    let Some([slot]) = w.as_array().map(Vec::as_slice) else {
        return Err(Errno::EMEDIUMTYPE);
    };
    let slot = slot.as_str().ok_or(Errno::EMEDIUMTYPE)?;
    let slot = sd_basic::parse_util::safe_atoi(slot)?;
    if slot < 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(slot)
    }
}

/// `None` for options that say that there are none.
pub fn mangle_none(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !matches!(*s, "" | "-" | "none"))
}

const CRYPT_VERITY_CREATE_HASH: u32 = 1 << 2;
const CRYPT_FLAGS_ACTIVATION: c_int = 0;
const CRYPT_WIPE_ZERO: c_int = 0;
const CRYPT_REENCRYPT_ENCRYPT: c_int = 1;
const CRYPT_REENCRYPT_BACKWARD: c_int = 1;
const CRYPT_REENCRYPT_INITIALIZE_ONLY: u32 = 1 << 0;
const CRYPT_REENCRYPT_MOVE_FIRST_SEGMENT: u32 = 1 << 1;
pub const CRYPT_ACTIVATE_PRIVATE: u32 = 1 << 4;
pub const CRYPT_DEACTIVATE_FORCE: u32 = 1 << 1;

/// `struct crypt_params_verity`
#[repr(C)]
struct CryptParamsVerity {
    hash_name: *const c_char,
    data_device: *const c_char,
    hash_device: *const c_char,
    fec_device: *const c_char,
    salt: *const c_char,
    salt_size: u32,
    hash_type: u32,
    data_block_size: u32,
    hash_block_size: u32,
    data_size: u64,
    hash_area_offset: u64,
    fec_area_offset: u64,
    fec_roots: u32,
    flags: u32,
}

/// `struct crypt_params_reencrypt`
#[repr(C)]
struct CryptParamsReencrypt {
    mode: c_int,
    direction: c_int,
    resilience: *const c_char,
    hash: *const c_char,
    data_shift: u64,
    max_hotzone_size: u64,
    device_size: u64,
    luks2: *const CryptParamsLuks2,
    flags: u32,
}

/// A LUKS2 volume whose key is generated by the library and stays in the context.
#[derive(Clone, Copy, Debug)]
pub struct Luks2NewKey<'a> {
    pub uuid: &'a str,
    pub volume_key_size: usize,
    pub sector_size: u32,
    pub label: &'a str,
    /// If the header is in a file of its own.
    pub data_device: Option<&'a str>,
    pub integrity: Option<&'a str>,
}

impl Luks2NewKey<'_> {
    /// Calls `f` with the parameters, whose strings are valid only during the call.
    fn with_params<T>(&self, f: impl FnOnce(&mut CryptParamsLuks2) -> T) -> Result<T> {
        let label = cstring(self.label)?;
        let data_device = self.data_device.map(cstring).transpose()?;
        let integrity = self.integrity.map(cstring).transpose()?;
        Ok(f(&mut CryptParamsLuks2 {
            pbkdf: null(),
            integrity: or_null(integrity.as_ref()),
            integrity_params: null(),
            data_alignment: 0,
            data_device: or_null(data_device.as_ref()),
            sector_size: self.sector_size,
            label: label.as_ptr(),
            subsystem: null(),
        }))
    }
}

/// What systemd-repart does with volumes that it creates.
impl CryptDevice {
    /// Whether the volume key goes through the kernel's keyring, which containers have no access to.
    pub fn volume_key_keyring(&self, enable: bool) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.crypt_volume_key_keyring)(self.cd.as_ptr(), enable.into()) })
            .map(drop)
    }

    pub fn metadata_locking(&self, enable: bool) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.crypt_metadata_locking)(self.cd.as_ptr(), enable.into()) })
            .map(drop)
    }

    /// Before formatting, in sectors of 512 bytes.
    pub fn set_data_offset(&self, data_offset: u64) -> Result {
        // SAFETY: the context is valid.
        check(unsafe { (self.lib.crypt_set_data_offset)(self.cd.as_ptr(), data_offset) }).map(drop)
    }

    /// `crypt_format()` with AES-XTS and a new volume key.
    pub fn format_luks2_new_key(&self, f: &Luks2NewKey<'_>) -> Result {
        let uuid = cstring(f.uuid)?;
        // SAFETY: the context is valid, and what the parameters point to outlives the call.
        check(f.with_params(|params| unsafe {
            (self.lib.crypt_format)(
                self.cd.as_ptr(),
                CRYPT_LUKS2.as_ptr(),
                c"aes".as_ptr(),
                c"xts-plain64".as_ptr(),
                uuid.as_ptr(),
                null(),
                f.volume_key_size,
                (&raw mut *params).cast(),
            )
        })?)
        .map(drop)
    }

    /// `crypt_format()` for `CRYPT_VERITY`: calculates the hashes of the data device with SHA-256. On I/O errors the
    /// library returns `EIO`, whatever happened, but errno is still that of the failed call.
    pub fn format_verity(
        &self,
        uuid: &str,
        data_device: &str,
        data_block_size: u32,
        hash_block_size: u32,
        salt: &[u8],
    ) -> Result {
        let (uuid, data_device) = (cstring(uuid)?, cstring(data_device)?);
        let mut params = CryptParamsVerity {
            hash_name: c"sha256".as_ptr(),
            data_device: data_device.as_ptr(),
            hash_device: null(),
            fec_device: null(),
            salt: salt.as_ptr().cast(),
            salt_size: salt.len() as u32,
            hash_type: 1,
            data_block_size,
            hash_block_size,
            data_size: 0,
            hash_area_offset: 0,
            fec_area_offset: 0,
            fec_roots: 0,
            flags: CRYPT_VERITY_CREATE_HASH,
        };
        // SAFETY: the context is valid, and what the parameters point to outlives the call.
        check(unsafe {
            (self.lib.crypt_format)(
                self.cd.as_ptr(),
                CRYPT_VERITY.as_ptr(),
                null(),
                null(),
                uuid.as_ptr(),
                null(),
                0,
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }

    /// The library's own parameters, including a benchmark, for "argon2id" or "pbkdf2". `EOPNOTSUPP` if it has none.
    pub fn set_default_pbkdf_type(&self, kind: &CStr) -> Result {
        // SAFETY: the string is valid.
        let pbkdf = unsafe { (self.lib.crypt_get_pbkdf_type_params)(kind.as_ptr()) };
        if pbkdf.is_null() {
            return Err(Errno::EOPNOTSUPP);
        }
        // SAFETY: the context is valid, and the parameters belong to the library, which keeps them.
        check(unsafe { (self.lib.crypt_set_pbkdf_type)(self.cd.as_ptr(), pbkdf) }).map(drop)
    }

    /// The `CRYPT_ACTIVATE_*` flags stored in the header.
    pub fn persistent_activation_flags(&self) -> Result<u32> {
        let mut flags = 0;
        // SAFETY: the pointers are valid.
        check(unsafe {
            (self.lib.crypt_persistent_flags_get)(
                self.cd.as_ptr(),
                CRYPT_FLAGS_ACTIVATION,
                &raw mut flags,
            )
        })?;
        Ok(flags)
    }

    pub fn set_persistent_activation_flags(&self, flags: u32) -> Result {
        // SAFETY: the context is valid.
        check(unsafe {
            (self.lib.crypt_persistent_flags_set)(self.cd.as_ptr(), CRYPT_FLAGS_ACTIVATION, flags)
        })
        .map(drop)
    }

    /// [`Self::keyslot_add_by_volume_key`] with the key that is in the context. Returns the key slot.
    pub fn keyslot_add_by_own_volume_key(
        &self,
        volume_key_size: usize,
        passphrase: &[u8],
    ) -> Result<c_int> {
        // SAFETY: the context is valid, and the size is that of the passphrase.
        check(unsafe {
            (self.lib.crypt_keyslot_add_by_volume_key)(
                self.cd.as_ptr(),
                CRYPT_ANY_SLOT,
                null(),
                volume_key_size,
                passphrase.as_ptr().cast(),
                passphrase.len(),
            )
        })
    }

    /// [`Self::activate_by_volume_key`] with the key that is in the context.
    pub fn activate_by_own_volume_key(
        &self,
        name: &str,
        volume_key_size: usize,
        flags: u32,
    ) -> Result {
        let name = cstring(name)?;
        // SAFETY: context and string are valid.
        check(unsafe {
            (self.lib.crypt_activate_by_volume_key)(
                self.cd.as_ptr(),
                name.as_ptr(),
                null(),
                volume_key_size,
                flags,
            )
        })
        .map(drop)
    }

    /// `crypt_wipe()` of a whole device with zeros, which initializes its integrity tags.
    pub fn wipe_zero(&self, dev_path: &str, wipe_block_size: usize) -> Result {
        let dev_path = cstring(dev_path)?;
        // SAFETY: context and string are valid, there is no callback.
        check(unsafe {
            (self.lib.crypt_wipe)(
                self.cd.as_ptr(),
                dev_path.as_ptr(),
                CRYPT_WIPE_ZERO,
                0,
                0,
                wipe_block_size,
                0,
                None,
                null_mut(),
            )
        })
        .map(drop)
    }

    /// `crypt_header_restore()` of a LUKS2 header.
    pub fn header_restore(&self, backup_file: &str) -> Result {
        let backup_file = cstring(backup_file)?;
        // SAFETY: context and strings are valid.
        check(unsafe {
            (self.lib.crypt_header_restore)(
                self.cd.as_ptr(),
                CRYPT_LUKS2.as_ptr(),
                backup_file.as_ptr(),
            )
        })
        .map(drop)
    }

    /// `crypt_reencrypt_init_by_passphrase()` to encrypt a plain device in place, from its end. What is in it moves by
    /// `data_shift` sectors, to make room for the header. With `initialize_only` this just prepares the header.
    pub fn reencrypt_init_encrypt(
        &self,
        passphrase: &[u8],
        f: &Luks2NewKey<'_>,
        data_shift: u64,
        initialize_only: bool,
    ) -> Result {
        let mut flags = CRYPT_REENCRYPT_MOVE_FIRST_SEGMENT;
        check(f.with_params(|luks2| {
            let (mut cipher, mut mode) = (null(), null());
            if initialize_only {
                flags |= CRYPT_REENCRYPT_INITIALIZE_ONLY;
                // SAFETY: the context is valid.
                cipher = unsafe { (self.lib.crypt_get_cipher)(self.cd.as_ptr()) };
                // SAFETY: the context is valid.
                mode = unsafe { (self.lib.crypt_get_cipher_mode)(self.cd.as_ptr()) };
            }
            let params = CryptParamsReencrypt {
                mode: CRYPT_REENCRYPT_ENCRYPT,
                direction: CRYPT_REENCRYPT_BACKWARD,
                resilience: c"datashift".as_ptr(),
                hash: null(),
                data_shift,
                max_hotzone_size: 0,
                device_size: 0,
                luks2,
                flags,
            };
            // SAFETY: the names of the cipher belong to the context, and what the parameters point to
            // outlives the call.
            unsafe {
                (self.lib.crypt_reencrypt_init_by_passphrase)(
                    self.cd.as_ptr(),
                    null(),
                    passphrase.as_ptr().cast(),
                    passphrase.len(),
                    CRYPT_ANY_SLOT,
                    0,
                    cipher,
                    mode,
                    (&raw const params).cast(),
                )
            }
        })?)
        .map(drop)
    }

    pub fn reencrypt_run(&self) -> Result {
        // SAFETY: the context is valid, there is no callback.
        check(unsafe { (self.lib.crypt_reencrypt_run)(self.cd.as_ptr(), None, null_mut()) })
            .map(drop)
    }
}

pub const CRYPT_ACTIVATE_SAME_CPU_CRYPT: u32 = 1 << 6;
pub const CRYPT_ACTIVATE_SUBMIT_FROM_CRYPT_CPUS: u32 = 1 << 7;
pub const CRYPT_ACTIVATE_IGNORE_CORRUPTION: u32 = 1 << 8;
pub const CRYPT_ACTIVATE_RESTART_ON_CORRUPTION: u32 = 1 << 9;
pub const CRYPT_ACTIVATE_IGNORE_ZERO_BLOCKS: u32 = 1 << 10;
pub const CRYPT_ACTIVATE_NO_JOURNAL: u32 = 1 << 12;
pub const CRYPT_ACTIVATE_CHECK_AT_MOST_ONCE: u32 = 1 << 15;
pub const CRYPT_ACTIVATE_SERIALIZE_MEMORY_HARD_PBKDF: u32 = 1 << 19;
pub const CRYPT_ACTIVATE_NO_JOURNAL_BITMAP: u32 = 1 << 20;
pub const CRYPT_ACTIVATE_PANIC_ON_CORRUPTION: u32 = 1 << 23;
pub const CRYPT_ACTIVATE_NO_READ_WORKQUEUE: u32 = 1 << 24;
pub const CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE: u32 = 1 << 25;

const CRYPT_ACTIVE: c_int = 2;
const CRYPT_BUSY: c_int = 3;
const CRYPT_VERITY_NO_HEADER: u32 = 1 << 0;
const CRYPT_VERITY_ROOT_HASH_SIGNATURE: u32 = 1 << 3;

/// `CRYPT_TCRYPT_*`, what kinds of volumes to look for
pub const CRYPT_TCRYPT_LEGACY_MODES: u32 = 1 << 0;
pub const CRYPT_TCRYPT_HIDDEN_HEADER: u32 = 1 << 1;
pub const CRYPT_TCRYPT_SYSTEM_HEADER: u32 = 1 << 3;
pub const CRYPT_TCRYPT_VERA_MODES: u32 = 1 << 4;

/// `struct crypt_params_plain`
#[repr(C)]
struct CryptParamsPlain {
    hash: *const c_char,
    offset: u64,
    skip: u64,
    size: u64,
    sector_size: u32,
}

/// `struct crypt_params_tcrypt`
#[repr(C)]
struct CryptParamsTcrypt {
    passphrase: *const c_char,
    passphrase_size: usize,
    keyfiles: *const *const c_char,
    keyfiles_count: c_uint,
    hash_name: *const c_char,
    cipher: *const c_char,
    mode: *const c_char,
    key_size: usize,
    flags: u32,
    veracrypt_pim: u32,
}

/// `struct crypt_params_integrity`
#[repr(C)]
struct CryptParamsIntegrity {
    journal_size: u64,
    journal_watermark: c_uint,
    journal_commit_time: c_uint,
    interleave_sectors: u32,
    tag_size: u32,
    sector_size: u32,
    buffer_sectors: u32,
    integrity: *const c_char,
    integrity_key_size: u32,
    journal_integrity: *const c_char,
    journal_integrity_key: *const c_char,
    journal_integrity_key_size: u32,
    journal_crypt: *const c_char,
    journal_crypt_key: *const c_char,
    journal_crypt_key_size: u32,
}

/// A volume without a header, so that all of this has to be known.
#[derive(Clone, Copy, Debug)]
pub struct PlainParams<'a> {
    pub cipher: &'a str,
    pub cipher_mode: &'a str,
    /// What the passphrase is hashed with to get the key, `None` if it is the key.
    pub hash: Option<&'a str>,
    pub volume_key_size: usize,
    /// In sectors
    pub offset: u64,
    /// The number of the first sector, for the initialization vectors
    pub skip: u64,
    pub sector_size: u32,
}

/// A verity volume. The hashes are on the device of the context.
#[derive(Clone, Copy, Debug)]
pub struct VerityParams<'a> {
    pub fec_device: Option<&'a str>,
    pub hash_area_offset: u64,
    pub fec_area_offset: u64,
    pub fec_roots: u32,
}

/// What a header would say about a verity volume.
#[derive(Clone, Copy, Debug)]
pub struct VerityWithoutHeader<'a> {
    pub hash_name: Option<&'a str>,
    pub data_device: &'a str,
    /// `None` has the library make up one of the given size.
    pub salt: Option<&'a [u8]>,
    pub salt_size: u32,
    pub hash_type: u32,
    pub data_block_size: u32,
    pub hash_block_size: u32,
    /// In blocks, 0 for the whole device
    pub data_size: u64,
    pub uuid: Option<&'a str>,
}

/// What is tried on a TrueCrypt or VeraCrypt header.
#[derive(Clone, Copy, Debug)]
pub struct TcryptParams<'a> {
    pub passphrase: &'a [u8],
    pub keyfiles: &'a [String],
    pub flags: u32,
    pub veracrypt_pim: u32,
}

/// What systemd-cryptsetup, systemd-veritysetup and systemd-integritysetup do.
impl CryptDevice {
    /// `crypt_status()`: whether there is a volume with this name.
    pub fn is_active(&self, name: &str) -> bool {
        let Ok(name) = cstring(name) else {
            return false;
        };
        // SAFETY: the context and the string are valid.
        let status = unsafe { (self.lib.crypt_status)(self.cd.as_ptr(), name.as_ptr()) };
        matches!(status, CRYPT_ACTIVE | CRYPT_BUSY)
    }

    /// For a header that is somewhere else.
    pub fn set_data_device(&self, device: &str) -> Result {
        let device = cstring(device)?;
        // SAFETY: the context and the string are valid.
        check(unsafe { (self.lib.crypt_set_data_device)(self.cd.as_ptr(), device.as_ptr()) })
            .map(drop)
    }

    pub fn deactivate(&self, name: &str) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid.
        check(unsafe { (self.lib.crypt_deactivate)(self.cd.as_ptr(), name.as_ptr()) }).map(drop)
    }

    /// The signature is checked by the kernel.
    pub fn activate_by_signed_key(
        &self,
        name: &str,
        volume_key: &[u8],
        signature: &[u8],
        flags: u32,
    ) -> Result {
        let name = cstring(name)?;
        // SAFETY: the context and the string are valid, and the sizes are those of the slices.
        check(unsafe {
            (self.lib.crypt_activate_by_signed_key)(
                self.cd.as_ptr(),
                name.as_ptr(),
                volume_key.as_ptr().cast(),
                volume_key.len(),
                signature.as_ptr().cast(),
                signature.len(),
                flags,
            )
        })
        .map(drop)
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
        let name = cstring(name)?;
        // SAFETY: the context and the strings are valid, the size is that of the slice, and the rest is up to the caller.
        check(unsafe {
            (self.lib.crypt_activate_by_token_pin)(
                self.cd.as_ptr(),
                name.as_ptr(),
                token_type.map_or(null(), CStr::as_ptr),
                CRYPT_ANY_TOKEN,
                pin.map_or(null(), |p| p.as_ptr().cast()),
                pin.map_or(0, <[u8]>::len),
                usrptr,
                flags,
            )
        })
    }

    /// Where the volume key is linked to when the volume is activated. `ENOSYS` before version 2.7.
    pub fn set_keyring_to_link(
        &self,
        key_description: &str,
        key_type: Option<&str>,
        keyring: Option<&str>,
    ) -> Result {
        let Ok(lib) = LibCryptsetup27::get(LOG_DEBUG) else {
            return Err(Errno::ENOSYS);
        };
        let description = cstring(key_description)?;
        let key_type = key_type.map(cstring).transpose()?;
        let keyring = keyring.map(cstring).transpose()?;
        // SAFETY: the context and the strings are valid. There is no older description.
        check(unsafe {
            (lib.crypt_set_keyring_to_link)(
                self.cd.as_ptr(),
                description.as_ptr(),
                null(),
                or_null(key_type.as_ref()),
                or_null(keyring.as_ref()),
            )
        })
        .map(drop)
    }

    /// `crypt_format()` for `CRYPT_PLAIN`, which writes nothing.
    pub fn format_plain(&self, p: &PlainParams<'_>) -> Result {
        let (cipher, mode) = (cstring(p.cipher)?, cstring(p.cipher_mode)?);
        let hash = p.hash.map(cstring).transpose()?;
        let mut params = CryptParamsPlain {
            hash: or_null(hash.as_ref()),
            offset: p.offset,
            skip: p.skip,
            size: 0,
            sector_size: p.sector_size,
        };
        // SAFETY: the context is valid, and what the parameters point to outlives the call.
        check(unsafe {
            (self.lib.crypt_format)(
                self.cd.as_ptr(),
                CRYPT_PLAIN.as_ptr(),
                cipher.as_ptr(),
                mode.as_ptr(),
                null(),
                null(),
                p.volume_key_size,
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }

    /// `crypt_load()` for `CRYPT_VERITY`, if there is a header, or `crypt_format()` without writing one.
    pub fn load_verity(
        &self,
        p: &VerityParams<'_>,
        without_header: Option<&VerityWithoutHeader<'_>>,
    ) -> Result {
        let fec_device = p.fec_device.map(cstring).transpose()?;
        let hash_name = without_header
            .and_then(|w| w.hash_name)
            .map(cstring)
            .transpose()?;
        let data_device = without_header.map(|w| cstring(w.data_device)).transpose()?;
        let uuid = without_header
            .and_then(|w| w.uuid)
            .map(cstring)
            .transpose()?;
        let mut params = CryptParamsVerity {
            hash_name: or_null(hash_name.as_ref()),
            data_device: or_null(data_device.as_ref()),
            hash_device: null(),
            fec_device: or_null(fec_device.as_ref()),
            salt: null(),
            salt_size: 0,
            hash_type: 0,
            data_block_size: 0,
            hash_block_size: 0,
            data_size: 0,
            hash_area_offset: p.hash_area_offset,
            fec_area_offset: p.fec_area_offset,
            fec_roots: p.fec_roots,
            flags: 0,
        };
        let Some(w) = without_header else {
            // SAFETY: the context is valid, and what the parameters point to outlives the call.
            return check(unsafe {
                (self.lib.crypt_load)(
                    self.cd.as_ptr(),
                    CRYPT_VERITY.as_ptr(),
                    (&raw mut params).cast(),
                )
            })
            .map(drop);
        };
        params.salt = w.salt.map_or(null(), |s| s.as_ptr().cast());
        params.salt_size = w.salt.map_or(w.salt_size, |s| s.len() as u32);
        params.hash_type = w.hash_type;
        params.data_block_size = w.data_block_size;
        params.hash_block_size = w.hash_block_size;
        params.data_size = w.data_size;
        params.flags = CRYPT_VERITY_NO_HEADER;
        // SAFETY: as above.
        check(unsafe {
            (self.lib.crypt_format)(
                self.cd.as_ptr(),
                CRYPT_VERITY.as_ptr(),
                null(),
                null(),
                or_null(uuid.as_ref()),
                null(),
                0,
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }

    /// Whether the kernel was given a signature for this verity volume.
    pub fn verity_has_signature(&self) -> Result<bool> {
        // SAFETY: a structure of integers and pointers, for all of which 0 is valid.
        let mut params: CryptParamsVerity = unsafe { std::mem::zeroed() };
        // SAFETY: the context is valid, and the structure is the one that the function fills in.
        check(unsafe {
            (self.lib.crypt_get_verity_info)(self.cd.as_ptr(), (&raw mut params).cast())
        })?;
        Ok(params.flags & CRYPT_VERITY_ROOT_HASH_SIGNATURE != 0)
    }

    /// `crypt_load()` for `CRYPT_TCRYPT`: finds the volume key if the passphrase is right, `EPERM` if it is not.
    pub fn load_tcrypt(&self, p: &TcryptParams<'_>) -> Result {
        let keyfiles: Vec<CString> = p
            .keyfiles
            .iter()
            .map(|k| cstring(k))
            .collect::<Result<_>>()?;
        let keyfiles: Vec<*const c_char> = keyfiles.iter().map(|k| k.as_ptr()).collect();
        let mut params = CryptParamsTcrypt {
            passphrase: p.passphrase.as_ptr().cast(),
            passphrase_size: p.passphrase.len(),
            keyfiles: keyfiles.as_ptr(),
            keyfiles_count: keyfiles.len() as c_uint,
            hash_name: null(),
            cipher: null(),
            mode: null(),
            key_size: 0,
            flags: p.flags,
            veracrypt_pim: p.veracrypt_pim,
        };
        // SAFETY: the context is valid, and what the parameters point to outlives the call.
        check(unsafe {
            (self.lib.crypt_load)(
                self.cd.as_ptr(),
                CRYPT_TCRYPT.as_ptr(),
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }

    /// `crypt_load()` for `CRYPT_INTEGRITY`. The watermark is in percent, and `integrity` is the name that the kernel has for
    /// the algorithm.
    pub fn load_integrity(
        &self,
        journal_watermark: u32,
        journal_commit_time: u32,
        integrity: &str,
    ) -> Result {
        let integrity = cstring(integrity)?;
        let mut params = CryptParamsIntegrity {
            journal_size: 0,
            journal_watermark,
            journal_commit_time,
            interleave_sectors: 0,
            tag_size: 0,
            sector_size: 0,
            buffer_sectors: 0,
            integrity: integrity.as_ptr(),
            integrity_key_size: 0,
            journal_integrity: null(),
            journal_integrity_key: null(),
            journal_integrity_key_size: 0,
            journal_crypt: null(),
            journal_crypt_key: null(),
            journal_crypt_key_size: 0,
        };
        // SAFETY: the context is valid, and what the parameters point to outlives the call.
        check(unsafe {
            (self.lib.crypt_load)(
                self.cd.as_ptr(),
                CRYPT_INTEGRITY.as_ptr(),
                (&raw mut params).cast(),
            )
        })
        .map(drop)
    }
}

/// Whether the library knows where to look for plugins.
pub fn crypt_token_has_external_path() -> bool {
    dlopen_cryptsetup(LOG_DEBUG).is_ok_and(|lib| {
        // SAFETY: the function takes no arguments, and returns a string or NULL.
        !unsafe { (lib.crypt_token_external_path)() }.is_null()
    })
}

#[cfg(test)]
#[path = "tests/cryptsetup_util.rs"]
mod tests;
