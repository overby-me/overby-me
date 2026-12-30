//! Languages. There are two locales here: `C`, and `C.UTF-8` for every name that ends in UTF-8. Only what counts as a character differs.
//! Months, numbers and messages are English, whatever the environment says.
use crate::util::{bytes, Line};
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

/// The codeset without what nobody has to write in it: `de_DE.UTF-8` is `de_DE.utf8`.
fn normal(name: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let from = name.iter().position(|c| *c == b'.').unwrap_or(name.len());
    let to = name.iter().position(|c| *c == b'@').unwrap_or(name.len());
    name.iter().enumerate().filter_map(move |(i, c)| {
        if i <= from || i >= to {
            Some(*c)
        } else {
            c.is_ascii_alphanumeric().then_some(c.to_ascii_lowercase())
        }
    })
}

/// Whether glibc would find it, for programs that check what somebody has configured for others: in `$LOCPATH` and `/usr/lib/locale`, or in the file with
/// all of them that localedef writes there.
unsafe fn is_installed(name: &[u8]) -> bool {
    if matches!(name, b"" | b"C" | b"POSIX") || normal(name).eq(*b"C.utf8") {
        return true;
    }
    if name.contains(&b'/') {
        return false;
    }
    let variable = |n: &core::ffi::CStr, default: &'static [u8]| {
        let v = crate::env::getenv(n.as_ptr());
        if v.is_null() {
            default
        } else {
            bytes(v)
        }
    };
    for name in [name, &normal_name(name).as_bytes()] {
        let mut path = Line::new();
        path.push(variable(c"LOCPATH", b"/usr/lib/locale"));
        path.push(b"/");
        path.push(name);
        path.push(b"/LC_IDENTIFICATION");
        if crate::calls::access(path.as_ptr(), libc::F_OK) == 0 {
            return true;
        }
    }
    let mut path = Line::new();
    path.push(variable(
        c"LOCALE_ARCHIVE",
        b"/usr/lib/locale/locale-archive",
    ));
    let fd = crate::calls::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0);
    if fd < 0 {
        return false;
    }
    let found = in_archive(fd, name);
    crate::calls::close(fd);
    found
}

fn normal_name(name: &[u8]) -> Line {
    let mut line = Line::new();
    normal(name).for_each(|c| line.push(&[c]));
    line
}

/// Its names are in one place, each with a NUL at the end. Numbers have the byte order of the machine.
unsafe fn in_archive(fd: c_int, name: &[u8]) -> bool {
    const MAGIC: u32 = 0xde02_0109;
    let mut head = [0_u32; 8];
    let size = size_of_val(&head);
    if crate::calls::pread(fd, head.as_mut_ptr().cast(), size, 0) != size as isize
        || head[0] != MAGIC
    {
        return false;
    }
    let (at, len) = (head[5], head[6] as usize);
    if len > 1 << 20 {
        return false;
    }
    let names = crate::malloc::malloc(len.max(1)).cast::<u8>();
    if names.is_null() {
        return false;
    }
    let read = crate::calls::pread(fd, names.cast(), len, at.into()) == len as isize;
    let all = if read {
        core::slice::from_raw_parts(names, len)
    } else {
        &[]
    };
    let found = all.split(|c| *c == 0).any(|n| normal(n).eq(normal(name)));
    crate::malloc::free(names.cast());
    found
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
pub unsafe extern "C" fn newlocale(
    _mask: c_int,
    name: *const c_char,
    _base: libc::locale_t,
) -> libc::locale_t {
    if !is_installed(bytes(name)) {
        crate::errno::set(if bytes(name).contains(&b'/') {
            libc::EINVAL
        } else {
            libc::ENOENT
        });
        return null_mut();
    }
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
