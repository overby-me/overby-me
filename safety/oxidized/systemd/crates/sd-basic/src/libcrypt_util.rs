//! `src/shared/libcrypt-util.c`: hashed passwords, with the methods that crypt(3) of the system knows.

use std::ffi::CString;
use std::ptr::{null, null_mut};

use crate::dlfcn_util::{copy_string, take_string};
use crate::env_util::secure_getenv;
use crate::log::LOG_DEBUG;
use crate::{Errno, Result, dlsym_table};

macro_rules! libcrypt {
    ($($name:ident $file:literal)*) => {$(
        dlsym_table! {
            struct $name($file, without note) {
                crypt_gensalt_ra:
                    fn(*const libc::c_char, libc::c_ulong, *const libc::c_char, libc::c_int) -> *mut libc::c_char,
                crypt_preferred_method: fn() -> *const libc::c_char,
                crypt_ra:
                    fn(*const libc::c_char, *const libc::c_char, *mut *mut libc::c_void, *mut libc::c_int)
                        -> *mut libc::c_char,
            }
        }

        impl From<&$name> for LibCrypt {
            fn from(l: &$name) -> Self {
                Self {
                    crypt_gensalt_ra: l.crypt_gensalt_ra,
                    crypt_preferred_method: l.crypt_preferred_method,
                    crypt_ra: l.crypt_ra,
                }
            }
        }
    )*};
}

struct LibCrypt {
    crypt_gensalt_ra: unsafe extern "C" fn(
        *const libc::c_char,
        libc::c_ulong,
        *const libc::c_char,
        libc::c_int,
    ) -> *mut libc::c_char,
    crypt_preferred_method: unsafe extern "C" fn() -> *const libc::c_char,
    crypt_ra: unsafe extern "C" fn(
        *const libc::c_char,
        *const libc::c_char,
        *mut *mut libc::c_void,
        *mut libc::c_int,
    ) -> *mut libc::c_char,
}

// The same library has a different name on Debian and openSUSE.
libcrypt! {
    LibCrypt2 "libcrypt.so.2"
    LibCrypt1 "libcrypt.so.1"
    LibCrypt11 "libcrypt.so.1.1"
}

fn libcrypt(log_level: i32) -> Result<LibCrypt> {
    dlopen_note!("libcrypt.so.2", suggested);
    LibCrypt2::get(LOG_DEBUG)
        .map(LibCrypt::from)
        .or_else(|_| LibCrypt1::get(LOG_DEBUG).map(LibCrypt::from))
        .or_else(|_| LibCrypt11::get(LOG_DEBUG).map(LibCrypt::from))
        .map_err(|e| log_full_errno!(log_level, e, "Failed to load libcrypt"))
}

pub fn dlopen_libcrypt(log_level: i32) -> Result {
    libcrypt(log_level).map(drop)
}

pub fn make_salt() -> Result<String> {
    let l = libcrypt(LOG_DEBUG)?;
    let prefix = secure_getenv("SYSTEMD_CRYPT_PREFIX").or_else(|| {
        // SAFETY: has no arguments.
        let method = unsafe { (l.crypt_preferred_method)() };
        // SAFETY: a constant string, or NULL if the library was built without any strong method.
        unsafe { copy_string(method) }
    });
    log_debug!(
        "Generating salt for hash prefix: {}",
        prefix.as_deref().unwrap_or("(null)")
    );
    let prefix = prefix
        .map(CString::new)
        .transpose()
        .map_err(|_e| Errno::EINVAL)?;
    let prefix = prefix.as_ref().map_or(null(), |p| p.as_ptr());

    // SAFETY: the prefix is a string or NULL, and without random bytes the library gets its own.
    let salt = unsafe { (l.crypt_gensalt_ra)(prefix, 0, null(), 0) };
    if salt.is_null() {
        return Err(Errno::last());
    }
    // SAFETY: a string from malloc(), which the library leaves to us.
    unsafe { take_string(salt) }.ok_or(Errno::EINVAL)
}

