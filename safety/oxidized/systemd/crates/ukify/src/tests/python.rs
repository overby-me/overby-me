use super::*;

/// `test_shell_join()` of upstream, and what Python makes of more of it
#[test]
fn shell() {
    let join = |words: &[&str]| shell_join(&words.iter().map(Into::into).collect::<Vec<_>>());
    assert_eq!(join(&["a", "b", " "]), "a b ' '");
    assert_eq!(join(&["", "--x=/y", "it's"]), "'' --x=/y 'it'\"'\"'s'");
}

#[test]
fn representations() {
    for (text, expected) in [
        ("plain", r"'plain'"),
        ("it's", r#""it's""#),
        ("both ' and \"", r#"'both \' and "'"#),
        ("\\ \n\r\t\0\x7f", r"'\\ \n\r\t\x00\x7f'"),
        ("ä 😖", "'ä 😖'"),
        ("\u{85}\u{200b}\u{a0}\u{e000}", r"'\x85\u200b\xa0\ue000'"),
        ("\u{f0000}", r"'\U000f0000'"),
        // Only what comes with another character
        ("a\u{301}", "'a\u{301}'"),
    ] {
        assert_eq!(repr(text), expected);
    }
    assert_eq!(repr_os(OsStr::from_bytes(b"a\xff'")), r#""a\udcff'""#);
    assert_eq!(repr_bytes(b"a'\0\xff"), r#"b"a'\x00\xff""#);
    for (number, expected) in [
        (1.0, "1.0"),
        (-0.5, "-0.5"),
        (1e15, "1000000000000000.0"),
        (1e16, "1e+16"),
        (1.5e-5, "1.5e-05"),
        (0.0001, "0.0001"),
        (1.25e300, "1.25e+300"),
    ] {
        assert_eq!(repr_float(number), expected);
    }
}

#[test]
fn lines() {
    assert_eq!(
        splitlines("a\r\nb\rc\n\nd\u{2028}e\x1ff", false),
        ["a", "b", "c", "", "d", "e\x1ff"]
    );
    assert_eq!(splitlines("a\r\n\nb\n", true), ["a\r\n", "\n", "b\n"]);
    assert!(splitlines("", false).is_empty());
}

#[test]
fn paths() {
    for (given, expected) in [
        ("///ARG2", "/ARG2"),
        ("//x/./y//", "//x/y"),
        ("TOOLZ///", "TOOLZ"),
        ("", "."),
        ("./a/../b", "a/../b"),
        ("/", "/"),
    ] {
        assert_eq!(path(given).as_os_str(), expected);
    }
}

#[test]
fn numbers() {
    for (text, expected) in [
        (" 1_000 ", Some(1000)),
        ("-7", Some(-7)),
        ("+7", Some(7)),
        ("--7", None),
        ("_1", None),
        ("1__0", None),
        ("", None),
        ("0x10", None),
    ] {
        assert_eq!(int(text, 10), expected, "{text}");
    }
}

#[test]
fn decoding() {
    for (data, expected) in [
        (&b"a\xff"[..], "byte 0xff in position 1: invalid start byte"),
        (
            b"\xc3(",
            "byte 0xc3 in position 0: invalid continuation byte",
        ),
        (b"\xe2\x82", "bytes in position 0-1: unexpected end of data"),
        (
            b"\xe2\x82a",
            "bytes in position 0-1: invalid continuation byte",
        ),
    ] {
        let e = decode(data).unwrap_err();
        assert_eq!(e.message, format!("'utf-8' codec can't decode {expected}"));
    }
}
