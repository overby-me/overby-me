use super::*;

const SPECIAL: &[u8] = b"abc\\\"\x08\x0c\n\r\t\x0b\x07\x03\x7f\x9c\xcb";

#[test]
fn cescape_covers_special_characters() {
    assert_eq!(
        cescape(SPECIAL),
        "abc\\\\\\\"\\b\\f\\n\\r\\t\\v\\a\\003\\177\\234\\313"
    );
}

#[test]
fn xescape_covers_special_characters() {
    assert_eq!(
        xescape(SPECIAL, ""),
        "abc\\x5c\"\\x08\\x0c\\x0a\\x0d\\x09\\x0b\\x07\\x03\\x7f\\x9c\\xcb"
    );
}

/// Every width gives a prefix of the full text, cut between characters, with dots.
#[test]
fn xescape_full_fits_any_width() {
    for eight_bit in [false, true] {
        let (flags, full): (_, &[u8]) = if eight_bit {
            (
                XEscapeFlags::EIGHT_BIT,
                b"abc\\x5c\"\\x08\\x0c\\x0a\\x0d\\x09\\x0b\\x07\\x03\x7f\x9c\xcb",
            )
        } else {
            (
                XEscapeFlags::empty(),
                b"abc\\x5c\"\\x08\\x0c\\x0a\\x0d\\x09\\x0b\\x07\\x03\\x7f\\x9c\\xcb",
            )
        };
        for width in 0..60 {
            let t = xescape_full(SPECIAL, "b", width, flags);
            assert!(t.len() <= width);
            let forced = xescape_full(SPECIAL, "b", width, flags | XEscapeFlags::FORCE_ELLIPSIS);
            assert!(forced.len() <= width);
            assert!(forced.ends_with(&b"..."[..width.min(3)]));
        }
        assert_eq!(xescape_full(SPECIAL, "", usize::MAX, flags), full);
        for width in 0..full.len() {
            let t = xescape_full(SPECIAL, "", width, flags);
            let dots = width.min(3);
            assert!(t.len() <= width && t.ends_with(&b"..."[..dots]));
            assert!(full.starts_with(&t[..t.len() - dots]));
        }
    }
    assert_eq!(
        xescape_full("\x01\x01\x01", "", 80, XEscapeFlags::FORCE_ELLIPSIS),
        b"\\x01\\x01\\x01..."
    );
}

#[test]
fn cunescape_refuses_or_keeps_what_it_does_not_know() {
    use UnescapeFlags as F;
    let one = |s: &str, flags, expected: Option<&[u8]>| {
        assert_eq!(
            cunescape_bytes(s, flags).ok().as_deref(),
            expected,
            "{s} {flags:?}"
        );
    };
    one(
        "abc\\\\\\\"\\b\\f\\a\\n\\r\\t\\v\\003\\177\\234\\313\\000\\x00",
        F::empty(),
        None,
    );
    one(
        "abc\\\\\\\"\\b\\f\\a\\n\\r\\t\\v\\003\\177\\234\\313\\000\\x00",
        F::RELAX,
        Some(&b"abc\x5c\x22\x08\x0c\x07\x0a\x0d\x09\x0b\x03\x7f\x9c\xcb\x5c000\x5cx00"[..]),
    );
    one("\\x0", F::empty(), None);
    one("\\x0", F::RELAX, Some("\\x0".as_bytes()));
    one("\\x", F::empty(), None);
    one("\\x", F::RELAX, Some("\\x".as_bytes()));
    one("\\", F::empty(), None);
    one("\\", F::RELAX, Some("\\".as_bytes()));
    one("\\11", F::empty(), None);
    one("\\11", F::RELAX, Some("\\11".as_bytes()));
    one("\\1", F::empty(), None);
    one("\\1", F::RELAX, Some("\\1".as_bytes()));
    one("\\u0000", F::empty(), None);
    one(
        "\\u00DF\\U000000df\\u03a0\\U00000041",
        F::RELAX,
        Some("ßßΠA".as_bytes()),
    );
    one("\\ud800", F::empty(), None);
    one("\\udfff", F::empty(), None);
    assert!(cunescape_bytes("\\ud7ff", F::empty()).is_ok());
    assert!(cunescape_bytes("\\ue000", F::empty()).is_ok());
    assert!(cunescape_bytes("\\ufffe", F::empty()).is_ok());
    one("\\073", F::empty(), Some(";".as_bytes()));
    one("A=A\\\\x0aB", F::empty(), Some("A=A\\x0aB".as_bytes()));
    one("A=A\\\\x0aB", F::RELAX, Some("A=A\\x0aB".as_bytes()));
    one("\\x00\\x00\\x00", F::ACCEPT_NUL, Some(&[0; 3]));
    one("\\u0000\\u0000\\u0000", F::ACCEPT_NUL, Some(&[0; 3]));
    one(
        "\\U00000000\\U00000000\\U00000000",
        F::ACCEPT_NUL,
        Some(&[0; 3]),
    );
    one("\\000\\000\\000", F::ACCEPT_NUL, Some(&[0; 3]));
}

#[test]
fn shell_escape_vectors() {
    assert_eq!(shell_escape("", ""), "");
    assert_eq!(shell_escape("\\", ""), "\\\\");
    assert_eq!(shell_escape("foobar", ""), "foobar");
    assert_eq!(shell_escape("foobar", "o"), "f\\o\\obar");
    assert_eq!(shell_escape("foo:bar,baz", ",:"), "foo\\:bar\\,baz");
    assert_eq!(shell_escape("foo\nbar\nbaz", ",:"), "foo\\nbar\\nbaz");
}

