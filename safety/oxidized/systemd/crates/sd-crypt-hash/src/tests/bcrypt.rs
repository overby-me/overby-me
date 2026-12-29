use super::*;

/// The self-test of libxcrypt, but with costs that it takes from its callers.
#[test]
fn variants() {
    let password = b"8b \xd0\xc1\xd2\xcf\xcc\xd8";
    let hash = |variant| {
        let setting = format!("$2{variant}$04$abcdefghijklmnopqrstuu");
        crypt(password, &setting).unwrap().split_off(HASH)
    };
    assert_eq!(hash('a'), hash('b'));
    assert_eq!(hash('y'), hash('b'));
    assert_ne!(hash('x'), hash('b'));
}

/// The passwords from the tests of libxcrypt that the old implementation confuses.
#[test]
fn sign_extension() {
    let password = b"\xff\xa334\xff\xff\xff\xa3345";
    let (a, mask) = expand_key(password, b'a');
    assert_eq!(mask, 0x10000);
    assert_eq!(a[0] ^ P[0], 0xdb9c_59bc);
    assert_eq!(a[17], 0x3334_3500);
    for variant in *b"bxy" {
        assert_eq!(expand_key(password, variant), (a, 0));
    }
    assert_ne!(expand_key(b"a\x80", b'x').0, expand_key(b"a\x80", b'y').0);
}

#[test]
fn settings() {
    let good = "$2b$04$abcdefghijklmnopqrstuu";
    let hash = crypt(b"", good).unwrap();
    assert_eq!(hash.len(), 60);
    assert_eq!(crypt(b"", &hash).as_deref(), Ok(hash.as_str()));
    // The last digit of the salt has four bits that count for nothing.
    let other = crypt(b"", "$2b$04$abcdefghijklmnopqrstuz").unwrap();
    assert_eq!(other, hash);

    for bad in [
        "$2b$04$abcdefghijklmnopqrstu",
        "$2b$04$abcdefghijklmnopqrst-u",
        "$2b$03$abcdefghijklmnopqrstuu",
        "$2b$32$abcdefghijklmnopqrstuu",
        "$2b$+4$abcdefghijklmnopqrstuu",
        "$2b$4$abcdefghijklmnopqrstuuu",
        "$2b$041abcdefghijklmnopqrstuu",
        "$2b$",
    ] {
        assert_eq!(crypt(b"", bad), Err(Errno::EINVAL), "{bad}");
    }
}

#[test]
fn salts() {
    let random: Vec<u8> = (1..=16).collect();
    let salt = gensalt('b', 0, &random).unwrap();
    assert_eq!(salt, "$2b$05$.OGB/.SE/ueHAeqKBO2NC.");
    assert!(gensalt('y', 12, &random).unwrap().starts_with("$2y$12$"));
    for (count, random) in [(3, &random[..]), (32, &random), (5, &random[..15])] {
        assert_eq!(gensalt('b', count, random), Err(Errno::EINVAL));
    }
}
