use super::*;
use crate::utf8::utf8_console_width;
use Ordering::{Equal, Greater, Less};

#[test]
fn ellipsize_keeps_ansi_sequences_whole() {
    assert_eq!(ellipsize("X\x1b[m", 1, 50).as_deref(), Some("X\x1b[m"));
    assert_eq!(ellipsize(" \x1b[A", 1, 0).as_deref(), Some(" \x1b[A"));
    assert_eq!(ellipsize("\x1b[m", 1, 50).as_deref(), Some("\x1b[m"));
}

#[test]
fn ellipsize_counts_a_tab_as_eight_columns() {
    for x in [
        "\t",
        "a\tb",
        "ab\tcd",
        "\t\t\t",
        "a\tb\tc\td\te",
        "a\t你\tb",
    ] {
        for width in 1..=24 {
            for percent in [0, 30, 50, 90, 100] {
                let e = ellipsize(x, width, percent).unwrap();
                assert!(
                    utf8_console_width(&e).unwrap() <= width,
                    "{x:?} {width} {percent}: {e:?}"
                );
                if utf8_console_width(x).unwrap() <= width {
                    assert_eq!(e, x);
                }
            }
        }
    }
    assert_eq!(ellipsize("a\tb", 10, 50).as_deref(), Some("a\tb"));
    assert_eq!(ellipsize("a\tb", 9, 50).as_deref(), Some("a…b"));
}
#[test]
fn ellipsize_fills_the_width() {
    for s in [
        "_XXXXXXXXXXX_",
        "_aąęółśćńżźć_",
        "გამარჯობა",
        "你好世界",
        "你გą世óoó界",
    ] {
        let has_wide_chars = s.starts_with('你');
        for l in (0..=s.len()).filter(|l| s.is_char_boundary(*l)) {
            for k in 0..=s.len() + 1 {
                let s = &s[..l];
                let max_width = utf8_console_width(s).unwrap().min(k);
                for percent in [30, 90, 100] {
                    let t = ellipsize(s, k, percent).unwrap();
                    let width = utf8_console_width(&t).unwrap();
                    assert!(
                        width == max_width || (has_wide_chars && width < max_width),
                        "{s} {k} {percent}: {t}"
                    );
                    if k >= l {
                        assert_eq!(t, s);
                    }
                }
            }
        }
    }
}

#[test]
fn ellipsize_with_many_ansi_sequences() {
    let s =
        "\x1b[0;1;4;38:5:185myęllow\x1b[0;1;4;38:5:245mgrěy\x1b[0;1;4;38;5;39mblue\x1b[0mnórmął";
    for percent in (0..=100).step_by(15) {
        for x in 0..=21 {
            let t = ellipsize(s, x, percent).unwrap();
            let shown = strip_tab_ansi(&t, None);
            assert_eq!(
                utf8_console_width(&shown),
                Some(x.min(20)),
                "{x} {percent}: {t:?}"
            );
        }
    }
}

#[test]
fn ellipsize_does_not_cut_ansi_sequences() {
    let one = |s: &str, new_length, percent, expected: &str| {
        assert_eq!(
            ellipsize(s, new_length, percent).as_deref(),
            Some(expected),
            "{s:?}"
        );
    };
    one("01\x1b[0m23", 4, 0, "01\x1b[0m23");
    one("ab\x1b[0mcd", 4, 90, "ab\x1b[0mcd");
    one("🐱🐱\x1b[0m🐱🐱\x1b[0m", 5, 0, "…\x1b[0m🐱🐱\x1b[0m");
    one("🐱🐱\x1b[0m🐱🐱\x1b[0m", 5, 90, "🐱…\x1b[0m🐱\x1b[0m");
    // Two byte sequences are skipped like the longer ones, also at the end of the string.
    one("🐱🐱\x1bM🐱🐱\x1bM", 5, 0, "…\x1bM🐱🐱\x1bM");
    one("ab\x1bMcd\x1bM", 4, 90, "ab\x1bMcd\x1bM");
    // This is not a sequence.
    one("AB\x1b D", 5, 50, "AB\x1b D");
}

#[test]
fn strip_tab_ansi_vectors() {
    let one = |s: &str, expected: &str| assert_eq!(strip_tab_ansi(s, None), expected);
    one(
        "\tFoobar\tbar\twaldo\t",
        "        Foobar        bar        waldo        ",
    );
    one(
        "\x1b[0;1;39mHello\x1b[0m\x1b[0;1;31m world!\x1b[0m",
        "Hello world!",
    );
    one(
        "\x1b[\x1b[\t\x1b[\x1b[0;1;39m\x1b[Hello\x1b[0m\x1b[0;1;31m world!\x1b[0m",
        "\x1b[\x1b[        \x1b[\x1b[Hello world!",
    );
    one("\x1b[waldo", "\x1b[waldo");
    one("\r\rwaldo", "\r\rwaldo");
    one("waldo\r\r", "waldo");
    one("waldo\r\r\n\r\n", "waldo\n\n");

    let link = "something \x1b]8;;file:///etc/fstab\x1b\\i am a fabulous link\x1b]8;;\x1b\\ something-else";
    one(link, "something i am a fabulous link something-else");
    // A sequence that is cut in the middle stays.
    let cut = &link[..link.find("fstab").unwrap()];
    one(cut, cut);

    one(
        "before\x1b]inside1\x1b\\between1\x1b]inside2\x07between2\x1b]inside3\x1b\\after",
        "beforebetween1between2after",
    );
}

