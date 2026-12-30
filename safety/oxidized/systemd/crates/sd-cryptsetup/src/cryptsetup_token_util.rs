//! What the token plugins of libcryptsetup have in common: `cryptsetup-token.h` and `cryptsetup-token-util.c` of
//! `src/cryptsetup/cryptsetup-tokens`.
//!
//! A plugin implements [`TokenPlugin`], and `cryptsetup_token_plugin!` exports the functions that libcryptsetup looks up. It
//! looks for them with a symbol version, which Cargo cannot give to a `cdylib`: see build.rs of the plugins.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null;

use sd_basic::errno::strerror;
use sd_basic::memory_util::{Erased, explicit_bzero_safe};
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::{Errno, Result};
use sd_shared::cryptsetup_util::plugin::{
    CRYPT_LOG_DEBUG, CRYPT_LOG_ERROR, CRYPT_LOG_NORMAL, CRYPT_LOG_VERBOSE, LibraryOfPlugin,
    crypt_device, library_of_plugin, log_message,
};

/// How `cryptsetup luksDump` indents the lines after the first one.
pub const CRYPT_DUMP_LINE_SEP: &str = "\n\t            ";

/// The LUKS2 device that a plugin is called for.
#[derive(Clone, Copy)]
pub enum TokenDevice {
    OfLibrary(&'static LibraryOfPlugin, *mut crypt_device),
    /// The plugin is part of the program, without the library.
    OfProgram,
}

impl TokenDevice {
    /// # Safety
    /// `cd` is a context of libcryptsetup, valid for as long as this is used.
    pub unsafe fn new(cd: *mut crypt_device) -> Result<Self> {
        library_of_plugin().map(|lib| Self::OfLibrary(lib, cd))
    }

    /// `crypt_logf()`: whoever uses libcryptsetup decides what becomes of the message.
    pub fn log(&self, level: c_int, message: &str) {
        let Self::OfLibrary(lib, cd) = self else {
            log_message(level, message);
            return;
        };
        let message = CString::new(message.replace('\0', "")).unwrap_or_default();
        // SAFETY: the context is valid, and the format takes one string.
        unsafe { (lib.crypt_logf)(*cd, level, c"%s".as_ptr(), message.as_ptr()) };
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
    /// The passphrase of the key slot of a token. `ENOANO` if it takes a PIN, or another one. `usrptr` is what the caller passed to
    /// `crypt_activate_by_token_pin()`.
    ///
    /// # Safety
    /// `usrptr` is NULL or what upstream defines for the plugin.
    unsafe fn open(
        cd: TokenDevice,
        token: c_int,
        json: &str,
        pin: &[u8],
        usrptr: *mut c_void,
    ) -> Result<Erased>;

    /// Prints the token for `cryptsetup luksDump`.
    fn dump(cd: TokenDevice, json: &str);

    /// Whether it is a token of this type.
    fn validate(cd: TokenDevice, json: &str) -> Result<bool>;
}

/// `"1.0"` is the version of the plugins.
pub const TOKEN_VERSION: &str = concat!("1.0 systemd-v", "262.2", " (", "262.2", ")\0");

/// Neither a panic nor an error gets into a program of others, other than as a negative errno.
fn guard(f: impl FnOnce() -> Result<c_int>) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => -(e as c_int),
        Err(_) => -libc::ENOTRECOVERABLE,
    }
}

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
    guard(|| {
        let lib = library_of_plugin()?;
        let pin = if pin.is_null() {
            &[]
        } else {
            // SAFETY: the caller says that the PIN has this size, and keeps it until we return.
            unsafe { std::slice::from_raw_parts(pin.cast(), pin_size) }
        };
        let mut json = null();
        // SAFETY: the caller passes a valid context, and `json` is only written to.
        let r = unsafe { (lib.crypt_token_json_get)(cd, token, &raw mut json) };
        if r < 0 || json.is_null() {
            return Err(Errno::from_raw(-r));
        }
        // SAFETY: this is a string of the context, and no plugin changes a token.
        let json = unsafe { CStr::from_ptr(json) }.to_str();
        let json = json.map_err(|_not_utf8| Errno::EINVAL)?;
        let cd = TokenDevice::OfLibrary(lib, cd);
        // SAFETY: `usrptr` is what the caller of crypt_activate_by_token_pin() passed for this plugin.
        let key = unsafe { P::open(cd, token, json, pin, usrptr) }?;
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
        Ok(0)
    })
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
unsafe fn with_json(
    cd: *mut crypt_device,
    json: *const c_char,
    f: impl FnOnce(TokenDevice, &str) -> Result<c_int>,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes a valid context.
        let cd = unsafe { TokenDevice::new(cd) }?;
        // SAFETY: the caller passes a string, which is there until we return.
        let json = unsafe { CStr::from_ptr(json) };
        f(cd, json.to_str().map_err(|_not_utf8| Errno::EINVAL)?)
    })
}

