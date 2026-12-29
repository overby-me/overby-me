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
    assert_eq!(find(&nested(250)), Ok(Some(0..0)));
    assert_eq!(
        find(&nested(251)).unwrap_err(),
        "parentheses are too deeply nested"
    );
}