#[test]
fn strip_tab_ansi_moves_the_highlight() {
    let mut highlight = [1, 3];
    assert_eq!(
        strip_tab_ansi("\tab\tc", Some(&mut highlight)),
        "        ab        c"
    );
    assert_eq!(highlight, [8, 10]);
}

#[test]
fn string_erase_empties() {
    for s in ["", "1", "123456789"] {
        let mut x = String::from(s);
        string_erase(&mut x);
        assert_eq!(x, "");
    }
}

#[test]
fn free_and_strdup_tells_whether_it_changed_anything() {
    let mut t = None;
    for (s, changed) in [
        (Some("a"), true),
        (Some("a"), false),
        (Some(""), true),
        (None, true),
        (None, false),
    ] {
        assert_eq!(free_and_strdup(&mut t, s), changed);
        assert_eq!(t.as_deref(), s);
    }
}

#[test]
fn ascii_strcasecmp_ignores_case() {
    let one =
        |a: &str, b: &str, expected| assert_eq!(ascii_strcasecmp(a, b), expected, "{a:?} {b:?}");
    one("", "", Equal);
    one("", "a", Less);
    one("a", "", Greater);
    one("a", "a", Equal);
    one("a", "b", Less);
    one("b", "a", Greater);
    one("xxxxyxxxx", "xxxxYxxxx", Equal);
    one("xxxxxxxxx", "xxxxyxxxx", Less);
    one("xxxxXxxxx", "xxxxyxxxx", Less);
    one("xxxxxxxxx", "xxxxYxxxx", Less);
    one("xxxxXxxxx", "xxxxYxxxx", Less);
    one("xxxxYxxxx", "xxxxYxxxx", Equal);
    one("xxxxyxxxx", "xxxxxxxxx", Greater);
    one("xxxxyxxxx", "xxxxXxxxx", Greater);
    one("xxxxYxxxx", "xxxxxxxxx", Greater);
    one("xxxxYxxxx", "xxxxXxxxx", Greater);
    one("aaaa", "aaAa", Equal);
    one("aaa", "aaAa", Less);
    one("aaaa", "aaA", Greater);
    one("aaAA", "BBbb", Less);
    one("BBbb", "aaaa", Greater);
}

#[test]
fn cellescape_cuts_between_escape_sequences() {
    let ellipsis = glyph_full(Glyph::Ellipsis, false);
    let one = |s: &str, len: usize, expected: &str| {
        assert_eq!(
            cellescape(s, len),
            expected.replace('…', ellipsis),
            "{s:?} {len}"
        );
    };
    one("", 1, "");
    one("1", 1, "");
    one("12", 1, "");
    one("", 2, "");
    one("1", 2, "1");
    one("12", 2, ".");
    one("123", 2, ".");
    one("", 3, "");
    one("1", 3, "1");
    one("12", 3, "12");
    one("123", 3, "..");
    one("1234", 3, "..");
    one("", 4, "");
    one("1", 4, "1");
    one("12", 4, "12");
    one("123", 4, "123");
    one("1234", 4, "…");
    one("12345", 4, "…");
    one("", 5, "");
    one("1", 5, "1");
    one("12", 5, "12");
    one("123", 5, "123");
    one("1234", 5, "1234");
    one("12345", 5, "1…");
    one("123456", 5, "1…");
    one("\x10", 1, "");
    one("\x10", 2, ".");
    one("\x10", 3, "..");
    one("\x10", 4, "…");
    one("\x10", 5, "\\020");
    one("1234\x10", 5, "1…");
    one("1234\x10", 6, "12…");
    one("1234\x10", 7, "123…");
    one("1234\x10", 8, "1234…");
    one("1234\x10", 9, "1234\\020");
    one("\t\n", 1, "");
    one("\t\n", 2, ".");
    one("\t\n", 3, "..");
    one("\t\n", 4, "…");
    one("\t\n", 5, "\\t\\n");
    one("1234\t\n", 5, "1…");
    one("1234\t\n", 6, "12…");
    one("1234\t\n", 7, "123…");
    one("1234\t\n", 8, "1234…");
    one("1234\t\n", 9, "1234\\t\\n");
    one("x\t\x10\n", 4, "…");
    one("x\t\x10\n", 5, "x…");
    one("x\t\x10\n", 6, "x…");
    one("x\t\x10\n", 7, "x\\t…");
    one("x\t\x10\n", 8, "x\\t…");
    one("x\t\x10\n", 9, "x\\t…");
    one("x\t\x10\n", 10, "x\\t\\020\\n");
    one("1\t", 6, "1\\t");
    one("1\x10", 6, "1\\020");
    one("1\x10x", 6, "1…");
    one("1\x10", 40, "1\\020");
    one("1\x10x", 40, "1\\020x");
    one(
        "\x07\x08\x0c\n\r\t\x0b\\\"'",
        40,
        "\\a\\b\\f\\n\\r\\t\\v\\\\\\\"\\'",
    );
    one("\x07\x08\x0c\n\r\t\x0b\\\"'", 6, "\\a…");
    one("\x07\x08\x0c\n\r\t\x0b\\\"'", 7, "\\a…");
    one("\x07\x08\x0c\n\r\t\x0b\\\"'", 8, "\\a\\b…");
}

#[test]
fn strstrip_removes_whitespace_on_both_sides() {
    assert_eq!(strstrip("   hello, waldo.   "), "hello, waldo.");
}

