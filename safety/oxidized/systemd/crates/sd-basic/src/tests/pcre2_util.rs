use super::*;

fn find(pattern: &str, subject: &str) -> Option<Range<usize>> {
    Pattern::new(pattern.as_bytes(), false)
        .unwrap()
        .find(subject.as_bytes())
        .unwrap()
}

#[test]
fn case_follows_the_pattern_unless_asked_for() {
    use PatternCompileCase::*;
    for (pattern, case, matches) in [
        ("foo", Auto, true),
        ("Foo", Auto, false),
        ("foo", Sensitive, false),
        ("foo", Insensitive, true),
        ("FoO", Insensitive, true),
    ] {
        let p = pattern_compile_and_log(pattern, case).unwrap();
        assert_eq!(
            pattern_matches_and_log(&p, b"a FOO").unwrap().is_some(),
            matches,
            "{pattern} {case:?}"
        );
    }
    assert_eq!(
        pattern_compile_and_log("(", Auto).unwrap_err(),
        Errno::EINVAL
    );
}

#[test]
fn finds_the_leftmost_match() {
    assert_eq!(find("b+", "aabbbab"), Some(2..5));
    assert_eq!(find("b+?", "aabbbab"), Some(2..3));
    assert_eq!(find("a|ab", "xab"), Some(1..2));
    assert_eq!(find(".*b", "xaby\nbb"), Some(0..3));
    assert_eq!(find("", "xy"), Some(0..0));
    assert_eq!(find("$", "xy\n"), Some(2..2));
    assert_eq!(find("\\z", "xy\n"), Some(3..3));
    assert_eq!(find("^b", "a\nb"), None);
    assert_eq!(find("(?m)^b$", "a\nb\nc"), Some(2..3));
    assert_eq!(find("foo\\Kbar", "xfoobar"), Some(4..7));
    assert_eq!(find("[[:upper:]]", "abC"), Some(2..3));
    assert_eq!(find("[^]a-c]+", "]abcxyz"), Some(4..7));
    assert_eq!(find("a{2,3}", "aaaa"), Some(0..3));
    assert_eq!(find("a{,2}b", "aaab"), Some(1..4));
    assert_eq!(find("a{x}", "a{x}"), Some(0..4));
    assert_eq!(find("\\Qa.b\\E+", "a.bb"), Some(0..4));
    assert_eq!(find("(?x) a b # c\n c", "abc"), Some(0..3));
}

#[test]
fn groups_and_assertions() {
    assert_eq!(find("(\\w+) \\1", "a foo foo"), Some(2..9));
    assert_eq!(find("(?<x>a)(?i)\\k<x>", "aA"), Some(0..2));
    assert_eq!(find("(?>a+)ab", "aaab"), None);
    assert_eq!(find("a++b", "aaab"), Some(0..4));
    assert_eq!(find("foo(?!bar)", "foobar foobaz"), Some(7..10));
    assert_eq!(find("(?<=\\d{2}|x)a", "1a22a"), Some(4..5));
    assert_eq!(find("(?<!x)a", "xaya"), Some(3..4));
    assert_eq!(find("(a*)*b", "aab"), Some(0..3));
    assert_eq!(find("(a|b)*c|(a|ab)*c", "xabc"), Some(1..4));
    assert_eq!(find("(\\()?x(?(1)\\)|!)", "x) (x) x!"), Some(3..6));
    assert_eq!(find("(?i:A)b", "ab aB"), Some(0..2));
    assert_eq!(find("(?|(a)|(b))\\1", "abb"), Some(1..3));
}

#[test]
fn errors_have_the_words_of_pcre2() {
    for (pattern, error) in [
        ("(a", "missing closing parenthesis"),
        ("a)", "unmatched closing parenthesis"),
        ("[a", "missing terminating ] for character class"),
        ("*a", "quantifier does not follow a repeatable item"),
        ("a{2,1}", "numbers out of order in {} quantifier"),
        ("[z-a]", "range out of order in character class"),
        ("\\", "\\ at end of pattern"),
        ("(?<=a*)b", "length of lookbehind assertion is not limited"),
        ("(a)\\2", "reference to non-existent subpattern"),
        (
            "(?<=(?(?<!a+)))",
            "length of lookbehind assertion is not limited",
        ),
        ("(?(?=a)||(?(1)))", "reference to non-existent subpattern"),
        ("[[:foo:]]", "unknown POSIX class name"),
    ] {
        assert_eq!(
            Pattern::new(pattern.as_bytes(), false).unwrap_err(),
            error,
            "{pattern}"
        );
    }
}

