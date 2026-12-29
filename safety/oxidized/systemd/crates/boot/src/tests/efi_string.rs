//! `src/boot/test-efi-string.c`, case by case.
//!
//! What cannot be asked here: strings without a NUL that C must not read beyond, pointers that are returned, and NULL where a function takes no
//! `Option`. Upstream's cases for `memcpy()` and its siblings are gone, `core` brings its own. The formats of `printf()` are those of `core::fmt`
//! as well, so that of these only what is not C's remains, which is ours too.

use core::cmp::Ordering::{Equal, Greater, Less};

use super::*;
use crate::efi::*;

/// Upstream has each test once for `char` and once for `char16_t`.
macro_rules! both {
    ($s:ident => $body:expr) => {{
        #[allow(non_snake_case, reason = "it makes strings")]
        fn as_8(s: &str) -> Vec<u8> {
            s.bytes().collect()
        }
        fn as_16(s: &str) -> Vec<u16> {
            s.encode_utf16().collect()
        }
        {
            let $s = as_8;
            $body
        }
        {
            let $s = as_16;
            $body
        }
    }};
}

#[test]
fn test_strlen() {
    both!(s => {
        assert_eq!(strlen(&s("")), 0);
        assert_eq!(strlen(&s("1")), 1);
        assert_eq!(strlen(&s("11")), 2);
        assert_eq!(strlen(&s("123456789")), 9);
        assert_eq!(strlen(&s("12\x004")), 2);
    });
}

#[test]
fn test_strnlen() {
    both!(s => {
        assert_eq!(strnlen(&s(""), 10), 0);
        assert_eq!(strnlen(&s("1"), 10), 1);
        assert_eq!(strnlen(&s("11"), 1), 1);
        assert_eq!(strnlen(&s("123456789"), 7), 7);
        assert_eq!(strnlen(&s("12\x004"), 5), 2);
    });
}

#[test]
fn strsize16() {
    assert_eq!(u!("").size(), 2);
    assert_eq!(u!("1").size(), 4);
    assert_eq!(u!("11").size(), 6);
    assert_eq!(u!("123456789").size(), 20);
    assert_eq!(CString16::from_units(&[49, 50, 0, 52]).size(), 6);
}

#[test]
fn test_strtolower() {
    both!(s => {
        let mut x = s("\x001234abcDEF!\0zZ");
        strtolower(&mut x);
        assert_eq!(x, s("\x001234abcDEF!\0zZ"));
        x[0] = b'#'.into();
        strtolower(&mut x);
        assert_eq!(x, s("#1234abcdef!\0zZ"));
    });
}

#[test]
fn test_strncmp() {
    both!(s => {
        let cmp = |a: &str, b: &str, n| strncmp(Some(&s(a)), Some(&s(b)), n);
        assert_eq!(strncmp(None, Some(&s("")), 10), Less);
        assert_eq!(strncmp(Some(&s("")), None, 10), Greater);
        assert_eq!(strncmp::<u8>(None, None, 0), Equal);
        assert_eq!(strncmp::<u16>(None, None, 10), Equal);
        assert_eq!(cmp("", "", 0), Equal);
        assert_eq!(cmp("", "", 10), Equal);
        assert_eq!(cmp("abc", "abc", 2), Equal);
        assert_eq!(cmp("aBc", "aBc", 3), Equal);
        assert_eq!(cmp("aBC", "aBC", 4), Equal);
        assert_eq!(cmp("", "a", 0), Equal);
        assert_eq!(cmp("b", "a", 0), Equal);
        assert_eq!(cmp("", "a", 3), Less);
        assert_eq!(cmp("=", "=", 1), Equal);
        assert_eq!(cmp("A", "a", 1), Less);
        assert_eq!(cmp("a", "A", 2), Greater);
        assert_eq!(cmp("a", "Aa", 2), Greater);
        assert_eq!(cmp("12\x0034", "12345", 4), Less);
        assert_eq!(cmp("12\x0034", "12345", usize::MAX), Less);
        assert_eq!(cmp("abc\0def", "abc", usize::MAX), Equal);
        assert_eq!(cmp("abc\0def", "abcdef", usize::MAX), Less);
    });
    assert_eq!(strncmp(Some(&[u8::MIN]), Some(&[u8::MIN]), 1), Equal);
    assert_eq!(strncmp(Some(&[u8::MAX]), Some(&[u8::MAX]), 1), Equal);
    assert_eq!(strncmp(Some(&[u8::MIN]), Some(&[u8::MAX]), 1), Less);
    assert_eq!(strncmp(Some(&[u8::MAX]), Some(&[u8::MIN]), 1), Greater);
    assert_eq!(strncmp(Some(&[u16::MAX]), Some(&[u16::MAX]), 1), Equal);
    assert_eq!(strncmp(Some(&[0]), Some(&[u16::MAX]), 1), Less);
    assert_eq!(strncmp(Some(&[u16::MAX]), Some(&[0]), 1), Greater);
}