#[test]
fn strextend_with_separator_separates_only_from_something() {
    let mut s = String::new();
    for (separator, add, expected) in [
        ("...", "", ""),
        (",", "start", "start"),
        (",", "", "start,"),
        (",", "1", "start,,1"),
        (",", "234", "start,,1,234"),
        (";", "more", "start,,1,234;more"),
    ] {
        strextend_with_separator(&mut s, separator, add);
        assert_eq!(s, expected);
    }
}

#[test]
fn string_has_cc_except_the_accepted_ones() {
    let one = |s: &str, ok: &str, expected| assert_eq!(string_has_cc(s, ok), expected, "{s:?}");
    one("abc\x01", "", true);
    one("abc\x7f", "", true);
    one("abc\t\x7f", "\t", true);
    one("\x7f", "\t", true);
    one("\x7f", "\t\x07", true);
    one("abc\t\t", "\t", false);
    one("abc\t\t\x07", "\t\x07", false);
    one("a\x07b\tc", "\t\x07", false);
}

#[test]
fn endswith_no_case_vectors() {
    let one = |s: &str, suffix: &str, expected| {
        assert_eq!(
            endswith_no_case(s, suffix).is_some(),
            expected,
            "{s} {suffix}"
        );
    };
    one("fooBAR", "bar", true);
    one("foobar", "", true);
    one("foobar", "FOOBAR", true);
    one("", "", true);
    one("foobar", "FOO", false);
    one("foobar", "FOOBARFOOFOO", false);
}

#[test]
fn strrstr_no_case_finds_the_last_occurrence() {
    let one = |haystack: &str, needle: &str, expected: Option<&str>| {
        assert_eq!(
            strrstr_no_case(haystack, needle),
            expected,
            "{haystack} {needle}"
        );
    };
    one("fooBARfoobar", "bar", Some("bar"));
    one("fooBARfoobar", "BAR", Some("bar"));
    one("fooBARfoobar", "bAR", Some("bar"));
    one("fooBARfoobar", "FOO", Some("foobar"));
    one("fooBARfoobar", "foo", Some("foobar"));
    one("fooBARfoobar", "FoO", Some("foobar"));
    one("aXaXa", "x", Some("Xa"));
    one("aXaXa", "X", Some("Xa"));
    one("xHello", "hello", Some("Hello"));
    one("Hello", "l", Some("lo"));
    one("Hello", "", Some(""));
    one("", "", Some(""));
    one("FOO", "foo", Some("FOO"));
    one("hello", "hello", Some("hello"));
    one("X", "x", Some("X"));
    one("hello", "xyz", None);
    one("", "x", None);
}

#[test]
fn characters_are_removed_and_skipped() {
    assert_eq!(
        delete_chars("   hello, waldo.   abc", WHITESPACE),
        "hello,waldo.abc"
    );

    assert_eq!(
        delete_trailing_chars(" \n \r k \n \r ", WHITESPACE),
        " \n \r k"
    );
    assert_eq!(
        delete_trailing_chars("kkkkthiskkkiskkkaktestkkk", "kt"),
        "kkkkthiskkkiskkkaktes"
    );
    assert_eq!(delete_trailing_chars("abcdef", WHITESPACE), "abcdef");
    assert_eq!(delete_trailing_chars("abcdef", "fe"), "abcd");
    assert_eq!(delete_trailing_chars("foobar//", "_"), "foobar//");
    for s in ["foobar//", "foobar/", "foobar"] {
        assert_eq!(delete_trailing_chars(s, "/"), "foobar");
    }
    assert_eq!(delete_trailing_chars("", "/"), "");

    assert_eq!(
        skip_leading_chars(" \n \r k \n \r ", WHITESPACE),
        "k \n \r "
    );
    assert_eq!(
        skip_leading_chars("kkkkthiskkkiskkkaktestkkk", "k"),
        "thiskkkiskkkaktestkkk"
    );
    assert_eq!(
        skip_leading_chars("kkkkthiskkkiskkkaktestkkk", "tk"),
        "hiskkkiskkkaktestkkk"
    );
    assert_eq!(skip_leading_chars("abcdef", WHITESPACE), "abcdef");
    assert_eq!(skip_leading_chars("abcdef", "bcaef"), "def");

    assert!(in_charset("dddaaabbbcccc", "abcd"));
    assert!(!in_charset("dddaaabbbcccc", "abc f"));

    for (s, n) in [
        ("", 0),
        ("hoge", 0),
        ("1234", 4),
        ("aaa1234", 4),
        ("aaa1234aaa", 0),
        ("aaa12aa34", 2),
    ] {
        assert_eq!(strspn_from_end(s, DIGITS), n, "{s}");
    }
}

#[test]
fn split_pair_splits_at_the_first_separator() {
    assert_eq!(split_pair("", "="), Err(Errno::EINVAL));
    assert_eq!(split_pair("foo", "="), Err(Errno::EINVAL));
    assert_eq!(split_pair("foo=bar", "="), Ok(("foo", "bar")));
    assert_eq!(split_pair("==", "=="), Ok(("", "")));
    assert_eq!(split_pair("===", "=="), Ok(("", "=")));
}

#[test]
fn empty_to_null_vectors() {
    assert_eq!(empty_to_null(None), None);
    assert_eq!(empty_to_null(Some("")), None);
    assert_eq!(empty_to_null(Some("asdf")), Some("asdf"));
}

