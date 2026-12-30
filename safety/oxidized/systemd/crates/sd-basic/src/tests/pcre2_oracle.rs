//! The same patterns and subjects for libpcre2 and for our matcher. `$LIBPCRE2` is the path of libpcre2-8.so.0.

use std::ffi::{c_int, c_void};
use std::ops::Range;
use std::ptr::null_mut;

use super::Pattern;
use super::set::Set;
use super::syntax::{Node, Parser};
use super::unicode_data::{aliases, read};
use crate::dlfcn_util::Library;
use crate::dlsym_table;
use crate::log::LOG_ERR;

dlsym_table! {
    pub struct LibPcre2("libpcre2-8.so.0", without note) {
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
const PCRE2_NO_UTF_CHECK: u32 = 0x4000_0000;
const PCRE2_ERROR_NOMATCH: c_int = -1;

/// What each group has matched, the whole match first
pub type Groups = Vec<Option<Range<usize>>>;
pub type Found = Result<Option<Groups>, String>;

pub fn library() -> &'static LibPcre2 {
    let path = std::env::var("LIBPCRE2").expect("LIBPCRE2 is not set");
    // The table finds what is loaded already by its soname.
    Library::open(&path).unwrap();
    LibPcre2::get(LOG_ERR).unwrap()
}

/// A pattern that libpcre2 has compiled
pub struct Theirs<'a> {
    lib: &'a LibPcre2,
    code: *mut c_void,
    data: *mut c_void,
}

impl Drop for Theirs<'_> {
    fn drop(&mut self) {
        // SAFETY: ours, and not used anymore.
        unsafe { (self.lib.pcre2_match_data_free_8)(self.data) };
        // SAFETY: as above.
        unsafe { (self.lib.pcre2_code_free_8)(self.code) };
    }
}

fn error_message(lib: &LibPcre2, code: c_int) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is passed with its size.
    let n = unsafe { (lib.pcre2_get_error_message_8)(code, buf.as_mut_ptr(), buf.len()) };
    String::from_utf8_lossy(&buf[..usize::try_from(n).unwrap()]).into_owned()
}

impl<'a> Theirs<'a> {
    pub fn new(lib: &'a LibPcre2, pattern: &[u8], caseless: bool) -> Result<Self, String> {
        let (mut error, mut offset) = (0, 0);
        let flags = if caseless { PCRE2_CASELESS } else { 0 };
        // SAFETY: the pattern is passed with its length, the results are written to variables of ours.
        let code = unsafe {
            (lib.pcre2_compile_8)(
                pattern.as_ptr(),
                pattern.len(),
                flags,
                &raw mut error,
                &raw mut offset,
                null_mut(),
            )
        };
        if code.is_null() {
            return Err(error_message(lib, error));
        }
        // SAFETY: no custom context.
        let data = unsafe { (lib.pcre2_match_data_create_8)(1000, null_mut()) };
        Ok(Self { lib, code, data })
    }

    fn find_at(&self, s: &[u8], at: usize, flags: u32) -> Found {
        // It calculates with the address, and an empty Vec has none.
        let p = if s.is_empty() {
            b"x".as_ptr()
        } else {
            s.as_ptr()
        };
        let context = null_mut();
        // SAFETY: the subject is passed with its length, pattern and match data are valid.
        let r = unsafe {
            (self.lib.pcre2_match_8)(self.code, p, s.len(), at, flags, self.data, context)
        };
        match r {
            PCRE2_ERROR_NOMATCH => Ok(None),
            ..0 => Err(error_message(self.lib, r)),
            n => {
                let n = usize::try_from(n).unwrap();
                // SAFETY: after a match the vector has that many pairs.
                let v = unsafe {
                    let v = (self.lib.pcre2_get_ovector_pointer_8)(self.data);
                    std::slice::from_raw_parts(v.cast::<[usize; 2]>(), n)
                };
                let groups = v.iter().map(|v| (v[0] != usize::MAX).then_some(v[0]..v[1]));
                Ok(Some(groups.collect()))
            }
        }
    }

    pub fn find(&self, s: &[u8]) -> Found {
        self.find_at(s, 0, 0)
    }

    /// All places where the pattern matches something
    fn find_all(&self, s: &[u8]) -> Vec<Range<usize>> {
        let mut all = Vec::new();
        let mut at = 0;
        while let Some(groups) = self.find_at(s, at, PCRE2_NO_UTF_CHECK).unwrap() {
            let range = groups[0].clone().unwrap();
            assert!(!range.is_empty());
            at = range.end;
            all.push(range);
        }
        all
    }
}

