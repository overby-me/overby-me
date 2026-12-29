//! The same patterns and subjects for libpcre2 and for our matcher. `$LIBPCRE2` is the path of libpcre2-8.so.0.

use std::ffi::{c_int, c_void};
use std::ops::Range;
use std::ptr::null_mut;

use super::Pattern;
use crate::dlfcn_util::Library;
use crate::dlsym_table;
use crate::log::LOG_ERR;

dlsym_table! {
    struct LibPcre2("libpcre2-8.so.0", without note) {
        pcre2_code_free_8: fn(*mut c_void),
        pcre2_compile_8: fn(*const u8, usize, u32, *mut c_int, *mut usize, *mut c_void) -> *mut c_void,
        pcre2_get_error_message_8: fn(c_int, *mut u8, usize) -> c_int,
        pcre2_get_ovector_pointer_8: fn(*mut c_void) -> *const usize,
        pcre2_match_8: fn(*const c_void, *const u8, usize, usize, u32, *mut c_void, *mut c_void) -> c_int,
        pcre2_match_data_create_8: fn(u32, *mut c_void) -> *mut c_void,
        pcre2_match_data_free_8: fn(*mut c_void),
    }
}

const PCRE2_CASELESS: u32 = 0x0000_0008;
const PCRE2_ERROR_NOMATCH: c_int = -1;

type Found = Result<Option<Range<usize>>, String>;

fn error_message(lib: &LibPcre2, code: c_int) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is passed with its size.
    let n = unsafe { (lib.pcre2_get_error_message_8)(code, buf.as_mut_ptr(), buf.len()) };
    String::from_utf8_lossy(&buf[..usize::try_from(n).unwrap()]).into_owned()
}

