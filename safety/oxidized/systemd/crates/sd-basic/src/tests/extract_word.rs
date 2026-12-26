use super::*;
use ExtractFlags as F;

type Extract = fn(&mut Option<&str>, Option<&str>, F) -> Result<Option<String>>;

/// Takes off as many words as given and compares them and what is left then.
fn words_are(
    extract: Extract,
    input: &str,
    separators: Option<&str>,
    flags: F,
    words: &[&str],
    rest: &str,
) {
    let mut p = Some(input);
    for word in words {
        let got = extract(&mut p, separators, flags);
        assert_eq!(
            got,
            Ok(Some((*word).into())),
            "{input:?} {separators:?} {flags:?}"
        );
    }
    assert_eq!(p.unwrap_or(""), rest, "{input:?} {separators:?} {flags:?}");
    if rest.is_empty() {
        assert_eq!(extract(&mut p, separators, flags), Ok(None));
        assert_eq!(p, None);
    }
}

/// The cursor stops where something is missing or not known.
fn is_invalid(extract: Extract, input: &str, separators: Option<&str>, flags: F, rest: &str) {
    let mut p = Some(input);
    assert_eq!(
        extract(&mut p, separators, flags),
        Err(Errno::EINVAL),
        "{input:?} {flags:?}"
    );
    assert_eq!(p, Some(rest), "{input:?} {flags:?}");
}