#[test]
fn test_strncasecmp() {
    both!(s => {
        let cmp = |a: &str, b: &str, n| strncasecmp(Some(&s(a)), Some(&s(b)), n);
        assert_eq!(strncasecmp(None, Some(&s("")), 10), Less);
        assert_eq!(strncasecmp(Some(&s("")), None, 10), Greater);
        assert_eq!(strncasecmp::<u8>(None, None, 0), Equal);
        assert_eq!(strncasecmp::<u16>(None, None, 10), Equal);
        assert_eq!(cmp("", "", 10), Equal);
        assert_eq!(cmp("abc", "abc", 2), Equal);
        assert_eq!(cmp("aBc", "AbC", 3), Equal);
        assert_eq!(cmp("aBC", "Abc", 4), Equal);
        assert_eq!(cmp("", "a", 0), Equal);
        assert_eq!(cmp("b", "a", 0), Equal);
        assert_eq!(cmp("", "a", 3), Less);
        assert_eq!(cmp("=", "=", 1), Equal);
        assert_eq!(cmp("A", "a", 1), Equal);
        assert_eq!(cmp("a", "A", 2), Equal);
        assert_eq!(cmp("a", "Aa", 2), Less);
        assert_eq!(cmp("12\x0034", "12345", 4), Less);
        assert_eq!(cmp("12\x0034", "12345", usize::MAX), Less);
        assert_eq!(cmp("abc\0def", "ABC", usize::MAX), Equal);
        assert_eq!(cmp("abc\0def", "ABCDEF", usize::MAX), Less);
    });
    assert_eq!(strncasecmp(Some(&[u8::MAX]), Some(&[u8::MAX]), 1), Equal);
    assert_eq!(strncasecmp(Some(&[u8::MIN]), Some(&[u8::MAX]), 1), Less);
    assert_eq!(strncasecmp(Some(&[u8::MAX]), Some(&[u8::MIN]), 1), Greater);
    assert_eq!(strncasecmp(Some(&[u16::MAX]), Some(&[u16::MAX]), 1), Equal);
    assert_eq!(strncasecmp(Some(&[0]), Some(&[u16::MAX]), 1), Less);
    assert_eq!(strncasecmp(Some(&[u16::MAX]), Some(&[0]), 1), Greater);
}

#[test]
fn test_strchr() {
    both!(s => {
        assert_eq!(strchr(&s(""), b'a'.into()), None);
        assert_eq!(strchr(&s("123"), b'a'.into()), None);
        let x = s("abcaBc");
        assert_eq!(strchr(&x, b'a'.into()), Some(0));
        assert_eq!(strchr(&x, b'c'.into()), Some(2));
        assert_eq!(strchr(&x, b'B'.into()), Some(4));
        assert_eq!(strchr(&x, 0), Some(strlen(&x)));
    });
}

#[test]
fn xstrndup16() {
    let s: Vec<u16> = "123abcDEF".encode_utf16().collect();
    let dup = |s: &[u16], n: usize| CString16::from_units(&s[..n.min(s.len())]);
    assert_eq!(*dup(&[], 10), *u!(""));
    assert_eq!(*dup(&s, 0), *u!(""));
    assert_eq!(*dup(&s[6..], 3), *u!("DEF"));
    assert_eq!(*dup(&s, 5), *u!("123ab"));
    assert_eq!(*dup(&s, usize::MAX), *u!("123abcDEF"));
}

