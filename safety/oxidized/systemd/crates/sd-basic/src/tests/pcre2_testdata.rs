//! The tests of PCRE2 itself: `$PCRE2_TESTS` is `testdata` of its sources, with the input of its program `pcre2test` and what that prints.
//! Each case is run by libpcre2 as well, which shows that they are read the way they are meant.
//!
//! Options that `pcre2test` hands to the library become ones that a pattern can have, as patterns of systemd have no others. What only
//! those of the library can do does not apply.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::Pattern;
use super::oracle::{Found, Theirs, library, ours};
use super::unicode::char_at;

/// Those of a file in the order of `FILES`: cases, those that apply, and those that pass
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    cases: usize,
    apply: usize,
    pass: usize,
}

/// 11,777 of 11,781. Of the four others the first three belong to the other matcher and are not what libpcre2 does with ours either. The
/// last one is about how much memory a certain number of groups takes.
const FILES: [(&str, Counts); 13] = [
    ("1", counts(2648, 2648, 2648)),
    ("2", counts(3260, 1689, 1689)),
    ("4", counts(1532, 1532, 1532)),
    ("5", counts(1541, 894, 894)),
    // For the other matcher of the library, which finds all matches at a place. Ours has to be one of them.
    ("6", counts(2148, 1800, 1797)),
    ("7", counts(1352, 1279, 1279)),
    ("9", counts(23, 11, 11)),
    ("10", counts(309, 170, 170)),
    ("15", counts(85, 33, 32)),
    ("21", counts(4, 3, 3)),
    // `\\C` in UTF-8
    ("22", counts(43, 43, 43)),
    ("26", counts(761, 761, 761)),
    ("27", counts(918, 918, 918)),
];

const fn counts(cases: usize, apply: usize, pass: usize) -> Counts {
    Counts { cases, apply, pass }
}

/// Names that only change what is printed in addition
#[rustfmt::skip]
const PRINTED: &[&str] = &[
    "", "B", "I", "aftertext", "allaftertext", "allcaptures", "altglobal", "bincode", "fullbincode", "g", "gg", "global", "info", "mark",
    "memory", "framesize", "no_jit", "jit", "use_length", "callout_none", "jitstack", "copy_matched_subject",
    "null_context", "heapframes_size",
];

#[derive(Default)]
struct Options {
    /// To be put in front: `(*UTF)` and the like
    starts: Vec<String>,
    /// Letters for `(?...)`
    letters: String,
    is_hex: bool,
    is_dfa: bool,
    /// `ovector`
    n_groups: Option<usize>,
    /// Backslashes in subjects are only that.
    is_literal: bool,
    /// The first one that does not apply
    other: Option<String>,
}

impl Options {
    fn read(&mut self, modifiers: &str) {
        for m in modifiers.trim().split([',', ' ']) {
            let (name, value) = m.split_once('=').unwrap_or((m, ""));
            let start = match name {
                "utf" => "(*UTF)".into(),
                "ucp" => "(*UCP)".into(),
                "no_start_optimize" => "(*NO_START_OPT)".into(),
                "no_auto_possess" => "(*NO_AUTO_POSSESS)".into(),
                "no_dotstar_anchor" => "(*NO_DOTSTAR_ANCHOR)".into(),
                "caseless_restrict" => "(*CASELESS_RESTRICT)".into(),
                "turkish_casing" => "(*TURKISH_CASING)".into(),
                "newline" => format!("(*{})", value.to_uppercase()),
                "bsr" => format!("(*BSR_{})", value.to_uppercase()),
                _ => String::new(),
            };
            if !start.is_empty() {
                self.starts.push(start);
                continue;
            }
            let letters = match name {
                "ascii_all" => "a",
                "ascii_bsd" => "aD",
                "ascii_bss" => "aS",
                "ascii_bsw" => "aW",
                "ascii_digit" => "aT",
                "ascii_posix" => "aP",
                "caseless" => "i",
                "dotall" => "s",
                "dupnames" => "J",
                "extended" => "x",
                "extended_more" => "xx",
                "multiline" => "m",
                "no_auto_capture" => "n",
                "ungreedy" => "U",
                "hex" => {
                    self.is_hex = true;
                    ""
                }
                "ovector" => {
                    self.n_groups = value.parse().ok();
                    ""
                }
                "subject_literal" => {
                    self.is_literal = true;
                    ""
                }
                "dfa" => {
                    self.is_dfa = true;
                    ""
                }
                name if PRINTED.contains(&name) => "",
                // Several of one letter each
                name if name.bytes().all(|c| b"BIgimnsxra".contains(&c)) => {
                    let letters = name.bytes().filter(|c| b"imnsxra".contains(c));
                    self.letters.extend(letters.map(char::from));
                    ""
                }
                name => {
                    self.other.get_or_insert_with(|| name.into());
                    ""
                }
            };
            self.letters.push_str(letters);
        }
    }

