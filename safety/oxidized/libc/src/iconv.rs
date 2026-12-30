//! Character sets, as far as there are locales here: UTF-8, ASCII, and Latin-1, whose bytes are numbers of characters. glibc loads a module for others.
use crate::errno::set;
use crate::util::bytes;
use core::ffi::{c_char, c_int, c_void};
use libc::{E2BIG, EILSEQ, EINVAL};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Ascii,
    Latin1,
    Utf8,
}

const SETS: [Set; 3] = [Set::Ascii, Set::Latin1, Set::Utf8];

impl Set {
    fn new(name: &[u8]) -> Option<Self> {
        let is = |names: &[&str]| {
            names
                .iter()
                .any(|n| name.eq_ignore_ascii_case(n.as_bytes()))
        };
        if is(&["UTF-8", "UTF8"]) {
            Some(Self::Utf8)
        } else if is(&["ANSI_X3.4-1968", "ASCII", "US-ASCII", "ISO646-US", "646"]) {
            Some(Self::Ascii)
        } else if is(&["ISO-8859-1", "ISO8859-1", "LATIN1", "L1"]) {
            Some(Self::Latin1)
        } else {
            None
        }
    }
}

/// The first character and its length. An error if there is none, EINVAL if it only is not complete.
fn read(from: Set, s: &[u8]) -> Result<(char, usize), c_int> {
    match from {
        Set::Ascii if !s[0].is_ascii() => Err(EILSEQ),
        Set::Ascii | Set::Latin1 => Ok((char::from(s[0]), 1)),
        Set::Utf8 => {
            let s = &s[..s.len().min(4)];
            let good = match core::str::from_utf8(s) {
                Ok(t) => t,
                Err(e) if e.valid_up_to() > 0 => {
                    core::str::from_utf8(&s[..e.valid_up_to()]).unwrap_or("")
                }
                Err(e) => {
                    return Err(if e.error_len().is_none() {
                        EINVAL
                    } else {
                        EILSEQ
                    })
                }
            };
            good.chars().next().map(|c| (c, c.len_utf8())).ok_or(EILSEQ)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void {
    let index = |name| {
        let s = Set::new(bytes(name))?;
        SETS.iter().position(|o| *o == s)
    };
    let (Some(to), Some(from)) = (index(to), index(from)) else {
        set(EINVAL);
        return usize::MAX as *mut c_void;
    };
    // Not an address. There is nothing to remember between two calls.
    (1 + to * SETS.len() + from) as *mut c_void
}

#[no_mangle]
pub unsafe extern "C" fn iconv(
    cd: *mut c_void,
    input: *mut *mut c_char,
    input_left: *mut usize,
    output: *mut *mut c_char,
    output_left: *mut usize,
) -> usize {
    let fail = |e| {
        set(e);
        usize::MAX
    };
    let i = (cd as usize).wrapping_sub(1);
    let (Some(to), Some(from)) = (SETS.get(i / SETS.len()), SETS.get(i % SETS.len())) else {
        return fail(libc::EBADF);
    };
    if input.is_null() || (*input).is_null() {
        return 0;
    }
    while *input_left > 0 {
        let rest = core::slice::from_raw_parts((*input).cast::<u8>(), *input_left);
        let (c, used) = match read(*from, rest) {
            Ok(c) => c,
            Err(e) => return fail(e),
        };
        let mut b = [0; 4];
        let out = match (to, u8::try_from(c)) {
            (Set::Utf8, _) => c.encode_utf8(&mut b).as_bytes(),
            (Set::Latin1, Ok(n)) => {
                b[0] = n;
                &b[..1]
            }
            (Set::Ascii, Ok(n)) if n.is_ascii() => {
                b[0] = n;
                &b[..1]
            }
            // A full buffer comes first, as with glibc.
            _ if *output_left == 0 => return fail(E2BIG),
            _ => return fail(EILSEQ),
        };
        if out.len() > *output_left {
            return fail(E2BIG);
        }
        (*output)
            .cast::<u8>()
            .copy_from_nonoverlapping(out.as_ptr(), out.len());
        *output = (*output).add(out.len());
        *output_left -= out.len();
        *input = (*input).add(used);
        *input_left -= used;
    }
    0
}

#[no_mangle]
pub extern "C" fn iconv_close(_cd: *mut c_void) -> c_int {
    0
}
