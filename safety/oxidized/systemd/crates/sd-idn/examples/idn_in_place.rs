//! Preloaded into libidn2's own test programs, see `tests/upstream.rs`. Nobody reads the sources of those. Where one of them asks for something
//! that ours can do, it gets the answer of ours, and the library's otherwise. The declarations and what the flags mean are from its manual. Never
//! installed.
//!
//! `$IDN_IN_PLACE_TRACE` is a file that says in the end how often each function was called.

#![allow(clippy::missing_safety_doc)]

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::{Mutex, OnceLock};

use sd_idn::{Error, Mode, to_ascii, to_unicode};

type Str = *const c_char;
type Wide = *const u32;

/// All that change nothing: `IDN2_NFC_INPUT`, which the modes imply, and `IDN2_ALABEL_ROUNDTRIP`, which is the default.
const NOTHING: c_int = 1 | 2;
const TRANSITIONAL: c_int = 4;
const NONTRANSITIONAL: c_int = 8;

/// The one that is the default if there is none. `None` for flags that ours does not have.
fn mode(flags: c_int) -> Option<Mode> {
    match flags & !NOTHING {
        0 | NONTRANSITIONAL => Some(Mode::Nontransitional),
        TRANSITIONAL => Some(Mode::Transitional),
        _ => None,
    }
}

/// The library's function with this name. `F` has to be its type.
fn original<F: Copy>(name: &CStr) -> F {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    // SAFETY: the name is a string.
    let p = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} is not in the library");
    // SAFETY: the declarations are those of the manual, and a pointer to a function is as large as this one.
    unsafe { std::mem::transmute_copy(&p) }
}

/// How often what has happened. A test has millions of calls, so this is only written at the end.
static COUNTS: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

extern "C" fn write_counts() {
    if let Some(path) = std::env::var_os("IDN_IN_PLACE_TRACE") {
        let counts = COUNTS.lock().unwrap();
        let lines: String = counts
            .iter()
            .map(|(line, n)| format!("{n} {line}\n"))
            .collect();
        std::fs::write(path, lines).unwrap();
    }
}

fn trace(line: &str) {
    let mut counts = COUNTS.lock().unwrap();
    if counts.is_empty() {
        // SAFETY: the function stays, since nobody unloads this.
        assert_eq!(0, unsafe { libc::atexit(write_counts) });
    }
    if let Some(n) = counts.get_mut(line) {
        *n += 1;
    } else {
        counts.insert(line.into(), 1);
    }
}

/// `None` if this is not UTF-8, which systemd does not give to the library.
unsafe fn utf8<'a>(s: Str) -> Option<&'a str> {
    // SAFETY: a string, or NULL.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_str().ok())?
}

/// The same in the encoding of the locale, if that is UTF-8.
unsafe fn local<'a>(s: Str) -> Option<&'a str> {
    // SAFETY: a string that is there until the next call.
    let charset = unsafe { CStr::from_ptr(libc::nl_langinfo(libc::CODESET)) };
    // SAFETY: up to the caller.
    unsafe { utf8(s) }.filter(|s| s.is_ascii() || charset == c"UTF-8")
}

/// Characters up to a zero.
unsafe fn wide(s: Wide) -> Option<String> {
    // SAFETY: up to the caller.
    let chars = (0..).map(|i| unsafe { *s.add(i) }).take_while(|c| *c != 0);
    (!s.is_null()).then(|| chars.map(char::from_u32).collect())?
}

trait Output {
    fn copy(s: String) -> *mut Self;
}

impl Output for c_char {
    fn copy(s: String) -> *mut Self {
        let s = CString::new(s).unwrap();
        // SAFETY: a string.
        unsafe { libc::strdup(s.as_ptr()) }
    }
}

impl Output for u32 {
    fn copy(s: String) -> *mut Self {
        let s: Vec<_> = s.chars().map(u32::from).chain([0]).collect();
        // SAFETY: as much memory as there are numbers.
        unsafe {
            let copy = libc::malloc(s.len() * 4).cast::<Self>();
            copy.copy_from_nonoverlapping(s.as_ptr(), s.len());
            copy
        }
    }
}

/// A result of ours for the caller, who frees it, and who may not want it.
unsafe fn give<T: Output>(result: Result<String, Error>, out: *mut *mut T) -> c_int {
    match result {
        Ok(s) => {
            if !out.is_null() {
                // SAFETY: up to the caller.
                unsafe { *out = T::copy(s) };
            }
            0
        }
        Err(e) => e.number(),
    }
}

/// `$input` makes a string out of the first argument, if ours can have it.
macro_rules! functions {
    ($($name:ident($type:ty, $out:ty) $input:ident $convert:expr;)+) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(input: $type, out: *mut *mut $out, flags: c_int) -> c_int {
            let convert: fn(&str, c_int) -> Option<Result<String, Error>> = $convert;
            // SAFETY: up to the caller.
            unsafe {
                if let Some(name) = $input(input)
                    && let Some(result) = convert(&name, flags)
                {
                    trace(concat!("ours ", stringify!($name)));
                    return give(result, out);
                }
                trace(&format!("library {} {flags}", stringify!($name)));
                let name = CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()).unwrap();
                original::<unsafe extern "C" fn($type, *mut *mut $out, c_int) -> c_int>(name)(input, out, flags)
            }
        }
    )+ };
}

fn ascii(name: &str, flags: c_int) -> Option<Result<String, Error>> {
    Some(to_ascii(name, mode(flags)?))
}

/// The flags have no meaning here.
fn unicode(name: &str, _flags: c_int) -> Option<Result<String, Error>> {
    Some(to_unicode(name))
}

functions! {
    idn2_lookup_u8(Str, c_char) utf8 ascii;
    idn2_lookup_ul(Str, c_char) local ascii;
    idn2_to_ascii_8z(Str, c_char) utf8 ascii;
    idn2_to_ascii_lz(Str, c_char) local ascii;
    idn2_to_ascii_4z(Wide, c_char) wide ascii;
    idn2_to_unicode_8z8z(Str, c_char) utf8 unicode;
    idn2_to_unicode_8zlz(Str, c_char) local unicode;
    idn2_to_unicode_lzlz(Str, c_char) local unicode;
    idn2_to_unicode_8z4z(Str, u32) utf8 unicode;
    idn2_to_unicode_4z4z(Wide, u32) wide unicode;
}

const ERRORS: [Error; 15] = [
    Error::BadPunycode,
    Error::PunycodeOverflow,
    Error::PunycodeTooBig,
    Error::NameTooBig,
    Error::LabelTooBig,
    Error::NotNormalized,
    Error::TwoHyphens,
    Error::HyphenAtEnd,
    Error::LeadingCombining,
    Error::Disallowed,
    Error::Joiner,
    Error::Bidi,
    Error::NotMapped,
    Error::Deviates,
    Error::RoundTrip,
];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn2_strerror(number: c_int) -> Str {
    static TEXTS: OnceLock<Vec<(c_int, CString)>> = OnceLock::new();
    let texts = TEXTS.get_or_init(|| {
        ERRORS
            .map(|e| (e.number(), CString::new(e.to_string()).unwrap()))
            .into()
    });
    if let Some((_, text)) = texts.iter().find(|(n, _)| *n == number) {
        trace("ours idn2_strerror");
        return text.as_ptr();
    }
    trace("library idn2_strerror");
    // SAFETY: any number is fine.
    unsafe { original::<unsafe extern "C" fn(c_int) -> Str>(c"idn2_strerror")(number) }
}
