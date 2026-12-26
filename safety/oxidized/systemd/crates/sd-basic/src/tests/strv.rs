use super::*;
use ExtractFlags as F;

const MULTIPLE: [&str; 3] = ["one", "two", "three"];
const QUOTED: [&str; 3] = ["one", "  two\t three ", " four  five"];
const QUOTED_JOINED: [&str; 2] = ["one", "  two\t three  four  five"];
const NONE: [&str; 0] = [];

#[test]
fn entries_are_found_by_name_and_prefix() {
    assert!(strv_contains(&MULTIPLE, "three"));
    assert!(!strv_contains(&MULTIPLE, "four"));
    assert_eq!(strv_find_case(&["foo", "Bar"], "bAR"), Some("Bar"));

    for (prefix, entry, rest) in [
        ("o", Some("one"), Some("ne")),
        ("one", Some("one"), Some("")),
        ("", Some("one"), Some("one")),
        ("t", Some("two"), Some("wo")),
        ("xxx", None, None),
        ("onee", None, None),
    ] {
        assert_eq!(strv_find_prefix(&MULTIPLE, prefix), entry);
        assert_eq!(strv_find_startswith(&MULTIPLE, prefix), rest);
    }
}

#[test]
fn strv_join_puts_the_separator_in_between() {
    assert_eq!(strv_join(&MULTIPLE, ", "), "one, two, three");
    assert_eq!(strv_join(&MULTIPLE, ";"), "one;two;three");
    assert_eq!(strv_join(&["1", "2", "3,3"], ","), "1,2,3,3");
    assert_eq!(strv_join(&["one"], ", "), "one");
    assert_eq!(strv_join(&NONE, ", "), "");
    assert_eq!(strv_join(&["", ""], ", "), ", ");
    assert_eq!(strv_join(&[""], ", "), "");

    assert_eq!(
        strv_join_full(&MULTIPLE, ", ", "foo"),
        "fooone, footwo, foothree"
    );
    assert_eq!(strv_join_full(&["one"], ", ", "foo"), "fooone");
    assert_eq!(strv_join_full(&NONE, ", ", "foo"), "");
    assert_eq!(strv_join_full(&["", ""], ", ", "foo"), "foo, foo");
    assert_eq!(strv_join_full(&[""], ", ", "foo"), "foo");
}

#[test]
fn quotes_are_removed_when_splitting() {
    let split = |s: &str| strv_split_full(s, Some(WHITESPACE), F::UNQUOTE);
    let one = |s: &str, expected: &[&str]| assert_eq!(split(s).unwrap(), expected, "{s}");
    one(
        "    foo=bar     \"waldo\"    zzz    ",
        &["foo=bar", "waldo", "zzz"],
    );
    one("", &[]);
    one(" ", &[]);
    one("   ", &[]);
    one("   x", &["x"]);
    one("x   ", &["x"]);
    one("  x   ", &["x"]);
    one("  \"x\"   ", &["x"]);
    one("  'x'   ", &["x"]);
    one("  'x\"'   ", &["x\""]);
    one("  \"x'\"   ", &["x'"]);
    one("a  '--b=c \"d e\"'", &["a", "--b=c \"d e\""]);
    one("  x\\\\", &["x\\"]);
    for s in [
        "  x\\",
        "a  --b='c \"d e\"''",
        "a  --b='c \"d e\" '\"",
        "a  --b='c \"d e\"garbage",
        "'",
        "\"",
        "'x'y'g",
    ] {
        assert_eq!(split(s), Err(Errno::EINVAL), "{s}");
    }
}

#[test]
fn strv_split_takes_quotes_and_backslashes_literally() {
    assert_eq!(strv_split("one,two,three", Some(",")), MULTIPLE);
    assert_eq!(
        strv_split("    one    two\t three", Some(WHITESPACE)),
        MULTIPLE
    );
    assert_eq!(strv_split("    one    two\t three", None), MULTIPLE);
    assert_eq!(strv_split("\\", None), ["\\"]);
    assert_eq!(strv_split("aa\\ bb\\", None), ["aa\\", "bb\\"]);
    assert_eq!(strv_split("aa\" bb'", None), ["aa\"", "bb'"]);
    for s in ["", "    "] {
        assert_eq!(strv_split(s, None), NONE);
        assert_eq!(strv_split(s, Some(WHITESPACE)), NONE);
        for flags in [F::empty(), F::UNQUOTE, F::UNQUOTE | F::RELAX] {
            assert_eq!(strv_split_full(s, None, flags).unwrap(), NONE);
        }
    }
}

