use super::*;

/// A new LUKS2 header in a file, which takes no privileges. `None` without the library.
fn luks2(name: &str) -> Option<(std::path::PathBuf, CryptDevice)> {
    if let Err(e) = dlopen_cryptsetup(LOG_DEBUG) {
        assert_eq!(e, Errno::EOPNOTSUPP);
        eprintln!("There is no libcryptsetup, nothing tested.");
        return None;
    }
    let path = std::env::temp_dir().join(format!(
        "test-cryptsetup-util-{}-{name}",
        std::process::id()
    ));
    std::fs::File::create(&path)
        .unwrap()
        .set_len(20 << 20)
        .unwrap();
    let cd = CryptDevice::init(path.to_str().unwrap()).unwrap();
    // SAFETY: the context and all strings are valid.
    let r = unsafe {
        (cd.library().crypt_format)(
            cd.as_ptr(),
            CRYPT_LUKS2.as_ptr(),
            c"aes".as_ptr(),
            c"xts-plain64".as_ptr(),
            null(),
            null(),
            64,
            null_mut(),
        )
    };
    check(r).unwrap();
    Some((path, cd))
}

#[test]
fn slots() {
    let Some((path, cd)) = luks2("slots") else {
        return;
    };
    cd.set_minimal_pbkdf().unwrap();
    assert_eq!(cd.volume_key_size(), Ok(64));
    // The context of a new header still has the key.
    let (_, key) = cd.volume_key_get(CRYPT_ANY_SLOT, b"").unwrap();
    assert_eq!(key.len(), 64);
    assert_eq!(
        cd.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &key, b"first"),
        Ok(0)
    );
    let cd = CryptDevice::init(path.to_str().unwrap()).unwrap();
    cd.load(CRYPT_LUKS2).unwrap();
    cd.set_minimal_pbkdf().unwrap();
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"first").unwrap(),
        (0, key.clone())
    );
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"second").unwrap_err(),
        Errno::EPERM
    );
    assert_eq!(
        cd.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &key, b"second"),
        Ok(1)
    );

    // Read again from the file.
    let cd = CryptDevice::init(path.to_str().unwrap()).unwrap();
    assert_eq!(cd.load(CRYPT_LUKS1), Err(Errno::EINVAL));
    cd.load(CRYPT_LUKS2).unwrap();
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"second").unwrap(),
        (1, key.clone())
    );
    assert_eq!(
        cd.activate_by_passphrase(None, CRYPT_ANY_SLOT, b"second", 0),
        Ok(1)
    );
    assert_eq!(cd.activate_by_volume_key(None, &key, 0), Ok(()));
    assert_eq!(cd.keyslot_max(CRYPT_LUKS2), 32);
    let active = || {
        (0..32)
            .filter(|i| cd.keyslot_is_active(*i))
            .collect::<Vec<_>>()
    };
    assert_eq!(active(), [0, 1]);
    cd.keyslot_destroy(0).unwrap();
    assert_eq!(active(), [1]);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn tokens() {
    let Some((path, cd)) = luks2("tokens") else {
        return;
    };
    cd.set_minimal_pbkdf().unwrap();
    let (_, key) = cd.volume_key_get(CRYPT_ANY_SLOT, b"").unwrap();
    assert_eq!(
        cd.keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &key, b"x"),
        Ok(0)
    );
    let v = json::parse(
        r#"{"type":"systemd-recovery","keyslots":["0"]}"#,
        ParseFlags::empty(),
    )
    .unwrap();
    cryptsetup_add_token_json(&cd, &v).unwrap();
    let get = |t| cryptsetup_get_token_as_json(&cd, 0, t);
    assert_eq!(
        get(Some("systemd-recovery"))
            .as_ref()
            .map(cryptsetup_get_keyslot_from_token),
        Ok(Ok(0))
    );
    assert_eq!(get(None), Ok(v));
    assert_eq!(get(Some("systemd-tpm2")), Err(Errno::EMEDIUMTYPE));
    let missing = |r: Result<Value>| r.is_err_and(|e| matches!(e, Errno::EINVAL | Errno::ENOENT));
    assert!(missing(cryptsetup_get_token_as_json(&cd, 1, None)));
    assert!(missing(cryptsetup_get_token_as_json(&cd, 99, None)));
    cd.token_json_set(0, None).unwrap();
    assert!(missing(get(None)));

    let uuid = cd.uuid().unwrap();
    let prefix = |name| cryptsetup_get_volume_key_prefix(&cd, name).unwrap();
    assert_eq!(prefix(None), format!("cryptsetup:luks-{uuid}:{uuid}"));
    assert_eq!(prefix(Some("a:b")), format!("cryptsetup:a\\x3ab:{uuid}"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn keyslot_from_token() {
    let get =
        |s: &str| cryptsetup_get_keyslot_from_token(&json::parse(s, ParseFlags::empty()).unwrap());
    assert_eq!(get(r#"{"keyslots":["7"]}"#), Ok(7));
    assert_eq!(get("{}"), Err(Errno::ENOENT));
    assert_eq!(get(r#"{"keyslots":["7","8"]}"#), Err(Errno::EMEDIUMTYPE));
    assert_eq!(get(r#"{"keyslots":[7]}"#), Err(Errno::EMEDIUMTYPE));
    assert_eq!(get(r#"{"keyslots":["-1"]}"#), Err(Errno::EINVAL));
}

#[test]
fn options() {
    assert_eq!(
        [None, Some(""), Some("-"), Some("none"), Some("x")].map(mangle_none),
        [None, None, None, None, Some("x")]
    );
}
