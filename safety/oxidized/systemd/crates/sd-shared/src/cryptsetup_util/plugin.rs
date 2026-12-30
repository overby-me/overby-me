//! For the token plugins of libcryptsetup: what they call of it, and logging as the program does that they are in.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::Once;

use sd_basic::log::*;
use sd_basic::{Result, dlsym_table, log_error, log_full};

pub const CRYPT_LOG_NORMAL: c_int = 0;
pub const CRYPT_LOG_ERROR: c_int = 1;
pub const CRYPT_LOG_VERBOSE: c_int = 2;
pub const CRYPT_LOG_DEBUG: c_int = -1;
const CRYPT_DEBUG_ALL: c_int = -1;
const CRYPT_DEBUG_NONE: c_int = 0;

/// `struct crypt_device`
#[expect(non_camel_case_types, reason = "the name in libcryptsetup.h")]
pub enum crypt_device {}

pub(super) type LogCallback = unsafe extern "C" fn(c_int, *const c_char, *mut c_void);
type Cd = *mut crypt_device;
type Str = *const c_char;

dlsym_table! {
    /// Whoever has loaded a plugin has the library, so nothing is loaded for it.
    pub struct LibraryOfPlugin("libcryptsetup.so.12", loaded already) {
        crypt_logf: fn(Cd, c_int, Str; ...),
        crypt_set_debug_level: fn(c_int),
        crypt_set_log_callback: fn(Cd, Option<LogCallback>, *mut c_void),
        crypt_token_json_get: fn(Cd, c_int, *mut Str) -> c_int,
    }
}

/// `cryptsetup_log_glue()`: a message of the library, or what would be one, in the log of the program
pub fn log_message(level: c_int, message: &str) {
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
    log_full!(level, "{}", message.trim_end_matches('\n'));
}

pub(super) unsafe extern "C" fn cryptsetup_log_glue(
    level: c_int,
    msg: *const c_char,
    _: *mut c_void,
) {
    if !msg.is_null() {
        // SAFETY: the library passes a string.
        log_message(level, &unsafe { CStr::from_ptr(msg) }.to_string_lossy());
    }
}

pub(super) fn debug_level() -> c_int {
    if log_get_max_level() >= LOG_DEBUG {
        CRYPT_DEBUG_ALL
    } else {
        CRYPT_DEBUG_NONE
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

/// The library that called a plugin. It logs like we do from then on.
pub fn library_of_plugin() -> Result<&'static LibraryOfPlugin> {
    static ONCE: Once = Once::new();
    let lib = LibraryOfPlugin::get(LOG_DEBUG)?;
    ONCE.call_once(|| {
        take_log_settings_of_program();
        // SAFETY: null stands for the default of all contexts, and the callback has no use for its last argument.
        unsafe { (lib.crypt_set_log_callback)(null_mut(), Some(cryptsetup_log_glue), null_mut()) };
        // SAFETY: this only sets a variable of the library.
        unsafe { (lib.crypt_set_debug_level)(debug_level()) };
    });
    Ok(lib)
}