pub fn ours(pattern: &Pattern, s: &[u8]) -> Found {
    let mut groups: Groups = match pattern.find_groups(s) {
        Ok(Some(groups)) => groups
            .into_iter()
            .map(|(from, to)| (to != usize::MAX).then_some(from..to))
            .collect(),
        Ok(None) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // PCRE2 only tells of the groups up to the last one that is set.
    while groups.last().is_some_and(Option::is_none) {
        groups.pop();
    }
    Ok(Some(groups))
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

/// For patterns with `(*UTF)` or `(*UCP)`, or none of the two
#[rustfmt::skip]
const UNICODE_TOKENS: &[&str] = &[
    "\\X", "\\X+", "\\X*?", "\\X{2}", "\\p{L}", "\\p{Han}", "\\p{Greek}", "\\P{Latin}", "\\p{sc:Common}", "\\p{Emoji}", "\\p{Lowercase}",
    "\\p{Lu}", "\\p{Lt}", "\\p{Mn}", "\\p{bc=al}", "\\p{Xwd}", "\\p{Any}", "\\P{Any}", "\\p{Nd}", "[\\p{L}1]", "[^\\p{Ll}]", "[^\\P{Lu}a]",
    "\\x{e9}", "\\x{100}", "\\x{212a}", "\\x{1f600}", "\\N{U+3b1}", "\\x{d800}", "\\x{110000}", "\\777", "é", "É", "ß", "ẞ", "ſ", "K", "k", "s",
    "İ", "ı", "i", "I", "α", "Σ", "ς", "[é-ü]", "[α-ω]", "[^é]", "[^k]", "[Kk]", "[\\x{100}-\\x{250}]", "[ßſ]", "[[:^alpha:]]", "[[:punct:]]",
    "[[:graph:]]", "[[:print:]]", "[[:xdigit:]]", "[[:space:]é]", "[[:<:]]", "[[:>:]]", "\\D", "\\H", "\\V", "[\\H\\W]", "[^\\S]", "(*sr:", "(*asr:",
    "(?a)", "(?aW)", "(?aD:", "(?r)", "(?-r)", "(?i)", "(?i)", "(é|k)", "(?i:\\1)", "(.)\\1", "(?i)(..)\\1", "(?<é>", "\\k<é>", "(?<=é)", "(?<=..)",
    "(?<!\\w{1,2})", "(?<=k|ab)", "(?[\\p{L} - [a-z]])", "(?[\\w & \\P{Latin}])", "(*SKIP)", "(*THEN)", "(*PRUNE)", "(*COMMIT)", "(*F)",
    ".*", ".+?", "\\w+", "\\W*", "\\b", "\\B", "\\R", "\u{2028}", "(?x) \u{2028}\u{85}a", "\\Q\u{e9}k\\E",
];

const UNICODE_STARTS: &[&str] = &[
    "(*UTF)",
    "(*UTF)",
    "(*UTF8)",
    "(*UCP)",
    "(*UTF)(*UCP)",
    "(*UCP)(*UTF)",
    "",
    "(*UTF)(*CASELESS_RESTRICT)",
    "(*UTF)(*TURKISH_CASING)",
    "(*UCP)(*CASELESS_RESTRICT)",
    "(*UTF)(*UCP)(*TURKISH_CASING)",
    "(*TURKISH_CASING)",
    "(*UTF)(*ANY)",
    "(*UTF)(*CRLF)",
    "(*UTF)(*BSR_ANYCRLF)",
    "(*UTF)(*NO_START_OPT)",
];

const UNICODE_SUBJECTS: &[&str] = &[
    "a",
    "b",
    "k",
    "K",
    "s",
    "S",
    "i",
    "I",
    "1",
    " ",
    "_",
    ".",
    "-",
    "\r",
    "\n",
    "é",
    "É",
    "e\u{301}",
    "ß",
    "ẞ",
    "ſ",
    "\u{212a}",
    "İ",
    "ı",
    "α",
    "Σ",
    "ς",
    "σ",
    "я",
    "א",
    "ع",
    "٣",
    "३",
    "\u{b7}",
    "漢",
    "ひ",
    "カ",
    "ㄅ",
    "한",
    "\u{1100}",
    "\u{1161}",
    "\u{11a8}",
    "\u{200d}",
    "\u{300}",
    "\u{903}",
    "\u{600}",
    "🇩",
    "🇪",
    "😀",
    "👩",
    "\u{1f3fd}",
    "\u{85}",
    "\u{2028}",
    "\u{a0}",
    "\u{3000}",
    "\u{180e}",
    "ǅ",
    "Ⅷ",
    "ⅷ",
    "\u{378}",
    "\u{10ffff}",
    "\u{e000}",
    "\u{61c}",
    "Ａ",
];

/// What a pattern does with some subjects, or why it is refused
type Result6 = Result<Vec<Found>, String>;

struct Counts {
    n: usize,
    n_compiled: usize,
    n_found: usize,
    n_optimized: usize,
    differences: Vec<String>,
}

fn compare(
    counts: &mut Counts,
    lib: &LibPcre2,
    pattern: &str,
    caseless: bool,
    subjects: &[Vec<u8>],
) {
    let theirs = |pattern: &str| -> Result6 {
        let p = Theirs::new(lib, pattern.as_bytes(), caseless)?;
        Ok(subjects.iter().map(|s| p.find(s)).collect())
    };
    let ours = Pattern::new(pattern.as_bytes(), caseless);
    let ours: Result6 = ours
        .map(|p| subjects.iter().map(|s| self::ours(&p, s)).collect())
        .map_err(str::to_owned);
    let expected = theirs(pattern);
    counts.n += 1;
    if let Ok(found) = &expected {
        counts.n_compiled += 1;
        counts.n_found += found.iter().filter(|r| matches!(r, Ok(Some(_)))).count();
    }
    if ours == expected {
        return;
    }
    // Its optimizations take `\R` and `.` for things that no text is both of, and a group that refers to itself for longer than
    // it need be.
    if ours == theirs(&format!("(*NO_AUTO_POSSESS)(*NO_START_OPT){pattern}")) {
        counts.n_optimized += 1;
        return;
    }
    let subjects: Vec<_> = subjects
        .iter()
        .map(|s| String::from_utf8_lossy(s))
        .collect();
    counts.differences.push(format!(
        "{pattern:?} {caseless} {subjects:?}:\n  PCRE2: {expected:?}\n  ours:  {ours:?}"
    ));
}

impl Counts {
    fn new() -> Self {
        Self {
            n: 0,
            n_compiled: 0,
            n_found: 0,
            n_optimized: 0,
            differences: Vec::new(),
        }
    }

    fn finish(self) {
        println!(
            "{} patterns, {} compiled, {} subjects match, {} optimized wrongly, {} differ",
            self.n,
            self.n_compiled,
            self.n_found,
            self.n_optimized,
            self.differences.len()
        );
        let shown = &self.differences[..self.differences.len().min(20)];
        assert!(shown.is_empty(), "{}", shown.join("\n"));
    }
}

/// Without optimization all of it would take a quarter of an hour, and the check in a virtual machine has none.
const IS_SLOW: bool = cfg!(debug_assertions);

fn number_of_patterns() -> usize {
    let default = if IS_SLOW { 20_000 } else { 200_000 };
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

fn random_pattern(random: &mut Random, tokens: &[&[&str]]) -> String {
    let mut pattern: String = (0..=random.below(9))
        .map(|_| {
            let tokens = random.pick(tokens);
            random.pick(tokens)
        })
        .collect();
    if random.below(3) > 0 {
        let open = pattern.matches('(').count();
        let closed = pattern.matches(')').count();
        pattern.push_str(&")".repeat(open.saturating_sub(closed)));
    }
    pattern
}

#[test]
#[ignore = "needs $LIBPCRE2"]
fn same_as_pcre2() {
    let n = number_of_patterns();
    let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ n as u64);
    let mut counts = Counts::new();
    for _ in 0..n {
        let pattern = random_pattern(&mut random, &[TOKENS]);
        let subjects = [(); 6].map(|()| {
            (0..random.below(9))
                .flat_map(|_| random.pick(SUBJECTS).iter().copied())
                .collect::<Vec<u8>>()
        });
        compare(
            &mut counts,
            library(),
            &pattern,
            random.below(4) == 0,
            &subjects,
        );
    }
    counts.finish();
}

/// The same with characters
#[test]
#[ignore = "needs $LIBPCRE2"]
fn same_as_pcre2_with_unicode() {
    let n = number_of_patterns();
    let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ n as u64);
    let mut counts = Counts::new();
    for _ in 0..n {
        let start = random.pick(UNICODE_STARTS);
        let mut pattern = random_pattern(&mut random, &[TOKENS, UNICODE_TOKENS, UNICODE_TOKENS]);
        if start.contains("UTF") {
            // "This has undefined results", says pcre2pattern(3), as the text goes on in the middle of a character.
            pattern = pattern.replace("\\C", "");
        }
        let subjects = [(); 6].map(|()| {
            let mut s: Vec<u8> = (0..random.below(9))
                .flat_map(|_| random.pick(UNICODE_SUBJECTS).bytes())
                .collect();
            // Some are not UTF-8.
            if random.below(12) == 0 && !s.is_empty() {
                let at = random.below(s.len());
                s[at] = random.pick(&[0x80, 0xc0, 0xc3, 0xe0, 0xed, 0xf0, 0xf5, 0xf8, 0xfc, 0xff]);
                s.truncate(s.len() - random.below(2));
            }
            s
        });
        let pattern = format!("{start}{pattern}");
        compare(
            &mut counts,
            library(),
            &pattern,
            random.below(3) == 0,
            &subjects,
        );
    }
    counts.finish();
}

/// All of them in one text, and where each begins
fn all_characters() -> (Vec<u8>, Vec<usize>) {
    let mut text = String::new();
    let mut at = Vec::new();
    for c in 0..=0x10_ffff {
        at.push(text.len());
        text.extend(char::from_u32(c));
    }
    (text.into(), at)
}

/// Where the ranges of a set begin and end. The surrogates belong to what is before them, as no text has them.
fn bounds_of(set: &Set, at: &[usize], len: usize) -> Vec<Range<usize>> {
    let mut all: Vec<Range<usize>> = Vec::new();
    let mut start = None;
    for c in (0..0xd800).chain(0xe000..=0x10_ffff) {
        match (start, set.contains(c)) {
            (None, true) => start = Some(at[c as usize]),
            (Some(from), false) => {
                all.push(from..at[c as usize]);
                start = None;
            }
            _ => {}
        }
    }
    all.extend(start.map(|from| from..len));
    all
}

/// The set that a pattern consists of
fn set_of(pattern: &str) -> Result<Set, String> {
    let syntax = Parser::parse(pattern.as_bytes(), false)?;
    match syntax.node {
        Node::Repeat { node, .. } => match *node {
            Node::Set(s) | Node::Class(s) => Ok(*s),
            Node::Char(c) => Ok(Set::of_chars(&[c])),
            node => panic!("{pattern}: {node:?}"),
        },
        node => panic!("{pattern}: {node:?}"),
    }
}

/// If it is slow only one in `step`, which is odd as every other one is an opposite.
fn compare_sets(patterns: impl Iterator<Item = String>, step: usize) -> (usize, usize) {
    let lib = library();
    let (text, at) = all_characters();
    let (mut n, mut n_refused) = (0, 0);
    let mut differences = Vec::new();
    for pattern in patterns.step_by(if IS_SLOW { step } else { 1 }) {
        n += 1;
        let theirs = Theirs::new(lib, pattern.as_bytes(), false).map(|p| p.find_all(&text));
        let ours = set_of(&pattern).map(|s| bounds_of(&s, &at, text.len()));
        n_refused += usize::from(theirs.is_err());
        if ours != theirs {
            let count =
                |r: &Result<Vec<_>, String>| r.as_ref().map(Vec::len).map_err(String::clone);
            differences.push(format!(
                "{pattern}: {:?}, ours {:?}",
                count(&theirs),
                count(&ours)
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "{}: {differences:#?}",
        differences.len()
    );
    (n, n_refused)
}

/// Every property under every name that Unicode has for it, most of which PCRE2 does not know, with each character
#[test]
#[ignore = "needs $LIBPCRE2 and $UNICODE_DATA"]
fn same_properties() {
    let values = read("PropertyValueAliases.txt");
    let mut names: Vec<String> = aliases(&read("PropertyAliases.txt"), None).concat();
    for property in ["gc", "sc", "bc", "age", "blk", "GCB"] {
        for name in aliases(&values, Some(property)).concat() {
            for prefix in [
                "sc:",
                "Script=",
                "scx:",
                "Script_Extensions=",
                "bc=",
                "bidi class:",
                "gc=",
            ] {
                names.push(format!("{prefix}{name}"));
            }
            names.push(format!("bidi{name}"));
            names.push(name);
        }
    }
    names.extend(["any", "l&", "xan", "xsp", "xps", "xwd", "xuc", "ascii"].map(String::from));
    names.sort();
    names.dedup();
    let patterns = names.iter().enumerate().map(|(i, name)| {
        let p = if i % 2 == 0 { 'p' } else { 'P' };
        format!("(*UTF)\\{p}{{{name}}}+")
    });
    let (n, n_refused) = compare_sets(patterns, 21);
    println!("{n} names, {n_refused} of them unknown");
    assert!(n - n_refused > if IS_SLOW { 10 } else { 1000 });
}

/// All classes and escape sequences, for each way to handle Unicode
#[test]
#[ignore = "needs $LIBPCRE2"]
fn same_classes() {
    let mut items: Vec<String> = ["\\d", "\\w", "\\s", "\\h", "\\v", "\\N", "."]
        .map(String::from)
        .to_vec();
    items.extend(["\\D", "\\W", "\\S", "\\H", "\\V"].map(String::from));
    #[rustfmt::skip]
    let classes = [
        "alpha", "lower", "upper", "alnum", "ascii", "blank", "cntrl", "digit", "graph", "print", "punct", "space", "word", "xdigit",
    ];
    for class in classes {
        items.push(format!("[[:{class}:]]"));
        items.push(format!("[^[:{class}:]é]"));
        items.push(format!("[[:^{class}:]]"));
    }
    #[rustfmt::skip]
    let starts = [
        "", "(*UCP)", "(*UCP)(?i)", "(?i)", "(*UCP)(?a)", "(*UCP)(?aD)", "(*UCP)(?aS)", "(*UCP)(?aW)", "(*UCP)(?aP)", "(*UCP)(?aT)",
        "(*UCP)(?a-a)", "(*UCP)(?a)(?^)", "(*ANY)", "(*ANYCRLF)", "(*NUL)",
    ];
    let patterns = starts.iter().flat_map(|start| {
        // An option has to come after them.
        let (verbs, options) = start.split_at(start.find("(?").unwrap_or(start.len()));
        items
            .iter()
            .map(move |item| format!("{verbs}(*UTF){options}{item}+"))
    });
    let patterns: Vec<String> = patterns.collect();
    // An option is a node of its own for nobody.
    let (n, n_refused) = compare_sets(patterns.into_iter(), 11);
    println!("{n} sets");
    assert_eq!(n_refused, 0);
}

/// Every character that has another case, or that Unicode maps to one in some way
#[test]
#[ignore = "needs $LIBPCRE2 and $UNICODE_DATA"]
fn same_cases() {
    let lib = library();
    let code = |s: &str| u32::from_str_radix(s, 16).unwrap();
    let mut chars: Vec<u32> = Vec::new();
    for line in read("UnicodeData.txt").lines() {
        let fields: Vec<&str> = line.split(';').collect();
        let others = fields[12..15].iter().filter(|s| !s.is_empty());
        let mut others: Vec<u32> = others.map(|s| code(s)).collect();
        if !others.is_empty() {
            others.push(code(fields[0]));
            chars.extend(others);
        }
    }
    for line in read("CaseFolding.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        chars.extend(line.split(';').next().filter(|s| !s.is_empty()).map(code));
    }
    chars.sort_unstable();
    chars.dedup();
    assert!(chars.len() > 2900);
    let subject: String = chars.iter().filter_map(|c| char::from_u32(*c)).collect();
    let starts: Vec<usize> = subject.char_indices().map(|(at, _)| at).collect();

    let mut random = Random(1);
    let mut n = 0;
    let mut differences = Vec::new();
    for start in [
        "(*UTF)",
        "(*UTF)(*CASELESS_RESTRICT)",
        "(*UTF)(*TURKISH_CASING)",
    ] {
        let singles = chars
            .iter()
            .flat_map(|c| [format!("\\x{{{c:x}}}"), format!("[^\\x{{{c:x}}}]")]);
        let ranges: Vec<String> = (0..3000)
            .map(|_| {
                let (a, b) = (random.below(chars.len()), random.below(200));
                let (a, b) = (chars[a], chars[(a + b).min(chars.len() - 1)]);
                format!(
                    "[{}\\x{{{a:x}}}-\\x{{{b:x}}}]",
                    random.pick(&["", "^", "z\\d", "k"])
                )
            })
            .collect();
        for item in singles.chain(ranges) {
            n += 1;
            let pattern = format!("{start}(?i){item}+");
            let theirs = Theirs::new(lib, pattern.as_bytes(), false).unwrap();
            let theirs = theirs.find_all(subject.as_bytes());
            let set = set_of(&pattern).unwrap();
            let mut ours: Vec<Range<usize>> = Vec::new();
            for (c, at) in chars.iter().zip(&starts) {
                if set.contains(*c) {
                    let end = at + char::from_u32(*c).unwrap().len_utf8();
                    match ours.last_mut() {
                        Some(last) if last.end == *at => last.end = end,
                        _ => ours.push(*at..end),
                    }
                }
            }
            if ours != theirs {
                differences.push(format!("{pattern}: {theirs:?}, ours {ours:?}"));
            }
        }
    }
    println!("{n} patterns for {} characters", chars.len());
    let shown = &differences[..differences.len().min(30)];
    assert!(shown.is_empty(), "{}: {shown:#?}", differences.len());
}
