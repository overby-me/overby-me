//! What a token plugin may call of libcryptsetup. A program that uses this crate instead exports these functions, so that a plugin finds them
//! whether it was linked against libcryptsetup or looks for them itself: crates/cryptsetup/build.rs.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int};

use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE};
use sd_basic::log_full;

/// What plugins get for a `struct crypt_device`: they only pass it on.
pub struct PluginContext {
    tokens: BTreeMap<c_int, CString>,
    /// So that nobody shares it with another thread
    _single: RefCell<()>,
}

impl PluginContext {
    /// With the text of each token, which stays where it is as long as the context does.
    pub fn new(tokens: impl Iterator<Item = (c_int, String)>) -> Self {
        let tokens = tokens.filter_map(|(i, json)| Some((i, CString::new(json).ok()?)));
        Self {
            tokens: tokens.collect(),
            _single: RefCell::new(()),
        }
    }
}

/// `crypt_token_json_get()`. Returns the number of the token.
///
/// # Safety
/// `cd` is the context that the plugin was called with, and `json` a place for the result.
#[cfg_attr(cryptsetup_in_rust, unsafe(no_mangle))]
pub unsafe extern "C" fn crypt_token_json_get(
    cd: *const PluginContext,
    token: c_int,
    json: *mut *const c_char,
) -> c_int {
    // SAFETY: as the caller says.
    let Some(cd) = (unsafe { cd.as_ref() }) else {
        return -libc::EINVAL;
    };
    match cd.tokens.get(&token) {
        Some(text) if !json.is_null() => {
            // SAFETY: as the caller says.
            unsafe { json.write(text.as_ptr()) };
            token
        }
        _ => -libc::EINVAL,
    }
}

/// `crypt_log()`: like the messages of this crate.
///
/// # Safety
/// `message` is a string or NULL.
#[cfg_attr(cryptsetup_in_rust, unsafe(no_mangle))]
pub unsafe extern "C" fn crypt_log(
    _cd: *const PluginContext,
    level: c_int,
    message: *const c_char,
) {
    if message.is_null() {
        return;
    }
    let level = match level {
        0 => LOG_NOTICE,
        2 => LOG_INFO,
        -1 | -2 => LOG_DEBUG,
        _ => LOG_ERR,
    };
    // SAFETY: as the caller says.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    log_full!(level, "{}", message.trim_end_matches('\n'));
}

unsafe extern "C" {
    /// The crate libc does not have it.
    fn vsnprintf(
        buffer: *mut c_char,
        size: usize,
        format: *const c_char,
        arguments: std::ffi::VaList<'_>,
    ) -> c_int;
}

/// `crypt_logf()`. Longer messages are cut off.
///
/// # Safety
/// `format` is a string for `printf()`, and the arguments are what it says.
#[cfg_attr(cryptsetup_in_rust, unsafe(no_mangle))]
pub unsafe extern "C" fn crypt_logf(
    cd: *const PluginContext,
    level: c_int,
    format: *const c_char,
    arguments: ...
) {
    let mut buffer = [0 as c_char; 4096];
    // SAFETY: the size is that of the buffer, and the rest is as the caller says.
    let n = unsafe { vsnprintf(buffer.as_mut_ptr(), buffer.len(), format, arguments) };
    if n > 0 {
        // SAFETY: the function has ended the string.
        unsafe { crypt_log(cd, level, buffer.as_ptr()) };
    }
}

#[cfg(test)]
#[path = "tests/plugin_api.rs"]
mod tests;
