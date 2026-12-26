use super::*;

#[test]
fn digits_and_characters_convert_both_ways() {
    fn check(chars: &[u8], digit: fn(u8) -> u8, value: fn(u8) -> Option<u8>) {
        for (i, c) in chars.iter().enumerate() {
            assert_eq!(digit(i as u8), *c);
            assert_eq!(value(*c), Some(i as u8));
        }
        for c in [b'=', b' ', 0, 0xff] {
            assert_eq!(value(c), None);
        }
    }
    check(b"01234567", octchar, unoctchar);
    check(b"0123456789", decchar, undecchar);
    check(b"0123456789abcdef", hexchar, unhexchar);
    check(
        b"0123456789ABCDEFGHIJKLMNOPQRSTUV",
        base32hexchar,
        unbase32hexchar,
    );
    let base64 = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    check(base64, base64char, unbase64char);
    check(
        &[&base64[..62], b"-_"].concat(),
        urlsafe_base64char,
        unbase64char,
    );
    assert_eq!(unhexchar(b'A'), Some(10));
    assert_eq!(unbase32hexchar(b'a'), None);
}

#[test]
fn hex_digits_may_have_whitespace_in_between() {
    for (s, hex) in [("", ""), ("foo", "666f6f")] {
        assert_eq!(hexmem(s), hex);
        assert_eq!(unhexmem(hex).unwrap(), s.as_bytes());
    }
    let hex = "efa2149213";
    for s in [hex, "  e f   a\n 2\r  14\n\r\t9\t2 \n1\r3 \r\r\t"] {
        assert_eq!(hexmem(unhexmem(s).unwrap()), hex);
    }
    assert_eq!(unhexmem("   \n \t\r   \t\t \n\n\n"), Ok(vec![]));
    assert_eq!(unhexmem("efa214921o"), Err(Errno::EINVAL));
    assert_eq!(unhexmem(&hex[1..]), Err(Errno::EPIPE));
}

/// https://tools.ietf.org/html/rfc4648#section-10
#[test]
fn base32hex_with_and_without_padding() {
    for (s, padded) in [
        ("", ""),
        ("f", "CO======"),
        ("fo", "CPNG===="),
        ("foo", "CPNMU==="),
        ("foob", "CPNMUOG="),
        ("fooba", "CPNMUOJ1"),
        ("foobar", "CPNMUOJ1E8======"),
    ] {
        let bare = padded.trim_end_matches('=');
        assert_eq!(base32hexmem(s, true), padded);
        assert_eq!(base32hexmem(s, false), bare);
        assert_eq!(unbase32hexmem(padded, true).unwrap(), s.as_bytes());
        assert_eq!(unbase32hexmem(bare, false).unwrap(), s.as_bytes());
    }
    for (padding, invalid) in [
        (
            true,
            &[
                "A", "A=======", "AAA=====", "AAAAAA==", "AB======", "AAAB====", "AAAAB===",
                "AAAAAAB=", "XPNMUOJ1", "CXNMUOJ1", "CPXMUOJ1", "CPNXUOJ1", "CPNMXOJ1", "CPNMUXJ1",
                "CPNMUOX1", "CPNMUOJX",
            ][..],
        ),
        (
            false,
            &[
                "CPNMUOG=",
                "CPNMUOJ1E8======",
                "A",
                "AAA",
                "AAAAAA",
                "AB",
                "AAAB",
                "AAAAB",
                "AAAAAAB",
            ][..],
        ),
    ] {
        for s in invalid {
            assert_eq!(unbase32hexmem(s, padding), Err(Errno::EINVAL), "{s}");
        }
    }
}