#[test]
fn xstrn8_to_16() {
    let to_16 = |s: &str, n: usize| xstr8_to_16(&s.as_bytes()[..n.min(s.len())]);
    assert_eq!(*to_16("", 0), *u!(""));
    assert_eq!(*to_16("a", 0), *u!(""));
    assert_eq!(*to_16("", 1), *u!(""));
    assert_eq!(*to_16("1", 1), *u!("1"));
    assert_eq!(
        *to_16("abcxyzABCXYZ09 .,-_#*!\"§$%&/()=?`~", usize::MAX),
        *u!("abcxyzABCXYZ09 .,-_#*!\"§$%&/()=?`~")
    );
    assert_eq!(*to_16("ÿⱿ𝇉 😺", usize::MAX), *u!("ÿⱿ "));
    assert_eq!(*to_16("¶¶", 3), *u!("¶"));

    // Of our own: what is bad is left out as far as its first byte says how long it is.
    assert_eq!(*xstr8_to_16(b"a\xffb\x80c"), *u!("abc"));
    assert_eq!(*xstr8_to_16(b"a\xc3bc"), *u!("ac"));
    assert_eq!(*xstr8_to_16(b"a\xed\xa0\x80b"), *u!("ab"));
    assert_eq!(*xstr8_to_16(b"a\xfd\xbf\xbf\xbf\xbf\xbfb\xfc"), *u!("ab"));
    assert_eq!(*xstr8_to_16(b"a\xc0\x80b"), *u!("a"));
}

#[test]
fn xstrn16_to_ascii() {
    let ascii = |s: &CStr16, n: usize| xstr16_to_ascii(&s[..n.min(s.len())]);
    assert_eq!(ascii(u!(""), 0).unwrap(), b"");
    assert_eq!(ascii(u!("a"), 0).unwrap(), b"");
    assert_eq!(ascii(u!(""), 1).unwrap(), b"");
    assert_eq!(ascii(u!("1"), 1).unwrap(), b"1");
    let s = "abcxyzABCXYZ09 .,-_#*!\"$%&/()=?`~";
    assert_eq!(
        xstr16_to_ascii(&xstr8_to_16(s.as_bytes())).unwrap(),
        s.as_bytes()
    );
    let not: Vec<u16> = "ÿⱿ𝇉 😺".encode_utf16().collect();
    assert_eq!(xstr16_to_ascii(&not), None);
    assert_eq!(xstr16_to_ascii(u!("¶¶")), None);
}

#[test]
fn startswith8() {
    assert_eq!(startswith(b"", b""), Some(&b""[..]));
    assert_eq!(startswith(b"x", b""), Some(&b"x"[..]));
    assert_eq!(startswith(b"", b"x"), None);
    assert_eq!(startswith(b"", b"xxxxxxxx"), None);
    assert_eq!(startswith(b"xxx", b"x"), Some(&b"xx"[..]));
    assert_eq!(startswith(b"xxx", b"xx"), Some(&b"x"[..]));
    assert_eq!(startswith(b"xxx", b"xxx"), Some(&b""[..]));
    assert_eq!(startswith(b"xxx", b"xxxx"), None);
}

/// These are upstream's in `src/fundamental/string-util.c`.
#[test]
fn no_case() {
    assert_eq!(
        startswith_no_case(u!("AUTO-x.conf"), u!("auto-")),
        Some(&u!("x.conf")[..])
    );
    assert_eq!(startswith_no_case(u!("aut"), u!("auto-")), None);
    assert_eq!(
        endswith_no_case(u!("x.CONF"), u!(".conf")),
        Some(&u!("x")[..])
    );
    assert_eq!(endswith_no_case(u!("conf"), u!(".conf")), None);
    assert_eq!(
        endswith_no_case(u!("x.conf"), u!("")),
        Some(&u!("x.conf")[..])
    );
}

unsafe extern "C" {
    fn fnmatch(
        pattern: *const core::ffi::c_char,
        string: *const core::ffi::c_char,
        flags: core::ffi::c_int,
    ) -> core::ffi::c_int;
}

