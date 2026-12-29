//! What the token plugins of libcryptsetup have in common: `cryptsetup-token.h` and `cryptsetup-token-util.c` of
//! `src/cryptsetup/cryptsetup-tokens`.
//!
//! A plugin implements [`TokenPlugin`], and `cryptsetup_token_plugin!` exports the functions that libcryptsetup looks up. It
//! looks for them with a symbol version, which Cargo cannot give to a `cdylib`: see build.rs of the plugins.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null;

use sd_basic::errno::strerror;
use sd_basic::log::LOG_DEBUG;
use sd_basic::memory_util::{Erased, explicit_bzero_safe};
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::{Errno, Result};
use sd_shared::cryptsetup_util::library::{
    CRYPT_LOG_DEBUG, CRYPT_LOG_ERROR, CRYPT_LOG_NORMAL, CRYPT_LOG_VERBOSE, LibCryptsetup,
    crypt_device, dlopen_cryptsetup,
};

/// How `cryptsetup luksDump` indents the lines after the first one.
pub const CRYPT_DUMP_LINE_SEP: &str = "\n\t            ";

/// The LUKS2 device that a plugin is called for.
#[derive(Clone, Copy)]
pub struct TokenDevice {
    lib: &'static LibCryptsetup,
    cd: *mut crypt_device,
}

impl TokenDevice {
    /// # Safety
    /// `cd` is a context of libcryptsetup, valid for as long as this is used.
    pub unsafe fn new(cd: *mut crypt_device) -> Result<Self> {
        Ok(Self {
            lib: dlopen_cryptsetup(LOG_DEBUG)?,
            cd,
        })
    }

    /// `crypt_logf()`: whoever uses libcryptsetup decides what becomes of the message.
    pub fn log(&self, level: c_int, message: &str) {
        let message = CString::new(message.replace('\0', "")).unwrap_or_default();
        // SAFETY: the context is valid, and the format takes one string.
        unsafe { (self.lib.crypt_logf)(self.cd, level, c"%s".as_ptr(), message.as_ptr()) };
    }

    pub fn log_normal(&self, message: &str) {
        self.log(CRYPT_LOG_NORMAL, message);
    }

    pub fn log_verbose(&self, message: &str) {
        self.log(CRYPT_LOG_VERBOSE, message);
    }

    pub fn log_error(&self, message: &str) {
        self.log(CRYPT_LOG_ERROR, message);
    }

    pub fn log_debug(&self, message: &str) {
        self.log(CRYPT_LOG_DEBUG, message);
    }

    /// The description of the error follows the message.
    pub fn log_error_errno(&self, e: Errno, message: &str) -> Errno {
        self.log_error(&format!("{message}: {}", strerror(e)));
        e
    }

    pub fn log_debug_errno(&self, e: Errno, message: &str) -> Errno {
        self.log_debug(&format!("{message}: {}", strerror(e)));
        e
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "an assertion that upstream has too"
    )]
    fn token_json(&self, token: c_int) -> Result<String> {
        let mut json = null();
        // SAFETY: libcryptsetup passed the context to the plugin, so it is valid until that returns.
        let r = unsafe { (self.lib.crypt_token_json_get)(self.cd, token, &raw mut json) };
        assert_eq!(r, token, "a plugin is called for a token that exists");
        // SAFETY: the call succeeded, so this is a string of the context. It is copied before anything changes it.
        let json = unsafe { CStr::from_ptr(json) };
        json.to_str()
            .map(str::to_owned)
            .map_err(|_not_utf8| Errno::EINVAL)
    }
}