    /// The pattern with what stands for the options, after what it begins with itself
    fn apply(&self, pattern: &[u8]) -> Vec<u8> {
        let mut at = 0;
        while pattern[at..].starts_with(b"(*") {
            let rest = &pattern[at + 2..];
            let n = rest.iter().position(|c| *c == b')').unwrap_or(rest.len());
            let name = rest[..n].split(|c| *c == b'=').next().unwrap();
            #[rustfmt::skip]
            const STARTS: &[&[u8]] = &[
                b"UTF", b"UTF8", b"UCP", b"NOTEMPTY", b"NOTEMPTY_ATSTART", b"NO_AUTO_POSSESS", b"NO_DOTSTAR_ANCHOR", b"NO_JIT",
                b"NO_START_OPT", b"CASELESS_RESTRICT", b"TURKISH_CASING", b"LIMIT_HEAP", b"LIMIT_MATCH", b"LIMIT_DEPTH",
                b"LIMIT_RECURSION", b"CR", b"LF", b"CRLF", b"ANY", b"NUL", b"ANYCRLF", b"BSR_ANYCRLF", b"BSR_UNICODE",
            ];
            if !STARTS.contains(&name) || n == rest.len() {
                break;
            }
            at += n + 3;
        }
        let mut all = self.starts.concat().into_bytes();
        all.extend(&pattern[..at]);
        if !self.letters.is_empty() {
            all.extend(format!("(?{})", self.letters).bytes());
        }
        all.extend(&pattern[at..]);
        all
    }
}

fn hex(pattern: &[u8]) -> Vec<u8> {
    let mut all = Vec::new();
    let mut rest = pattern.trim_ascii();
    while let [first, after @ ..] = rest {
        // What is in quotation marks is meant as it is.
        if matches!(first, b'"' | b'\'') {
            let n = after.iter().position(|c| c == first).unwrap();
            all.extend(&after[..n]);
            rest = &after[n + 1..];
        } else {
            let digits = std::str::from_utf8(&rest[..2]).unwrap();
            all.push(u8::from_str_radix(digits, 16).unwrap());
            rest = &rest[2..];
        }
        rest = rest.trim_ascii_start();
    }
    all
}

/// Also what is no character
fn encode(out: &mut Vec<u8>, c: u32) {
    let n = match c {
        0..0x80 => return out.push(c as u8),
        0x80..0x800 => 1,
        0x800..0x1_0000 => 2,
        0x1_0000..0x20_0000 => 3,
        0x20_0000..0x400_0000 => 4,
        _ => 5,
    };
    let lead = [0xc0u32, 0xe0, 0xf0, 0xf8, 0xfc][n - 1];
    out.push((lead | c >> (6 * n)) as u8);
    (0..n)
        .rev()
        .for_each(|i| out.push((0x80 | c >> (6 * i) & 0x3f) as u8));
}