#[test]
fn strv_split_full_follows_the_flags() {
    let one = |s: &str, flags, expected: &[&str]| {
        assert_eq!(strv_split_full(s, None, flags).unwrap(), expected, "{s}")
    };
    let relax = F::UNQUOTE | F::RELAX;
    one("    one    two\t three", F::empty(), &MULTIPLE);
    one(
        "    'one'  \"  two\t three \" ' four  five'",
        F::UNQUOTE,
        &QUOTED,
    );
    // The last quote is missing.
    let unbalanced = "    'one'  \"  two\t three \" ' four  five";
    assert_eq!(
        strv_split_full(unbalanced, None, F::UNQUOTE),
        Err(Errno::EINVAL)
    );
    one(unbalanced, relax, &QUOTED);
    // The separator between two items is missing.
    one(
        "    'one'  \"  two\t three \"' four  five'",
        relax,
        &QUOTED_JOINED,
    );
    one(
        "    'one'  \"  two\t three \"' four  five",
        relax | F::UNESCAPE_RELAX,
        &QUOTED_JOINED,
    );
    one("\\", relax | F::UNESCAPE_RELAX, &["\\"]);

    assert_eq!(
        strv_split_full(":foo\\:bar::waldo:", Some(":"), F::DONT_COALESCE_SEPARATORS).unwrap(),
        ["", "foo:bar", "", "waldo", ""]
    );
}

#[test]
fn strv_split_and_extend_appends() {
    let mut l = Vec::new();
    assert_eq!(strv_split_and_extend(&mut l, "", Some(":"), false), Ok(0));
    assert_eq!(
        strv_split_and_extend_full(
            &mut l,
            ":foo\\:bar:",
            Some(":"),
            false,
            F::DONT_COALESCE_SEPARATORS
        ),
        Ok(3),
    );
    assert_eq!(
        strv_split_and_extend_full(&mut l, "waldo::::::baz", Some(":"), false, F::empty()),
        Ok(5)
    );
    assert_eq!(l, ["", "foo:bar", "", "waldo", "baz"]);
    assert_eq!(
        strv_split_and_extend(&mut l, "waldo:quux:quux", Some(":"), true),
        Ok(6)
    );
    assert_eq!(l[5], "quux");
}

