//! `src/locale/xkbcommon-util.c`: whether a keyboard layout exists, which only libxkbcommon can tell. It is loaded when
//! it is needed.

use std::ffi::{CString, c_char, c_int, c_void};

use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, dlsym_table, log_debug};

dlsym_table! {
    struct LibXkbCommon("libxkbcommon.so.0") {
        xkb_context_new: fn(c_int) -> *mut c_void,
        xkb_context_unref: fn(*mut c_void),
        xkb_context_set_log_fn: fn(*mut c_void, unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void)),
        xkb_keymap_new_from_names: fn(*mut c_void, *const XkbRuleNames, c_int) -> *mut c_void,
        xkb_keymap_unref: fn(*mut c_void),
    }
}

/// `struct xkb_rule_names`
#[repr(C)]
struct XkbRuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

const XKB_CONTEXT_NO_ENVIRONMENT_NAMES: c_int = 1 << 1;

/// `args` is a `va_list`, which on the architectures we support is passed as a pointer.
unsafe extern "C" fn log_xkb(_: *mut c_void, _: c_int, format: *const c_char, args: *mut c_void) {
    unsafe extern "C" {
        fn vsnprintf(s: *mut c_char, n: usize, format: *const c_char, args: *mut c_void) -> c_int;
    }
    let mut buffer = [0u8; 2048];
    // SAFETY: the buffer is as large as said, and format and arguments are the library's.
    let n = unsafe { vsnprintf(buffer.as_mut_ptr().cast(), buffer.len(), format, args) };
    let n = usize::try_from(n).unwrap_or(0).min(buffer.len() - 1);
    log_debug!(
        "libxkbcommon: {}",
        String::from_utf8_lossy(&buffer[..n]).trim_end()
    );
}

/// EOPNOTSUPP without the library, EINVAL if there is no such keymap.
pub fn verify_xkb_rmlvo(
    model: Option<&str>,
    layout: Option<&str>,
    variant: Option<&str>,
    options: Option<&str>,
) -> Result {
    let lib = LibXkbCommon::get(LOG_DEBUG)?;

    let c = |s: Option<&str>| {
        s.map(|s| CString::new(s).ok().ok_or(Errno::EINVAL))
            .transpose()
    };
    let (model, layout, variant, options) = (c(model)?, c(layout)?, c(variant)?, c(options)?);
    let p = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    let names = XkbRuleNames {
        rules: std::ptr::null(),
        model: p(&model),
        layout: p(&layout),
        variant: p(&variant),
        options: p(&options),
    };

    // SAFETY: takes flags only.
    let context = unsafe { (lib.xkb_context_new)(XKB_CONTEXT_NO_ENVIRONMENT_NAMES) };
    if context.is_null() {
        return Err(Errno::ENOMEM);
    }
    // SAFETY: the context is valid until its release below, and the function has the signature that is asked for.
    unsafe { (lib.xkb_context_set_log_fn)(context, log_xkb) };
    // SAFETY: the strings live as long as the names, which the library does not keep.
    let keymap = unsafe { (lib.xkb_keymap_new_from_names)(context, &raw const names, 0) };
    if !keymap.is_null() {
        // SAFETY: ours, and not used anymore.
        unsafe { (lib.xkb_keymap_unref)(keymap) };
    }
    // SAFETY: ours, and not used anymore.
    unsafe { (lib.xkb_context_unref)(context) };
    if keymap.is_null() {
        return Err(Errno::EINVAL);
    }
    Ok(())
}
