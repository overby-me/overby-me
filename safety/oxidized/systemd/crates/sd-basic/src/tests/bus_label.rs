use super::*;

fn escape_one(a: &str, b: &str) {
    assert_eq!(bus_label_escape(a), b);
    assert_eq!(bus_label_unescape(b), a);
}

#[test]
fn escape_and_back() {
    escape_one("foo123bar", "foo123bar");
    escape_one("foo.bar", "foo_2ebar");
    escape_one("foo_2ebar", "foo_5f2ebar");
    escape_one("", "_");
    escape_one("_", "_5f");
    escape_one("1", "_31");
    escape_one(":1", "_3a1");
}

#[test]
fn what_does_not_decode() {
    assert_eq!(bus_label_unescape("foo_zzbar_2"), "foo_zzbar_2");
    assert_eq!(bus_label_unescape("a_00b"), "a");
    assert_eq!(bus_label_unescape("a_ff"), "a\u{fffd}");
}
