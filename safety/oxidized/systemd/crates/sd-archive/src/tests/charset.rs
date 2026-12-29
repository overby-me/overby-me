use super::*;

/// Of upstream's `test_archive_string_conversion.c`: Form D, and what is made of it.
#[test]
fn form_c() {
    let same = ["", "abc", "日本", "\u{1ea4}", "한국"];
    for s in same {
        assert_eq!(compose(s).as_deref(), Some(s));
    }
    let cases = [
        ("A\u{300}", "\u{c0}"),
        ("e\u{301}x", "\u{e9}x"),
        ("A\u{302}\u{301}", "\u{1ea4}"),
        // The mark in between has another class, and stays.
        ("a\u{323}\u{302}", "\u{1ead}"),
        ("e\u{327}\u{301}", "\u{229}\u{301}"),
        ("\u{304b}\u{3099}", "\u{304c}"),
        ("\u{1112}\u{1161}\u{11ab}", "한"),
        ("\u{1112}x", "\u{1112}x"),
        ("\u{0db3}\u{0dca}", "\u{0db3}\u{0dca}"),
        ("\u{0dd9}\u{0dca}", "\u{0dda}"),
    ];
    for (d, c) in cases {
        assert_eq!(compose(d).as_deref(), Some(c), "{d:?}");
    }
    assert_eq!(
        compose(&format!(
            "a{}",
            "\u{5b0}\u{5b1}\u{5b2}\u{5b3}\u{5b4}\u{5b5}\u{5b6}\u{5b7}\u{5b8}\u{5b9}\u{5bb}"
        )),
        None
    );
}

#[test]
fn surrogates() {
    let utf8 = Charset::Utf8;
    let both = b"a\xed\xa0\xbd\xed\xb8\x80b";
    assert_eq!(utf8.encode(both).as_deref(), Some("a😀b".as_bytes()));
    assert_eq!(utf8.decode(both).as_deref(), Some("a😀b".as_bytes()));
    for bad in [
        &b"\xed\xa0\xbd"[..],
        b"\xed\xa0\xbdxxx",
        b"\xed\xb8\x80",
        b"\xc0\x80",
        b"\xff",
        b"x\xf0\x9f",
    ] {
        assert_eq!(utf8.encode(bad), None);
        assert_eq!(utf8.decode(bad), None);
    }
}

#[test]
fn other_character_sets() {
    let ascii = Charset::Other(c"ANSI_X3.4-1968".into());
    assert_eq!(ascii.decode(b"abc\0def").as_deref(), Some(&b"abc"[..]));
    assert_eq!(ascii.decode("\u{e9}".as_bytes()), None);
    assert_eq!(ascii.encode(b"\xe9"), None);
    // Those that glibc has modules for may not be there.
    let latin = Charset::Other(c"ISO-8859-1".into());
    if let Some(s) = latin.decode("e\u{301}".as_bytes()) {
        assert_eq!(s, b"\xe9");
        assert_eq!(latin.encode(b"\xe9").as_deref(), Some("é".as_bytes()));
        assert_eq!(latin.decode("日".as_bytes()), None);
    }
    let unknown = Charset::Other(c"NO-SUCH-THING".into());
    assert_eq!(unknown.encode(b"abc").as_deref(), Some(&b"abc"[..]));
    assert_eq!(unknown.encode(b"\xe9"), None);
}