#[test]
fn shell_maybe_quote_vectors() {
    use ShellEscapeFlags as F;
    assert_eq!(shell_maybe_quote("", F::empty()), "");
    assert_eq!(shell_maybe_quote("", F::EMPTY), "\"\"");
    assert_eq!(shell_maybe_quote("", F::POSIX), "");
    assert_eq!(shell_maybe_quote("", F::POSIX | F::EMPTY), "\"\"");
    assert_eq!(shell_maybe_quote("\\", F::empty()), "\"\\\\\"");
    assert_eq!(shell_maybe_quote("\\", F::POSIX), "$'\\\\'");
    assert_eq!(shell_maybe_quote("\"", F::empty()), "\"\\\"\"");
    assert_eq!(shell_maybe_quote("\"", F::POSIX), "$'\"'");
    assert_eq!(shell_maybe_quote("foobar", F::empty()), "foobar");
    assert_eq!(shell_maybe_quote("foobar", F::POSIX), "foobar");
    assert_eq!(shell_maybe_quote("foo bar", F::empty()), "\"foo bar\"");
    assert_eq!(shell_maybe_quote("foo bar", F::POSIX), "$'foo bar'");
    assert_eq!(shell_maybe_quote("foo\tbar", F::empty()), "\"foo\\tbar\"");
    assert_eq!(shell_maybe_quote("foo\tbar", F::POSIX), "$'foo\\tbar'");
    assert_eq!(shell_maybe_quote("foo\nbar", F::empty()), "\"foo\\nbar\"");
    assert_eq!(shell_maybe_quote("foo\nbar", F::POSIX), "$'foo\\nbar'");
    assert_eq!(
        shell_maybe_quote("foo \"bar\" waldo", F::empty()),
        "\"foo \\\"bar\\\" waldo\""
    );
    assert_eq!(
        shell_maybe_quote("foo \"bar\" waldo", F::POSIX),
        "$'foo \"bar\" waldo'"
    );
    assert_eq!(shell_maybe_quote("foo$bar", F::empty()), "\"foo\\$bar\"");
    assert_eq!(shell_maybe_quote("foo$bar", F::EMPTY), "\"foo\\$bar\"");
    assert_eq!(shell_maybe_quote("foo$bar", F::POSIX), "$'foo$bar'");
    assert_eq!(
        shell_maybe_quote("foo$bar", F::POSIX | F::EMPTY),
        "$'foo$bar'"
    );
    assert_eq!(shell_maybe_quote("foo!bar", F::empty()), "\"foo!bar\"");
    assert_eq!(shell_maybe_quote("foo!bar", F::POSIX), "$'foo!bar'");
    assert_eq!(shell_maybe_quote("a\nb\x01", F::empty()), "\"a\\nb\\001\"");
    assert_eq!(shell_maybe_quote("a\nb\x01", F::POSIX), "$'a\\nb\\001'");
    assert_eq!(shell_maybe_quote("głąb", F::empty()), "głąb");
    assert_eq!(shell_maybe_quote("głąb", F::POSIX), "głąb");
    assert_eq!(
        shell_maybe_quote("głąb\x02\x03", F::empty()),
        "\"głąb\\002\\003\""
    );
    assert_eq!(
        shell_maybe_quote("głąb\x02\x03", F::POSIX),
        "$'głąb\\002\\003'"
    );
    assert_eq!(
        shell_maybe_quote("głąb\x02\x03rząd", F::empty()),
        "\"głąb\\002\\003rząd\""
    );
    assert_eq!(
        shell_maybe_quote("głąb\x02\x03rząd", F::POSIX),
        "$'głąb\\002\\003rząd'"
    );
    assert_eq!(shell_maybe_quote(b"\xa8\xe8", F::empty()), "\"\\250\\350\"");
    assert_eq!(shell_maybe_quote(b"\xa8\xe8", F::POSIX), "$'\\250\\350'");
}

#[test]
fn quote_command_line_vectors() {
    assert_eq!(
        quote_command_line(&["true", "true"], ShellEscapeFlags::empty()),
        "true true"
    );
    assert_eq!(
        quote_command_line(&["true", "with a space"], ShellEscapeFlags::empty()),
        "true \"with a space\""
    );
    assert_eq!(
        quote_command_line(&["true", "with a 'quote'"], ShellEscapeFlags::empty()),
        "true \"with a 'quote'\""
    );
    assert_eq!(
        quote_command_line(&["true", "with a \"quote\""], ShellEscapeFlags::empty()),
        "true \"with a \\\"quote\\\"\"",
    );
    assert_eq!(
        quote_command_line(&["true", "$dollar"], ShellEscapeFlags::empty()),
        "true \"\\$dollar\""
    );
}

#[test]
fn octescape_vectors() {
    assert_eq!(octescape(""), "");
    assert_eq!(octescape("foo"), "foo");
    assert_eq!(octescape("\"\\\""), "\\042\\134\\042");
    assert_eq!(octescape(b"S\x8b\x92"), "S\\213\\222");
}

#[test]
fn decescape_vectors() {
    assert_eq!(decescape("foo", ""), "foo");
    assert_eq!(decescape("foo", "f"), "\\102oo");
    assert_eq!(decescape("foo", "o"), "f\\111\\111");
    assert_eq!(
        decescape("go\"bb\\ledyg\x03ook\r\n", ""),
        "go\\034bb\\092ledyg\\003ook\\013\\010"
    );
    assert_eq!(
        decescape(b"\x5cxff\xfff", "f"),
        "\\092x\\102\\102\\255\\102"
    );
    assert_eq!(decescape("all", "all"), "\\097\\108\\108");
}