/// Also what glibc says
fn fnmatch_one(pattern: &str, haystack: &str, expect: bool) {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    // SAFETY: two strings with a NUL.
    let r = unsafe { fnmatch(c(pattern).as_ptr(), c(haystack).as_ptr(), 0) };
    assert_eq!(r == 0, expect, "glibc: {pattern} {haystack}");
    let u = |s: &str| xstr8_to_16(s.as_bytes());
    assert_eq!(
        efi_fnmatch(&u(pattern), &u(haystack)),
        expect,
        "{pattern} {haystack}"
    );
}

#[test]
fn test_efi_fnmatch() {
    for (pattern, haystack, expect) in [
        ("", "", true),
        ("abc", "abc", true),
        ("aBc", "abc", false),
        ("b", "a", false),
        ("b", "", false),
        ("abc", "a", false),
        ("a?c", "azc", true),
        ("???", "?.9", true),
        ("1?", "1", false),
        ("***", "", true),
        ("*", "123", true),
        ("**", "abcd", true),
        ("*b*", "abcd", true),
        ("abc*d", "abc", false),
        ("start*end", "startend", true),
        ("start*end", "startendend", true),
        ("start*end", "startenddne", false),
        ("start*end", "startendstartend", true),
        ("start*end", "starten", false),
        ("*.conf", "arch.conf", true),
        ("debian-*.conf", "debian-wheezy.conf", true),
        ("debian-*.*", "debian-wheezy.efi", true),
        ("ab*cde", "abzcd", false),
        ("\\*\\a\\[", "*a[", true),
        ("[abc] [abc] [abc]", "a b c", true),
        ("abc]", "abc]", true),
        ("[abc]", "z", false),
        ("[abc", "a", false),
        ("[][!] [][!] [][!]", "[ ] !", true),
        ("[]-] []-]", "] -", true),
        ("[1\\]] [1\\]]", "1 ]", true),
        ("[$-\\+]", "&", true),
        ("[1-3A-C] [1-3A-C]", "2 B", true),
        ("[3-5] [3-5] [3-5]", "3 4 5", true),
        ("[f-h] [f-h] [f-h]", "f g h", true),
        ("[a-c-f] [a-c-f] [a-c-f] [a-c-f] [a-c-f]", "a b c - f", true),
        ("[a-c-f]", "e", false),
        ("[--0] [--0] [--0]", "- . 0", true),
        ("[+--] [+--] [+--]", "+ , -", true),
        ("[f-l]", "m", false),
        ("[b]", "z-a", false),
        ("[a\\-z]", "b", false),
        ("?a*b[.-0]c", "/a/b/c", true),
        (
            "debian-*-*-*.*",
            "debian-jessie-2018-06-17-kernel-image-5.10.0-16-amd64.efi",
            true,
        ),
        ("console=*", "console=xxx", true),
        ("* console=*", "opt1 console=ttyS0 opt2", true),
        ("console=*", " console=xxx", false),
        ("* console=", "opt1 console=ttyS0 opt2", false),
        ("console=*", "netconsole=@/eth0,@10.0.0.1/", false),
        ("* console=*", "netconsole=@/eth0,@10.0.0.1/", false),
        // These would take forever with backtracking.
        (
            "a*b*c*d*e*f*g*h*i*j*k*l*m*n*o*p*q*r*s*t*u*v*w*x*y*z*",
            "aaaabbbbccccddddeeeeffffgggghhhhiiiijjjjkkkkllllmmmmnnnnooooppppqqqqrrrrssssttttuuuuvvvvwwwwxxxxyyyy",
            false,
        ),
        (
            "a*b*c*d*e*f*g*h*i*j*k*l*m*n*o*p*q*r*s*t*u*v*w*x*y*z*",
            "aaaabbbbccccddddeeeeffffgggghhhhiiiijjjjkkkkllllmmmmnnnnooooppppqqqqrrrrssssttttuuuuvvvvwwwwxxxxyyyyzzzz!!!!",
            true,
        ),
    ] {
        fnmatch_one(pattern, haystack, expect);
    }
}

