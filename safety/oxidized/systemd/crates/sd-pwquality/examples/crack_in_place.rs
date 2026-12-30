//! Preloaded into cracklib's own test programs, see `tests/upstream.rs`. Nobody reads the sources of those. Ours says whether a password is good, whether
//! a word is in a dictionary, and which word has a number. The declarations are those of the installed headers. Never installed.
//!
//! `$CRACK_IN_PLACE_TRACE` is a file that gets a line for every one of these functions that was called.

#![allow(clippy::missing_safety_doc)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString, c_char, c_uint, c_void};
use std::io::Write;
use std::ptr::null;

use sd_pwquality::for_tests::Dictionary;
use sd_pwquality::{User, fascist_check};

type P = *mut c_void;
type Str = *const c_char;

/// The library's function with this name. `F` has to be its type.
fn original<F: Copy>(name: &CStr) -> F {
    assert_eq!(size_of::<F>(), size_of::<P>());
    // SAFETY: the name is a string.
    let p = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} is not in the library");
    // SAFETY: the declarations are those of the headers, and a pointer to a function is as large as this one.
    unsafe { std::mem::transmute_copy(&p) }
}

thread_local! {
    /// By the addresses of the library's
    static DICTIONARIES: RefCell<HashMap<usize, Dictionary>> = RefCell::default();
    /// As the library does, the last result stays until the next call.
    static RESULT: RefCell<CString> = RefCell::default();
    /// `FindPW()` calls `GetPW()`, which should be the library's own then.
    static IS_INSIDE: Cell<bool> = const { Cell::new(false) };
    static CALLED: RefCell<BTreeSet<&'static str>> = RefCell::default();
}

fn trace(name: &'static str) {
    if CALLED.with_borrow_mut(|c| c.insert(name))
        && let Some(path) = std::env::var_os("CRACK_IN_PLACE_TRACE")
    {
        let mut file = std::fs::File::options()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(file, "{name}").unwrap();
    }
}

fn give(text: impl Into<Vec<u8>>) -> Str {
    RESULT.with_borrow_mut(|r| {
        *r = CString::new(text).unwrap();
        r.as_ptr()
    })
}

/// # Safety
///
/// It has to be a string.
unsafe fn bytes<'a>(s: Str) -> &'a [u8] {
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(s) }.to_bytes()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn FascistCheck(password: Str, path: Str) -> Str {
    trace("FascistCheck");
    // SAFETY: up to the caller.
    let (password, path) = unsafe { (bytes(password), bytes(path)) };
    fascist_check(password, path, User::of_process().as_ref()).map_or(null(), give)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PWOpen(path: Str, mode: Str) -> P {
    let original: unsafe extern "C" fn(Str, Str) -> P = original(c"PWOpen");
    // SAFETY: up to the caller.
    let (p, path) = unsafe { (original(path, mode), bytes(path)) };
    let ours = Dictionary::open(path);
    assert_eq!(ours.is_ok(), !p.is_null());
    if let Ok(ours) = ours {
        DICTIONARIES.with_borrow_mut(|d| d.insert(p.addr(), ours));
    }
    p
}

/// The number is the library's, ours only knows whether there is one. There is no such word if it is the number of words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn FindPW(p: P, word: Str) -> c_uint {
    trace("FindPW");
    let original: unsafe extern "C" fn(P, Str) -> c_uint = original(c"FindPW");
    IS_INSIDE.set(true);
    // SAFETY: up to the caller.
    let (number, word) = unsafe { (original(p, word), bytes(word)) };
    IS_INSIDE.set(false);
    DICTIONARIES.with_borrow(|d| {
        let there = d[&p.addr()].word(number as usize).is_some();
        assert_eq!(
            d[&p.addr()].contains(word),
            there,
            "{}",
            word.escape_ascii()
        );
    });
    number
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn GetPW(p: P, number: u32) -> Str {
    if IS_INSIDE.get() {
        let original: unsafe extern "C" fn(P, u32) -> Str = original(c"GetPW");
        // SAFETY: up to the caller.
        return unsafe { original(p, number) };
    }
    trace("GetPW");
    let word = DICTIONARIES.with_borrow(|d| d[&p.addr()].word(number as usize));
    word.map_or(null(), give)
}
