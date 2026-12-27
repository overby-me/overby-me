use sd_basic::log::LOG_DEBUG;

use super::*;

#[test]
fn to_unicode() {
    if dlopen_idn(LOG_DEBUG).is_err() {
        eprintln!("skipped: no libidn2.so.0");
        return;
    }
    for (name, expected) in [
        ("foo", Ok("foo")),
        ("xn--f-1gaa", Ok("föö")),
        ("xn--f-1gaa.xn--br-via", Ok("föö.bär")),
        ("xn--99999999", Err(Errno::EUCLEAN)),
    ] {
        let r = idn2_to_unicode(name.as_bytes(), LOG_DEBUG);
        assert_eq!(r.as_deref(), expected.as_ref().copied(), "{name}");
    }
    assert_eq!(idn2_to_unicode(b"a\0b", LOG_DEBUG), Err(Errno::EINVAL));
}
