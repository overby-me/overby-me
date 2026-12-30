//! Compares with libidn2: `$LIBIDN2` is the path of libidn2.so.0. `$N` is how many random names there are.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::time::Instant;

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;

use crate::cases::NAMES;
use crate::punycode::encode;
use crate::{Error, Mode, to_ascii, to_unicode};

type Convert = unsafe extern "C" fn(*const c_char, *mut *mut c_char, c_int) -> c_int;

struct LibIdn2 {
    idn2_lookup_u8: Convert,
    idn2_to_unicode_8z8z: Convert,
    idn2_strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

type Answer = Result<String, i32>;

impl LibIdn2 {
    /// Panics instead of skipping, since the test is only run on demand.
    fn load() -> Self {
        let path = std::env::var("LIBIDN2").expect("$LIBIDN2 is not set");
        let library = Library::open_verbose(&path, LOG_ERR).unwrap();
        let symbol = |name| library.symbol(name, LOG_ERR).unwrap();
        // SAFETY: the declarations are those of the documentation.
        let convert = |name| unsafe { std::mem::transmute::<*mut c_void, Convert>(symbol(name)) };
        Self {
            idn2_lookup_u8: convert("idn2_lookup_u8"),
            idn2_to_unicode_8z8z: convert("idn2_to_unicode_8z8z"),
            // SAFETY: as above.
            idn2_strerror: unsafe { std::mem::transmute(symbol("idn2_strerror")) },
        }
    }

    fn convert(f: Convert, name: &str, flags: c_int) -> Answer {
        let name = CString::new(name).unwrap();
        let mut out = null_mut();
        // SAFETY: the name is a string, and there is a place for the result.
        let r = unsafe { f(name.as_ptr(), &raw mut out, flags) };
        if r != 0 {
            return Err(r);
        }
        // SAFETY: it has succeeded, so this is a string.
        let text = unsafe { CStr::from_ptr(out) }.to_str().unwrap().to_owned();
        // SAFETY: the library allocates it with malloc() for the caller.
        unsafe { libc::free(out.cast()) };
        Ok(text)
    }

    /// All that systemd uses.
    fn all(&self, name: &str) -> [Answer; 3] {
        const NFC_INPUT: c_int = 1;
        const TRANSITIONAL: c_int = 4;
        const NONTRANSITIONAL: c_int = 8;
        [
            Self::convert(self.idn2_lookup_u8, name, NFC_INPUT | NONTRANSITIONAL),
            Self::convert(self.idn2_lookup_u8, name, NFC_INPUT | TRANSITIONAL),
            Self::convert(self.idn2_to_unicode_8z8z, name, 0),
        ]
    }
}

fn ours(name: &str) -> [Answer; 3] {
    [
        to_ascii(name, Mode::Nontransitional),
        to_ascii(name, Mode::Transitional),
        to_unicode(name),
    ]
    .map(|r| r.map_err(Error::number))
}

/// Whether the first character that is none is U+DC00 to U+DFFF: decodes as much of a label as is right.
fn decodes_to_surrogate(label: &str) -> bool {
    let Some((basic, digits)) = label[4..].rsplit_once('-').or(Some(("", &label[4..]))) else {
        return false;
    };
    let (mut n, mut i, mut bias, mut count) = (0x80u64, 0u64, 72, basic.len() as u64);
    let mut digits = digits.bytes().map(|b| match b.to_ascii_lowercase() {
        b @ b'0'..=b'9' => u64::from(b - b'0') + 26,
        b => u64::from(b.wrapping_sub(b'a')),
    });
    loop {
        let (old, mut w, mut k) = (i, 1, 36u64);
        loop {
            let Some(digit) = digits.next() else {
                return false;
            };
            i = i.saturating_add(digit.saturating_mul(w));
            let t = k.saturating_sub(bias).clamp(1, 26);
            if digit < t {
                break;
            }
            w = w.saturating_mul(36 - t);
            k += 36;
        }
        count += 1;
        let mut delta = (i - old) / if old == 0 { 700 } else { 2 };
        delta += delta / count;
        bias = 0;
        while delta > 455 {
            delta /= 35;
            bias += 36;
        }
        bias += 36 * delta / (delta + 38);
        n += i / count;
        i = i % count + 1;
        if (0xd800..0xe000).contains(&n) || n > 0x10_ffff {
            return (0xdc00..0xe000).contains(&n);
        }
    }
}

fn has_prefix(label: &str) -> bool {
    label.to_ascii_lowercase().starts_with("xn--")
}

struct Compare {
    lib: LibIdn2,
    /// Characters that this version of the library refuses, but we do not.
    newer: Vec<char>,
    counts: BTreeMap<String, usize>,
    different: usize,
}

impl Compare {
    fn new() -> Self {
        let lib = LibIdn2::load();
        let refused = Err(Error::Disallowed.number());
        let newer = ('\u{1}'..=char::MAX)
            .filter(|c| {
                let name = String::from(*c);
                let theirs = lib.all(&name);
                theirs[1] == refused && ours(&name)[1] != refused
            })
            .collect();
        Self {
            lib,
            newer,
            counts: BTreeMap::new(),
            different: 0,
        }
    }

