//! `src/shared/password-quality-util-pwquality.c`: libpwquality is loaded when it is needed.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};

use crate::dlfcn_util::{copy_string, take_string};
use crate::errno::errno_is_not_supported;
use crate::log::LOG_DEBUG;
use crate::memory_util::explicit_bzero_safe;
use crate::{Errno, Result, dlsym_table};

const N_SUGGESTIONS: usize = 6;

const PWQ_SETTING_DICT_PATH: c_int = 10;
const PWQ_SETTING_DICT_CHECK: c_int = 15;
const PWQ_MAX_ERROR_MESSAGE_LEN: usize = 256;

dlsym_table! {
    struct LibPwquality("libpwquality.so.1") {
        pwquality_check: fn(*mut c_void, *const c_char, *const c_char, *const c_char, *mut *mut c_void) -> c_int,
        pwquality_default_settings: fn() -> *mut c_void,
        pwquality_free_settings: fn(*mut c_void),
        pwquality_generate: fn(*mut c_void, c_int, *mut *mut c_char) -> c_int,
        pwquality_get_str_value: fn(*mut c_void, c_int, *mut *const c_char) -> c_int,
        pwquality_read_config: fn(*mut c_void, *const c_char, *mut *mut c_void) -> c_int,
        pwquality_set_int_value: fn(*mut c_void, c_int, c_int) -> c_int,
        pwquality_strerror: fn(*mut c_char, usize, c_int, *mut c_void) -> *const c_char,
    }
}

pub fn dlopen_pwquality(log_level: i32) -> Result {
    LibPwquality::get(log_level).map(drop)
}

struct Settings {
    lib: &'static LibPwquality,
    pwq: *mut c_void,
}

impl Drop for Settings {
    fn drop(&mut self) {
        // SAFETY: the library allocated them, and nothing refers to them any more.
        unsafe { (self.lib.pwquality_free_settings)(self.pwq) }
    }
}

impl Settings {
    fn new() -> Result<Self> {
        let lib = LibPwquality::get(LOG_DEBUG)?;
        // SAFETY: has no arguments.
        let pwq = unsafe { (lib.pwquality_default_settings)() };
        if pwq.is_null() {
            return Err(Errno::ENOMEM);
        }
        let settings = Self { lib, pwq };

        let mut auxerror = null_mut();
        // SAFETY: the settings are valid, and without a file name the default one is read.
        let r = unsafe { (lib.pwquality_read_config)(pwq, null(), &raw mut auxerror) };
        if r < 0 {
            log_debug!(
                "Failed to read libpwquality configuration, ignoring: {}",
                settings.strerror(r, auxerror)
            );
        }
        settings.maybe_disable_dictionary();
        Ok(settings)
    }

    fn strerror(&self, r: c_int, auxerror: *mut c_void) -> String {
        let mut buf: [c_char; PWQ_MAX_ERROR_MESSAGE_LEN] = [0; _];
        // SAFETY: the buffer comes with its size. `auxerror` is released, and nobody uses it after this.
        let s = unsafe { (self.lib.pwquality_strerror)(buf.as_mut_ptr(), buf.len(), r, auxerror) };
        // SAFETY: NULL, a constant string, or one in the buffer.
        unsafe { copy_string(s) }.unwrap_or_default()
    }