#[test]
fn gives_up_instead_of_taking_forever() {
    let p = Pattern::new(b"(a|aa)+$", false).unwrap();
    let mut s = vec![b'a'; 60];
    s.push(b'b');
    assert_eq!(p.find(&s), Err("match limit exceeded"));
}

#[test]
fn calls_and_recursion() {
    assert_eq!(find(r"\((?:[^()]++|(?R))*\)", "a (b (c) d"), Some(5..8));
    assert_eq!(find(r"^(.|(.)(?1)\2)$", "abcba"), Some(0..5));
    let ip = r"(?(DEFINE)(?<n>25[0-5]|2[0-4]\d|1?\d?\d))\b(?&n)(?:\.(?&n)){3}\b";
    assert_eq!(find(ip, "from 10.0.256.1 to 192.168.1.255"), Some(19..32));
    // The contents of the group are lost, unless they are asked for.
    assert_eq!(find(r"(a|b)(?1)\1", "aba"), Some(0..3));
    assert_eq!(find(r"(a|b)(?:(?1)c)\1", "abcb"), None);
    assert_eq!(find(r"(x(a|b))(?1(2))\2", "xaxbb"), Some(0..5));
}

#[test]
fn verbs() {
    assert_eq!(find("a+b?(*COMMIT)c|b", "aabd"), None);
    assert_eq!(find("a+b?(*PRUNE)c|bd", "aabd"), Some(2..4));
    assert_eq!(find("aaab?(*SKIP)c|a", "aaaba"), Some(4..5));
    assert_eq!(find("a(*MARK:x)aa(*SKIP:x)c|a.", "aaab"), Some(1..3));
    assert_eq!(find("(?:a(*THEN)x|ab)", "ab"), Some(0..2));
    assert_eq!(find("a(?:b(*ACCEPT)c|d)e", "ab"), Some(0..2));
    assert_eq!(find("user(*SKIP)(*F)|ser", "user ser"), Some(5..8));
}

#[test]
fn characters_instead_of_bytes() {
    assert_eq!(find(".", "é"), Some(0..1));
    assert_eq!(find("(*UTF).", "é"), Some(0..2));
    assert_eq!(find("(*UTF8)^.{3}$", "日本語"), Some(0..9));
    assert_eq!(find("(*UTF)[^a]*?ü", "aéüü"), Some(1..5));
    assert_eq!(find("(*UTF)(?<=é.)x", "aéüx"), Some(5..6));
    assert_eq!(find(r"(*UTF)\x{1f600}+", "a😀😀"), Some(1..9));
    assert_eq!(find(r"(*UTF)\N{U+e9}", "é"), Some(0..2));
    assert_eq!(find("(*UTF)(?<größe>x)\\k<größe>", "axx"), Some(1..3));
    // Neither do starting points lie within a character.
    assert_eq!(
        find("(*UTF)(*ANY).*(?<=..)", "я\u{2028}\u{378}ı"),
        Some(5..9)
    );
    assert_eq!(find(r"(*UTF)\w", "é"), None);
    assert_eq!(find(r"(*UTF)(*UCP)\w", "é"), Some(0..2));
    assert_eq!(find(r"(*UCP)(*UTF)\d+\b", "a٣٤ "), Some(1..5));
    assert_eq!(find(r"(*UTF)\R\h", "a\u{2028}\u{3000}"), Some(1..7));
}

#[test]
fn case_of_all_letters() {
    assert_eq!(find("(?i)é", "É"), None);
    assert_eq!(find("(*UTF)(?i)é", "É"), Some(0..2));
    assert_eq!(find("(*UTF)(?i)σ+", "aΣσς"), Some(1..7));
    assert_eq!(find("(*UTF)(?i)k", "\u{212a}"), Some(0..3));
    assert_eq!(find("(*UTF)(?ir)k", "\u{212a}"), None);
    assert_eq!(
        find("(*UTF)(*CASELESS_RESTRICT)(?i)[^k]", "k\u{212a}"),
        Some(1..4)
    );
    assert_eq!(
        find("(*UTF)(*TURKISH_CASING)(?i)i", "Iı\u{130}"),
        Some(3..5)
    );
    assert_eq!(find("(*UTF)(?i)[à-ý]", "É"), Some(0..2));
    // The two have different lengths.
    assert_eq!(find(r"(*UTF)(?i)(.)\1", "\u{23a}\u{2c65}"), Some(0..5));
}

