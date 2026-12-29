use super::*;

#[test]
fn to_unicode() {
    for (name, expected) in [
        ("foo", Ok("foo")),
        ("xn--f-1gaa", Ok("föö")),
        ("xn--f-1gaa.xn--br-via", Ok("föö.bär")),
        ("xn--99999999", Err(Errno::EUCLEAN)),
    ] {
        let r = idn2_to_unicode(name.as_bytes());
        assert_eq!(r.as_deref(), expected.as_ref().copied(), "{name}");
    }
    assert_eq!(idn2_to_unicode(b"a\0b"), Err(Errno::EINVAL));
    assert_eq!(idn2_to_unicode(b"\xff"), Err(Errno::EUCLEAN));
}
