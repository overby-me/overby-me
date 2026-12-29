//! Compares sd-crypt-hash with libxcrypt. `$LIBCRYPT` is the path of a libcrypt.so with all methods, and `$LIBXCRYPT_TESTS`
//! the directory `test` of its sources. `$N` is how many random cases there are.
#![cfg(test)]

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::ptr::null_mut;

use sd_basic::Errno;
use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;

type Crypt =
    unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_void, *mut c_int) -> *mut c_char;
type GenSalt = unsafe extern "C" fn(*const c_char, c_ulong, *const c_char, c_int) -> *mut c_char;
type PreferredMethod = unsafe extern "C" fn() -> *const c_char;

struct LibCrypt {
    crypt_ra: Crypt,
    crypt_gensalt_ra: GenSalt,
    crypt_preferred_method: PreferredMethod,
}

/// Panics instead of skipping, since the test is only run on demand.
fn library() -> LibCrypt {
    let path = std::env::var("LIBCRYPT").expect("$LIBCRYPT is not set");
    let library = Library::open_verbose(&path, LOG_ERR).unwrap();
    let symbol = |name| library.symbol(name, LOG_ERR).unwrap();
    // SAFETY: as crypt.h declares them.
    unsafe {
        LibCrypt {
            crypt_ra: std::mem::transmute::<*mut c_void, Crypt>(symbol("crypt_ra")),
            crypt_gensalt_ra: std::mem::transmute::<*mut c_void, GenSalt>(symbol(
                "crypt_gensalt_ra",
            )),
            crypt_preferred_method: std::mem::transmute::<*mut c_void, PreferredMethod>(symbol(
                "crypt_preferred_method",
            )),
        }
    }
}

fn result(p: *mut c_char) -> Result<String, Errno> {
    if p.is_null() {
        return Err(Errno::last());
    }
    // SAFETY: a string from the library.
    Ok(unsafe { CStr::from_ptr(p) }.to_str().unwrap().into())
}

impl LibCrypt {
    fn crypt(&self, password: &[u8], setting: &str) -> Result<String, Errno> {
        let password = CString::new(password).unwrap();
        let setting = CString::new(setting).unwrap();
        let (mut data, mut size) = (null_mut(), 0);
        // SAFETY: strings, and memory that the library allocates.
        let r = result(unsafe {
            (self.crypt_ra)(
                password.as_ptr(),
                setting.as_ptr(),
                &raw mut data,
                &raw mut size,
            )
        });
        // SAFETY: from malloc() or NULL.
        unsafe { libc::free(data) };
        r
    }

    fn gensalt(&self, prefix: &str, count: u64, random: &[u8]) -> Result<String, Errno> {
        let prefix = CString::new(prefix).unwrap();
        // SAFETY: a string, and random bytes with their number.
        let p = unsafe {
            (self.crypt_gensalt_ra)(
                prefix.as_ptr(),
                count,
                random.as_ptr().cast(),
                random.len() as c_int,
            )
        };
        let r = result(p);
        // SAFETY: from malloc() or NULL.
        unsafe { libc::free(p.cast()) };
        r
    }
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

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn text(&mut self, alphabet: &[u8], len: usize) -> String {
        (0..len).map(|_| char::from(self.pick(alphabet))).collect()
    }

    fn password(&mut self) -> Vec<u8> {
        let len = match self.below(20) {
            0 => 0,
            1 => 400 + self.below(130),
            2..5 => self.pick(&[31, 32, 33, 63, 64, 65, 127, 128, 129]),
            _ => self.below(40),
        };
        let any = self.chance(3);
        (0..len)
            .map(|_| {
                if any {
                    1 + self.below(255) as u8
                } else {
                    32 + self.below(95) as u8
                }
            })
            .collect()
    }
}

const DIGITS: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// None of them is allowed everywhere.
const ODD: &[u8] = b"$-_=,+{~ :;*!\\\n\x7f";

impl Random {
    /// Parameters that need little memory and time, most of which are allowed.
    fn yescrypt(&mut self, prefix: &str) -> String {
        let mut s = String::from(prefix);
        // `j` is what everybody uses, `.` is scrypt, and `/` an old variant.
        s += self.pick(&[
            "j", "j", "j", "j", "j", "j", ".", "/", "0", "i", "k", "l.", "z",
        ]);
        s.push(char::from(self.pick(b"./0123456789")));
        s.push(char::from(self.pick(b"./012345678")));
        if self.chance(10) {
            // Two digits for r.
            s.pop();
            s += "k/";
        }
        if self.chance(3) {
            // The digit stands for one more than its value.
            let max = if self.chance(8) { 17 } else { 3 };
            let have = self.below(max);
            s.push(char::from(DIGITS[have]));
            for _ in 0..(have + 1).count_ones() {
                s.push(char::from(self.pick(b"./0123")));
            }
        }
        if !self.chance(40) {
            s.push('$');
        }
        let max = if self.chance(20) { 70 } else { 20 };
        let random: Vec<_> = (0..self.below(max))
            .map(|_| self.below(256) as u8)
            .collect();
        for group in random.chunks(3) {
            let value = group
                .iter()
                .rfold(0, |value, b| value << 8 | usize::from(*b));
            for i in 0..=group.len() {
                s.push(char::from(DIGITS[value >> (6 * i) & 63]));
            }
        }
        s
    }

