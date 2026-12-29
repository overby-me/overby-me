//! `src/shared/apparmor-util.c`: the library of AppArmor.
//!
//! Without [`HAVE_APPARMOR`] nothing here does anything, as in a build of upstream's with -Dapparmor=disabled.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

use crate::config::HAVE_APPARMOR;
use crate::dlfcn_util::take_string;
use crate::fileio::read_boolean_file;
use crate::log::LOG_DEBUG;
use crate::{Errno, Result, dlsym_table};

dlsym_table! {
    pub struct LibApparmor("libapparmor.so.1") {
        aa_change_onexec: fn(*const c_char) -> c_int,
        aa_change_profile: fn(*const c_char) -> c_int,
        aa_features_new_from_kernel: fn(*mut *mut c_void) -> c_int,
        aa_features_unref: fn(*mut c_void),
        aa_policy_cache_dir_path_preview: fn(*mut c_void, c_int, *const c_char) -> *mut c_char,
        aa_policy_cache_new: fn(*mut *mut c_void, *mut c_void, c_int, *const c_char, u16) -> c_int,
        aa_policy_cache_replace_all: fn(*mut c_void, *mut c_void) -> c_int,
        aa_policy_cache_unref: fn(*mut c_void),
    }
}

pub fn dlopen_libapparmor(log_level: i32) -> Result<&'static LibApparmor> {
    if !HAVE_APPARMOR {
        log_full!(log_level, "libapparmor support is not compiled in.");
        return Err(Errno::EOPNOTSUPP);
    }
    LibApparmor::get(log_level)
}

pub fn mac_apparmor_use() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    if !HAVE_APPARMOR {
        return false;
    }
    *CACHED.get_or_init(
        || match read_boolean_file("/sys/module/apparmor/parameters/enabled") {
            Ok(enabled) => enabled && dlopen_libapparmor(LOG_DEBUG).is_ok(),
            Err(e) => {
                if e != Errno::ENOENT {
                    log_debug_errno!(
                        e,
                        "Failed to read and parse /sys/module/apparmor/parameters/enabled, assuming AppArmor is not available"
                    );
                }
                false
            }
        },
    )
}

/// What the kernel supports, `aa_features`.
pub struct Features {
    lib: &'static LibApparmor,
    features: *mut c_void,
}

impl Drop for Features {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { (self.lib.aa_features_unref)(self.features) };
    }
}

/// Compiled profiles for a set of features, `aa_policy_cache`.
pub struct PolicyCache {
    lib: &'static LibApparmor,
    cache: *mut c_void,
}

impl Drop for PolicyCache {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { (self.lib.aa_policy_cache_unref)(self.cache) };
    }
}

impl LibApparmor {
    /// The profile that this thread changes to when it executes something.
    pub fn change_onexec(&self, profile: &str) -> Result {
        let profile = CString::new(profile).map_err(|_e| Errno::EINVAL)?;
        // SAFETY: a string.
        Errno::result(unsafe { (self.aa_change_onexec)(profile.as_ptr()) }).map(drop)
    }

    pub fn change_profile(&self, profile: &CStr) -> Result {
        // SAFETY: a string.
        Errno::result(unsafe { (self.aa_change_profile)(profile.as_ptr()) }).map(drop)
    }

    pub fn features_from_kernel(&'static self) -> Result<Features> {
        let mut features = null_mut();
        // SAFETY: the pointer is valid for the call.
        Errno::result(unsafe { (self.aa_features_new_from_kernel)(&raw mut features) })?;
        Ok(Features {
            lib: self,
            features,
        })
    }
}

impl Features {
    /// Where [`Self::policy_cache()`] looks for the profiles of `directory`.
    pub fn policy_cache_dir(&self, directory: &CStr) -> Result<String> {
        // SAFETY: the features are there as long as `self`, and the directory is a string.
        let path = unsafe {
            (self.lib.aa_policy_cache_dir_path_preview)(
                self.features,
                libc::AT_FDCWD,
                directory.as_ptr(),
            )
        };
        if path.is_null() {
            return Err(Errno::last());
        }
        // SAFETY: from asprintf(), and ours.
        unsafe { take_string(path) }.ok_or(Errno::ENOMEM)
    }

    /// `ENOENT` if there is none. It is never created.
    pub fn policy_cache(&self, directory: &CStr) -> Result<PolicyCache> {
        let mut cache = null_mut();
        // SAFETY: the pointer is valid for the call, the features are there, and the directory is a string.
        Errno::result(unsafe {
            (self.lib.aa_policy_cache_new)(
                &raw mut cache,
                self.features,
                libc::AT_FDCWD,
                directory.as_ptr(),
                0,
            )
        })?;
        Ok(PolicyCache {
            lib: self.lib,
            cache,
        })
    }
}

impl PolicyCache {
    /// Loads all profiles into the kernel.
    pub fn replace_all(&self) -> Result {
        // SAFETY: the cache is there as long as `self`. Without an interface the library takes that of the kernel.
        Errno::result(unsafe { (self.lib.aa_policy_cache_replace_all)(self.cache, null_mut()) })
            .map(drop)
    }
}
