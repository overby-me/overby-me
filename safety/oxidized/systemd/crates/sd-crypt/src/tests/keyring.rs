use super::*;

#[test]
fn keyrings() {
    assert_eq!(parse_keyring("@u"), Ok(-4));
    assert_eq!(parse_keyring("@t"), Ok(KEY_SPEC_THREAD_KEYRING));
    assert_eq!(parse_keyring("123"), Ok(123));
    assert_eq!(parse_keyring("-5"), parse_keyring("@us"));
    assert_eq!(parse_keyring("0x1f"), Ok(31));
    for bad in [
        "",
        "@x",
        "0",
        "u",
        "%",
        "%:no such keyring here",
        "99999999999",
    ] {
        assert_eq!(parse_keyring(bad), Err(Errno::EINVAL), "{bad}");
    }
}

/// Only in the keyring of the thread that the test runs in
#[test]
fn keys_that_come_and_go() {
    let name = format!("test-sd-crypt-{}", std::process::id());
    let ring = match ThreadKeyring::new(Some("0d318174-56b0")) {
        Ok(r) => r,
        Err(e) => return println!("the kernel has no keyrings for us: {e}"),
    };
    let key = ring.load("user", &name, b"secret").unwrap();
    assert_eq!(request_key("user", &name), Ok(key));
    assert_eq!(read_key(key).unwrap()[..], b"secret"[..]);
    assert_eq!(
        update_or_add_key("user", &name, b"another one", ring.id),
        Ok(key)
    );
    assert_eq!(read_key(key).unwrap()[..], b"another one"[..]);
    // Such a key can be used, but not read.
    let logon = ring
        .load("logon", &format!("test:{name}"), b"secret")
        .unwrap();
    assert!(read_key(logon).is_err());
    drop(ring);
    assert_eq!(request_key("user", &name), Err(Errno::ENOKEY));

    let key = ThreadKey::new(&name, b"x").unwrap();
    assert!(request_key("user", &name).is_ok());
    drop(key);
    assert_eq!(request_key("user", &name), Err(Errno::ENOKEY));
}
