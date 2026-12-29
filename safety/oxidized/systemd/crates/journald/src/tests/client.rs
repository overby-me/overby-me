use super::*;

#[test]
fn log_filter_patterns() {
    let parse = |s: &[u8]| client_parse_log_filter_nulstr(s).map(|p| p.len());
    assert_eq!(parse(b""), Ok(0));
    assert_eq!(parse(b"foo\0(?R)?bar"), Ok(2));
    assert_eq!(parse(b"foo\0("), Err(Errno::EINVAL));
    let large = b"(a(b)){10000}";
    assert_eq!(parse(&[large, &b"foo"[..]].join(&0)), Ok(2));
    assert_eq!(parse(&vec![&large[..]; 1000].join(&0)), Err(Errno::E2BIG));
}