/// The subject on a line, and the modifiers after it
fn subject(line: &[u8], utf: bool) -> (Vec<u8>, String) {
    let mut all = Vec::new();
    let mut at = 0;
    let mut repeated: Option<usize> = None;
    let digits = |at: usize, radix: u32, max: usize| {
        let is_digit = |c: &&u8| char::from(**c).is_digit(radix);
        let n = line[at..].iter().take(max).take_while(is_digit).count();
        let text = std::str::from_utf8(&line[at..at + n]).unwrap();
        (u32::from_str_radix(text, radix).unwrap_or(0), at + n)
    };
    while at < line.len() {
        let c = line[at];
        at += 1;
        if c == b']'
            && let Some(start) = repeated.take()
        {
            assert_eq!(line[at], b'{');
            let (n, end) = digits(at + 1, 10, 9);
            assert_eq!(line[end], b'}');
            at = end + 1;
            let part = all[start..].to_vec();
            (1..n).for_each(|_| all.extend(&part));
            continue;
        }
        if c != b'\\' {
            all.push(c);
            continue;
        }
        let Some(c) = line.get(at).copied() else {
            break;
        };
        at += 1;
        let (c, is_raw) = match c {
            b'a' => (7, true),
            b'b' => (8, true),
            b'e' => (0x1b, true),
            b'f' => (0x0c, true),
            b'n' => (0x0a, true),
            b'r' => (0x0d, true),
            b't' => (9, true),
            b'v' => (0x0b, true),
            b'0'..=b'7' => {
                let (c, end) = digits(at - 1, 8, 3);
                at = end;
                (c, c < 256)
            }
            b'x' | b'o' if line.get(at) == Some(&b'{') => {
                let (c, end) = digits(at + 1, if c == b'x' { 16 } else { 8 }, 40);
                assert_eq!(line[end], b'}');
                at = end + 1;
                (c, false)
            }
            b'x' => {
                let (c, end) = digits(at, 16, 2);
                at = end;
                (c, true)
            }
            b'N' => {
                assert!(line[at..].starts_with(b"{U+"));
                let (c, end) = digits(at + 3, 16, 8);
                assert_eq!(line[end], b'}');
                at = end + 1;
                encode(&mut all, c);
                continue;
            }
            b'=' => return (all, String::from_utf8_lossy(&line[at..]).into_owned()),
            b'[' => {
                repeated = Some(all.len());
                continue;
            }
            // A character may have more bytes.
            c => (u32::from(c), true),
        };
        if is_raw || !utf {
            all.push(c as u8);
        } else {
            encode(&mut all, c);
        }
    }
    (all, String::new())
}

/// As `pcre2test` prints it
fn printed(s: &[u8], utf: bool) -> String {
    let mut all = String::new();
    let mut at = 0;
    while at < s.len() {
        let (c, next) = match s[at..].utf8_chunks().next() {
            Some(chunk) if utf && !chunk.valid().is_empty() => char_at(s, at),
            _ => (u32::from(s[at]), at + 1),
        };
        at = next;
        all.push_str(&match c {
            0x20..0x7f => char::from(c as u8).to_string(),
            c if utf => format!("\\x{{{c:x}}}"),
            c => format!("\\x{c:02x}"),
        });
    }
    all
}

/// The lines that `pcre2test` prints for the first match, without what we do not have
fn report(found: &Found, s: &[u8], utf: bool) -> Vec<String> {
    match found {
        Err(e) => vec![format!("error: {e}")],
        Ok(None) => vec!["No match".into()],
        Ok(Some(groups)) => groups
            .iter()
            .enumerate()
            .map(|(i, g)| match g {
                Some(range) => format!("{i:2}: {}", printed(&s[range.clone()], utf)),
                None => format!("{i:2}: <unset>"),
            })
            .collect(),
    }
}

/// What is expected, in the same form
fn expected(lines: &[&[u8]], utf: bool) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for line in lines {
        let line = String::from_utf8_lossy(line);
        if let Some((_, e)) = line
            .strip_prefix("Failed: error ")
            .and_then(|e| e.split_once(": "))
        {
            if !all.is_empty() {
                break;
            }
            // Subjects that are not UTF-8 have the place at the end.
            let e = e.split(" at offset ").next().unwrap();
            all.push(format!("error: {e}"));
        } else if line.starts_with("No match") {
            all.push("No match".into());
        } else if let Some((n, text)) = line.split_once(": ").or_else(|| line.split_once(':'))
            && n.len() >= 2
            && let Ok(n) = n.trim_start().parse::<usize>()
        {
            // The next one, with `g`
            if n == 0 && !all.is_empty() {
                break;
            }
            // Numbers have leading zeros in some versions of it.
            all.push(format!("{n:2}: {}", normal(text, utf)));
        }
    }
    // Some options have it print those after the last one that is set as well.
    while all.len() > 1 && all.last().is_some_and(|l| l.ends_with(": <unset>")) {
        all.pop();
    }
    all
}

/// `\x{0a}` and `\x{a}` are the same.
fn normal(text: &str, utf: bool) -> String {
    if !utf {
        return text.into();
    }
    text.replace("\\x{0", "\\x{")
}

