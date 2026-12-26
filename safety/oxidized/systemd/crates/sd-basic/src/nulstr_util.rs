//! Lists of NUL-terminated strings in one buffer.

/// Splits at NUL bytes; one at the very end does not start another string. Empty strings are kept,
/// except at the end if so requested.
pub fn strv_parse_nulstr_full(mut s: &[u8], drop_trailing_nuls: bool) -> Vec<&[u8]> {
    if drop_trailing_nuls {
        while let Some(rest) = s.strip_suffix(b"\0") {
            s = rest;
        }
    }
    if s.is_empty() {
        return Vec::new();
    }
    s.strip_suffix(b"\0")
        .unwrap_or(s)
        .split(|b| *b == 0)
        .collect()
}

pub fn strv_parse_nulstr(s: &[u8]) -> Vec<&[u8]> {
    strv_parse_nulstr_full(s, false)
}

/// Stops at the first empty string.
pub fn strv_split_nulstr(s: &[u8]) -> Vec<&[u8]> {
    s.split(|b| *b == 0).take_while(|i| !i.is_empty()).collect()
}

/// Each string is followed by a NUL byte; there is no extra one at the end.
pub fn strv_make_nulstr<T: AsRef<[u8]>>(l: &[T]) -> Vec<u8> {
    let mut m = Vec::new();
    for i in l {
        m.extend_from_slice(i.as_ref());
        m.push(0);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_string_ends_the_list() {
        assert_eq!(
            strv_split_nulstr(b"str0\0str1\0str2\0str3\0"),
            [b"str0", b"str1", b"str2", b"str3"]
        );
        assert_eq!(strv_split_nulstr(b"a\0b\0\0c\0"), [b"a", b"b"]);
        assert!(strv_split_nulstr(b"").is_empty());
    }

    #[test]
    fn empty_strings_are_kept_on_request() {
        let one = |s: &[u8], all: &[&str], trimmed: &[&str]| {
            assert_eq!(
                strv_parse_nulstr(s),
                all.iter().map(|i| i.as_bytes()).collect::<Vec<_>>(),
                "{s:?}"
            );
            let expected: Vec<_> = trimmed.iter().map(|i| i.as_bytes()).collect();
            assert_eq!(strv_parse_nulstr_full(s, true), expected, "{s:?}");
        };
        let hoge = ["hoge", "hoge2", "hoge3", "", "hoge5", "", "xxx"];
        one(b"hoge\0hoge2\0hoge3\0\0hoge5\0\0xxx", &hoge, &hoge);
        one(
            b"hoge\0hoge2\0hoge3\0\0hoge5\0\0xxx\0\0\0",
            &[&hoge[..], &["", ""]].concat(),
            &hoge,
        );
        one(b"", &[], &[]);
        one(b"\0", &[""], &[]);
        one(b"x", &["x"], &["x"]);
        one(b"\0\0", &["", ""], &[]);
        one(b"x\0", &["x"], &["x"]);
        one(b"\0\0\0", &["", "", ""], &[]);
        one(b"x\0\0", &["x", ""], &["x"]);
        one(b"\0x\0", &["", "x"], &["", "x"]);
        one(b"\0\0x", &["", "", "x"], &["", "", "x"]);
        one(b"xx\0", &["xx"], &["xx"]);
        one(b"\0xx", &["", "xx"], &["", "xx"]);
        one(b"x\0x", &["x", "x"], &["x", "x"]);
        one(b"xxx", &["xxx"], &["xxx"]);
    }

    #[test]
    fn every_string_is_terminated() {
        let one = |l: &[&str], expected: &[u8]| {
            let b = strv_make_nulstr(l);
            assert_eq!(b, expected);
            assert_eq!(
                strv_parse_nulstr(&b),
                l.iter().map(|i| i.as_bytes()).collect::<Vec<_>>()
            );
        };
        one(&[], b"");
        one(&["foo"], b"foo\0");
        one(&["foo", "bar", "quuux"], b"foo\0bar\0quuux\0");
        one(&[""], b"\0");
        one(&["", ""], b"\0\0");
        one(&["x", ""], b"x\0\0");
        one(&["", "x"], b"\0x\0");
        one(&["", "x", ""], b"\0x\0\0");
        one(&["x", "", "x"], b"x\0\0x\0");
    }
}
