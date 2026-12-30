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
    // As gcc lays it out on 64 bit.
    assert_eq!(size_of::<systemd_pkcs11_plugin_params>(), 32);
}

/// Calls the function with the token of a module that misbehaves like this, see `examples/pkcs11_test_module.rs` of sd-pkcs11.
fn with_module<T>(kind: &str, uri: &str, f: impl FnMut(&Token<'_>) -> Result<T>) -> Result<T> {
    let module = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/libpkcs11_test_module.so"))
        .find(|p| p.exists())
        .expect("run `cargo build -p sd-pkcs11 --examples` first");
    let test = std::thread::current().name().unwrap().replace(':', "-");
    let name = format!("{test}-{}-{kind}", std::process::id());
    let root = std::env::temp_dir().join(name);
    let package_modules = root.join("modules");
    std::fs::create_dir_all(&package_modules).unwrap();
    let library = root.join(format!("test--{kind}.so"));
    std::fs::copy(module, &library).unwrap();
    std::fs::write(
        package_modules.join("test.module"),
        format!("module: {}", library.display()),
    )
    .unwrap();
    let directories = Directories {
        system: root.join("none"),
        user: root.join("none"),
        package_modules,
        libraries: vec![],
    };
    let r = find_token_in(&directories, Some(uri), f);
    std::fs::remove_dir_all(root).unwrap();
    r
}

const URI: &str = "pkcs11:token=Test%20token";

fn decrypt(kind: &str) -> Result<Vec<u8>> {
    with_module(kind, URI, |t| {
        pkcs11_token_login_by_pin(t, &t.token_info, "test", Some(b"1234"))?;
        let key = pkcs11_token_find_private_key(t)?;
        pkcs11_token_decrypt_data(t, key, b"secret!", Pkcs11RsaPadding::OaepSha1)
    })
    .map(|e| e.to_vec())
}

#[test]
#[ignore = "needs the test module of sd-pkcs11"]
fn hostile_modules_decrypt() {
    assert_eq!(decrypt("ok"), Ok(b"secret".to_vec()));
    assert_eq!(decrypt("decrypt-asks"), Ok(b"secret".to_vec()));
    assert_eq!(decrypt("ec"), Ok(b"a shared secret".to_vec()));
    for (kind, e) in [
        ("no-functions", Errno::EAGAIN),
        ("slots-huge", Errno::EAGAIN),
        ("slots-grow", Errno::EAGAIN),
        ("find-endless", Errno::EIO),
        ("attribute-more", Errno::EIO),
        ("key-type-odd", Errno::ENOENT),
        ("decrypt-more", Errno::EIO),
        ("decrypt-huge", Errno::EIO),
        ("decrypt-grows", Errno::EIO),
        ("derived-huge", Errno::EIO),
    ] {
        assert_eq!(decrypt(kind), Err(e), "{kind}");
    }
}

/// A token with a pad for the PIN is not given one.
#[test]
#[ignore = "needs the test module of sd-pkcs11"]
fn protected_authentication_path() {
    let login = |kind, pin| {
        with_module(kind, URI, |t| {
            pkcs11_token_login_by_pin(t, &t.token_info, "test", pin)
        })
    };
    assert_eq!(login("pin-pad", None), Ok(()));
    assert_eq!(login("pin-pad", Some(b"9999".as_slice())), Ok(()));
    assert_eq!(login("ok", None), Err(Errno::ENOANO));
    assert_eq!(login("ok", Some(b"9999".as_slice())), Err(Errno::ENOLCK));
}

#[test]
#[ignore = "needs the test module of sd-pkcs11"]
fn hostile_modules_public_key() {
    let read = |kind: &str| {
        with_module(kind, URI, |t| {
            let object = pkcs11_token_find_related_object(t, 1, CKO_PUBLIC_KEY)?;
            pkcs11_token_read_public_key(t, object).map(|k| k.base_id())
        })
    };
    assert_eq!(read("ok"), Ok(EVP_PKEY_RSA));
    for (kind, e) in [
        ("attribute-huge", Errno::EIO),
        ("attribute-more", Errno::EIO),
        ("key-type-odd", Errno::EIO),
    ] {
        assert_eq!(read(kind), Err(e), "{kind}");
    }
}