#[test]
fn extract_first_word_vectors() {
    let check = |input: &str, separators, flags, words: &[&str], rest: &str| {
        words_are(extract_first_word, input, separators, flags, words, rest);
    };
    let fails = |input: &str, separators, flags, rest: &str| {
        is_invalid(extract_first_word, input, separators, flags, rest);
    };
    check("foobar waldo", None, F::empty(), &["foobar"], "waldo");
    check("waldo", None, F::empty(), &["waldo"], "");
    check(
        "\"foobar\" 'waldo'",
        None,
        F::empty(),
        &["\"foobar\""],
        "'waldo'",
    );
    check("'waldo'", None, F::empty(), &["'waldo'"], "");
    check(
        "\"foobar\" 'waldo'",
        None,
        F::UNQUOTE,
        &["foobar"],
        "'waldo'",
    );
    check("'waldo'", None, F::UNQUOTE, &["waldo"], "");
    check("\"", None, F::empty(), &["\""], "");
    fails("\"", None, F::UNQUOTE, "");
    check("'", None, F::empty(), &["'"], "");
    fails("'", None, F::UNQUOTE, "");
    check("'fooo", None, F::empty(), &["'fooo"], "");
    check(
        "KEY=val \"KEY2=val with space\" \"KEY3=val with \\\"quotation\\\"\"",
        None,
        F::UNQUOTE,
        &[
            "KEY=val",
            "KEY2=val with space",
            "KEY3=val with \"quotation\"",
        ],
        "",
    );
    check(
        "KEY=val \"KEY2=val space\" \"KEY3=val with \\\"quotation\\\"\"",
        None,
        F::RETAIN_ESCAPE,
        &["KEY=val", "\"KEY2=val", "space\""],
        "\"KEY3=val with \\\"quotation\\\"\"",
    );
    fails("'fooo", None, F::UNQUOTE, "");
    check("'fooo", None, F::UNQUOTE | F::RELAX, &["fooo"], "");
    check("\"fooo", None, F::UNQUOTE | F::RELAX, &["fooo"], "");
    check("yay'foo'bar", None, F::empty(), &["yay'foo'bar"], "");
    check("yay'foo'bar", None, F::UNQUOTE, &["yayfoobar"], "");
    check("   foobar   ", None, F::empty(), &["foobar"], "");
    check(" foo\\ba\\x6ar ", None, F::CUNESCAPE, &["foo\x08ajr"], "");
    check(" foo\\ba\\x6ar ", None, F::empty(), &["foobax6ar"], "");
    check(
        "    f\\u00f6o \"pi\\U0001F4A9le\"   ",
        None,
        F::CUNESCAPE,
        &["föo"],
        "\"pi\\U0001F4A9le\"   ",
    );
    check(
        "\"pi\\U0001F4A9le\"   ",
        None,
        F::UNQUOTE | F::CUNESCAPE,
        &["pi💩le"],
        "",
    );
    check("fooo\\", None, F::RELAX, &["fooo"], "");
    check("fooo\\", None, F::UNESCAPE_RELAX, &["fooo\\"], "");
    check(
        "fooo\\",
        None,
        F::UNESCAPE_RELAX | F::RELAX,
        &["fooo\\"],
        "",
    );
    check(
        "fooo\\",
        None,
        F::CUNESCAPE | F::UNESCAPE_RELAX,
        &["fooo\\"],
        "",
    );
    fails("\"foo\\", None, F::empty(), "");
    check("\"foo\\", None, F::UNQUOTE | F::RELAX, &["foo"], "");
    check("foo::bar", Some(":"), F::empty(), &["foo"], "bar");
    check("bar", Some(":"), F::empty(), &["bar"], "");
    check(
        "foo\\:bar::waldo",
        Some(":"),
        F::empty(),
        &["foo:bar"],
        "waldo",
    );
    check("waldo", Some(":"), F::empty(), &["waldo"], "");
    fails("\"foo\\", None, F::UNQUOTE | F::UNESCAPE_RELAX, "");
    check(
        "\"foo\\",
        None,
        F::UNQUOTE | F::UNESCAPE_RELAX | F::RELAX,
        &["foo\\"],
        "",
    );
    check(
        "\"foo\\",
        None,
        F::UNQUOTE | F::CUNESCAPE | F::UNESCAPE_RELAX | F::RELAX,
        &["foo\\"],
        "",
    );
    check("fooo\\ bar quux", None, F::RELAX, &["fooo bar"], "quux");
    check(
        "fooo\\ bar quux",
        None,
        F::UNESCAPE_RELAX,
        &["fooo\\ bar"],
        "quux",
    );
    check(
        "fooo\\ bar quux",
        None,
        F::UNESCAPE_RELAX | F::RELAX,
        &["fooo\\ bar"],
        "quux",
    );
    fails("fooo\\ bar quux", None, F::CUNESCAPE, " bar quux");
    check(
        "fooo\\ bar quux",
        None,
        F::CUNESCAPE | F::UNESCAPE_RELAX,
        &["fooo\\ bar"],
        "quux",
    );
    fails("\\w+@\\K[\\d.]+", None, F::CUNESCAPE, "w+@\\K[\\d.]+");
    check(
        "\\w+@\\K[\\d.]+",
        None,
        F::CUNESCAPE | F::UNESCAPE_RELAX,
        &["\\w+@\\K[\\d.]+"],
        "",
    );
    check(
        "\\w+\\b",
        None,
        F::CUNESCAPE | F::UNESCAPE_RELAX,
        &["\\w+\x08"],
        "",
    );
    check("-N ''", None, F::UNQUOTE, &["-N"], "''");
    check("''", None, F::UNQUOTE, &[""], "");
    check(
        ":foo\\:bar::waldo:",
        Some(":"),
        F::DONT_COALESCE_SEPARATORS,
        &["", "foo:bar", "", "waldo", ""],
        "",
    );
    check("foo\\xbar", None, F::empty(), &["fooxbar"], "");
    check("foo\\xbar", None, F::RETAIN_ESCAPE, &["foo\\xbar"], "");
    check("\\:", Some(":"), F::UNESCAPE_SEPARATORS, &[":"], "");
    check("a\\:b", Some(":"), F::UNESCAPE_SEPARATORS, &["a:b"], "");
    check(
        "a\\ b:c",
        Some(" \t\n\r:"),
        F::UNESCAPE_SEPARATORS,
        &["a b", "c"],
        "",
    );
    fails("a\\ b:c\\x", Some(":"), F::UNESCAPE_SEPARATORS, " b:c\\x");
    check(
        "a\\\\ b:c\\\\x",
        Some(":"),
        F::UNESCAPE_SEPARATORS,
        &["a\\ b", "c\\x"],
        "",
    );
    check(
        "\\:",
        Some(":"),
        F::CUNESCAPE | F::UNESCAPE_SEPARATORS,
        &[":"],
        "",
    );
    check(
        "a\\:b",
        Some(":"),
        F::CUNESCAPE | F::UNESCAPE_SEPARATORS,
        &["a:b"],
        "",
    );
    check(
        "a\\ b:c",
        Some(" \t\n\r:"),
        F::CUNESCAPE | F::UNESCAPE_SEPARATORS,
        &["a b", "c"],
        "",
    );
    fails(
        "a\\ b:c\\x",
        Some(":"),
        F::CUNESCAPE | F::UNESCAPE_SEPARATORS,
        " b:c\\x",
    );
    check(
        "a\\\\ b:c\\\\x",
        Some(":"),
        F::CUNESCAPE | F::UNESCAPE_SEPARATORS,
        &["a\\ b", "c\\x"],
        "",
    );
    fails("\\:", Some(":"), F::CUNESCAPE, ":");
    fails("a\\:b", Some(":"), F::CUNESCAPE, ":b");
    check(":b", Some(":"), F::CUNESCAPE, &["b"], "");
    fails("a\\ b:c", Some(" \t\n\r:"), F::CUNESCAPE, " b:c");
    check(" b:c", Some(" \t\n\r:"), F::CUNESCAPE, &["b", "c"], "");
    check(
        "foobar=\"waldo\"maldo, baldo",
        Some("=\", "),
        F::empty(),
        &["foobar", "waldo", "maldo", "baldo"],
        "",
    );
    check(
        "mode=\"1777\",size=\"10%\",nr_inodes=\"400\"k,uid=\"496,,107\"520,gi\"\"'d=49610,'\"\"7520,context=\"system_u:object_r:svirt_sandbox_file_t:s0:c0,c1\"",
        Some(","),
        F::KEEP_QUOTE,
        &[
            "mode=\"1777\"",
            "size=\"10%\"",
            "nr_inodes=\"400\"k",
            "uid=\"496,,107\"520",
            "gi\"\"'d=49610,'\"\"7520",
            "context=\"system_u:object_r:svirt_sandbox_file_t:s0:c0,c1\"",
        ],
        "",
    );
    check(
        "mode=\"1777\",size=\"10%\",nr_inodes=\"400\"k,uid=\"496,,107\"520,gi\"\"'d=49610,'\"\"7520,context=\"system_u:object_r:svirt_sandbox_file_t:s0:c0,c1\"",
        Some(","),
        F::UNQUOTE,
        &[
            "mode=1777",
            "size=10%",
            "nr_inodes=400k",
            "uid=496,,107520",
            "gid=49610,7520",
            "context=system_u:object_r:svirt_sandbox_file_t:s0:c0,c1",
        ],
        "",
    );
    check("a:b", Some(":"), F::RETAIN_SEPARATORS, &["a"], ":b");
    check(":b", Some(":"), F::RETAIN_SEPARATORS, &["b"], "");
    check("a>:b", Some(">:"), F::RETAIN_SEPARATORS, &["a"], ">:b");
    check(">:b", Some(">:"), F::RETAIN_SEPARATORS, &["b"], "");
    check(
        "a>:b",
        Some(">:"),
        F::RETAIN_SEPARATORS | F::DONT_COALESCE_SEPARATORS,
        &["a"],
        ">:b",
    );
    check(
        ">:b",
        Some(">:"),
        F::RETAIN_SEPARATORS | F::DONT_COALESCE_SEPARATORS,
        &[""],
        ">:b",
    );
    check(
        "a\\:b",
        Some(":"),
        F::RETAIN_SEPARATORS | F::RETAIN_ESCAPE,
        &["a\\"],
        ":b",
    );
    check("a\\:b", Some(":"), F::RETAIN_SEPARATORS, &["a:b"], "");
    check(
        "a\\:b",
        Some(":"),
        F::RETAIN_SEPARATORS | F::UNESCAPE_SEPARATORS,
        &["a:b"],
        "",
    );
    check(
        "a\\:a:b",
        Some(":"),
        F::RETAIN_SEPARATORS | F::UNESCAPE_SEPARATORS,
        &["a:a"],
        ":b",
    );
    check(
        "zażółcić 👊🔪💐 가너도루",
        None,
        F::empty(),
        &["zażółcić"],
        "👊🔪💐 가너도루",
    );
    check(
        "👊🔪💐 가너도루",
        None,
        F::empty(),
        &["👊🔪💐", "가너도루"],
        "",
    );
    check(
        "test1@foo\\x2dbar\\x2dbaz.service test2@aaa\\x2dbbb\\x2dccc.service test3@escaped-path-like-data.service test4@/pure/path/like/data.service",
        None,
        F::UNQUOTE,
        &[
            "test1@foox2dbarx2dbaz.service",
            "test2@aaax2dbbbx2dccc.service",
            "test3@escaped-path-like-data.service",
            "test4@/pure/path/like/data.service",
        ],
        "",
    );
    check(
        "test1@foo\\x2dbar\\x2dbaz.service test2@aaa\\x2dbbb\\x2dccc.service test3@escaped-path-like-data.service test4@/pure/path/like/data.service",
        None,
        F::UNQUOTE | F::RETAIN_ESCAPE,
        &[
            "test1@foo\\x2dbar\\x2dbaz.service",
            "test2@aaa\\x2dbbb\\x2dccc.service",
            "test3@escaped-path-like-data.service",
            "test4@/pure/path/like/data.service",
        ],
        "",
    );
    check(
        "test1@foo\\x2dbar\\x2dbaz.service test2@aaa\\x2dbbb\\x2dccc.service test3@escaped-path-like-data.service test4@/pure/path/like/data.service",
        None,
        F::UNQUOTE | F::CUNESCAPE,
        &[
            "test1@foo-bar-baz.service",
            "test2@aaa-bbb-ccc.service",
            "test3@escaped-path-like-data.service",
            "test4@/pure/path/like/data.service",
        ],
        "",
    );
}

