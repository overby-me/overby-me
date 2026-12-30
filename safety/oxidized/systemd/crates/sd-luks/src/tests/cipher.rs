use super::*;

#[test]
fn slots() {
    for good in [
        "aes-xts-plain64",
        "aes-cbc-essiv:sha256",
        "aes",
        "serpent-xts-plain64",
        "aes-adiantum-plain64",
    ] {
        assert!(is_usable_for_slots(good), "{good}");
    }
    for bad in [
        "cipher_null",
        "cipher_null-ecb",
        "null",
        "capi:xts(aes)-plain64",
        "paes-xts-plain64",
        "foo-xts-plain64",
        "",
    ] {
        assert!(!is_usable_for_slots(bad), "{bad}");
    }
}

#[test]
fn names() {
    let parse = |s| parse(s).map(|c| (c.name, c.mode));
    let is = |name: &str, mode: &str| Some((name.to_owned(), mode.to_owned()));
    assert_eq!(parse("aes-xts-plain64"), is("aes", "xts-plain64"));
    assert_eq!(parse("aes-plain"), is("aes", "cbc-plain"));
    assert_eq!(parse("aes"), is("aes", "cbc-plain"));
    assert_eq!(parse("null"), is("cipher_null", "ecb"));
    assert_eq!(
        parse("capi:xts(aes)-plain64"),
        is("capi:xts(aes)", "plain64")
    );
    assert_eq!(parse("capi:xts(ecb(aes-generic))-plain64"), None);
    assert_eq!(parse(""), None);

    let of_table = |s| of_table(s).map(|c| (c.name, c.mode));
    assert_eq!(of_table("aes-xts-plain64"), is("aes", "xts-plain64"));
    assert_eq!(of_table("capi:xts(aes)-plain64"), is("aes", "xts-plain64"));
    assert_eq!(
        of_table("capi:adiantum(xchacha20,aes)-plain64"),
        is("xchacha20,aes", "adiantum-plain64")
    );
    assert_eq!(of_table("capi:"), None);
}