#[test]
fn properties_graphemes_and_scripts() {
    assert_eq!(find(r"(*UTF)\p{Greek}+", "aβγ"), Some(1..5));
    assert_eq!(find(r"(*UTF)\P{Script=Latin}", "aβ"), Some(1..3));
    assert_eq!(find(r"(*UTF)\p{Emoji_Presentation}", "1😀"), Some(1..5));
    assert_eq!(find(r"(*UTF)\p{bidi_class:AL}", "aع"), Some(1..3));
    assert_eq!(find(r"(*UTF)[\p{Lu}\p{^L}]", "aé1"), Some(3..4));
    assert_eq!(find(r"(*UTF)(?[ \p{L} - [a-z] ])", "aé"), Some(1..3));
    // A letter with an accent, a syllable, two flags, and a family
    assert_eq!(find(r"(*UTF)^\X$", "e\u{301}"), Some(0..3));
    assert_eq!(find(r"(*UTF)^\X$", "\u{1112}\u{1161}\u{11ab}"), Some(0..9));
    assert_eq!(find(r"(*UTF)^\X{2}$", "🇩🇪🇩🇰"), Some(0..16));
    assert_eq!(find(r"(*UTF)^\X$", "👩\u{200d}👧"), Some(0..11));
    assert_eq!(find(r"(*UTF)(*sr:\w+)\b", "ab"), Some(0..2));
    let run = |s| find(r"(*UTF)(*UCP)^(*sr:\w+)$", s).is_some();
    assert!(run("paypal") && run("漢かナ") && run("한漢") && run("ab12"));
    assert!(!run("pаypal") && !run("한か") && !run("1٣"));
}

#[test]
fn what_is_not_utf8() {
    for (subject, e) in [
        (
            &b"a\x80"[..],
            "UTF-8 error: isolated byte with 0x80 bit set",
        ),
        (b"\xc3", "UTF-8 error: 1 byte missing at end"),
        (b"\xe2(\xa1", "UTF-8 error: byte 2 top bits not 0x80"),
        (
            b"\xed\xa0\x80",
            "UTF-8 error: code points 0xd800-0xdfff are not defined",
        ),
        (b"\xc1\x81", "UTF-8 error: overlong 2-byte sequence"),
        (
            b"\xf4\x90\x80\x80",
            "UTF-8 error: code points greater than 0x10ffff are not defined",
        ),
        (b"\xff", "UTF-8 error: illegal byte (0xfe or 0xff)"),
    ] {
        assert_eq!(
            Pattern::new(b"(*UTF)x", false).unwrap().find(subject),
            Err(e)
        );
        assert_eq!(Pattern::new(b"x", false).unwrap().find(subject), Ok(None));
    }
    let error = |p: &str| Pattern::new(p.as_bytes(), false).unwrap_err();
    assert_eq!(
        error(r"(*UTF)\x{d800}"),
        "disallowed Unicode code point (>= 0xd800 && <= 0xdfff)"
    );
    assert_eq!(
        error(r"(*UTF)(?<=\C)"),
        "\\C is not allowed in a lookbehind assertion in UTF-8 mode"
    );
    assert_eq!(
        error("(*UCP)(*TURKISH_CASING)i"),
        "PCRE2_EXTRA_TURKISH_CASING requires UTF in 8-bit mode"
    );
}

/// PCRE2 tries what is in front of an assertion again after a `(*THEN)` behind it.
#[test]
fn verbs_after_assertions() {
    assert_eq!(find("^.*(*THEN)b", "abcab"), None);
    assert_eq!(find("^.*(?=)(*THEN)b", "abcab"), Some(0..5));
    assert_eq!(find("^.*?(?(?=a)a(*THEN)b|c)", "ac"), None);
    assert_eq!(find("(?<!(?:a|(*SKIP)))", "abcab"), Some(2..2));
    assert_eq!(find("(?<!a|(*SKIP))", "abcab"), None);
}

/// What a line of `pcre2.txt` stands for
fn unescape(s: &str) -> Vec<u8> {
    let mut all = Vec::new();
    let mut rest = s.bytes();
    while let Some(c) = rest.next() {
        all.push(match c {
            b'\\' => match rest.next().unwrap() {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'x' => {
                    let digits = [rest.next().unwrap(), rest.next().unwrap()];
                    u8::from_str_radix(std::str::from_utf8(&digits).unwrap(), 16).unwrap()
                }
                c => c,
            },
            c => c,
        });
    }
    all
}

