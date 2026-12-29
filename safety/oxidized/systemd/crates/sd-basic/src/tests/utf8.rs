use super::*;

/// Invalid sequences: truncated, a surrogate, overlong, noncharacters and the obsolete long forms.
const INVALID: &[&[u8]] = &[
    b"\x80",
    b"\xe1\x84",
    b"\xed\xa0\x80",
    b"\xc0\xaf",
    "\u{fdd0}".as_bytes(),
    "\u{fffe}".as_bytes(),
    b"\xf8\x88\x80\x80\x80",
    b"\xfc\x84\x80\x80\x80\x80",
];

#[test]
fn printable_text_has_no_control_characters() {
    for s in ["ascii is valid\tunicode", "™", "ąę", "\n", "\t"] {
        assert!(utf8_is_printable(s), "{s:?}");
    }
    assert!(!utf8_is_printable(b"\xe1\x84"));
    assert!(!utf8_is_printable("\r"));
    assert!(!utf8_is_printable_newline("a\nb", false));
}

#[test]
fn validity() {
    assert!(utf8_is_valid("ascii is valid unicode"));
    assert!(!utf8_is_valid("ascii is valid unicode\0"));
    for n in 0..5 {
        assert_eq!(
            utf8_is_valid(&"™\0".as_bytes()[..n.min(4)]),
            n == 0 || n == 3
        );
    }
    for s in INVALID {
        assert!(!utf8_is_valid(s), "{s:x?}");
        assert_eq!(utf8_char_console_width(s), Err(Errno::EINVAL));
        assert_eq!(utf8_console_width(s), None);
        assert_eq!(utf8_n_codepoints(s), None);
    }
    assert!(ascii_is_valid("alsdjf\t\x0bbarr\nba z"));
    assert!(!ascii_is_valid("alsdjf\t\x0bbarr\nba z\0"));
    assert!(!ascii_is_valid("™"));
    assert!(!ascii_is_valid(b"\xe1\x84"));
}

#[test]
fn conversion_to_ascii() {
    for (s, expected) in [
        ("asdf", "asdf"),
        ("dąb", "d*b"),
        ("żęśłą óźń", "***** ***"),
        ("™", "*"),
        ("®", "*"),
        ("", ""),
        (" ", " "),
        ("\t", "\t"),
        ("串", "*"),
        ("…👊🔪💐…", "*****"),
    ] {
        assert_eq!(utf8_to_ascii(s, '*').unwrap(), expected);
    }
    assert_eq!(utf8_to_ascii(b"\xe2\x84", '*'), Err(Errno::EINVAL));
    assert_eq!(utf8_to_ascii(b"\xe2", '*'), Err(Errno::EINVAL));
}

#[test]
fn length_of_the_first_character() {
    let tm = "™ ".as_bytes();
    assert_eq!(
        [1, 2, 3, 4].map(|n| utf8_encoded_valid_unichar(&tm[..n]).ok()),
        [None, None, Some(3), Some(3)]
    );
    let reg = "® ".as_bytes();
    assert_eq!(
        [1, 2, 3].map(|n| utf8_encoded_valid_unichar(&reg[..n]).ok()),
        [None, Some(2), Some(2)]
    );
    assert_eq!(utf8_encoded_valid_unichar(b"a"), Ok(1));
    assert_eq!(
        utf8_encoded_valid_unichar(b"\xe1\x84\xe1\x84"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn escaping_gives_valid_text() {
    assert_eq!(utf8_escape_invalid("goo goo goo"), "goo goo goo");
    assert_eq!(
        utf8_escape_invalid(b"\xe1\x84\xe1\x84"),
        "\u{fffd}".repeat(4)
    );
    assert_eq!(utf8_escape_non_printable(b"\xe1\x84"), "\u{fffd}\u{fffd}");
    assert_eq!(
        utf8_escape_non_printable("\x01 \x019\x10\x07"),
        "\\x01 \\x019\\x10\\x07"
    );
    assert_eq!(utf8_escape_non_printable("ąę\n가"), "ąę\n가");
    assert_eq!(
        utf8_escape_non_printable_full("\x01\x01\x01", 80, true),
        "\\x01\\x01\\x01…"
    );
}

#[test]
fn escaped_text_fits_the_width() {
    for s in [&b"goo goo goo"[..], b"\x01 \x019\x10\x07", b"\xef\xbf0\x13"] {
        for cw in 0..22 {
            let p = utf8_escape_non_printable_full(s, cw, false);
            assert!(utf8_console_width(&p).unwrap() <= cw);
            let q = utf8_escape_non_printable_full(s, cw, true);
            assert!(utf8_console_width(&q).unwrap() <= cw);
            assert!(cw == 0 || q.ends_with('…'));
        }
    }
}

#[test]
fn utf16_round_trip() {
    let units = [
        b'a' as u16,
        0xd800,
        b'b' as u16,
        0xdc00,
        b'c' as u16,
        0xd801,
        0xdc37,
    ];
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let text = "abc\u{10437}";
    assert_eq!(utf16_to_utf8(&bytes), text);
    for s in [text, "abc", "zażółcić gęślą jaźń", "串", "", "…👊🔪💐…"] {
        let bytes: Vec<u8> = utf8_to_utf16(s)
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(utf16_to_utf8(&bytes), s);
    }
    let raw = |b: u8| b as std::ffi::c_char as u16;
    assert_eq!(
        utf8_to_utf16(b"a\xffb\xc3\xa4\xe4"),
        [0x61, raw(0xff), 0x62, 0xe4, raw(0xe4)]
    );
    #[cfg(target_arch = "x86_64")]
    assert_eq!(raw(0xe4), 0xffe4);
}

#[test]
fn counting() {
    for (s, codepoints, width) in [
        ("abc", 3, 3),
        ("zażółcić gęślą jaźń", 19, 19),
        ("串", 1, 2),
        ("", 0, 0),
        ("…👊🔪💐…", 5, 8),
        ("\t", 1, 8),
    ] {
        assert_eq!(utf8_n_codepoints(s), Some(codepoints));
        assert_eq!(utf8_console_width(s), Some(width));
    }
    for (s, last) in [
        ("", 0),
        ("a", 1),
        ("ä", 2),
        ("👊", 4),
        ("koffa", 1),
        ("koffä", 2),
        ("koff👊", 4),
    ] {
        assert_eq!(utf8_last_length(s), last);
    }
}

/// `src/test/test-gunicode.c`. The cats are wide, but upstream gets this wrong, and so do we.
#[test]
fn wide_characters() {
    assert!(
        "abX_…ąęµ!😼😿🙀😸😻"
            .chars()
            .all(|c| !unichar_iswide(c.into()))
    );
    assert!("🐱／￥".chars().all(|c| unichar_iswide(c.into())));
}