struct Case {
    pattern: Vec<u8>,
    utf: bool,
    /// Why it does not apply
    other: Option<String>,
    is_dfa: bool,
    /// How many groups are printed at most, 15 if nothing else is said
    n_groups: usize,
    /// Without one it is about an error in the pattern.
    subject: Option<Vec<u8>>,
    expected: Vec<String>,
}

fn cases(number: &str) -> Vec<Case> {
    let path = PathBuf::from(std::env::var("PCRE2_TESTS").expect("PCRE2_TESTS is not set"));
    let input = std::fs::read(path.join(format!("testinput{number}"))).unwrap();
    // Some differ between the libraries for 8, 16 and 32 bits.
    let output = std::fs::read(path.join(format!("testoutput{number}")))
        .or_else(|_| std::fs::read(path.join(format!("testoutput{number}-8"))))
        .unwrap();
    let lines = |s: &'static [u8]| -> Vec<&'static [u8]> { s.split(|c| *c == b'\n').collect() };
    let input = lines(input.leak());
    let output = lines(output.leak());
    let mut printed = 0;
    // The lines that are printed after each line of the input
    let mut after: Vec<Vec<&[u8]>> = Vec::new();
    for (i, line) in input.iter().enumerate() {
        while output.get(printed) != Some(line) {
            printed += 1;
            assert!(printed < output.len(), "{number}: line {i}");
        }
        printed += 1;
        let next = input.get(i + 1);
        let n = output[printed..]
            .iter()
            .take_while(|l| Some(*l) != next)
            .count();
        after.push(output[printed..(printed + n).min(output.len())].to_vec());
    }

    let mut all = Vec::new();
    let mut defaults = String::new();
    let mut subject_defaults = String::new();
    let mut i = 0;
    while i < input.len() {
        let line = input[i];
        if line.is_empty() || line[0] == b'#' || line[0] == b' ' || line.starts_with(b"\\=") {
            if let Some(m) = line.strip_prefix(b"#pattern ") {
                let m = String::from_utf8_lossy(m).into_owned();
                match m.strip_prefix('-') {
                    Some(name) => defaults = defaults.replace(name.trim(), ""),
                    None => defaults = format!("{defaults},{m}"),
                }
            }
            if let Some(m) = line.strip_prefix(b"#subject") {
                let m = String::from_utf8_lossy(m).into_owned();
                match m.trim().strip_prefix('-') {
                    Some(name) => subject_defaults = subject_defaults.replace(name.trim(), ""),
                    None => subject_defaults = m,
                }
            }
            i += 1;
            continue;
        }
        // A pattern, which can have several lines
        let delimiter = line[0];
        let mut text: Vec<u8> = line[1..].to_vec();
        let mut from = 0;
        let end = loop {
            let mut found = None;
            let mut at = from;
            while at < text.len() {
                match text[at] {
                    b'\\' => at += 1,
                    c if c == delimiter => {
                        found = Some(at);
                        break;
                    }
                    _ => {}
                }
                at += 1;
            }
            if let Some(at) = found {
                break at;
            }
            from = text.len() + 1;
            text.push(b'\n');
            i += 1;
            text.extend(input[i]);
        };
        let modifiers = String::from_utf8_lossy(&text[end + 1..]).into_owned();
        let mut pattern = text[..end].to_vec();
        // A backslash there stands for one at the end of the pattern.
        let mut options = Options::default();
        let modifiers = match modifiers.strip_prefix('\\') {
            Some(rest) => {
                pattern.push(b'\\');
                rest.to_owned()
            }
            None => modifiers,
        };
        options.read(&defaults);
        options.read(&modifiers);
        let first = after[i].clone();
        if first.iter().any(|l| l.starts_with(b"**")) {
            options.other = Some("refused by pcre2test".into());
        } else if options.is_hex {
            pattern = hex(&pattern);
        }
        let pattern = options.apply(&pattern);
        let start = &pattern[..pattern.len().min(60)];
        let utf = start.windows(5).any(|w| w == b"(*UTF");
        let failure = expected(&first, utf);
        i += 1;
        if let [e] = &failure[..]
            && e.starts_with("error: ")
        {
            all.push(Case {
                pattern,
                utf,
                other: options.other,
                is_dfa: false,
                n_groups: 0,
                subject: None,
                expected: failure,
            });
            // Subjects after it are skipped.
            while i < input.len() && !input[i].trim_ascii().is_empty() {
                i += 1;
            }
            continue;
        }
        while i < input.len() && !input[i].trim_ascii().is_empty() {
            let line = input[i].trim_ascii();
            i += 1;
            if line.starts_with(b"\\= ") || line.starts_with(b"\\=Expect") || line[0] == b'#' {
                continue;
            }
            let mut own = Options::default();
            let printed = &after[i - 1];
            if printed.iter().any(|l| l.starts_with(b"**")) {
                own.other = Some("refused by pcre2test".into());
            }
            let (s, modifiers) = if options.is_literal || own.other.is_some() {
                (line.to_vec(), String::new())
            } else {
                subject(line, utf)
            };
            if printed.iter().any(|l| {
                l.ends_with(b" is not supported for DFA matching")
                    || l.ends_with(b" not supported for DFA matching")
            }) {
                own.other = Some("no DFA".into());
            }
            own.read(&subject_defaults);
            own.read(&modifiers);
            all.push(Case {
                pattern: pattern.clone(),
                utf,
                other: options.other.clone().or(own.other),
                is_dfa: own.is_dfa,
                n_groups: own.n_groups.filter(|n| *n > 0).unwrap_or(15),
                subject: Some(s),
                expected: expected(printed, utf),
            });
        }
    }
    all
}