#[test]
fn examples_of_pcre2() {
    let mut pattern = Ok(None);
    let (mut n_patterns, mut n_subjects) = (0, 0);
    let examples = include_str!("pcre2.txt").lines();
    for line in examples.filter(|l| !l.starts_with('#')) {
        if let Some(p) = line.strip_prefix('/') {
            let p = p.strip_suffix('/').unwrap();
            pattern = Pattern::new(&unescape(p), false).map(|compiled| Some((p, compiled)));
            n_patterns += 1;
            continue;
        }
        if let Some(e) = line.strip_prefix('!')
            && !e.starts_with('\'')
        {
            assert_eq!(pattern.as_ref().err(), Some(&e), "error {n_patterns}");
            continue;
        }
        let (p, compiled) = pattern.as_ref().unwrap().as_ref().unwrap();
        let (expected, subject) = if let Some(subject) = line.strip_prefix("- ") {
            (Ok(None), subject)
        } else if let Some(line) = line.strip_prefix('!') {
            let (subject, e) = line.rsplit_once("' ").unwrap();
            (Err(e), subject)
        } else {
            let [from, to, subject] = line.splitn(3, ' ').collect::<Vec<_>>()[..] else {
                panic!("{line}");
            };
            let range = from.parse().unwrap()..to.parse().unwrap();
            (Ok(Some(range)), subject)
        };
        assert_eq!(
            compiled.find(&unescape(subject.trim_matches('\''))),
            expected,
            "/{p}/ and {subject}"
        );
        n_subjects += 1;
    }
    assert_eq!((n_patterns, n_subjects), (3043, 3376));
}

#[test]
fn a_pattern_cannot_take_all_memory() {
    let find = |p: &str| Pattern::new(p.as_bytes(), false).and_then(|p| p.find(&[b'a'; 40_000]));
    assert_eq!(
        find("((ab){1000}){1000}").unwrap_err(),
        "regular expression is too large"
    );
    assert_eq!(find("(a(?1)?b?)+[^a]").unwrap_err(), "heap limit exceeded");
    assert_eq!(
        find("(*LIMIT_MATCH=10)a+[^a]").unwrap_err(),
        "match limit exceeded"
    );
    let nested = |n| format!("{}{}", "(".repeat(n), ")".repeat(n));
    // Each of these has more than a thousand ranges.
    let many: String = (0x4000..0x4800)
        .map(|c| format!("[\\p{{Lu}}\\x{{{c:x}}}]"))
        .collect();
    assert_eq!(
        find(&format!("(*UTF){many}")).unwrap_err(),
        "regular expression is too large"
    );
    assert_eq!(find(&nested(250)), Ok(Some(0..0)));
    assert_eq!(
        find(&nested(251)).unwrap_err(),
        "parentheses are too deeply nested"
    );
}

/// The limits are about steps back, and these did not take many: only what is between them took forever.
#[test]
fn what_is_not_a_step_back_counts_as_well() {
    let find = |pattern: &str, text: &[u8]| {
        let started = std::time::Instant::now();
        let result = Pattern::new(pattern.as_bytes(), false).unwrap().find(text);
        let time = started.elapsed();
        assert!(time.as_secs() < 60, "{pattern}: {time:?}");
        result
    };
    // Groups that nothing comes of, each repeated on its own
    let empty = "(?:(?:(?:){65535}){65535}){65535}";
    assert_eq!(find(empty, b""), Ok(Some(0..0)));
    assert_eq!(find(&empty.replace('{', "{0,"), b""), Ok(Some(0..0)));

    let limit = "(*LIMIT_MATCH=100000)";
    let too_much = Err("match limit exceeded");
    // Many instructions that all match
    let long = format!(r"{limit}\C*?(?:\B){{20000}}[yz]");
    assert_eq!(find(&long, &[b'a'; 1000]), too_much);
    // What was captured is looked at again at the end of each of the groups.
    let atomic = format!(
        "{limit}{}(?:(a)|b)*{}[yz]",
        "(?>".repeat(200),
        ")".repeat(200)
    );
    assert_eq!(find(&atomic, &[b'a'; 1000]), too_much);
    // For each of these flags all that come before it were counted.
    let flags = "\u{1f1e6}".repeat(1000);
    assert_eq!(find(r"(*UTF)\X*[yz]", flags.as_bytes()), Ok(None));
}