/// What each of the subjects gives, or why the pattern is refused.
fn theirs(
    lib: &LibPcre2,
    pattern: &[u8],
    caseless: bool,
    subjects: &[Vec<u8>],
) -> Result<Vec<Found>, String> {
    let (mut code, mut offset) = (0, 0);
    let flags = if caseless { PCRE2_CASELESS } else { 0 };
    // SAFETY: the pattern is passed with its length, the results are written to variables of ours.
    let compiled = unsafe {
        (lib.pcre2_compile_8)(
            pattern.as_ptr(),
            pattern.len(),
            flags,
            &raw mut code,
            &raw mut offset,
            null_mut(),
        )
    };
    if compiled.is_null() {
        return Err(error_message(lib, code));
    }
    // SAFETY: no custom context.
    let data = unsafe { (lib.pcre2_match_data_create_8)(1, null_mut()) };
    let found = subjects.iter().map(|s| {
        // It calculates with the address, and an empty Vec has none.
        let mut s = s.clone();
        s.reserve(1);
        // SAFETY: the subject is passed with its length, pattern and match data are valid.
        let r =
            unsafe { (lib.pcre2_match_8)(compiled, s.as_ptr(), s.len(), 0, 0, data, null_mut()) };
        match r {
            PCRE2_ERROR_NOMATCH => Ok(None),
            ..0 => Err(error_message(lib, r)),
            _ => {
                // SAFETY: after a match the vector has at least one pair.
                let v = unsafe { *(lib.pcre2_get_ovector_pointer_8)(data).cast::<[usize; 2]>() };
                Ok(Some(v[0]..v[1]))
            }
        }
    });
    let found = found.collect();
    // SAFETY: ours, and not used anymore.
    unsafe { (lib.pcre2_match_data_free_8)(data) };
    // SAFETY: as above.
    unsafe { (lib.pcre2_code_free_8)(compiled) };
    Ok(found)
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

#[rustfmt::skip]
const TOKENS: &[&str] = &[
    "a", "b", "c", "A", "B", " ", "\\n", ".", "^", "$", "\\b", "\\B", "\\w", "\\W", "\\d", "\\s", "\\S", "\\h", "\\v", "\\R",
    "\\N", "[ab]", "[^a]", "[a-c]", "[[:alpha:]_]", "[[:upper:]]", "[^[:lower:]]", "[\\w-]", "[]a]", "[a\\]b]", "(", "(?:",
    "(?=", "(?!", "(?<=", "(?<!", "(?>", "(?i)", "(?-i)", "(?m)", "(?s)", "(?i:", "(?x)", "(?|", "(?<n>", ")", ")", ")", ")",
    ")", ")", "|", "|", "*", "+", "?", "*?", "+?", "??", "*+", "++", "?+", "{2}", "{1,2}", "{,2}", "{2,}", "{0}", "{1,2}?",
    "\\1", "\\2", "\\g{-1}", "\\k<n>", "(?(1)", "\\A", "\\z", "\\Z", "\\K", "\\Q.\\E", "\\x41", "\\x{62}", "\\141", "\\.", "-",
    "{", "}", "]", "1", "_", "\u{e9}", "(?#c)", "\\t", "\\p{Lu}", "\\P{L}", "\\G", "(*atomic:", "(?(?=a)", "(?^", "\\o{61}",
    "\\cA", "[\\d-a]", "[a-\\d]", "[z-a]", "\\", "(?", "[", "\\e", "\\y", "\\C", "(?n)",
];

const SUBJECTS: &[&[u8]] = &[
    b"a",
    b"b",
    b"c",
    b"A",
    b"B",
    b" ",
    b"\n",
    b"1",
    b"_",
    b".",
    b"-",
    b"\r\n",
    b"\xc3\xa9",
    b"ab",
    b"aa",
    b"{",
    b"\xff",
    b"]",
    b"\t",
];

#[test]
#[ignore = "needs $LIBPCRE2"]
fn same_as_pcre2() {
    let n: usize = std::env::var("N").map_or(200_000, |n| n.parse().unwrap());
    let library = std::env::var("LIBPCRE2").expect("LIBPCRE2 is not set");
    // The table finds what is loaded already by its soname.
    Library::open(&library).unwrap();
    let lib = LibPcre2::get(LOG_ERR).unwrap();

    let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ n as u64);
    let (mut n_compiled, mut n_refused, mut n_found, mut n_optimized) = (0, 0, 0, 0);
    let mut differences = Vec::new();
    for _ in 0..n {
        let mut pattern: String = (0..=random.below(9)).map(|_| random.pick(TOKENS)).collect();
        if random.below(3) > 0 {
            let open = pattern.matches('(').count();
            let closed = pattern.matches(')').count();
            pattern.push_str(&")".repeat(open.saturating_sub(closed)));
        }
        let subjects = [(); 6].map(|()| {
            (0..random.below(9))
                .flat_map(|_| random.pick(SUBJECTS).iter().copied())
                .collect::<Vec<u8>>()
        });
        let caseless = random.below(4) == 0;

        let theirs = theirs(lib, pattern.as_bytes(), caseless, &subjects);
        let ours = Pattern::new(pattern.as_bytes(), caseless)
            .map(|p| {
                subjects
                    .iter()
                    .map(|s| p.find(s).map_err(str::to_owned))
                    .collect::<Vec<Found>>()
            })
            .map_err(str::to_owned);
        match &theirs {
            Ok(found) => {
                n_compiled += 1;
                n_found += found.iter().filter(|r| matches!(r, Ok(Some(_)))).count();
            }
            Err(_) => n_refused += 1,
        }
        if ours == theirs {
            continue;
        }
        // Its optimizations take `\R` and `.` for things that no text is both of, and a group that refers to itself for longer than
        // it need be.
        let pattern_as_written = format!("(*NO_AUTO_POSSESS)(*NO_START_OPT){pattern}");
        if ours == self::theirs(lib, pattern_as_written.as_bytes(), caseless, &subjects) {
            n_optimized += 1;
        } else {
            differences.push(format!(
                "{pattern:?} {caseless} {:?}:\n  PCRE2: {theirs:?}\n  ours:  {ours:?}",
                subjects.map(|s| String::from_utf8_lossy(&s).into_owned())
            ));
        }
    }
    println!(
        "{n} patterns, compiled {n_compiled}, refused {n_refused}, {n_found} of {} subjects match, {n_optimized} optimized wrongly",
        n_compiled * 6
    );
    assert!(
        differences.is_empty(),
        "{} differ:\n{}",
        differences.len(),
        differences[..differences.len().min(20)].join("\n")
    );
}