/// # Safety
/// As libcryptsetup calls `cryptsetup_token_dump()`.
pub unsafe fn dump<P: TokenPlugin>(cd: *mut crypt_device, json: *const c_char) {
    // SAFETY: as the caller says.
    unsafe {
        with_json(cd, json, |cd, json| {
            P::dump(cd, json);
            Ok(0)
        })
    };
}

/// 0 if it is a token for this plugin, 1 or an error if not
///
/// # Safety
/// As libcryptsetup calls `cryptsetup_token_validate()`.
pub unsafe fn validate<P: TokenPlugin>(cd: *mut crypt_device, json: *const c_char) -> c_int {
    // SAFETY: as the caller says.
    unsafe {
        with_json(cd, json, |cd, json| {
            P::validate(cd, json).map(|valid| c_int::from(!valid))
        })
    }
}

#[cfg(cryptsetup_in_rust)]
mod in_program {
    use std::marker::PhantomData;

    use super::*;
    use crate::{luks2_fido2, luks2_pkcs11, luks2_tpm2};
    use sd_shared::cryptsetup_util::token::{Handler, register};

    struct InProgram<P>(PhantomData<fn() -> P>);

    impl<P: TokenPlugin> Handler for InProgram<P> {
        unsafe fn open(
            &self,
            token: c_int,
            json: &str,
            pin: Option<&[u8]>,
            usrptr: *mut c_void,
        ) -> Result<Erased> {
            let pin = pin.unwrap_or_default();
            // SAFETY: as the caller says.
            unsafe { P::open(TokenDevice::OfProgram, token, json, pin, usrptr) }
        }

        fn validate(&self, json: &str) -> bool {
            P::validate(TokenDevice::OfProgram, json) == Ok(true)
        }
    }

    fn add<P: TokenPlugin + 'static>(kind: &str) -> Result {
        register(kind, &InProgram::<P>(PhantomData))
    }

    pub fn register_token_plugins() -> Result {
        add::<luks2_fido2::Fido2Plugin>(luks2_fido2::TOKEN_NAME)?;
        add::<luks2_pkcs11::Pkcs11Plugin>(luks2_pkcs11::TOKEN_NAME)?;
        add::<luks2_tpm2::Tpm2Plugin>(luks2_tpm2::TOKEN_NAME)
    }
}

/// `sd-luks` loads no plugins, so a program that wants to open tokens has them itself. For once in a program. With libcryptsetup there is
/// nothing to do.
pub fn register_token_plugins() -> Result {
    #[cfg(cryptsetup_in_rust)]
    in_program::register_token_plugins()?;
    Ok(())
}

/// Exports the functions of libcryptsetup.h's section about external tokens.
#[macro_export]
macro_rules! cryptsetup_token_plugin {
    ($plugin:ty) => {
        $crate::dlopen_notes! { required: "libcryptsetup.so.12"; }

        mod exports {
            use super::*;
            use std::ffi::{c_char, c_int, c_void};
            use $crate::cryptsetup_token_util as util;
            use $crate::cryptsetup_util::plugin::crypt_device;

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
