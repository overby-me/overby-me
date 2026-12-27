use super::*;

#[test]
fn uri_valid() {
    assert!(pkcs11_uri_valid("pkcs11:token=foo;object=bar"));
    assert!(pkcs11_uri_valid("pkcs11:token=a%20b?pin-value=1&x"));
    for s in [
        "",
        "pkcs11:",
        "pkcs11",
        "http://foo",
        "pkcs11:foo bar",
        "pkcs11:\u{e4}",
    ] {
        assert!(!pkcs11_uri_valid(s), "{s}");
    }
}

#[test]
fn rsa_padding() {
    use Pkcs11RsaPadding as P;
    for p in P::ALL {
        assert_eq!(P::from_string(p.as_str()), Some(*p));
    }
    assert_eq!(P::from_string("oaep"), None);
    assert_eq!(pkcs11_rsa_padding_to_oaep_hash(Some(P::Pkcs1V15)), None);
    assert_eq!(
        pkcs11_rsa_padding_to_oaep_hash(Some(P::OaepSha256)),
        Some("SHA-256")
    );
}

#[test]
fn padded_texts() {
    let mut label = [b' '; 32];
    label[..4].copy_from_slice(b"Test");
    assert_eq!(padded(&label), "Test");
    assert_eq!(padded(&[b' '; 32]), " ".repeat(32));
    assert_eq!(padded(b"  a b "), "  a b");
    assert_eq!(padded(b"ab\0cd"), "ab");
}

#[test]
fn layout() {
    // As gcc lays them out on 64 bit.
    assert_eq!(size_of::<CK_INFO>(), 88);
    assert_eq!(size_of::<CK_SLOT_INFO>(), 112);
    assert_eq!(size_of::<CK_TOKEN_INFO>(), 208);
    assert_eq!(size_of::<CK_FUNCTION_LIST>(), 8 * 69);
    assert_eq!(size_of::<systemd_pkcs11_plugin_params>(), 32);
}
