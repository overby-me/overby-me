//! `src/shared/pcre2-util.c`: regular expressions, by libpcre2.

use std::ffi::{CStr, c_int, c_void};
use std::ptr::{NonNull, null_mut};

use crate::log::LOG_ERR;
use crate::{Errno, Result, dlsym_table};

const PCRE2_CASELESS: u32 = 0x0000_0008;
const PCRE2_ERROR_NOMATCH: c_int = -1;

dlsym_table! {
    struct LibPcre2("libpcre2-8.so.0") {
        pcre2_match_data_create_8: fn(u32, *mut c_void) -> *mut c_void,
        pcre2_match_data_free_8: fn(*mut c_void),
        pcre2_code_free_8: fn(*mut c_void),
        pcre2_compile_8: fn(*const u8, usize, u32, *mut c_int, *mut usize, *mut c_void) -> *mut c_void,
        pcre2_get_error_message_8: fn(c_int, *mut u8, usize) -> c_int,
        pcre2_match_8: fn(*const c_void, *const u8, usize, usize, u32, *mut c_void, *mut c_void) -> c_int,
        pcre2_get_ovector_pointer_8: fn(*mut c_void) -> *const usize,
    }
}

pub fn dlopen_pcre2(log_level: i32) -> Result {
    LibPcre2::get(log_level).map(|_| ())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternCompileCase {
    /// Case matters if the pattern has upper case letters.
    Auto,
    Sensitive,
    Insensitive,
}

/// A compiled pattern.
pub struct Pattern {
    lib: &'static LibPcre2,
    code: NonNull<c_void>,
}

impl Drop for Pattern {
    fn drop(&mut self) {
        // SAFETY: ours, and not used anymore.
        unsafe { (self.lib.pcre2_code_free_8)(self.code.as_ptr()) }
    }
}

struct MatchData {
    lib: &'static LibPcre2,
    data: NonNull<c_void>,
}

impl MatchData {
    fn new(lib: &'static LibPcre2) -> Result<Self> {
        // SAFETY: no custom context.
        let data = unsafe { (lib.pcre2_match_data_create_8)(1, null_mut()) };
        NonNull::new(data)
            .map(|data| Self { lib, data })
            .ok_or(Errno::ENOMEM)
    }
}

impl Drop for MatchData {
    fn drop(&mut self) {
        // SAFETY: ours, and not used anymore.
        unsafe { (self.lib.pcre2_match_data_free_8)(self.data.as_ptr()) }
    }
}

fn error_message(lib: &LibPcre2, code: c_int) -> String {
    let mut buf = [0u8; 2048];
    // SAFETY: the buffer is passed with its size.
    let r = unsafe { (lib.pcre2_get_error_message_8)(code, buf.as_mut_ptr(), buf.len()) };
    if r < 0 {
        return "unknown error".into();
    }
    CStr::from_bytes_until_nul(&buf)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// `EINVAL` for a bad pattern, `EOPNOTSUPP` without the library. Both are logged as errors.
pub fn pattern_compile_and_log(pattern: &str, case: PatternCompileCase) -> Result<Pattern> {
    let lib = LibPcre2::get(LOG_ERR)?;

    let insensitive = match case {
        PatternCompileCase::Insensitive => true,
        PatternCompileCase::Sensitive => false,
        PatternCompileCase::Auto => {
            let upper = pattern_compile_and_log("[[:upper:]]", PatternCompileCase::Sensitive)?;
            // Any error counts as "no upper case letters".
            !matches!(upper.match_raw(pattern.as_bytes()), Ok(r) if r.0 >= 0)
        }
    };
    log_debug!(
        "Doing case {} matching based on {}",
        if insensitive {
            "insensitive"
        } else {
            "sensitive"
        },
        if case != PatternCompileCase::Auto {
            "request"
        } else {
            "pattern casing"
        }
    );

    let (mut code, mut offset) = (0, 0);
    let flags = if insensitive { PCRE2_CASELESS } else { 0 };
    // SAFETY: the pattern is passed with its length, the results are written to variables of ours.
    let p = unsafe {
        (lib.pcre2_compile_8)(
            pattern.as_ptr(),
            pattern.len(),
            flags,
            &raw mut code,
            &raw mut offset,
            null_mut(),
        )
    };
    NonNull::new(p)
        .map(|code| Pattern { lib, code })
        .ok_or_else(|| {
            log_error!("Bad pattern \"{pattern}\": {}", error_message(lib, code));
            Errno::EINVAL
        })
}

impl Pattern {
    fn match_raw(&self, message: &[u8]) -> Result<(c_int, MatchData)> {
        let md = MatchData::new(self.lib)?;
        // SAFETY: the subject is passed with its length, pattern and match data are valid.
        let r = unsafe {
            (self.lib.pcre2_match_8)(
                self.code.as_ptr(),
                message.as_ptr(),
                message.len(),
                0,
                0,
                md.data.as_ptr(),
                null_mut(),
            )
        };
        Ok((r, md))
    }

    /// `pattern_matches_and_log()`: where the first match begins and ends.
    pub fn matches_and_log(&self, message: &[u8]) -> Result<Option<(usize, usize)>> {
        let (r, md) = self.match_raw(message)?;
        if r == PCRE2_ERROR_NOMATCH {
            return Ok(None);
        }
        if r < 0 {
            log_error!("Pattern matching failed: {}", error_message(self.lib, r));
            return Err(Errno::EINVAL);
        }
        // SAFETY: the match data is valid.
        let ovector = unsafe { (self.lib.pcre2_get_ovector_pointer_8)(md.data.as_ptr()) };
        // SAFETY: after a match the vector has at least one pair, and it is a part of the match data.
        let [start, end] = unsafe { *ovector.cast::<[usize; 2]>() };
        Ok(Some((start, end)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PatternCompileCase::*;

    /// Whether the library is there depends on the environment of the tests.
    #[test]
    fn patterns() {
        if LibPcre2::get(crate::log::LOG_DEBUG).is_err() {
            eprintln!("libpcre2 is not available, skipping");
            return;
        }
        let find = |p: &str, case, s: &str| {
            pattern_compile_and_log(p, case)
                .unwrap()
                .matches_and_log(s.as_bytes())
        };

        assert_eq!(find("o+", Auto, "Foobar"), Ok(Some((1, 3))));
        assert_eq!(find("foo", Auto, "FOO"), Ok(Some((0, 3))));
        assert_eq!(find("Foo", Auto, "FOO"), Ok(None));
        assert_eq!(find("foo", Sensitive, "FOO"), Ok(None));
        assert_eq!(find("Foo", Insensitive, "FOO"), Ok(Some((0, 3))));
        assert_eq!(
            pattern_compile_and_log("(", Auto).err(),
            Some(Errno::EINVAL)
        );
    }
}
