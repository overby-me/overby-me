use super::*;

#[test]
fn no_plugin() {
    set_external_path("/nonexistent/");
    assert_eq!(external_path(), "/nonexistent/");
    for kind in ["foo", "", "../../lib/libc", "a/b", "luks2-foo"] {
        assert!(!is_known(kind), "{kind}");
        let cd = PluginContext::new(std::iter::empty());
        // SAFETY: there is no plugin that would look at the pointer.
        let r = unsafe { open(&cd, 0, kind, "{}", None, null_mut()) };
        assert_eq!(r, Err(Errno::ENOENT), "{kind}");
    }
    assert!(is_known("luks2-keyring"));
}

#[test]
fn a_passphrase_in_the_keyring() {
    let name = format!("test-token-{}", std::process::id());
    let Ok(_key) = sd_crypt::keyring::ThreadKey::new(&name, b"secret") else {
        return println!("the kernel has no keyrings for us, nothing tested");
    };
    let json = format!(r#"{{"type":"luks2-keyring","keyslots":["0"],"key_description":"{name}"}}"#);
    assert_eq!(open_keyring_token(&json).unwrap()[..], b"secret"[..]);
    assert_eq!(
        open_keyring_token(r#"{"key_description":"nosuch:key"}"#),
        Err(Errno::ENOENT)
    );
    assert_eq!(open_keyring_token("{}"), Err(Errno::EINVAL));
}