    /// Characters that the library does not know, and U+DC00 to U+DFFF, which it takes for some.
    fn is_left_out(&self, name: &str) -> bool {
        let is_newer = |name: &str| name.contains(|c| self.newer.binary_search(&c).is_ok());
        is_newer(name)
            || name.split('.').any(|label| {
                // What the library takes it for, see below.
                let label = label.replace('_', "a");
                to_unicode(&label).is_ok_and(|label| is_newer(&label))
                    || has_prefix(&label) && decodes_to_surrogate(&label)
            })
    }

    /// The library also takes "_" for the digit "a", which the round trip only finds on the way to ASCII. Ours never does.
    fn has_bad_digit(name: &str) -> bool {
        let digits = |label: &str| label.rsplit('-').next().is_some_and(|d| d.contains('_'));
        name.split('.')
            .any(|label| has_prefix(label) && digits(label))
    }

    fn check(&mut self, name: &str) {
        if self.is_left_out(name) {
            *self.counts.entry("left out".into()).or_default() += 1;
            return;
        }
        let (mut ours, theirs) = (ours(name), self.lib.all(name));
        if Self::has_bad_digit(name) {
            assert!(ours[2].is_err(), "{name:?}");
            ours[2].clone_from(&theirs[2]);
        }
        for (i, what) in ["nontransitional", "transitional", "to Unicode"]
            .iter()
            .enumerate()
        {
            let r = theirs[i].as_ref().map(|_| 0).unwrap_or_else(|e| *e);
            *self.counts.entry(format!("{what} {r}")).or_default() += 1;
        }
        if ours != theirs {
            self.different += 1;
            if self.different <= 40 {
                println!("{name:?}:\n   {ours:?}\n   {theirs:?}");
            }
        }
    }