pub fn crypt_dump_buffer_to_hex_string(buf: &[u8]) -> String {
    let mut s = String::new();
    for (i, b) in buf.iter().enumerate() {
        if i > 0 {
            s.push_str(if i % 16 == 0 {
                CRYPT_DUMP_LINE_SEP
            } else {
                " "
            });
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// The PIN as a string, `None` if there is none.
pub fn crypt_normalize_pin(pin: &[u8]) -> Result<Option<Erased>> {
    if pin.is_empty() {
        return Ok(None);
    }
    make_cstring(pin, MakeCStringMode::AllowTrailingNul).map(|p| Some(Erased::from(p.to_vec())))
}

pub trait TokenPlugin {
    /// The passphrase of the key slot. `ENOANO` if it takes a PIN, or another one. `usrptr` is what the caller passed to
    /// `crypt_activate_by_token_pin()`.
    ///
    /// # Safety
    /// `usrptr` is NULL or what upstream defines for the plugin.
    unsafe fn open(cd: TokenDevice, json: &str, pin: &[u8], usrptr: *mut c_void) -> Result<Erased>;

    /// Prints the token for `cryptsetup luksDump`.
    fn dump(cd: TokenDevice, json: &str);

    /// Whether it is a token of this type.
    fn validate(cd: TokenDevice, json: &str) -> Result<bool>;
}

/// `"1.0"` is the version of the plugins.
pub const TOKEN_VERSION: &str = concat!("1.0 systemd-v", "262.2", " (", "262.2", ")\0");

/// # Safety
/// As libcryptsetup calls `cryptsetup_token_open_pin()`.
pub unsafe fn open_pin<P: TokenPlugin>(
    cd: *mut crypt_device,
    token: c_int,
    pin: *const c_char,
    pin_size: usize,
    password: *mut *mut c_char,
    password_len: *mut usize,
    usrptr: *mut c_void,
) -> c_int {
    let r = (|| {
        // SAFETY: the caller passes a valid context.
        let cd = unsafe { TokenDevice::new(cd) }?;
        let pin = if pin.is_null() {
            &[]
        } else {
            // SAFETY: the caller says that the PIN has this size, and keeps it until we return.
            unsafe { std::slice::from_raw_parts(pin.cast(), pin_size) }
        };
        let json = cd.token_json(token)?;
        // SAFETY: `usrptr` is what the caller of crypt_activate_by_token_pin() passed for this plugin.
        let key = unsafe { P::open(cd, &json, pin, usrptr) }?;
        // SAFETY: malloc() has no requirements. The result is checked, and freed by buffer_free().
        let p: *mut u8 = unsafe { libc::malloc(key.len() + 1) }.cast();
        if p.is_null() {
            return Err(Errno::ENOMEM);
        }
        // SAFETY: the new allocation has this size.
        unsafe { p.copy_from_nonoverlapping(key.as_ptr(), key.len()) };
        // SAFETY: there is room for one more, a NUL that upstream has at the end as well.
        unsafe { p.wrapping_add(key.len()).write(0) };
        // SAFETY: the caller has room for the result.
        unsafe { password.write(p.cast()) };
        // SAFETY: as above.
        unsafe { password_len.write(key.len()) };
        Ok(())
    })();
    r.map_or_else(|e: Errno| -(e as c_int), |()| 0)
}

/// # Safety
/// As libcryptsetup calls `cryptsetup_token_buffer_free()`.
pub unsafe fn buffer_free(buffer: *mut c_void, buffer_len: usize) {
    if buffer.is_null() {
        return;
    }
    // SAFETY: open_pin() allocated and filled it with this size, and nobody else uses it any more.
    explicit_bzero_safe(unsafe { std::slice::from_raw_parts_mut(buffer.cast(), buffer_len) });
    // SAFETY: it is from malloc(), and libcryptsetup calls this once.
    unsafe { libc::free(buffer) };
}

/// # Safety
/// `cd` is a context, and `json` a string.
unsafe fn with_json<T>(
    cd: *mut crypt_device,
    json: *const c_char,
    f: impl FnOnce(TokenDevice, &str) -> Result<T>,
) -> Result<T> {
    // SAFETY: the caller passes a valid context.
    let cd = unsafe { TokenDevice::new(cd) }?;
    // SAFETY: the caller passes a string, which is there until we return.
    let json = unsafe { CStr::from_ptr(json) };
    f(cd, json.to_str().map_err(|_not_utf8| Errno::EINVAL)?)
}

/// # Safety
/// As libcryptsetup calls `cryptsetup_token_dump()`.
pub unsafe fn dump<P: TokenPlugin>(cd: *mut crypt_device, json: *const c_char) {
    // SAFETY: as the caller says.
    let _ = unsafe {
        with_json(cd, json, |cd, json| {
            P::dump(cd, json);
            Ok(())
        })
    };
}

/// # Safety
/// As libcryptsetup calls `cryptsetup_token_validate()`.
pub unsafe fn validate<P: TokenPlugin>(cd: *mut crypt_device, json: *const c_char) -> c_int {
    // SAFETY: as the caller says.
    match unsafe { with_json(cd, json, P::validate) } {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => -(e as c_int),
    }
}

/// Exports the functions of libcryptsetup.h's section about external tokens.
#[macro_export]
macro_rules! cryptsetup_token_plugin {
    ($plugin:ty) => {
        $crate::dlopen_notes! { required: cryptsetup_of_plugin; }

        mod exports {
            use super::*;
            use std::ffi::{c_char, c_int, c_void};
            use $crate::cryptsetup_token_util as util;
            use $crate::cryptsetup_util::library::crypt_device;

            // SAFETY: nothing else has these names, here and below, and libcryptsetup keeps to its own interface.
            #[unsafe(no_mangle)]
            pub extern "C" fn cryptsetup_token_version() -> *const c_char {
                util::TOKEN_VERSION.as_ptr().cast()
            }

            /// # Safety
            /// Only for libcryptsetup
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn cryptsetup_token_open_pin(
                cd: *mut crypt_device,
                token: c_int,
                pin: *const c_char,
                pin_size: usize,
                password: *mut *mut c_char,
                password_len: *mut usize,
                usrptr: *mut c_void,
            ) -> c_int {
                // SAFETY: see above.
                unsafe {
                    util::open_pin::<$plugin>(
                        cd,
                        token,
                        pin,
                        pin_size,
                        password,
                        password_len,
                        usrptr,
                    )
                }
            }

            /// # Safety
            /// Only for libcryptsetup
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn cryptsetup_token_open(
                cd: *mut crypt_device,
                token: c_int,
                password: *mut *mut c_char,
                password_len: *mut usize,
                usrptr: *mut c_void,
            ) -> c_int {
                let pin = std::ptr::null();
                // SAFETY: see above.
                unsafe {
                    util::open_pin::<$plugin>(cd, token, pin, 0, password, password_len, usrptr)
                }
            }

            /// # Safety
            /// Only for libcryptsetup
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn cryptsetup_token_buffer_free(buffer: *mut c_void, len: usize) {
                // SAFETY: see above.
                unsafe { util::buffer_free(buffer, len) }
            }

            /// # Safety
            /// Only for libcryptsetup
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn cryptsetup_token_dump(
                cd: *mut crypt_device,
                json: *const c_char,
            ) {
                // SAFETY: see above.
                unsafe { util::dump::<$plugin>(cd, json) }
            }

            /// # Safety
            /// Only for libcryptsetup
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn cryptsetup_token_validate(
                cd: *mut crypt_device,
                json: *const c_char,
            ) -> c_int {
                // SAFETY: see above.
                unsafe { util::validate::<$plugin>(cd, json) }
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_buffer() {
        assert_eq!(crypt_dump_buffer_to_hex_string(&[]), "");
        assert_eq!(crypt_dump_buffer_to_hex_string(&[1, 0xab]), "01 ab");
        let s = crypt_dump_buffer_to_hex_string(&[0; 33]);
        let line = ["00"; 16].join(" ");
        assert_eq!(s, [&line, &line, "00"].join(CRYPT_DUMP_LINE_SEP));
    }

    #[test]
    fn normalize_pin() {
        let normalize = |p: &[u8]| crypt_normalize_pin(p).map(|p| p.map(|p| p.to_vec()));
        assert_eq!(normalize(b""), Ok(None));
        assert_eq!(normalize(b"1234"), Ok(Some(b"1234".to_vec())));
        assert_eq!(normalize(b"1234\0"), Ok(Some(b"1234".to_vec())));
        assert_eq!(normalize(b"12\x0034"), Err(Errno::EINVAL));
    }

    #[test]
    fn version() {
        assert!(TOKEN_VERSION.contains(sd_shared::build::PROJECT_VERSION_FULL));
    }
}
