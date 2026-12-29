use super::*;

#[test]
fn numbers() {
    for (field, n) in [
        (&b"0000644\0"[..], 0o644),
        (b"    644 ", 0o644),
        (b"        ", 0),
        (b"-7      ", -7),
        (b"128     ", 0o12),
        (b"777777777777", 0o777_777_777_777),
        (b"\x80\0\0\0\0\0\0\0\0\0\x01\x00", 256),
        (b"\x80\0\0\0\x80\0\0\0\0\0\0\0", i64::MAX),
        (b"\x80\0\0\0\0\0\x01\0", 256),
        (b"\xff\xff\xff\xff\xff\xff\xff\xfe", -2),
        (b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xfe", -2),
        (b"\xff\xff\xff\0\xff\xff\xff\xff\xff\xff\xff\xfe", i64::MIN),
    ] {
        assert_eq!(header_number(field), n, "{field:x?}");
    }
    assert_eq!(number(b"99999999999999999999", 10), i64::MAX);
    assert_eq!(number(b" \t-99999999999999999999", 10), i64::MIN);
    assert!(is_number_field(b"  0644 \0") && is_number_field(b"        "));
    assert!(!is_number_field(b"0644\0x\0\0") && !is_number_field(b"9       "));
}

#[test]
fn times() {
    for (s, t) in [
        ("", Some((0, 0))),
        ("5", Some((5, 0))),
        ("-5.25", Some((-5, 250_000_000))),
        ("1.0000000019", Some((1, 1))),
        ("1.", Some((1, 0))),
        (".5", Some((0, 500_000_000))),
        ("1x", None),
        ("1.5x", None),
        ("9223372036854775808", None),
    ] {
        assert_eq!(pax_time(s.as_bytes()), t, "{s}");
    }
}

#[test]
fn encodings() {
    assert_eq!(base64_decode(b"Zm9v\nYmE="), b"fooba");
    assert_eq!(base64_decode(b"Zg"), b"f");
    assert_eq!(base64_decode(b"Z"), b"");
    assert_eq!(url_decode(b"a%41%4x%"), b"aA%4x%");
}

/// The length includes itself.
#[test]
fn heads_of_records() {
    let head = |s: &str, left| pax_record_head(s.as_bytes(), left);
    assert_eq!(head("8 a=bcd\n", 8), Ok((8, 2..3)));
    let bad = |s: &str, left, what: &str| {
        let e = head(s, left).unwrap_err();
        assert!(e.contains(what), "{s}: {e}");
    };
    bad("8 a=bcd\n", 7, "8 > 7");
    bad("8", 8, "overlarge attribute size");
    bad("x a=b\n", 8, "malformed attribute size");
    bad("999999999 a=b\n", 8, "size > 99999999");
    bad("5 =ab\n", 8, "empty name");
    bad("1 a=b\n", 8, "empty name");
    bad("5 abcdefg=", 20, "overlarge attribute name");
}