#[test]
fn first_word_returns_the_rest() {
    let one = |s: &str, word: &str, expected: Option<&str>| {
        assert_eq!(first_word(s, word), expected, "{s:?} {word}")
    };
    one("Hello", "", Some("Hello"));
    one("Hello", "Hello", Some(""));
    one("Hello world", "Hello", Some("world"));
    one("Hello\tworld", "Hello", Some("world"));
    one("Hello\nworld", "Hello", Some("world"));
    one("Hello\rworld", "Hello", Some("world"));
    one("Hello ", "Hello", Some(""));
    one("Hello", "Hellooo", None);
    one("Hello", "xxxxx", None);
    one("Hellooo", "Hello", None);
}

#[test]
fn startswith_no_case_returns_the_rest() {
    let one = |s: &str, prefix: &str, expected: Option<&str>| {
        assert_eq!(startswith_no_case(s, prefix), expected, "{s} {prefix}");
    };
    one("", "", Some(""));
    one("x", "", Some("x"));
    one("", "X", None);
    one("", "xxxxXXXX", None);
    one("xxx", "X", Some("xx"));
    one("XXX", "x", Some("XX"));
    one("XXX", "xx", Some("X"));
    one("xxx", "XXX", Some(""));
    one("xX", "Xx", Some(""));
}

#[test]
fn string_truncate_lines_vectors() {
    let one = |s: &str, n_lines, expected: &str, truncated| {
        assert_eq!(
            string_truncate_lines(s, n_lines),
            (expected.into(), truncated),
            "{s:?} {n_lines}"
        );
    };
    one("", 0, "", false);
    one("", 1, "", false);
    one("", 2, "", false);
    one("", 3, "", false);
    one("x", 0, "", true);
    one("x", 1, "x", false);
    one("x", 2, "x", false);
    one("x", 3, "x", false);
    one("x\n", 0, "", true);
    one("x\n", 1, "x", false);
    one("x\n", 2, "x", false);
    one("x\n", 3, "x", false);
    one("x\ny", 0, "", true);
    one("x\ny", 1, "x", true);
    one("x\ny", 2, "x\ny", false);
    one("x\ny", 3, "x\ny", false);
    one("x\ny\n", 0, "", true);
    one("x\ny\n", 1, "x", true);
    one("x\ny\n", 2, "x\ny", false);
    one("x\ny\n", 3, "x\ny", false);
    one("x\ny\nz", 0, "", true);
    one("x\ny\nz", 1, "x", true);
    one("x\ny\nz", 2, "x\ny", true);
    one("x\ny\nz", 3, "x\ny\nz", false);
    one("x\ny\nz\n", 0, "", true);
    one("x\ny\nz\n", 1, "x", true);
    one("x\ny\nz\n", 2, "x\ny", true);
    one("x\ny\nz\n", 3, "x\ny\nz", false);
    one("\n", 0, "", false);
    one("\n", 1, "", false);
    one("\n", 2, "", false);
    one("\n", 3, "", false);
    one("\n\n", 0, "", false);
    one("\n\n", 1, "", false);
    one("\n\n", 2, "", false);
    one("\n\n", 3, "", false);
    one("\n\n\n", 0, "", false);
    one("\n\n\n", 1, "", false);
    one("\n\n\n", 2, "", false);
    one("\n\n\n", 3, "", false);
    one("\nx\n\n", 0, "", true);
    one("\nx\n\n", 1, "", true);
    one("\nx\n\n", 2, "\nx", false);
    one("\nx\n\n", 3, "\nx", false);
    one("\n\nx\n", 0, "", true);
    one("\n\nx\n", 1, "", true);
    one("\n\nx\n", 2, "", true);
    one("\n\nx\n", 3, "\n\nx", false);
}

#[test]
fn string_extract_line_vectors() {
    let one = |s: &str, i, expected: &str, more| {
        assert_eq!(string_extract_line(s, i), (expected, more), "{s:?} {i}");
    };
    one("", 0, "", false);
    one("", 1, "", false);
    one("", 2, "", false);
    one("", 3, "", false);
    one("x", 0, "x", false);
    one("x", 1, "", false);
    one("x", 2, "", false);
    one("x", 3, "", false);
    one("x\n", 0, "x", false);
    one("x\n", 1, "", false);
    one("x\n", 2, "", false);
    one("x\n", 3, "", false);
    one("x\ny", 0, "x", true);
    one("x\ny", 1, "y", false);
    one("x\ny", 2, "", false);
    one("x\ny", 3, "", false);
    one("x\ny\n", 0, "x", true);
    one("x\ny\n", 1, "y", false);
    one("x\ny\n", 2, "", false);
    one("x\ny\n", 3, "", false);
    one("x\ny\nz", 0, "x", true);
    one("x\ny\nz", 1, "y", true);
    one("x\ny\nz", 2, "z", false);
    one("x\ny\nz", 3, "", false);
    one("\n", 0, "", false);
    one("\n", 1, "", false);
    one("\n", 2, "", false);
    one("\n", 3, "", false);
    one("\n\n", 0, "", true);
    one("\n\n", 1, "", false);
    one("\n\n", 2, "", false);
    one("\n\n", 3, "", false);
    one("\n\n\n", 0, "", true);
    one("\n\n\n", 1, "", true);
    one("\n\n\n", 2, "", false);
    one("\n\n\n", 3, "", false);
    one("\n\n\n\n", 0, "", true);
    one("\n\n\n\n", 1, "", true);
    one("\n\n\n\n", 2, "", true);
    one("\n\n\n\n", 3, "", false);
    one("\nx\n\n\n", 0, "", true);
    one("\nx\n\n\n", 1, "x", true);
    one("\nx\n\n\n", 2, "", true);
    one("\nx\n\n\n", 3, "", false);
    one("\n\nx\n\n", 0, "", true);
    one("\n\nx\n\n", 1, "", true);
    one("\n\nx\n\n", 2, "x", true);
    one("\n\nx\n\n", 3, "", false);
    one("\n\n\nx\n", 0, "", true);
    one("\n\n\nx\n", 1, "", true);
    one("\n\n\nx\n", 2, "", true);
    one("\n\n\nx\n", 3, "x", false);
}