/// Whether it does what is expected, or what it does instead
fn check(case: &Case, run: impl Fn(&[u8]) -> Result<Found, String>) -> Result<(), String> {
    let result = run(&case.pattern);
    let s = case.subject.as_deref().unwrap_or_default();
    let mut lines = match (&result, &case.subject) {
        (Err(e), _) => vec![format!("error: {e}")],
        (Ok(_), None) => vec!["no error".into()],
        (Ok(found), Some(s)) => report(found, s, case.utf),
    };
    lines.iter_mut().for_each(|l| *l = l.trim_end().to_owned());
    let expected: Vec<&str> = case.expected.iter().map(|l| l.trim_end()).collect();
    if expected.len() <= case.n_groups && lines[0].starts_with(" 0:") {
        lines.truncate(case.n_groups);
        while lines.last().is_some_and(|l| l.ends_with(": <unset>")) {
            lines.pop();
        }
    }
    let is_same = if case.is_dfa && lines[0].starts_with(" 0:") {
        // The groups are not known to that matcher, and it begins with the longest.
        expected.iter().any(|e| e.get(3..) == lines[0].get(3..))
    } else {
        lines == expected
    };
    if is_same {
        return Ok(());
    }
    Err(format!(
        "/{}/ {:?}: expected {expected:?}, found {lines:?}",
        case.pattern.escape_ascii(),
        s.escape_ascii().to_string()
    ))
}

#[test]
#[ignore = "needs $PCRE2_TESTS and $LIBPCRE2"]
fn tests_of_pcre2() {
    let lib = library();
    let mut failures = Vec::new();
    let mut wrong = Vec::new();
    for (number, expected) in FILES {
        let mut found = Counts::default();
        let mut others: BTreeMap<String, usize> = BTreeMap::new();
        let mut n_theirs = 0;
        for case in cases(number) {
            found.cases += 1;
            if let Some(other) = &case.other {
                *others.entry(other.clone()).or_default() += 1;
                continue;
            }
            found.apply += 1;
            let s = case.subject.as_deref().unwrap_or_default();
            match check(&case, |p| Theirs::new(lib, p, false).map(|p| p.find(s))) {
                Ok(()) => n_theirs += 1,
                Err(e) => failures.push(format!("{number}: libpcre2: {e}")),
            }
            match check(&case, |p| {
                Ok(ours(&Pattern::new(p, false).map_err(str::to_owned)?, s))
            }) {
                Ok(()) => found.pass += 1,
                Err(e) => failures.push(format!("{number}: ours: {e}")),
            }
        }
        println!("testinput{number}: {found:?}, libpcre2 passes {n_theirs}");
        println!("  others: {others:?}");
        if found != expected {
            wrong.push(number);
        }
    }
    println!("{}", failures.join("\n"));
    assert!(wrong.is_empty(), "other numbers than here: {wrong:?}");
}