    fn report(self) {
        println!("{:#?}", self.counts);
        assert_eq!(self.different, 0);
    }
}

#[test]
#[ignore = "needs $LIBIDN2"]
fn messages() {
    let lib = LibIdn2::load();
    for e in ERRORS {
        // SAFETY: takes any number.
        let text = unsafe { (lib.idn2_strerror)(e.number()) };
        // SAFETY: a constant string.
        let text = unsafe { CStr::from_ptr(text) };
        assert_eq!(text.to_str().unwrap(), e.to_string());
    }
}

const ERRORS: &[Error] = &[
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

/// The answers in `cases.rs` are those of the library.
#[test]
#[ignore = "needs $LIBIDN2"]
fn recorded_names() {
    let lib = LibIdn2::load();
    for (name, nontransitional, transitional, unicode) in NAMES {
        let recorded = [nontransitional, transitional, unicode]
            .map(|r| r.map(String::from).map_err(Error::number));
        assert_eq!(lib.all(name), recorded, "{name:?}");
    }
}

#[test]
#[ignore = "needs $LIBIDN2"]
fn speed() {
    let lib = LibIdn2::load();
    for name in [
        "www.example.com",
        "_443._tcp.fedoraproject.org",
        "xn--f-1gaa.xn--br-via.example",
        "föö.bär.example",
        "www.☕.com",
    ] {
        let time = |f: &dyn Fn() -> [Answer; 3]| {
            let start = Instant::now();
            for _ in 0..100_000 {
                let _ = std::hint::black_box(f());
            }
            start.elapsed() / 100_000
        };
        println!(
            "{name}: {:?} (libidn2 {:?})",
            time(&|| ours(name)),
            time(&|| lib.all(name))
        );
    }
}

#[test]
#[ignore = "needs $LIBIDN2"]
fn every_character() {
    let mut compare = Compare::new();
    println!(
        "{} characters are newer than the library",
        compare.newer.len()
    );
    for c in '\u{1}'..=char::MAX {
        for name in [
            format!("{c}"),
            format!("a{c}b"),
            format!("ä{c}ä"),
            format!("א{c}א"),
            format!("e.{c}\u{301}"),
        ] {
            compare.check(&name);
        }
        let mut encoded = String::from("xn--");
        encode(&mut encoded, &[c, 'ä'], 63).unwrap();
        compare.check(&encoded);
    }
    compare.report();
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn char(&mut self) -> char {
        /// Letters, marks, digits and signs of several scripts, whatever has a rule of its own, and what composes.
        const SPECIAL: &[char] = &[
            '-', '-', '.', '_', ' ', '0', '9', 'A', 'z', 'ß', 'ẞ', 'ς', 'Ω', 'ſ', '\u{200c}',
            '\u{200d}', '\u{94d}', '\u{915}', '\u{628}', '\u{627}', '\u{631}', '\u{640}',
            '\u{660}', '\u{6f0}', '\u{5d0}', '\u{5b0}', '\u{ad}', '\u{300}', '\u{301}', '\u{308}',
            '\u{323}', '\u{327}', '\u{345}', '\u{3099}', 'カ', 'ハ', '・', '·', '。', '．',
            '\u{1100}', '\u{1161}', '\u{11a8}', '가', '각', '☕', '💩', '\u{fe0f}', '\u{378}',
            '\u{e000}', '\u{85}', '\u{338}', '≠', '=', '<', 'Å', '\u{fb2a}', '\u{958}', '①', '㍿',
            '\u{2024}', '\u{fffd}', '+', '!',
        ];
        loop {
            let code = match self.below(12) {
                0..=2 => return char::from(b"abcdexyz019-"[self.below(12)]),
                3 | 4 => return SPECIAL[self.below(SPECIAL.len())],
                5 => 0xa0 + self.below(0x260),
                6 => 0x300 + self.below(0x100),
                7 => 0x590 + self.below(0x270),
                8 => 0x900 + self.below(0x900),
                9 => 0x1e00 + self.below(0x300),
                10 => 0x3000 + self.below(0xa000),
                _ => self.below(0x3_0000),
            };
            if let Some(c) = u32::try_from(code).ok().and_then(char::from_u32)
                && c != '\0'
            {
                return c;
            }
        }
    }

    fn label(&mut self) -> String {
        let len = match self.below(20) {
            0 => 50 + self.below(20),
            1 => self.below(300),
            2..=6 => 0,
            _ => 1 + self.below(6),
        };
        // Mostly of one kind, since all but a few mixtures are refused for the first mistake.
        let kind = self.below(6);
        let start = 0xa0 + self.below(0x3000);
        let chars: Vec<char> = (0..len)
            .map(|_| match kind {
                0 => char::from(b"abcdefgh019AZ_-"[self.below(15)]),
                1 | 2 => char::from_u32((start + self.below(40)) as u32).unwrap_or('a'),
                3 if self.below(4) > 0 => char::from(b"abc"[self.below(3)]),
                _ => self.char(),
            })
            .collect();
        if self.below(3) > 0 {
            return chars.into_iter().collect();
        }
        let mut encoded = String::from(["xn--", "xn--", "xn--", "XN--", "xN--"][self.below(5)]);
        if encode(&mut encoded, &chars[..chars.len().min(63)], 63).is_err() {
            encoded.push('a');
        }
        if self.below(4) == 0 {
            let at = encoded.len() - self.below(encoded.len() - 3);
            encoded.insert(at, char::from(b"abcxyz0129-A"[self.below(12)]));
        }
        encoded
    }
}

#[test]
#[ignore = "needs $LIBIDN2"]
fn random_names() {
    let mut compare = Compare::new();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let n = std::env::var("N").map_or(1_000_000, |n| n.parse().unwrap());
    for _ in 0..n {
        let labels: Vec<_> = (0..=random.below(4)).map(|_| random.label()).collect();
        compare.check(&labels.join("."));
    }
    compare.report();
}

/// Those of IdnaTestV2.txt, whose answers are in `unicode.rs`.
#[test]
#[ignore = "needs $LIBIDN2 and $IDNA_TEST"]
fn names_of_idna_test() {
    let mut compare = Compare::new();
    let test = std::fs::read_to_string(std::env::var("IDNA_TEST").unwrap()).unwrap();
    for line in test.lines() {
        let line = line.split('#').next().unwrap();
        for field in line
            .split(';')
            .map(str::trim)
            .filter(|f| !f.starts_with('['))
        {
            if let Some(name) = crate::unicode_tests::unescape(field)
                && !name.is_empty()
                && !name.contains('\0')
            {
                compare.check(&name);
            }
        }
    }
    compare.report();
}