#[test]
fn string_contains_word_strv_returns_the_word_that_comes_first() {
    let one = |s: &str, separators, words: &[&str], expected| {
        assert_eq!(
            string_contains_word_strv(s, separators, words),
            Ok(expected),
            "{s:?} {words:?}"
        );
    };
    one("a b cc", None, &["a", "b"], Some("a"));
    one("a b cc", None, &["d"], None);
    one("a b cc", None, &["b", "a"], Some("a"));
    one("b a b cc", None, &["b", "a", "b"], Some("b"));
    one("a b cc", None, &["b", ""], Some("b"));
    one("a b cc", None, &[""], None);
    one("a b  cc", Some(" "), &[""], Some(""));
}

#[test]
fn string_contains_word_vectors() {
    let one = |s: &str, separators, yes: &[&str], no: &[&str]| {
        for (words, expected) in [(yes, true), (no, false)] {
            for word in words {
                assert_eq!(
                    string_contains_word(s, separators, word),
                    Ok(expected),
                    "{s:?} {word:?}"
                );
            }
        }
    };
    one(
        "a b cc",
        None,
        &["a", "b", "cc"],
        &["c", "d", "a b", "a b c", "b c", "b cc", "a ", " b ", " cc"],
    );
    one(
        "  a  b\t\tcc",
        None,
        &["a", "b", "cc"],
        &[
            "c", "d", "a b", "a b\t\tc", "b\t\tc", "b\t\tcc", "a ", " b ", " cc", "", " ", "  ",
        ],
    );
    one("  a  b\t\tcc", Some(" "), &[""], &[]);
    one("  a  b\t\tcc", Some("\t"), &[""], &[]);
    one("  a  b\t\tcc", Some(WHITESPACE), &[""], &[]);
    one(
        "a:b:cc",
        Some(":#"),
        &["a", "b", "cc"],
        &["c", "d", "a:b", "a:b:c", "b:c", "a:", ":cc"],
    );
    one("a#b#cc", Some(":#"), &["b", "cc"], &["b:cc"]);
    one("a:b cc", Some(":#"), &["b cc"], &["b"]);
}

fn assert_newer(older: &str, newer: &str) {
    assert_eq!(strverscmp_improved(older, newer), Less, "{older} {newer}");
    assert_eq!(
        strverscmp_improved(newer, older),
        Greater,
        "{newer} {older}"
    );
    assert_eq!(strverscmp_improved(older, older), Equal);
    assert_eq!(strverscmp_improved(newer, newer), Equal);
}

#[test]
fn versions_sort_as_specified() {
    let versions = [
        "~1",
        "",
        "ab",
        "abb",
        "abc",
        "0001",
        "002",
        "12",
        "122",
        "122.9",
        "123~rc1",
        "123",
        "123-a",
        "123-a.1",
        "123-a1",
        "123-a1.1",
        "123-3",
        "123-3.1",
        "123^patch1",
        "123^1",
        "123.a-1",
        "123.1-1",
        "123a-1",
        "124",
    ];
    for (i, older) in versions.iter().enumerate() {
        for newer in &versions[i + 1..] {
            assert_newer(older, newer);
        }
    }

    for (older, newer) in [
        ("123.45-67.88", "123.45-67.89"),
        ("123.45-67.89", "123.45-67.89a"),
        ("123.45-67.ab", "123.45-67.89"),
        ("123.45-67.9", "123.45-67.89"),
        ("123.45-67", "123.45-67.89"),
        ("123.45-66.89", "123.45-67.89"),
        ("123.45-9.99", "123.45-67.89"),
        ("123.42-99.99", "123.45-67.89"),
        ("123-99.99", "123.45-67.89"),
        ("123~rc1-99.99", "123.45-67.89"),
        ("123~rc1-99.99", "123-45.67.89"),
        ("123~rc1-99.99", "123~rc2-67.89"),
        ("123~rc1-99.99", "123^aa2-67.89"),
        ("123~rc1-99.99", "123aa2-67.89"),
        ("123-99.99", "123.45-67.89"),
        ("123-99.99", "123^aa2-67.89"),
        ("123-99.99", "123aa2-67.89"),
        ("123^45-67.89", "123.45-67.89"),
        ("123^aa1-99.99", "123^aa2-67.89"),
        ("123^aa2-67.89", "123aa2-67.89"),
        ("123.aa2-67.89", "123aa2-67.89"),
        ("123.aa2-67.89", "123.ab2-67.89"),
    ] {
        assert_newer(older, newer);
    }
}

#[test]
fn version_corner_cases() {
    let one =
        |a: &str, b: &str, expected| assert_eq!(strverscmp_improved(a, b), expected, "{a} {b}");
    // Characters that are not supported separate segments and are ignored otherwise.
    one("123_aa2-67.89", "123aa+2-67.89", Equal);
    one("123.", "123", Greater);
    one("12_3", "123", Less);
    one("12_3", "12", Greater);
    one("12_3", "12.3", Greater);
    one("123.0", "123", Greater);
    one("123_0", "123", Greater);
    one("123..0", "123.0", Less);
    one("0_", "0", Equal);
    one("_0_", "0", Equal);
    one("_0", "0", Equal);
    one("0", "0___", Equal);
    one("", "_", Equal);
    one("_", "", Equal);
    one("_", "_", Equal);
    one("", "~", Greater);
    one("~", "", Less);
    one("~", "~", Equal);
    one("1٠١٢٣٤٥٦٧٨٩", "1", Equal);
    one("1๐๑๒๓๔๕๖๗๘๙", "1", Equal);
}

