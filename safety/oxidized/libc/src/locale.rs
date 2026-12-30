//! Languages. There are two locales here: `C`, and `C.UTF-8` for every name that ends in UTF-8. Only what counts as a character differs.
//! Months, numbers and messages are English, whatever the environment says.
use crate::util::bytes;
use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};
use libc::{lconv, nl_item};

static UTF8: AtomicBool = AtomicBool::new(false);

pub fn is_utf8() -> bool {
    UTF8.load(Ordering::Relaxed)
}

fn names_utf8(name: &[u8]) -> bool {
    let codeset = name.split(|c| *c == b'.').nth(1).unwrap_or(b"");
    let codeset = codeset.split(|c| *c == b'@').next().unwrap_or(b"");
    codeset.eq_ignore_ascii_case(b"UTF-8") || codeset.eq_ignore_ascii_case(b"UTF8")
}

#[no_mangle]
pub unsafe extern "C" fn setlocale(category: c_int, name: *const c_char) -> *mut c_char {
    let about_characters = matches!(category, libc::LC_CTYPE | libc::LC_ALL);
    if !name.is_null() && about_characters {
        let mut name = bytes(name);
        if name.is_empty() {
            for variable in [c"LC_ALL", c"LC_CTYPE", c"LANG"] {
                let value = crate::env::getenv(variable.as_ptr());
                if !value.is_null() && *value != 0 {
                    name = bytes(value);
                    break;
                }
            }
        }
        UTF8.store(names_utf8(name), Ordering::Relaxed);
    }
    if about_characters && is_utf8() {
        c"C.UTF-8"
    } else {
        c"C"
    }
    .as_ptr()
    .cast_mut()
}

#[no_mangle]
pub extern "C" fn newlocale(
    _mask: c_int,
    _name: *const c_char,
    _base: libc::locale_t,
) -> libc::locale_t {
    (&raw const UTF8).cast_mut().cast()
}

#[no_mangle]
pub extern "C" fn duplocale(l: libc::locale_t) -> libc::locale_t {
    l
}

#[no_mangle]
pub extern "C" fn uselocale(_l: libc::locale_t) -> libc::locale_t {
    (&raw const UTF8).cast_mut().cast()
}

#[no_mangle]
pub extern "C" fn freelocale(_l: libc::locale_t) {}

#[no_mangle]
pub extern "C" fn nl_langinfo(item: nl_item) -> *mut c_char {
    match item {
        libc::CODESET if is_utf8() => c"UTF-8",
        libc::CODESET => c"ANSI_X3.4-1968",
        libc::RADIXCHAR => c".",
        libc::YESEXPR => c"^[yY]",
        libc::NOEXPR => c"^[nN]",
        libc::D_T_FMT => c"%a %b %e %H:%M:%S %Y",
        libc::D_FMT => c"%m/%d/%y",
        libc::T_FMT => c"%H:%M:%S",
        libc::T_FMT_AMPM => c"%I:%M:%S %p",
        libc::AM_STR => c"AM",
        libc::PM_STR => c"PM",
        _ => c"",
    }
    .as_ptr()
    .cast_mut()
}

#[repr(transparent)]
struct Conv(lconv);
// SAFETY: nobody writes to it.
unsafe impl Sync for Conv {}

const EMPTY: *mut c_char = c"".as_ptr().cast_mut();
static CONV: Conv = Conv(lconv {
    decimal_point: c".".as_ptr().cast_mut(),
    thousands_sep: EMPTY,
    grouping: EMPTY,
    int_curr_symbol: EMPTY,
    currency_symbol: EMPTY,
    mon_decimal_point: EMPTY,
    mon_thousands_sep: EMPTY,
    mon_grouping: EMPTY,
    positive_sign: EMPTY,
    negative_sign: EMPTY,
    int_frac_digits: c_char::MAX,
    frac_digits: c_char::MAX,
    p_cs_precedes: c_char::MAX,
    p_sep_by_space: c_char::MAX,
    n_cs_precedes: c_char::MAX,
    n_sep_by_space: c_char::MAX,
    p_sign_posn: c_char::MAX,
    n_sign_posn: c_char::MAX,
    int_p_cs_precedes: c_char::MAX,
    int_p_sep_by_space: c_char::MAX,
    int_n_cs_precedes: c_char::MAX,
    int_n_sep_by_space: c_char::MAX,
    int_p_sign_posn: c_char::MAX,
    int_n_sign_posn: c_char::MAX,
});

#[no_mangle]
pub extern "C" fn localeconv() -> *mut lconv {
    (&raw const CONV.0).cast_mut()
}

/// Messages of programs are not translated.
#[no_mangle]
pub extern "C" fn dgettext(_domain: *const c_char, message: *const c_char) -> *mut c_char {
    message.cast_mut()
}

#[no_mangle]
pub extern "C" fn gettext(message: *const c_char) -> *mut c_char {
    message.cast_mut()
}

#[no_mangle]
pub extern "C" fn bindtextdomain(_domain: *const c_char, _dir: *const c_char) -> *mut c_char {
    null_mut::<c_void>().cast()
}