#[test]
fn test_parse_number() {
    both!(s => {
        for bad in ["", "a1", "1a", "-42", "18446744073709551616"] {
            assert_eq!(parse_number(&s(bad)), None, "{bad}");
        }
        assert_eq!(parse_number(&s("0")), Some(0));
        assert_eq!(parse_number(&s("1")), Some(1));
        assert_eq!(parse_number(&s("999")), Some(999));
        assert_eq!(parse_number(&s("18446744073709551615")), Some(u64::MAX));
        assert_eq!(parse_number_tail(&s("42")), Some((42, &s("")[..])));
        assert_eq!(parse_number_tail(&s("54321rest")), Some((54321, &s("rest")[..])));
    });
}

#[test]
fn test_parse_boolean() {
    for bad in ["", "ja"] {
        assert_eq!(parse_boolean(bad.as_bytes()), None);
    }
    for yes in ["1", "y", "yes", "t", "true", "on"] {
        assert_eq!(parse_boolean(yes.as_bytes()), Some(true));
    }
    for no in ["0", "n", "no", "f", "false", "off"] {
        assert_eq!(parse_boolean(no.as_bytes()), Some(false));
    }
}

fn key_values(s: &str, sep: &str) -> Vec<(String, String)> {
    let mut pos = 0;
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    core::iter::from_fn(|| line_get_key_value(s.as_bytes(), sep.as_bytes(), &mut pos))
        .map(|(k, v)| (text(k), text(v)))
        .collect()
}

#[test]
fn test_line_get_key_value() {
    let pairs = |p: &[(&str, &str)]| -> Vec<(String, String)> {
        p.iter()
            .map(|(k, v)| (String::from(*k), String::from(*v)))
            .collect()
    };
    let s1 = "key=value\n \t  # comment line \nk-e-y=\"quoted value\"\n\r  wrong= 'quotes' \nodd= stripping  # with comments  ";
    let s2 = "this parser\n\t\t\t# is\t\r  also\tused  \r\nfor \"the conf\"\nformat\t !!";
    assert_eq!(key_values("", "="), pairs(&[]));
    assert_eq!(key_values("\t", " \t"), pairs(&[]));
    assert_eq!(
        key_values(s1, "="),
        pairs(&[
            ("key", "value"),
            ("k-e-y", "quoted value"),
            ("wrong", " 'quotes'"),
            ("odd", " stripping  # with comments"),
        ])
    );
    assert_eq!(key_values("ID=", "="), pairs(&[("ID", "")]));
    assert_eq!(
        key_values(s2, " \t"),
        pairs(&[
            ("this", "parser"),
            ("also", "used"),
            ("for", "the conf"),
            ("format", "!!"),
        ])
    );
    if let Ok(osrel) = std::fs::read_to_string("/usr/lib/os-release") {
        assert!(!key_values(&osrel, "=").is_empty(), "nothing in os-release");
    }

    // Of our own: one quote is a pair with itself, and a NUL ends everything.
    assert_eq!(
        key_values("a=\"\nb='x\"", "="),
        pairs(&[("a", ""), ("b", "'x\"")])
    );
    assert_eq!(key_values("a=1\0\nb=2", "="), pairs(&[("a", "1")]));
}

#[test]
fn test_hexdump() {
    assert_eq!(*hexdump(b""), *u!(""));
    assert_eq!(*hexdump(b"1\0"), *u!("3100"));
    assert_eq!(*hexdump(b"abc\0"), *u!("61626300"));
    assert_eq!(*hexdump(&[0x0, 0x42, 0xff, 0xf1, 0x1f]), *u!("0042fff11f"));
}

#[test]
fn xasprintf_status() {
    assert_eq!(*xasprintf!("\n \r \r\n"), *u!("\r\n \r \r\r\n"));
    assert_eq!(*xasprintf!("{}", EFI_SUCCESS), *u!("Success"));
    assert_eq!(*xasprintf!("{:>15}", EFI_SUCCESS), *u!("        Success"));
    assert_eq!(*xasprintf!("{}", EFI_LOAD_ERROR), *u!("Load error"));
    assert_eq!(*xasprintf!("{}", EFI_STATUS(0x42)), *u!("0x42"));
    // Buffers that have to grow
    assert_eq!(xasprintf!("{:4608}", "").len(), 4608);
    assert_eq!(
        xasprintf!("{:0>1$}", 0, i16::MAX as usize).len(),
        i16::MAX as usize
    );
    // The formats for strings of the firmware
    assert_eq!(
        *xasprintf!("{:.4} {:.0}", u!("cdefgh"), u!("@")),
        *u!("cdef ")
    );
}

