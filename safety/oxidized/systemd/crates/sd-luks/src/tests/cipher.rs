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