#[test]
fn version_comparison_mostly_agrees_with_rpm() {
    let one =
        |a: &str, b: &str, expected| assert_eq!(strverscmp_improved(a, b), expected, "{a} {b}");
    one("1.0", "1.0", Equal);
    one("1.0", "2.0", Less);
    one("2.0", "1.0", Greater);
    one("2.0.1", "2.0.1", Equal);
    one("2.0", "2.0.1", Less);
    one("2.0.1", "2.0", Greater);
    one("2.0.1a", "2.0.1a", Equal);
    one("2.0.1a", "2.0.1", Greater);
    one("2.0.1", "2.0.1a", Less);
    one("5.5p1", "5.5p1", Equal);
    one("5.5p1", "5.5p2", Less);
    one("5.5p2", "5.5p1", Greater);
    one("5.5p10", "5.5p10", Equal);
    one("5.5p1", "5.5p10", Less);
    one("5.5p10", "5.5p1", Greater);
    one("10xyz", "10.1xyz", Greater);
    one("10.1xyz", "10xyz", Less);
    one("xyz10", "xyz10", Equal);
    one("xyz10", "xyz10.1", Less);
    one("xyz10.1", "xyz10", Greater);
    one("xyz.4", "xyz.4", Equal);
    one("xyz.4", "8", Less);
    one("8", "xyz.4", Greater);
    one("xyz.4", "2", Less);
    one("2", "xyz.4", Greater);
    one("5.5p2", "5.6p1", Less);
    one("5.6p1", "5.5p2", Greater);
    one("5.6p1", "6.5p1", Less);
    one("6.5p1", "5.6p1", Greater);
    one("6.0.rc1", "6.0", Greater);
    one("6.0", "6.0.rc1", Less);
    one("10b2", "10a1", Greater);
    one("10a2", "10b2", Less);
    one("1.0aa", "1.0aa", Equal);
    one("1.0a", "1.0aa", Less);
    one("1.0aa", "1.0a", Greater);
    one("10.0001", "10.0001", Equal);
    one("10.0001", "10.1", Equal);
    one("10.1", "10.0001", Equal);
    one("10.0001", "10.0039", Less);
    one("10.0039", "10.0001", Greater);
    one("4.999.9", "5.0", Less);
    one("5.0", "4.999.9", Greater);
    one("20101121", "20101121", Equal);
    one("20101121", "20101122", Less);
    one("20101122", "20101121", Greater);
    one("2_0", "2_0", Equal);
    one("2.0", "2_0", Less);
    one("2_0", "2.0", Greater);
    one("a", "a", Equal);
    one("a+", "a+", Equal);
    one("a+", "a_", Equal);
    one("a_", "a+", Equal);
    one("+a", "+a", Equal);
    one("+a", "_a", Equal);
    one("_a", "+a", Equal);
    one("+_", "+_", Equal);
    one("_+", "+_", Equal);
    one("_+", "_+", Equal);
    one("+", "_", Equal);
    one("_", "+", Equal);
    one("1.0~rc1", "1.0~rc1", Equal);
    one("1.0~rc1", "1.0", Less);
    one("1.0", "1.0~rc1", Greater);
    one("1.0~rc1", "1.0~rc2", Less);
    one("1.0~rc2", "1.0~rc1", Greater);
    one("1.0~rc1~git123", "1.0~rc1~git123", Equal);
    one("1.0~rc1~git123", "1.0~rc1", Less);
    one("1.0~rc1", "1.0~rc1~git123", Greater);
    one("1.0^", "1.0^", Equal);
    one("1.0^", "1.0", Greater);
    one("1.0", "1.0^", Less);
    one("1.0^git1", "1.0^git1", Equal);
    one("1.0^git1", "1.0", Greater);
    one("1.0", "1.0^git1", Less);
    one("1.0^git1", "1.0^git2", Less);
    one("1.0^git2", "1.0^git1", Greater);
    one("1.0^git1", "1.01", Less);
    one("1.01", "1.0^git1", Greater);
    one("1.0^20160101", "1.0^20160101", Equal);
    one("1.0^20160101", "1.0.1", Less);
    one("1.0.1", "1.0^20160101", Greater);
    one("1.0^20160101^git1", "1.0^20160101^git1", Equal);
    one("1.0^20160102", "1.0^20160101^git1", Greater);
    one("1.0^20160101^git1", "1.0^20160102", Less);
    one("1.0~rc1^git1", "1.0~rc1^git1", Equal);
    one("1.0~rc1^git1", "1.0~rc1", Greater);
    one("1.0~rc1", "1.0~rc1^git1", Less);
    one("1.0^git1~pre", "1.0^git1~pre", Equal);
    one("1.0^git1", "1.0^git1~pre", Greater);
    one("1.0^git1~pre", "1.0^git1", Less);
    one("1b.fc17", "1b.fc17", Equal);
    one("1b.fc17", "1.fc17", Greater);
    one("1.fc17", "1b.fc17", Less);
    one("1g.fc17", "1g.fc17", Equal);
    one("1g.fc17", "1.fc17", Greater);
    one("1.fc17", "1g.fc17", Less);
    one("1.1.α", "1.1.α", Equal);
    one("1.1.α", "1.1.β", Equal);
    one("1.1.β", "1.1.α", Equal);
    one("1.1.αα", "1.1.α", Equal);
    one("1.1.α", "1.1.ββ", Equal);
    one("1.1.ββ", "1.1.αα", Equal);
}