#[test]
fn extract_first_word_and_warn_vectors() {
    fn extract(p: &mut Option<&str>, separators: Option<&str>, flags: F) -> Result<Option<String>> {
        let rvalue = p.unwrap_or("");
        extract_first_word_and_warn(p, separators, flags, rvalue, &mut |_| {})
    }
    let check = |input: &str, flags, words: &[&str], rest: &str| {
        words_are(extract, input, None, flags, words, rest)
    };
    let fails = |input: &str, flags, rest: &str| is_invalid(extract, input, None, flags, rest);
    check("foobar waldo", F::empty(), &["foobar"], "waldo");
    check("waldo", F::empty(), &["waldo"], "");
    check("\"foobar\" 'waldo'", F::UNQUOTE, &["foobar"], "'waldo'");
    check("'waldo'", F::UNQUOTE, &["waldo"], "");
    fails("\"", F::UNQUOTE, "");
    fails("'", F::UNQUOTE, "");
    fails("'fooo", F::UNQUOTE, "");
    check("'fooo", F::UNQUOTE | F::RELAX, &["fooo"], "");
    check(" foo\\ba\\x6ar ", F::CUNESCAPE, &["foo\x08ajr"], "");
    check(" foo\\ba\\x6ar ", F::empty(), &["foobax6ar"], "");
    check(
        "    f\\u00f6o \"pi\\U0001F4A9le\"   ",
        F::CUNESCAPE,
        &["föo"],
        "\"pi\\U0001F4A9le\"   ",
    );
    check(
        "\"pi\\U0001F4A9le\"   ",
        F::UNQUOTE | F::CUNESCAPE,
        &["pi💩le"],
        "",
    );
    check("fooo\\", F::RELAX, &["fooo"], "");
    check("fooo\\", F::empty(), &["fooo\\"], "");
    check("fooo\\", F::CUNESCAPE, &["fooo\\"], "");
    fails("\"foo\\", F::UNQUOTE, "");
    check("\"foo\\", F::UNQUOTE | F::RELAX, &["foo"], "");
    fails("\"foo\\", F::UNQUOTE | F::CUNESCAPE, "");
    check(
        "\"foo\\",
        F::UNQUOTE | F::CUNESCAPE | F::RELAX,
        &["foo"],
        "",
    );
    check("fooo\\ bar quux", F::RELAX, &["fooo bar"], "quux");
    check("fooo\\ bar quux", F::empty(), &["fooo bar"], "quux");
    check("fooo\\ bar quux", F::CUNESCAPE, &["fooo\\ bar"], "quux");
    check("\\w+@\\K[\\d.]+", F::CUNESCAPE, &["\\w+@\\K[\\d.]+"], "");
    check("\\w+\\b", F::CUNESCAPE, &["\\w+\x08"], "");
}