    /// Without its dictionary the library would reject every password.
    fn maybe_disable_dictionary(&self) {
        let mut path = null();
        // SAFETY: the settings are valid, and the string is theirs.
        let r = unsafe {
            (self.lib.pwquality_get_str_value)(self.pwq, PWQ_SETTING_DICT_PATH, &raw mut path)
        };
        if r < 0 {
            log_debug!(
                "Failed to read libpwquality dictionary path, ignoring: {}",
                self.strerror(r, null_mut())
            );
            return;
        }
        let path = if path.is_null() {
            c""
        } else {
            // SAFETY: a string of the settings, which keep it until the path is set again.
            unsafe { CStr::from_ptr(path) }
        };
        if path.is_empty() {
            log_debug!("Weird, no dictionary file configured, ignoring.");
            return;
        }
        match nix::unistd::access(path, nix::unistd::AccessFlags::F_OK) {
            Ok(()) => return,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                let path = path.to_string_lossy();
                log_debug_errno!(
                    e,
                    "Failed to check if dictionary file {path} exists, ignoring"
                );
                return;
            }
        }
        // SAFETY: the settings are valid.
        let r = unsafe { (self.lib.pwquality_set_int_value)(self.pwq, PWQ_SETTING_DICT_CHECK, 0) };
        if r < 0 {
            log_debug!(
                "Failed to disable libpwquality dictionary check, ignoring: {}",
                self.strerror(r, null_mut())
            );
        }
    }

    fn generate(&self) -> std::result::Result<String, String> {
        let mut password = null_mut();
        // SAFETY: the settings are valid, and the result is stored in our variable.
        let r = unsafe { (self.lib.pwquality_generate)(self.pwq, 64, &raw mut password) };
        if r < 0 {
            return Err(self.strerror(r, null_mut()));
        }
        // SAFETY: a string from malloc(), which the library leaves to us.
        Ok(unsafe { take_string(password) }.unwrap_or_default())
    }
}

/// Prints some. Without the library there are none, which is no error.
pub fn suggest_passwords() -> Result {
    let settings = match Settings::new() {
        Ok(settings) => settings,
        Err(e) if errno_is_not_supported(e) => return Ok(()),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to allocate libpwquality context"
            ));
        }
    };
    let mut line = String::from("Password suggestions:");
    for _ in 0..N_SUGGESTIONS {
        let mut password = settings.generate().map_err(|e| {
            log_error!("Failed to generate password, ignoring: {e}");
            Errno::EIO
        })?;
        line.push(' ');
        line += &password;
        // SAFETY: zeros are UTF-8.
        explicit_bzero_safe(unsafe { password.as_bytes_mut() });
    }
    println!("{line}");
    // SAFETY: see above.
    explicit_bzero_safe(unsafe { line.as_bytes_mut() });
    Ok(())
}

/// Returns what is wrong with it. `EOPNOTSUPP` without the library.
pub fn check_password_quality(
    password: &str,
    old: Option<&str>,
    username: Option<&str>,
) -> Result<Option<String>> {
    let settings = Settings::new()
        .map_err(|e| log_debug_errno!(e, "Failed to allocate libpwquality context"))?;
    let c = |s: &str| CString::new(s).map_err(|_e| Errno::EINVAL);
    let password = c(password)?;
    let old = old.map(c).transpose()?;
    let username = username.map(c).transpose()?;

    let or_null = |s: &Option<CString>| s.as_ref().map_or(null(), |s| s.as_ptr());
    let mut auxerror = null_mut();
    // SAFETY: the settings are valid, and all strings outlive the call.
    let r = unsafe {
        (settings.lib.pwquality_check)(
            settings.pwq,
            password.as_ptr(),
            or_null(&old),
            or_null(&username),
            &raw mut auxerror,
        )
    };
    let mut password = password.into_bytes();
    explicit_bzero_safe(&mut password);
    Ok((r < 0).then(|| settings.strerror(r, auxerror)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality() {
        if let Err(e) = dlopen_pwquality(LOG_DEBUG) {
            assert_eq!(check_password_quality("foobar", None, None), Err(e));
            eprintln!("libpwquality is not installed, not testing it.");
            return;
        }
        let settings = Settings::new().unwrap();
        let good = settings.generate().unwrap();
        assert_eq!(check_password_quality(&good, None, Some("root")), Ok(None));
        for bad in ["", "a", "root", "aaaaaaaaaaaa"] {
            assert!(
                check_password_quality(bad, None, Some("root"))
                    .unwrap()
                    .is_some_and(|e| !e.is_empty())
            );
        }
        assert!(
            check_password_quality(&good, Some(&good), None)
                .unwrap()
                .is_some()
        );
    }
}