fn crypt(password: &str, setting: &str) -> Result<String> {
    let l = libcrypt(LOG_DEBUG)?;
    let password = CString::new(password).map_err(|_e| Errno::EINVAL)?;
    let setting = CString::new(setting).map_err(|_e| Errno::EINVAL)?;
    let (mut data, mut size) = (null_mut(), 0);
    Errno::clear();
    // SAFETY: both strings outlive the call. The library allocates `data`, since that is NULL.
    let p = unsafe {
        (l.crypt_ra)(
            password.as_ptr(),
            setting.as_ptr(),
            &raw mut data,
            &raw mut size,
        )
    };
    let r = if p.is_null() {
        let e = Errno::last();
        Err(if e == Errno::from_raw(0) {
            Errno::EINVAL
        } else {
            e
        })
    } else {
        // SAFETY: a string, which is a part of `data`.
        unsafe { copy_string(p) }.ok_or(Errno::EINVAL)
    };
    if !data.is_null() {
        // The library has kept the password in there.
        // SAFETY: the library has stored the size as well.
        unsafe { libc::explicit_bzero(data, size as usize) };
        // SAFETY: from malloc(), and the result is a copy.
        unsafe { libc::free(data) };
    }
    r
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt = make_salt().map_err(|e| log_debug_errno!(e, "Failed to generate salt"))?;
    crypt(password, &salt).map_err(|e| log_debug_errno!(e, "crypt_ra() failed"))
}

/// A method that is not known does not match.
pub fn test_password_one(hashed_password: &str, password: &str) -> Result<bool> {
    dlopen_libcrypt(LOG_DEBUG)?;
    match crypt(password, hashed_password) {
        Ok(k) => Ok(k == hashed_password),
        Err(e @ Errno::ENOMEM) => Err(e),
        Err(_) => Ok(false),
    }
}

pub fn test_password_many<T: AsRef<str>>(hashed_password: &[T], password: &str) -> Result<bool> {
    for h in hashed_password {
        if test_password_one(h.as_ref(), password)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// False for what crypt(5) says is certainly something else. Locked passwords, which start with
/// exclamation marks, are fine, even the empty one.
pub fn looks_like_hashed_password(s: &str) -> bool {
    !matches!(s.trim_start_matches('!'), "x" | "*")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_like_hashed_password_test() {
        for s in ["!", "", "$1$foo", "!$1$foo", "!!"] {
            assert!(looks_like_hashed_password(s), "{s}");
        }
        for s in ["x", "*", "!*", "!x"] {
            assert!(!looks_like_hashed_password(s), "{s}");
        }
    }

    /// `TEST(make_salt)` and `TEST(hash_password)`, as far as there is a libcrypt.
    #[test]
    fn hash_password_test() {
        if dlopen_libcrypt(LOG_DEBUG).is_err() {
            eprintln!("libcrypt is not available, nothing tested");
            return;
        }
        let salts: Vec<_> = (0..10).map(|_| make_salt().unwrap()).collect();
        assert!((0..10).all(|i| !salts[..i].contains(&salts[i])));

        for hash in [
            "ew3bU1.hoKk4o",
            "$1$gc5rWpTB$wK1aul1PyBn9AX1z93stk1",
            "$2b$12$BlqcGkB/7BFvNMXKGxDea.5/8D6FTny.cbNcHW/tqcrcyo6ZJd8u2",
            "$5$lGhDrcrao9zb5oIK$05KlOVG3ocknx/ThreqXE/gk.XzFFBMTksc4t2CPDUD",
            "$6$c7wB/3GiRk0VHf7e$zXJ7hN0aLZapE.iO4mn/oHu6.prsXTUG/5k1AxpgR85ELolyAcaIGRgzfwJs3isTChMDBjnthZyaMCfCNxo9I.",
            "$y$j9T$$9cKOWsAm4m97WiYk61lPPibZpy3oaGPIbsL4koRe/XD",
        ] {
            // Many distributions leave out the weak methods.
            let unsupported = crypt("ppp", hash).map_or(true, |h| h.starts_with('*'));
            assert_eq!(test_password_one(hash, "ppp"), Ok(!unsupported), "{hash}");
            assert!(!unsupported || !hash.starts_with("$y$"));
        }

        for i in ["abc123", "h⸿sło"] {
            let hashed = hash_password(i).unwrap();
            assert_eq!(test_password_one(&hashed, i), Ok(true));
            assert_ne!(test_password_one(i, &hashed), Ok(true));
            assert_eq!(test_password_one(&hashed, "foobar"), Ok(false));
            assert_eq!(test_password_many(&[&hashed], i), Ok(true));
            assert_eq!(test_password_many(&[&hashed], "foobar"), Ok(false));
            assert_eq!(
                test_password_many(&[&hashed, &hashed, &hashed], "foobar"),
                Ok(false)
            );
            // There is no method W.
            for first in [
                "$y$j9T$dlCXwkX0GC5L6B8Gf.4PN/$VCyEH",
                "$W$j9T$dlCXwkX0GC5L6B8Gf.4PN/$VCyEH",
            ] {
                let l = [first, &hashed, "$y$j9T$SAayASazWZIQeJd9AS02m/$"];
                assert_eq!(test_password_many(&l, i), Ok(true));
                assert_eq!(test_password_many(&l, ""), Ok(false));
            }
        }
    }
}
