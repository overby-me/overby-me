use super::*;

#[test]
fn specifications() {
    let parse = |s| CipherSpec::parse(s).map(|c| (c.name, c.mode));
    let pair = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
    assert_eq!(parse("aes-xts-plain64"), pair("aes", "xts-plain64"));
    assert_eq!(
        parse("aes-cbc-essiv:sha256"),
        pair("aes", "cbc-essiv:sha256")
    );
    assert_eq!(parse("aes"), pair("aes", "cbc-plain"));
    assert_eq!(parse("cipher_null"), pair("cipher_null", "ecb"));
    assert_eq!(
        parse("capi:rfc7539(chacha20,poly1305-generic)-random"),
        pair("capi:rfc7539(chacha20,poly1305-generic)", "random")
    );
    for bad in [
        "",
        "-",
        "aes-",
        "-xts",
        "aes xts-plain64",
        "aes-xts\n",
        "capi:xts(aes)",
    ] {
        assert_eq!(parse(bad), None, "{bad:?}");
    }
    let kernel = |s| {
        CipherSpec::parse(s)
            .unwrap()
            .kernel()
            .map(|(a, m, iv)| (a, m, iv.map(str::to_owned)))
    };
    for s in ["aes-xts-plain64", "capi:xts(aes)-plain64"] {
        assert_eq!(
            kernel(s),
            Some(("xts(aes)".into(), "xts".into(), Some("plain64".into())))
        );
        assert_eq!(CipherSpec::parse(s).unwrap().block_cipher(), Some("aes"));
        assert_eq!(CipherSpec::parse(s).unwrap().to_string(), s);
    }
}

/// Since Linux 7.3 only root gets more than `xts(aes)`, see `crypto.af_alg_restrict`.

/// The first vector of XTS in IEEE 1619, with the only cipher that everybody may have
#[test]
fn the_kernel() {
    let Ok(cipher) = KernelCipher::new("xts(aes)", &[0; 32]) else {
        return println!("the kernel does not let us have xts(aes), nothing tested");
    };
    let mut out = [0; 32];
    cipher
        .crypt(Direction::Encrypt, &[0; 16], &[0; 32], &mut out)
        .unwrap();
    assert_eq!(out[..8], [0x91, 0x7c, 0xf6, 0x9e, 0xbd, 0x68, 0xb2, 0xec]);
    let mut back = [1; 32];
    cipher
        .crypt(Direction::Decrypt, &[0; 16], &out, &mut back)
        .unwrap();
    assert_eq!(back, [0; 32]);
    assert_eq!(
        cipher
            .crypt(Direction::Encrypt, &[0; 16], &[0; 5], &mut out)
            .err()
            .is_some(),
        true
    );
}

#[test]
fn ciphers_that_do_not_exist() {
    for name in ["nosuch(aes)", "", &"a".repeat(64)] {
        assert!(KernelCipher::new(name, &[0; 32]).is_err(), "{name}");
    }
}
