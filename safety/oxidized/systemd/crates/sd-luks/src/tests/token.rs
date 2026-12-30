use std::ptr::null_mut;

use super::*;

/// Opens tokens with the PIN in them, and says what is wrong otherwise.
struct Mock;

impl Handler for Mock {
    unsafe fn open(
        &self,
        _token: c_int,
        json: &str,
        pin: Option<&[u8]>,
        _usrptr: *mut c_void,
    ) -> Result<Erased> {
        match pin {
            None => Err(Errno::ENOANO),
            Some(b"broken") => Err(Errno::EINVAL),
            Some(pin) => Ok(Erased::from([pin, json.as_bytes()].concat())),
        }
    }

    fn validate(&self, json: &str) -> bool {
        json.starts_with('{')
    }
}

fn open_one(kind: &str, json: &str, pin: Option<&[u8]>) -> Result<Vec<u8>> {
    // SAFETY: no handler here looks at the pointer.
    unsafe { open(0, kind, json, pin, null_mut()) }.map(|p| p.to_vec())
}

#[test]
fn handlers() {
    register("mock", &Mock).unwrap();
    assert_eq!(register("mock", &Mock), Err(Errno::EINVAL));
    assert_eq!(register("luks2-mock", &Mock), Err(Errno::EINVAL));
    assert!(is_known("mock") && is_known("luks2-keyring"));
    assert_eq!(open_one("mock", "{}", Some(b"1")), Ok(b"1{}".to_vec()));
    assert_eq!(open_one("mock", "{}", None), Err(Errno::ENOANO));
    // A slot could say that too, and then somebody would be asked for a passphrase.
    assert_eq!(open_one("mock", "{}", Some(b"broken")), Err(Errno::ENOENT));
    assert_eq!(open_one("mock", "", Some(b"1")), Err(Errno::ENOENT));
    assert_eq!(
        (validate("mock", "{}"), validate("mock", "")),
        (Ok(()), Err(Errno::EINVAL))
    );
}

#[test]
fn nobody_knows_them() {
    for kind in ["foo", "", "../../lib/libc", "luks2-foo"] {
        assert!(!is_known(kind), "{kind}");
        assert_eq!(open_one(kind, "{}", None), Err(Errno::ENOENT), "{kind}");
    }
    assert_eq!(validate("foo", "{}"), Ok(()));
    assert_eq!(validate("luks2-foo", "{}"), Err(Errno::EINVAL));
}

#[test]
fn a_passphrase_in_the_keyring() {
    let json = |name: &str| {
        format!(r#"{{"type":"luks2-keyring","keyslots":["0"],"key_description":"{name}"}}"#)
    };
    assert_eq!(validate(KEYRING, &json("a:b")), Ok(()));
    for bad in [&json(""), "{}", r#"{"type":"luks2-keyring","keyslots":[]}"#] {
        assert_eq!(validate(KEYRING, bad), Err(Errno::EINVAL));
    }
    let name = format!("test-token-{}", std::process::id());
    let Ok(_key) = sd_crypt::keyring::ThreadKey::new(&name, b"secret") else {
        return println!("the kernel has no keyrings for us, nothing tested");
    };
    assert_eq!(
        open_one(KEYRING, &json(&name), None),
        Ok(b"secret".to_vec())
    );
    assert_eq!(
        open_one(KEYRING, &json("nosuch:key"), None),
        Err(Errno::EPERM)
    );
}