#[test]
fn warnings_say_what_was_wrong() {
    let warnings = |input: &str, flags| {
        let mut l = Vec::new();
        let _ = extract_first_word_and_warn(&mut Some(input), None, flags, input, &mut |w| {
            l.push((w.level, w.message))
        });
        l
    };
    assert!(warnings("foo \\q", F::CUNESCAPE).is_empty());
    assert_eq!(
        warnings("foo\\q bar", F::CUNESCAPE),
        [(
            libc::LOG_WARNING,
            "Ignoring unknown escape sequences: \"foo\\q\"".into()
        )]
    );
    assert_eq!(
        warnings("'foo", F::UNQUOTE),
        [(
            libc::LOG_ERR,
            "Unbalanced quoting, ignoring: \"'foo\"".into()
        )]
    );
}

#[test]
fn a_word_that_is_not_utf8_is_refused() {
    assert_eq!(
        extract_first_word(&mut Some("\\xff"), None, F::CUNESCAPE),
        Err(Errno::EILSEQ)
    );
    assert_eq!(
        extract_first_word_bytes(&mut Some("\\xff"), None, F::CUNESCAPE),
        Ok(Some(vec![0xff]))
    );
}

#[test]
fn extract_many_words_vectors() {
    let check = |input: &str, separators, flags, words: [Option<&str>; 3], rest: Option<&str>| {
        let mut p = Some(input);
        let got = extract_many_words::<3>(&mut p, separators, flags);
        assert_eq!(got, Ok(words.map(|w| w.map(String::from))), "{input:?}");
        assert_eq!(p, rest, "{input:?}");
    };
    let sep = Some(": \t\n\r");
    let none = F::empty();
    check(
        "foobar waldi piep",
        None,
        none,
        [Some("foobar"), Some("waldi"), Some("piep")],
        None,
    );
    check(
        "foobar:waldi:piep ba1:ba2",
        sep,
        none,
        [Some("foobar"), Some("waldi"), Some("piep")],
        Some("ba1:ba2"),
    );
    check("ba1:ba2", sep, none, [Some("ba1"), Some("ba2"), None], None);
    check(
        "'foobar' wa\"ld\"i   ",
        None,
        none,
        [Some("'foobar'"), Some("wa\"ld\"i"), None],
        None,
    );
    check(
        "'foobar' wa\"ld\"i   ",
        None,
        F::UNQUOTE,
        [Some("foobar"), Some("waldi"), None],
        None,
    );
    check("", None, none, [None; 3], None);
    check("  ", None, none, [None; 3], None);
    check(
        "gęślą:👊🔪💐 가너도루",
        sep,
        none,
        [Some("gęślą"), Some("👊🔪💐"), Some("가너도루")],
        None,
    );

    let mut p = Some("foobar waldi");
    assert_eq!(extract_many_words::<0>(&mut p, None, none), Ok([]));
    assert_eq!(
        extract_many_words(&mut p, None, none),
        Ok([Some("foobar".into())])
    );
    assert_eq!(p, Some("waldi"));
    p = Some("     foobar    ");
    assert_eq!(
        extract_many_words(&mut p, None, none),
        Ok([Some("foobar".into())])
    );
    assert_eq!(p, None);
}