/// https://tools.ietf.org/html/rfc4648#section-10
#[test]
fn base64_vectors() {
    for (s, encoded) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(base64mem(s), encoded);
        assert_eq!(unbase64mem(encoded).unwrap(), s.as_bytes());
    }
    for (s, decoded) in [
        (" ", ""),
        (" \n\r ", ""),
        ("    Zg\n==       ", "f"),
        (" Zm 8=\r", "fo"),
        ("  Zm9\n\r\r\nv   ", "foo"),
        (" Z m9vYg==\n\r", "foob"),
        (" Zm 9vYmE=   ", "fooba"),
        ("   Z m9v    YmFy   ", "foobar"),
    ] {
        assert_eq!(unbase64mem(s).unwrap(), decoded.as_bytes(), "{s:?}");
    }
    for (s, e) in [
        ("A", Errno::EPIPE),
        ("A====", Errno::EINVAL),
        ("AAB==", Errno::EINVAL),
        (" A A A B = ", Errno::EINVAL),
        (" Z m 8 = q u u x ", Errno::ENAMETOOLONG),
    ] {
        assert_eq!(unbase64mem(s), Err(e), "{s:?}");
    }
}

#[test]
fn base64_lines_break_after_the_given_number_of_characters() {
    let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
    for n in [0, 1, 2, 3, 100, 999, 1000] {
        for m in [1, 2, 3, 4, 5, 64, 76, 1332, 1336, 5000] {
            let encoded = base64mem_full(&data[..n], Some(m));
            assert_eq!(unbase64mem(&encoded).unwrap(), data[..n]);
            for (i, c) in encoded.bytes().enumerate() {
                assert_eq!(c == b'\n', i % (m + 1) == m);
            }
        }
    }
}

#[test]
fn base64_append_wraps_and_indents() {
    let mut buf = String::new();
    let mut one = |s: &str, expected: &str| {
        base64_append(&mut buf, s, 8, 12);
        assert_eq!(buf, expected);
    };
    one("", "");
    one("f", "Zg==");
    one("fo", "Zg== Zm8=");
    one("foo", "Zg== Zm8=\n        Zm9v");
    one(
        "foob",
        "Zg== Zm8=\n        Zm9v\n        Zm9v\n        Yg==",
    );

    let hoge = "hogehogehogehoge";
    for (prefix, s, expected) in [
        (hoge, "", hoge),
        (hoge, "f", "hogehogehogehoge\n        Zg=="),
        (
            hoge,
            "foobar",
            "hogehogehogehoge\n        Zm9v\n        YmFy",
        ),
        (
            "aaa",
            "foobarfoobarfoobar",
            "aaa Zm9vYmFy\n    Zm9vYmFy\n    Zm9vYmFy",
        ),
    ] {
        let mut buf = String::from(prefix);
        base64_append(&mut buf, s, 8, 12);
        assert_eq!(buf, expected);
    }
}

#[test]
fn hexdump_shows_sixteen_bytes_per_line() {
    assert_eq!(hexdump(""), "");
    assert_eq!(
        hexdump("f\nobar\0"),
        format!("0000  66 0a 6f 62 61 72 00 {:29}f.obar.{:9}\n", "", "")
    );
    assert_eq!(
        hexdump("xxxxxxxxxxxxxxxxxxxxyz"),
        format!(
            "0000  {0} {0} xxxxxxxxxxxxxxxx\n0010  78 78 78 78 79 7a {1:32}xxxxyz{1:10}\n",
            "78 ".repeat(8),
            ""
        )
    );
}

#[test]
fn both_base64_alphabets_are_decoded() {
    let regular = "zKFyIq7aZn4EpuCCmpcF9jPgD8JFE1g/xfT0Mas8X4M0WycyigRsQ4IH4yysufus0AORQsuk3oeGhRC7t1tLyKD0Ih0VcYedv5+p8e6itqrIwzecu98+rNyUVDhWBzS0PMwxEw==";
    let plain = unbase64mem(regular).unwrap();
    assert_eq!(base64mem(&plain), regular);
    assert_eq!(
        unbase64mem(regular.replace('/', "_").replace('+', "-")).unwrap(),
        plain
    );
}