#[test]
fn trailing_characters_are_skipped_in_comparisons() {
    let one = |a: &str, b: &str, ok: &str, expected| {
        assert_eq!(streq_skip_trailing_chars(a, b, ok), expected, "{a:?} {b:?}");
    };
    one("foo bar", "foo bar", WHITESPACE, true);
    one("foo", "foo", WHITESPACE, true);
    one("foo bar      ", "foo bar", WHITESPACE, true);
    one("foo bar", "foo bar\t\t", WHITESPACE, true);
    one("foo bar  ", "foo bar\t\t", WHITESPACE, true);
    one("foo\nbar", "foo\nbar", WHITESPACE, true);
    one("\t\tfoo bar", "\t\tfoo bar", WHITESPACE, true);
    one(" foo bar\t", " foo bar\n", WHITESPACE, true);
    one("foobar", "foo bar", WHITESPACE, false);
    one("foo\nbar", "foo\tbar", WHITESPACE, false);
    one("\t\nfoo bar", "\t foo bar", WHITESPACE, false);
    one("foo bar      ", "foo bar", WHITESPACE, true);
    one("foo bar      ", "foo bar", NEWLINE, false);
    one("", "", WHITESPACE, true);
    one("", "f", WHITESPACE, false);
}

#[test]
fn make_cstring_checks_the_nul_byte() {
    use MakeCStringMode::{AllowTrailingNul, RefuseTrailingNul, RequireTrailingNul};
    let invalid = Err(Errno::EINVAL);
    for (s, refuse, allow, require) in [
        (
            &b"this is a test\0"[..],
            invalid,
            Ok(&b"this is a test"[..]),
            Ok(&b"this is a test"[..]),
        ),
        (b"\0", invalid, Ok(b""), Ok(b"")),
        (b"a\0", invalid, Ok(b"a"), Ok(b"a")),
        (b"aa\0aa\0", invalid, invalid, invalid),
        (b"bb\0bb", invalid, invalid, invalid),
        (b"", Ok(b""), Ok(b""), invalid),
        (b"x", Ok(b"x"), Ok(b"x"), invalid),
        (b"xyz", Ok(b"xyz"), Ok(b"xyz"), invalid),
    ] {
        assert_eq!(make_cstring(s, RefuseTrailingNul), refuse, "{s:?}");
        assert_eq!(make_cstring(s, AllowTrailingNul), allow, "{s:?}");
        assert_eq!(make_cstring(s, RequireTrailingNul), require, "{s:?}");
    }
}

#[test]
fn lines_are_found_by_their_beginning() {
    let text = "foobar\nthis is a test\nfoobar: waldo\nmore\n\npiff\nfoobarfoobar\niff\n";
    for (needle, offset) in [
        ("", 0),
        ("f", 1),
        ("foobar", 6),
        ("t", 8),
        ("th", 9),
        ("this", 11),
        ("foobarf", 54),
        ("more\n", 41),
        ("\n", 42),
        ("iff", 63),
    ] {
        assert_eq!(
            find_line_startswith(text, needle),
            Some(&text[offset..]),
            "{needle}"
        );
    }
    assert_eq!(find_line_startswith(text, "foobarx"), None);
    assert_eq!(find_line_startswith(text, "oobar"), None);
    assert_eq!(find_line_startswith("", ""), Some(""));
    assert_eq!(find_line_startswith("", "x"), None);

    assert_eq!(find_line(text, "more"), Some(&text[36..]));
    assert_eq!(find_line_after(text, "more"), Some(&text[41..]));
    assert_eq!(find_line(text, "foobarfoo"), None);
}

#[test]
fn version_is_valid_vectors() {
    use VersionFlags as F;
    let one = |flags, yes: &[&str], no: &[&str]| {
        for (versions, expected) in [(yes, true), (no, false)] {
            for v in versions {
                assert_eq!(version_is_valid(v, flags), expected, "{v:?} {flags:?}");
            }
        }
    };
    one(
        F::empty(),
        &["0", "5", "999999", "999999.5", "1.2~rc1^5", ".", ".."],
        &["", "6.2.12-300.fc38.x86_64", "1_2", "1+2"],
    );
    one(
        F::ALLOW_UNDERSCORE,
        &["6.2.12-300.fc38.x86_64", "1_2"],
        &["1+2", "1_2+3"],
    );
    one(
        F::ALLOW_UNDERSCORE | F::ALLOW_PLUS,
        &["6.2.12-300.fc38.x86_64", "1_2+3"],
        &[""],
    );
    one(
        F::ALLOW_PLUS,
        &["1+2"],
        &["6.2.12-300.fc38.x86_64", "1_2", "1_2+3"],
    );
    one(F::ALLOW_EMPTY, &[""], &["1_2", "1+2"]);
    one(
        F::ALLOW_EMPTY | F::ALLOW_UNDERSCORE | F::ALLOW_PLUS,
        &["", "1.2~rc1^5"],
        &["1 2", "1/2", "1=2", "1\n2", "©"],
    );

    let long = "0".repeat(crate::path_util::NAME_MAX + 1);
    assert!(version_is_valid(&long[1..], F::empty()));
    assert!(!version_is_valid(&long, F::empty()));
    assert!(!version_is_valid(&long, F::all()));
}