    fn setting(&mut self) -> String {
        let mut s = match self.below(12) {
            0 => self.yescrypt("$y$"),
            1 => self.yescrypt("$gy$"),
            2 => self.yescrypt("$sm3y$"),
            3 => {
                let mut s = String::from("$7$");
                s.push(char::from(self.pick(b"./01234567")));
                for _ in 0..2 {
                    s.push(char::from(self.pick(b"./0123")));
                    s += if self.chance(30) { "/..." } else { "...." };
                }
                let len = self.below(30);
                s + &self.text(DIGITS, len)
            }
            4 | 5 => {
                let variant = self.pick(&["a", "b", "x", "y", "c", ""]);
                let costs = self.pick(&["04", "04", "04", "04", "05", "03", "32", "4", "+4", "99"]);
                let len = if self.chance(8) { self.below(25) } else { 22 };
                let salt = self.text(DIGITS, len);
                format!("$2{variant}${costs}${salt}")
            }
            k => {
                let prefix = ["$1$", "$5$", "$6$", "$sm3$", "$5$", "$6$"][k - 6];
                let rounds = match self.below(4) {
                    0 => self.pick(&[
                        "rounds=1000$",
                        "rounds=1001$",
                        "rounds=2999$",
                        "rounds=5000$",
                        "rounds=999$",
                        "rounds=0$",
                        "rounds=01000$",
                        "rounds=1000000000$",
                        "rounds=18446744073709551617$",
                        "rounds=99999999999999999999999$",
                        "rounds=-1000$",
                        "rounds=1000",
                        "rounds=$",
                        "rounds=1000x$",
                        "rounds$",
                        "Rounds=1000$",
                    ]),
                    _ => "",
                };
                let max = if self.chance(10) { 40 } else { 18 };
                let len = self.below(max);
                format!("{prefix}{rounds}{}", self.text(DIGITS, len))
            }
        };
        if self.chance(3) {
            s.push('$');
            if self.chance(2) {
                let len = self.below(50);
                s += &self.text(DIGITS, len);
            }
        }
        if self.chance(100) {
            s += &".".repeat(300 + self.below(60));
        }
        if self.chance(20) {
            // Only behind the parameters, since other costs could take hours.
            let start = s.rfind('$').map_or(0, |i| i + 1);
            let at = start + self.below(s.len() - start + 1);
            s.insert(at, char::from(self.pick(ODD)));
        }
        if self.chance(50) {
            s.truncate(self.below(s.len() + 1));
        }
        s
    }
}

