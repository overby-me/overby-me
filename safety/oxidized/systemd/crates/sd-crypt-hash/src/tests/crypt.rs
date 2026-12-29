use super::*;

#[path = "known_answers.rs"]
mod known_answers;
use known_answers::KNOWN_ANSWERS;

#[test]
fn known_answers() {
    for (password, hash) in KNOWN_ANSWERS {
        assert_eq!(crypt(password, hash).as_deref(), Ok(*hash));
    }
    for method in &METHODS {
        assert!(
            KNOWN_ANSWERS
                .iter()
                .any(|(_, hash)| hash.starts_with(method.prefix))
        );
    }
}

#[test]
fn salts_of_all_methods() {
    for prefix in METHODS.iter().map(|m| m.prefix) {
        let salt = gensalt(prefix);
        if prefix == "$2x$" {
            assert_eq!(salt, Err(Errno::EINVAL));
            continue;
        }
        let salt = salt.unwrap();
        assert!(salt.starts_with(prefix));
        assert_ne!(gensalt(prefix).unwrap(), salt);
        let hash = crypt("password", &salt).unwrap();
        assert!(hash.starts_with(&salt[..salt.len() - 1]));
        assert_eq!(crypt("password", &hash).as_ref(), Ok(&hash));
        assert_ne!(crypt("Password", &hash).as_ref(), Ok(&hash));
    }
    assert!(gensalt(PREFERRED_METHOD).unwrap().starts_with("$y$j9T$"));
    for unknown in ["", "_", "$3$", "$md5$", "$sha1", "$2$", "$y"] {
        assert_eq!(gensalt(unknown), Err(Errno::EINVAL), "{unknown}");
    }
}

#[test]
fn what_is_refused() {
    let setting = "$1$salt$";
    assert!(crypt([b'a'; 511], setting).is_ok());
    assert_eq!(crypt([b'a'; 512], setting), Err(Errno::ERANGE));
    assert_eq!(crypt(b"a\0b", setting), Err(Errno::EINVAL));
    for bad in [
        "",
        "*0",
        "!",
        "ab",
        "_/...CCCC",
        "$1$a b$",
        "$1$a:b$",
        "$1$\u{e9}$",
        "$1$a\n",
        "$sha1$1$ab$",
    ] {
        assert_eq!(crypt("a", bad), Err(Errno::EINVAL), "{bad}");
    }
}

/// Neither here nor in what `crypt()` calls.
#[test]
fn stack_is_erased() {
    /// Copies what is below the frame of the caller.
    #[inline(never)]
    fn copy(out: &mut [u8]) {
        let here = (&raw const out).cast::<u8>();
        for (i, byte) in out.iter_mut().enumerate() {
            // SAFETY: the stack has just been used that far, and any value is a byte.
            *byte = unsafe { here.wrapping_sub(i).read_volatile() };
        }
    }

    let password = b"correct horse battery staple";
    // The copy is the wrong way round.
    let part: Vec<_> = password[4..20].iter().rev().copied().collect();
    let mut stack = vec![0; 30_000];
    let mut finds = || {
        copy(&mut stack);
        stack.windows(part.len()).any(|w| w == part)
    };
    let mut before = 0;
    for method in &METHODS {
        let salt = (method.gensalt)(0, &[7; 16]).unwrap_or("$2x$04$abcdefghijklmnopqrstuu".into());
        let hash = (method.crypt)(password, &salt);
        before += usize::from(finds());
        assert_eq!(crypt(password, &salt), hash);
        assert!(!finds(), "{}", method.prefix);
    }
    // Else the search proves nothing.
    assert!(before > 0);
}