#[test]
fn strv_split_colon_pairs_fills_up_with_empty_strings() {
    assert_eq!(
        strv_split_colon_pairs("one:two three four:five six seven:eight\\:nine ten\\:eleven\\\\")
            .unwrap(),
        [
            "one",
            "two",
            "three",
            "",
            "four",
            "five",
            "six",
            "",
            "seven",
            "eight:nine",
            "ten:eleven\\",
            ""
        ]
    );
    assert_eq!(
        strv_split_colon_pairs("one:two three:four:five"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn strv_split_newlines_ignores_empty_lines() {
    assert_eq!(strv_split_newlines("one\ntwo\nthree").unwrap(), MULTIPLE);
    let s =
        "ID_VENDOR=QEMU\nID_VENDOR_ENC=QEMU\\x20\\x20\nID_MODEL_ENC=QEMU\\x20HARDDISK\\x20\n\n\n\n";
    assert_eq!(
        strv_split_newlines_full(s, F::empty()).unwrap(),
        [
            "ID_VENDOR=QEMU",
            "ID_VENDOR_ENC=QEMUx20x20",
            "ID_MODEL_ENC=QEMUx20HARDDISKx20"
        ]
    );
    assert_eq!(
        strv_split_newlines_full(s, F::RETAIN_ESCAPE).unwrap(),
        [
            "ID_VENDOR=QEMU",
            "ID_VENDOR_ENC=QEMU\\x20\\x20",
            "ID_MODEL_ENC=QEMU\\x20HARDDISK\\x20"
        ]
    );
}

#[test]
fn strv_overlap_needs_one_common_entry() {
    assert!(strv_overlap(&MULTIPLE, &["two"]));
    assert!(!strv_overlap(&MULTIPLE, &["four", "five", "six"]));
}

#[test]
fn duplicates_are_removed() {
    let fruit = [
        "durian",
        "apple",
        "citrus",
        "CAPITAL LETTERS FIRST",
        "banana",
    ];
    let sorted = [
        "CAPITAL LETTERS FIRST",
        "apple",
        "banana",
        "citrus",
        "durian",
    ];
    let one = |l: &[&str], expected: &[&str]| {
        let mut l = strv_new(l.iter().copied());
        strv_sort_uniq(&mut l);
        assert_eq!(l, expected);
    };
    one(&[], &[]);
    one(&["a", "a", "a", "a", "a"], &["a"]);
    one(&["a", "a", "a", "a", "b"], &["a", "b"]);
    one(&["b", "a", "a", "a", "a"], &["a", "b"]);
    one(&["a", "a", "b", "a", "b"], &["a", "b"]);
    one(&fruit.repeat(3), &sorted);

    let mut l = strv_new(fruit.repeat(3));
    strv_uniq(&mut l);
    assert_eq!(l, fruit);

    assert!(strv_is_uniq(&NONE));
    assert!(strv_is_uniq(&["foo"]));
    assert!(strv_is_uniq(&["foo", "bar"]));
    assert!(!strv_is_uniq(&["foo", "bar", "waldo", "bar", "piep"]));
}

#[test]
fn lists_are_extended() {
    let mut a = strv_new(["without", "suffix"]);
    strv_extend_strv_biconcat(&mut a, "prefix_", &["with", "suffix"], "_suffix");
    assert_eq!(
        a,
        [
            "without",
            "suffix",
            "prefix_with_suffix",
            "prefix_suffix_suffix"
        ]
    );

    let more = ["jkl", "mno", "abc", "pqr"];
    let mut a = strv_new(["abc", "def", "ghi"]);
    assert_eq!(strv_extend_strv(&mut a, &more, true), 3);
    assert_eq!(a, ["abc", "def", "ghi", "jkl", "mno", "pqr"]);
    let mut a = Vec::new();
    assert_eq!(strv_extend_strv(&mut a, &more, false), 4);
    assert_eq!(a, more);
}

#[test]
fn strv_remove_drops_every_occurrence() {
    let mut l = strv_new(["one", "two", "three", "two"]);
    strv_remove(&mut l, "nope");
    strv_remove(&mut l, "two");
    assert_eq!(l, ["one", "three"]);
}

#[test]
fn longer_lists_sort_last() {
    let four = ["one", "two", "three", "four"];
    assert_eq!(strv_compare(&MULTIPLE, &MULTIPLE), Ordering::Equal);
    assert_eq!(strv_compare(&NONE, &NONE), Ordering::Equal);
    assert_eq!(strv_compare(&MULTIPLE, &four), Ordering::Less);
    assert_eq!(strv_compare(&MULTIPLE, &NONE), Ordering::Greater);
}

#[test]
fn strv_shell_escape_escapes_each_entry() {
    let mut v = strv_new(["foo:bar", "bar,baz", "wal\\do"]);
    strv_shell_escape(&mut v, ",:");
    assert_eq!(v, ["foo\\:bar", "bar\\,baz", "wal\\\\do"]);
}

#[test]
fn strv_fnmatch_tells_which_pattern_matched() {
    assert!(!strv_fnmatch(&NONE, "a"));
    assert!(strv_fnmatch_or_empty(&NONE, "a", 0));
    let v = ["xxx", "*\\*", "yyy"];
    assert_eq!(strv_fnmatch_full(&v, "\\", 0), None);
    assert_eq!(strv_fnmatch_full(&v, "\\", libc::FNM_NOESCAPE), Some(1));
}

#[test]
fn pairs_are_searched_from_the_end() {
    let pairs = ["a", "1", "b", "2", "a", "3"];
    assert_eq!(strv_env_pairs_get(&pairs, "a"), Some("3"));
    assert_eq!(strv_env_pairs_get(&pairs, "1"), None);

    let haystack = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
    let one = |needles: &[&str], expected| {
        assert_eq!(strv_find_first_field(needles, &haystack), expected)
    };
    one(&[], None);
    one(&["k", "l", "m", "d", "b"], None);
    one(&["k", "l", "m", "d", "a", "c"], Some("b"));
    one(&["k", "l", "m", "d", "c", "a"], Some("d"));
    one(&["i", "k", "l", "m", "d", "c", "a", "b"], Some("j"));
}

#[test]
fn strv_rebreak_lines_breaks_at_whitespace() {
    let one = |l: &[&str], width, expected: &[&str]| {
        assert_eq!(strv_rebreak_lines(l, width).unwrap(), expected, "{l:?}");
    };
    for l in [&[][..], &[""], &["", ""], &["foo"], &["foo", "bar"]] {
        one(l, usize::MAX, l);
    }
    one(
        &["Foo fOo foO FOo", "bar Bar bAr baR BAr"],
        10,
        &["Foo fOo", "foO FOo", "bar Bar", "bAr baR", "BAr"],
    );
    one(
        &[
            "           foo               ",
            "             foo bar               waldo quux         ",
        ],
        10,
        &["           foo", "             foo", "bar", "waldo quux"],
    );
    one(
        &["            ", "\tfoo bar\t", "FOO\tBAR"],
        10,
        &["", "\tfoo", "bar", "FOO", "BAR"],
    );
    // Newlines always break the line.
    one(&["foo\n"], 10, &["foo"]);
    one(&["foo\n   "], 10, &["foo"]);
    one(&["foo\nbar"], 10, &["foo", "bar"]);
    one(&["foo   \n   bar   \n"], 10, &["foo", "   bar"]);
    one(&["foo\n\nbar"], 10, &["foo", "", "bar"]);
    one(&["foo\r\nbar\r\n"], 10, &["foo", "bar"]);
    one(
        &["hello world\nfoo bar baz quux waldo"],
        10,
        &["hello", "world", "foo bar", "baz quux", "waldo"],
    );

    for width in 1..100 {
        let a =
            strv_rebreak_lines(&["foobar waldo waldo quux piep\tschnurz    pimm"], width).unwrap();
        assert_eq!(
            strv_rebreak_lines(&a, width).unwrap(),
            a,
            "a second time changes nothing"
        );
    }
}

#[test]
fn strv_find_closest_prefers_prefixes_over_typos() {
    let l = ["aaa", "aaaa", "bbb", "ccc"];
    for (name, expected) in [
        ("a", "aaa"),
        ("aa", "aaa"),
        ("aaa", "aaa"),
        ("aaaa", "aaaa"),
        ("b", "bbb"),
        ("bb", "bbb"),
        ("bbb", "bbb"),
        ("c", "ccc"),
        ("cc", "ccc"),
        ("ccc", "ccc"),
        ("aab", "aaa"),
        ("abb", "bbb"),
        ("cbc", "ccc"),
        ("aax", "aaa"),
        ("bbbb", "bbb"),
        ("cbbb", "bbb"),
        ("bbbx", "bbb"),
    ] {
        assert_eq!(strv_find_closest(&l, name), Some(expected));
    }
    assert_eq!(strv_find_closest(&l, "sfajosajfosdjaofjdsaf"), None);
}

#[test]
fn strv_equal_ignore_order_ignores_repetitions_too() {
    let one = |a: &[&str], b: &[&str], expected| {
        assert_eq!(strv_equal_ignore_order(a, b), expected, "{a:?} {b:?}");
        assert_eq!(strv_equal_ignore_order(b, a), expected, "{b:?} {a:?}");
    };
    one(&[], &[], true);
    one(&["foo"], &[], false);
    one(&["foo"], &["foo"], true);
    one(&["foo"], &["foo", "bar"], false);
    one(&["foo", "bar"], &["foo", "bar"], true);
    one(&["bar", "foo"], &["foo", "bar"], true);
    one(&["bar", "foo"], &["foo", "bar", "quux"], false);
    one(&["bar", "foo", "quux"], &["quux", "foo", "bar"], true);
    one(&["bar", "foo"], &["bar", "foo", "bar", "foo", "foo"], true);
}

#[test]
fn strv_filter_prefix_keeps_the_order() {
    let base = ["foo", "bar", "baz", "foox", "zzz", "farb", "foerb"];
    assert_eq!(strv_filter_prefix(&base, "fo"), ["foo", "foox", "foerb"]);
    assert_eq!(strv_filter_prefix(&base, ""), base);
    assert_eq!(strv_filter_prefix(&base, "z"), ["zzz"]);
    assert_eq!(strv_filter_prefix(&base, "zzz"), ["zzz"]);
}

#[test]
fn affix_sets_return_what_is_left() {
    use crate::string_util::{endswith_set, startswith_set};
    assert_eq!(startswith_set("foo", &["bar", "baz", "waldo"]), None);
    assert_eq!(startswith_set("abc", &["ax", "abx", "abcx"]), None);
    assert_eq!(startswith_set("abc", &["ax", "ab", "abc"]), Some("c"));
    assert_eq!(
        startswith_set("foobar", &["hhh", "kkk", "foo", "zzz"]),
        Some("bar")
    );
    assert_eq!(
        startswith_set("foobar", &["hhh", "kkk", "", "zzz"]),
        Some("foobar")
    );
    assert_eq!(startswith_set("", &["hhh", "kkk", "zzz", ""]), Some(""));

    assert_eq!(
        endswith_set("waldo", &["xxx", "yyy", "ldo", "zzz"]),
        Some("wa")
    );
    assert_eq!(endswith_set("waldo", &["xxx", "yyy", "zzz"]), None);
    assert_eq!(endswith_set("waldo", &["w", "o", "ldo"]), Some("wald"));
    assert_eq!(
        endswith_set("waldo", &["knurz", "", "waldo"]),
        Some("waldo")
    );
}