fn cases(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

#[test]
#[ignore = "needs $LIBCRYPT"]
fn random_settings() {
    let c = library();
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut hashes = std::collections::BTreeMap::<String, (usize, usize)>::new();
    for i in 0..cases(20_000) {
        let (password, setting) = (random.password(), random.setting());
        let expected = c.crypt(&password, &setting);
        // Methods that only the library has.
        let ours = sd_crypt_hash::crypt(&password, &setting);
        if !setting.starts_with('$') && !setting.starts_with('_') && expected.is_ok() {
            assert_eq!(ours, Err(Errno::EINVAL));
            continue;
        }
        assert_eq!(ours, expected, "{i}: {password:?} {setting}");
        let method = setting.splitn(3, '$').nth(1).unwrap_or("").to_string();
        let count = hashes.entry(method).or_default();
        match expected {
            Ok(hash) => {
                count.0 += 1;
                // ERANGE if a very long setting and its hash are too long together.
                let again = c.crypt(&password, &hash);
                assert_eq!(sd_crypt_hash::crypt(&password, &hash), again);
                assert!(again == Ok(hash) || again == Err(Errno::ERANGE));
            }
            Err(_) => count.1 += 1,
        }
    }
    println!("method: hashes, errors: {hashes:?}");
}

#[test]
#[ignore = "needs $LIBCRYPT"]
fn salts() {
    const PREFIXES: [&str; 14] = [
        "$y$",
        "$gy$",
        "$sm3y$",
        "$7$",
        "$2a$",
        "$2b$",
        "$2y$",
        "$2x$",
        "$sm3$",
        "$6$",
        "$5$",
        "$1$",
        "$y$and more",
        "$4$",
    ];
    let c = library();
    // SAFETY: has no arguments, and gives a constant string.
    let preferred = unsafe { CStr::from_ptr((c.crypt_preferred_method)()) };
    assert_eq!(preferred.to_str(), Ok(sd_crypt_hash::PREFERRED_METHOD));

    let mut random = Random(1);
    let mut good = 0;
    let n = 20 * cases(20_000);
    for _ in 0..n {
        let prefix = random.pick(&PREFIXES);
        let count = random.pick(&[
            0,
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            10,
            11,
            12,
            31,
            32,
            999,
            1000,
            5000,
            123_456,
            999_999_999,
            1_000_000_000,
            u64::MAX,
        ]);
        let len = if random.chance(4) {
            random.below(80)
        } else {
            random.pick(&[9, 15, 16])
        };
        let bytes: Vec<_> = (0..len).map(|_| random.below(256) as u8).collect();
        let expected = c.gensalt(prefix, count, &bytes);
        assert_eq!(
            sd_crypt_hash::gensalt_with(prefix, count, &bytes),
            expected,
            "{prefix} {count} {bytes:?}"
        );
        good += usize::from(expected.is_ok());
    }
    println!("{n} salts, {good} without an error");
}

#[test]
#[ignore = "needs $LIBCRYPT"]
fn default_costs() {
    let c = library();
    let mut random = Random(2);
    for prefix in [
        "$y$", "$gy$", "$sm3y$", "$7$", "$2a$", "$2b$", "$2y$", "$sm3$", "$6$", "$5$", "$1$",
    ] {
        let setting = sd_crypt_hash::gensalt(prefix).unwrap();
        let n = 40;
        let passwords: Vec<_> = (0..n).map(|_| random.password()).collect();
        let start = std::time::Instant::now();
        let ours: Vec<_> = passwords
            .iter()
            .map(|p| sd_crypt_hash::crypt(p, &setting))
            .collect();
        let ours_time = start.elapsed() / n;
        let start = std::time::Instant::now();
        let theirs: Vec<_> = passwords.iter().map(|p| c.crypt(p, &setting)).collect();
        let theirs_time = start.elapsed() / n;
        assert_eq!(ours, theirs);
        println!("{prefix:7} ours {ours_time:?}, libxcrypt {theirs_time:?}");
    }
}

/// `test/ka-table.inc`, whose lines are `{ "salt", "hash", "password" },`.
#[test]
#[ignore = "needs $LIBXCRYPT_TESTS"]
fn known_answers() {
    let dir = std::env::var("LIBXCRYPT_TESTS").expect("$LIBXCRYPT_TESTS is not set");
    let table = std::fs::read(format!("{dir}/ka-table.inc")).unwrap();
    let (mut same, mut other) = (0, 0);
    for line in table
        .split(|b| *b == b'\n')
        .filter(|l| l.starts_with(b"  {"))
    {
        let strings = strings(line);
        let [salt, hash, password] = strings.as_slice() else {
            panic!("{line:?}");
        };
        let salt = str::from_utf8(salt).unwrap();
        let hash = str::from_utf8(hash).unwrap();
        if ["$3$", "$md5", "$sha1", "_"]
            .iter()
            .any(|p| salt.starts_with(p))
            || salt.get(..1) != Some("$")
        {
            assert_eq!(sd_crypt_hash::crypt(password, salt), Err(Errno::EINVAL));
            other += 1;
            continue;
        }
        assert_eq!(sd_crypt_hash::crypt(password, salt).as_deref(), Ok(hash));
        assert_eq!(sd_crypt_hash::crypt(password, hash).as_deref(), Ok(hash));
        same += 1;
    }
    println!("{same} hashes are the same, {other} are of methods that are not supported");
}

/// The strings of C in a line, some of which are in several pieces, with `\\`, `\"`, `\'` and `\xXX`.
fn strings(line: &[u8]) -> Vec<Vec<u8>> {
    let (mut out, mut s, mut inside) = (Vec::new(), Vec::new(), false);
    let mut rest = line.iter().copied();
    while let Some(b) = rest.next() {
        match b {
            b'"' => inside = !inside,
            b'\\' if inside => match rest.next().unwrap() {
                b'x' => {
                    let digits: String = rest.by_ref().take(2).map(char::from).collect();
                    s.push(u8::from_str_radix(&digits, 16).unwrap());
                }
                c => s.push(c),
            },
            b if inside => s.push(b),
            b',' | b'}' if out.len() < 3 => out.push(std::mem::take(&mut s)),
            _ => {}
        }
    }
    out
}