#[test]
fn test_strspn() {
    for (s, good, n) in [
        ("foobar", "fo", 3),
        ("foobar", "ob", 0),
        ("foobar", "fxayzy", 1),
        ("", "abcdefef", 0),
        ("", "", 0),
        ("foobar", "", 0),
        ("foffffffffffoobar", "fofo", 14),
    ] {
        both!(u => assert_eq!(strspn(&u(s), &u(good)), n));
    }
}

#[test]
fn test_strcspn() {
    for (s, bad, n) in [
        ("foobar", "fo", 0),
        ("foobar", "bar", 3),
        ("foobar", "xhyfzy", 0),
        ("foobar", "xhyozy", 1),
        ("foobar", "xhyzy", 6),
        ("", "abcdefef", 0),
        ("", "", 0),
        ("foobar", "", 6),
        ("foffffffffffoobar", "fofo", 0),
        ("foffffffffffoobar", "a", 15),
    ] {
        both!(u => assert_eq!(strcspn(&u(s), &u(bad)), n));
    }
}

/// `test_strverscmp_improved()` of upstream's `src/test/test-string-util.c`, whose function is the same for both kinds of strings.
#[test]
fn test_strverscmp_improved() {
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
    let cmp = |a: &str, b: &str| {
        strverscmp_improved(&xstr8_to_16(a.as_bytes()), &xstr8_to_16(b.as_bytes()))
    };
    for (i, a) in versions.iter().enumerate() {
        for (j, b) in versions.iter().enumerate() {
            assert_eq!(cmp(a, b), i.cmp(&j), "{a} {b}");
        }
    }
    for (a, b, expected) in [
        ("123.45-67.88", "123.45-67.88", Equal),
        ("123.45-67.89", "123.45-67.88", Greater),
        ("0001", "1", Equal),
        ("123_a", "123a", Equal),
        ("123__", "123", Equal),
        ("a_b", "ab", Less),
    ] {
        assert_eq!(cmp(a, b), expected, "{a} {b}");
    }
}

/// The same input for both, so that the two cannot drift apart.
#[test]
fn same_as_sd_basic() {
    let words = [
        "", "1", "10", "a", "~", "-", "^", ".", "_", "0", "9a", "rc", "z",
    ];
    for a in words {
        for b in words {
            for c in words {
                for d in words {
                    let (x, y) = (format!("{a}{b}{c}"), format!("{c}{d}{a}"));
                    assert_eq!(
                        strverscmp_improved(&xstr8_to_16(x.as_bytes()), &xstr8_to_16(y.as_bytes())),
                        sd_basic::string_util::strverscmp_improved(&x, &y),
                        "{x} {y}"
                    );
                }
            }
        }
    }
}

#[test]
fn cstr16() {
    assert_eq!(CStr16::from_units_with_nul(&[]), None);
    assert_eq!(CStr16::from_units_with_nul(&[1]), None);
    assert_eq!(CStr16::from_units_with_nul(&[1, 0, 2, 0]), None);
    assert_eq!(CStr16::from_units_until_nul(&[97, 0, 2]), Some(u!("a")));
    assert_eq!(CStr16::from_units_until_nul(&[97]), None);
    assert_eq!(u!("a", "bc").tail(1), u!("bc"));
    assert_eq!(u!("abc").tail(4), u!(""));
    assert_eq!(u!("─►").units_with_nul(), [0x2500, 0x25ba, 0]);

    let mut s = CString16::new();
    s.push_units(&[97, 0xd800, 0, 98]);
    assert_eq!(s.units_with_nul(), [97, 0xd800, 0]);
    assert_eq!(s.to_string(), "a\u{fffd}");
    // Unlike as text it goes through unchanged.
    assert_eq!(concat16!(s, "\\", s)[..], [97, 0xd800, 92, 97, 0xd800]);
    s.truncate(1);
    assert_eq!(s, u!("a").to_cstring16());
    s.truncate(5);
    assert_eq!(s.units_with_nul(), [97, 0]);
}