#[test]
fn strlevenshtein_vectors() {
    let one = |x: &str, y: &str, expected| assert_eq!(strlevenshtein(x, y), expected, "{x} {y}");
    one("", "", 0);
    one("a", "a", 0);
    one("a", "b", 1);
    one("b", "a", 1);
    one("a", "", 1);
    one("", "a", 1);
    one("xxx", "xxx", 0);
    one("xxx", "yyy", 3);
    one("yyy", "xxx", 3);
    one("xx", "xxx", 1);
    one("xxx", "xx", 1);
    one("x", "xxx", 2);
    one("xxx", "x", 2);
    one("sitting", "kitten", 3);
    one("sunday", "saturday", 3);
}

#[test]
fn str_common_prefix_vectors() {
    let one = |a: &str, b: &str, expected| assert_eq!(str_common_prefix(a, b), expected, "{a} {b}");
    one("", "", None);
    one("a", "a", None);
    one("aa", "aa", None);
    one("aa", "bb", Some(0));
    one("bb", "aa", Some(0));
    one("aa", "ab", Some(1));
    one("ab", "aa", Some(1));
    one("systemd-resolved", "systemd-networkd", Some(8));
    one("systemd-", "systemd-networkd", Some(8));
    one("systemd-networkd", "systemd-", Some(8));
    one("syst", "systemd-networkd", Some(4));
    one("systemd-networkd", "syst", Some(4));
    one("s", "systemd-networkd", Some(1));
    one("systemd-networkd", "s", Some(1));
    one("", "systemd-networkd", Some(0));
    one("systemd-networkd", "", Some(0));
}

#[test]
fn string_is_safe_vectors() {
    use StringSafeFlags as F;
    let one = |flags, yes: &[&str], no: &[&str]| {
        for (strings, expected) in [(yes, true), (no, false)] {
            for s in strings {
                assert_eq!(string_is_safe(s, flags), expected, "{s:?} {flags:?}");
            }
        }
    };
    let all = F::all() - F::FILENAME_PART - F::DISALLOW_WHITESPACE;
    one(
        F::empty(),
        &["hello", "hello world", "über", "ünïcödé"],
        &[
            "", "a\\b", "\"", "'", "*", "?", "[", "abc\x01", "\t", "\n", "abc\x1f", "abc\x7f",
        ],
    );
    one(F::ALLOW_EMPTY, &["", "x", "hello"], &[]);
    one(
        F::ASCII,
        &["hello", "hello world 123!@#$%^&()"],
        &["", "über", "abc\x01", "abc\x7f", "a\\b", "a\"b", "a*b"],
    );
    one(
        F::ALLOW_NEWLINES,
        &[
            "hello",
            "hello world",
            "\n",
            "a\nb",
            "foo\n",
            "\nfoo",
            "foo\nbar",
        ],
        &["foo\\nbar", "\"", "*"],
    );
    one(
        F::ALLOW_BACKSLASHES,
        &[
            "hello",
            "hello world",
            "\\",
            "a\\b",
            "foo\\",
            "\\foo",
            "foo\\nbar",
            "foo\\bar",
        ],
        &["foo\nbar", "\"", "*", "foo\"bar", "foo*bar"],
    );
    one(
        F::ALLOW_QUOTES,
        &["hello", "hello world", "\"", "'", "hello\"world", "it's"],
        &["a\nb", "a\\b", "*"],
    );
    one(
        F::ALLOW_GLOBS,
        &[
            "hello", "ab]c", "*", "?", "[", "foo*bar", "foo?bar", "foo[bar",
        ],
        &["foo\nbar", "\"", "a\\b"],
    );
    one(
        F::FILENAME,
        &["hello", "hello.txt", "...", ".hidden"],
        &["", ".", "..", "/", "/foo", "foo/bar"],
    );
    one(
        F::DISALLOW_WHITESPACE,
        &["hello", "foo-bar_baz", "über"],
        &["hello world", " ", "foo ", " foo", "a\tb", "a\rb"],
    );
    one(F::ALLOW_NEWLINES | F::DISALLOW_WHITESPACE, &[], &["a\nb"]);
    one(
        F::FILENAME_PART,
        &["hello", "hello.txt", "...", ".hidden", ".", ".."],
        &["", "/", "/foo", "foo/bar", "foo/"],
    );
    one(F::FILENAME_PART | F::ALLOW_EMPTY, &[""], &[]);
    one(F::ALLOW_EMPTY | F::ASCII, &["", "hello"], &["über"]);
    one(
        F::ALLOW_QUOTES | F::ALLOW_GLOBS,
        &["ab\"cd", "ab*cd", "ab'*cd"],
        &["ab\\cd"],
    );
    one(
        F::ASCII | F::ALLOW_GLOBS,
        &["foo?bar"],
        &["foo\"bar", "über"],
    );
    one(
        F::ALLOW_BACKSLASHES | F::ALLOW_QUOTES,
        &["foo\\\"bar", "foo\\bar", "foo\"bar"],
        &[],
    );
    one(
        all,
        &[
            "hello.txt",
            "foo-bar_baz.conf",
            "a",
            "foo\nbar",
            "foo\\bar",
            "foo\"bar",
            "foo'bar",
            "foo*bar",
            "foo?bar",
            "foo[bar",
        ],
        &["", "über", "foo/bar", ".", "..", "foo\x01bar"],
    );
}
